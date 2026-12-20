import { describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { Highlight, HighlightTermsContext, MatchNav } from './Highlight'

describe('Highlight', () => {
  test('wraps matches in mark and escapes the archived text', () => {
    expect(renderToStaticMarkup(<Highlight text={'<img src=x onerror=alert(1)> Rust'} terms={['rust', 'img']} />))
      .toBe('&lt;<mark class="search-hl">img</mark> src=x onerror=alert(1)&gt; <mark class="search-hl">Rust</mark>')
  })

  test('uses the active search terms from context', () => {
    const markup = renderToStaticMarkup(
      <HighlightTermsContext.Provider value={['otter']}>
        <Highlight text="Sea Otter facts" />
      </HighlightTermsContext.Provider>,
    )
    expect(markup).toBe('Sea <mark class="search-hl">Otter</mark> facts')
    expect(renderToStaticMarkup(<Highlight text="Sea Otter facts" />)).toBe('Sea Otter facts')
  })
})

test('MatchNav shows the current match and hides without matches', () => {
  expect(renderToStaticMarkup(<MatchNav count={0} index={-1} onStep={() => {}} />)).toBe('')
  const markup = renderToStaticMarkup(<MatchNav count={9} index={1} onStep={() => {}} />)
  expect(markup).toContain('2 of 9')
  expect(markup).toContain('aria-label="Next match"')
})
