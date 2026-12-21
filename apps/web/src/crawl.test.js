import { describe, expect, test } from 'bun:test'
import { isCrawlableLocator, isWholeTweetUrl, isVideoSource, isPlaylistSource, crawlScopeLabels, crawlProgressText, crawlSummary, createPoller } from './crawl.js'

describe('crawl locators', () => {
  test('allows ordinary HTTP pages only', () => {
    for (const locator of ['https://example.com/docs/index.html', ' http://example.com/ ', 'https://spinningup.openai.com/en/latest/']) {
      expect(isCrawlableLocator(locator)).toBe(true)
    }
    for (const locator of ['example.com', 'file:///docs/index.html', 'https://', 'yt:dQw4w9WgXcQ', 'https://x.com/user/status/123', 'https://www.twitter.com/user/status/123', 'https://www.youtube.com/watch?v=dQw4w9WgXcQ', 'https://youtu.be/dQw4w9WgXcQ', 'https://www.youtube.com/playlist?list=PL123', 'https://www.youtube.com/@channel', 'https://open.spotify.com/track/123', 'https://reddit.com/r/learn/']) {
      expect(isCrawlableLocator(locator)).toBe(false)
    }
  })

  test('keeps moved tweet, media and playlist classification', () => {
    expect(isWholeTweetUrl('https://mobile.twitter.com/user/status/123/photo/1')).toBe(true)
    expect(isVideoSource('x:media:123')).toBe(true)
    expect(isVideoSource('x:123')).toBe(false)
    expect(isPlaylistSource('yt:playlist/PL123')).toBe(true)
    expect(isPlaylistSource('https://music.youtube.com/playlist?list=PL123')).toBe(true)
  })

  test('scope labels use the seed directory, not the last path segment', () => {
    expect(crawlScopeLabels('https://example.com/en/latest/index.html')).toEqual({ prefix: 'This section (example.com/en/latest/)', host: 'Whole site (example.com)' })
    expect(crawlScopeLabels('https://example.com/blog/post?ref=home').prefix).toBe('This section (example.com/blog/)')
    expect(crawlScopeLabels('https://example.com/').prefix).toBe('This section (example.com/)')
    expect(crawlScopeLabels('https://example.com/en/latest/').prefix).toBe('This section (example.com/en/latest/)')
  })
})

describe('crawl progress and summary', () => {
  test('counts both archived pages and files and omits zero failures', () => {
    expect(crawlProgressText({ pages_archived: 3, files_archived: 2, failed: 0, queued: 7 })).toBe('5 archived · 7 queued')
    expect(crawlProgressText({ pages_archived: 3, failed: 1, queued: 2 })).toBe('3 archived · 1 failed · 2 queued')
    expect(crawlProgressText({})).toBe('0 archived · 0 queued')
  })

  test('distinguishes completion, cancellation and page limits', () => {
    expect(crawlSummary({ pages_archived: 4, files_archived: 1 })).toEqual({ headline: 'Crawl finished — 5 archived', text: null, type: 'success' })
    expect(crawlSummary({ pages_archived: 3, stop_reason: 'cancelled' }).headline).toBe('Crawl stopped — 3 archived')
    expect(crawlSummary({ pages_archived: 5, max_pages: 5, stop_reason: 'max_pages' }).headline).toBe('Crawl reached its 5-page limit — 5 archived')
  })

  test('explains failures, robots exclusions and file size exclusions', () => {
    const result = crawlSummary({ pages_archived: 1, failed: 2, skipped_robots: 3, skipped_too_large: 4 })
    expect(result.type).toBe('warning')
    expect(result.text).toBe('2 failed\n3 blocked by robots.txt\n4 files skipped for exceeding the size limit')
    expect(crawlSummary({ skipped_robots: 1 }).type).toBe('success')
  })

  test('explains unavailable robots with the remedy', () => {
    const result = crawlSummary({ pages_archived: 1, robots: 'unavailable' })
    expect(result.type).toBe('warning')
    expect(result.text).toBe('robots.txt was unreachable, so only the starting page was archived. Turn off "Respect robots.txt" to crawl anyway.')
  })
})

describe('crawl review polling', () => {
  function manualTimers() {
    const queue = []
    return {
      queue,
      setTimeout: (fn, ms) => { queue.push({ fn, ms }); return queue.length },
      clearTimeout: () => {},
      async next() { const t = queue.shift(); await t.fn(); return t.ms },
    }
  }

  test('network failures back off by 1.5x up to 15 s and recover to the base delay', async () => {
    const timers = manualTimers()
    const seen = []
    let fail = 12
    createPoller({
      baseMs: 2000, timers,
      tick: async () => { if (fail-- > 0) throw new Error('offline') },
      onError: (_err, { delay }) => seen.push(delay),
      onRecover: () => seen.push('recovered'),
    })
    for (let i = 0; i < 13; i++) await timers.next()
    expect(seen.slice(0, 4)).toEqual([3000, 4500, 6750, 10125])
    expect(seen[11]).toBe(15000)
    expect(seen.at(-1)).toBe('recovered')
    expect(timers.queue.at(-1).ms).toBe(2000)
  })

  test('hidden tabs pause and resume immediately', async () => {
    const queue = new Map()
    let nextId = 0
    const timers = {
      setTimeout(fn, ms) { queue.set(++nextId, { fn, ms }); return nextId },
      clearTimeout(id) { queue.delete(id) },
    }
    const listeners = new Set()
    let hidden = false
    const visibility = {
      get hidden() { return hidden },
      addEventListener: (_, fn) => listeners.add(fn),
      removeEventListener: (_, fn) => listeners.delete(fn),
    }
    const ticks = []
    const poller = createPoller({
      baseMs: 2000, timers, visibility,
      tick: async () => { ticks.push('tick') },
    })
    expect(queue.size).toBe(1)
    hidden = true
    for (const fn of listeners) fn()
    expect(queue.size).toBe(0)
    hidden = false
    for (const fn of listeners) fn()
    expect(queue.size).toBe(1)
    const [[id, pending]] = [...queue]
    queue.delete(id)
    await pending.fn()
    expect(ticks).toEqual(['tick'])
    poller.stop()
    expect(queue.size).toBe(0)
  })

  test('401, 403 and 404 stop polling at once', async () => {
    for (const status of [401, 403, 404]) {
      const timers = manualTimers()
      const errors = []
      const poller = createPoller({ baseMs: 2000, timers, tick: async () => { throw Object.assign(new Error('x'), { status }) }, onError: (_e, info) => errors.push(info.fatal) })
      await timers.next()
      expect(errors).toEqual([true])
      expect(poller.stopped).toBe(true)
      expect(timers.queue).toHaveLength(0)
    }
  })
})
