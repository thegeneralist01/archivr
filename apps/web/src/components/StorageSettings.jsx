import { useEffect, useRef, useState } from 'react'
import {
  fetchStorageStatus, updateStoragePolicy, deleteStorageBackend, testStorageBackend,
  runStorageSync, runStorageBackup, runStorageScrub, runStorageReconcile, fetchStorageJobs,
  scanOrphanBlobs, deleteOrphanBlobs,
} from '../api'
import { formatBytes, formatTimestamp } from '../utils'
import StorageBackendDialog, { KIND_LABEL } from './StorageBackendForm.jsx'
import EncryptionCard from './StorageEncryption.jsx'

export const STORAGE_MODES = [
  ['local_only', 'Local only', 'Every file stays on this server. Nothing is offloaded.'],
  ['remote_primary', 'Remote primary', 'Files move to remote backends once synced; files below the keep-local size stay here too.'],
  ['tiered', 'Tiered', 'Recent files stay here up to a size budget; older ones are offloaded once synced.'],
  ['replicated', 'Replicated', 'Every file stays here and is also copied to every enabled backend.'],
]

const STATUS_LABEL = {
  online: 'Online',
  degraded: 'Degraded',
  offline: 'Offline',
  misconfigured: 'Misconfigured',
  unknown: 'Unknown',
}

const ACTIVE_JOB_STATUSES = new Set(['pending', 'queued', 'running'])
const JOB_POLL_MS = 2000

// The PUT body carries both sections in full; status adds read-only fields.
function backupSection(backup) {
  const { last_backup_at: _last, ...rest } = backup ?? {}
  return rest
}

function plural(n, word) {
  return `${n} ${word}${n === 1 ? '' : 's'}`
}

function fileCount(n = 0) {
  const count = n ?? 0
  return `${count.toLocaleString()} ${count === 1 ? 'file' : 'files'}`
}

// ── Byte-size input ──────────────────────────────────────────────────────────

const BYTE_UNITS = [['B', 1], ['KiB', 1024], ['MiB', 1024 ** 2], ['GiB', 1024 ** 3], ['TiB', 1024 ** 4]]

function pickUnit(value) {
  if (!value) return 1024 ** 2
  for (let i = BYTE_UNITS.length - 1; i > 0; i--) {
    const size = BYTE_UNITS[i][1]
    if (value >= size && value % size === 0) return size
  }
  return 1
}

function amountText(value, unit) {
  return value == null ? '' : String(Math.round((value / unit) * 1000) / 1000)
}

// Bytes as amount + unit. Empty means null when `allowEmpty` (e.g. "no limit").
function ByteSizeInput({ id, value, onChange, allowEmpty = false, placeholder, describedBy }) {
  const [unit, setUnit] = useState(() => pickUnit(value))
  const [text, setText] = useState(() => amountText(value, pickUnit(value)))
  const emitted = useRef(value)

  useEffect(() => {
    if (value === emitted.current) return
    const next = pickUnit(value)
    emitted.current = value
    setUnit(next)
    setText(amountText(value, next))
  }, [value])

  function emit(nextText, nextUnit) {
    const trimmed = nextText.trim()
    const amount = Number(trimmed)
    let bytes
    if (trimmed === '') bytes = allowEmpty ? null : 0
    else if (Number.isFinite(amount) && amount >= 0) bytes = Math.round(amount * nextUnit)
    else return
    emitted.current = bytes
    onChange(bytes)
  }

  return (
    <div className="storage-inline">
      <input id={id} className="field-input field-input--flex" type="number" min={0} step="any" value={text}
        placeholder={placeholder} aria-describedby={describedBy}
        onChange={e => { setText(e.target.value); emit(e.target.value, unit) }} />
      <select className="field-input" aria-label="Unit" value={unit}
        onChange={e => { const next = Number(e.target.value); setUnit(next); emit(text, next) }}>
        {BYTE_UNITS.map(([label, size]) => <option key={label} value={size}>{label}</option>)}
      </select>
    </div>
  )
}

// ── Meters ───────────────────────────────────────────────────────────────────

