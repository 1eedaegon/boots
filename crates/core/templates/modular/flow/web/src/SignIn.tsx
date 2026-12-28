import { useState, type FormEvent } from 'react'
import { api } from './api'

export default function SignIn() {
  const [isNew, setIsNew] = useState(false)
  const [error, setError] = useState('')
  const [busy, setBusy] = useState(false)

  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const form = new FormData(event.currentTarget)
    const [email, password] = [String(form.get('email')), String(form.get('password'))]
    setBusy(true)
    setError('')
    try {
      await (isNew ? api.signUp(email, password) : api.signIn(email, password))
    } catch (cause) {
      setError((cause as Error).message)
      setBusy(false)
    }
  }

  return (
    <form className="card" onSubmit={submit}>
      <h2>{isNew ? 'Create an account' : 'Sign in'}</h2>
      <label>
        Email
        <input name="email" type="email" autoComplete="email" required />
      </label>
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
      {error && <p role="alert">{error}</p>}
      <button disabled={busy}>{isNew ? 'Sign up' : 'Sign in'}</button>
      <button type="button" className="link" onClick={() => setIsNew(!isNew)}>
        {isNew ? 'I have an account' : 'I am new here'}
      </button>
    </form>
  )
}
