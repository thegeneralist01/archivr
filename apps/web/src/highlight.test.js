import { describe, expect, test } from 'bun:test'
import { highlightParts, matchFieldLabel, matchRanges, searchTerms, termsQuery } from './highlight'

describe('searchTerms', () => {
  test('keeps free-text words and quoted phrases, drops prefix filters', () => {
    expect(searchTerms('  Rust "borrow  checker" source:youtube rust after:2025-01-01 c++ '))
      .toEqual(['Rust', 'borrow checker', 'c++'])
  })

  test('treats an unclosed quote as plain words and ignores empty phrases', () => {
    expect(searchTerms('open "quote words')).toEqual(['open', 'quote', 'words'])
    expect(searchTerms('"" ')).toEqual([])
    expect(searchTerms('')).toEqual([])
  })

  test('round-trips through termsQuery', () => {
    const terms = ['kelp', 'sea otter']
    expect(termsQuery(terms)).toBe('kelp "sea otter"')
    expect(searchTerms(termsQuery(terms))).toEqual(terms)
  })
})

describe('highlightParts', () => {
  test('marks every case-insensitive occurrence of every term', () => {
    expect(highlightParts('Kelp forests and KELP beds', ['kelp', 'beds'])).toEqual([
      { text: 'Kelp', match: true },
      { text: ' forests and ', match: false },
      { text: 'KELP', match: true },
      { text: ' ', match: false },
      { text: 'beds', match: true },
    ])
  })

  test('prefers the longest term where terms overlap', () => {
    expect(highlightParts('rustacean', ['rust', 'rustacean'])).toEqual([{ text: 'rustacean', match: true }])
  })

  test('treats regex characters in terms literally', () => {
    expect(highlightParts('a+b (c) a.b', ['a.b', '(c)'])).toEqual([
      { text: 'a+b ', match: false },
      { text: '(c)', match: true },
      { text: ' ', match: false },
      { text: 'a.b', match: true },
    ])
  })

  test('returns the text unchanged without terms or matches', () => {
    expect(highlightParts('plain', [])).toEqual([{ text: 'plain', match: false }])
    expect(highlightParts('plain', ['zzz'])).toEqual([{ text: 'plain', match: false }])
    expect(highlightParts(null, ['a'])).toEqual([{ text: '', match: false }])
  })
})

test('matchRanges reports offsets and respects the limit', () => {
  expect(matchRanges('ab ab ab', ['ab'])).toEqual([[0, 2], [3, 5], [6, 8]])
  expect(matchRanges('ab ab ab', ['ab'], 2)).toHaveLength(2)
})

test('matchFieldLabel names the field for the entry kind', () => {
  expect(matchFieldLabel({ field: 'content' }, 'tweet_thread')).toBe('Thread')
  expect(matchFieldLabel({ field: 'content' }, 'tweet_trace')).toBe('Trace')
  expect(matchFieldLabel({ field: 'content' }, 'document')).toBe('Text')
  expect(matchFieldLabel({ field: 'content' }, 'page')).toBe('Page')
  expect(matchFieldLabel({ field: 'transcript' }, 'video')).toBe('Transcript')
  expect(matchFieldLabel({ field: 'summary' }, 'page')).toBe('Summary')
})
