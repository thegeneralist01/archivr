import { afterEach, describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'

const originalWindow = globalThis.window
globalThis.window = { fetch: globalThis.fetch }
const { default: StorageOfflineNotice } = await import('./StorageOfflineNotice.jsx')
const { probeStorageError, fetchArtifactText, isStorageError } = await import('../api.js')
globalThis.window = originalWindow

const originalFetch = globalThis.fetch
afterEach(() => { globalThis.fetch = originalFetch })

const offlineBody = {
  error: 'Storage backend "Home PC SSD" is currently unreachable.',
  code: 'storage_backend_offline', backend_id: 'pc-sftp', backend_label: 'Home PC SSD', retry_after_seconds: 30,
}
const offline503 = () => Response.json(offlineBody, { status: 503, headers: { 'Retry-After': '30' } })

describe('offline storage in previews', () => {
  test('a 503 storage_backend_offline renders the message with Retry', async () => {
    const calls = []
    globalThis.fetch = async (url, options) => { calls.push({ url, options }); return offline503() }
    const err = await probeStorageError('/api/archives/a/entries/e/artifacts/0')
    expect(calls[0].options.headers).toEqual({ Range: 'bytes=0-0' })
    expect(err).toMatchObject({ status: 503, code: 'storage_backend_offline', backend_label: 'Home PC SSD', retry_after_seconds: 30 })

    const html = renderToStaticMarkup(<StorageOfflineNotice error={err} onRetry={() => {}} />)
    expect(html).toContain('Stored on Home PC SSD, which is currently offline.')
    expect(html).toContain('>Retry</button>')
    expect(html).toContain('role="alert"')
  })

  test('the probe stays quiet when the media loads or fails for another reason', async () => {
    globalThis.fetch = async () => new Response('x', { status: 206 })
    expect(await probeStorageError('/media')).toBeNull()
    globalThis.fetch = async () => Response.json({ error: 'not found' }, { status: 404 })
    expect(await probeStorageError('/media')).toBeNull()
    globalThis.fetch = async () => { throw new TypeError('network') }
    expect(await probeStorageError('/media')).toBeNull()
  })

  test('text artifacts surface the storage error and keep the concise contract otherwise', async () => {
    globalThis.fetch = async () => offline503()
    const err = await fetchArtifactText('/text').catch(e => e)
    expect(isStorageError(err)).toBe(true)
    expect(err.backend_label).toBe('Home PC SSD')

    globalThis.fetch = async () => new Response('gone', { status: 404 })
    const plain = await fetchArtifactText('/text').catch(e => e)
    expect(plain.message).toBe('HTTP 404')
    expect(isStorageError(plain)).toBe(false)
  })
})
