import { useEffect, useRef, useState } from 'react'
import {
  storeExportUrl,
  uploadStoreImport,
  importStoreRemote,
  getStoreImportJob,
} from '../api'

export const DEFAULT_IMPORT_OPTIONS = {
  dates: 'preserve',
  collections: 'new',
  tags: 'merge',
  visibility: 'preserve',
  ids: 'preserve',
}

const OPTION_FIELDS = [
  {
    key: 'dates',
    label: 'Entry dates',
    hint: 'Preserve original archive dates, or stamp imported entries with the import time.',
    choices: [
      ['preserve', 'Preserve original dates'],
      ['now', 'Use import date'],
    ],
  },
  {
    key: 'collections',
    label: 'Collections',
    hint: 'Create new collections (unique slugs when names collide) or merge by collection slug.',
    choices: [
      ['new', 'Create new collections'],
      ['merge', 'Merge into matching collections'],
    ],
  },
  {
    key: 'tags',
    label: 'Tags',
    hint: 'Merge tag paths into the destination taxonomy, or leave tags out.',
    choices: [
      ['merge', 'Merge tags by path'],
      ['skip', 'Skip tags'],
    ],
  },
  {
    key: 'visibility',
    label: 'Visibility',
    hint: 'Preserve source visibility and collection bits, or make everything private.',
    choices: [
      ['preserve', 'Preserve visibility'],
      ['private', 'Make imported entries private'],
    ],
  },
  {
    key: 'ids',
    label: 'Entry IDs',
    hint: 'Preserve source entry UIDs (existing UIDs are skipped), or assign new UIDs.',
    choices: [
      ['preserve', 'Preserve entry IDs (skip existing)'],
      ['new', 'Assign new entry IDs'],
    ],
  },
]

const STAGE_LABELS = {
  downloading: 'Downloading bundle from the source instance\u2026',
  importing: 'Importing entries, files and metadata\u2026',
}

function countLabel(n, singular, pluralWord) {
  const count = n ?? 0
  return `${count.toLocaleString()} ${count === 1 ? singular : pluralWord}`
}