export function UsageMeter({ label, used, total, detail }) {
  const known = Number.isFinite(used) && Number.isFinite(total) && total > 0
  const ratio = known ? Math.min(1, Math.max(0, used / total)) : 0
  const level = ratio >= 0.9 ? ' storage-meter__fill--high' : ratio >= 0.75 ? ' storage-meter__fill--warn' : ''
  return (
    <div className="storage-meter">
      <div className="storage-meter__head">
        <span className="form-label">{label}</span>
        <span className="storage-meter__value">{detail}</span>
      </div>
      {known && (
        <div className="storage-meter__track" role="meter" aria-label={label}
          aria-valuemin={0} aria-valuemax={total} aria-valuenow={used}>
          <div className={`storage-meter__fill${level}`} style={{ width: `${(ratio * 100).toFixed(1)}%` }} />
        </div>
      )}
    </div>
  )
}

function LocalUsage({ local, policy, onlyLocalCount, onlyLocalBytes }) {
  if (!local) return null
  const diskUsed = local.disk_total_bytes != null && local.disk_free_bytes != null
    ? local.disk_total_bytes - local.disk_free_bytes
    : null
  const lowDisk = policy?.min_free_disk_bytes != null && local.disk_free_bytes != null
    && local.disk_free_bytes < policy.min_free_disk_bytes
  return (
    <div className="storage-usage">
      <UsageMeter label="Disk" used={diskUsed} total={local.disk_total_bytes}
        detail={local.disk_free_bytes != null
          ? `${formatBytes(local.disk_free_bytes)} free${local.disk_total_bytes ? ` of ${formatBytes(local.disk_total_bytes)}` : ''}`
          : 'unknown'} />
      {lowDisk && (
        <div className="form-msg form-msg--err" role="alert">
          Free space is below the {formatBytes(policy.min_free_disk_bytes)} floor; new captures are refused until space is freed.
        </div>
      )}
      <UsageMeter label="Read cache" used={local.cache_bytes} total={policy?.read_cache_max_bytes}
        detail={`${formatBytes(local.cache_bytes)}${policy?.read_cache_max_bytes ? ` of ${formatBytes(policy.read_cache_max_bytes)}` : ''}`} />
      <UsageMeter label="Upload spool" detail={formatBytes(local.spool_bytes)} />
      <UsageMeter label="Files on this server"
        detail={`${fileCount(local.blob_count)} · ${formatBytes(local.blob_bytes)}`} />
      {onlyLocalCount > 0 && (
        <p className="form-hint">
          {plural(onlyLocalCount, 'file')} ({formatBytes(onlyLocalBytes)}) are not on any remote backend yet.
        </p>
      )}
    </div>
  )
}

// ── Overview & local policy ──────────────────────────────────────────────────

