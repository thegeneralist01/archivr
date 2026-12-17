import { describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'

import ShortcutHelp from './ShortcutHelp'

describe('ShortcutHelp', () => {
  test('lists sequences and alternatives as keys', () => {
    const markup = renderToStaticMarkup(<ShortcutHelp signedIn onClose={() => {}} />)
    expect(markup).toContain('data-kbd-scope="help"')
    expect(markup).toContain('<kbd class="kbd">g</kbd></span><span><span class="shortcut-then"> then </span><kbd class="kbd">a</kbd>')
    expect(markup).toContain('<kbd class="kbd">⌘K</kbd>')
    expect(markup).toContain('<kbd class="kbd">Esc</kbd>')
    expect(markup).toContain('Preview the next entry')
    expect(markup).toContain('Capture')
  })

  test('hides keys guests cannot use', () => {
    const markup = renderToStaticMarkup(<ShortcutHelp signedIn={false} onClose={() => {}} />)
    expect(markup).not.toContain('>Go to<')
    expect(markup).not.toContain('Add a tag')
    expect(markup).not.toContain('>Capture<')
    expect(markup).toContain('Next item')
    expect(markup).toContain('Extend the selection down')
  })
})
