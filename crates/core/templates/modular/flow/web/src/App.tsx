import type { FormEvent } from 'react'
import SignIn from './SignIn'
import { api, useAccount, useFlow, useRecords } from './api'
import type { Note } from './schema'

export default function App() {
  const account = useAccount()
  return (
    <main>
      <header>
        <h1>{{project_name}}</h1>
        {account && (
          <button className="link" onClick={api.signOut}>
            Sign out
          </button>
        )}
      </header>
      {account ? <Notes /> : <SignIn />}
    </main>
  )
}

function Notes() {
  const { items, loaded, error } = useRecords('note')

  async function add(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const form = event.currentTarget
    const given = new FormData(form)
    await api.create('note', { title: String(given.get('title')), body: String(given.get('body')) })
    form.reset()
  }

  return (
    <>
      <form className="card" onSubmit={add}>
        <input name="title" placeholder="Title" aria-label="Title" maxLength={200} required />
        <textarea name="body" placeholder="Write something" aria-label="Body" rows={3} />
        <button>Add</button>
      </form>
      {error && <p role="alert">{error}</p>}
      {loaded && items.length === 0 && <p className="quiet">No notes yet.</p>}
      {items.map((note) => (
        <NoteCard key={note.id} note={note} />
      ))}
    </>
  )
}

function NoteCard({ note }: { note: Note }) {
  const summarize = useFlow('summarize')
  const summary = note.summary ?? summarize.sent.ask?.join(' ')

  return (
    <article className="card">
      <h2>{note.title}</h2>
      {note.body && <p>{note.body}</p>}
      {summary && <p className="quiet">{summary}</p>}
      {summarize.error && <p role="alert">{summarize.error}</p>}
      <footer>
        <button disabled={summarize.busy} onClick={() => summarize.start({}, { id: note.id })}>
          Summarize
        </button>
        <button className="link" onClick={() => api.remove('note', note.id)}>
          Delete
        </button>
      </footer>
    </article>
  )
}
