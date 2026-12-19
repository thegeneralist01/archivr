import { afterEach, describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'

const originalWindow = globalThis.window
globalThis.window = { fetch: globalThis.fetch }
const { entryStorageBadge, EntryStorageBadge, createEntryStorageLoader } = await import('./EntryStorageBadge.jsx')
globalThis.window = originalWindow

const originalFetch = globalThis.fetch
afterEach(() => { globalThis.fetch = originalFetch })

const pc = { backend_id: 'pc-sftp', backend_label: 'Home PC SSD', state: 'present', encrypted: true, backend_status: 'online' }
const r2 = { backend_id: 'r2-cold', backend_label: 'Cloudflare R2', state: 'present', encrypted: true, backend_status: 'online' }

function placement({ allLocal, remote = [], offline = false, locations = [pc], local = allLocal, available = true }) {
  return {
    pinned_local: false,
    summary: { all_local: allLocal, remote_backends: remote, offline_only: offline },
    artifacts: [
      { artifact_index: 0, artifact_role: 'thumbnail', local: true, available: true, locations: [] },
      { artifact_index: 1, artifact_role: 'primary_media', local, available, locations },
    ],
  }
}

describe('entry storage badge', () => {
  test('local, remote, local + remote and offline variants', () => {
    expect(entryStorageBadge(placement({ allLocal: true, locations: [] }))).toMatchObject({ variant: 'local', text: 'Local' })
    expect(entryStorageBadge(placement({ allLocal: false, remote: ['pc-sftp'] }))).toMatchObject({ variant: 'remote', text: 'Remote: Home PC SSD' })
    expect(entryStorageBadge(placement({ allLocal: false, remote: ['pc-sftp', 'r2-cold'], locations: [pc, r2] })).text).toBe('Remote: Home PC SSD +1')
    expect(entryStorageBadge(placement({ allLocal: true, remote: ['pc-sftp'] }))).toMatchObject({ variant: 'both', text: 'Local + Remote' })
    const offline = placement({
      allLocal: false, remote: ['pc-sftp'], offline: true, available: false,
      locations: [{ ...pc, backend_status: 'offline' }],
    })
    expect(entryStorageBadge(offline)).toMatchObject({ variant: 'offline', text: 'Offline: Home PC SSD' })
    const html = renderToStaticMarkup(<EntryStorageBadge placement={offline} />)
    expect(html).toContain('storage-badge storage-badge--offline')
    expect(html).toContain('Offline: Home PC SSD')
  })

  test('a late response for a previous entry is ignored after the selection changes', async () => {
    const pending = new Map()
    const signals = new Map()
    globalThis.fetch = (url, options) => {
      signals.set(url, options.signal)
      return new Promise(resolve => pending.set(url, resolve))
    }
    const respond = (uid, body) => pending.get(`/api/archives/a/entries/${uid}/storage`)(Response.json(body))

    const states = []
    const loader = createEntryStorageLoader(state => states.push(state))
    const first = loader.select('a', 'one')
    const second = loader.select('a', 'two')
    expect(signals.get('/api/archives/a/entries/one/storage').aborted).toBe(true)

    respond('two', placement({ allLocal: true, locations: [] }))
    await second
    respond('one', placement({ allLocal: false, remote: ['pc-sftp'] }))
    await first

    const ready = states.filter(s => s.status === 'ready')
    expect(ready).toHaveLength(1)
    expect(ready[0].key).toBe('a:two')
    expect(states.at(-1).key).toBe('a:two')
    expect(loader.isCurrent('a:one')).toBe(false)
    expect(loader.isCurrent('a:two')).toBe(true)
  })
})
