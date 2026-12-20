import { describe, expect, test } from 'bun:test'
import { capturePersistenceKey, seedCaptureItems, captureDraftItems, applyGeneratedTitle, applyTitleGenerationError, parseCaptureLink, parseShareTarget, resolveCaptureLink, makeCaptureLinkRequest, tweetStatusId, tweetStatusMode, applyTweetMode } from './captureRequests'

describe('capture request drafts', () => {
  test('separate requests never persist over the ordinary capture draft', () => {
    expect(capturePersistenceKey('captureItems')).toBe('captureItems')
    expect(capturePersistenceKey('captureItems', [{ locator: 'https://example.com' }], 'one')).not.toBe('captureItems')
    expect(capturePersistenceKey('captureItems', [], 'two')).not.toBe(capturePersistenceKey('captureItems', [], 'one'))
    expect(capturePersistenceKey('extension-draft', [], 'one')).toBe('extension-draft')
  })
  test('seeding preserves body bytes and only allows supported fields', () => {
    const seeds = seedCaptureItems([{ kind: 'text', title: 'Draft', body: ' \n body\n', mime: 'text/plain', status: 'completed' }, { locator: 'https://example.com', quality: 'bad' }])
    expect(seeds).toEqual([{ kind: 'text', title: 'Draft', body: ' \n body\n', mime: 'text/plain' }, { locator: 'https://example.com' }])
  })
  test('a delayed title never overwrites edits, including edits changed back', () => {
    const snapshot = { title: 'Draft', body: 'Body', draftRevision: 2, titleRequestId: 7 }
    expect(applyGeneratedTitle({ ...snapshot, titleBusy: true }, snapshot, 'Generated').title).toBe('Generated')
    const edited = { ...snapshot, title: 'My title', body: 'New body', draftRevision: 3, titleBusy: true }
    expect(applyGeneratedTitle(edited, snapshot, 'Generated')).toMatchObject({ title: 'My title', body: 'New body', titleBusy: false })
    expect(applyGeneratedTitle({ ...snapshot, draftRevision: 4 }, snapshot, 'Generated').title).toBe('Draft')
    expect(applyGeneratedTitle({ ...snapshot, titleRequestId: 8, titleBusy: true }, snapshot, 'Generated').titleBusy).toBe(true)
  })
  test('remount restores a matching seeded request, while a new request starts from its seed', () => {
    const saved = { requestKey: 'one', items: [{ kind: 'text', title: 'Edited', body: 'Kept' }] }
    const seed = [{ kind: 'text', title: 'Seed', body: 'Original' }]
    expect(captureDraftItems(saved, seed, 'one')).toEqual(saved.items)
    expect(captureDraftItems(saved, seed, 'two')).toEqual(seedCaptureItems(seed))
    expect(captureDraftItems([{ locator: 'ordinary-draft' }], seed, 'one')).toEqual(seedCaptureItems(seed))
    expect(captureDraftItems([{ locator: 'ordinary-draft' }])).toEqual([{ locator: 'ordinary-draft' }])
  })
  test('title failures keep every current draft edit and ignore an older request', () => {
    const current = { title: 'Edited', body: '  Body\n', mime: 'text/plain', titleBusy: true, titleRequestId: 9 }
    expect(applyTitleGenerationError(current, 9, 'Failed')).toEqual({ ...current, titleBusy: false, titleError: 'Failed' })
    expect(applyTitleGenerationError(current, 8, 'Old failure')).toBe(current)
  })
})

describe('capture deep links', () => {
  test('decodes a locator exactly once and keeps the pinned archive', () => {
    const link = parseCaptureLink('?archive=personal&capture=https%3A%2F%2Fexample.com%2F%3Fq%3D%252F')
    expect(resolveCaptureLink(link, [{ id: 'other' }, { id: 'personal' }])).toEqual({ archiveId: 'personal', locator: 'https://example.com/?q=%2F' })
    expect(parseCaptureLink('?archive=personal')).toBeNull()
  })
  test('missing and invalid pinned archives cannot fall back to another archive', () => {
    expect(resolveCaptureLink(parseCaptureLink('?capture=https%3A%2F%2Fexample.com'), [{ id: 'other' }]).error).toContain('archive')
    expect(resolveCaptureLink(parseCaptureLink('?archive=missing&capture=x'), [{ id: 'other' }]).error).toContain('missing')
    expect(resolveCaptureLink(parseCaptureLink('?archive=other&capture='), [{ id: 'other' }]).error).toContain('locator')
  })
  test('each navigation uses a fresh request even when a prior link has persisted edits', () => {
    const old = makeCaptureLinkRequest({ archiveId: 'personal', locator: 'https://old.example' })
    const saved = { requestKey: old.requestKey, items: [{ locator: 'https://edited-old.example' }] }
    const next = makeCaptureLinkRequest(resolveCaptureLink(parseCaptureLink('?archive=personal&capture=https%3A%2F%2Fnew.example'), [{ id: 'personal' }]))
    expect(next.requestKey).not.toBe(old.requestKey)
    expect(captureDraftItems(saved, next.initialItems, next.requestKey)).toEqual([{ locator: 'https://new.example' }])
    expect(makeCaptureLinkRequest({ archiveId: 'personal', locator: 'https://new.example' }).requestKey).not.toBe(next.requestKey)
  })
})

