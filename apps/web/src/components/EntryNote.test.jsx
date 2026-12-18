import { afterEach, describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'

const originalWindow = globalThis.window
globalThis.window = { fetch: globalThis.fetch, location: { pathname: '/', search: '' } }
const { default: EntryNote, EntryNoteForm } = await import('./EntryNote.jsx')
const { default: ContextRail } = await import('./ContextRail.jsx')
const { AuthContext } = await import('../App.jsx')
globalThis.window = originalWindow

const originalFetch = globalThis.fetch
afterEach(() => { globalThis.fetch = originalFetch })

function editor(response) {
  const calls = []
  globalThis.fetch = async (url, options) => {
    calls.push({ url, method: options.method, body: JSON.parse(options.body) })
    return response
  }
  const state = { draft: '', saved: undefined, error: '', busy: false }
  const render = () => EntryNoteForm({
    archiveId: 'personal', entryUid: 'entry-one', draft: state.draft,
    onDraftChange: value => { state.draft = value },
    onSaved: value => { state.saved = value },
    onBusy: value => { state.busy = value },
    onError: value => { state.error = value },
  })
  const type = value => render().props.children[0].props.onChange({ target: { value } })
  const save = () => render().props.onSubmit({ preventDefault() {} })
  return { calls, state, type, save }
}

describe('entry note', () => {
  test('shows entry notes to readers but limits editing to User, Admin and Owner roles', () => {
    const summary = { entry_uid: 'entry-one', title: 'Saved page', entity_kind: 'page', source_kind: 'web' }
    const render = (role_bits, isPublicSession = false, selectedUid = summary.entry_uid) => renderToStaticMarkup(
      <AuthContext.Provider value={{ currentUser: role_bits == null ? null : { role_bits } }}>
        <ContextRail archiveId="personal" selectedEntry={{ ...summary, entry_uid: selectedUid }}
          detail={{ summary, artifacts: [], note: 'Read section two' }} isPublicSession={isPublicSession} />
      </AuthContext.Provider>,
    )
    for (const role of [2, 6, 14]) expect(render(role)).toContain('Edit purpose')
    for (const role of [0, 1, 4, 8]) {
      expect(render(role)).toContain('Read section two')
      expect(render(role)).not.toContain('Edit purpose')
    }
    expect(render(null, true)).toContain('Read section two')
    expect(render(null, true)).not.toContain('Edit purpose')
    expect(render(2, false, 'next-entry')).not.toContain('Read section two')
  })

  test('preserves line breaks and omits heading when empty', () => {
    const markup = renderToStaticMarkup(<EntryNote note={'Why this matters\n<script>alert(1)</script>'} canEdit={false} />)
    expect(markup).toContain('>Purpose</h3>')
    expect(markup).toContain('Why this matters\n&lt;script&gt;alert(1)&lt;/script&gt;')
    expect(markup).not.toContain('Edit purpose')
    expect(renderToStaticMarkup(<EntryNote note={null} canEdit={false} />)).toBe('')
    const emptyEditable = renderToStaticMarkup(<EntryNote note={null} canEdit />)
    expect(emptyEditable).toContain('Add purpose')
    expect(emptyEditable).not.toContain('>Purpose</h3>')
  })

  test('saves the typed draft and uses the normalized server response', async () => {
    const { calls, state, type, save } = editor(new Response('{"note":"Normalized by server"}'))
    type('  Read section two\nIt explains the decision.  ')
    await save()
    expect(calls).toEqual([{
      url: '/api/archives/personal/entries/entry-one/note', method: 'PUT',
      body: { note: 'Read section two\nIt explains the decision.' },
    }])
    expect(state.saved).toBe('Normalized by server')
    expect(state.busy).toBe(false)
  })

  test('clears a note with a blank draft', async () => {
    const { calls, state, type, save } = editor(new Response('{"note":null}'))
    type(' \n\t ')
    await save()
    expect(calls[0].body).toEqual({ note: null })
    expect(state.saved).toBeNull()
  })

  test('keeps the draft and reports a failed save without replacing the note', async () => {
    const { state, type, save } = editor(new Response('{"error":"note must not exceed 4000 characters"}', { status: 400 }))
    type('Important context')
    await save()
    expect(state.saved).toBeUndefined()
    expect(state.draft).toBe('Important context')
    expect(state.error).toBe('note must not exceed 4000 characters')
    expect(state.busy).toBe(false)
  })
})
