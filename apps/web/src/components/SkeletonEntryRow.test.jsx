import { describe, expect, test } from 'bun:test';
import { renderToStaticMarkup } from 'react-dom/server';

import SkeletonEntryRow from './SkeletonEntryRow';

describe('SkeletonEntryRow', () => {
  test('shows crawl progress, site kind and the Stop action', () => {
    const markup = renderToStaticMarkup(<SkeletonEntryRow locator="https://example.com/docs/"
      crawl={{ pages_archived: 3, files_archived: 2, failed: 1, queued: 7 }} onStop={() => {}} />)
    expect(markup).toContain('Crawling…')
    expect(markup).toContain('(site)')
    expect(markup).toContain('5 archived · 1 failed · 7 queued')
    expect(markup).toContain('>Stop</button>')
    expect(markup).not.toContain('Archiving…')
  })

  test('replaces Stop with Stopping after cancellation is requested', () => {
    const markup = renderToStaticMarkup(<SkeletonEntryRow locator="https://example.com"
      crawl={{ cancel_requested: true }} onStop={() => {}} />)
    expect(markup).toContain('Stopping…')
    expect(markup).not.toContain('>Stop</button>')
  })

  test('renders a compact archiving status row for a locator', () => {
    const markup = renderToStaticMarkup(
      <SkeletonEntryRow locator="tweet:1891234567890123456" />,
    );

    expect(markup).toContain('in-progress-entry-row__spinner');
    expect(markup).toContain('tweet:1891234567890123456');
    expect(markup).toContain('Archiving…');
    expect(markup).not.toContain('(playlist)');
  });

  test('labels playlist and channel locators', () => {
    const collectionLocators = [
      'https://www.youtube.com/watch?v=abc123&list=PL123',
      'https://www.youtube.com/playlist/PL123',
      'https://www.youtube.com/channel/UC123',
      'yt:playlist:PL123',
      'yt:channel:UC123',
      'ytm:playlist:PL123',
      'spotify:playlist:123',
      'spotify:album:123',
    ];

    for (const locator of collectionLocators) {
      const markup = renderToStaticMarkup(<SkeletonEntryRow locator={locator} />);
      expect(markup).toContain('(playlist)');
    }
  });

  test('truncates long locators to 80 displayed characters', () => {
    const locator = 'x'.repeat(100);
    const markup = renderToStaticMarkup(<SkeletonEntryRow locator={locator} />);
    const visibleLocator = markup.match(/in-progress-entry-row__locator"[^>]*>(.*?)<\/span>/)?.[1];

    expect(visibleLocator).toBe(`${'x'.repeat(79)}…`);
  });
});

describe('reviewed crawl rows', () => {
  test('a waiting crawl offers View and shows how many links wait', () => {
    const markup = renderToStaticMarkup(<SkeletonEntryRow locator="https://docs.example/"
      crawl={{ external_mode: 'prompt', state: 'awaiting_review', pending_review: 1136 }} onStop={() => {}} onView={() => {}} />)
    expect(markup).toContain('Awaiting review')
    expect(markup).toContain('1,136 to review')
    expect(markup).toContain('>View</button>')
    expect(markup).not.toContain('Crawling…')
  })

  test('crawls without outside-link review keep the old row', () => {
    const markup = renderToStaticMarkup(<SkeletonEntryRow locator="https://docs.example/"
      crawl={{ external_mode: 'off', pending_review: 4 }} onStop={() => {}} onView={() => {}} />)
    expect(markup).not.toContain('>View</button>')
    expect(markup).not.toContain('to review')
  })
})
