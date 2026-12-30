import { useEffect, useState, type FormEvent } from 'react'
import { ApiError, api, useAccount, useLink, useOrg, useOrgs, useQuery, useRefused, type OrgDetail } from './api'
import OrgProvider from './OrgProvider'

/** Chooses the organization that the app works in, makes new ones and joins others. */
export default function Orgs() {
  const org = useOrg()
  const { data, error } = useOrgs()
  const account = useAccount()
  const confirmed = account?.confirmed
  const [refused] = useRefused()
  const [failed, setFailed] = useState('')
  const [unconfirmed, setUnconfirmed] = useState(false)
  const [invitation, joined] = useLink('invite')
  const items = data?.items
  const provider = items?.find((one) => one.id === org)?.provider
  const outside = provider === 'required' && account?.via !== org && account?.role !== 'admin'
  // What was listed before the one chosen was made or joined.
  const [outdated, setOutdated] = useState<typeof data>()
  const known = data !== undefined && (data === outdated || data.items.some((one) => one.id === org))

  // The first one to begin with, and again after being taken out of the one chosen.
  useEffect(() => {
    if (items && !known && (org || items[0])) api.orgs.select(items[0]?.id ?? null)
  }, [items, known, org])

  async function submit(event: FormEvent<HTMLFormElement>, act: (text: string) => Promise<{ id: string }>) {
    event.preventDefault()
    const form = event.currentTarget
    setFailed('')
    try {
      const { id } = await act(String(new FormData(form).get('text')))
      setOutdated(data)
      api.orgs.select(id)
      form.reset()
    } catch (cause) {
      setFailed((cause as Error).message)
      setUnconfirmed(!confirmed && cause instanceof ApiError && cause.status === 403)
    }
  }

  async function confirm() {
    setUnconfirmed(false)
    await api.sendConfirm().then(
      () => setFailed('A link is on its way. Follow it, and try again here.'),
      (cause: Error) => setFailed(cause.message),
    )
  }

  async function signIn(id: string) {
    setFailed('')
    await api.orgs.signIn(id).catch((cause: Error) => setFailed(cause.message))
  }

  async function join(code: string) {
    const org = await api.orgs.join(code.trim())
    joined()
    return org
  }

  return (
    <section className="card">
      {items && items.length > 0 && (
        <label>
          Organization
          <select value={org ?? ''} onChange={(event) => api.orgs.select(event.target.value)}>
            {items.map((one) => (
              <option key={one.id} value={one.id}>
                {one.name}
              </option>
            ))}
          </select>
        </label>
      )}
      {org && provider && account?.via !== org && (
        <p>
          {outside
            ? 'This organization has its members sign in with its own provider. '
            : 'This organization has a provider. '}
          <button className="link" onClick={() => void signIn(org)}>
            Sign in with it
          </button>
        </p>
      )}
      {!account?.via && (
        <details open={items?.length === 0 || invitation !== null}>
          <summary>New organization or invitation</summary>
          <form onSubmit={(event) => submit(event, api.orgs.create)}>
            <label>
              Name
              <input name="text" maxLength={80} required />
            </label>
            <button>Create</button>
          </form>
          <form onSubmit={(event) => submit(event, join)}>
            <label>
              Invitation code
              <input name="text" autoComplete="off" defaultValue={invitation ?? ''} required />
            </label>
            <button>Join</button>
          </form>
        </details>
      )}
      {(failed || error || refused) && (
        <p role="alert">
          {failed || error || refused}{' '}
          {unconfirmed && (
            <button className="link" onClick={() => void confirm()}>
              Mail me a link
            </button>
          )}
        </p>
      )}
      {org && known && !outside && <Members key={org} org={org} />}
    </section>
  )
}

function Members({ org }: { org: string }) {
  const account = useAccount()
  const { data: detail } = useQuery(() => api.orgs.get(org), ['org', org])
  const { data: members } = useQuery(() => api.orgs.members(org), ['members', org])
  const [error, setError] = useState('')
  if (!detail || !members) return null
  const manages = detail.grade === detail.grades[0] || detail.grade === 'admin'

  async function attempt(work: () => Promise<unknown>) {
    setError('')
    try {
      await work()
    } catch (cause) {
      setError((cause as Error).message)
    }
  }

  return (
    <details>
      <summary>Members ({Object.values(detail.members).reduce((sum, count) => sum + count, 0)})</summary>
      {members.items.map((member) => (
        <footer key={member.id}>
          <span>{member.email}</span>
          {manages ? (
            <select
              aria-label={`Grade of ${member.email}`}
              value={member.grade}
              onChange={(event) => attempt(() => api.orgs.change(org, member.id, event.target.value))}
            >
              {detail.grades.map((grade) => (
                <option key={grade}>{grade}</option>
              ))}
            </select>
          ) : (
            <span className="quiet">{member.grade}</span>
          )}
          {(manages || member.id === account?.id) && (
            <button className="link" onClick={() => attempt(() => api.orgs.remove(org, member.id))}>
              {member.id === account?.id ? 'Leave' : 'Remove'}
            </button>
          )}
        </footer>
      ))}
      {manages && <Invites detail={detail} attempt={attempt} />}
      {manages && <OrgProvider detail={detail} attempt={attempt} />}
      {error && <p role="alert">{error}</p>}
    </details>
  )
}

function Invites({ detail, attempt }: { detail: OrgDetail; attempt: (work: () => Promise<unknown>) => Promise<void> }) {
  const { data } = useQuery(() => api.orgs.invites(detail.id), ['invites', detail.id])
  const [code, setCode] = useState('')
  const [asked, setAsked] = useState(false)
  const confirmed = useAccount()?.confirmed

  async function confirm() {
    await api.sendConfirm()
    setAsked(true)
  }

  function invite(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const form = event.currentTarget
    const given = new FormData(form)
    const [grade, email] = [String(given.get('grade')), String(given.get('email') ?? '')]
    void attempt(async () => {
      const made = await api.orgs.invite(detail.id, grade, email || undefined)
      setCode(made.code)
      form.reset()
    })
  }

  return (
    <>
      <form onSubmit={invite}>
        <label>
          Invite as
          <select name="grade" defaultValue={detail.grades[detail.grades.length - 1]}>
            {detail.grades.map((grade) => (
              <option key={grade}>{grade}</option>
            ))}
          </select>
        </label>
        {confirmed && (
          <label>
            Mail it to (optional)
            <input name="email" type="email" />
          </label>
        )}
        <button>Invite</button>
      </form>
      {!confirmed && (
        <p className="quiet">
          To invite by mail, confirm your address first.{' '}
          {asked ? (
            'A link is on its way.'
          ) : (
            <button className="link" onClick={() => attempt(confirm)}>
              Mail me a link
            </button>
          )}
        </p>
      )}
      {code && (
        <p>
          Send this code to one person. It is not shown again: <code>{code}</code>
        </p>
      )}
      {data?.items.map((one) => (
        <footer key={one.id}>
          <span className="quiet">
            {one.email && `${one.email}, `}
            {one.grade}, until {new Date(one.until).toLocaleDateString()}
          </span>
          <button className="link" onClick={() => attempt(() => api.orgs.revoke(detail.id, one.id))}>
            Revoke
          </button>
        </footer>
      ))}
    </>
  )
}
