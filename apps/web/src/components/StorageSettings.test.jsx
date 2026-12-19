import { describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'

// api.js installs its 401 interceptor on window at load; rendering does not fetch.
const originalWindow = globalThis.window
globalThis.window = { fetch: globalThis.fetch }
const { StorageStatusSections } = await import('./StorageSettings.jsx')
globalThis.window = originalWindow

const policy = {
  mode: 'remote_primary', keep_local_below_bytes: 1048576, max_local_bytes: null, min_local_age_hours: 168,
  min_free_disk_bytes: 2147483648, read_cache_max_bytes: 2147483648, read_cache_small_threshold_bytes: 4194304,
}

function configuredStatus(overrides = {}) {
  return {
    archive_uid: '550e8400-e29b-41d4-a716-446655440000',
    configured: true,
    policy,
    backup: { enabled: true, target_backends: ['pc-sftp'], interval_minutes: 360, retain_count: 14, encrypt: true, last_backup_at: '2026-12-19T10:00:00Z' },
    encryption: { enabled: true, key_id: '9f4c2a1b8e7d6c5a', key_loaded: true, key_ref_kind: 'auth_db' },
    local: { blob_count: 3097, blob_bytes: 6497582326, cache_bytes: 0, spool_bytes: 0, disk_free_bytes: 1500000000000, disk_total_bytes: 2000000000000 },
    only_local_count: 12,
    only_local_bytes: 1048576,
    backends: [{
      id: 'pc-sftp', label: 'Home PC SSD', kind: 'sftp', enabled: true, priority: 10, required_for_eviction: true,
      encrypt: true, prefix: 'archives/550e8400', config: { host: 'pc.example.ts.net', port: 22 },
      secrets: { private_key: 'auth_db', passphrase: null, password: null },
      status: 'offline', error_code: 'storage_backend_offline', last_error: 'connection refused',
      last_ok_at: null, last_sync_at: '2026-12-19T09:00:00Z', last_backup_at: null, last_scrub_at: null,
      present_count: 3085, present_bytes: 6496533750, pending_upload_count: 12, pending_upload_bytes: 1048576, pending_delete_count: 3,
    }],
    ...overrides,
  }
}

function unconfiguredStatus() {
  return configuredStatus({
    configured: false,
    policy: { ...policy, mode: 'local_only' },
    backup: { enabled: false, target_backends: [], interval_minutes: 360, retain_count: 14, encrypt: false, last_backup_at: null },
    encryption: { enabled: false, key_id: null, key_loaded: false, key_ref_kind: null },
    only_local_count: 0,
    only_local_bytes: 0,
    backends: [],
  })
}

const render = (status, isOwner = false) => renderToStaticMarkup(
  <StorageStatusSections archiveId="personal" status={status} isOwner={isOwner} onStatus={() => {}} onChanged={() => {}} />,
)

describe('Settings › Storage status', () => {
  test('renders a configured archive: policy, usage, backend health and encryption', () => {
    const html = render(configuredStatus())
    expect(html).toMatch(/<option value="remote_primary" selected="">Remote primary<\/option>/)
    expect(html).toContain('Files move to remote backends once synced')
    expect(html).toContain('1.4 TB free of 1.8 TB')
    expect(html).toContain('12 files (1.0 MB) are not on any remote backend yet.')
    expect(html).toContain('Home PC SSD')
    expect(html).toContain('storage-pill storage-pill--offline')
    expect(html).toContain('connection refused')
    expect(html).toContain('12 uploads (1.0 MB)')
    expect(html).toContain('3 deletions')
    expect(html).toContain('Test Connection')
    expect(html).toContain('Enabled · Key ID 9f4c…')
    expect(html).not.toContain('has no storage configuration yet')
    // tiered-only fields stay hidden outside tiered mode
    expect(html).not.toContain('Local budget')
  })

  test('renders an unconfigured archive as local-only with no backends and encryption off', () => {
    const html = render(unconfiguredStatus())
    expect(html).toContain('has no storage configuration yet')
    expect(html).toMatch(/<option value="local_only" selected="">Local only<\/option>/)
    expect(html).toContain('No remote backends.')
    expect(html).toContain('Add backend')
    expect(html).toContain('>Disabled<')
    expect(html).toContain('Only the owner can turn on encryption.')
    expect(html).not.toContain('Set up encryption')
    expect(html).toContain('Last backup: never')
  })

  test('offers the encryption wizard only to the owner', () => {
    expect(render(unconfiguredStatus(), true)).toContain('Set up encryption')
  })

  test('shows the tiered budget fields in tiered mode', () => {
    const html = render(configuredStatus({ policy: { ...policy, mode: 'tiered', max_local_bytes: 10737418240 } }))
    expect(html).toContain('Local budget')
    expect(html).toContain('Keep new files for (hours)')
  })

  test('warns when the encryption key is not loaded', () => {
    const html = render(configuredStatus({ encryption: { enabled: true, key_id: 'abcd1234', key_loaded: false, key_ref_kind: 'env' } }))
    expect(html).toContain('The key is not loaded')
    expect(html).toContain('Key read from an environment variable.')
  })
})
