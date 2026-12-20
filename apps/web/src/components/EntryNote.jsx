import { useEffect, useId, useState } from 'react'
import { updateEntryNote } from '../api'
import { Highlight } from './Highlight.jsx'

export function EntryNoteForm({ archiveId, entryUid, draft, onDraftChange, onSaved, onCancel, busy, onBusy, error, onError, errorId }) {
  async function handleSubmit(event) {
    event.preventDefault()
    onBusy(true)
    onError('')
    try {
      const result = await updateEntryNote(archiveId, entryUid, draft)
      onSaved(result.note)
    } catch (error) {
      onError(error.message)
    } finally {
      onBusy(false)
    }
  }
  return (
    <form className="rail-summary-editor" onSubmit={handleSubmit} aria-busy={busy}>
      <textarea
        className="rail-summary-editor__textarea"
        aria-label="Purpose"
        rows={4}
        maxLength={4000}
        placeholder="Why did you save this? Which part matters?"
        value={draft}
        onChange={event => onDraftChange(event.target.value)}
        disabled={busy}
        aria-describedby={error ? errorId : undefined}
        aria-invalid={error ? true : undefined}
        autoFocus
      />
      {error && <p id={errorId} className="form-msg form-msg--err" role="alert">{error}</p>}
      <div className="rail-summary-editor__actions">
        <button type="submit" className="rail-rearchive-btn" disabled={busy}>{busy ? 'Saving…' : 'Save'}</button>
        <button type="button" className="rail-rearchive-btn" onClick={onCancel} disabled={busy}>Cancel</button>
      </div>
    </form>
  )
}

export default function EntryNote({ archiveId, entryUid, note, canEdit }) {
  const errorId = useId()
  const [storedNote, setStoredNote] = useState(note)
  const [draft, setDraft] = useState('')
  const [editing, setEditing] = useState(false)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  useEffect(() => { setStoredNote(note) }, [note])

  if (!storedNote && !canEdit) return null
  const showHeading = Boolean(storedNote || editing)
  return (
    <section className={`rail-note${showHeading ? '' : ' rail-note--empty'}`} aria-label="Purpose">
      {showHeading && <h3 className="rail-section-heading">Purpose</h3>}
      {editing && canEdit ? (
        <EntryNoteForm archiveId={archiveId} entryUid={entryUid} draft={draft} onDraftChange={setDraft}
          onSaved={value => { setStoredNote(value); setEditing(false) }}
          onCancel={() => { setEditing(false); setError('') }}
          busy={busy} onBusy={setBusy} error={error} onError={setError} errorId={errorId} />
      ) : (
        <>
          {storedNote && <p className="rail-note-text"><Highlight text={storedNote} /></p>}
          {canEdit && <button type="button" className="rail-summary-edit-btn" onClick={() => {
            setDraft(storedNote ?? '')
            setError('')
            setEditing(true)
          }}>{storedNote ? 'Edit purpose' : 'Add purpose'}</button>}
        </>
      )}
    </section>
  )
}
