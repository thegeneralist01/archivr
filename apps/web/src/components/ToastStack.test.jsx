import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import ToastStack from './ToastStack.jsx'

test('renders nothing when there are no toasts', () => {
  expect(renderToStaticMarkup(<ToastStack toasts={[]} onDismiss={() => {}} />)).toBe('')
})

test('renders per-type TTLs, short locator, and accessible controls', () => {
  const markup = renderToStaticMarkup(
    <ToastStack
      toasts={[
        {
          id: 1,
          type: 'success',
          headline: 'Link copied',
          locator: 'https://example.com/very/long/path/segment/article-slug-here?ref=share',
          text: '',
        },
        {
          id: 2,
          type: 'warning',
          headline: 'Archived with warnings',
          locator: 'https://example.com/page',
          text: 'uBlock unavailable',
        },
        {
          id: 3,
          type: 'error',
          headline: 'Capture failed',
          locator: 'http://127.0.0.1:1/',
          text: 'connection refused',
        },
      ]}
      onDismiss={() => {}}
      onIgnoreUblock={() => {}}
    />,
  )

  expect(markup).toContain('role="log"')
  expect(markup).toContain('toast--success')
  expect(markup).toContain('--toast-ttl:3200ms')
  expect(markup).toContain('example.com/…/article-slug-here?ref=share')

  expect(markup).toContain('toast--warning')
  expect(markup).toContain('--toast-ttl:6000ms')
  expect(markup).toContain('>Details</button>')
  expect(markup).toContain('>Ignore</button>')

  expect(markup).toContain('toast--error')
  expect(markup).toContain('>View error</button>')
  expect(markup).toContain('aria-label="Dismiss"')
  expect(markup).toContain('data-paused="false"')
})
