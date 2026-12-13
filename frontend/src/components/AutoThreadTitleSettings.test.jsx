import { describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import AutoThreadTitleSettings, { addProvider, moveProvider, removeProvider } from './AutoThreadTitleSettings.jsx'

const OPTIONS = [
  ['anthropic_http', 'Anthropic API'],
  ['openai_compatible', 'OpenAI-compatible API'],
  ['claude_cli', 'Claude CLI'],
  ['codex_cli', 'Codex CLI'],
]

const render = props => renderToStaticMarkup(
  <AutoThreadTitleSettings options={OPTIONS} onChange={() => {}} {...props} />,
)

describe('provider list helpers', () => {
  test('moveProvider reorders and clamps at both ends', () => {
    const list = ['a', 'b', 'c']
    expect(moveProvider(list, 2, 0)).toEqual(['c', 'a', 'b'])
    expect(moveProvider(list, 0, 1)).toEqual(['b', 'a', 'c'])
    expect(moveProvider(list, 0, 5)).toEqual(['b', 'c', 'a'])
    expect(moveProvider(list, 0, -1)).toBe(list)
    expect(moveProvider(list, 2, 3)).toBe(list)
    expect(list).toEqual(['a', 'b', 'c'])
  })

  test('addProvider keeps providers unique', () => {
    expect(addProvider(['a'], 'b')).toEqual(['a', 'b'])
    const list = ['a', 'b']
    expect(addProvider(list, 'a')).toBe(list)
    expect(addProvider(list, '')).toBe(list)
  })

  test('removeProvider drops only that provider', () => {
    expect(removeProvider(['a', 'b', 'c'], 'b')).toEqual(['a', 'c'])
  })
})

describe('AutoThreadTitleSettings', () => {
  test('renders providers in saved priority order with edge arrows disabled', () => {
    const markup = render({ enabled: true, providers: ['codex_cli', 'anthropic_http', 'claude_cli'] })
    const labels = [...markup.matchAll(/auto-title-provider__label">([^<]+)</g)].map(m => m[1])
    expect(labels).toEqual(['Codex CLI', 'Anthropic API', 'Claude CLI'])
    expect(markup).toMatch(/<button[^>]*aria-label="Move Codex CLI up"[^>]*disabled=""/)
    expect(markup).not.toMatch(/<button[^>]*aria-label="Move Codex CLI down"[^>]*disabled=""/)
    expect(markup).toMatch(/<button[^>]*aria-label="Move Claude CLI down"[^>]*disabled=""/)
    expect(markup).toContain('draggable="true"')
    expect(markup).toMatch(/<input type="checkbox" checked=""/)
  })

  test('offers only providers not yet in the list', () => {
    const markup = render({ enabled: false, providers: ['claude_cli'] })
    const offered = [...markup.matchAll(/<option value="([^"]+)"/g)].map(m => m[1])
    expect(offered).toEqual(['anthropic_http', 'openai_compatible', 'codex_cli'])
    expect(markup).not.toMatch(/<input type="checkbox" checked=""/)
  })

  test('hides the add control once every provider is listed', () => {
    const markup = render({ enabled: true, providers: OPTIONS.map(([kind]) => kind) })
    expect(markup).not.toContain('<select')
  })

  test('warns when enabled without any provider', () => {
    expect(render({ enabled: true, providers: [] })).toContain('Add at least one provider')
    expect(render({ enabled: false, providers: [] })).not.toContain('Add at least one provider')
  })
})
