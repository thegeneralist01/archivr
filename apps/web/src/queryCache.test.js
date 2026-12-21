import { describe, expect, test } from 'bun:test'
import {
  cachedJson,
  clearQueryCache,
  invalidateQuery,
  invalidateWhere,
  onQueryInvalidated,
  primeQuery,
} from './queryCache'

const flush = () => new Promise(resolve => setTimeout(resolve, 0))

describe('queryCache', () => {
  test('coalesces concurrent reads and serves the fresh value', async () => {
    clearQueryCache()
    let calls = 0
    let resolve
    const load = () => new Promise(r => { calls++; resolve = r })
    const a = cachedJson('k', load, { ttlMs: 1000 })
    const b = cachedJson('k', load, { ttlMs: 1000 })
    await flush()
    expect(calls).toBe(1)
    resolve('v')
    expect(await a).toBe('v')
    expect(await b).toBe('v')
    expect(await cachedJson('k', load, { ttlMs: 1000 })).toBe('v')
    expect(calls).toBe(1)
  })

  test('force and invalidation bypass a fresh value', async () => {
    clearQueryCache()
    let calls = 0
    const load = async () => ++calls
    expect(await cachedJson('k', load, { ttlMs: 1000 })).toBe(1)
    expect(await cachedJson('k', load, { ttlMs: 1000 })).toBe(1)
    expect(await cachedJson('k', load, { ttlMs: 1000, force: true })).toBe(2)
    invalidateQuery('k')
    expect(await cachedJson('k', load, { ttlMs: 1000 })).toBe(3)
  })

  test('invalidation notifies listeners and can remove by predicate', async () => {
    clearQueryCache()
    const seen = []
    const stop = onQueryInvalidated(key => seen.push(key))
    try {
      primeQuery('entry\u0000a\u0000e1\u0000detail', 'x')
      primeQuery('entry\u0000a\u0000e2\u0000detail', 'y')
      invalidateWhere(key => key.includes('\u0000e1\u0000'))
      expect(seen).toEqual(['entry\u0000a\u0000e1\u0000detail'])
      expect(await cachedJson('entry\u0000a\u0000e2\u0000detail', async () => 'fresh')).toBe('y')
    } finally {
      stop()
    }
  })
})
