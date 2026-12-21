export function isWholeTweetUrl(locator) {
  try {
    const url = new URL(locator.trim())
    const host = url.hostname.toLowerCase()
    if (!['x.com', 'www.x.com', 'mobile.x.com', 'twitter.com', 'www.twitter.com', 'mobile.twitter.com'].includes(host)) {
      return false
    }

    const segments = url.pathname.split('/').filter(Boolean)
    const statusIndex = segments.findIndex(segment => segment.toLowerCase() === 'status')
    return statusIndex > 0 && /^\d+$/.test(segments[statusIndex + 1] || '')
  } catch {
    return false
  }
}

// Returns true only for locators that determine_source() routes to yt-dlp download.
// Mirrors the exact conditions in capture.rs — playlist/channel shorthands are excluded
// (they return an "not yet implemented" error), as are tweet/thread shorthands.
export function isVideoSource(locator) {
  const l = locator.trim()
  const ll = l.toLowerCase()

  // Status URLs and tweet/thread shorthands capture the complete tweet, including
  // attachments, through the tweet downloader. Only explicit *:media: shorthands
  // are video captures that need a quality probe.
  if (isWholeTweetUrl(l)) return false

  // yt: / youtube: shorthands — video/short/shorts only; playlist and channel are unsupported
  for (const scheme of ['yt:', 'youtube:']) {
    if (ll.startsWith(scheme)) {
      const after = ll.slice(scheme.length)
      if (after.startsWith('video/') || after.startsWith('short/') || after.startsWith('shorts/'))
        return true
      // bare yt:ID — exactly 11 chars [A-Za-z0-9_-], same predicate as is_youtube_video_id in core
      if (/^[a-z0-9_-]{11}$/i.test(after)) return true
      return false
    }
  }

  // ytm: shorthand — track only; playlist is not yet implemented
  if (ll.startsWith('ytm:')) {
    return !ll.slice(4).startsWith('playlist/')
  }

  // x: / twitter: / tweet: shorthands — only x:media:ID routes to yt-dlp (Source::X)
  for (const scheme of ['x:', 'twitter:', 'tweet:']) {
    if (ll.startsWith(scheme)) {
      return ll.slice(scheme.length).startsWith('media:')
    }
  }

  // spotify: shorthands — all will fail with a clear error; no probe needed
  if (ll.startsWith('spotify:')) return false

  // Other platform shorthands — all go to yt-dlp
  if (ll.startsWith('instagram:') || ll.startsWith('facebook:') ||
      ll.startsWith('tiktok:') || ll.startsWith('reddit:') ||
      ll.startsWith('snapchat:')) return true

  // HTTP/HTTPS URLs — match the same regexes and prefix checks as determine_source
  if (ll.startsWith('http://') || ll.startsWith('https://')) {
    // YouTube Music track (watch) — before generic YouTube check
    if (/^https?:\/\/music\.youtube\.com\/watch/.test(ll)) return true
    // YouTube video (watch, youtu.be, shorts) — not playlist or channel
    if (/^https?:\/\/(?:www\.)?(?:youtu\.be\/[0-9A-Za-z_-]+|youtube\.com\/watch\?v=[0-9A-Za-z_-]+|youtube\.com\/shorts\/[0-9A-Za-z_-]+)/.test(l)) return true
    // Non-status x.com URLs route to yt-dlp as Source::X.
    if (ll.startsWith('https://x.com/') || ll.startsWith('http://x.com/')) return true
    // Instagram
    if (/^https?:\/\/(?:www\.)?instagram\.com\//.test(ll)) return true
    // Facebook + fb.watch
    if (/^https?:\/\/(?:www\.)?facebook\.com\//.test(ll) || ll.startsWith('https://fb.watch/') || ll.startsWith('http://fb.watch/')) return true
    // TikTok
    if (/^https?:\/\/(?:www\.)?tiktok\.com\//.test(ll)) return true
    // Reddit + redd.it
    if (/^https?:\/\/(?:www\.)?reddit\.com\//.test(ll) || ll.startsWith('https://redd.it/') || ll.startsWith('http://redd.it/')) return true
    // Snapchat
    if (/^https?:\/\/(?:www\.)?snapchat\.com\//.test(ll)) return true
    // Spotify — all will fail with a clear error; no probe needed
    if (ll.startsWith('https://open.spotify.com/') || ll.startsWith('http://open.spotify.com/')) return false
  }

  return false
}

export function isPlaylistSource(locator) {
  const l = locator.trim()
  const ll = l.toLowerCase()

  // yt: / youtube: shorthands — playlist, channel, @ handles
  for (const scheme of ['yt:', 'youtube:']) {
    if (ll.startsWith(scheme)) {
      const after = ll.slice(scheme.length)
      return after.startsWith('playlist/') || after.startsWith('@') ||
             after.startsWith('channel/') || after.startsWith('c/') || after.startsWith('user/')
    }
  }

  // ytm: shorthand — playlist
  if (ll.startsWith('ytm:')) {
    return ll.slice(4).startsWith('playlist/')
  }

  // spotify: shorthands — album and playlist (not track)
  if (ll.startsWith('spotify:')) {
    const after = ll.slice(8)
    return after.startsWith('album:') || after.startsWith('playlist:')
  }

  // HTTP/HTTPS URLs
  if (ll.startsWith('http://') || ll.startsWith('https://')) {
    try {
      const url = new URL(l)
      const host = url.hostname
      if (host === 'youtube.com' || host === 'www.youtube.com') {
        if (url.pathname === '/playlist' && url.searchParams.has('list')) return true
        if (url.pathname.startsWith('/@') || url.pathname.startsWith('/channel/') ||
            url.pathname.startsWith('/c/') || url.pathname.startsWith('/user/')) return true
      }
      if (host === 'music.youtube.com') {
        if (url.pathname === '/playlist' && url.searchParams.has('list')) return true
      }
      if (host === 'open.spotify.com') {
        if (url.pathname.startsWith('/album/') || url.pathname.startsWith('/playlist/')) return true
      }
    } catch {}
  }

  return false
}

export function isCrawlableLocator(locator) {
  const value = locator.trim()
  if (!/^https?:\/\//i.test(value) || isWholeTweetUrl(value) || isVideoSource(value) || isPlaylistSource(value)) return false
  try { return new URL(value).hostname !== 'open.spotify.com' } catch { return false }
}

export function crawlScopeLabels(locator) {
  try {
    const url = new URL(locator.trim())
    const prefix = url.pathname.slice(0, url.pathname.lastIndexOf('/') + 1) || '/'
    return { prefix: `This section (${url.host}${prefix})`, host: `Whole site (${url.host})` }
  } catch {
    return { prefix: 'This section', host: 'Whole site' }
  }
}

export function crawlProgressText(crawl) {
  const archived = (crawl.pages_archived ?? 0) + (crawl.files_archived ?? 0)
  return [`${archived} archived`, crawl.failed > 0 ? `${crawl.failed} failed` : null, `${crawl.queued ?? 0} queued`].filter(Boolean).join(' · ')
}

export function crawlSummary(crawl) {
  const archived = (crawl.pages_archived ?? 0) + (crawl.files_archived ?? 0)
  const headline = crawl.stop_reason === 'cancelled'
    ? `Crawl stopped — ${archived} archived`
    : crawl.stop_reason === 'max_pages'
      ? `Crawl reached its ${crawl.max_pages}-page limit — ${archived} archived`
      : `Crawl finished — ${archived} archived`
  const lines = []
  if (crawl.failed > 0) lines.push(`${crawl.failed} failed`)
  if (crawl.skipped_robots > 0) lines.push(`${crawl.skipped_robots} blocked by robots.txt`)
  if (crawl.robots === 'unavailable') lines.push('robots.txt was unreachable, so only the starting page was archived. Turn off "Respect robots.txt" to crawl anyway.')
  if (crawl.skipped_too_large > 0) lines.push(`${crawl.skipped_too_large} files skipped for exceeding the size limit`)
  return { headline, text: lines.join('\n') || null, type: crawl.failed > 0 || crawl.robots === 'unavailable' ? 'warning' : 'success' }
}

// ── External links (docs/design/2026-12-20-external-crawl.md) ───────────────

export const EXTERNAL_MODES = [
  ['off', 'Off'],
  ['prompt', 'Ask me'],
  ['preapprove_all', 'Approve all (within limits)'],
]

export const EXTERNAL_MODE_HINTS = {
  off: 'Links to other sites, or outside this section, are not followed.',
  prompt: 'Outside links wait for your review in the crawl monitor.',
  preapprove_all: 'Outside links are followed automatically, within every limit.',
}

export const CLASSIFIER_DISCLOSURE = 'Sends link URLs and nearby text to the configured AI provider.'

export function isAwaitingReview(crawl) {
  return crawl?.state === 'awaiting_review'
}

// ── Polling with backoff ─────────────────────────────────────────────────────
// Network and server errors back off ×1.5 up to 15 s; 401/403/404 stop at once,
// since retrying cannot fix them.

export const POLL_BACKOFF_FACTOR = 1.5
export const POLL_MAX_DELAY_MS = 15000

export function isFatalPollError(err) {
  return err?.status === 401 || err?.status === 403 || err?.status === 404
}

export function nextPollDelay(delay, baseMs) {
  return Math.min(POLL_MAX_DELAY_MS, Math.round(Math.max(delay, baseMs) * POLL_BACKOFF_FACTOR))
}

// Runs `tick` after `baseMs`, then again after each settled run (never two at
// once). `tick` resolves to false to stop, to a number to change the base
// delay, or to anything else to keep it. onError(err, { fatal, delay }) reports
// each failure; onRecover() the first success after one. Hidden tabs pause
// without ticking and resume immediately when visible.
export function createPoller({
  tick, baseMs, onError = () => {}, onRecover = () => {}, immediate = false,
  timers = globalThis, visibility = globalThis.document,
}) {
  let timer = null
  let stopped = false
  let failing = false
  let running = false
  let base = baseMs
  let delay = baseMs

  const hidden = () => !!visibility?.hidden
  const clear = () => {
    if (timer != null) timers.clearTimeout(timer)
    timer = null
  }
  const schedule = (ms) => {
    if (stopped || hidden()) return
    timer = timers.setTimeout(run, ms)
  }

  async function run() {
    timer = null
    if (stopped || hidden()) return
    running = true
    try {
      const next = await tick()
      if (stopped) return
      if (next === false) {
        stopped = true
        return
      }
      if (typeof next === 'number') base = next
      delay = base
      if (failing) {
        failing = false
        onRecover()
      }
    } catch (err) {
      if (stopped) return
      if (isFatalPollError(err)) {
        stopped = true
        onError(err, { fatal: true, delay })
        return
      }
      delay = nextPollDelay(failing ? delay : base, base)
      failing = true
      onError(err, { fatal: false, delay })
    } finally {
      running = false
    }
    if (!stopped) schedule(delay)
  }

  const onVisibilityChange = () => {
    if (hidden()) clear()
    else if (!stopped && !running && timer == null) schedule(0)
  }
  visibility?.addEventListener?.('visibilitychange', onVisibilityChange)
  schedule(immediate ? 0 : baseMs)
  return {
    stop() {
      stopped = true
      clear()
      visibility?.removeEventListener?.('visibilitychange', onVisibilityChange)
    },
    // Run now instead of after the pending delay; a run in flight is left alone.
    poke() {
      if (stopped || hidden() || running) return
      clear()
      timer = timers.setTimeout(run, 0)
    },
    get stopped() { return stopped },
  }
}
