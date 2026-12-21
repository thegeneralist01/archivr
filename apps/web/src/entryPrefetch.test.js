import { describe, expect, test } from 'bun:test'

// entryPrefetch.js imports api.js, which reads window.fetch at load time to
// install its 401 interceptor. Shim window only for the import.
const originalWindow = globalThis.window
globalThis.window = { fetch: globalThis.fetch }
const { createPrefetcher, neighborOffsets, prefetchEntry } = await import('./entryPrefetch.js')
globalThis.window = originalWindow

// Loader whose requests resolve only when the test says so.
function controlledLoader() {
  const calls = []
  const load = (archiveId, uid) => new Promise((resolve, reject) => calls.push({ archiveId, uid, resolve, reject }))
  return { calls, load }
}

const flush = () => new Promise(resolve => setTimeout(resolve, 0))

describe('createPrefetcher', () => {
  test('keeps a settled prefetch hot for the next take', async () => {
    const { calls, load } = controlledLoader()
    const p = createPrefetcher({ loaders: { detail: load } })
    p.prefetch('detail', 'a', 'e1')
    await flush()
    calls[0].resolve({ uid: 'e1' })
    await flush()
    const rec = p.take('detail', 'a', 'e1')
    expect(rec.state).toBe('done')
    expect(rec.value).toEqual({ uid: 'e1' })
    const again = p.take('detail', 'a', 'e1')
    expect(again.value).toEqual({ uid: 'e1' })
    expect(calls).toHaveLength(1)
  })

  test('shares an in-flight request instead of starting another', async () => {
    const { calls, load } = controlledLoader()
    const p = createPrefetcher({ loaders: { detail: load } })
    p.prefetch('detail', 'a', 'e1')
    p.prefetch('detail', 'a', 'e1')
    await flush()
    expect(calls).toHaveLength(1)
    const rec = p.take('detail', 'a', 'e1')
    expect(rec.state).toBe('loading')
    calls[0].resolve('v')
    expect(await rec.promise).toBe('v')
  })

  test('caps concurrency and starts the newest queued request first', async () => {
    const { calls, load } = controlledLoader()
    const p = createPrefetcher({ loaders: { detail: load }, maxInFlight: 2 })
    for (const uid of ['e1', 'e2', 'e3', 'e4']) p.prefetch('detail', 'a', uid)
    await flush()
    expect(calls.map(c => c.uid)).toEqual(['e4', 'e3'])
    calls[0].resolve('v4')
    await flush()
    expect(calls.map(c => c.uid)).toEqual(['e4', 'e3', 'e2'])
  })

  test('take starts a queued request immediately, past the cap', async () => {
    const { calls, load } = controlledLoader()
    const p = createPrefetcher({ loaders: { detail: load }, maxInFlight: 1 })
    p.prefetch('detail', 'a', 'e1')
    p.prefetch('detail', 'a', 'e2')
    await flush()
    expect(calls.map(c => c.uid)).toEqual(['e2'])
    const rec = p.take('detail', 'a', 'e1')
    expect(rec.state).toBe('loading')
    expect(calls.map(c => c.uid)).toEqual(['e2', 'e1'])
  })

  test('drops the oldest queued request past the queue limit', async () => {
    const { calls, load } = controlledLoader()
    const p = createPrefetcher({ loaders: { detail: load }, maxInFlight: 0, maxQueued: 2 })
    for (const uid of ['e1', 'e2', 'e3']) p.prefetch('detail', 'a', uid)
    expect(p.take('detail', 'a', 'e1')).toBeNull()
    expect(p.take('detail', 'a', 'e3')).not.toBeNull()
    expect(calls.map(c => c.uid)).toEqual(['e3'])
  })

  test('expired results are refetched', async () => {
    let t = 0
    const { calls, load } = controlledLoader()
    const p = createPrefetcher({ loaders: { detail: load }, ttlMs: 100, now: () => t })
    p.prefetch('detail', 'a', 'e1')
    await flush()
    calls[0].resolve('old')
    await flush()
    t = 150
    expect(p.take('detail', 'a', 'e1')).toBeNull()
    p.prefetch('detail', 'a', 'e1')
    await flush()
    expect(calls).toHaveLength(2)
  })

  test('a failed prefetch is forgotten so the next take fetches fresh', async () => {
    const { calls, load } = controlledLoader()
    const p = createPrefetcher({ loaders: { detail: load } })
    p.prefetch('detail', 'a', 'e1')
    await flush()
    calls[0].reject(new Error('503'))
    await flush()
    expect(p.take('detail', 'a', 'e1')).toBeNull()
  })

  test('invalidate forgets only the given archive and entries', async () => {
    const { calls, load } = controlledLoader()
    const p = createPrefetcher({ loaders: { detail: load } })
    p.prefetch('detail', 'a', 'e1')
    p.prefetch('detail', 'a', 'e2')
    p.prefetch('detail', 'b', 'e1')
    await flush()
    calls.forEach(c => c.resolve(c.uid))
    await flush()
    p.invalidate('a', new Set(['e1']))
    expect(p.take('detail', 'a', 'e1')).toBeNull()
    expect(p.take('detail', 'a', 'e2')).not.toBeNull()
    expect(p.take('detail', 'b', 'e1')).not.toBeNull()
  })

  test('prime stores a result for the next take', async () => {
    const p = createPrefetcher({ loaders: {} })
    p.prime('detail', 'a', 'e1', 'v')
    const rec = p.take('detail', 'a', 'e1')
    expect(rec.state).toBe('done')
    expect(await rec.promise).toBe('v')
  })
})

describe('prefetchEntry', () => {
  test('guests prefetch detail only; signed-in users also tags and collections', async () => {
    const started = []
    const loaders = Object.fromEntries(['detail', 'tags', 'collections'].map(kind =>
      [kind, (_archiveId, uid) => { started.push(`${kind}:${uid}`); return Promise.resolve(null) }]))
    const p = createPrefetcher({ loaders, maxInFlight: 1 })
    prefetchEntry('a', 'guest', { signedIn: false }, p)
    prefetchEntry('a', 'user', { signedIn: true }, p)
    for (let i = 0; i < 5; i++) await flush()
    expect(started[0]).toBe('detail:user')
    expect(started.toSorted()).toEqual(['collections:user', 'detail:guest', 'detail:user', 'tags:user'])
  })

  test('container rows prefetch children too', async () => {
    const started = []
    const loaders = Object.fromEntries(['detail', 'tags', 'collections', 'children'].map(kind =>
      [kind, (_archiveId, uid) => { started.push(`${kind}:${uid}`); return Promise.resolve(null) }]))
    const p = createPrefetcher({ loaders, maxInFlight: 1 })
    prefetchEntry('a', 'container', { signedIn: false, hasChildren: true }, p)
    for (let i = 0; i < 5; i++) await flush()
    expect(started).toEqual(['detail:container', 'children:container'])
  })
})

describe('neighborOffsets', () => {
  test('queues the nearest row in the direction of travel last, so it starts first', () => {
    expect(neighborOffsets(1)).toEqual([-2, 2, -1, 1])
    expect(neighborOffsets(-3)).toEqual([2, -2, 1, -1])
    expect(neighborOffsets(0)).toEqual([-2, 2, -1, 1])
  })
})
