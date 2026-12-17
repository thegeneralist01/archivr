// Keyboard shortcuts. One keymap drives both the global handler in App.jsx and
// the help overlay (ShortcutHelp.jsx), so the two cannot drift apart.
//
// Scopes say where a binding applies:
//   archive: the entry list (Archive view)
//   list:    the Tags, Collections and Runs lists
//   view:    any other view (Settings, Admin)
//   preview: the preview modal
//   help:    the shortcut help overlay
// `global` applies in archive, list and view, but not inside a modal.

export const NAV_VIEWS = ['archive', 'tags', 'collections', 'runs', 'admin', 'settings']

const GLOBAL_SCOPES = new Set(['archive', 'list', 'view'])

// Bindings whose `auth` is true need a signed-in user (guests have no nav or Capture).
export const SHORTCUTS = [
  { section: 'General', keys: ['?'], action: 'help', scopes: ['global', 'preview', 'help'], label: 'Show or hide keyboard shortcuts' },
  { section: 'General', keys: ['/'], action: 'search', scopes: ['global'], label: 'Search the archive', also: '⌘K' },
  { section: 'General', keys: ['c'], action: 'capture', scopes: ['global'], label: 'Capture', auth: true },
  { section: 'General', keys: ['Escape'], action: 'escape', scopes: ['global', 'help'], label: 'Leave the search box, clear the selection, or close' },

  { section: 'Go to', keys: ['g', 'a'], action: 'view:archive', scopes: ['global'], label: 'Archive', auth: true },
  { section: 'Go to', keys: ['g', 't'], action: 'view:tags', scopes: ['global'], label: 'Tags', auth: true },
  { section: 'Go to', keys: ['g', 'c'], action: 'view:collections', scopes: ['global'], label: 'Collections', auth: true },
  { section: 'Go to', keys: ['g', 'r'], action: 'view:runs', scopes: ['global'], label: 'Runs', auth: true },
  { section: 'Go to', keys: ['g', 'd'], action: 'view:admin', scopes: ['global'], label: 'Admin', auth: true },
  { section: 'Go to', keys: ['g', 's'], action: 'view:settings', scopes: ['global'], label: 'Settings', auth: true },
  { section: 'Go to', keys: ['H'], action: 'view:prev', scopes: ['global'], label: 'Previous section', auth: true },
  { section: 'Go to', keys: ['L'], action: 'view:next', scopes: ['global'], label: 'Next section', auth: true },
  { section: 'Go to', keys: ['['], action: 'tab:prev', scopes: ['global'], label: 'Previous tab (Settings, Admin)', auth: true },
  { section: 'Go to', keys: [']'], action: 'tab:next', scopes: ['global'], label: 'Next tab (Settings, Admin)', auth: true },

  { section: 'Lists', keys: ['j'], action: 'down', scopes: ['archive', 'list'], label: 'Next item' },
  { section: 'Lists', keys: ['k'], action: 'up', scopes: ['archive', 'list'], label: 'Previous item' },
  { section: 'Lists', keys: ['g', 'g'], action: 'first', scopes: ['archive', 'list'], label: 'First item' },
  { section: 'Lists', keys: ['G'], action: 'last', scopes: ['archive', 'list'], label: 'Last item' },
  { section: 'Lists', keys: ['l'], action: 'expand', scopes: ['archive', 'list'], label: 'Expand, or move into the children' },
  { section: 'Lists', keys: ['h'], action: 'collapse', scopes: ['archive', 'list'], label: 'Collapse, or move to the parent' },
  { section: 'Lists', keys: ['o'], action: 'open', scopes: ['archive', 'list'], label: 'Open: preview or play an entry, activate an item' },

  { section: 'Entries', keys: ['J'], action: 'extend:down', scopes: ['archive'], label: 'Extend the selection down' },
  { section: 'Entries', keys: ['K'], action: 'extend:up', scopes: ['archive'], label: 'Extend the selection up' },
  { section: 'Entries', keys: ['O'], action: 'original', scopes: ['archive', 'preview'], label: 'Open the original URL in a new tab' },
  { section: 'Entries', keys: ['t'], action: 'tag', scopes: ['archive'], label: 'Add a tag', auth: true },
  { section: 'Entries', keys: ['e'], action: 'rename', scopes: ['archive'], label: 'Rename', auth: true },

  { section: 'Preview', keys: ['j'], action: 'down', scopes: ['preview'], label: 'Preview the next entry' },
  { section: 'Preview', keys: ['k'], action: 'up', scopes: ['preview'], label: 'Preview the previous entry' },
  { section: 'Preview', keys: ['q'], action: 'close', scopes: ['preview', 'help'], label: 'Close', also: 'Esc' },
]

export const SHORTCUT_SECTIONS = [...new Set(SHORTCUTS.map(s => s.section))]

// Milliseconds a `g` prefix waits for its second key.
export const SEQUENCE_TIMEOUT_MS = 1500

function appliesIn(shortcut, scope) {
  return shortcut.scopes.includes(scope) || (shortcut.scopes.includes('global') && GLOBAL_SCOPES.has(scope))
}

function sameKeys(a, b) {
  return a.length === b.length && a.every((k, i) => k === b[i])
}

// Resolve a key press against the keymap. `pending` is the first key of an
// unfinished sequence or null. Returns { action, pending }: an action to run,
// or a new pending prefix, or neither (the key is not bound here).
export function resolveShortcut(pending, key, scope, { signedIn = true } = {}) {
  const candidates = SHORTCUTS.filter(s => appliesIn(s, scope) && (signedIn || !s.auth))
  if (pending) {
    const hit = candidates.find(s => sameKeys(s.keys, [pending, key]))
    return { action: hit?.action ?? null, pending: null }
  }
  const hit = candidates.find(s => sameKeys(s.keys, [key]))
  if (hit) return { action: hit.action, pending: null }
  if (candidates.some(s => s.keys.length === 2 && s.keys[0] === key)) return { action: null, pending: key }
  return { action: null, pending: null }
}

const TEXT_INPUT_TYPES = new Set(['', 'text', 'search', 'email', 'url', 'password', 'tel', 'number', 'date', 'datetime-local', 'month', 'time', 'week'])

// True when keys typed at `el` are text input, so letter shortcuts must not fire.
export function isEditableTarget(el) {
  if (!el) return false
  if (el.isContentEditable) return true
  const tag = el.tagName
  if (tag === 'TEXTAREA' || tag === 'SELECT') return true
  if (tag !== 'INPUT') return false
  return TEXT_INPUT_TYPES.has((el.getAttribute?.('type') ?? '').toLowerCase())
}

// Next index in a list of `length` items, clamped. From no current item
// (index -1), moving down starts at the top and moving up at the bottom.
export function stepIndex(length, index, delta) {
  if (length === 0) return -1
  if (index < 0) return delta > 0 ? 0 : length - 1
  return Math.min(length - 1, Math.max(0, index + delta))
}

// Neighbour of `current` in `list`, wrapping around. Unknown `current` starts at the first item.
export function cycle(list, current, delta) {
  const index = list.indexOf(current)
  if (index === -1) return list[0]
  return list[(index + delta + list.length) % list.length]
}

const KEY_LABELS = { Escape: 'Esc' }

export function keyLabel(key) {
  return KEY_LABELS[key] ?? key
}
