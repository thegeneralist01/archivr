import { useEffect, useRef, useState } from 'react'
import { initStorageEncryption } from '../api'

const KEY_REF_KIND_TEXT = {
  auth_db: 'Key stored in the server auth database.',
  env: 'Key read from an environment variable.',
  file: 'Key read from a file on the server.',
}

export function recoveryKitFilename(archiveUid) {
  return `archivr-recovery-kit-${archiveUid || 'archive'}.txt`
}

export function downloadRecoveryKit(text, archiveUid) {
  const url = URL.createObjectURL(new Blob([text], { type: 'text/plain;charset=utf-8' }))
  const a = document.createElement('a')
  a.href = url
  a.download = recoveryKitFilename(archiveUid)
  document.body.appendChild(a)
  a.click()
  document.body.removeChild(a)
  setTimeout(() => URL.revokeObjectURL(url), 1000)
}

// The wizard can always be dismissed before the key exists; once it is shown
// it stays open until the user confirms they saved it.
export function wizardCanClose({ step, acknowledged }) {
  return step !== 'key' || acknowledged
}

// Settings label, e.g. "Enabled · Key ID 9f4c…".
export function encryptionStatusLabel(encryption) {
  if (!encryption?.enabled) return 'Disabled'
  return encryption.key_id ? `Enabled · Key ID ${encryption.key_id.slice(0, 4)}…` : 'Enabled'
}

// Final step: the recovery key is shown exactly once.
export function RecoveryKeyStep({ result, archiveUid, acknowledged, onAcknowledge, onDownload, onDone }) {
  const [copied, setCopied] = useState(false)
  async function copy() {
    try {
      await navigator.clipboard.writeText(result.recovery_key)
      setCopied(true)
    } catch {
      setCopied(false)
    }
  }
  return (
    <div className="storage-wizard">
      <p className="form-hint">
        Encryption is on (key ID <span className="ytdlp-path">{result.key_id}</span>). This recovery key is the only way to
        read your remote files and backups on a new machine. It will not be shown again.
      </p>
      <code className="storage-recovery-key" aria-label="Recovery key">{result.recovery_key}</code>
      <div className="storage-actions">
        <button type="button" className="btn-primary" onClick={onDownload}>Download Recovery Kit</button>
        <button type="button" className="btn-ghost" onClick={copy}>{copied ? 'Copied' : 'Copy key'}</button>
      </div>
      <p className="form-hint">Saves {recoveryKitFilename(archiveUid)}. Keep it somewhere other than this server.</p>
      <label className="checkbox-row">
        <input type="checkbox" checked={acknowledged} onChange={e => onAcknowledge(e.target.checked)} />
        I have saved the recovery key
      </label>
      <div className="storage-actions">
        <button type="button" className="btn-primary" disabled={!acknowledged} onClick={onDone}>Done</button>
      </div>
    </div>
  )
}

function SetupStep({ source, setSource, importKey, setImportKey, storage, setStorage, keyRef, setKeyRef, busy, error, onSubmit, onCancel }) {
  return (
    <form className="storage-wizard" onSubmit={onSubmit}>
      <fieldset className="storage-fieldset">
        <legend className="form-label">Master key</legend>
        <label className="checkbox-row">
          <input type="radio" name="enc-source" checked={source === 'generate'} onChange={() => setSource('generate')} />
          Generate a new key
        </label>
        <label className="checkbox-row">
          <input type="radio" name="enc-source" checked={source === 'import'} onChange={() => setSource('import')} />
          Import an existing recovery key
        </label>
        {source === 'import' && (
          <div className="form-field">
            <label className="form-label" htmlFor="enc-import-key">Recovery key</label>
            <textarea id="enc-import-key" className="field-input storage-secret__key" rows={3} required autoComplete="off"
              spellCheck={false} placeholder="archivrkey1…" value={importKey} onChange={e => setImportKey(e.target.value)} />
            <p className="form-hint">Use the key of an archive restored from another machine to read its existing remote files.</p>
          </div>
        )}
      </fieldset>
      <fieldset className="storage-fieldset">
        <legend className="form-label">Key storage</legend>
        <label className="checkbox-row">
          <input type="radio" name="enc-storage" checked={storage === 'auth_db'} onChange={() => setStorage('auth_db')} />
          Server auth database (default)
        </label>
        <label className="checkbox-row">
          <input type="radio" name="enc-storage" checked={storage === 'ref'} onChange={() => setStorage('ref')} />
          Environment variable or file
        </label>
        {storage === 'ref' && (
          <div className="form-field">
            <label className="form-label" htmlFor="enc-key-ref">Reference</label>
            <input id="enc-key-ref" className="field-input" required autoComplete="off" spellCheck={false}
              pattern="(env:[A-Za-z_][A-Za-z0-9_]*|file:\S.*)" placeholder="file:/run/secrets/archivr-master.key"
              value={keyRef} onChange={e => setKeyRef(e.target.value)} />
            <p className="form-hint">
              You place the recovery key at this reference yourself (secret file, EnvironmentFile); the next step shows it.
              The command-line tool can read encrypted files only through env: or file: references.
            </p>
          </div>
        )}
      </fieldset>
      {error && <div className="form-msg form-msg--err" role="alert">{error}</div>}
      <div className="storage-actions">
        <button type="submit" className="btn-primary" disabled={busy}>{busy ? 'Enabling\u2026' : 'Enable encryption'}</button>
        <button type="button" className="btn-ghost" onClick={onCancel} disabled={busy}>Cancel</button>
      </div>
    </form>
  )
}