export function StoragePolicyCard({ archiveId, status, onStatus }) {
  const [draft, setDraft] = useState(status.policy)
  const [saving, setSaving] = useState(false)
  const [msg, setMsg] = useState(null)
  const policyKey = JSON.stringify(status.policy)

  useEffect(() => { setDraft(status.policy) }, [policyKey])

  const set = patch => setDraft(d => ({ ...d, ...patch }))
  const mode = STORAGE_MODES.find(([value]) => value === draft.mode)

  async function handleSave(e) {
    e.preventDefault()
    setSaving(true)
    setMsg(null)
    try {
      const next = await updateStoragePolicy(archiveId, { local: draft, backup: backupSection(status.backup) })
      onStatus(next)
      setMsg({ ok: true, text: 'Saved.' })
    } catch (err) {
      setMsg({ ok: false, text: err.message })
    } finally {
      setSaving(false)
    }
  }

  return (
    <div className="form-section">
      <h2>Overview</h2>
      {!status.configured && (
        <p className="form-hint storage-gap">
          This archive has no storage configuration yet, so every file stays on this server. Saving a policy or
          adding a backend creates <span className="ytdlp-path">.archivr/storage.toml</span>.
        </p>
      )}
      <LocalUsage local={status.local} policy={status.policy}
        onlyLocalCount={status.only_local_count ?? 0} onlyLocalBytes={status.only_local_bytes ?? 0} />

      <form onSubmit={handleSave} className="storage-policy">
        <div className="form-field">
          <label className="form-label" htmlFor="storage-mode">Placement</label>
          <select id="storage-mode" className="field-input" value={draft.mode} aria-describedby="storage-mode-hint"
            onChange={e => set({ mode: e.target.value })}>
            {STORAGE_MODES.map(([value, label]) => <option key={value} value={value}>{label}</option>)}
          </select>
          <p className="form-hint" id="storage-mode-hint">{mode?.[2]}</p>
        </div>
        <div className="form-field">
          <label className="form-label" htmlFor="storage-keep-local">Always keep files smaller than</label>
          <ByteSizeInput id="storage-keep-local" value={draft.keep_local_below_bytes} describedBy="storage-keep-local-hint"
            onChange={value => set({ keep_local_below_bytes: value })} />
          <p className="form-hint" id="storage-keep-local-hint">
            When files are offloaded, smaller ones stay here as well as remotely. 0 offloads everything.
          </p>
        </div>
        {draft.mode === 'tiered' && (
          <div className="storage-form-grid">
            <div className="form-field">
              <label className="form-label" htmlFor="storage-max-local">Local budget</label>
              <ByteSizeInput id="storage-max-local" value={draft.max_local_bytes} allowEmpty placeholder="No limit"
                onChange={value => set({ max_local_bytes: value })} />
            </div>
            <div className="form-field">
              <label className="form-label" htmlFor="storage-min-age">Keep new files for (hours)</label>
              <input id="storage-min-age" className="field-input" type="number" min={0} step={1} required
                value={draft.min_local_age_hours ?? ''}
                onChange={e => set({ min_local_age_hours: e.target.value === '' ? '' : Math.trunc(Number(e.target.value)) })} />
            </div>
          </div>
        )}
        <details className="storage-advanced">
          <summary>Disk and cache limits</summary>
          <div className="form-field">
            <label className="form-label" htmlFor="storage-min-free">Minimum free disk space</label>
            <ByteSizeInput id="storage-min-free" value={draft.min_free_disk_bytes} describedBy="storage-min-free-hint"
              onChange={value => set({ min_free_disk_bytes: value })} />
            <p className="form-hint" id="storage-min-free-hint">New captures are refused below this.</p>
          </div>
          <div className="storage-form-grid">
            <div className="form-field">
              <label className="form-label" htmlFor="storage-cache-max">Read cache size</label>
              <ByteSizeInput id="storage-cache-max" value={draft.read_cache_max_bytes}
                onChange={value => set({ read_cache_max_bytes: value })} />
            </div>
            <div className="form-field">
              <label className="form-label" htmlFor="storage-cache-small">Cache files up to</label>
              <ByteSizeInput id="storage-cache-small" value={draft.read_cache_small_threshold_bytes}
                onChange={value => set({ read_cache_small_threshold_bytes: value })} />
            </div>
          </div>
        </details>
        <div className="storage-actions">
          <button type="submit" className="btn-primary" disabled={saving}>{saving ? 'Saving\u2026' : 'Save policy'}</button>
        </div>
        {msg && <div className={`form-msg form-msg--${msg.ok ? 'ok' : 'err'}`} role="status">{msg.text}</div>}
      </form>
    </div>
  )
}

// ── Backends ─────────────────────────────────────────────────────────────────

export function BackendStatusPill({ status }) {
  const key = STATUS_LABEL[status] ? status : 'unknown'
  return <span className={`storage-pill storage-pill--${key}`}>{STATUS_LABEL[key]}</span>
}

function TestResult({ state }) {
  if (state.busy) return <span className="muted">Testing{'\u2026'}</span>
  if (state.error) return <span className="form-msg--err">{state.error}</span>
  const r = state.result
  if (r.ok) {
    return (
      <span className="form-msg--ok">
        Connection OK{r.latency_ms != null ? ` · ${r.latency_ms} ms` : ''}{r.detail ? ` · ${r.detail}` : ''}
      </span>
    )
  }
  return <span className="form-msg--err">Failed{r.error_code ? ` (${r.error_code})` : ''}: {r.error || 'no detail'}</span>
}

function Activity({ backend }) {
  const rows = [['Sync', backend.last_sync_at], ['Backup', backend.last_backup_at], ['Scrub', backend.last_scrub_at]]
  return (
    <dl className="storage-activity">
      {rows.map(([label, at]) => (
        <div key={label}>
          <dt>{label}</dt>
          <dd>{at ? formatTimestamp(at) : '\u2014'}</dd>
        </div>
      ))}
    </dl>
  )
}

