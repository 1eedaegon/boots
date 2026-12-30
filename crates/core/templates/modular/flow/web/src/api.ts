// The app's API, typed by schema.ts. AGENTS.md says how to use it.
import { invoke, isTauri } from '@tauri-apps/api/core'
import { listen as hear } from '@tauri-apps/api/event'
import { openUrl } from '@tauri-apps/plugin-opener'
import { useCallback, useEffect, useState, useSyncExternalStore } from 'react'
import { routes, type Flows, type Records, type Role } from './schema'

const BASE = (import.meta.env.VITE_API_URL ?? '').replace(/\/$/, '')
const KEPT = 'session'
const TRIES = 3
const RETRY_MS = 500
const BUSY_MS = 5000

export interface Account {
  id: string
  email: string
  role: Role
  blocked: boolean
  /** Whether they showed that mail to `email` reaches them. */
  confirmed: boolean
  /** The organization whose provider signed them in. They then get at nothing else. */
  via?: string | null
}

export interface Provider {
  name: string
  label: string
}

export interface OrgProvider {
  issuer: string | null
  client_id: string | null
  /** What someone new gets; none if only members may sign in. */
  grade: string | null
  /** Whether members get in no other way. */
  enforced: boolean
  /** What the provider asks for to send people back to. */
  redirect_uri: string | null
  /** Where members begin to sign in. */
  link: string | null
}

export interface NewOrgProvider {
  issuer: string
  client_id: string
  /** Left out to keep the one there is. */
  client_secret?: string
  /** What whoever signs in with it gets the first time. */
  grade: string
  enforced?: boolean
}

export interface Org {
  id: string
  name: string
  /** What the caller is in it. */
  grade: string
  /** Whether members sign in with a provider of the organization, and have to. */
  provider?: 'required' | 'offered' | null
}

export interface OrgDetail extends Org {
  /** How many members have each grade. */
  members: Record<string, number>
  /** The grades there are; members of the first manage the organization. */
  grades: string[]
}

export interface Member {
  id: string
  email: string | null
  grade: string
}

export interface Invite {
  id: string
  grade: string
  /** When it runs out, in ms. */
  until: number
  /** Where it was mailed. */
  email: string | null
}

export interface ApiKey {
  id: string
  name: string
  /** Its grade in the organization, or its role. */
  grade: string
  /** The account that made it. It stops when that one may not make it any more. */
  by: string
  /** When it runs out, in ms; never if null. */
  until: number | null
  /** The day it was last used, in ms. */
  used: number | null
}

export interface Run<F extends keyof Flows = keyof Flows> {
  id: string
  flow: F
  about: string
  state: 'running' | 'waiting' | 'done' | 'undoing' | 'failed'
  error: string | null
  steps: Flows[F]['steps']
}

export interface Task {
  id: string
  run: string
  step: string
  flow: keyof Flows
  about: string
  then: string[]
  /** The organization it is in, if its flow is of one. */
  org?: string
}

export interface Page<T> {
  items: T[]
  next: string | null
}

export class ApiError extends Error {
  readonly status: number

  constructor(status: number, message: string) {
    super(message)
    this.status = status
  }
}

interface Session {
  token: string
  account: Account
  /** The organization that requests are for. */
  org?: string
}

/** What the server gives a device, so that others who guess do not lock it out. */
const deviceOf = (email: string) => `device:${email.trim().toLowerCase()}`

/**
 * What a link in a mail or a provider brought, such as `#reset=...`. It is taken out of the address, which people
 * share, and used once.
 */
const brought = new URLSearchParams(location.hash.slice(1))
const LINKS = ['reset', 'confirm', 'invite', 'org', 'sso', 'sso-error'] as const
type Link = (typeof LINKS)[number]
const links = new Map(LINKS.flatMap((name) => (brought.get(name) ? [[name, brought.get(name)!] as const] : [])))
if (links.size > 0) history.replaceState(history.state, '', location.pathname + location.search)

/** The token of a link that was followed here, until it is `done` with. */
export function useLink(name: Link): [token: string | null, done: () => void] {
  const token = useSyncExternalStore(listen, () => links.get(name) ?? null)
  const done = useCallback(() => {
    links.delete(name)
    tell()
  }, [name])
  return [token, done]
}

/** Confirms the address if a link to do so was followed here. It takes being signed in. */
async function confirmLinked() {
  const token = links.get('confirm')
  if (!token || !session) return
  links.delete('confirm')
  const account = await call<Account>('POST', '/me/confirm', { token }).catch(() => null)
  if (account && session?.account.id === account.id) setSession({ ...session, account })
}

