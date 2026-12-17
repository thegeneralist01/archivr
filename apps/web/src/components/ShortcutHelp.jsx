import { SHORTCUTS, SHORTCUT_SECTIONS, keyLabel } from '../keyboard'

function Keys({ shortcut }) {
  return (
    <span className="shortcut-keys">
      {shortcut.keys.map((key, i) => (
        <span key={i}>
          {i > 0 && <span className="shortcut-then"> then </span>}
          <kbd className="kbd">{keyLabel(key)}</kbd>
        </span>
      ))}
      {shortcut.also && <> <span className="shortcut-then">or</span> <kbd className="kbd">{shortcut.also}</kbd></>}
    </span>
  )
}

// Closing (Esc, ?, q) is handled by the global key handler in App.jsx.
export default function ShortcutHelp({ signedIn, onClose }) {
  const visible = SHORTCUTS.filter(s => signedIn || !s.auth)
  return (
    <div className="shortcut-help-backdrop" onClick={onClose}>
      <div
        className="shortcut-help"
        role="dialog"
        aria-modal="true"
        aria-labelledby="shortcut-help-title"
        data-kbd-scope="help"
        onClick={e => e.stopPropagation()}
      >
        <div className="shortcut-help-header">
          <h2 id="shortcut-help-title" className="shortcut-help-title">Keyboard shortcuts</h2>
          <button type="button" className="shortcut-help-close" onClick={onClose} aria-label="Close keyboard shortcuts">×</button>
        </div>
        <div className="shortcut-help-body">
          {SHORTCUT_SECTIONS.map(section => {
            const rows = visible.filter(s => s.section === section)
            if (rows.length === 0) return null
            return (
              <section key={section} className="shortcut-help-section">
                <h3 className="shortcut-help-heading">{section}</h3>
                <dl className="shortcut-help-list">
                  {rows.map(s => (
                    <div key={`${s.action}:${s.keys.join(' ')}`} className="shortcut-help-row">
                      <dt><Keys shortcut={s} /></dt>
                      <dd>{s.label}</dd>
                    </div>
                  ))}
                </dl>
              </section>
            )
          })}
        </div>
      </div>
    </div>
  )
}
