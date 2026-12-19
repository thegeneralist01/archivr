import { useEffect, useRef, useState } from 'react'
import { createStorageBackend, probeSftpHostKey, updateStorageBackend } from '../api'

export const BACKEND_KINDS = [
  ['directory', 'Directory (USB disk, NAS mount)'],
  ['sftp', 'SFTP (another computer over SSH)'],
  ['s3', 'S3-compatible object storage'],
]
export const KIND_LABEL = { directory: 'Directory', sftp: 'SFTP', s3: 'S3' }

const KIND_DEFAULTS = {
  directory: { path: '', expected_uuid: '' },
  sftp: { host: '', port: 22, username: '', root: '', host_key_sha256: '', auth_method: 'key', pool_size: 3 },
  s3: { bucket: '', region: '', endpoint: '', path_style: true, allow_http: false, custom_ca_cert_path: '' },
}

const SFTP_AUTH_METHODS = [
  ['key', 'Private key'],
  ['agent', 'SSH agent'],
  ['password', 'Password'],
  ['none', 'None (Tailscale SSH)'],
]

// Prefill endpoint, region and addressing style; everything stays editable.
export const S3_PRESETS = [
  { id: 'aws', label: 'AWS S3', endpoint: 'https://s3.us-east-1.amazonaws.com', region: 'us-east-1', path_style: false },
  { id: 'r2', label: 'Cloudflare R2', endpoint: 'https://<account-id>.r2.cloudflarestorage.com', region: 'auto', path_style: true },
  { id: 'b2', label: 'Backblaze B2', endpoint: 'https://s3.us-west-004.backblazeb2.com', region: 'us-west-004', path_style: true },
  { id: 'minio', label: 'MinIO', endpoint: 'https://minio.example.com:9000', region: 'us-east-1', path_style: true },
  { id: 'garage', label: 'Garage', endpoint: 'https://garage.example.com:3900', region: 'garage', path_style: true },
]

const keyAuth = form => form.config.auth_method === 'key'

// Write-only secret slots per kind (design §13). `when` hides slots the
// chosen SFTP auth method does not use; hidden slots are never sent.
export const SECRET_SLOTS = {
  directory: [],
  sftp: [
    { slot: 'private_key', label: 'Private key', multiline: true, when: keyAuth },
    { slot: 'passphrase', label: 'Key passphrase', optional: true, when: keyAuth },
    { slot: 'password', label: 'Password', when: form => form.config.auth_method === 'password' },
  ],
  s3: [
    { slot: 'access_key_id', label: 'Access key ID' },
    { slot: 'secret_access_key', label: 'Secret access key' },
  ],
}

export function visibleSecretSlots(form) {
  return (SECRET_SLOTS[form.kind] ?? []).filter(def => !def.when || def.when(form))
}

function initialSecret(savedKind) {
  return { mode: savedKind === 'env' || savedKind === 'file' ? 'ref' : 'value', value: '', ref: '', clearing: false }
}

// Form state for a new backend of `kind`, or for editing `backend` (a <Backend>
// from the status document; secret values are never returned, only their kind).
export function initialBackendForm({ backend = null, kind = 'sftp', archiveUid = '', encryptionEnabled = false } = {}) {
  const k = backend?.kind ?? kind
  const secrets = {}
  for (const def of SECRET_SLOTS[k] ?? []) secrets[def.slot] = initialSecret(backend?.secrets?.[def.slot] ?? null)
  if (backend) {
    const config = { ...KIND_DEFAULTS[k] }
    for (const [field, value] of Object.entries(backend.config ?? {})) config[field] = value ?? KIND_DEFAULTS[k]?.[field] ?? ''
    return {
      id: backend.id,
      label: backend.label ?? '',
      kind: k,
      enabled: backend.enabled !== false,
      priority: backend.priority ?? 10,
      required_for_eviction: !!backend.required_for_eviction,
      encrypt: !!backend.encrypt,
      prefix: backend.prefix ?? '',
      config,
      init_directory: false,
      secrets,
    }
  }
  return {
    id: '',
    label: '',
    kind: k,
    enabled: true,
    priority: 10,
    required_for_eviction: false,
    encrypt: encryptionEnabled,
    prefix: archiveUid ? `archives/${archiveUid}` : '',
    config: { ...KIND_DEFAULTS[k] },
    init_directory: false,
    secrets,
  }
}