/** What the server gave when signing in with a provider began. Without it, what comes back is of no use. */
const SSO_SECRET = 'sso'
const NOT_SIGNED_IN = 'Signing in did not work. Try again.'

/** Why a provider signed nobody in. */
let refused: string | null =
  links.get('sso-error') === 'cancelled' ? 'You were not signed in.' : links.has('sso-error') ? NOT_SIGNED_IN : null

function refuse(why: string | null) {
  refused = why
  tell()
}

/** Why a provider signed nobody in, until it is `done` with. */
export function useRefused(): [why: string | null, done: () => void] {
  return [useSyncExternalStore(listen, () => refused), useCallback(() => refuse(null), [])]
}

/** Signs in with what the browser came back with from a provider. */
async function finishSso() {
  const [token, secret] = [links.get('sso'), localStorage.getItem(SSO_SECRET)]
  if (!token) return
  links.delete('sso')
  try {
    // Someone else's link signs nobody in, and does not end a sign-in that goes on.
    if (!secret) return
    signedIn(await call('POST', '/sso', { token, secret }))
    localStorage.removeItem(SSO_SECRET)
  } catch (cause) {
    refuse(cause instanceof ApiError ? cause.message : NOT_SIGNED_IN)
  }
}

/** Takes the addresses that open an installed app: `com.example.app://sso?sso=...` or `https://example.com/open#sso=...`. */
async function takeAppLinks() {
  const take = (addresses: string[] | null) => {
    for (const address of addresses ?? []) {
      const given = new URLSearchParams(address.split(/[?#]/).pop())
      if (given.get('sso')) links.set('sso', given.get('sso')!)
      if (given.get('sso-error'))
        refuse(given.get('sso-error') === 'cancelled' ? 'You were not signed in.' : NOT_SIGNED_IN)
    }
    void finishSso()
  }
  await hear<string[]>('deep-link://new-url', ({ payload }) => take(payload))
  take(await invoke<string[] | null>('plugin:deep-link|get_current'))
}

function signedIn({ device, ...next }: Session & { device?: string }) {
  if (device) localStorage.setItem(deviceOf(next.account.email), device)
  // A new password does not leave the organization; another account does.
  const org = next.account.via ?? (session?.account.id === next.account.id ? session.org : undefined)
  setSession({ ...next, org })
  void confirmLinked()
}

function kept(): Session | null {
  try {
    return JSON.parse(localStorage.getItem(KEPT) ?? 'null') as Session | null
  } catch {
    return null
  }
}

let session = kept()
const listeners = new Set<() => void>()
let writes = 0

function tell() {
  writes += 1
  listeners.forEach((listener) => listener())
}

function setSession(next: Session | null) {
  session = next
  if (next) localStorage.setItem(KEPT, JSON.stringify(next))
  else localStorage.removeItem(KEPT)
  tell()
}

function listen(listener: () => void) {
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
  }
}

async function send(method: string, path: string, body?: unknown, more: Record<string, string> = {}) {
  const sent = session?.token
  const response = await fetch(`${BASE}/api${path}`, {
    method,
    headers: {
      ...(body === undefined ? {} : { 'content-type': 'application/json' }),
      ...(sent ? { authorization: `Bearer ${sent}` } : {}),
      ...(session?.org ? { 'x-org': session.org } : {}),
      ...more,
    },
    body: body === undefined ? undefined : JSON.stringify(body),
  })
  if (response.ok) return response
  // The token does not hold any more; one taken meanwhile still may.
  if (response.status === 401 && sent && sent === session?.token) setSession(null)
  const said = (await response.json().catch(() => null)) as { error?: string } | null
  throw new ApiError(response.status, said?.error ?? `the server answered ${response.status}`)
}

async function call<T>(method: string, path: string, body?: unknown, more?: Record<string, string>): Promise<T> {
  const response = await send(method, path, body, more)
  const answer = response.status === 204 ? undefined : await response.json()
  if (method !== 'GET') tell()
  return answer as T
}

const pause = (ms: number) => new Promise((done) => setTimeout(done, ms))

function newKey() {
  return Array.from(crypto.getRandomValues(new Uint8Array(16)), (byte) => byte.toString(16).padStart(2, '0')).join('')
}

const keysOf = (org: string | null) => (org ? `/orgs/${org}/api-keys` : '/api-keys')

type Named = keyof Records & string

export interface Query<R extends Named> {
  /** Only those with these values in their fields. */
  where?: Partial<Omit<Records[R]['is'], 'id' | 'owner'>>
  /** Only the caller's own, of records others may read. */
  mine?: boolean
  limit?: number
}

export const api = {
  signUp: async (email: string, password: string) => signedIn(await call('POST', '/signup', { email, password })),
  signIn: async (email: string, password: string) =>
    signedIn(await call('POST', '/login', { email, password, device: localStorage.getItem(deviceOf(email)) })),
  signOut: () => {
    // It is over here even if the server cannot be told.
    void call('POST', '/logout').catch(() => undefined)
    setSession(null)
  },
  newPassword: async (old: string, password: string) =>
    signedIn(await call('POST', '/password', { old, new: password })),

  /** The providers to sign in with, such as Google. */
  providers: () => call<{ items: Provider[] }>('GET', '/sso'),
  /** Goes to the page of a provider. The app is signed in when the browser comes back. */
  signInWith: async (provider: string) => {
    const { url, secret } = await call<{ url: string; secret: string }>('POST', `/sso/${provider}`, { app: isTauri() })
    localStorage.setItem(SSO_SECRET, secret)
    await openPage(url)
  },

  /** Mails a link that sets a new password, if the email has an account. */
  forgotPassword: (email: string) => call<void>('POST', '/password/forgot', { email }),
  /** Sets one with the token of that link, and signs in. */
  resetPassword: async (token: string, password: string) =>
    signedIn(await call('POST', '/password/reset', { token, password })),
  /** Mails a link that confirms the address of the account; `account.confirmed` says whether it was. */
  sendConfirm: () => call<void>('POST', '/me/confirm/send'),

  list: <R extends Named>(record: R, { where, ...query }: Query<R> & { before?: string } = {}) => {
    const given = Object.entries({ ...where, ...query }).filter(([, value]) => value !== undefined)
    const search = new URLSearchParams(given.map(([name, value]) => [name, String(value)]))
    return call<Page<Records[R]['is']>>('GET', `/${record}?${search}`)
  },
  get: <R extends Named>(record: R, id: string) =>
    call<Records[R]['is']>('GET', `/${record}/${encodeURIComponent(id)}`),
  create: <R extends Named>(record: R, input: Records[R]['input']) =>
    call<Records[R]['is']>('POST', `/${record}`, input),
  update: <R extends Named>(record: R, id: string, input: Partial<Records[R]['input']>) =>
    call<Records[R]['is']>('PATCH', `/${record}/${encodeURIComponent(id)}`, input),
  remove: <R extends Named>(record: R, id: string) => call<void>('DELETE', `/${record}/${encodeURIComponent(id)}`),

  /** Starts a flow, once however often the line is cut. Throws if it fails. */
  start: async <F extends keyof Flows>(flow: F, input: Flows[F]['input'], params: Flows[F]['params']) => {
    const [method, route] = routes[flow]
    const given = params as Record<string, string>
    const path = route.replace(/\{(\w+)\}/g, (_, name: string) => encodeURIComponent(given[name] ?? ''))
    const key = { 'idempotency-key': newKey() }
    for (let tried = 1; ; tried += 1) {
      try {
        return await call<Run<F>>(method, path, input, key)
      } catch (error) {
        if (error instanceof ApiError || tried >= TRIES) throw error
        await pause(RETRY_MS * tried)
      }
    }
  },
  /** For an admin. */
  accounts: {
    list: (before?: string) => call<Page<Account>>('GET', `/accounts${before ? `?before=${before}` : ''}`),
    open: (account: { email: string; password: string; role: Role }) => call<Account>('POST', '/accounts', account),
    change: (id: string, to: { role?: Role; password?: string; blocked?: boolean }) =>
      call<Account>('PATCH', `/accounts/${id}`, to),
  },
  /** If app.yaml has `orgs`. Members of the first grade manage names, members and invitations. */
  orgs: {
    list: (before?: string) => call<Page<Org>>('GET', `/orgs${before ? `?before=${before}` : ''}`),
    get: (id: string) => call<OrgDetail>('GET', `/orgs/${id}`),
    create: (name: string) => call<Org>('POST', '/orgs', { name }),
    rename: (id: string, name: string) => call<{ id: string; name: string }>('PATCH', `/orgs/${id}`, { name }),
    /** Joins with the code of an invitation. */
    join: (code: string) => call<Org>('POST', '/join', { code }),
    /** Has requests be for this organization from now on. */
    select: (id: string | null) => {
      if (session) setSession({ ...session, org: id ?? undefined })
    },
    members: (id: string, before?: string) =>
      call<Page<Member>>('GET', `/orgs/${id}/members${before ? `?before=${before}` : ''}`),
    change: (id: string, member: string, grade: string) =>
      call<{ id: string; grade: string }>('PATCH', `/orgs/${id}/members/${member}`, { grade }),
    /** Takes out a member, or leaves if it is oneself. */
    remove: (id: string, member: string) => call<void>('DELETE', `/orgs/${id}/members/${member}`),
    invites: (id: string) => call<Page<Invite>>('GET', `/orgs/${id}/invites`),
    /** The code is told this once. With an `email`, it is mailed there too. */
    invite: (id: string, grade: string, email?: string) =>
      call<Invite & { code: string }>('POST', `/orgs/${id}/invites`, { grade, email }),
    revoke: (id: string, invite: string) => call<void>('DELETE', `/orgs/${id}/invites/${invite}`),
    /** The provider that members sign in with, for who manages the organization. */
    provider: (id: string) => call<OrgProvider>('GET', `/orgs/${id}/provider`),
    setProvider: (id: string, to: NewOrgProvider) => call<OrgProvider>('PUT', `/orgs/${id}/provider`, to),
    removeProvider: (id: string) => call<void>('DELETE', `/orgs/${id}/provider`),
    /** Goes to the page of that provider. */
    signIn: (id: string) => api.signInWith(`org-${id}`),
  },
  /** For programs. `org` is needed if app.yaml has `orgs`, and so is the grade. */
  keys: {
    list: (org: string | null) => call<Page<ApiKey>>('GET', keysOf(org)),
    /** The key itself is told this once. */
    make: (org: string | null, key: { name: string; grade?: string; days?: number }) =>
      call<ApiKey & { key: string }>('POST', keysOf(org), key),
    revoke: (org: string | null, id: string) => call<void>('DELETE', `${keysOf(org)}/${id}`),
  },
  run: (id: string) => call<Run>('GET', `/runs/${id}`),
  tasks: () => call<Page<Task>>('GET', '/tasks'),
  answer: (task: Pick<Task, 'run' | 'step'>, outcome?: string, data?: unknown) =>
    call<Run>('POST', `/runs/${task.run}/${task.step}`, { outcome, data }),
}

void confirmLinked()
void finishSso()
// An app made before there were such links does not take them.
if (isTauri()) void takeAppLinks().catch(() => undefined)

/** Goes to a web page outside the app, such as one to pay at: in the browser if this is a desktop or mobile app. */
export async function openPage(url: string) {
  const { protocol, href } = new URL(url, location.href)
  // Anything else, such as `javascript:`, could act as whoever is signed in.
  if (protocol !== 'https:' && protocol !== 'http:') throw new Error('This is not the address of a web page.')
  if (isTauri()) await openUrl(href)
  else location.assign(href)
}

/** The account signed in, or null. Also null while a link to set a new password was followed: `<SignIn />` has the form. */
export function useAccount(): Account | null {
  return useSyncExternalStore(listen, () => (links.has('reset') ? null : session?.account)) ?? null
}

/** The id of the organization that requests are for, or null. */
export function useOrg(): string | null {
  return useSyncExternalStore(listen, () => session)?.org ?? null
}

/** What `read` gives, read again after every write made here, and `every` so many ms for what others write. */
export function useQuery<T>(read: () => Promise<T>, deps: unknown[], every?: number) {
  // What was found for other `deps`, or in another organization, is not shown for these.
  return useRead(read, JSON.stringify([useOrg(), ...deps]), every)
}

/** The organizations of the caller. */
export const useOrgs = () => useRead(() => api.orgs.list(), 'orgs')

function useRead<T>(read: () => Promise<T>, key: string, every?: number) {
  const [kept, setKept] = useState<{ key: string; data?: T; error?: string }>({ key })
  const wrote = useSyncExternalStore(listen, () => writes)
  const [asked, setAsked] = useState(0)
  useEffect(() => {
    let wanted = true
    let timer: ReturnType<typeof setTimeout> | undefined
    const look = async () => {
      try {
        const data = document.hidden && timer ? undefined : await read()
        if (wanted && data !== undefined) setKept({ key, data })
      } catch (error) {
        const { message } = error as Error
        if (wanted) setKept((was) => ({ key, data: was.key === key ? was.data : undefined, error: message }))
      }
      if (wanted && every) timer = setTimeout(look, every)
    }
    void look()
    return () => {
      wanted = false
      clearTimeout(timer)
    }
    // `read` is new at each render; `key` says when it means something else.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [wrote, asked, every, key])
  const { data, error } = kept.key === key ? kept : {}
  return { data, error, reload: useCallback(() => setAsked((n) => n + 1), []) }
}

/** The newest records, read again after every write made here. */
export function useRecords<R extends Named>(record: R, { every, ...query }: Query<R> & { every?: number } = {}) {
  const { data, ...rest } = useQuery(() => api.list(record, query), [record, JSON.stringify(query)], every)
  return { items: data?.items ?? [], loaded: data !== undefined, ...rest }
}

export interface Watched<F extends keyof Flows = keyof Flows> {
  run: Run<F> | null
  /** What each step sent with `cx.emit`, so far. */
  sent: Partial<Record<keyof Flows[F]['steps'], unknown[]>>
}

/** A run as it goes, until it ends; none while `id` is null. */
export function useRun<F extends keyof Flows>(id: string | null): Watched<F> {
  const [watched, setWatched] = useState<{ id: string | null; is: Watched<F> }>({
    id: null,
    is: { run: null, sent: {} },
  })
  useEffect(() => {
    if (!id) return
    const stop = new AbortController()
    void watch<F>(id, stop.signal, (is) => setWatched({ id, is }))
    return () => stop.abort()
  }, [id])
  return watched.id === id ? watched.is : { run: null, sent: {} }
}

/** One flow to start from a button or a form: how it goes, and why it did not. */
export function useFlow<F extends keyof Flows>(flow: F) {
  const [id, setId] = useState<string | null>(null)
  const [refused, setRefused] = useState<string | null>(null)
  const [starting, setStarting] = useState(false)
  const watched = useRun<F>(id)
  const start = async (input: Flows[F]['input'], params: Flows[F]['params']) => {
    setRefused(null)
    setId(null)
    setStarting(true)
    try {
      const run = await api.start(flow, input, params)
      setId(run.id)
      return run
    } catch (cause) {
      setRefused((cause as Error).message)
      return null
    } finally {
      setStarting(false)
    }
  }
  const state = watched.run?.state
  const busy = starting || state === 'running' || state === 'undoing' || (id !== null && !state)
  return { ...watched, start, busy, error: refused ?? watched.run?.error ?? null }
}

interface Emitted {
  step: string
  attempt: number
  data: unknown
}

async function watch<F extends keyof Flows>(id: string, stop: AbortSignal, onChange: (is: Watched<F>) => void) {
  while (!stop.aborted) {
    try {
      const response = await fetch(`${BASE}/api/runs/${id}/watch`, {
        headers: { authorization: `Bearer ${session?.token ?? ''}` },
        signal: stop,
      })
      if (response.status === 429 || response.status >= 500) {
        await pause(BUSY_MS)
        continue
      }
      if (!response.ok || !response.body) return
      // All that was sent is sent again to who connects anew.
      let run: Run<F> | null = null
      let sent: Record<string, { attempt: number; values: unknown[] }> = {}
      for await (const [name, data] of messages(response.body)) {
        if (name === 'run') {
          run = data as Run<F>
        } else {
          const { step, attempt, data: value } = data as Emitted
          // A step tried again starts over.
          const before = sent[step]?.attempt === attempt ? sent[step].values : []
          sent = { ...sent, [step]: { attempt, values: [...before, value] } }
        }
        const values = Object.fromEntries(Object.entries(sent).map(([step, one]) => [step, one.values]))
        onChange({ run, sent: values as Watched<F>['sent'] })
        if (run?.state === 'done' || run?.state === 'failed') {
          tell()
          return
        }
      }
    } catch {
      if (stop.aborted) return
    }
    await pause(RETRY_MS)
  }
}

/** The messages of an event stream, by name. */
async function* messages(body: ReadableStream<Uint8Array>): AsyncGenerator<[string, unknown]> {
  const reader = body.getReader()
  const decoder = new TextDecoder()
  let rest = ''
  try {
    for (;;) {
      const { done, value } = await reader.read()
      if (done) return
      const parts = (rest + decoder.decode(value, { stream: true })).split('\n\n')
      rest = parts.pop() ?? ''
      for (const part of parts) {
        const lines = part.split('\n')
        const field = (name: string) =>
          lines.filter((line) => line.startsWith(`${name}: `)).map((line) => line.slice(name.length + 2))
        const data = field('data').join('\n')
        if (data) yield [field('event')[0] ?? 'message', JSON.parse(data)]
      }
    }
  } finally {
    reader.releaseLock()
  }
}