export function BackendsCard({ archiveId, status, onChanged }) {
  const [dialog, setDialog] = useState({ open: false, backend: null })
  const [tests, setTests] = useState({})
  const [busyId, setBusyId] = useState(null)
  const [error, setError] = useState(null)
  const backends = status.backends ?? []

  async function handleTest(backend) {
    setTests(t => ({ ...t, [backend.id]: { busy: true } }))
    try {
      const result = await testStorageBackend(archiveId, backend.id)
      setTests(t => ({ ...t, [backend.id]: { result } }))
      onChanged()
    } catch (e) {
      setTests(t => ({ ...t, [backend.id]: { error: e.message } }))
    }
  }

  async function handleDelete(backend) {
    const name = backend.label || backend.id
    if (!window.confirm(`Remove backend "${name}"? Files already on it are left in place; this archive stops using it.`)) return
    setBusyId(backend.id)
    setError(null)
    try {
      try {
        await deleteStorageBackend(archiveId, backend.id)
      } catch (e) {
        if (e.status !== 409) throw e
        const force = window.confirm(`${e.message}\n\nRemove "${name}" anyway? Files stored only there become unreachable from this archive.`)
        if (!force) return
        await deleteStorageBackend(archiveId, backend.id, { force: true })
      }
      onChanged()
    } catch (e) {
      setError(e.message)
    } finally {
      setBusyId(null)
    }
  }

  return (
    <div className="form-section">
      <h2>Backends</h2>
      {backends.length === 0 ? (
        <p className="form-hint storage-gap">
          No remote backends. Add a USB disk or NAS folder, another computer over SFTP, or an S3 bucket to keep
          copies off this server.
        </p>
      ) : (
        <div className="ytdlp-table-wrap">
          <table className="admin-table storage-backends">
            <thead>
              <tr><th>Backend</th><th>Status</th><th>Stored</th><th>Pending</th><th>Last run</th><th></th></tr>
            </thead>
            <tbody>
              {backends.map(b => (
                <BackendRow key={b.id} backend={b} test={tests[b.id]} busy={busyId === b.id}
                  onTest={() => handleTest(b)} onEdit={() => setDialog({ open: true, backend: b })}
                  onDelete={() => handleDelete(b)} />
              ))}
            </tbody>
          </table>
        </div>
      )}
      {error && <div className="form-msg form-msg--err" role="alert">{error}</div>}
      <button type="button" className="btn-ghost" onClick={() => setDialog({ open: true, backend: null })}>Add backend</button>
      <StorageBackendDialog
        open={dialog.open}
        archiveId={archiveId}
        backend={dialog.backend}
        archiveUid={status.archive_uid}
        encryptionEnabled={!!status.encryption?.enabled}
        onClose={() => setDialog(d => ({ ...d, open: false }))}
        onSaved={onChanged}
      />
    </div>
  )
}

function BackendRow({ backend: b, test, busy, onTest, onEdit, onDelete }) {
  return (
    <>
      <tr className={b.enabled === false ? 'admin-row-disabled' : undefined}>
        <td>
          <div className="storage-backend-name">{b.label || b.id}</div>
          <div className="form-hint">{b.id} · {KIND_LABEL[b.kind] ?? b.kind}{b.enabled === false ? ' · disabled' : ''}</div>
        </td>
        <td>
          <BackendStatusPill status={b.status} />
          {b.last_error && <div className="form-hint storage-backend-error" title={b.last_error}>{b.last_error}</div>}
        </td>
        <td>
          {fileCount(b.present_count)}
          <div className="form-hint">{formatBytes(b.present_bytes)}</div>
        </td>
        <td>
          <div>{plural(b.pending_upload_count ?? 0, 'upload')}{b.pending_upload_bytes ? ` (${formatBytes(b.pending_upload_bytes)})` : ''}</div>
          <div className="form-hint">{plural(b.pending_delete_count ?? 0, 'deletion')}</div>
        </td>
        <td><Activity backend={b} /></td>
        <td>
          <div className="storage-row-actions">
            <button type="button" className="admin-action-btn" onClick={onTest} disabled={test?.busy}>Test Connection</button>
            <button type="button" className="admin-action-btn" onClick={onEdit}>Edit</button>
            <button type="button" className="admin-action-btn admin-action-btn--danger" onClick={onDelete} disabled={busy}>
              {busy ? 'Removing\u2026' : 'Delete'}
            </button>
          </div>
        </td>
      </tr>
      {test && (
        <tr className="storage-test-row">
          <td colSpan={6} role="status"><TestResult state={test} /></td>
        </tr>
      )}
    </>
  )
}