export default function StoreTransferSettings({ archiveId, onImported }) {
  const [mode, setMode] = useState('file')
  const [file, setFile] = useState(null)
  const [sourceUrl, setSourceUrl] = useState('')
  const [sourceArchiveId, setSourceArchiveId] = useState('')
  const [sourceToken, setSourceToken] = useState('')
  const [options, setOptions] = useState(DEFAULT_IMPORT_OPTIONS)
  const [busy, setBusy] = useState(false)
  const [uploadPercent, setUploadPercent] = useState(null)
  const [job, setJob] = useState(null)
  const [error, setError] = useState(null)
  const uploadRef = useRef(null)

  useEffect(() => () => uploadRef.current?.abort(), [])

  const activeJobUid = job && (job.status === 'pending' || job.status === 'running')
    ? job.job_uid
    : null

  useEffect(() => {
    if (!activeJobUid) return
    let cancelled = false
    let timer = null
    const poll = async () => {
      try {
        const next = await getStoreImportJob(archiveId, activeJobUid)
        if (cancelled) return
        setJob(next)
        if (next.status === 'completed') {
          setBusy(false)
          onImported?.(next.report)
        } else if (next.status === 'failed') {
          setBusy(false)
          setError(next.error || 'Import failed')
        } else {
          timer = setTimeout(poll, 1000)
        }
      } catch (err) {
        if (!cancelled) {
          setError(err.message || 'Could not read import status')
          setBusy(false)
        }
      }
    }
    poll()
    return () => {
      cancelled = true
      clearTimeout(timer)
    }
  }, [archiveId, activeJobUid, onImported])

  function setOption(key, value) {
    setOptions(prev => ({ ...prev, [key]: value }))
  }

  function resetStatus() {
    setError(null)
    setJob(null)
    setUploadPercent(null)
  }

  async function handleFileSubmit(event) {
    event.preventDefault()
    if (busy) return
    if (!file) {
      setError('Choose an archivr-store ZIP file first.')
      return
    }
    resetStatus()
    setBusy(true)
    setUploadPercent(0)
    const request = uploadStoreImport(archiveId, file, options, pct => setUploadPercent(pct))
    uploadRef.current = request
    try {
      const accepted = await request.promise
      uploadRef.current = null
      setUploadPercent(null)
      setJob({ job_uid: accepted.job_uid, status: 'pending' })
    } catch (err) {
      uploadRef.current = null
      setUploadPercent(null)
      setError(err.message || 'Upload failed')
      setBusy(false)
    }
  }

  async function handleRemoteSubmit(event) {
    event.preventDefault()
    if (busy) return
    if (!sourceUrl.trim() || !sourceArchiveId.trim()) {
      setError('Source URL and source archive ID are required.')
      return
    }
    resetStatus()
    setBusy(true)
    try {
      const accepted = await importStoreRemote(archiveId, {
        source_url: sourceUrl.trim(),
        source_archive_id: sourceArchiveId.trim(),
        source_token: sourceToken.trim() || null,
        options,
      })
      setSourceToken('')
      setJob({ job_uid: accepted.job_uid, status: 'pending' })
    } catch (err) {
      setError(err.message || 'Could not start the import')
      setBusy(false)
    }
  }

  const report = job?.status === 'completed' ? job.report : null
  const running = busy && (uploadPercent != null || activeJobUid)

  return (
    <div className="form-section store-transfer">
      <h2>Store transfer</h2>
      <p className="form-hint">
        Move this archive to another Archivr instance. The bundle carries entries, artifacts, tags,
        collections, notes, completed summaries and transcriptions, and run history. Accounts,
        storage backend settings and secrets, capture jobs, and crawl graphs stay on this server.
      </p>

      <div className="store-transfer-block">
        <h3>Export</h3>
        <p className="form-hint">
          Download the whole store as an <code>archivr-store</code> ZIP. Import it on the destination
          instance and choose how dates, collections, tags, visibility and entry IDs are handled.
        </p>
        <a className="btn-primary store-export-link" href={storeExportUrl(archiveId)} download>
          Download store bundle
        </a>
      </div>

      <div className="store-transfer-block">
        <h3>Import</h3>
        <div className="store-transfer-mode" role="group" aria-label="Import source">
          <button type="button" className={mode === 'file' ? 'btn-primary' : 'btn-ghost'}
            aria-pressed={mode === 'file'} disabled={busy} onClick={() => { resetStatus(); setMode('file') }}>
            Upload bundle
          </button>
          <button type="button" className={mode === 'remote' ? 'btn-primary' : 'btn-ghost'}
            aria-pressed={mode === 'remote'} disabled={busy} onClick={() => { resetStatus(); setMode('remote') }}>
            From another Archivr instance
          </button>
        </div>

        <form onSubmit={mode === 'file' ? handleFileSubmit : handleRemoteSubmit}>
          {mode === 'file' ? (
            <div className="form-field">
              <label className="form-label" htmlFor="store-import-file">Bundle ZIP</label>
              <input id="store-import-file" className="field-input" type="file"
                accept=".zip,application/zip" disabled={busy}
                onChange={e => setFile(e.target.files?.[0] ?? null)} />
              {file && <span className="form-hint">Selected: {file.name}</span>}
            </div>
          ) : (
            <>
              <div className="form-field">
                <label className="form-label" htmlFor="store-import-source-url">Source instance URL</label>
                <input id="store-import-source-url" className="field-input" type="url"
                  placeholder="https://machine-a.example" value={sourceUrl} disabled={busy}
                  onChange={e => setSourceUrl(e.target.value)} />
              </div>
              <div className="form-field">
                <label className="form-label" htmlFor="store-import-source-archive">Source archive ID</label>
                <input id="store-import-source-archive" className="field-input" type="text"
                  placeholder="personal" value={sourceArchiveId} disabled={busy}
                  onChange={e => setSourceArchiveId(e.target.value)} />
              </div>
              <div className="form-field">
                <label className="form-label" htmlFor="store-import-source-token">Source API token</label>
                <input id="store-import-source-token" className="field-input" type="password"
                  autoComplete="off" placeholder="Read API token from the source instance"
                  value={sourceToken} disabled={busy}
                  onChange={e => setSourceToken(e.target.value)} />
                <span className="form-hint">
                  Create an API token for an admin on the source instance. The destination server uses
                  it once to fetch the bundle and never stores it.
                </span>
              </div>
            </>
          )}

          <div className="store-transfer-options">
            {OPTION_FIELDS.map(field => (
              <label className="form-field" key={field.key}>
                <span className="form-label">{field.label}</span>
                <select className="field-input" value={options[field.key]} disabled={busy}
                  onChange={e => setOption(field.key, e.target.value)}>
                  {field.choices.map(([value, label]) => (
                    <option key={value} value={value}>{label}</option>
                  ))}
                </select>
                <span className="form-hint">{field.hint}</span>
              </label>
            ))}
          </div>

          <button className="btn-primary" type="submit" disabled={busy}>
            {busy
              ? (mode === 'file' ? 'Uploading\u2026' : 'Starting\u2026')
              : (mode === 'file' ? 'Import bundle' : 'Pull and import')}
          </button>
        </form>

        {uploadPercent != null && (
          <div className="form-msg" role="status">Uploading bundle\u2026 {uploadPercent}%</div>
        )}
        {job && (job.status === 'pending' || job.status === 'running') && (
          <div className="form-msg" role="status">
            {STAGE_LABELS[job.stage] || (job.status === 'pending' ? 'Queued\u2026' : 'Importing\u2026')}
          </div>
        )}
        {report && (
          <div className="form-msg form-msg--ok store-transfer-report" role="status">
            Imported {countLabel(report.entries_imported, 'entry', 'entries')}
            {report.entries_skipped > 0 ? ` (${report.entries_skipped} skipped)` : ''}, {' '}
            {countLabel(report.artifacts_imported, 'artifact', 'artifacts')}, {' '}
            {countLabel(report.blobs_imported, 'new blob', 'new blobs')}
            {report.blobs_reused > 0 ? ` (${report.blobs_reused} reused)` : ''}, {' '}
            {countLabel(report.collections_created, 'new collection', 'new collections')}, {' '}
            {countLabel(report.summaries_imported, 'summary', 'summaries')}.
            {report.warnings?.length > 0 && (
              <ul className="store-transfer-warnings">
                {report.warnings.map((warning, index) => (
                  <li key={index}>{warning}</li>
                ))}
              </ul>
            )}
          </div>
        )}
        {error && <div className="form-msg form-msg--err" role="alert">{error}</div>}
        {running && !uploadPercent && !activeJobUid && (
          <div className="form-msg" role="status">Working\u2026</div>
        )}
      </div>
    </div>
  )
}