const SECRET_REF_RE = /^(env:[A-Za-z_][A-Za-z0-9_]*|file:\S.*)$/

// Request body for POST (create) or PATCH (edit). Secret slots follow the
// openai_api_key rules: an untouched slot is omitted (keep), a cleared slot is
// sent as "" and a typed value is sent as-is; an env:/file: reference goes to
// `secret_refs`. Throws on a malformed reference.
export function buildBackendPayload(form, { isEdit = false } = {}) {
  const config = {}
  for (const [field, value] of Object.entries(form.config)) {
    if (typeof value === 'string') {
      const trimmed = value.trim()
      config[field] = trimmed === '' ? null : trimmed
    } else {
      config[field] = value
    }
  }
  if (form.kind === 'sftp') {
    config.port = Number(config.port)
    config.pool_size = Number(config.pool_size)
  }

  const payload = {
    label: form.label.trim(),
    enabled: form.enabled,
    priority: Number(form.priority),
    required_for_eviction: form.required_for_eviction,
    encrypt: form.encrypt,
    prefix: form.prefix.trim(),
    config,
  }
  if (!isEdit) {
    payload.id = form.id.trim()
    payload.kind = form.kind
  }
  if (form.kind === 'directory') payload.init_directory = !!form.init_directory

  const secrets = {}
  const secretRefs = {}
  for (const def of visibleSecretSlots(form)) {
    const state = form.secrets[def.slot]
    if (!state) continue
    if (state.mode === 'ref' && state.ref.trim()) {
      const ref = state.ref.trim()
      if (!SECRET_REF_RE.test(ref)) throw new Error(`${def.label}: a reference must look like env:VAR_NAME or file:/path.`)
      secretRefs[def.slot] = ref
    } else if (state.mode === 'value' && state.value.trim()) {
      secrets[def.slot] = def.multiline ? state.value : state.value.trim()
    } else if (isEdit && state.clearing) {
      secrets[def.slot] = ''
    }
  }
  if (Object.keys(secrets).length > 0) payload.secrets = secrets
  if (Object.keys(secretRefs).length > 0) payload.secret_refs = secretRefs
  return payload
}

// Pinning is the only way a probed fingerprint reaches the form.
export function pinProbedHostKey(form, probe) {
  return { ...form, config: { ...form.config, host_key_sha256: probe.host_key_sha256 } }
}

export function applyS3Preset(form, presetId) {
  const preset = S3_PRESETS.find(p => p.id === presetId)
  if (!preset) return form
  return { ...form, config: { ...form.config, endpoint: preset.endpoint, region: preset.region, path_style: preset.path_style } }
}

const SAVED_KIND_TEXT = {
  auth_db: 'Saved on the server.',
  env: 'Saved as an environment variable reference.',
  file: 'Saved as a file reference.',
}

