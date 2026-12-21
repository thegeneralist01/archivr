// Entry prefetching. The archive list warms the per-entry requests the detail
// rail makes on selection (detail, tags, collections) for the rows around the
// selection and the rows the pointer is on or heading towards (pointerIntent.js).
//
// A prefetched result is handed out once: `take` removes it, so data shown after
// a mutation always comes from a fresh request. Results also expire after a TTL
// and bulk mutations call `invalidate`, which bounds staleness for rows that were
// changed without being selected.

import { fetchEntryDetail, fetchEntryTags, listEntryCollections, fetchEntryChildren } from './api'
import {
  queryKeys,
  invalidateArchiveQueries,
  invalidateEntryQueries,
  onQueryInvalidated,
} from './queryCache'

export const PREFETCH_TTL_MS = 30_000

const cacheKeyFor = (kind, archiveId, uid) => {
  if (kind === 'detail') return queryKeys.entryDetail(archiveId, uid)
  if (kind === 'tags') return queryKeys.entryTags(archiveId, uid)
  if (kind === 'collections') return queryKeys.entryCollections(archiveId, uid)
  if (kind === 'children') return queryKeys.entryChildren(archiveId, uid)
  return null
}
// Rows prefetched on each side of the selection.
export const NEIGHBOR_RADIUS = 2

export function createPrefetcher({
  loaders,
  ttlMs = PREFETCH_TTL_MS,
  maxRecords = 64,
  maxInFlight = 4,
  maxQueued = 12,
  now = Date.now,
}) {
  // key → { kind, archiveId, uid, state: 'queued'|'loading'|'done', at, value, promise }.
  // Map order is age order, oldest first.
  const records = new Map()
  // Queued keys, newest last; the newest is started first because it reflects
  // the user's latest intent.
  const queue = []
  let inFlight = 0
  let pumpScheduled = false

  const keyOf = (kind, archiveId, uid) => `${kind}\u0000${archiveId}\u0000${uid}`
  const fresh = rec => now() - rec.at < ttlMs

  function unqueue(key) {
    const i = queue.lastIndexOf(key)
    if (i !== -1) queue.splice(i, 1)
  }

  function drop(key) {
    records.delete(key)
    unqueue(key)
  }

  function start(key, rec) {
    inFlight++
    rec.state = 'loading'
    rec.promise = loaders[rec.kind](rec.archiveId, rec.uid)
      .then(
        value => {
          rec.state = 'done'
          rec.value = value
          rec.at = now()
          return value
        },
        err => {
          if (records.get(key) === rec) records.delete(key)
          throw err
        },
      )
      .finally(() => {
        inFlight--
        schedulePump()
      })
    // A prefetch nobody takes must not surface as an unhandled rejection.
    rec.promise.catch(() => {})
  }

  function pump() {
    pumpScheduled = false
    while (inFlight < maxInFlight && queue.length > 0) {
      const key = queue.pop()
      const rec = records.get(key)
      if (rec?.state === 'queued') start(key, rec)
    }
  }

  // Deferred so a batch of prefetch calls is ordered before any of it starts.
  function schedulePump() {
    if (pumpScheduled) return
    pumpScheduled = true
    queueMicrotask(pump)
  }

  function prefetch(kind, archiveId, uid) {
    const key = keyOf(kind, archiveId, uid)
    const existing = records.get(key)
    if (existing && fresh(existing)) {
      if (existing.state === 'queued') {
        unqueue(key)
        queue.push(key)
      }
      return
    }
    if (existing) drop(key)
    records.set(key, {
      kind, archiveId, uid, cacheKey: cacheKeyFor(kind, archiveId, uid),
      state: 'queued', at: now(), value: undefined, promise: null,
    })
    queue.push(key)
    while (queue.length > maxQueued) records.delete(queue.shift())
    while (records.size > maxRecords) drop(records.keys().next().value)
    schedulePump()
  }

  // Hands out a prefetched result while it stays fresh. Keeping the record
  // hot makes A → B → A free; mutations and expiry still invalidate it.
  // Returns null when nothing fresh is cached; otherwise `{ state: 'done',
  // value }` for a settled result or `{ state: 'loading', promise }` for one
  // still in flight. A queued request starts immediately, outside the cap.
  function take(kind, archiveId, uid) {
    const key = keyOf(kind, archiveId, uid)
    const rec = records.get(key)
    if (!rec) return null
    if (!fresh(rec)) {
      drop(key)
      return null
    }
    if (rec.state === 'queued') start(key, rec)
    return rec
  }

  // Stores a result fetched outside the prefetcher so the next `take` reuses it.
  function prime(kind, archiveId, uid, value) {
    const key = keyOf(kind, archiveId, uid)
    drop(key)
    records.set(key, {
      kind, archiveId, uid, cacheKey: cacheKeyFor(kind, archiveId, uid),
      state: 'done', at: now(), value, promise: Promise.resolve(value),
    })
    while (records.size > maxRecords) drop(records.keys().next().value)
  }

  // Forgets results for an archive, or only for the given entry uids in it.
  function invalidate(archiveId, uids = null) {
    for (const [key, rec] of [...records]) {
      if (rec.archiveId === archiveId && (!uids || uids.has(rec.uid))) drop(key)
    }
    if (uids) {
      for (const uid of uids) invalidateEntryQueries(archiveId, uid)
    } else {
      invalidateArchiveQueries(archiveId)
    }
  }

  function forgetCacheKey(cacheKey) {
    if (!cacheKey) return
    for (const [key, rec] of [...records]) {
      if (rec.cacheKey === cacheKey) drop(key)
    }
  }

  return { prefetch, take, prime, invalidate, forgetCacheKey }
}

export const entryPrefetch = createPrefetcher({
  loaders: {
    detail: (archiveId, uid) => fetchEntryDetail(archiveId, uid),
    tags: (archiveId, uid) => fetchEntryTags(archiveId, uid),
    collections: (archiveId, uid) => listEntryCollections(archiveId, uid),
    children: (archiveId, uid) => fetchEntryChildren(archiveId, uid),
  },
})

// Mutations invalidate the shared query cache; mirror that into the hot
// prefetch records so a later selection never sees a stale value.
onQueryInvalidated((cacheKey) => entryPrefetch.forgetCacheKey(cacheKey))

// Tags and collections need a signed-in session; guests only get detail.
// Children are only worth fetching for a container row. Detail is queued last
// so it starts first.
export function prefetchEntry(archiveId, uid, { signedIn, hasChildren = false }, prefetcher = entryPrefetch) {
  if (typeof navigator !== 'undefined' && navigator.connection?.saveData) return
  if (hasChildren) prefetcher.prefetch('children', archiveId, uid)
  if (signedIn) {
    prefetcher.prefetch('collections', archiveId, uid)
    prefetcher.prefetch('tags', archiveId, uid)
  }
  prefetcher.prefetch('detail', archiveId, uid)
}

// Offsets of the rows to prefetch around the selection, in queue order: the
// last one starts first, so the row in the direction of travel (`direction` < 0
// when the selection last moved up) wins when requests are capped.
export function neighborOffsets(direction, radius = NEIGHBOR_RADIUS) {
  const ahead = direction < 0 ? -1 : 1
  const offsets = []
  for (let d = radius; d >= 1; d--) offsets.push(-ahead * d, ahead * d)
  return offsets
}
