import { afterEach, describe, expect, test } from 'bun:test'

// api.js reads window.fetch at load time to install its 401 interceptor. Shim
// window only for the import; the calls below use the global fetch, which is
// the one api.js reaches at call time.
const originalWindow = globalThis.window
globalThis.window = { fetch: globalThis.fetch }
const api = await import('./api.js')
globalThis.window = originalWindow

const originalFetch = globalThis.fetch
afterEach(() => { globalThis.fetch = originalFetch })

function mockFetch(response) {
  const calls = []
  globalThis.fetch = async (url, options = {}) => {
    calls.push({ url, method: options.method ?? 'GET', body: options.body })
    return response
  }
  return calls
}

describe('token and session API calls', () => {
  test('createToken defaults to full access with no expiry', async () => {
    const calls = mockFetch(new Response(JSON.stringify({ raw_token: 'x' }), { status: 200 }))
    await api.createToken('cli')
    expect(calls).toHaveLength(1)
    expect(calls[0].url).toBe('/api/auth/tokens')
    expect(calls[0].method).toBe('POST')
    expect(JSON.parse(calls[0].body)).toEqual({ name: 'cli', expires_in_days: null, scope: 'full' })
  })

  test('createToken forwards expiry and read-only scope', async () => {
    const calls = mockFetch(new Response('{}', { status: 200 }))
    await api.createToken('ci', { expiresInDays: 30, scope: 'read' })
    expect(JSON.parse(calls[0].body)).toEqual({ name: 'ci', expires_in_days: 30, scope: 'read' })
  })

  test('listSessions issues a GET to the sessions route', async () => {
    const calls = mockFetch(new Response('[]', { status: 200 }))
    expect(await api.listSessions()).toEqual([])
    expect(calls[0].url).toBe('/api/auth/sessions')
    expect(calls[0].method).toBe('GET')
  })

  test('revokeSession encodes the handle as a single path segment', async () => {
    const calls = mockFetch(new Response(null, { status: 204 }))
    await api.revokeSession('a/b c')
    expect(calls[0].url).toBe('/api/auth/sessions/a%2Fb%20c')
    expect(calls[0].method).toBe('DELETE')
  })

  test('revokeOtherSessions resolves to the revoked count', async () => {
    const calls = mockFetch(new Response(JSON.stringify({ revoked: 2 }), { status: 200 }))
    expect(await api.revokeOtherSessions()).toEqual({ revoked: 2 })
    expect(calls[0].url).toBe('/api/auth/sessions')
    expect(calls[0].method).toBe('DELETE')
  })

  test('server error messages reach the caller', async () => {
    mockFetch(new Response(JSON.stringify({ error: 'cannot revoke current session' }), { status: 400 }))
    await expect(api.revokeSession('h')).rejects.toThrow('cannot revoke current session')
  })

  test('deleteAdminUser issues a DELETE for the user uid', async () => {
    const calls = mockFetch(new Response(null, { status: 204 }))
    await api.deleteAdminUser('user-1')
    expect(calls[0].url).toBe('/api/admin/users/user-1')
    expect(calls[0].method).toBe('DELETE')
  })
})