// One write-only secret: either a value the server stores in its auth DB or an
// env:/file: reference. Mirrors the instance API-key field: a saved secret
// shows a placeholder and a Clear button; nothing is ever pre-filled.
export function SecretSlotField({ id, def, savedKind, state, isEdit, onChange }) {
  const saved = isEdit && !!savedKind
  const hasInput = state.mode === 'ref' ? state.ref !== '' : state.value !== ''
  const valuePlaceholder = state.clearing
    ? 'Will be cleared on save'
    : saved
      ? '••••••••  (saved — enter new value to replace)'
      : def.optional ? 'Optional' : ''
  const refPlaceholder = state.clearing
    ? 'Will be cleared on save'
    : saved
      ? 'saved — enter new reference to replace'
      : 'env:VAR_NAME or file:/path/to/secret'
  const inputProps = {
    id,
    className: 'field-input',
    autoComplete: 'off',
    spellCheck: false,
  }
  return (
    <div className="form-field storage-secret">
      <label className="form-label" htmlFor={id}>{def.label}</label>
      <div className="storage-secret__modes" role="radiogroup" aria-label={`${def.label} source`}>
        <label className="storage-secret__mode">
          <input type="radio" name={`${id}-mode`} checked={state.mode === 'value'}
            onChange={() => onChange({ mode: 'value' })} />
          Store on server
        </label>
        <label className="storage-secret__mode">
          <input type="radio" name={`${id}-mode`} checked={state.mode === 'ref'}
            onChange={() => onChange({ mode: 'ref' })} />
          env: / file: reference
        </label>
      </div>
      {state.mode === 'ref' ? (
        <input {...inputProps} type="text" placeholder={refPlaceholder} value={state.ref}
          onChange={e => onChange({ ref: e.target.value, clearing: false })} />
      ) : def.multiline ? (
        <textarea {...inputProps} className="field-input storage-secret__key" rows={4} placeholder={valuePlaceholder}
          value={state.value} onChange={e => onChange({ value: e.target.value, clearing: false })} />
      ) : (
        <input {...inputProps} type="password" placeholder={valuePlaceholder} value={state.value}
          onChange={e => onChange({ value: e.target.value, clearing: false })} />
      )}
      {saved && !state.clearing && !hasInput && (
        <button type="button" className="storage-link-btn" onClick={() => onChange({ clearing: true })}>
          Clear saved {def.label.toLowerCase()}
        </button>
      )}
      {state.clearing && (
        <span className="form-hint">
          {def.label} will be removed on save.{' '}
          <button type="button" className="storage-link-btn" onClick={() => onChange({ clearing: false })}>Cancel</button>
        </span>
      )}
      {saved && !state.clearing && <p className="form-hint">{SAVED_KIND_TEXT[savedKind] ?? ''}</p>}
    </div>
  )
}

function CheckboxRow({ checked, onChange, children }) {
  return (
    <label className="checkbox-row">
      <input type="checkbox" checked={!!checked} onChange={e => onChange(e.target.checked)} />
      {children}
    </label>
  )
}

function TextField({ id, label, value, onChange, hint, ...rest }) {
  return (
    <div className="form-field">
      <label className="form-label" htmlFor={id}>{label}</label>
      <input id={id} className="field-input" value={value ?? ''} onChange={e => onChange(e.target.value)}
        aria-describedby={hint ? `${id}-hint` : undefined} {...rest} />
      {hint && <p className="form-hint" id={`${id}-hint`}>{hint}</p>}
    </div>
  )
}

// The probed key waits here until the user compares and pins it.
export function HostKeyProbeResult({ probe, onPin, onDiscard }) {
  return (
    <div className="storage-probe" role="status">
      <p className="form-hint">
        {probe.host}:{probe.port} presented a {probe.key_type || 'host'} key:
      </p>
      <code className="storage-probe__fingerprint">{probe.host_key_sha256}</code>
      <p className="form-hint">
        Compare it with the server's own fingerprint (for example <code>ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub</code>) before pinning.
      </p>
      <div className="storage-actions">
        <button type="button" className="btn-primary" onClick={onPin}>Pin this key</button>
        <button type="button" className="btn-ghost" onClick={onDiscard}>Discard</button>
      </div>
    </div>
  )
}

