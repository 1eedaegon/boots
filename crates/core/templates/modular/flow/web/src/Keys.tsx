import { useState, type FormEvent } from 'react'
import { api, useOrg, useQuery } from './api'

/** Makes and revokes API keys: of the organization chosen, for who manages it, or else of the account. */
export default function Keys({ grades }: { grades?: string[] }) {
  const org = useOrg()
  const { data, error } = useQuery(() => api.keys.list(org), ['keys'])
  const [made, setMade] = useState('')
  const [failed, setFailed] = useState('')

  async function attempt(work: () => Promise<unknown>) {
    setFailed('')
    try {
      await work()
    } catch (cause) {
      setFailed((cause as Error).message)
    }
  }

  function make(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const form = event.currentTarget
    const given = new FormData(form)
    const [name, grade, days] = ['name', 'grade', 'days'].map((field) => String(given.get(field) ?? ''))
    void attempt(async () => {
      const key = { name, ...(grade ? { grade } : {}), ...(days ? { days: Number(days) } : {}) }
      setMade((await api.keys.make(org, key)).key)
      form.reset()
    })
  }

  return (
    <section className="card">
      <h2>API keys</h2>
      <form onSubmit={make}>
        <label>
          Name
          <input name="name" maxLength={80} required />
        </label>
        {grades && (
          <label>
            Grade
            <select name="grade" defaultValue={grades[grades.length - 1]}>
              {grades.map((grade) => (
                <option key={grade}>{grade}</option>
              ))}
            </select>
          </label>
        )}
        <label>
          Days it holds (no end if empty)
          <input name="days" type="number" min={1} max={3650} />
        </label>
        <button>Make a key</button>
      </form>
      {made && (
        <p>
          Copy it now. It is not shown again: <code>{made}</code>
        </p>
      )}
      {(failed || error) && <p role="alert">{failed || error}</p>}
      {data?.items.map((key) => (
        <footer key={key.id}>
          <span>
            {key.name}{' '}
            <span className="quiet">
              {key.grade}
              {key.until && `, until ${new Date(key.until).toLocaleDateString()}`}
              {key.used && `, last used ${new Date(key.used).toLocaleDateString()}`}
            </span>
          </span>
          <button className="link" onClick={() => attempt(() => api.keys.revoke(org, key.id))}>
            Revoke
          </button>
        </footer>
      ))}
    </section>
  )
}
