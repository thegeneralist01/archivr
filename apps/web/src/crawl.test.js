import { describe, expect, test } from 'bun:test'
import { isCrawlableLocator, isWholeTweetUrl, isVideoSource, isPlaylistSource, crawlScopeLabels, crawlProgressText, crawlSummary } from './crawl.js'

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
