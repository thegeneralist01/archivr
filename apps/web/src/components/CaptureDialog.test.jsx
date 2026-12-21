import { afterEach, describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'

// api.js installs its browser auth interceptor at module load. Rendering here
// exercises only React's initial state, so no live browser requests are needed.
const originalWindow = globalThis.window
globalThis.window = { fetch: globalThis.fetch }
const { default: CaptureDialog, CaptureTextRow, CrawlControls } = await import('./CaptureDialog')
const { submitCapture, submitTextCapture } = await import('../api')
globalThis.window = originalWindow

const originalStorage = globalThis.sessionStorage
const originalFetch = globalThis.fetch
afterEach(() => {
  globalThis.sessionStorage = originalStorage
  globalThis.fetch = originalFetch
})

function storage(values = {}) {
  return {
    getItem: key => values[key] ?? null,
    setItem: (key, value) => { values[key] = value },
    removeItem: key => { delete values[key] },
  }
}

describe('shared CaptureDialog', () => {
  test('keeps Purpose tucked inside Advanced options by default', () => {
    globalThis.sessionStorage = storage()
    const markup = renderToStaticMarkup(<CaptureDialog open archiveId="personal" />)
    expect(markup).toContain('Advanced options')
    expect(markup).not.toContain('capture-purpose-field')
  })

  test('sends trimmed notes for URL, staged file and pasted text captures', async () => {
    const calls = []
    globalThis.fetch = async (url, options) => {
      calls.push({ url, body: JSON.parse(options.body) })
      return new Response('{"job_uid":"one","status":"pending"}')
    }
    const note = '  Why this matters\nKeep section two.  '
    await submitCapture('personal', 'https://example.com', null, { note })
    await submitCapture('personal', 'file://staged-upload', null, { note })
    await submitTextCapture('personal', { title: 'Text', body: 'Body', note })
    expect(calls.map(call => call.body.note)).toEqual(Array(3).fill(note.trim()))
    expect(calls.map(call => call.url)).toEqual([
      '/api/archives/personal/captures', '/api/archives/personal/captures', '/api/archives/personal/captures/text',
    ])
  })

  test('omits blank notes from every capture request', async () => {
    const bodies = []
    globalThis.fetch = async (_url, options) => {
      bodies.push(JSON.parse(options.body))
      return new Response('{"job_uid":"one","status":"pending"}')
    }
    await submitCapture('personal', 'https://example.com', null, { note: ' \n\t ' })
    await submitCapture('personal', 'file://staged-upload', null, { note: '  ' })
    await submitTextCapture('personal', { title: 'Text', body: 'Body', note: '\n' })
    expect(bodies.every(body => !Object.hasOwn(body, 'note'))).toBe(true)
  })

  test('offers crawling for a web page but not a YouTube capture', () => {
    globalThis.sessionStorage = storage()
    const render = locator => renderToStaticMarkup(<CaptureDialog open archiveId="personal" requestKey={locator} initialItems={[{ locator }]} />)
    expect(render('https://example.com/docs/')).toContain('Crawl linked pages')
    expect(render('https://www.youtube.com/watch?v=dQw4w9WgXcQ')).not.toContain('Crawl linked pages')
  })

  test('renders crawl scope, defaults and per-capture overrides', () => {
    globalThis.sessionStorage = storage({
      'captureItems:request:crawl-options': JSON.stringify({ requestKey: 'crawl-options', items: [
        { locator: 'https://example.com/en/latest/index.html', crawlEnabled: true, crawlMaxDepth: 2, crawlRespectRobots: false },
      ] }),
    })
    const markup = renderToStaticMarkup(<CaptureDialog open archiveId="personal" requestKey="crawl-options"
      initialItems={[{ locator: 'https://example.com/en/latest/index.html' }]} />)
    expect(markup).toContain('This section (example.com/en/latest/)')
    expect(markup).toContain('Whole site (example.com)')
    expect(markup).toContain('max="10"')
    expect(markup).toContain('value="2"')
    expect(markup).toContain('placeholder="100"')
    expect(markup).toContain('0 = no limit')
    expect(markup).toContain('Include linked files')
    expect(markup).toMatch(/type="checkbox"\/>Respect robots\.txt/)
  })

  test('hides the crawl file limit when linked files are disabled', () => {
    globalThis.sessionStorage = storage({
      'captureItems:request:crawl-no-files': JSON.stringify({ requestKey: 'crawl-no-files', items: [
        { locator: 'https://example.com/', crawlEnabled: true, crawlIncludeFiles: false },
      ] }),
    })
    const markup = renderToStaticMarkup(<CaptureDialog open archiveId="personal" requestKey="crawl-no-files"
      initialItems={[{ locator: 'https://example.com/' }]} />)
    expect(markup).toContain('Respect robots.txt')
    expect(markup).not.toContain('Max file size (MiB)')
  })

  test('renders a separate text seed without submitting or reading the ordinary draft', () => {
    globalThis.sessionStorage = storage({ captureItems: JSON.stringify([{ locator: 'ordinary-draft' }]) })
    let calls = 0
    const api = new Proxy({}, { get: () => () => { calls++; throw new Error('Unexpected automatic API call') } })
    const markup = renderToStaticMarkup(<CaptureDialog open archiveId="personal" api={api} requestKey="request-one" initialItems={[{ kind: 'text', title: 'Selected text', body: '  Body\n', mime: 'text/plain' }]} allowFileUpload={false} />)
    expect(markup).toContain('Selected text')
    expect(markup).toContain('  Body\n')
    expect(markup).not.toContain('ordinary-draft')
    expect(markup).not.toContain('Upload file')
    expect(markup).not.toContain('type="file"')
    expect(calls).toBe(0)
    expect(globalThis.sessionStorage.getItem('captureItems')).toContain('ordinary-draft')
  })
  test('keeps ordinary drafts and file uploads available by default', () => {
    globalThis.sessionStorage = storage({ captureItems: JSON.stringify([{ locator: 'ordinary-draft', status: 'idle' }]) })
    const markup = renderToStaticMarkup(<CaptureDialog open archiveId="personal" />)
    expect(markup).toContain('ordinary-draft')
    expect(markup).toContain('Upload file')
  })
  test('restores edited rows from a matching seeded request on remount', () => {
    globalThis.sessionStorage = storage({ 'captureItems:request:one': JSON.stringify({ requestKey: 'one', items: [{ kind: 'text', title: 'Edited title', body: 'Edited body', mime: 'text/plain' }] }) })
    const markup = renderToStaticMarkup(<CaptureDialog open archiveId="personal" requestKey="one" initialItems={[{ kind: 'text', title: 'Original title', body: 'Original body' }]} />)
    expect(markup).toContain('Edited title')
    expect(markup).toContain('Edited body')
    expect(markup).not.toContain('Original title')
  })

  test('does not render stale probe results for a full X status URL', () => {
    const locator = 'https://x.com/cognition/status/2107165034463867001/photo/1?ref=share#media'
    const requestKey = 'tweet-empty-probe'
    globalThis.sessionStorage = storage({
      [`captureItems:request:${requestKey}`]: JSON.stringify({
        requestKey,
        items: [{ locator, probeState: 'done', probeQualities: [], probeHasAudio: false }],
      }),
    })
    const markup = renderToStaticMarkup(
      <CaptureDialog
        open
        archiveId="personal"
        requestKey={requestKey}
        initialItems={[{ locator }]}
      />
    )

    expect(markup).toContain(locator)
    expect(markup).not.toContain('No media detected')
    expect(markup).not.toContain('aria-label="Video quality"')
  })

  test('does not render stale available qualities for an X status URL', () => {
    const locator = 'https://x.com/cognition/status/2107165034463867001/video/1'
    const requestKey = 'tweet-nonempty-probe'
    globalThis.sessionStorage = storage({
      [`captureItems:request:${requestKey}`]: JSON.stringify({
        requestKey,
        items: [{ locator, probeState: 'done', probeQualities: ['1080p'], probeHasAudio: true, quality: '1080p' }],
      }),
    })
    const markup = renderToStaticMarkup(
      <CaptureDialog
        open
        archiveId="personal"
        requestKey={requestKey}
        initialItems={[{ locator }]}
      />
    )

    expect(markup).toContain(locator)
    expect(markup).not.toContain('1080p')
    expect(markup).not.toContain('aria-label="Video quality"')
  })

  test('keeps a full tweet archive action enabled despite a restored probing state', () => {
    const locator = 'https://www.twitter.com/cognition/status/2107165034463867001'
    const requestKey = 'tweet-probing'
    globalThis.sessionStorage = storage({
      [`captureItems:request:${requestKey}`]: JSON.stringify({
        requestKey,
        items: [{ locator, probeState: 'probing' }],
      }),
    })
    const markup = renderToStaticMarkup(
      <CaptureDialog open archiveId="personal" requestKey={requestKey} initialItems={[{ locator }]} />
    )

    expect(markup).not.toContain('Checking available qualities')
    expect(markup).toContain('<button type="button" class="capture-submit">Archive</button>')
  })

  test('hides stale probe UI for X and Twitter status URL host variants', () => {
    const requestKey = 'tweet-host-variants'
    const locators = [
      'https://www.x.com/cognition/status/2107165034463867001?ref=share',
      'https://mobile.x.com/cognition/status/2107165034463867001/photo/1#media',
      'https://m.x.com/cognition/status/2107165034463867001',
      'https://twitter.com/cognition/status/2107165034463867001',
      'https://www.twitter.com/cognition/status/2107165034463867001/video/1',
      'https://mobile.twitter.com/cognition/status/2107165034463867001',
      'https://m.twitter.com/cognition/status/2107165034463867001',
    ]
    globalThis.sessionStorage = storage({
      [`captureItems:request:${requestKey}`]: JSON.stringify({
        requestKey,
        items: locators.map(locator => ({ locator, probeState: 'done', probeQualities: [], probeHasAudio: false })),
      }),
    })
    const markup = renderToStaticMarkup(
      <CaptureDialog open archiveId="personal" requestKey={requestKey} initialItems={locators.map(locator => ({ locator }))} />
    )

    for (const locator of locators) expect(markup).toContain(locator)
    expect(markup).not.toContain('No media detected')
    expect(markup).not.toContain('No media available')
    expect(markup).not.toContain('aria-label="Video quality"')
  })

  test('treats tweet and thread shorthands as whole-tweet captures', () => {
    const requestKey = 'tweet-shorthands'
    const locators = ['tweet:2107165034463867001', 'x:tweet:2107165034463867001', 'twitter:thread:2107165034463867001', 'tweet:thread:2107165034463867001']
    globalThis.sessionStorage = storage({
      [`captureItems:request:${requestKey}`]: JSON.stringify({
        requestKey,
        items: locators.map(locator => ({ locator, probeState: 'done', probeQualities: [], probeHasAudio: false })),
      }),
    })
    const markup = renderToStaticMarkup(
      <CaptureDialog open archiveId="personal" requestKey={requestKey} initialItems={locators.map(locator => ({ locator }))} />
    )

    expect(markup).not.toContain('No media detected')
    expect(markup).not.toContain('aria-label="Video quality"')
  })

  test('keeps explicit X, tweet, and Twitter media shorthands quality-selectable', () => {
    const requestKey = 'x-media-probe'
    const locators = ['x:media:2107165034463867001', 'tweet:media:2107165034463867001', 'twitter:media:2107165034463867001']
    globalThis.sessionStorage = storage({
      [`captureItems:request:${requestKey}`]: JSON.stringify({
        requestKey,
        items: locators.map(locator => ({ locator, probeState: 'done', probeQualities: ['1080p'], probeHasAudio: true, quality: '1080p' })),
      }),
    })
    const markup = renderToStaticMarkup(
      <CaptureDialog
        open
        archiveId="personal"
        requestKey={requestKey}
        initialItems={locators.map(locator => ({ locator }))}
      />
    )

    expect(markup.match(/aria-label="Video quality"/g)).toHaveLength(locators.length)
    expect(markup).toContain('1080p')
  })

  test('shows Thread and Trace checkboxes for tweet links and hides them for non-tweet URLs', () => {
    globalThis.sessionStorage = storage()
    const tweetMarkup = renderToStaticMarkup(
      <CaptureDialog
        open
        archiveId="personal"
        requestKey="tweet-modes"
        initialItems={[{ locator: 'https://x.com/user/status/2107165034463867001?s=46' }]}
      />
    )
    expect(tweetMarkup).toContain('Thread')
    expect(tweetMarkup).toContain('the reply chain this post belongs to')
    expect(tweetMarkup).toContain('Trace')
    expect(tweetMarkup).toContain('the whole reply chain, plus self-replies, quotes and reposts from each included author')
    expect(tweetMarkup).not.toContain('Applies to')

    const multiMarkup = renderToStaticMarkup(
      <CaptureDialog
        open
        archiveId="personal"
        requestKey="tweet-modes-multi"
        initialItems={[
          { locator: 'https://x.com/user/status/111' },
          { locator: 'https://example.com/article' },
          { locator: 'x:222' },
        ]}
      />
    )
    expect(multiMarkup).toContain('Applies to 2 posts')

    const webMarkup = renderToStaticMarkup(
      <CaptureDialog
        open
        archiveId="personal"
        requestKey="non-tweet"
        initialItems={[{ locator: 'https://example.com/article' }]}
      />
    )
    expect(webMarkup).not.toContain('the reply chain this post belongs to')
    expect(webMarkup).not.toContain('the whole reply chain, plus self-replies, quotes and reposts from each included author')

    const threadMarkup = renderToStaticMarkup(
      <CaptureDialog
        open
        archiveId="personal"
        requestKey="tweet-mode-seeded-thread"
        initialItems={[{ locator: 'x:thread:2107165034463867001' }]}
      />
    )
    expect(threadMarkup).toMatch(/<input type="checkbox" checked=""\s*\/><span class="capture-tweet-mode-text"><span class="capture-browser-session-label">Thread/)

    const traceMarkup = renderToStaticMarkup(
      <CaptureDialog
        open
        archiveId="personal"
        requestKey="tweet-mode-seeded-trace"
        initialItems={[{ locator: 'x:trace:2107165034463867001' }]}
      />
    )
    expect(traceMarkup).toContain('A post where the author later quotes one of their own posts is found only when a reply also connects it.')
  })
})

describe('manual title controls', () => {
  const providers = [{ kind: 'codex_cli', label: 'Codex' }, { kind: 'anthropic', label: 'Anthropic' }]
  test('shows available providers and generation separately from editable title/body', () => {
    const markup = renderToStaticMarkup(<CaptureTextRow item={{ title: 'My title', body: 'My body', mime: 'text/plain' }} titleProviders={providers} titleProvider="anthropic" />)
    expect(markup).toContain('Generate title')
    expect(markup).toContain('Title provider')
    expect(markup).toContain('value="anthropic" selected=""')
    expect(markup).toContain('value="My title"')
    expect(markup).toContain('My body')
  })
  test('disables repeated generation while showing failures beside preserved drafts', () => {
    const markup = renderToStaticMarkup(<CaptureTextRow item={{ title: 'Edited', body: 'New body', mime: 'text/plain', titleBusy: true, titleError: 'Provider failed' }} titleProviders={providers} titleProvider="codex_cli" />)
    expect(markup).toContain('disabled="">Generating…')
    expect(markup).toContain('role="alert">Provider failed')
    expect(markup).toContain('value="Edited"')
    expect(markup).toContain('New body')
  })
})

describe('browser session', () => {
  // (a) Without browserSession prop, dashboard-invariant: no browser data controls
  test('without browserSession the markup contains no browser data controls', () => {
    const markup = renderToStaticMarkup(
      <CaptureDialog
        open
        archiveId="personal"
        initialItems={[{ locator: 'https://www.example.com/a' }]}
      />
    )
    expect(markup).not.toContain('Use my cookies')
    expect(markup).not.toContain('Include localStorage')
  })

  // (b) With browserSession whose appliesTo returns true: toggle visible, unchecked
  test('with matching browserSession the checkbox appears unchecked when defaults.cookies=false', () => {
    const browserSession = {
      pageUrl: 'https://www.example.com/a',
      host: 'www.example.com',
      defaults: { cookies: false, localStorage: false },
      appliesTo: () => true,
      load: () => new Promise(() => {}),
      requestAccess: () => {},
    }
    const markup = renderToStaticMarkup(
      <CaptureDialog
        open
        archiveId="personal"
        initialItems={[{ locator: 'https://www.example.com/a' }]}
        browserSession={browserSession}
      />
    )
    expect(markup).toContain('Use my cookies')
    // checkbox should not be checked (defaults.cookies = false)
    expect(markup).not.toContain('checked="" class="capture-browser-session-row"')
    // the checkbox input itself should not have checked
    const checkboxMatch = markup.match(/type="checkbox"[^>]*/)
    expect(checkboxMatch?.[0] ?? '').not.toContain('checked')
  })

  // (c) With browserSession whose appliesTo returns false: no toggle
  test('with non-matching browserSession (appliesTo false) the toggle is not shown', () => {
    const browserSession = {
      pageUrl: 'https://other.example.com/',
      host: 'other.example.com',
      defaults: { cookies: true, localStorage: true },
      appliesTo: () => false,
      load: () => new Promise(() => {}),
      requestAccess: () => {},
    }
    const markup = renderToStaticMarkup(
      <CaptureDialog
        open
        archiveId="personal"
        initialItems={[{ locator: 'https://www.example.com/a' }]}
        browserSession={browserSession}
      />
    )
    expect(markup).not.toContain('Use my cookies')
  })
})

describe('crawl external-link controls', () => {
  const item = { id: 7, locator: 'https://docs.example/guide/', crawlEnabled: true, crawlScope: 'prefix', crawlExternalMode: 'prompt', crawlClassifyExternal: false }

  test('offers link suggestions only when a classifier exists, with the disclosure attached', () => {
    const markup = renderToStaticMarkup(<CrawlControls item={item} globalSettings={{ crawl_classifier_available: true, crawl_max_pages_per_external_host: 25 }} onChange={() => {}} />)
    expect(markup).toContain('Suggest which links to keep')
    expect(markup).toContain('aria-describedby="crawl-classify-hint-7"')
    expect(markup).toContain('Sends link URLs and nearby text to the configured AI provider.')
    expect(markup).toContain('placeholder="25"')

    const without = renderToStaticMarkup(<CrawlControls item={item} globalSettings={{ crawl_classifier_available: false }} onChange={() => {}} />)
    expect(without).not.toContain('Suggest which links to keep')
  })

  test('hides the per-site cap and suggestions while outside links are off', () => {
    const markup = renderToStaticMarkup(<CrawlControls item={{ ...item, crawlExternalMode: 'off' }} globalSettings={{ crawl_classifier_available: true }} onChange={() => {}} />)
    expect(markup).not.toContain('Pages per external site')
    expect(markup).not.toContain('Suggest which links to keep')
  })
})
