import { useState, type FormEvent } from 'react'
import { api, useLink, useQuery } from './api'

type Way = 'in' | 'up' | 'forgot' | 'reset'

const TITLES: Record<Way, string> = {
  in: 'Sign in',
  up: 'Create an account',
  forgot: 'Forgot your password?',
  reset: 'Set a new password',
}
const BUTTONS: Record<Way, string> = { in: 'Sign in', up: 'Sign up', forgot: 'Mail me a link', reset: 'Set it' }

/** Why a provider signed nobody in. */
const REFUSED: Record<string, string> = {
  cancelled: 'You were not signed in.',
  unverified: 'The provider does not say that your email address is yours. Confirm it there, or sign in another way.',
  closed: 'There is no account with this email address. Ask an admin for one.',
  blocked: 'This account is blocked.',
  admin: 'This is the account of an admin. Sign in with its password.',
}

export default function SignIn() {
  const { data: providers } = useQuery(api.providers, ['providers'])
  const [refused, seen] = useLink('sso-error')
  const [token, done] = useLink('reset')
  const [chosen, setChosen] = useState<Way>('in')
  const [error, setError] = useState('')
  const [notice, setNotice] = useState('')
  const [busy, setBusy] = useState(false)
  const way = token ? 'reset' : chosen
  const isNew = way === 'up' || way === 'reset'

  function choose(next: Way) {
    if (token) done()
    setChosen(next)
    setError('')
    setNotice('')
  }

  async function act(email: string, password: string) {
    if (way === 'up') return api.signUp(email, password)
    if (way === 'in') return api.signIn(email, password)
    if (way === 'forgot') {
      await api.forgotPassword(email)
      return setNotice('If this address has an account, a link is on its way. It holds for an hour.')
    }
    await api.resetPassword(token ?? '', password)
    done()
  }

  async function signInWith(provider: string) {
    setError('')
    seen()
    try {
      await api.signInWith(provider)
    } catch (cause) {
      setError((cause as Error).message)
    }
  }

  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const form = new FormData(event.currentTarget)
    setBusy(true)
    setError('')
    seen()
    try {
      await act(String(form.get('email')), String(form.get('password')))
    } catch (cause) {
      setError((cause as Error).message)
    }
    setBusy(false)
  }

  return (
    <form className="card" onSubmit={submit}>
      <h2>{TITLES[way]}</h2>
      {way !== 'reset' && (
        <label>
          Email
          <input name="email" type="email" autoComplete="email" required />
        </label>
      )}
      {way !== 'forgot' && (
        <label>
          Password
          <input
            name="password"
            type="password"
            autoComplete={isNew ? 'new-password' : 'current-password'}
            minLength={isNew ? 10 : undefined}
            required
          />
        </label>
      )}
      {error && <p role="alert">{error}</p>}
      {refused && !error && <p role="alert">{REFUSED[refused] ?? 'Signing in did not work. Try again.'}</p>}
      {notice && <p role="status">{notice}</p>}
      <button disabled={busy}>{BUTTONS[way]}</button>
      {(way === 'in' || way === 'up') &&
        providers?.items.map(({ name, label }) => (
          <button key={name} type="button" onClick={() => signInWith(name)}>
            Continue with {label}
          </button>
        ))}
      <button type="button" className="link" onClick={() => choose(way === 'in' ? 'up' : 'in')}>
        {way === 'in' ? 'I am new here' : 'Sign in instead'}
      </button>
      {way !== 'forgot' && (
        <button type="button" className="link" onClick={() => choose('forgot')}>
          I forgot my password
        </button>
      )}
    </form>
  )
}
