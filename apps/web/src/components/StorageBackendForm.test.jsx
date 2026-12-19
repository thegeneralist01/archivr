import { describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'

const originalWindow = globalThis.window
globalThis.window = { fetch: globalThis.fetch }
const {
  initialBackendForm, buildBackendPayload, pinProbedHostKey, applyS3Preset, SecretSlotField, BackendFormFields,
  SECRET_SLOTS,
} = await import('./StorageBackendForm.jsx')
globalThis.window = originalWindow

const savedS3 = {
  id: 'r2-cold', label: 'Cloudflare R2', kind: 's3', enabled: true, priority: 20, required_for_eviction: false,
  encrypt: true, prefix: 'archives/uid',
  config: { bucket: 'my-bucket', region: 'auto', endpoint: 'https://acct.r2.cloudflarestorage.com', path_style: true, allow_http: false, custom_ca_cert_path: null },
  secrets: { access_key_id: 'env', secret_access_key: 'auth_db' },
}

function withSecret(form, slot, patch) {
  return { ...form, secrets: { ...form.secrets, [slot]: { ...form.secrets[slot], ...patch } } }
}

const noop = () => {}

describe('secret slots', () => {
  test('an untouched saved secret is omitted from the PATCH (keep)', () => {
    const payload = buildBackendPayload(initialBackendForm({ backend: savedS3 }), { isEdit: true })
    expect(payload).not.toHaveProperty('secrets')
    expect(payload).not.toHaveProperty('secret_refs')
    expect(payload).not.toHaveProperty('id')
    expect(payload).not.toHaveProperty('kind')
  })

  test('Clear sends "", a typed value is sent as-is, a reference goes to secret_refs', () => {
    let form = initialBackendForm({ backend: savedS3 })
    // saved as env: → the slot opens in reference mode
    expect(form.secrets.access_key_id.mode).toBe('ref')
    form = withSecret(form, 'secret_access_key', { clearing: true })
    expect(buildBackendPayload(form, { isEdit: true }).secrets).toEqual({ secret_access_key: '' })

    form = withSecret(form, 'secret_access_key', { clearing: false, value: '  s3cr3t  ' })
    form = withSecret(form, 'access_key_id', { ref: 'env:ARCHIVR_R2_ACCESS_KEY_ID' })
    const payload = buildBackendPayload(form, { isEdit: true })
    expect(payload.secrets).toEqual({ secret_access_key: 's3cr3t' })
    expect(payload.secret_refs).toEqual({ access_key_id: 'env:ARCHIVR_R2_ACCESS_KEY_ID' })
  })

  test('rejects a reference that is not env: or file:', () => {
    const form = withSecret(initialBackendForm({ kind: 's3' }), 'access_key_id', { mode: 'ref', ref: 'AKIA123' })
    expect(() => buildBackendPayload(form)).toThrow('env:VAR_NAME or file:/path')
  })

  test('a new backend sends id and kind, and never sends slots its auth method hides', () => {
    let form = { ...initialBackendForm({ kind: 'sftp', archiveUid: 'uid', encryptionEnabled: true }), id: ' home-pc ', label: 'Home PC' }
    form = withSecret(form, 'password', { value: 'hunter2' })
    form = { ...form, config: { ...form.config, auth_method: 'agent', host: 'pc.example', port: '2222' } }
    const payload = buildBackendPayload(form)
    expect(payload.id).toBe('home-pc')
    expect(payload.kind).toBe('sftp')
    expect(payload.prefix).toBe('archives/uid')
    expect(payload.encrypt).toBe(true)
    expect(payload.config.port).toBe(2222)
    expect(payload.config.host_key_sha256).toBeNull()
    expect(payload).not.toHaveProperty('secrets')
    expect(SECRET_SLOTS.sftp.map(s => s.slot)).toEqual(['private_key', 'passphrase', 'password'])
  })

  test('directory backends carry init_directory', () => {
    const form = { ...initialBackendForm({ kind: 'directory' }), id: 'usb', label: 'USB', init_directory: true }
    expect(buildBackendPayload(form).init_directory).toBe(true)
  })

  test('a saved secret renders the write-only placeholder and a Clear button', () => {
    const def = { slot: 'secret_access_key', label: 'Secret access key' }
    const state = { mode: 'value', value: '', ref: '', clearing: false }
    const html = renderToStaticMarkup(<SecretSlotField id="s" def={def} savedKind="auth_db" state={state} isEdit onChange={noop} />)
    expect(html).toContain('saved — enter new value to replace')
    expect(html).toContain('Clear saved secret access key')
    expect(html).toContain('type="password"')
    expect(html).toMatch(/type="password"[^>]*value=""/)

    const clearing = renderToStaticMarkup(<SecretSlotField id="s" def={def} savedKind="auth_db" state={{ ...state, clearing: true }} isEdit onChange={noop} />)
    expect(clearing).toContain('Will be cleared on save')
    expect(clearing).not.toContain('Clear saved')
  })
})

describe('SFTP host key probe', () => {
  const handlers = {
    onChange: noop, onConfigChange: noop, onSecretChange: noop, onKindChange: noop,
    onProbe: noop, onPinProbe: noop, onDiscardProbe: noop, onPreset: noop,
  }
  const probe = { host: 'pc.example', port: 22, host_key_sha256: 'SHA256:47DEQpj8HBSa', key_type: 'ssh-ed25519' }

  test('a probed fingerprint waits for confirmation instead of filling the field', () => {
    const form = { ...initialBackendForm({ kind: 'sftp' }), config: { ...initialBackendForm({ kind: 'sftp' }).config, host: 'pc.example' } }
    const html = renderToStaticMarkup(<BackendFormFields form={form} isEdit={false} probe={probe} {...handlers} />)
    expect(html).toContain('Pin this key')
    expect(html).toContain('presented a ssh-ed25519 key')
    expect(html).toContain('SHA256:47DEQpj8HBSa')
    expect(html).toMatch(/id="storage-backend-host-key"[^>]*value=""/)
    expect(form.config.host_key_sha256).toBe('')
    expect(pinProbedHostKey(form, probe).config.host_key_sha256).toBe('SHA256:47DEQpj8HBSa')
  })
})

describe('S3 presets', () => {
  test('prefill endpoint, region and path style', () => {
    const form = applyS3Preset(initialBackendForm({ kind: 's3' }), 'aws')
    expect(form.config).toMatchObject({ endpoint: 'https://s3.us-east-1.amazonaws.com', region: 'us-east-1', path_style: false })
    expect(applyS3Preset(form, 'r2').config).toMatchObject({ region: 'auto', path_style: true })
  })
})
