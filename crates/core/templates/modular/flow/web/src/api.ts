// The app's API, typed by schema.ts. AGENTS.md documents how to use it.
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
  /** Whether the email address was confirmed. */
  confirmed: boolean
  /** The organization whose provider signed them in. The session only has access to it. */
  via?: string | null
}

export interface Provider {
  name: string
  label: string
}

export interface OrgProvider {
  issuer: string | null
  client_id: string | null
  /** The grade of new members; none if only existing members can sign in. */
  grade: string | null
  /** Whether members can only sign in with this provider. */
  enforced: boolean
  /** The redirect URI to configure at the provider. */
  redirect_uri: string | null
  /** The sign-in link for members. */
  link: string | null
}

export interface NewOrgProvider {
  issuer: string
  client_id: string
  /** If missing, the existing one is kept. */
  client_secret?: string
  /** The grade after the first sign-in. */
  grade: string
  enforced?: boolean
}

export interface Org {
  id: string
  name: string
  /** The caller's grade in it. */
  grade: string
  /** Whether the organization has its own sign-in provider, and whether it is enforced. */
  provider?: 'required' | 'offered' | null
}

export interface OrgDetail extends Org {
  /** The number of members per grade. */
  members: Record<string, number>
  /** All grades. Members with the first one manage the organization. */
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
  /** Expiry in ms. */
  until: number
  /** The address it was mailed to. */
  email: string | null
}

export interface ApiKey {
  id: string
  name: string
  /** Its grade in the organization, or its role. */
  grade: string
  /** The account that created it. The key becomes invalid when that account loses the permission to create it. */
  by: string
  /** Expiry in ms; never if null. */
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
  /** The organization of the run, if its flow is `of: org`. */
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
  /** The organization of requests. */
  org?: string
}

/** The device token, so that failed guesses of others do not lock out this device. */
const deviceOf = (email: string) => `device:${email.trim().toLowerCase()}`

/**
 * The value from a mailed link or a provider, such as `#reset=...`. It is removed from the address, which people
 * may share, and used once.
 */
const brought = new URLSearchParams(location.hash.slice(1))
const LINKS = ['reset', 'confirm', 'invite', 'org', 'sso', 'sso-error'] as const
type Link = (typeof LINKS)[number]
const links = new Map(LINKS.flatMap((name) => (brought.get(name) ? [[name, brought.get(name)!] as const] : [])))
if (links.size > 0) history.replaceState(history.state, '', location.pathname + location.search)

/** The token of an opened link, until `done` is called. */
export function useLink(name: Link): [token: string | null, done: () => void] {
  const token = useSyncExternalStore(listen, () => links.get(name) ?? null)
  const done = useCallback(() => {
    links.delete(name)
    tell()
  }, [name])
  return [token, done]
}

/** Confirms the address if a confirmation link was opened. Requires being signed in. */
async function confirmLinked() {
  const token = links.get('confirm')
  if (!token || !session) return
  links.delete('confirm')
  const account = await call<Account>('POST', '/me/confirm', { token }).catch(() => null)
  if (account && session?.account.id === account.id) setSession({ ...session, account })
}

/** The secret from the start of a sign-in with a provider. The returned token cannot be used without it. */
const SSO_SECRET = 'sso'
const NOT_SIGNED_IN = 'Signing in did not work. Try again.'

/** The errors of a sign-in with a provider. */
let refused: string | null =
  links.get('sso-error') === 'cancelled' ? 'You were not signed in.' : links.has('sso-error') ? NOT_SIGNED_IN : null

function refuse(why: string | null) {
  refused = why
  tell()
}

/** The error of a sign-in with a provider, until `done` is called. */
export function useRefused(): [why: string | null, done: () => void] {
  return [useSyncExternalStore(listen, () => refused), useCallback(() => refuse(null), [])]
}

