import { useEffect, useLayoutEffect, useRef, useState } from 'react'
import { keyLabel } from '../keyboard'

// Distance kept from the viewport edges.
const EDGE_PX = 4

// A menu of actions: items are { id, label, shortcut?, disabled?, danger? }
// or { separator: true }.
//
// variant 'popover' (pointer): opens at (x, y), flipped to stay on screen;
// closes on Escape, Tab, a click or a right-click elsewhere, scrolling the
// anchor's container, resizing, or the window losing focus.
// variant 'sheet' (touch): a bottom action sheet over a backdrop, with an
// optional title; closes on Escape, a tap on the backdrop or Cancel.
//
// onClose(true) asks the owner to return focus to where the menu came from.
export default function ContextMenu({ variant = 'popover', x = 0, y = 0, items, label, title, anchor = null, focusFirst = false, onSelect, onClose }) {
  const sheet = variant === 'sheet'
  const ref = useRef(null)
  const [pos, setPos] = useState({ left: x, top: y })

  useLayoutEffect(() => {
    const el = ref.current
    if (!sheet) {
      const { width, height } = el.getBoundingClientRect()
      setPos({
        left: Math.max(EDGE_PX, Math.min(x, window.innerWidth - width - EDGE_PX)),
        top: y + height + EDGE_PX > window.innerHeight ? Math.max(EDGE_PX, y - height) : y,
      })
    }
    const first = focusFirst ? el.querySelector('[role="menuitem"]:not(:disabled)') : null
    ;(first ?? el).focus({ preventScroll: true })
  }, [x, y, focusFirst, sheet])

  useEffect(() => {
    const inside = (target) => ref.current?.contains(target)
    // A right-button press is left to the contextmenu event that follows it:
    // on a row, the owner turns it into the browser's own menu.
    const onPointerDown = (e) => { if (e.button !== 2 && !inside(e.target)) onClose(false) }
    // The right-click that opened this menu was default-prevented; any other
    // shows the browser's menu, so this one gives way.
    const onContextMenu = (e) => { if (!e.defaultPrevented) onClose(false) }
    // Only a scroll that moves the anchor away closes a popover, not one in
    // the rail as its content changes for the new selection.
    const onScroll = (e) => {
      if (e.target === document || (anchor && e.target.contains?.(anchor))) onClose(false)
    }
    const dismiss = () => onClose(false)
    document.addEventListener('pointerdown', onPointerDown, true)
    document.addEventListener('contextmenu', onContextMenu)
    // A sheet is modal over a locked page; mobile browsers resize the viewport
    // as their toolbars slide, which must not close it.
    if (!sheet) {
      document.addEventListener('scroll', onScroll, true)
      window.addEventListener('resize', dismiss)
      window.addEventListener('blur', dismiss)
    }
    return () => {
      document.removeEventListener('pointerdown', onPointerDown, true)
      document.removeEventListener('contextmenu', onContextMenu)
      document.removeEventListener('scroll', onScroll, true)
      window.removeEventListener('resize', dismiss)
      window.removeEventListener('blur', dismiss)
    }
  }, [onClose, anchor, sheet])

  function handleKeyDown(e) {
    // The menu owns the keyboard while focused: list shortcuts must not move
    // the selection underneath it.
    e.stopPropagation()
    const buttons = [...ref.current.querySelectorAll('[role="menuitem"]:not(:disabled)')]
    const index = buttons.indexOf(document.activeElement)
    const focusAt = (i) => buttons[(i + buttons.length) % buttons.length]?.focus({ preventScroll: true })
    switch (e.key) {
      case 'ArrowDown': e.preventDefault(); focusAt(index + 1); return
      case 'ArrowUp': e.preventDefault(); focusAt(index === -1 ? -1 : index - 1); return
      case 'Home': e.preventDefault(); focusAt(0); return
      case 'End': e.preventDefault(); focusAt(-1); return
      case 'Escape': e.preventDefault(); onClose(true); return
      case 'Tab': e.preventDefault(); onClose(true); return
    }
    if (e.metaKey || e.ctrlKey || e.altKey) return
    const match = items.find(item => !item.separator && !item.disabled && item.shortcut === e.key)
    if (match) {
      e.preventDefault()
      onSelect(match.id)
    }
  }

  const menu = (
    <div
      ref={ref}
      className={`context-menu context-menu--${variant}`}
      role="menu"
      aria-label={label}
      tabIndex={-1}
      style={sheet ? undefined : { left: pos.left, top: pos.top }}
      onKeyDown={handleKeyDown}
      onPointerLeave={sheet ? undefined : () => ref.current?.focus({ preventScroll: true })}
    >
      {sheet && title && <div className="context-menu-title">{title}</div>}
      {items.map((item, i) => item.separator ? (
        <div key={`sep-${i}`} className="context-menu-sep" role="separator" />
      ) : (
        <button
          key={item.id}
          type="button"
          role="menuitem"
          className={`context-menu-item${item.danger ? ' context-menu-item--danger' : ''}`}
          disabled={item.disabled}
          onClick={() => onSelect(item.id)}
          onPointerMove={sheet ? undefined : e => { if (document.activeElement !== e.currentTarget) e.currentTarget.focus({ preventScroll: true }) }}
        >
          <span className="context-menu-label">{item.label}</span>
          {!sheet && item.shortcut && <kbd className="context-menu-kbd">{keyLabel(item.shortcut)}</kbd>}
        </button>
      ))}
      {sheet && (
        <button type="button" className="context-menu-cancel" onClick={() => onClose(true)}>Cancel</button>
      )}
    </div>
  )

  if (!sheet) return menu
  return (
    <>
      <div className="context-menu-backdrop" aria-hidden="true" />
      {menu}
    </>
  )
}
