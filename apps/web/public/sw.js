// Archivr service worker: makes the app shell installable and able to open
// offline. Archive data is never cached here; /api/* and cross-origin requests
// pass straight to the network. See docs/design/2026-12-20-mobile-pwa.md.

const VERSION = 'v2'
const SHELL_CACHE = `archivr-shell-${VERSION}`
const ASSET_CACHE = `archivr-assets-${VERSION}`
const STATIC_CACHE = `archivr-static-${VERSION}`
const CACHES = [SHELL_CACHE, ASSET_CACHE, STATIC_CACHE]
// Hashed build assets accumulate across deploys; keep the newest.
const MAX_ASSETS = 80

const PRECACHE = ['/', '/theme-init.js', '/favicon.svg', '/manifest.webmanifest', '/icons/icon-192.png']

self.addEventListener('install', (event) => {
  event.waitUntil(
    caches.open(STATIC_CACHE)
      .then(cache => cache.addAll(PRECACHE.filter(url => url !== '/')))
      .then(() => caches.open(SHELL_CACHE))
      .then(cache => cache.add('/'))
      .then(() => self.skipWaiting()),
  )
})

self.addEventListener('activate', (event) => {
  event.waitUntil(
    caches.keys()
      .then(keys => Promise.all(keys.filter(key => key.startsWith('archivr-') && !CACHES.includes(key)).map(key => caches.delete(key))))
      .then(() => self.clients.claim()),
  )
})

async function trim(cacheName, max) {
  const cache = await caches.open(cacheName)
  const keys = await cache.keys()
  await Promise.all(keys.slice(0, Math.max(0, keys.length - max)).map(key => cache.delete(key)))
}

// Every route serves the same index.html, so one cached copy is the shell for
// all of them. Network first: a deploy is picked up on the next navigation.
async function navigate(request) {
  try {
    // Always revalidate the shell: the server marks it no-cache, and older
    // browsers may still hold an index.html pointing at pruned asset hashes.
    const response = await fetch(request, { cache: 'no-cache' })
    if (response.ok && response.headers.get('content-type')?.includes('text/html')) {
      const copy = response.clone()
      caches.open(SHELL_CACHE).then(cache => cache.put('/', copy))
    }
    return response
  } catch (err) {
    const cached = await caches.match('/', { cacheName: SHELL_CACHE })
    if (cached) return cached
    throw err
  }
}

async function asset(request) {
  const cached = await caches.match(request, { cacheName: ASSET_CACHE })
  if (cached) return cached
  const response = await fetch(request)
  if (response.ok) {
    const copy = response.clone()
    caches.open(ASSET_CACHE).then(cache => cache.put(request, copy)).then(() => trim(ASSET_CACHE, MAX_ASSETS))
  }
  return response
}

async function staleWhileRevalidate(event) {
  const cached = await caches.match(event.request, { cacheName: STATIC_CACHE })
  const refresh = fetch(event.request).then((response) => {
    if (response.ok) {
      const copy = response.clone()
      caches.open(STATIC_CACHE).then(cache => cache.put(event.request, copy))
    }
    return response
  })
  if (cached) {
    event.waitUntil(refresh.catch(() => {}))
    return cached
  }
  return refresh
}

self.addEventListener('fetch', (event) => {
  const { request } = event
  if (request.method !== 'GET') return
  const url = new URL(request.url)
  if (url.origin !== self.location.origin || url.pathname.startsWith('/api/')) return
  if (request.mode === 'navigate') {
    event.respondWith(navigate(request))
  } else if (url.pathname.startsWith('/assets/')) {
    event.respondWith(asset(request))
  } else {
    event.respondWith(staleWhileRevalidate(event))
  }
})
