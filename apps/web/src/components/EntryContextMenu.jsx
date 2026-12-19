import { useEffect, useLayoutEffect, useRef, useState } from 'react'
import { keyLabel } from '../keyboard'

// Distance kept from the viewport edges.
const EDGE_PX = 4

// Right-click menu for the entry list. Opens at (x, y), flipped to stay on
// screen. Closes on Escape, Tab, a click or a right-click elsewhere, scrolling,
// resizing, or the window losing focus. onClose(true) asks the owner to return
// focus to the row the menu was opened from.
export default function EntryContextMenu({ x, y, items, label, anchor = null, focusFirst = false, onSelect, onClose }) {
  const ref = useRef(null)
  const [pos, setPos] = useState({ left: x, top: y })

  useLayoutEffect(() => {
    const el = ref.current
    const { width, height } = el.getBoundingClientRect()
    setPos({
      left: Math.max(EDGE_PX, Math.min(x, window.innerWidth - width - EDGE_PX)),
      top: y + height + EDGE_PX > window.innerHeight ? Math.max(EDGE_PX, y - height) : y,
    })
    const first = focusFirst ? el.querySelector('[role="menuitem"]:not(:disabled)') : null
    ;(first ?? el).focus({ preventScroll: true })
  }, [x, y, focusFirst])

  useEffect(() => {
    const inside = (target) => ref.current?.contains(target)
    // A right-button press is left to the contextmenu event that follows it:
    // on a row, the owner turns it into the browser's own menu.
    const onPointerDown = (e) => { if (e.button !== 2 && !inside(e.target)) onClose(false) }
    // The right-click that opened this menu was default-prevented; any other
    // shows the browser's menu, so this one gives way.
    const onContextMenu = (e) => { if (!e.defaultPrevented) onClose(false) }
    // Only a scroll that moves the row away closes the menu, not one in the
    // rail as its content changes for the new selection.
    const onScroll = (e) => {
      if (e.target === document || (anchor && e.target.contains?.(anchor))) onClose(false)
    }
    const dismiss = () => onClose(false)
    document.addEventListener('pointerdown', onPointerDown, true)
    document.addEventListener('contextmenu', onContextMenu)
    document.addEventListener('scroll', onScroll, true)
    window.addEventListener('resize', dismiss)
    window.addEventListener('blur', dismiss)
    return () => {
      document.removeEventListener('pointerdown', onPointerDown, true)
      document.removeEventListener('contextmenu', onContextMenu)
      document.removeEventListener('scroll', onScroll, true)
      window.removeEventListener('resize', dismiss)
      window.removeEventListener('blur', dismiss)
    }
  }, [onClose, anchor])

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

  return (
    <div
      ref={ref}
      className="entry-menu"
      role="menu"
      aria-label={label}
      tabIndex={-1}
      style={{ left: pos.left, top: pos.top }}
      onKeyDown={handleKeyDown}
      onPointerLeave={() => ref.current?.focus({ preventScroll: true })}
    >
      {items.map((item, i) => item.separator ? (
        <div key={`sep-${i}`} className="entry-menu-sep" role="separator" />
      ) : (
        <button
          key={item.id}
          type="button"
          role="menuitem"
          className={`entry-menu-item${item.danger ? ' entry-menu-item--danger' : ''}`}
          disabled={item.disabled}
          onClick={() => onSelect(item.id)}
          onPointerMove={e => { if (document.activeElement !== e.currentTarget) e.currentTarget.focus({ preventScroll: true }) }}
        >
          <span className="entry-menu-label">{item.label}</span>
          {item.shortcut && <kbd className="entry-menu-kbd">{keyLabel(item.shortcut)}</kbd>}
        </button>
      ))}
    </div>
  )
}
