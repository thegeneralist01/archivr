// Shared read cache for small archive GETs.
//
// The UI mounts several components that read the same resource (App and the
// context rail both list collections; the rail and preview both fetch
// transcription engines; row prefetch and selection both read entry detail).
// This cache keeps those reads to one in-flight request and a short-lived fresh
// value, and gives mutations one place to invalidate. It is deliberately small
// and synchronous: no background revalidation, no subscriptions.

export const DEFAULT_TTL_MS = 30_000
export const ENGINES_TTL_MS = 5 * 60_000
export const MAX_RECORDS = 256

const records = new Map()
const invalidators = new Set()

const key = (...parts) => parts.join('\u0000')

/** Listen for individual cache keys being invalidated (used by entryPrefetch). */
export function onQueryInvalidated(listener) {
  invalidators.add(listener)
  return () => invalidators.delete(listener)
}

function notifyInvalidated(keys) {
  for (const queryKey of keys) {
    for (const listener of invalidators) listener(queryKey)
  }
}

export const queryKeys = {
  entryDetail: (archiveId, entryUid) => key('entry', archiveId, entryUid, 'detail'),
  entryTags: (archiveId, entryUid) => key('entry', archiveId, entryUid, 'tags'),
  entryCollections: (archiveId, entryUid) => key('entry', archiveId, entryUid, 'collections'),
  entryChildren: (archiveId, entryUid) => key('entry', archiveId, entryUid, 'children'),
  archiveCollections: (archiveId) => key('archive', archiveId, 'collections'),
  transcriptionEngines: () => 'transcription-engines',
}

function trim() {
  while (records.size > MAX_RECORDS) records.delete(records.keys().next().value)
}

/** True when `key` has a settled, unexpired value. */
export function isFresh(queryKey) {
  const rec = records.get(queryKey)
  return !!rec && rec.value !== undefined && !rec.promise && Date.now() < rec.expiresAt
}

/** Resolve a cached value, or run `load` once for concurrent callers. */
export function cachedJson(queryKey, load, { ttlMs = DEFAULT_TTL_MS, force = false } = {}) {
  const existing = records.get(queryKey)
  if (!force && existing && Date.now() < existing.expiresAt) {
    if (existing.promise) return existing.promise
    return Promise.resolve(existing.value)
  }
  if (!force && existing?.promise) return existing.promise

  const promise = Promise.resolve()
    .then(() => load())
    .then(
      (value) => {
        if (records.get(queryKey)?.promise === promise) {
          records.delete(queryKey)
          records.set(queryKey, {
            value,
            expiresAt: Date.now() + ttlMs,
            promise: null,
          })
          trim()
        }
        return value
      },
      (error) => {
        if (records.get(queryKey)?.promise === promise) {
          if (existing?.value !== undefined && !force) {
            records.set(queryKey, { ...existing, promise: null })
          } else {
            records.delete(queryKey)
          }
        }
        throw error
      },
    )
  records.set(queryKey, {
    value: existing?.value,
    expiresAt: existing?.expiresAt ?? 0,
    promise,
  })
  return promise
}

/** Store a value fetched outside `cachedJson` (e.g. entryPrefetch.prime). */
export function primeQuery(queryKey, value, ttlMs = DEFAULT_TTL_MS) {
  records.delete(queryKey)
  records.set(queryKey, { value, expiresAt: Date.now() + ttlMs, promise: null })
  trim()
}

export function invalidateQuery(queryKey) {
  if (records.delete(queryKey)) notifyInvalidated([queryKey])
}

export function invalidateWhere(predicate) {
  const removed = []
  for (const queryKey of [...records.keys()]) {
    if (predicate(queryKey)) {
      records.delete(queryKey)
      removed.push(queryKey)
    }
  }
  notifyInvalidated(removed)
}

export function invalidateEntryQueries(archiveId, entryUid) {
  const prefix = key('entry', archiveId, entryUid, '')
  invalidateWhere((queryKey) => queryKey.startsWith(prefix))
}

export function invalidateArchiveQueries(archiveId) {
  const token = key('archive', archiveId, '')
  const entryToken = key('entry', archiveId, '')
  invalidateWhere((queryKey) => queryKey.startsWith(token) || queryKey.startsWith(entryToken))
}

export function clearQueryCache() {
  const keys = [...records.keys()]
  records.clear()
  notifyInvalidated(keys)
}
