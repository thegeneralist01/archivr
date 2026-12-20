// A supplied capture request must never replace the ordinary web dialog draft.
export function capturePersistenceKey(key = 'captureItems', initialItems, requestKey) {
  return key === 'captureItems' && (initialItems != null || requestKey != null)
    ? `${key}:request:${requestKey ?? 'seeded'}` : key
}

export function seedCaptureItems(initialItems) {
  return (Array.isArray(initialItems) ? initialItems : []).map(item => item.kind === 'text'
    ? { kind: 'text', title: typeof item.title === 'string' ? item.title : '', body: typeof item.body === 'string' ? item.body : '', mime: item.mime === 'text/plain' ? 'text/plain' : 'text/markdown' }
    : { locator: typeof item.locator === 'string' ? item.locator : '' })
}

export function captureDraftItems(saved, initialItems, requestKey) {
  const separateRequest = initialItems != null || requestKey != null
  const matching = separateRequest
    ? saved?.requestKey === (requestKey ?? null) && Array.isArray(saved?.items) && saved.items
    : Array.isArray(saved) && saved
  return matching || seedCaptureItems(initialItems)
}

export function applyGeneratedTitle(item, snapshot, title) {
  if (item.titleRequestId !== snapshot.titleRequestId) return item
  const unchanged = item.draftRevision === snapshot.draftRevision && item.title === snapshot.title && item.body === snapshot.body
  return { ...item, titleBusy: false, ...(unchanged ? { title, draftRevision: (item.draftRevision ?? 0) + 1 } : {}) }
}

export function applyTitleGenerationError(item, requestId, message) {
  return item.titleRequestId === requestId ? { ...item, titleBusy: false, titleError: message } : item
}

export function parseCaptureLink(search) {
  const params = new URLSearchParams(search)
  return params.has('capture') ? { archiveId: params.get('archive'), locator: params.get('capture') } : null
}

// Web Share Target (manifest.webmanifest `share_target`): GET /share?title&text&url.
// Apps put a shared page's address in `url` or inside `text`; a share without
// any URL becomes a text capture. Shares carry no archive and go to the first.
export function parseShareTarget(pathname, search) {
  if (pathname.replace(/\/+$/, '') !== '/share') return null
  const params = new URLSearchParams(search)
  const title = (params.get('title') ?? '').trim()
  const text = (params.get('text') ?? '').trim()
  const locator = (params.get('url') ?? '').trim() || text.match(/https?:\/\/\S+/)?.[0]
  if (locator) return { archiveId: null, locator, share: true }
  if (!text && !title) return null
  return { archiveId: null, share: true, text: { title: text ? title : '', body: text || title } }
}

export function resolveCaptureLink(link, archives) {
  const archiveId = link?.archiveId ?? (link?.share ? archives[0]?.id : null)
  if (!archiveId) return { error: link?.share ? 'There is no archive to save the shared item to.' : 'Capture link must specify an archive.' }
  if (!archives.some(archive => archive.id === archiveId)) return { error: `Capture archive "${archiveId}" is unavailable. Choose an archive and try again.` }
  if (link.text) return { archiveId, text: link.text }
  if (!link.locator?.trim()) return { error: 'Capture link has an empty locator.' }
  return { archiveId, locator: link.locator }
}

export function makeCaptureLinkRequest(resolved) {
  return {
    ...resolved,
    initialItems: resolved.text
      ? [{ kind: 'text', title: resolved.text.title, body: resolved.text.body, mime: 'text/plain' }]
      : [{ locator: resolved.locator }],
    // Counters reset on full-page navigation, but sessionStorage does not.
    requestKey: globalThis.crypto?.randomUUID?.() ?? `capture-${Date.now()}-${Math.random()}`,
    open: true,
  }
}

const TWEET_SHORTHAND_RE = /^(?:x|twitter|tweet):(?:(?:tweet|thread|trace):)?(\d+)(?::trace)?$/i

export function tweetStatusId(text) {
  if (typeof text !== 'string') return null
  const trimmed = text.trim()
  if (!trimmed) return null
  const shorthand = trimmed.match(TWEET_SHORTHAND_RE)
  if (shorthand) return shorthand[1]
  if (!/^https?:\/\//i.test(trimmed)) return null
  try {
    const url = new URL(trimmed)
    if (!/^(?:www\.|mobile\.)?(?:x|twitter)\.com$/i.test(url.hostname)) return null
    return url.pathname.match(/^\/(?:i\/web|[^/]+)\/status\/(\d+)(?:\/.*)?$/i)?.[1] ?? null
  } catch {
    return null
  }
}

export function tweetStatusMode(text) {
  if (typeof text !== 'string') return null
  const trimmed = text.trim()
  if (!trimmed) return null
  const shorthand = trimmed.match(TWEET_SHORTHAND_RE)
  if (shorthand) {
    if (/:trace$/i.test(trimmed) || /^(?:x|twitter|tweet):trace:/i.test(trimmed)) return 'trace'
    if (/^(?:x|twitter|tweet):thread:/i.test(trimmed)) return 'thread'
    return 'post'
  }
  return tweetStatusId(trimmed) ? 'post' : null
}

export function applyTweetMode(text, mode) {
  if (typeof text !== 'string') return text
  const id = tweetStatusId(text)
  if (!id) return text
  if (mode === 'trace') return `x:trace:${id}`
  if (mode === 'thread') return `x:thread:${id}`
  return text.trim()
}
