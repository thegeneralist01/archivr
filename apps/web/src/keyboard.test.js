import { describe, expect, test } from 'bun:test'
import { SHORTCUTS, cycle, isEditableTarget, resolveShortcut, stepIndex } from './keyboard'

describe('resolveShortcut', () => {
  test('maps list movement per scope', () => {
    expect(resolveShortcut(null, 'j', 'archive')).toEqual({ action: 'down', pending: null })
    expect(resolveShortcut(null, 'k', 'list')).toEqual({ action: 'up', pending: null })
    expect(resolveShortcut(null, 'j', 'preview')).toEqual({ action: 'down', pending: null })
    expect(resolveShortcut(null, 'J', 'archive').action).toBe('extend:down')
    expect(resolveShortcut(null, 'J', 'list').action).toBeNull()
    expect(resolveShortcut(null, 'j', 'view').action).toBeNull()
  })

  test('g starts a sequence that the second key completes or cancels', () => {
    expect(resolveShortcut(null, 'g', 'archive')).toEqual({ action: null, pending: 'g' })
    expect(resolveShortcut('g', 'g', 'archive').action).toBe('first')
    expect(resolveShortcut('g', 't', 'list').action).toBe('view:tags')
    expect(resolveShortcut('g', 's', 'view').action).toBe('view:settings')
    expect(resolveShortcut('g', 'x', 'archive')).toEqual({ action: null, pending: null })
    expect(resolveShortcut('g', 'g', 'view').action).toBeNull()
  })

  test('global keys stay out of the preview, and the help overlay only closes', () => {
    expect(resolveShortcut(null, '/', 'preview').action).toBeNull()
    expect(resolveShortcut(null, 'g', 'preview')).toEqual({ action: null, pending: null })
    expect(resolveShortcut(null, 'q', 'preview').action).toBe('close')
    expect(resolveShortcut(null, 'Escape', 'preview').action).toBeNull()
    for (const key of ['?', 'q', 'Escape']) {
      expect(['help', 'close', 'escape']).toContain(resolveShortcut(null, key, 'help').action)
    }
    for (const key of ['j', '/', 'c', 'g', 'L']) {
      expect(resolveShortcut(null, key, 'help').action).toBeNull()
    }
  })

  test('guests get no navigation, capture or editing keys', () => {
    for (const key of ['c', 'H', 'L', 't', 'e']) {
      expect(resolveShortcut(null, key, 'archive', { signedIn: false }).action).toBeNull()
    }
    expect(resolveShortcut('g', 'a', 'archive', { signedIn: false }).action).toBeNull()
    expect(resolveShortcut('g', 'g', 'archive', { signedIn: false }).action).toBe('first')
    expect(resolveShortcut(null, 'o', 'archive', { signedIn: false }).action).toBe('open')
  })

  test('no two bindings share keys within a scope', () => {
    for (const scope of ['archive', 'list', 'view', 'preview', 'help']) {
      const seen = new Set()
      for (const s of SHORTCUTS) {
        const applies = s.scopes.includes(scope) || (s.scopes.includes('global') && ['archive', 'list', 'view'].includes(scope))
        if (!applies) continue
        const id = s.keys.join(' ')
        expect(seen.has(id)).toBe(false)
        seen.add(id)
      }
    }
  })
})

describe('isEditableTarget', () => {
  const el = (tagName, attrs = {}, extra = {}) => ({ tagName, getAttribute: name => attrs[name] ?? null, ...extra })

  test('text fields and content-editable elements take letters', () => {
    expect(isEditableTarget(el('INPUT'))).toBe(true)
    expect(isEditableTarget(el('INPUT', { type: 'search' }))).toBe(true)
    expect(isEditableTarget(el('INPUT', { type: 'NUMBER' }))).toBe(true)
    expect(isEditableTarget(el('TEXTAREA'))).toBe(true)
    expect(isEditableTarget(el('SELECT'))).toBe(true)
    expect(isEditableTarget(el('DIV', {}, { isContentEditable: true }))).toBe(true)
  })

  test('buttons, checkboxes and rows do not', () => {
    expect(isEditableTarget(el('INPUT', { type: 'checkbox' }))).toBe(false)
    expect(isEditableTarget(el('INPUT', { type: 'radio' }))).toBe(false)
    expect(isEditableTarget(el('BUTTON'))).toBe(false)
    expect(isEditableTarget(el('DIV'))).toBe(false)
    expect(isEditableTarget(null)).toBe(false)
  })
})

describe('stepIndex and cycle', () => {
  test('stepIndex clamps and enters from either end', () => {
    expect(stepIndex(3, -1, 1)).toBe(0)
    expect(stepIndex(3, -1, -1)).toBe(2)
    expect(stepIndex(3, 2, 1)).toBe(2)
    expect(stepIndex(3, 0, -1)).toBe(0)
    expect(stepIndex(3, 1, 1)).toBe(2)
    expect(stepIndex(0, -1, 1)).toBe(-1)
  })

  test('cycle wraps and starts at the first item when the current one is unknown', () => {
    const views = ['archive', 'tags', 'settings']
    expect(cycle(views, 'settings', 1)).toBe('archive')
    expect(cycle(views, 'archive', -1)).toBe('settings')
    expect(cycle(views, 'tags', 1)).toBe('settings')
    expect(cycle(views, 'missing', 1)).toBe('archive')
  })
})