// Every field of the add/edit form; state lives in StorageBackendDialog.
export function BackendFormFields({
  form, isEdit, savedSecrets = {}, probe = null, probing = false, probeError = null,
  onChange, onConfigChange, onSecretChange, onKindChange, onProbe, onPinProbe, onDiscardProbe, onPreset,
}) {
  const c = form.config
  const fid = name => `storage-backend-${name}`
  return (
    <>
      <div className="storage-form-grid">
        <div className="form-field">
          <label className="form-label" htmlFor={fid('kind')}>Type</label>
          {isEdit ? (
            <input id={fid('kind')} className="field-input" value={KIND_LABEL[form.kind] ?? form.kind} readOnly />
          ) : (
            <select id={fid('kind')} className="field-input" value={form.kind} onChange={e => onKindChange(e.target.value)}>
              {BACKEND_KINDS.map(([value, label]) => <option key={value} value={value}>{label}</option>)}
            </select>
          )}
        </div>
        <TextField id={fid('id')} label="ID" value={form.id} readOnly={isEdit} required={!isEdit}
          pattern="[a-z0-9][a-z0-9\-]*" placeholder="home-pc"
          hint={isEdit ? 'Cannot be changed.' : 'Lowercase letters, digits and dashes. Cannot be changed later.'}
          onChange={value => onChange({ id: value })} />
      </div>
      <TextField id={fid('label')} label="Label" value={form.label} required placeholder="Home PC SSD"
        onChange={value => onChange({ label: value })} />

      {form.kind === 'directory' && (
        <>
          <TextField id={fid('path')} label="Path" value={c.path} required placeholder="/mnt/usb/archivr-remote"
            onChange={value => onConfigChange({ path: value })} />
          <CheckboxRow checked={form.init_directory} onChange={value => onChange({ init_directory: value })}>
            Initialize the directory (write its marker file if missing)
          </CheckboxRow>
          <TextField id={fid('expected-uuid')} label="Expected UUID" value={c.expected_uuid}
            placeholder="Filled in when the directory is initialized"
            hint="Guards against writing to the wrong disk when a mount is missing."
            onChange={value => onConfigChange({ expected_uuid: value })} />
        </>
      )}

      {form.kind === 'sftp' && (
        <>
          <div className="storage-form-grid storage-form-grid--host">
            <TextField id={fid('host')} label="Host" value={c.host} required placeholder="pc.example.ts.net"
              onChange={value => onConfigChange({ host: value })} />
            <TextField id={fid('port')} label="Port" type="number" min={1} max={65535} value={c.port} required
              onChange={value => onConfigChange({ port: value === '' ? '' : Number(value) })} />
          </div>
          <div className="storage-form-grid">
            <TextField id={fid('username')} label="Username" value={c.username} required placeholder="archivr"
              onChange={value => onConfigChange({ username: value })} />
            <TextField id={fid('root')} label="Root directory" value={c.root} required placeholder="/data/archivr"
              onChange={value => onConfigChange({ root: value })} />
          </div>
          <div className="form-field">
            <label className="form-label" htmlFor={fid('host-key')}>Host key (SHA-256)</label>
            <div className="storage-inline">
              <input id={fid('host-key')} className="field-input field-input--flex" value={c.host_key_sha256 ?? ''}
                placeholder="SHA256:…" spellCheck={false}
                onChange={e => onConfigChange({ host_key_sha256: e.target.value })} />
              <button type="button" className="btn-ghost" onClick={onProbe} disabled={probing || !String(c.host).trim()}>
                {probing ? 'Probing\u2026' : 'Probe Host Key'}
              </button>
            </div>
            {probeError && <div className="form-msg form-msg--err">{probeError}</div>}
            {probe && <HostKeyProbeResult probe={probe} onPin={onPinProbe} onDiscard={onDiscardProbe} />}
          </div>
          <div className="form-field">
            <label className="form-label" htmlFor={fid('auth')}>Authentication</label>
            <select id={fid('auth')} className="field-input" value={c.auth_method}
              onChange={e => onConfigChange({ auth_method: e.target.value })}>
              {SFTP_AUTH_METHODS.map(([value, label]) => <option key={value} value={value}>{label}</option>)}
            </select>
          </div>
        </>
      )}

      {form.kind === 's3' && (
        <>
          <div className="form-field">
            <label className="form-label" htmlFor={fid('preset')}>Provider preset</label>
            <select id={fid('preset')} className="field-input" value="" onChange={e => onPreset(e.target.value)}>
              <option value="">Fill in endpoint and region for…</option>
              {S3_PRESETS.map(p => <option key={p.id} value={p.id}>{p.label}</option>)}
            </select>
          </div>
          <TextField id={fid('endpoint')} label="Endpoint" value={c.endpoint} placeholder="https://…"
            hint="Replace any <placeholder> with your own account or host."
            onChange={value => onConfigChange({ endpoint: value })} />
          <div className="storage-form-grid">
            <TextField id={fid('region')} label="Region" value={c.region} placeholder="auto"
              onChange={value => onConfigChange({ region: value })} />
            <TextField id={fid('bucket')} label="Bucket" value={c.bucket} required placeholder="my-archivr-bucket"
              onChange={value => onConfigChange({ bucket: value })} />
          </div>
          <CheckboxRow checked={c.path_style} onChange={value => onConfigChange({ path_style: value })}>
            Path-style addressing (R2, B2, MinIO, Garage)
          </CheckboxRow>
          <CheckboxRow checked={c.allow_http} onChange={value => onConfigChange({ allow_http: value })}>
            Allow plain HTTP (local testing only)
          </CheckboxRow>
          <TextField id={fid('ca')} label="Custom CA certificate" value={c.custom_ca_cert_path}
            placeholder="Optional path to a PEM file on the server"
            onChange={value => onConfigChange({ custom_ca_cert_path: value })} />
        </>
      )}

      {visibleSecretSlots(form).map(def => (
        <SecretSlotField key={def.slot} id={fid(`secret-${def.slot}`)} def={def} isEdit={isEdit}
          savedKind={savedSecrets[def.slot] ?? null} state={form.secrets[def.slot]}
          onChange={patch => onSecretChange(def.slot, patch)} />
      ))}

      <CheckboxRow checked={form.enabled} onChange={value => onChange({ enabled: value })}>Enabled</CheckboxRow>
      <CheckboxRow checked={form.encrypt} onChange={value => onChange({ encrypt: value })}>
        Encrypt files before upload
      </CheckboxRow>
      <CheckboxRow checked={form.required_for_eviction} onChange={value => onChange({ required_for_eviction: value })}>
        Required before local copies are removed
      </CheckboxRow>

      <details className="storage-advanced">
        <summary>Advanced</summary>
        <div className="storage-form-grid">
          <TextField id={fid('priority')} label="Read priority" type="number" min={0} value={form.priority}
            hint="Lower is preferred when reading."
            onChange={value => onChange({ priority: value === '' ? '' : Number(value) })} />
          {form.kind === 'sftp' && (
            <TextField id={fid('pool')} label="Connections" type="number" min={1} max={8} value={c.pool_size}
              hint="Parallel SFTP channels (1–8)."
              onChange={value => onConfigChange({ pool_size: value === '' ? '' : Number(value) })} />
          )}
        </div>
        <TextField id={fid('prefix')} label="Prefix" value={form.prefix} spellCheck={false}
          hint="Folder inside the backend that holds this archive."
          onChange={value => onChange({ prefix: value })} />
      </details>
    </>
  )
}

