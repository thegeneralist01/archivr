import { useEffect, useRef, useState } from 'react'
import { fetchEntryStorage, offloadEntryStorage, setEntryStoragePin } from '../api'

const UNREACHABLE = new Set(['offline', 'misconfigured'])

function locationName(location) {
  return location.backend_label || location.backend_id
}

// Where the entry's blobs live, from GET /entries/{uid}/storage:
// { variant: 'local' | 'remote' | 'both' | 'offline', text, title }.
export function entryStorageBadge(placement) {
  if (!placement) return null
  const artifacts = placement.artifacts ?? []
  const summary = placement.summary ?? {}
  const names = new Map()
  for (const artifact of artifacts) {
    for (const location of artifact.locations ?? []) {
      if (!names.has(location.backend_id)) names.set(location.backend_id, locationName(location))
    }
  }
  const pinned = placement.pinned_local ? ' Pinned to this server.' : ''

  if (summary.offline_only) {
    const unavailable = artifacts.filter(artifact => !artifact.available)
    const first = unavailable.find(artifact => artifact.artifact_role === 'primary_media') ?? unavailable[0]
    const location = first?.locations?.find(l => UNREACHABLE.has(l.backend_status)) ?? first?.locations?.[0]
    const name = location ? locationName(location) : 'remote backend'
    return { variant: 'offline', text: `Offline: ${name}`, title: `Some files are only on ${name}, which is unreachable.${pinned}` }
  }

  const remote = (summary.remote_backends ?? []).map(id => names.get(id) ?? id)
  if (summary.all_local) {
    return remote.length > 0
      ? { variant: 'both', text: 'Local + Remote', title: `On this server and ${remote.join(', ')}.${pinned}` }
      : { variant: 'local', text: 'Local', title: `On this server.${pinned}` }
  }
  if (remote.length === 0) return { variant: 'remote', text: 'Remote', title: `Not on this server.${pinned}` }
  const more = remote.length > 1 ? ` +${remote.length - 1}` : ''
  return { variant: 'remote', text: `Remote: ${remote[0]}${more}`, title: `Large files are on ${remote.join(', ')}.${pinned}` }
}

export function EntryStorageBadge({ placement }) {
  const badge = entryStorageBadge(placement)
  if (!badge) return null
  return (
    <span className={`storage-badge storage-badge--${badge.variant}`} title={badge.title}>
      {badge.text}
    </span>
  )
}

// Keeps entry placement scoped to the selected entry: a newer selection aborts
// the older request, and a late answer for a previous entry is dropped.
// `onChange` receives { key, status: 'idle' | 'loading' | 'ready' | 'error', placement, error }.
export function createEntryStorageLoader(onChange) {
  let current = null
  return {
    select(archiveId, entryUid) {
      current?.controller.abort()
      if (!archiveId || !entryUid) {
        current = null
        onChange({ key: null, status: 'idle', placement: null })
        return Promise.resolve()
      }
      const request = { key: `${archiveId}:${entryUid}`, controller: new AbortController() }
      current = request
      onChange({ key: request.key, status: 'loading', placement: null })
      return fetchEntryStorage(archiveId, entryUid, { signal: request.controller.signal }).then(
        placement => {
          if (current === request) onChange({ key: request.key, status: 'ready', placement })
        },
        error => {
          if (current === request && !request.controller.signal.aborted) {
            onChange({ key: request.key, status: 'error', placement: null, error })
          }
        },
      )
    },
    // Mutation results apply only while their entry is still selected.
    isCurrent(key) {
      return current?.key === key
    },
    dispose() {
      current?.controller.abort()
      current = null
    },
  }
}

// "Storage" row of the entry metadata list, with the admin pin toggle.
export default function EntryStorageRow({ archiveId, entryUid, canManage }) {
  const [state, setState] = useState({ key: null, status: 'idle', placement: null })
  const [busy, setBusy] = useState(false)
  const [message, setMessage] = useState(null)
  const loaderRef = useRef(null)
  if (!loaderRef.current) loaderRef.current = createEntryStorageLoader(setState)
  const key = `${archiveId}:${entryUid}`

  useEffect(() => {
    setBusy(false)
    setMessage(null)
    loaderRef.current.select(archiveId, entryUid)
  }, [archiveId, entryUid])

  useEffect(() => () => loaderRef.current.dispose(), [])

  const placement = state.key === key && state.status === 'ready' ? state.placement : null
  if (!placement) return null

  async function handleToggle() {
    const loader = loaderRef.current
    setBusy(true)
    setMessage(null)
    try {
      if (placement.pinned_local) {
        const { job_id: jobId } = await offloadEntryStorage(archiveId, entryUid)
        if (!loader.isCurrent(key)) return
        setMessage({ ok: true, text: `Offload queued${jobId != null ? ` (job #${jobId})` : ''}.` })
        await loader.select(archiveId, entryUid)
      } else {
        const next = await setEntryStoragePin(archiveId, entryUid, true)
        if (!loader.isCurrent(key)) return
        setState({ key, status: 'ready', placement: next })
        if (!next.summary?.all_local) setMessage({ ok: true, text: 'Pinned. Copying the files back to this server.' })
      }
    } catch (e) {
      if (loader.isCurrent(key)) setMessage({ ok: false, text: e.message || 'Storage update failed.' })
    } finally {
      if (loader.isCurrent(key)) setBusy(false)
    }
  }

  return (
    <div className="meta-item">
      <span className="meta-k">Storage</span>
      <span className="meta-v entry-storage">
        <span className="entry-storage__row">
          <EntryStorageBadge placement={placement} />
          {canManage && (
            <button
              type="button"
              className="entry-storage__toggle"
              onClick={handleToggle}
              disabled={busy}
              title={placement.pinned_local
                ? 'Let the storage policy move these files off this server again'
                : 'Keep these files on this server even when the storage policy would offload them'}
            >
              {busy ? '\u2026' : placement.pinned_local ? 'Allow offload' : 'Pin locally'}
            </button>
          )}
        </span>
        {message && <span className={`form-msg form-msg--${message.ok ? 'ok' : 'err'}`}>{message.text}</span>}
      </span>
    </div>
  )
}
