import { describe, expect, test } from 'bun:test'
import { entryLink, entryMenuItems } from './entryMenu'
import { SHORTCUTS } from './keyboard'

const entry = { entry_uid: 'ent_1', title: 'A page', original_url: 'https://example.com/a' }
const ids = items => items.map(i => (i.separator ? '|' : i.id))

describe('entryMenuItems', () => {
  test('signed-in single entry: open, copy, organize, delete groups', () => {
    const items = entryMenuItems({ entry, signedIn: true, openKind: 'preview', expanded: null })
    expect(ids(items)).toEqual([
      'open', 'preview-tab', 'original', '|',
      'copy-link', 'copy-original', '|',
      'rename', 'tag', 'export', '|',
      'delete',
    ])
    expect(items.find(i => i.id === 'delete').danger).toBe(true)
  })

  test('a local file offers its source path to copy, not to open', () => {
    const items = entryMenuItems({ entry: { entry_uid: 'ent_3', original_url: 'notes/a.txt' }, signedIn: false, openKind: 'preview' })
    expect(ids(items)).not.toContain('original')
    expect(items.find(i => i.id === 'copy-original').label).toBe('Copy original path')
  })

  test('guests get read-only items without dangling separators', () => {
    const items = entryMenuItems({ entry: { entry_uid: 'ent_2' }, signedIn: false, openKind: null })
    expect(ids(items)).toEqual(['open', 'preview-tab', '|', 'copy-link'])
  })

  test('open waits for the detail and follows what opening does', () => {
    const loading = entryMenuItems({ entry, signedIn: true, openKind: undefined })
    expect(loading.find(i => i.id === 'open')).toMatchObject({ label: 'Preview', disabled: true })
    const audio = entryMenuItems({ entry, signedIn: true, openKind: 'play' })
    expect(audio.find(i => i.id === 'open')).toMatchObject({ label: 'Play', disabled: false })
    expect(audio.find(i => i.id === 'preview-tab').disabled).toBe(true)
  })

  test('rows with children offer expand or collapse', () => {
    expect(ids(entryMenuItems({ entry, signedIn: false, openKind: null, expanded: false }))).toContain('expand')
    expect(ids(entryMenuItems({ entry, signedIn: false, openKind: null, expanded: true }))).toContain('collapse')
  })

  test('a multi-selection gets bulk items with counts', () => {
    const items = entryMenuItems({ entry, bulkCount: 3, signedIn: true, originalUrlCount: 1 })
    expect(ids(items)).toEqual(['copy-links', 'copy-originals', '|', 'tag', 'export', '|', 'delete'])
    expect(items.map(i => i.label).filter(Boolean)).toEqual([
      'Copy 3 links', 'Copy 1 original URL', 'Add tag…', 'Export 3 entries…', 'Delete 3 entries',
    ])
    expect(ids(entryMenuItems({ entry, bulkCount: 2, signedIn: false, originalUrlCount: 0 }))).toEqual(['copy-links'])
  })

  test('shortcut hints are the keys the entry list binds to the same action', () => {
    const actionOf = { open: 'open', original: 'original', rename: 'rename', tag: 'tag', expand: 'expand', collapse: 'collapse' }
    const items = [
      ...entryMenuItems({ entry, signedIn: true, openKind: 'preview', expanded: false }),
      ...entryMenuItems({ entry, signedIn: true, openKind: 'preview', expanded: true }),
    ].filter(i => i.shortcut)
    expect(items.length).toBeGreaterThan(0)
    for (const item of items) {
      const binding = SHORTCUTS.find(s => s.action === actionOf[item.id] && s.scopes.includes('archive'))
      expect(binding?.keys).toEqual([item.shortcut])
    }
  })
})

describe('entryLink', () => {
  test('reopens the archive with the entry selected', () => {
    expect(entryLink('https://arch.example', 'main', 'ent_1')).toBe('https://arch.example/?entry=ent_1&archive=main')
  })
})