describe('share target', () => {
  const archives = [{ id: 'first' }, { id: 'second' }]

  test('a shared URL opens Capture with it in the first archive', () => {
    const fromUrl = parseShareTarget('/share', '?title=Post&url=https%3A%2F%2Fexample.com%2Fa')
    expect(resolveCaptureLink(fromUrl, archives)).toEqual({ archiveId: 'first', locator: 'https://example.com/a' })
    // Android puts the address in `text`, often after a title.
    const fromText = parseShareTarget('/share/', '?text=Look+at+this+https%3A%2F%2Fexample.com%2Fb+nice')
    expect(makeCaptureLinkRequest(resolveCaptureLink(fromText, archives)).initialItems).toEqual([{ locator: 'https://example.com/b' }])
  })

  test('shared text without a URL becomes a text capture', () => {
    const link = parseShareTarget('/share', '?title=Idea&text=Archive+the+meeting+notes')
    expect(makeCaptureLinkRequest(resolveCaptureLink(link, archives)).initialItems).toEqual([
      { kind: 'text', title: 'Idea', body: 'Archive the meeting notes', mime: 'text/plain' },
    ])
  })

  test('other paths, empty shares and archive-less servers are rejected', () => {
    expect(parseShareTarget('/', '?url=https%3A%2F%2Fexample.com')).toBeNull()
    expect(parseShareTarget('/share', '?title=&text=')).toBeNull()
    expect(resolveCaptureLink(parseShareTarget('/share', '?url=https%3A%2F%2Fexample.com'), []).error).toContain('no archive')
  })
})

describe('tweet locator detection and mode mapping', () => {
  test('tweetStatusId extracts numeric ids from supported URLs and shorthands', () => {
    const cases = [
      ['https://x.com/user/status/123456', '123456'],
      ['https://www.x.com/user/status/123456', '123456'],
      ['https://mobile.x.com/user/status/123456', '123456'],
      ['https://twitter.com/user/status/123456', '123456'],
      ['https://www.twitter.com/user/status/123456', '123456'],
      ['https://mobile.twitter.com/user/status/123456', '123456'],
      ['  https://x.com/user/status/123456/photo/1?s=46#img  ', '123456'],
      ['https://x.com/i/web/status/789012?s=46', '789012'],
      ['https://mobile.twitter.com/i/web/status/789012/video/1', '789012'],
      ['x:123', '123'],
      ['twitter:123', '123'],
      ['tweet:123', '123'],
      ['x:tweet:123', '123'],
      ['x:thread:123', '123'],
      ['x:trace:123', '123'],
      ['twitter:thread:123', '123'],
      ['tweet:trace:123', '123'],
      ['x:123:trace', '123'],
      ['x:tweet:123:trace', '123'],
      ['  twitter:thread:123:trace  ', '123'],
    ]
    for (const [input, expected] of cases) {
      expect(tweetStatusId(input)).toBe(expected)
    }
  })

  test('tweetStatusId rejects media shorthands and non-tweet inputs', () => {
    for (const input of [
      'x:media:123',
      'twitter:media:123',
      'tweet:media:123',
      'https://example.com/user/status/123',
      'https://x.com/user',
      'https://x.com/user/status/notdigits',
      'x:abc',
      '123',
      '',
      '   ',
    ]) {
      expect(tweetStatusId(input)).toBeNull()
    }
  })

  test('tweetStatusMode detects post, thread and trace modes from locators', () => {
    expect(tweetStatusMode('https://x.com/user/status/42?s=46')).toBe('post')
    expect(tweetStatusMode('x:42')).toBe('post')
    expect(tweetStatusMode('x:tweet:42')).toBe('post')
    expect(tweetStatusMode('x:thread:42')).toBe('thread')
    expect(tweetStatusMode('twitter:thread:42')).toBe('thread')
    expect(tweetStatusMode('x:trace:42')).toBe('trace')
    expect(tweetStatusMode('x:42:trace')).toBe('trace')
    expect(tweetStatusMode('twitter:thread:42:trace')).toBe('trace')
    expect(tweetStatusMode('x:media:42')).toBeNull()
    expect(tweetStatusMode('https://example.com/post')).toBeNull()
  })

  test('applyTweetMode formats tweet locators for post, thread and trace and leaves non-tweets untouched', () => {
    const url = '  https://x.com/user/status/42?s=46  '
    expect(applyTweetMode(url, 'post')).toBe('https://x.com/user/status/42?s=46')
    expect(applyTweetMode(url, 'thread')).toBe('x:thread:42')
    expect(applyTweetMode(url, 'trace')).toBe('x:trace:42')
    expect(applyTweetMode('x:thread:42', 'thread')).toBe('x:thread:42')
    expect(applyTweetMode('x:thread:42', 'trace')).toBe('x:trace:42')
    expect(applyTweetMode('  https://example.com/post  ', 'trace')).toBe('  https://example.com/post  ')
  })
})
