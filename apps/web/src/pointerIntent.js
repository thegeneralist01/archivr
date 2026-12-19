// Pointer intent for the archive list: reports the row the pointer rests on and
// the row it is heading towards, extrapolated from its recent velocity.

import { useEffect, useRef } from 'react'

// How far ahead the pointer position is extrapolated.
export const LOOKAHEAD_MS = 150
// Velocity is measured across the samples of this trailing window.
export const SAMPLE_WINDOW_MS = 80
// Slower movement is treated as resting: no heading is predicted.
export const MIN_SPEED_PX_PER_MS = 0.2
// Upper bound on the extrapolated distance, so a flick does not reach rows the
// user is merely passing.
export const MAX_REACH_PX = 320
// Time the pointer must stay on a row before it counts as pointed at.
export const HOVER_DWELL_MS = 40

// samples: [{ x, y, t }], oldest first. Returns the extrapolated point, or null
// when the pointer is (nearly) still or there is too little history.
export function predictPoint(samples, lookaheadMs = LOOKAHEAD_MS) {
  const last = samples[samples.length - 1]
  if (!last) return null
  let first = last
  for (let i = samples.length - 2; i >= 0 && last.t - samples[i].t <= SAMPLE_WINDOW_MS; i--) first = samples[i]
  const dt = last.t - first.t
  if (dt <= 0) return null
  const vx = (last.x - first.x) / dt
  const vy = (last.y - first.y) / dt
  const speed = Math.hypot(vx, vy)
  if (speed < MIN_SPEED_PX_PER_MS) return null
  const reach = Math.min(speed * lookaheadMs, MAX_REACH_PX)
  return { x: last.x + (vx / speed) * reach, y: last.y + (vy / speed) * reach }
}

// Clamps a point into a rect, so a heading that leaves the list resolves to the
// row at the list's edge.
export function clampToRect(point, rect) {
  return {
    x: Math.min(Math.max(point.x, rect.left + 1), rect.right - 1),
    y: Math.min(Math.max(point.y, rect.top + 1), rect.bottom - 1),
  }
}

const inRect = (p, rect) => p.x >= rect.left && p.x <= rect.right && p.y >= rect.top && p.y <= rect.bottom

function rowUidAt(container, x, y) {
  const row = document.elementFromPoint(x, y)?.closest?.('[data-entry-uid]')
  return row && container.contains(row) ? row.dataset.entryUid : null
}

// Calls onIntent(uid) for rows of the element `containerRef` points at that
// the pointer rests on or is heading towards. The heading is tracked across
// the whole document, so a pointer approaching the list from the rail or the
// toolbar warms the row it will land on. Repeated predictions of the same row
// are reported once until the pointer comes to rest.
export function usePointerIntent(containerRef, onIntent) {
  const onIntentRef = useRef(onIntent)
  useEffect(() => { onIntentRef.current = onIntent })

  useEffect(() => {
    const container = containerRef.current
    if (!container || typeof document.elementFromPoint !== 'function') return
    const samples = []
    let frame = 0
    let dwellTimer = 0
    let hoverUid = null
    let headingUid = null

    const evaluate = () => {
      frame = 0
      const target = predictPoint(samples)
      if (!target) {
        headingUid = null
        return
      }
      const rect = container.getBoundingClientRect()
      const visible = {
        left: Math.max(rect.left, 0),
        right: Math.min(rect.right, window.innerWidth),
        top: Math.max(rect.top, 0),
        bottom: Math.min(rect.bottom, window.innerHeight),
      }
      if (visible.right - visible.left < 2 || visible.bottom - visible.top < 2) return
      // Inside the list, a heading past its edge resolves to the edge row.
      // Outside, only a heading that lands inside the list counts.
      if (!inRect(samples[samples.length - 1], visible) && !inRect(target, visible)) return
      const point = clampToRect(target, visible)
      const uid = rowUidAt(container, point.x, point.y)
      if (uid && uid !== headingUid) {
        headingUid = uid
        onIntentRef.current(uid)
      }
    }

    const onMove = (e) => {
      if (e.pointerType && e.pointerType !== 'mouse' && e.pointerType !== 'pen') return
      const t = e.timeStamp || performance.now()
      samples.push({ x: e.clientX, y: e.clientY, t })
      while (samples.length > 1 && t - samples[0].t > SAMPLE_WINDOW_MS) samples.shift()
      if (!frame) frame = requestAnimationFrame(evaluate)
    }

    const onOver = (e) => {
      const row = e.target.closest?.('[data-entry-uid]')
      const uid = row && container.contains(row) ? row.dataset.entryUid : null
      if (uid === hoverUid) return
      hoverUid = uid
      clearTimeout(dwellTimer)
      if (uid) dwellTimer = setTimeout(() => onIntentRef.current(uid), HOVER_DWELL_MS)
    }

    const onLeave = () => {
      hoverUid = null
      clearTimeout(dwellTimer)
    }

    document.addEventListener('pointermove', onMove, { passive: true })
    container.addEventListener('pointerover', onOver, { passive: true })
    container.addEventListener('pointerleave', onLeave, { passive: true })
    return () => {
      document.removeEventListener('pointermove', onMove)
      container.removeEventListener('pointerover', onOver)
      container.removeEventListener('pointerleave', onLeave)
      if (frame) cancelAnimationFrame(frame)
      clearTimeout(dwellTimer)
    }
  }, [containerRef])
}
