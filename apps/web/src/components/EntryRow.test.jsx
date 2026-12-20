import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'

const originalWindow = globalThis.window
globalThis.window = { fetch: globalThis.fetch }
const { default: EntryRow } = await import('./EntryRow.jsx')
const { HighlightTermsContext } = await import('./Highlight.jsx')
globalThis.window = originalWindow

const entry = {
  entry_uid: 'e1',
  title: 'Physics playlist',
  source_kind: 'youtube',
  entity_kind: 'playlist',
  archived_at: '2026-12-20T00:00:00Z',
  original_url: null,
  child_count: 0,
  total_artifact_bytes: 0,
  cached_bytes: 0,
  cacheable_bytes: 0,
  matches: [
    { field: 'transcript', snippet: '…the orbital mechanics lecture…', count: 3, child_entry_uid: 'c1', child_title: 'Episode 3' },
  ],
}

test('a search result shows where its contents matched, highlighted', () => {
  const markup = renderToStaticMarkup(
    <HighlightTermsContext.Provider value={['orbital', 'physics']}>
      <EntryRow entry={entry} archiveId="main" rowIndex={0} onRowClick={() => {}} />
    </HighlightTermsContext.Provider>,
  )
  expect(markup).toContain('<mark class="search-hl">Physics</mark> playlist')
  expect(markup).toContain('Transcript · 3')
  expect(markup).toContain(' in Episode 3')
  expect(markup).toContain('…the <mark class="search-hl">orbital</mark> mechanics lecture…')
})

test('a row without matches keeps its plain title line', () => {
  const markup = renderToStaticMarkup(
    <EntryRow entry={{ ...entry, matches: undefined }} archiveId="main" rowIndex={0} onRowClick={() => {}} />,
  )
  expect(markup).not.toContain('entry-matches')
  expect(markup).not.toContain('entry-title-line')
  expect(markup).toContain('<span class="entry-title">Physics playlist</span>')
})
