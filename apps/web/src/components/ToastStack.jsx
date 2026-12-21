import { useCallback, useEffect, useRef, useState } from 'react'

const TOAST_TTLS = {
  success: 3200,
  info: 6000,
  warning: 6000,
  error: 6000,
}
const EXIT_FALLBACK_MS = 600

export default function ToastStack({ toasts, onDismiss, onIgnoreUblock }) {
  if (!toasts.length) return null
  return (
    <div className="toast-stack" role="log" aria-live="polite" aria-label="Notifications">
      {toasts.map(t => (
        <Toast key={t.id} toast={t} onDismiss={onDismiss} onIgnoreUblock={onIgnoreUblock} />
      ))}
    </div>
  )
}

// For URLs: show hostname/…/tail (drops protocol + middle path, keeps domain + identifier).
// For shorthands (yt:, x:, etc.): keep the tail since it's the whole identifier.
// CSS text-overflow:ellipsis on .toast-locator handles any remaining overflow.
function shortLocator(locator) {
  if (!locator) return null
  if (locator.length <= 52) return locator
  try {
    const { hostname, pathname, search } = new URL(locator)
    const segments = pathname.split('/').filter(Boolean)
    const tail = (segments[segments.length - 1] ?? '') + search
    const candidate = tail ? `${hostname}/\u2026/${tail}` : hostname
    return candidate.length <= 56 ? candidate : candidate.slice(0, 53) + '\u2026'
  } catch {
    return '\u2026' + locator.slice(-51)
  }
}

function DismissCross() {
  return (
    <svg width="10" height="10" viewBox="0 0 10 10" fill="none" aria-hidden="true">
      <path d="M1.5 1.5L8.5 8.5M8.5 1.5L1.5 8.5" stroke="currentColor" strokeWidth="1" strokeLinecap="round" />
    </svg>
  )
}

function ChevronDown() {
  return (
    <svg width="10" height="10" viewBox="0 0 10 10" fill="none" aria-hidden="true">
      <path d="M2 3.5L5 6.5L8 3.5" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  )
}

function Toast({ toast, onDismiss, onIgnoreUblock }) {
  const type = toast.type === 'success' || toast.type === 'warning' || toast.type === 'error' || toast.type === 'info'
    ? toast.type
    : 'error'
  const ttl = TOAST_TTLS[type]
  const hasDetail = (type === 'warning' || type === 'error' || type === 'info') && Boolean(toast.text)

  const [expanded, setExpanded] = useState(false)
  const [pressSeq, setPressSeq] = useState(0)
  const [hovered, setHovered] = useState(false)
  const [focused, setFocused] = useState(false)
  const [leaving, setLeaving] = useState(false)

  const remainingRef = useRef(ttl)
  const startedAtRef = useRef(null)
  const dismissedRef = useRef(false)

  const paused = expanded || hovered || focused

  const finishDismiss = useCallback(() => {
    if (dismissedRef.current) return
    dismissedRef.current = true
    onDismiss(toast.id)
  }, [onDismiss, toast.id])

  const beginLeave = useCallback(() => {
    setLeaving(true)
  }, [])

  const toggleExpanded = useCallback(() => {
    if (leaving) return
    setPressSeq(s => s + 1)
    setExpanded(v => !v)
  }, [leaving])

  // Auto-dismiss after per-type TTL; pauses on hover, focus within, or expanded detail and resumes with remaining ms.
  useEffect(() => {
    if (leaving || paused) return
    const wait = Math.max(0, remainingRef.current)
    startedAtRef.current = Date.now()
    const timer = setTimeout(beginLeave, wait)
    return () => {
      clearTimeout(timer)
      if (startedAtRef.current !== null) {
        remainingRef.current = Math.max(0, remainingRef.current - (Date.now() - startedAtRef.current))
        startedAtRef.current = null
      }
    }
  }, [leaving, paused, beginLeave])

  // Fallback ensures removal if transitionend never fires (hidden tab, reduced motion, missed event).
  useEffect(() => {
    if (!leaving) return
    const fallback = setTimeout(finishDismiss, EXIT_FALLBACK_MS)
    return () => clearTimeout(fallback)
  }, [leaving, finishDismiss])

  const short = shortLocator(toast.locator)
  const headline = toast.headline || (
    type === 'success' ? 'Archived'
      : type === 'warning' ? 'Archived with warnings'
        : type === 'info' ? 'Capture update' : 'Capture failed'
  )

  return (
    <div
      className={`toast-slot${leaving ? ' toast-slot--leaving' : ''}`}
      onTransitionEnd={e => {
        if (leaving && e.target === e.currentTarget && e.propertyName === 'grid-template-rows') {
          finishDismiss()
        }
      }}
    >
      <div
        className={`toast toast--${type}`}
        role={type === 'error' || type === 'warning' ? 'alert' : 'status'}
        aria-atomic="true"
        data-paused={paused || leaving ? 'true' : 'false'}
        data-expandable={hasDetail ? 'true' : undefined}
        data-expanded={hasDetail ? (expanded ? 'true' : 'false') : undefined}
        data-press={pressSeq === 0 ? 'idle' : pressSeq % 2 === 1 ? 'a' : 'b'}
        style={{ '--toast-ttl': `${ttl}ms` }}
        onAnimationEnd={e => {
          if (leaving && e.target === e.currentTarget && e.animationName === 'toast-fade-out') {
            finishDismiss()
          }
        }}
        onMouseEnter={() => setHovered(true)}
        onMouseLeave={() => setHovered(false)}
        onFocus={() => setFocused(true)}
        onBlur={e => {
          if (!e.currentTarget.contains(e.relatedTarget)) setFocused(false)
        }}
      >
        <div className="toast-top" onClick={hasDetail ? toggleExpanded : undefined}>
          <span className="toast-icon" aria-hidden="true" />
          <div className="toast-body">
            <span className="toast-headline">{headline}</span>
            {short && <span className="toast-locator" title={toast.locator}>{short}</span>}
          </div>
          <div className="toast-btns">
            {toast.action && (
              <button
                type="button"
                className="toast-view-btn"
                disabled={leaving}
                onClick={e => {
                  e.stopPropagation()
                  if (leaving) return
                  toast.action.run()
                  finishDismiss()
                }}
              >
                {toast.action.label}
              </button>
            )}
            {type === 'warning' && toast.locator && (
              <button
                type="button"
                className="toast-view-btn"
                onClick={e => {
                  e.stopPropagation()
                  if (leaving) return
                  onIgnoreUblock?.()
                  beginLeave()
                }}
              >
                Ignore
              </button>
            )}
            {hasDetail && (
              <button
                type="button"
                className="toast-chevron"
                onClick={e => {
                  e.stopPropagation()
                  toggleExpanded()
                }}
                aria-expanded={expanded}
                aria-label={expanded ? 'Hide details' : 'Show details'}
              >
                <ChevronDown />
              </button>
            )}
            <button
              type="button"
              className="toast-dismiss"
              onClick={e => {
                e.stopPropagation()
                beginLeave()
              }}
              aria-label="Dismiss"
            >
              <DismissCross />
            </button>
          </div>
        </div>
        {hasDetail && (
          <div className="toast-detail-wrap" aria-hidden={!expanded} inert={!expanded}>
            <div className="toast-detail-inner">
              <p className={type === 'error' ? 'toast-error-detail' : 'toast-warning-detail'}>
                {toast.text}
              </p>
            </div>
          </div>
        )}
      </div>
    </div>
  )
}
