// Items of the entry list's right-click menu (EntryContextMenu.jsx). Actions
// that the keyboard also reaches carry the same key, shown as a hint and
// accepted while the menu has focus.

const SEPARATOR = { separator: true }

const plural = (n, one, many) => `${n} ${n === 1 ? one : many}`

// Local files record their source path as the original URL; only a URL with
// a scheme can be opened in a tab.
const openable = url => /^[a-z][a-z0-9+.-]*:/i.test(url ?? '')

// entry:        the row that was right-clicked
// bulkCount:    size of the multi-selection the row belongs to, or 0
// signedIn:     guests get only the read-only items
// openKind:     entryOpenKind() of the row's detail; undefined while it loads
// expanded:     true/false for a row with children, null otherwise
// originalUrlCount: selected entries with a known original URL (bulk only)
export function entryMenuItems({ entry, bulkCount = 0, signedIn, openKind, expanded = null, originalUrlCount = 0 }) {
  const groups = bulkCount >= 2
    ? bulkGroups({ bulkCount, signedIn, originalUrlCount })
    : singleGroups({ entry, signedIn, openKind, expanded })
  return groups
    .filter(group => group.length > 0)
    .flatMap((group, i) => (i === 0 ? group : [SEPARATOR, ...group]))
}

function singleGroups({ entry, signedIn, openKind, expanded }) {
  const open = [
    { id: 'open', label: openKind === 'play' ? 'Play' : 'Preview', shortcut: 'o', disabled: !openKind },
    { id: 'preview-tab', label: 'Open preview in new tab', disabled: openKind !== 'preview' },
  ]
  if (openable(entry.original_url)) open.push({ id: 'original', label: 'Open original', shortcut: 'O' })

  const copy = [{ id: 'copy-link', label: 'Copy link' }]
  if (entry.original_url) {
    copy.push({ id: 'copy-original', label: openable(entry.original_url) ? 'Copy original URL' : 'Copy original path' })
  }

  const organize = []
  if (expanded !== null) {
    organize.push(expanded
      ? { id: 'collapse', label: 'Collapse children', shortcut: 'h' }
      : { id: 'expand', label: 'Expand children', shortcut: 'l' })
  }
  if (signedIn) {
    organize.push(
      { id: 'rename', label: 'Rename', shortcut: 'e' },
      { id: 'tag', label: 'Add tag…', shortcut: 't' },
      { id: 'export', label: 'Export…' },
    )
  }

  const destroy = signedIn ? [{ id: 'delete', label: 'Delete entry', danger: true }] : []
  return [open, copy, organize, destroy]
}

function bulkGroups({ bulkCount, signedIn, originalUrlCount }) {
  const copy = [{ id: 'copy-links', label: `Copy ${plural(bulkCount, 'link', 'links')}` }]
  if (originalUrlCount > 0) {
    copy.push({ id: 'copy-originals', label: `Copy ${plural(originalUrlCount, 'original URL', 'original URLs')}` })
  }
  const organize = signedIn
    ? [
        { id: 'tag', label: 'Add tag…', shortcut: 't' },
        { id: 'export', label: `Export ${plural(bulkCount, 'entry', 'entries')}…` },
      ]
    : []
  const destroy = signedIn ? [{ id: 'delete', label: `Delete ${plural(bulkCount, 'entry', 'entries')}`, danger: true }] : []
  return [copy, organize, destroy]
}

// Shareable link that reopens the archive with the entry selected.
export function entryLink(origin, archiveId, entryUid) {
  const params = new URLSearchParams({ entry: entryUid })
  if (archiveId) params.set('archive', archiveId)
  return `${origin}/?${params}`
}