// Add/Edit dialog. `backend` null means add.
export default function StorageBackendDialog({ open, archiveId, backend, archiveUid, encryptionEnabled, onClose, onSaved }) {
  const dialogRef = useRef(null)
  const isEdit = !!backend
  const [form, setForm] = useState(() => initialBackendForm({ backend, archiveUid, encryptionEnabled }))
  const [probe, setProbe] = useState(null)
  const [probing, setProbing] = useState(false)
  const [probeError, setProbeError] = useState(null)
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState(null)

  useEffect(() => {
    const dialog = dialogRef.current
    if (!dialog) return
    if (open && !dialog.open) dialog.showModal()
    if (!open && dialog.open) dialog.close()
  }, [open])

  useEffect(() => {
    const dialog = dialogRef.current
    if (!dialog) return
    const handler = () => onClose()
    dialog.addEventListener('close', handler)
    return () => dialog.removeEventListener('close', handler)
  }, [onClose])

  useEffect(() => {
    if (!open) return
    setForm(initialBackendForm({ backend, archiveUid, encryptionEnabled }))
    setProbe(null)
    setProbeError(null)
    setError(null)
    setSaving(false)
  }, [open, backend, archiveUid, encryptionEnabled])

  const update = patch => setForm(f => ({ ...f, ...patch }))
  const updateConfig = patch => {
    // A probe answers for one host:port; editing either invalidates it.
    if ('host' in patch || 'port' in patch) setProbe(null)
    setForm(f => ({ ...f, config: { ...f.config, ...patch } }))
  }
  const updateSecret = (slot, patch) => setForm(f => ({ ...f, secrets: { ...f.secrets, [slot]: { ...f.secrets[slot], ...patch } } }))

  async function handleProbe() {
    const host = String(form.config.host).trim()
    const port = Number(form.config.port) || 22
    setProbing(true)
    setProbe(null)
    setProbeError(null)
    try {
      const result = await probeSftpHostKey(archiveId, { host, port })
      setProbe({ ...result, host, port })
    } catch (e) {
      setProbeError(e.message)
    } finally {
      setProbing(false)
    }
  }

  async function handleSubmit(e) {
    e.preventDefault()
    setError(null)
    let payload
    try {
      payload = buildBackendPayload(form, { isEdit })
    } catch (err) {
      setError(err.message)
      return
    }
    setSaving(true)
    try {
      const saved = isEdit
        ? await updateStorageBackend(archiveId, backend.id, payload)
        : await createStorageBackend(archiveId, payload)
      onSaved?.(saved)
      dialogRef.current?.close()
    } catch (err) {
      setError(err.message)
    } finally {
      setSaving(false)
    }
  }

  return (
    <dialog ref={dialogRef} className="capture-dialog storage-dialog" aria-labelledby="storage-backend-title">
      <div className="capture-dialog-inner">
        <div className="capture-dialog-header">
          <h2 className="capture-dialog-title" id="storage-backend-title">
            {isEdit ? `Edit ${backend.label || backend.id}` : 'Add storage backend'}
          </h2>
          <button type="button" className="capture-dialog-close" onClick={() => dialogRef.current?.close()} aria-label="Close">
            <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round">
              <line x1="3" y1="3" x2="13" y2="13" /><line x1="13" y1="3" x2="3" y2="13" />
            </svg>
          </button>
        </div>
        {open && (
          <form onSubmit={handleSubmit}>
            <BackendFormFields
              form={form}
              isEdit={isEdit}
              savedSecrets={backend?.secrets ?? {}}
              probe={probe}
              probing={probing}
              probeError={probeError}
              onChange={update}
              onConfigChange={updateConfig}
              onSecretChange={updateSecret}
              onKindChange={kind => { setProbe(null); setForm(f => ({ ...initialBackendForm({ kind, archiveUid, encryptionEnabled }), id: f.id, label: f.label })) }}
              onProbe={handleProbe}
              onPinProbe={() => { setForm(f => pinProbedHostKey(f, probe)); setProbe(null) }}
              onDiscardProbe={() => setProbe(null)}
              onPreset={id => setForm(f => applyS3Preset(f, id))}
            />
            {error && <div className="form-msg form-msg--err" role="alert">{error}</div>}
            <div className="storage-actions">
              <button type="submit" className="btn-primary" disabled={saving}>
                {saving ? 'Saving\u2026' : isEdit ? 'Save backend' : 'Add backend'}
              </button>
              <button type="button" className="btn-ghost" onClick={() => dialogRef.current?.close()} disabled={saving}>
                Cancel
              </button>
            </div>
          </form>
        )}
      </div>
    </dialog>
  )
}