// ── Backup & integrity ───────────────────────────────────────────────────────

function jobSummaryText(summary) {
  if (!summary || typeof summary !== 'object') return ''
  return Object.entries(summary)
    .filter(([, v]) => v == null || typeof v !== 'object')
    .map(([k, v]) => `${k.replace(/_/g, ' ')}: ${v ?? '\u2014'}`)
    .join(' · ')
}

const JOB_STATUS_CLASS = { completed: 'completed', succeeded: 'completed', failed: 'failed' }

// Recent storage jobs; polls only while one is still active and stops when
// unmounted. A new `refreshKey` reloads (and resumes polling) after an action.
export function StorageJobsTable({ archiveId, refreshKey }) {
  const [jobs, setJobs] = useState(null)
  const [error, setError] = useState(null)

  useEffect(() => {
    let stopped = false
    let timer = null
    let controller = null
    async function load() {
      controller = new AbortController()
      try {
        const res = await fetchStorageJobs(archiveId, { limit: 20, signal: controller.signal })
        if (stopped) return
        const list = res?.jobs ?? []
        setJobs(list)
        setError(null)
        if (list.some(job => ACTIVE_JOB_STATUSES.has(job.status))) timer = setTimeout(load, JOB_POLL_MS)
      } catch (e) {
        if (!stopped) setError(e.message)
      }
    }
    load()
    return () => {
      stopped = true
      clearTimeout(timer)
      controller?.abort()
    }
  }, [archiveId, refreshKey])

  if (error) return <div className="form-msg form-msg--err">{error}</div>
  if (!jobs) return <div className="muted">Loading{'\u2026'}</div>
  if (jobs.length === 0) return <p className="form-hint">No storage jobs yet.</p>
  return (
    <div className="ytdlp-table-wrap">
      <table className="admin-table storage-jobs">
        <thead>
          <tr><th>Job</th><th>Backend</th><th>Status</th><th>Started</th><th>Finished</th><th>Result</th></tr>
        </thead>
        <tbody>
          {jobs.map(job => (
            <tr key={job.id}>
              <td>#{job.id} {job.job_kind}</td>
              <td>{job.backend_id ?? '\u2014'}</td>
              <td>
                <span className={`run-status run-status--${JOB_STATUS_CLASS[job.status] ?? 'in-progress'}`}>{job.status}</span>
              </td>
              <td>{formatTimestamp(job.started_at) || '\u2014'}</td>
              <td>{formatTimestamp(job.finished_at) || '\u2014'}</td>
              <td className="storage-job-result">
                {job.error_text ? <span className="form-msg--err">{job.error_text}</span> : jobSummaryText(job.summary)}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  )
}

export function BackupCard({ archiveId, status, onStatus }) {
  const backends = status.backends ?? []
  const [draft, setDraft] = useState(() => backupSection(status.backup))
  const [saving, setSaving] = useState(false)
  const [msg, setMsg] = useState(null)
  const [target, setTarget] = useState(backends[0]?.id ?? '')
  const [running, setRunning] = useState(null)
  const [actionMsg, setActionMsg] = useState(null)
  const [jobsKey, setJobsKey] = useState(0)
  const backupKey = JSON.stringify(status.backup)

  useEffect(() => { setDraft(backupSection(status.backup)) }, [backupKey])
  useEffect(() => {
    if (target && !backends.some(b => b.id === target)) setTarget(backends[0]?.id ?? '')
  }, [backends.map(b => b.id).join(',')])

  const set = patch => setDraft(d => ({ ...d, ...patch }))
  const targets = draft.target_backends ?? []

  function toggleTarget(id, checked) {
    set({ target_backends: checked ? [...targets, id] : targets.filter(t => t !== id) })
  }

  async function handleSave(e) {
    e.preventDefault()
    setSaving(true)
    setMsg(null)
    try {
      const next = await updateStoragePolicy(archiveId, { local: status.policy, backup: draft })
      onStatus(next)
      setMsg({ ok: true, text: 'Saved.' })
    } catch (err) {
      setMsg({ ok: false, text: err.message })
    } finally {
      setSaving(false)
    }
  }

  async function run(name, action) {
    setRunning(name)
    setActionMsg(null)
    try {
      const res = await action()
      setActionMsg({ ok: true, text: `${name} started${res?.job_id != null ? ` (job #${res.job_id})` : ''}.` })
      setJobsKey(k => k + 1)
    } catch (e) {
      setActionMsg({ ok: false, text: e.message })
    } finally {
      setRunning(null)
    }
  }

  const disabled = running !== null
  return (
    <div className="form-section">
      <h2>Backup &amp; integrity</h2>
      <form onSubmit={handleSave}>
        <label className="checkbox-row">
          <input type="checkbox" checked={!!draft.enabled} onChange={e => set({ enabled: e.target.checked })} />
          Back up the archive database on a schedule
        </label>
        <fieldset className="storage-fieldset">
          <legend className="form-label">Backup targets</legend>
          {backends.length === 0 ? (
            <p className="form-hint">Add a backend first.</p>
          ) : backends.map(b => (
            <label key={b.id} className="checkbox-row">
              <input type="checkbox" checked={targets.includes(b.id)} onChange={e => toggleTarget(b.id, e.target.checked)} />
              {b.label || b.id}
            </label>
          ))}
        </fieldset>
        <div className="storage-form-grid">
          <div className="form-field">
            <label className="form-label" htmlFor="storage-backup-interval">Every (minutes)</label>
            <input id="storage-backup-interval" className="field-input" type="number" min={1} step={1} required
              value={draft.interval_minutes ?? ''}
              onChange={e => set({ interval_minutes: e.target.value === '' ? '' : Math.trunc(Number(e.target.value)) })} />
          </div>
          <div className="form-field">
            <label className="form-label" htmlFor="storage-backup-retain">Snapshots to keep</label>
            <input id="storage-backup-retain" className="field-input" type="number" min={1} step={1} required
              value={draft.retain_count ?? ''}
              onChange={e => set({ retain_count: e.target.value === '' ? '' : Math.trunc(Number(e.target.value)) })} />
          </div>
        </div>
        <label className="checkbox-row">
          <input type="checkbox" checked={!!draft.encrypt} onChange={e => set({ encrypt: e.target.checked })}
            disabled={!status.encryption?.enabled && !draft.encrypt} />
          Encrypt snapshots
        </label>
        {!status.encryption?.enabled && <p className="form-hint storage-gap">Turn on encryption to encrypt snapshots.</p>}
        <p className="form-hint storage-gap">
          Last backup: {status.backup?.last_backup_at ? formatTimestamp(status.backup.last_backup_at) : 'never'}
        </p>
        <div className="storage-actions">
          <button type="submit" className="btn-primary" disabled={saving}>{saving ? 'Saving\u2026' : 'Save schedule'}</button>
        </div>
        {msg && <div className={`form-msg form-msg--${msg.ok ? 'ok' : 'err'}`} role="status">{msg.text}</div>}
      </form>

      <div className="form-field storage-run">
        <label className="form-label" htmlFor="storage-action-target">Run now on</label>
        <select id="storage-action-target" className="field-input" value={target} onChange={e => setTarget(e.target.value)}>
          <option value="">All backends (sync only)</option>
          {backends.map(b => <option key={b.id} value={b.id}>{b.label || b.id}</option>)}
        </select>
      </div>
      <div className="storage-actions storage-actions--wrap">
        <button type="button" className="btn-ghost" disabled={disabled}
          onClick={() => run('Backup', () => runStorageBackup(archiveId))}>Backup Now</button>
        <button type="button" className="btn-ghost" disabled={disabled}
          onClick={() => run('Sync', () => runStorageSync(archiveId, { backendId: target || null }))}>Sync Now</button>
        <button type="button" className="btn-ghost" disabled={disabled || !target}
          onClick={() => run('Fast scrub', () => runStorageScrub(archiveId, { backendId: target, mode: 'fast' }))}>Fast Scrub</button>
        <button type="button" className="btn-ghost" disabled={disabled || !target}
          onClick={() => run('Deep scrub', () => runStorageScrub(archiveId, { backendId: target, mode: 'deep' }))}>Deep Scrub</button>
        <button type="button" className="btn-ghost" disabled={disabled || !target}
          onClick={() => run('Reconcile', () => runStorageReconcile(archiveId, { backendId: target, deleteOrphans: false }))}>
          Reconcile (dry run)
        </button>
      </div>
      <p className="form-hint">
        Fast scrub checks every file exists with the right size; deep scrub re-reads and verifies them. Reconcile lists
        files on the backend that this archive no longer references, without deleting anything.
      </p>
      {actionMsg && <div className={`form-msg form-msg--${actionMsg.ok ? 'ok' : 'err'}`} role="status">{actionMsg.text}</div>}

      <div className="form-label storage-jobs-heading">Recent jobs</div>
      <StorageJobsTable archiveId={archiveId} refreshKey={jobsKey} />
    </div>
  )
}

// ── Orphan cleanup ───────────────────────────────────────────────────────────

const DEFAULT_GRACE_SECONDS = 900

function OrphanCleanupPanel({ archiveId }) {
  // phase: 'idle' | 'scanning' | 'scanned' | 'deleting' | 'done' | 'error'
  const [phase, setPhase] = useState('idle')
  const [graceSeconds, setGraceSeconds] = useState(DEFAULT_GRACE_SECONDS)
  const [scanResult, setScanResult] = useState(null)
  const [deleteResult, setDeleteResult] = useState(null)
  const [errorMsg, setErrorMsg] = useState(null)
  const grace = Math.max(60, Math.trunc(Number(graceSeconds)) || DEFAULT_GRACE_SECONDS)

  function reset() {
    setPhase('idle')
    setScanResult(null)
    setDeleteResult(null)
    setErrorMsg(null)
  }

  async function handleScan() {
    setPhase('scanning')
    setErrorMsg(null)
    setScanResult(null)
    try {
      setScanResult(await scanOrphanBlobs(archiveId, { graceSeconds: grace }))
      setPhase('scanned')
    } catch (e) {
      setErrorMsg(e.message)
      setPhase('error')
    }
  }

  async function handleDelete() {
    setPhase('deleting')
    setErrorMsg(null)
    try {
      setDeleteResult(await deleteOrphanBlobs(archiveId, { graceSeconds: grace }))
      setPhase('done')
    } catch (e) {
      setErrorMsg(e.message)
      setPhase('error')
    }
  }

  const nothing = scanResult && scanResult.deletable_files === 0 && scanResult.orphaned_blob_rows === 0
  const pendingRemote = scanResult?.pending_remote_deletions ?? 0

  return (
    <div className="form-section">
      <h2>Orphan Cleanup</h2>
      <p className="muted" style={{ marginBottom: 16 }}>
        Scan for blob files and database records that are no longer referenced by
        any archive entry and safely delete them. Copies on remote backends are queued
        for deletion and removed by their sync workers.
        {' '}<strong>Cleanup is blocked while captures are running.</strong>
      </p>

      {!archiveId && <div className="muted">No archive selected.</div>}

      {archiveId && phase === 'idle' && (
        <>
          <div className="form-field storage-grace">
            <label className="form-label" htmlFor="storage-grace">Grace period (seconds)</label>
            <input id="storage-grace" className="field-input" type="number" min={60} step={60}
              value={graceSeconds} aria-describedby="storage-grace-hint"
              onChange={e => setGraceSeconds(e.target.value)} />
            <p className="form-hint" id="storage-grace-hint">Files added more recently than this are kept (minimum 60).</p>
          </div>
          <button className="btn-ghost" onClick={handleScan}>Scan for orphaned blobs</button>
        </>
      )}

      {phase === 'scanning' && <div className="muted">Scanning…</div>}

      {phase === 'scanned' && scanResult && nothing && (
        <>
          <div className="form-msg form-msg--ok">Archive is clean &mdash; nothing to remove.</div>
          {pendingRemote > 0 && (
            <p className="form-hint">{plural(pendingRemote, 'remote deletion')} still queued from earlier cleanups.</p>
          )}
          <button className="btn-ghost" style={{ marginTop: 10 }} onClick={reset}>Done</button>
        </>
      )}

      {phase === 'scanned' && scanResult && !nothing && (
        <div>
          <div style={{ marginBottom: 14, lineHeight: 1.6 }}>
            Found <strong>{scanResult.deletable_files}</strong> unreferenced file{scanResult.deletable_files !== 1 ? 's' : ''}
            {' '}and <strong>{scanResult.orphaned_blob_rows}</strong> orphaned DB record{scanResult.orphaned_blob_rows !== 1 ? 's' : ''}
            {' '}&mdash; <strong>{formatBytes(scanResult.total_bytes)}</strong> recoverable.
          </div>
          {pendingRemote > 0 && (
            <p className="form-hint storage-gap">{plural(pendingRemote, 'remote deletion')} already queued.</p>
          )}
          <div style={{ display: 'flex', gap: 8 }}>
            <button className="btn-danger" onClick={handleDelete}>
              Delete ({formatBytes(scanResult.total_bytes)})
            </button>
            <button className="btn-ghost" onClick={reset}>Cancel</button>
          </div>
        </div>
      )}

      {phase === 'deleting' && <div className="muted">Deleting…</div>}

      {phase === 'done' && deleteResult && (
        <div>
          <div className="form-msg form-msg--ok">
            Freed <strong>{formatBytes(deleteResult.freed_bytes)}</strong>
            {' '}&mdash; removed {deleteResult.deleted_files} file{deleteResult.deleted_files !== 1 ? 's' : ''}
            {' '}and {deleteResult.deleted_blob_rows} DB record{deleteResult.deleted_blob_rows !== 1 ? 's' : ''}.
          </div>
          {deleteResult.queued_remote_deletions > 0 && (
            <p className="form-hint">
              {deleteResult.queued_remote_deletions} remote {deleteResult.queued_remote_deletions === 1 ? 'copy' : 'copies'} queued
              for deletion on backends.
            </p>
          )}
          {deleteResult.errors && deleteResult.errors.length > 0 && (
            <div className="form-msg form-msg--err" style={{ marginTop: 6 }}>
              {deleteResult.errors.length} file{deleteResult.errors.length !== 1 ? 's' : ''} could not be deleted.
            </div>
          )}
          <button className="btn-ghost" style={{ marginTop: 10 }} onClick={reset}>Scan again</button>
        </div>
      )}

      {phase === 'error' && (
        <div>
          <div className="form-msg form-msg--err">{errorMsg}</div>
          <button className="btn-ghost" style={{ marginTop: 10 }} onClick={reset}>Try again</button>
        </div>
      )}
    </div>
  )
}

// ── Tab ──────────────────────────────────────────────────────────────────────

// Everything that needs the status document. `onStatus` takes a fresh status
// (policy PUT answers with one); `onChanged` reloads it.
export function StorageStatusSections({ archiveId, status, isOwner, onStatus, onChanged }) {
  return (
    <>
      <StoragePolicyCard archiveId={archiveId} status={status} onStatus={onStatus} />
      <BackendsCard archiveId={archiveId} status={status} onChanged={onChanged} />
      <EncryptionCard archiveId={archiveId} archiveUid={status.archive_uid} encryption={status.encryption}
        isOwner={isOwner} onChanged={onChanged} />
      <BackupCard archiveId={archiveId} status={status} onStatus={onStatus} />
    </>
  )
}

export default function StorageSettings({ archiveId, isOwner }) {
  const [status, setStatus] = useState(null)
  const [error, setError] = useState(null)
  const [loading, setLoading] = useState(false)
  const loadRef = useRef(null)

  // A newer load or unmounting aborts the previous request; the current
  // status stays on screen while a reload runs.
  async function load() {
    if (!archiveId) return
    loadRef.current?.abort()
    const controller = new AbortController()
    loadRef.current = controller
    setLoading(true)
    try {
      const next = await fetchStorageStatus(archiveId, { signal: controller.signal })
      if (controller.signal.aborted) return
      setStatus(next)
      setError(null)
    } catch (e) {
      if (!controller.signal.aborted) setError(e.message)
    } finally {
      if (!controller.signal.aborted) setLoading(false)
    }
  }

  useEffect(() => {
    setStatus(null)
    setError(null)
    load()
    return () => loadRef.current?.abort()
  }, [archiveId])

  return (
    <div className="storage-settings">
      {!archiveId && <div className="muted">No archive selected.</div>}
      {archiveId && !status && loading && <div className="muted">Loading{'\u2026'}</div>}
      {error && (
        <div className="form-section">
          <div className="form-msg form-msg--err" role="alert">Could not load storage status: {error}</div>
          <button type="button" className="btn-ghost" onClick={load}>Retry</button>
        </div>
      )}
      {status && (
        <StorageStatusSections key={`status:${archiveId}`} archiveId={archiveId} status={status} isOwner={isOwner}
          onStatus={setStatus} onChanged={load} />
      )}
      <OrphanCleanupPanel key={`cleanup:${archiveId}`} archiveId={archiveId} />
    </div>
  )
}
