// Search-term highlighting shared by the result list, the rail and the previews.
// The server matches every free-text term case-insensitively as a substring
// (`archivr-core` `search_index::search_terms`); these helpers mirror that split
// so what is highlighted is what matched.

const PREFIXES = new Set(['source', 'type', 'url', 'title', 'after', 'before', 'tag'])
const MAX_TERMS = 8

/**
 * Free-text terms of a search query: whitespace-separated words and
 * "double quoted" phrases, without `prefix:value` filters, deduplicated
 * case-insensitively.
 */
export function searchTerms(query) {
  if (!query) return []
  const free = query
    .split(/\s+/)
    .filter(token => {
      const colon = token.indexOf(':')
      return colon === -1 || !PREFIXES.has(token.slice(0, colon))
    })
    .join(' ')
  const terms = []
  const push = raw => {
    const term = raw.split(/\s+/).filter(Boolean).join(' ')
    if (term && terms.length < MAX_TERMS && !terms.some(t => t.toLowerCase() === term.toLowerCase())) {
      terms.push(term)
    }
  }
  let rest = free
  for (;;) {
    const open = rest.indexOf('"')
    if (open === -1) break
    rest.slice(0, open).split(/\s+/).forEach(push)
    const after = rest.slice(open + 1)
    const close = after.indexOf('"')
    if (close === -1) {
      rest = after
      break
    }
    push(after.slice(0, close))
    rest = after.slice(close + 1)
  }
  rest.split(/\s+/).forEach(push)
  return terms
}

/** The query string that `searchTerms` turns back into `terms`. */
export function termsQuery(terms) {
  return (terms || []).map(t => (/\s/.test(t) ? `"${t}"` : t)).join(' ')
}

/** A global, case-insensitive pattern matching any term (longest first), or null. */
export function termsPattern(terms) {
  const parts = (terms || [])
    .map(t => (typeof t === 'string' ? t.trim() : ''))
    .filter(Boolean)
    .sort((a, b) => b.length - a.length)
    .map(t => t.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'))
  return parts.length ? new RegExp(parts.join('|'), 'gi') : null
}

/**
 * Splits `text` into `{ text, match }` parts around every occurrence of any term.
 * Returns a single unmatched part when nothing matches.
 */
export function highlightParts(text, terms) {
  const value = text == null ? '' : String(text)
  const pattern = termsPattern(terms)
  if (!pattern || !value) return [{ text: value, match: false }]
  const parts = []
  let last = 0
  for (const m of value.matchAll(pattern)) {
    if (m.index > last) parts.push({ text: value.slice(last, m.index), match: false })
    parts.push({ text: m[0], match: true })
    last = m.index + m[0].length
  }
  if (last < value.length) parts.push({ text: value.slice(last), match: false })
  return parts.length ? parts : [{ text: value, match: false }]
}

/** Text ranges `[start, end)` of every term occurrence in `text`. */
export function matchRanges(text, terms, limit = 2000) {
  const pattern = termsPattern(terms)
  if (!pattern || !text) return []
  const ranges = []
  for (const m of text.matchAll(pattern)) {
    ranges.push([m.index, m.index + m[0].length])
    if (ranges.length >= limit) break
  }
  return ranges
}

/** Rail and list label for the field a content match came from. */
export function matchFieldLabel(match, entityKind) {
  if (match?.field === 'transcript') return 'Transcript'
  if (match?.field === 'summary') return 'Summary'
  if (match?.field === 'note') return 'Note'
  if (entityKind === 'tweet') return 'Post'
  if (entityKind === 'tweet_thread') return 'Thread'
  if (entityKind === 'tweet_trace') return 'Trace'
  if (entityKind === 'document') return 'Text'
  return 'Page'
}
