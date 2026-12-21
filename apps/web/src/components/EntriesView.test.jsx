import { describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'

const originalWindow = globalThis.window
globalThis.window = { fetch: globalThis.fetch }
const { default: EntriesView, findRange, flattenEntries } = await import('./EntriesView.jsx')
globalThis.window = originalWindow

const makeEntry = (i, overrides = {}) => ({
  entry_uid: `e${i}`,
  title: `Entry ${i}`,
  source_kind: 'web',
  entity_kind: 'page',
  archived_at: '2026-12-20T00:00:00Z',
  original_url: `https://example.com/${i}`,
  child_count: 0,
  total_artifact_bytes: 0,
  cached_bytes: 0,
  cacheable_bytes: 0,
  ...overrides,
})

describe('EntriesView virtualization', () => {
  test('initial render only mounts the first window of a large list', () => {
    const entries = Array.from({ length: 120 }, (_, i) => makeEntry(i))
    const markup = renderToStaticMarkup(
      <EntriesView entries={entries} selectedUids={new Set()} onRowClick={() => {}} archiveId="main" />,
    )
    expect(markup.match(/class="entry-row-outer/g)).toHaveLength(40)
    expect(markup).toContain('data-entry-uid="e0"')
    expect(markup).not.toContain('data-entry-uid="e119"')
    expect(markup).toContain('position:absolute')
  })

  test('flattens roots and only the children of expanded rows', () => {
    const entries = [makeEntry(1), makeEntry(2)]
    const child = makeEntry(3, { title: 'Child 3' })
    const flat = flattenEntries(entries, new Set(['e1']), new Map([['e1', [child]]]))
    expect(flat.map(item => item.entry.entry_uid)).toEqual(['e1', 'e3', 'e2'])
    expect(flat[1].parentUid).toBe('e1')
    expect(flat[2].parentUid).toBeNull()
  })

  test('findRange selects rows intersecting the overscan window', () => {
    const rows = Array.from({ length: 10 }, (_, i) => ({ top: i * 40, height: 40 }))
    expect(findRange(rows, 0, 100)).toEqual([0, 3])
    expect(findRange(rows, 100, 160)).toEqual([2, 4])
    expect(findRange([], 0, 100)).toEqual([0, 0])
  })
})
