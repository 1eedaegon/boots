import { type FormEvent } from 'react'
import { api, useAccount, useQuery, type OrgDetail } from './api'

interface Props {
  detail: OrgDetail
  attempt: (work: () => Promise<unknown>) => Promise<void>
}

/** Has the members of an organization sign in with a provider of its own, for who manages it. */
export default function OrgProvider({ detail: { id, grades }, attempt }: Props) {
  const via = useAccount()?.via === id
  const { data } = useQuery(() => api.orgs.provider(id), ['provider', id])
  if (!data) return null

  function save(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const form = new FormData(event.currentTarget)
    const text = (name: string) => String(form.get(name) ?? '')
    void attempt(() =>
      api.orgs.setProvider(id, {
        issuer: text('issuer'),
        client_id: text('client_id'),
        client_secret: text('client_secret') || undefined,
        grade: text('grade'),
        enforced: form.has('enforced'),
      }),
    )
  }

  return (
    <details>
      <summary>Sign-in with your own provider (OpenID Connect)</summary>
      <p className="quiet">
        Redirect URI to enter at the provider: <code>{data.redirect_uri}</code>
      </p>
      {data.link && (
        <p className="quiet">
          Members sign in at <code>{data.link}</code>
        </p>
      )}
      <form key={JSON.stringify(data)} onSubmit={save}>
        <label>
          Issuer
          <input name="issuer" type="url" defaultValue={data.issuer ?? ''} placeholder="https://" required />
        </label>
        <label>
          Client ID
          <input name="client_id" defaultValue={data.client_id ?? ''} autoComplete="off" required />
        </label>
        <label>
          Client secret{data.issuer && ' (empty to keep it)'}
          <input name="client_secret" type="password" autoComplete="off" required={!data.issuer} />
        </label>
        <label>
          Grade of whoever signs in the first time
          <select name="grade" defaultValue={data.grade ?? grades[grades.length - 1]}>
            {grades.map((grade) => (
              <option key={grade} value={grade}>
                {grade}
              </option>
            ))}
          </select>
        </label>
        <label>
          <input name="enforced" type="checkbox" defaultChecked={data.enforced} disabled={!via && !data.enforced} />{' '}
          Members get in no other way
        </label>
        <p className="quiet">
          Everyone gets a new account in this organization the first time, also members of now. To let them in no other
          way, sign in with the provider yourself, have your new account given the grade {grades[0]}, and turn it on
          there.
        </p>
        <button>Save</button>
      </form>
      {data.issuer && (
        <button className="link" onClick={() => attempt(() => api.orgs.removeProvider(id))}>
          Remove the provider
        </button>
      )}
    </details>
  )
}
