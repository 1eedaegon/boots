import { useEffect, useState, type FormEvent } from 'react'
import { api, useAccount, useOrg, useOrgs, useQuery, type OrgDetail } from './api'

/** Chooses the organization that the app works in, makes new ones and joins others. */
export default function Orgs() {
  const org = useOrg()
  const { data, error } = useOrgs()
  const [failed, setFailed] = useState('')
  const items = data?.items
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
    }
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
      <details open={items?.length === 0}>
        <summary>New organization or invitation</summary>
        <form onSubmit={(event) => submit(event, api.orgs.create)}>
          <label>
            Name
            <input name="text" maxLength={80} required />
          </label>
          <button>Create</button>
        </form>
        <form onSubmit={(event) => submit(event, (code) => api.orgs.join(code.trim()))}>
          <label>
            Invitation code
            <input name="text" autoComplete="off" required />
          </label>
          <button>Join</button>
        </form>
      </details>
      {(failed || error) && <p role="alert">{failed || error}</p>}
      {org && known && <Members key={org} org={org} />}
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
      {error && <p role="alert">{error}</p>}
    </details>
  )
}

function Invites({ detail, attempt }: { detail: OrgDetail; attempt: (work: () => Promise<unknown>) => Promise<void> }) {
  const { data } = useQuery(() => api.orgs.invites(detail.id), ['invites', detail.id])
  const [code, setCode] = useState('')

  function invite(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const grade = String(new FormData(event.currentTarget).get('grade'))
    void attempt(async () => setCode((await api.orgs.invite(detail.id, grade)).code))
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
        <button>Make a code</button>
      </form>
      {code && (
        <p>
          Send this code to one person. It is not shown again: <code>{code}</code>
        </p>
      )}
      {data?.items.map((one) => (
        <footer key={one.id}>
          <span className="quiet">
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