export function EncryptionWizard({ open, archiveId, archiveUid, onClose, onEnabled }) {
  const dialogRef = useRef(null)
  const [step, setStep] = useState('setup')
  const [source, setSource] = useState('generate')
  const [importKey, setImportKey] = useState('')
  const [storage, setStorage] = useState('auth_db')
  const [keyRef, setKeyRef] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState(null)
  const [result, setResult] = useState(null)
  const [acknowledged, setAcknowledged] = useState(false)
  const closable = wizardCanClose({ step, acknowledged })
  const closableRef = useRef(closable)
  closableRef.current = closable

  useEffect(() => {
    const dialog = dialogRef.current
    if (!dialog) return
    if (open && !dialog.open) dialog.showModal()
    if (!open && dialog.open) dialog.close()
  }, [open])

  useEffect(() => {
    const dialog = dialogRef.current
    if (!dialog) return
    // Escape fires "cancel"; refuse it while the recovery key is unsaved. A
    // browser may still force-close on a repeated Escape, so reopen then.
    const onCancel = event => { if (!closableRef.current) event.preventDefault() }
    const onDialogClose = () => {
      if (!closableRef.current) {
        dialog.showModal()
        return
      }
      onClose()
    }
    dialog.addEventListener('cancel', onCancel)
    dialog.addEventListener('close', onDialogClose)
    return () => {
      dialog.removeEventListener('cancel', onCancel)
      dialog.removeEventListener('close', onDialogClose)
    }
  }, [onClose])

  useEffect(() => {
    if (!open) return
    setStep('setup')
    setSource('generate')
    setImportKey('')
    setStorage('auth_db')
    setKeyRef('')
    setBusy(false)
    setError(null)
    setResult(null)
    setAcknowledged(false)
  }, [open])

  function close() {
    if (closableRef.current) dialogRef.current?.close()
  }

  async function handleSubmit(event) {
    event.preventDefault()
    setBusy(true)
    setError(null)
    try {
      const res = await initStorageEncryption(archiveId, {
        recoveryKey: source === 'import' ? importKey.trim() : null,
        keyRef: storage === 'ref' ? keyRef.trim() : null,
      })
      setResult(res)
      setStep('key')
      onEnabled?.()
    } catch (e) {
      setError(e.status === 409 ? 'Encryption is already enabled for this archive.' : e.message)
    } finally {
      setBusy(false)
    }
  }

  return (
    <dialog ref={dialogRef} className="capture-dialog storage-dialog" aria-labelledby="storage-encryption-title">
      <div className="capture-dialog-inner">
        <div className="capture-dialog-header">
          <h2 className="capture-dialog-title" id="storage-encryption-title">
            {step === 'key' ? 'Save your recovery key' : 'Set up encryption'}
          </h2>
          {closable && (
            <button type="button" className="capture-dialog-close" onClick={close} aria-label="Close">
              <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round">
                <line x1="3" y1="3" x2="13" y2="13" /><line x1="13" y1="3" x2="3" y2="13" />
              </svg>
            </button>
          )}
        </div>
        {open && step === 'setup' && (
          <SetupStep source={source} setSource={setSource} importKey={importKey} setImportKey={setImportKey}
            storage={storage} setStorage={setStorage} keyRef={keyRef} setKeyRef={setKeyRef}
            busy={busy} error={error} onSubmit={handleSubmit} onCancel={close} />
        )}
        {open && step === 'key' && result && (
          <RecoveryKeyStep result={result} archiveUid={archiveUid} acknowledged={acknowledged}
            onAcknowledge={setAcknowledged}
            onDownload={() => downloadRecoveryKit(result.recovery_kit_text, archiveUid)}
            onDone={close} />
        )}
      </div>
    </dialog>
  )
}

export default function EncryptionCard({ archiveId, archiveUid, encryption, isOwner, onChanged }) {
  const [wizardOpen, setWizardOpen] = useState(false)
  const enabled = !!encryption?.enabled
  return (
    <div className="form-section">
      <h2>Encryption</h2>
      <div className="storage-inline">
        <span className={`status-badge ${enabled ? 'status-active' : 'status-disabled'}`}>{encryptionStatusLabel(encryption)}</span>
        {enabled && encryption.key_ref_kind && <span className="form-hint">{KEY_REF_KIND_TEXT[encryption.key_ref_kind]}</span>}
      </div>
      {enabled && encryption.key_loaded === false && (
        <div className="form-msg form-msg--err" role="alert">
          The key is not loaded, so encrypted files cannot be read or uploaded. Check the key reference on the server.
        </div>
      )}
      {!enabled && (
        <>
          <p className="form-hint storage-gap">
            Encrypts files on backends marked “Encrypt files before upload” with a key that never leaves this server.
          </p>
          {isOwner ? (
            <button type="button" className="btn-ghost" onClick={() => setWizardOpen(true)}>Set up encryption</button>
          ) : (
            <p className="form-hint">Only the owner can turn on encryption.</p>
          )}
        </>
      )}
      {isOwner && (
        <EncryptionWizard open={wizardOpen} archiveId={archiveId} archiveUid={archiveUid}
          onClose={() => setWizardOpen(false)} onEnabled={onChanged} />
      )}
    </div>
  )
}