/** Completes a sign-in with the token from the provider's redirect. */
async function finishSso() {
  const [token, secret] = [links.get('sso'), localStorage.getItem(SSO_SECRET)]
  if (!token) return
  links.delete('sso')
  try {
    // A link from someone else has no effect and does not cancel an active sign-in.
    if (!secret) return
    signedIn(await call('POST', '/sso', { token, secret }))
    localStorage.removeItem(SSO_SECRET)
  } catch (cause) {
    refuse(cause instanceof ApiError ? cause.message : NOT_SIGNED_IN)
  }
}

/** Handles the addresses that open an installed app: `com.example.app://sso?sso=...` or `https://example.com/open#sso=...`. */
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
  // A new password keeps the selected organization; another account resets it.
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
  // The token is no longer valid, but a newer one may be.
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
  /** Only records with these field values. */
  where?: Partial<Omit<Records[R]['is'], 'id' | 'owner'>>
  /** Only the caller's own records, if others can be read too. */
  mine?: boolean
  limit?: number
}

export const api = {
  signUp: async (email: string, password: string) => signedIn(await call('POST', '/signup', { email, password })),
  signIn: async (email: string, password: string) =>
    signedIn(await call('POST', '/login', { email, password, device: localStorage.getItem(deviceOf(email)) })),
  signOut: () => {
    // Signs out locally even if the server cannot be reached.
    void call('POST', '/logout').catch(() => undefined)
    setSession(null)
  },
  newPassword: async (old: string, password: string) =>
    signedIn(await call('POST', '/password', { old, new: password })),

  /** The sign-in providers, such as Google. */
  providers: () => call<{ items: Provider[] }>('GET', '/sso'),
  /** Opens the page of a provider. The user is signed in when the browser returns. */
  signInWith: async (provider: string) => {
    const { url, secret } = await call<{ url: string; secret: string }>('POST', `/sso/${provider}`, { app: isTauri() })
    localStorage.setItem(SSO_SECRET, secret)
    await openPage(url)
  },

  /** Mails a link that sets a new password, if the email has an account. */
  forgotPassword: (email: string) => call<void>('POST', '/password/forgot', { email }),
  /** Sets a new password with the token of that link, and signs in. */
  resetPassword: async (token: string, password: string) =>
    signedIn(await call('POST', '/password/reset', { token, password })),
  /** Mails a link that confirms the address of the account; `account.confirmed` is the result. */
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

  /** Starts a flow. Retried after connection errors, but started only once. Throws if it fails. */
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
  /** For admins. */
  accounts: {
    list: (before?: string) => call<Page<Account>>('GET', `/accounts${before ? `?before=${before}` : ''}`),
    open: (account: { email: string; password: string; role: Role }) => call<Account>('POST', '/accounts', account),
    change: (id: string, to: { role?: Role; password?: string; blocked?: boolean }) =>
      call<Account>('PATCH', `/accounts/${id}`, to),
  },
  /** Requires `orgs` in app.yaml. Members with the first grade manage names, members and invitations. */
  orgs: {
    list: (before?: string) => call<Page<Org>>('GET', `/orgs${before ? `?before=${before}` : ''}`),
    get: (id: string) => call<OrgDetail>('GET', `/orgs/${id}`),
    create: (name: string) => call<Org>('POST', '/orgs', { name }),
    rename: (id: string, name: string) => call<{ id: string; name: string }>('PATCH', `/orgs/${id}`, { name }),
    /** Joins with an invitation code. */
    join: (code: string) => call<Org>('POST', '/join', { code }),
    /** Selects the organization for all further requests. */
    select: (id: string | null) => {
      if (session) setSession({ ...session, org: id ?? undefined })
    },
    members: (id: string, before?: string) =>
      call<Page<Member>>('GET', `/orgs/${id}/members${before ? `?before=${before}` : ''}`),
    change: (id: string, member: string, grade: string) =>
      call<{ id: string; grade: string }>('PATCH', `/orgs/${id}/members/${member}`, { grade }),
    /** Removes a member, or leaves if it is the caller. */
    remove: (id: string, member: string) => call<void>('DELETE', `/orgs/${id}/members/${member}`),
    invites: (id: string) => call<Page<Invite>>('GET', `/orgs/${id}/invites`),
    /** The code is only returned here. With an `email`, it is also mailed. */
    invite: (id: string, grade: string, email?: string) =>
      call<Invite & { code: string }>('POST', `/orgs/${id}/invites`, { grade, email }),
    revoke: (id: string, invite: string) => call<void>('DELETE', `/orgs/${id}/invites/${invite}`),
    /** The sign-in provider of the organization, for its managers. */
    provider: (id: string) => call<OrgProvider>('GET', `/orgs/${id}/provider`),
    setProvider: (id: string, to: NewOrgProvider) => call<OrgProvider>('PUT', `/orgs/${id}/provider`, to),
    removeProvider: (id: string) => call<void>('DELETE', `/orgs/${id}/provider`),
    /** Opens the page of that provider. */
    signIn: (id: string) => api.signInWith(`org-${id}`),
  },
  /** API keys for programs. `org` and the grade are required if app.yaml has `orgs`. */
  keys: {
    list: (org: string | null) => call<Page<ApiKey>>('GET', keysOf(org)),
    /** The key is only returned here. */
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
// Apps created before these links existed do not handle them.
if (isTauri()) void takeAppLinks().catch(() => undefined)

/** Opens an external page, such as a checkout. Desktop and mobile apps open it in the browser. */
export async function openPage(url: string) {
  const { protocol, href } = new URL(url, location.href)
  // Other schemes, such as `javascript:`, could act on behalf of the user.
  if (protocol !== 'https:' && protocol !== 'http:') throw new Error('This is not the address of a web page.')
  if (isTauri()) await openUrl(href)
  else location.assign(href)
}

/** The account signed in, or null. Also null after opening a reset link: `<SignIn />` shows the form. */
export function useAccount(): Account | null {
  return useSyncExternalStore(listen, () => (links.has('reset') ? null : session?.account)) ?? null
}

/** The id of the selected organization, or null. */
export function useOrg(): string | null {
  return useSyncExternalStore(listen, () => session)?.org ?? null
}

/** The result of `read`. Refetched after every write by this client, and every `every` ms to see changes by others. */
export function useQuery<T>(read: () => Promise<T>, deps: unknown[], every?: number) {
  // Results for other `deps` or another organization are not shown.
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
    // `read` is a new function on each render; `key` shows whether it changed.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [wrote, asked, every, key])
  const { data, error } = kept.key === key ? kept : {}
  return { data, error, reload: useCallback(() => setAsked((n) => n + 1), []) }
}

/** The newest records, refetched after every write by this client. */
export function useRecords<R extends Named>(record: R, { every, ...query }: Query<R> & { every?: number } = {}) {
  const { data, ...rest } = useQuery(() => api.list(record, query), [record, JSON.stringify(query)], every)
  return { items: data?.items ?? [], loaded: data !== undefined, ...rest }
}

export interface Watched<F extends keyof Flows = keyof Flows> {
  run: Run<F> | null
  /** The output of `cx.emit` so far, by step. */
  sent: Partial<Record<keyof Flows[F]['steps'], unknown[]>>
}

/** The live state of a run until it ends; none while `id` is null. */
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

/** Starts a flow from a button or a form, with its state and error. */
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
      // After reconnecting, the server sends all messages again.
      let run: Run<F> | null = null
      let sent: Record<string, { attempt: number; values: unknown[] }> = {}
      for await (const [name, data] of messages(response.body)) {
        if (name === 'run') {
          run = data as Run<F>
        } else {
          const { step, attempt, data: value } = data as Emitted
          // A retried step starts from the beginning.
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
