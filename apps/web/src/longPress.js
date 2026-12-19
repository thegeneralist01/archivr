// Touch long-press on entry rows. iOS Safari never fires `contextmenu` for a
// long press, so the row receives a synthetic one marked `archivrLongPress`;
// the row's own handler opens the entry menu. Android fires its own
// `contextmenu` for the same press; App absorbs it (see isTouchContextMenu).

import { useEffect } from 'react'

export const LONG_PRESS_MS = 450
// Movement beyond this is a scroll or a swipe, not a press.
export const LONG_PRESS_SLOP_PX = 10
// A contextmenu event this soon after a touch began came from that touch.
const TOUCH_CONTEXTMENU_WINDOW_MS = 1500

let lastTouchStart = -Infinity

// True when a contextmenu event was produced by a touch long press, ours or
// the browser's, rather than a mouse button or the keyboard.
export function isTouchContextMenu(nativeEvent) {
  return !!nativeEvent.archivrLongPress
    || nativeEvent.pointerType === 'touch'
    || performance.now() - lastTouchStart < TOUCH_CONTEXTMENU_WINDOW_MS
}

export function useLongPress(containerRef, rowSelector = '[data-entry-uid]') {
  useEffect(() => {
    const container = containerRef.current
    if (!container) return
    let timer = 0
    let start = null
    let suppressClick = false

    const cancel = () => {
      clearTimeout(timer)
      timer = 0
      start = null
    }

    const onPointerDown = (e) => {
      if (e.pointerType !== 'touch' || !e.isPrimary) return
      lastTouchStart = performance.now()
      // The innermost row: a child row inside an expanded parent wins.
      const row = e.target.closest(rowSelector)
      if (!row || !container.contains(row) || e.target.closest('button, a, input, select, textarea')) return
      const target = row.querySelector(':scope > .entry-row-main') ?? row
      start = { x: e.clientX, y: e.clientY, target }
      timer = setTimeout(() => {
        const { x, y } = start
        cancel()
        suppressClick = true
        const ev = new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: x, clientY: y, button: 2 })
        ev.archivrLongPress = true
        target.dispatchEvent(ev)
        navigator.vibrate?.(8)
      }, LONG_PRESS_MS)
    }

    const onPointerMove = (e) => {
      if (start && Math.hypot(e.clientX - start.x, e.clientY - start.y) > LONG_PRESS_SLOP_PX) cancel()
    }

    // The finger lifting after a long press must not also select the row.
    const onClick = (e) => {
      if (!suppressClick) return
      suppressClick = false
      e.preventDefault()
      e.stopPropagation()
    }
    const onPointerDownReset = () => { suppressClick = false }

    container.addEventListener('pointerdown', onPointerDown, { passive: true })
    container.addEventListener('pointermove', onPointerMove, { passive: true })
    container.addEventListener('pointerup', cancel, { passive: true })
    container.addEventListener('pointercancel', cancel, { passive: true })
    container.addEventListener('click', onClick, true)
    document.addEventListener('pointerdown', onPointerDownReset, true)
    return () => {
      cancel()
      container.removeEventListener('pointerdown', onPointerDown)
      container.removeEventListener('pointermove', onPointerMove)
      container.removeEventListener('pointerup', cancel)
      container.removeEventListener('pointercancel', cancel)
      container.removeEventListener('click', onClick, true)
      document.removeEventListener('pointerdown', onPointerDownReset, true)
    }
  }, [containerRef, rowSelector])
}
