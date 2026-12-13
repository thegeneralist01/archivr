import { useState } from 'react'

/** Returns `list` with the item at `from` moved to index `to` (clamped); same array when a no-op. */
export function moveProvider(list, from, to) {
  const target = Math.max(0, Math.min(list.length - 1, to))
  if (from === target || from < 0 || from >= list.length) return list
  const next = list.slice()
  const [item] = next.splice(from, 1)
  next.splice(target, 0, item)
  return next
}

/** Appends `kind` unless it is empty or already listed (providers are unique). */
export function addProvider(list, kind) {
  return !kind || list.includes(kind) ? list : [...list, kind]
}

export function removeProvider(list, kind) {
  return list.filter(k => k !== kind)
}

/**
 * Settings › Instance control for automatic X-thread titles: an on/off toggle and an ordered,
 * unique provider list (add from a dropdown, reorder with ↑/↓ or by dragging, remove).
 * `options` is `[[kind, label], …]`; `onChange` receives a partial instance-settings patch.
 */
export default function AutoThreadTitleSettings({ enabled, providers, options, onChange }) {
  const list = providers ?? []
  const labelOf = Object.fromEntries(options)
  const remaining = options.filter(([kind]) => !list.includes(kind))
  const [addKind, setAddKind] = useState('')
  const [dragIndex, setDragIndex] = useState(null)
  const [dropIndex, setDropIndex] = useState(null)
  const selectedAdd = remaining.some(([kind]) => kind === addKind) ? addKind : (remaining[0]?.[0] ?? '')

  const setList = next => { if (next !== list) onChange({ auto_thread_title_providers: next }) }
  const endDrag = () => { setDragIndex(null); setDropIndex(null) }

  return (
    <div className="form-field auto-title-settings">
      <label className="form-label">Automatic thread titles</label>
      <label className="checkbox-row">
        <input type="checkbox" checked={!!enabled}
          onChange={e => onChange({ auto_thread_title_enabled: e.target.checked })} />
        Generate a title for each newly archived X thread
      </label>
      {list.length > 0 && (
        <ol className="auto-title-providers" aria-label="Title providers, highest priority first">
          {list.map((kind, i) => {
            const label = labelOf[kind] ?? kind
            const classes = ['auto-title-provider']
            if (dragIndex === i) classes.push('is-dragging')
            if (dropIndex === i && dragIndex !== null && dragIndex !== i) {
              classes.push(dragIndex < i ? 'is-drop-after' : 'is-drop-before')
            }
            return (
              <li key={kind} className={classes.join(' ')}
                onDragOver={e => {
                  if (dragIndex === null) return
                  e.preventDefault()
                  e.dataTransfer.dropEffect = 'move'
                  setDropIndex(i)
                }}
                onDrop={e => {
                  e.preventDefault()
                  if (dragIndex !== null) setList(moveProvider(list, dragIndex, i))
                  endDrag()
                }}
              >
                <span className="auto-title-provider__handle" draggable title="Drag to reorder" aria-hidden="true"
                  onDragStart={e => {
                    e.dataTransfer.effectAllowed = 'move'
                    e.dataTransfer.setData('text/plain', kind)
                    setDragIndex(i)
                  }}
                  onDragEnd={endDrag}
                >⋮⋮</span>
                <span className="auto-title-provider__rank">{i + 1}.</span>
                <span className="auto-title-provider__label">{label}</span>
                <button type="button" className="auto-title-provider__btn" aria-label={`Move ${label} up`}
                  disabled={i === 0} onClick={() => setList(moveProvider(list, i, i - 1))}>↑</button>
                <button type="button" className="auto-title-provider__btn" aria-label={`Move ${label} down`}
                  disabled={i === list.length - 1} onClick={() => setList(moveProvider(list, i, i + 1))}>↓</button>
                <button type="button" className="auto-title-provider__btn" aria-label={`Remove ${label}`}
                  onClick={() => setList(removeProvider(list, kind))}>✕</button>
              </li>
            )
          })}
        </ol>
      )}
      {remaining.length > 0 && (
        <div className="auto-title-add">
          <select className="field-input field-input--flex" aria-label="Provider to add"
            value={selectedAdd} onChange={e => setAddKind(e.target.value)}>
            {remaining.map(([kind, label]) => <option key={kind} value={kind}>{label}</option>)}
          </select>
          <button type="button" className="btn-ghost"
            onClick={() => { setList(addProvider(list, selectedAdd)); setAddKind('') }}>Add provider</button>
        </div>
      )}
      {enabled && list.length === 0 && (
        <div className="form-msg form-msg--err">Add at least one provider to save.</div>
      )}
      <p className="form-hint">
        Tried top to bottom with the Summary providers' credentials and the title models above; an unavailable
        provider, an error, or an empty reply moves on to the next. If none succeeds, the thread keeps
        “Thread by @handle”. Existing entries and titles you set are never changed.
      </p>
    </div>
  )
}
