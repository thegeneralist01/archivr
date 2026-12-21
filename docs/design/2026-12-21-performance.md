# Performance: server read path, frontend responsiveness and transport

Date: 2026-12-21
Status: implemented across PRs #117–#121.

## Goals

Open the archive list and entry detail without repeated schema work, full-list DOM cost, redundant requests or
unnecessary JavaScript, and serve remote clients over modern HTTP without moving TLS into the Rust server.

## Server

- **One-time migrations + bounded SQLite pools.** Archive and auth databases record their schema version in
  `PRAGMA user_version`; migrations run once inside an `IMMEDIATE` transaction. `db_pool.rs` keeps a lazy bounded
  pool (four connections per database) for auth extraction, setup checks and hot read handlers, with connections
  checked out inside `spawn_blocking`. Other handlers use the version-gated open path.
- **Conditional JSON GETs.** `http_cache.rs` wraps JSON `GET` responses with a strong ETag computed from the
  serialized body, `Cache-Control: private, no-cache` and `Vary: Cookie, Authorization`. Matching `If-None-Match`
  returns `304` with no body. Existing ETags (crawl revisions, blobs) and non-JSON responses are untouched. Bodies
  above 16 MiB skip ETag generation rather than buffer.
- **Optional entry pagination.** `GET /api/archives/:id/entries` accepts `limit` and `offset` and always returns
  `X-Total-Count`. Without them it returns the full array, keeping older clients working; pagination is applied
  after visibility filtering.
- **Static delivery.** Static assets use gzip/Brotli compression; hashed `/assets/*` responses are immutable and
  missing assets are real 404s. Unhashed files (`index.html`, `sw.js`, manifest, icons, fonts) are `no-cache` so
  browser HTTP caches and the service worker cannot pin an old shell to pruned asset hashes. Local WOFF2 fonts
  replace the blocking Google Fonts import; `/fonts/` is exempt from the setup guard.
- **Release and CI.** Release binaries use thin LTO, one codegen unit and debuginfo stripping. CI excludes markdown
  from code path filters where safe, caches Bun and Playwright, and reuses debug binaries from the Rust job in MCP
  e2e tests.

## Frontend

- **Read cache.** `queryCache.js` holds small archive reads with a 30 s TTL (5 min for transcription engines),
  coalesces in-flight loads and invalidates by key/entry/archive. `api.js` keeps a bounded ETag cache for hot JSON
  GETs; a 304 returns the cached body identity so React can skip updates. `entryPrefetch` keeps settled values hot
  for the TTL instead of handing them out once, prefetches children for container rows and respects
  `navigator.connection.saveData`.
- **Render cost.** `EntryRow`, `ChildRow`, `Highlight` and `EntriesView` are memoized; selection is passed as
  primitives so only changed rows render. Heavy views and dialogs are lazy chunks preloaded on navigation intent.
  Search highlighting is deferred; list updates and view switches use transitions.
- **Virtualization and keyboard.** `EntriesView` mounts only rows intersecting the viewport plus 500 px overscan and
  measures row heights with `ResizeObserver` (expanded rows report their full height). It reports the flattened
  visible order (roots plus expanded children) to `App`, which drives `j`/`k`/`Shift`-range navigation from that
  list instead of DOM queries; `scrollToUid` scrolls the virtual list to off-screen selections. Expanded rows stay
  mounted while expanded so their state and children survive scrolling.
- **Polling.** `createPoller` pauses while `document.hidden` and resumes on visibility; summary, transcription,
  rearchive and crawl pollers share it. Tag removal is optimistic with rollback.

## Transport

`archivr-server` stays plain HTTP/1.1 on loopback. TLS/ALPN, HTTP/2 and optional HTTP/3 terminate at the reverse
proxy; the proxy → server hop stays HTTP/1.1 with buffering disabled for uploads, exports and range responses.
`login_rate_limit` trusts the last `X-Forwarded-For` entry only from a loopback peer. See
[Deployment](../guide/deployment.md#reverse-proxy-tls-and-http2http3).

## Trade-offs

- ETag hashing buffers JSON responses up to 16 MiB; larger lists rely on pagination or skip ETag.
- Virtualization keeps an approximate offset map until rows are measured; measurements update offsets as rows
  enter the window.
- Pagination is available on the entries endpoint but the UI still loads the visible collection as one list and
  virtualizes it; a later slice can wire infinite scroll if archives routinely exceed ~5k roots.
