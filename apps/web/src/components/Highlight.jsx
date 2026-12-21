import { createContext, memo, useContext, useEffect, useMemo, useRef, useState } from 'react'
import { highlightParts, termsPattern } from '../highlight'

/** Free-text terms of the active search; empty when not searching. */
export const HighlightTermsContext = createContext([])

export function useHighlightTerms() {
  return useContext(HighlightTermsContext)
}

/**
 * Renders `text` with every search-term occurrence wrapped in `<mark>`.
 * Text is rendered as React text nodes, never as HTML.
 */
export const Highlight = memo(function Highlight({ text, terms }) {
  const contextTerms = useHighlightTerms()
  const active = terms ?? contextTerms
  const parts = useMemo(() => highlightParts(text, active), [text, active])
  if (parts.length === 1 && !parts[0].match) return parts[0].text
  return parts.map((part, i) => (part.match
    ? <mark key={i} className="search-hl">{part.text}</mark>
    : part.text))
})

// Previews render text through components that cannot take <mark> elements
// (tweet entities, transcripts, long text), so they are painted with the CSS
// Custom Highlight API instead: ranges over the rendered text, no DOM changes.
const HIGHLIGHT = 'archivr-search'
const HIGHLIGHT_ACTIVE = 'archivr-search-active'
const MAX_RANGES = 2000
const SKIP_TAGS = new Set(['SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE', 'TEXTAREA', 'INPUT', 'SELECT', 'OPTION'])
const scopes = new Map()

function highlightApiAvailable() {
  return typeof CSS !== 'undefined' && !!CSS.highlights && typeof globalThis.Highlight === 'function'
}

function syncHighlights() {
  const all = new globalThis.Highlight()
  const active = new globalThis.Highlight()
  for (const scope of scopes.values()) {
    for (const range of scope.ranges) all.add(range)
    if (scope.active) active.add(scope.active)
  }
  if (all.size) CSS.highlights.set(HIGHLIGHT, all)
  else CSS.highlights.delete(HIGHLIGHT)
  if (active.size) CSS.highlights.set(HIGHLIGHT_ACTIVE, active)
  else CSS.highlights.delete(HIGHLIGHT_ACTIVE)
}

/** Ranges of every term occurrence in the text under `root`. */
export function collectRanges(root, pattern, doc = document) {
  const ranges = []
  if (!pattern || !root) return ranges
  const walker = doc.createTreeWalker(root, 4 /* NodeFilter.SHOW_TEXT */)
  for (let node = walker.nextNode(); node && ranges.length < MAX_RANGES; node = walker.nextNode()) {
    const parent = node.parentElement
    if (!parent || SKIP_TAGS.has(parent.nodeName)) continue
    // A nested scope (data-highlight-skip) paints its own matches.
    const skip = parent.closest('[data-highlight-skip]')
    if (skip && skip !== root && root.contains(skip)) continue
    const text = node.nodeValue
    for (const m of text.matchAll(pattern)) {
      const range = doc.createRange()
      range.setStart(node, m.index)
      range.setEnd(node, m.index + m[0].length)
      ranges.push(range)
      if (ranges.length >= MAX_RANGES) break
    }
  }
  return ranges
}

function scrollableAncestor(el, stop) {
  for (let node = el; node && node !== stop?.parentElement; node = node.parentElement) {
    const style = getComputedStyle(node)
    if (/(auto|scroll)/.test(style.overflowY) && node.scrollHeight > node.clientHeight) return node
  }
  return null
}

/** Scrolls the range into view inside its nearest scroll container (`stop` bounds the search). */
function revealRange(range, stop) {
  const holder = range.startContainer.parentElement
  if (!holder) return
  const scroller = scrollableAncestor(holder, stop)
  if (!scroller) {
    if (!stop) holder.scrollIntoView?.({ block: 'center' })
    return
  }
  const rect = range.getBoundingClientRect()
  const box = scroller.getBoundingClientRect()
  if (rect.top >= box.top + 8 && rect.bottom <= box.bottom - 8) return
  scroller.scrollTop += rect.top - box.top - box.height / 3
}

/**
 * Paints search-term matches under `containerRef` and tracks the current one.
 * Re-scans when the content changes (data loading in after render). With
 * `contained`, scrolling stays inside the container (a rail section must not
 * scroll the rail). Returns `{ count, index, step }` for a MatchNav.
 */
export function useRangeHighlight(containerRef, { extraTerms = [], contained = false } = {}) {
  const contextTerms = useHighlightTerms()
  const extraKey = extraTerms.filter(Boolean).join('\n')
  const terms = useMemo(
    () => [...contextTerms, ...(extraKey ? extraKey.split('\n') : [])],
    [contextTerms, extraKey],
  )
  const [state, setState] = useState({ count: 0, index: -1 })
  const scopeRef = useRef(null)

  useEffect(() => {
    const root = containerRef.current
    const pattern = termsPattern(terms)
    if (!root || !pattern || !highlightApiAvailable()) {
      setState({ count: 0, index: -1 })
      return undefined
    }
    const key = {}
    const scope = { ranges: [], active: null, index: -1, root, contained }
    scopeRef.current = scope
    scopes.set(key, scope)
    let frame = 0
    let revealed = false
    const scan = () => {
      frame = 0
      scope.ranges = collectRanges(root, pattern)
      scope.index = scope.ranges.length ? Math.min(Math.max(scope.index, 0), scope.ranges.length - 1) : -1
      scope.active = scope.index >= 0 ? scope.ranges[scope.index] : null
      syncHighlights()
      setState({ count: scope.ranges.length, index: scope.index })
      if (!revealed && scope.active) {
        revealed = true
        revealRange(scope.active, contained ? root : null)
      }
    }
    scan()
    const observer = new MutationObserver(() => {
      if (!frame) frame = requestAnimationFrame(scan)
    })
    observer.observe(root, { childList: true, subtree: true, characterData: true })
    return () => {
      observer.disconnect()
      if (frame) cancelAnimationFrame(frame)
      scopes.delete(key)
      scopeRef.current = null
      syncHighlights()
    }
  }, [containerRef, terms, contained])

  const step = delta => {
    const scope = scopeRef.current
    if (!scope || !scope.ranges.length) return
    const total = scope.ranges.length
    scope.index = (((scope.index + delta) % total) + total) % total
    scope.active = scope.ranges[scope.index]
    syncHighlights()
    setState({ count: total, index: scope.index })
    revealRange(scope.active, scope.contained ? scope.root : null)
  }

  return { ...state, step }
}

/** "2 of 9 ‹ ›" — moves between search matches. Renders nothing without matches. */
export function MatchNav({ count, index, onStep, className = '' }) {
  if (!count) return null
  return (
    <div className={`match-nav ${className}`.trim()} role="group" aria-label="Search matches" data-highlight-skip="">
      <span className="match-nav__count" aria-live="polite">
        {index + 1} of {count >= MAX_RANGES ? `${MAX_RANGES}+` : count}
      </span>
      <button type="button" className="match-nav__btn" onClick={() => onStep(-1)} aria-label="Previous match" title="Previous match">‹</button>
      <button type="button" className="match-nav__btn" onClick={() => onStep(1)} aria-label="Next match" title="Next match">›</button>
    </div>
  )
}