describe('crawl capture API', () => {
  test('forwards all typed crawl options', async () => {
    const calls = mockFetch(new Response('{"job_uid":"crawl-one","status":"pending"}', { status: 202 }))
    const options = {
      crawl: true, crawl_max_depth: 2, crawl_max_pages: 25, crawl_scope: 'host',
      crawl_respect_robots: false, crawl_include_files: true, crawl_max_file_mib: 0,
    }
    await api.submitCapture('personal', 'https://example.com/docs/', 'best', options)
    expect(calls[0].method).toBe('POST')
    expect(calls[0].url).toBe('/api/archives/personal/captures')
    expect(JSON.parse(calls[0].body)).toEqual({ locator: 'https://example.com/docs/', ...options })
  })

  test('drops incorrectly typed crawl options', async () => {
    const calls = mockFetch(new Response('{}', { status: 202 }))
    await api.submitCapture('a', 'https://example.com', null, {
      crawl: 'true', crawl_max_depth: 1.5, crawl_max_pages: '10', crawl_scope: 'all',
      crawl_respect_robots: 1, crawl_include_files: null, crawl_max_file_mib: NaN,
    })
    expect(JSON.parse(calls[0].body)).toEqual({ locator: 'https://example.com' })
  })

  test('stops a job with a body-less POST and returns the accepted state', async () => {
    const result = { job_uid: 'crawl-one', status: 'running', cancel_requested: true }
    const calls = mockFetch(new Response(JSON.stringify(result), { status: 202 }))
    expect(await api.cancelCaptureJob('personal', 'crawl-one')).toEqual(result)
    expect(calls).toEqual([{ url: '/api/archives/personal/capture_jobs/crawl-one/cancel', method: 'POST', body: undefined }])
  })

  test('preserves cancellation errors and status', async () => {
    mockFetch(new Response('{"error":"capture job has already finished"}', { status: 409 }))
    let error
    try { await api.cancelCaptureJob('personal', 'done') } catch (err) { error = err }
    expect(error.message).toBe('capture job has already finished')
    expect(error.status).toBe(409)
  })
})

describe('downloadEntryExport', () => {
  test('builds correct query string', async () => {
    const fakeBlob = new Blob(['zip-content'], { type: 'application/zip' })
    const headers = new Headers({ 'Content-Disposition': 'attachment; filename="my-export.zip"' })
    const calls = mockFetch(new Response(fakeBlob, { status: 200, headers }))
    const result = await api.downloadEntryExport('a', {
      entryUids: ['u1', 'u2'],
      format: 'pdf',
      layout: 'separate',
      credit: false,
    })
    expect(calls).toHaveLength(1)
    expect(calls[0].url).toBe('/api/archives/a/export?entries=u1%2Cu2&format=pdf&layout=separate&credit=false')
    expect(result.filename).toBe('my-export.zip')
  })

  test('throws the server error text on failure', async () => {
    mockFetch(new Response(JSON.stringify({ error: 'select at most 100 entries' }), { status: 400 }))
    await expect(
      api.downloadEntryExport('a', { entryUids: ['u1'], format: 'html', layout: 'together', credit: true })
    ).rejects.toThrow('select at most 100 entries')
  })
})

describe('entry transcription API', () => {
  test('fetchEntryTranscription GETs the transcription endpoint', async () => {
    const payload = { entry_uid: 'e1', transcribable: true, tracks: [] }
    const calls = mockFetch(new Response(JSON.stringify(payload), { status: 200 }))
    expect(await api.fetchEntryTranscription('personal', 'e1')).toEqual(payload)
    expect(calls[0]).toEqual({ url: '/api/archives/personal/entries/e1/transcription', method: 'GET', body: undefined })
  })

  test('requestEntryTranscription POSTs engine and optional language', async () => {
    const calls = mockFetch(new Response(JSON.stringify({ transcription_uid: 'trn_1', status: 'pending' }), { status: 202 }))
    await api.requestEntryTranscription('personal', 'e1', { engine: 'whisper', language: 'de' })
    expect(calls[0].url).toBe('/api/archives/personal/entries/e1/transcription')
    expect(calls[0].method).toBe('POST')
    expect(JSON.parse(calls[0].body)).toEqual({ engine: 'whisper', language: 'de' })
  })

  test('requestEntryTranscription surfaces 409 error message and status', async () => {
    mockFetch(new Response(JSON.stringify({ error: 'A transcription is already in progress for this entry.' }), { status: 409 }))
    let err
    try { await api.requestEntryTranscription('personal', 'e1', { engine: 'whisper' }) } catch (e) { err = e }
    expect(err.message).toBe('A transcription is already in progress for this entry.')
    expect(err.status).toBe(409)
  })
})
