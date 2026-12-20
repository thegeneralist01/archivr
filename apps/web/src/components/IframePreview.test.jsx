import { describe, expect, test } from 'bun:test';
import { renderToStaticMarkup } from 'react-dom/server';
import IframePreview, { highlightResult, isRelayedEscape, pageNavigation, pageScriptsUrl } from './IframePreview';

const src = '/api/archives/archive/entries/start/artifacts/0';
const sibling = '/api/archives/archive/entries/next/artifacts/0?vt=token';
const location = { href: 'https://archivr.example/archive', origin: 'https://archivr.example' };
const frameWindow = {};
const message = (href, source = frameWindow) => ({
  source,
  data: { type: 'archivr:page', href, title: 'Next page', originalUrl: 'https://original.example/next' },
});

describe('IframePreview', () => {
  test('accepts iframe navigation title and original URL for the toolbar', () => {
    expect(pageNavigation(message(sibling), frameWindow, src, location)).toEqual({
      href: `https://archivr.example${sibling}`,
      title: 'Next page',
      originalUrl: 'https://original.example/next',
    });
    expect(pageNavigation(message(`${src}?vt=token#section`), frameWindow, src, location)).toBeNull();
  });

  test('accepts highlight results only from the preview frame', () => {
    const result = (data, source = frameWindow) => highlightResult({ source, data }, frameWindow);
    expect(result({ type: 'archivr:highlight-result', count: 4, index: 0 })).toEqual({ count: 4, index: 0 });
    expect(result({ type: 'archivr:highlight-result', count: 0, index: -1 })).toEqual({ count: 0, index: -1 });
    expect(result({ type: 'archivr:highlight-result', count: 4, index: 0 }, {})).toBeNull();
    expect(result({ type: 'archivr:highlight-result', count: '4', index: 0 })).toBeNull();
    expect(result({ type: 'archivr:page', count: 4, index: 0 })).toBeNull();
    expect(highlightResult({ source: frameWindow, data: null }, frameWindow)).toBeNull();
  });

  test('accepts a relayed Escape only from the preview frame', () => {
    const escape = { type: 'archivr:key', key: 'Escape' };
    expect(isRelayedEscape({ source: frameWindow, data: escape }, frameWindow)).toBe(true);
    expect(isRelayedEscape({ source: {}, data: escape }, frameWindow)).toBe(false);
    expect(isRelayedEscape({ source: frameWindow, data: escape }, null)).toBe(false);
    expect(isRelayedEscape({ source: frameWindow, data: { type: 'archivr:key', key: 'j' } }, frameWindow)).toBe(false);
    expect(isRelayedEscape({ source: frameWindow, data: null }, frameWindow)).toBe(false);
  });

  test('ignores another window and unrelated messages', () => {
    expect(pageNavigation(message(sibling, {}), frameWindow, src, location)).toBeUndefined();
    expect(pageNavigation({ source: frameWindow, data: { type: 'other' } }, frameWindow, src, location)).toBeUndefined();
    expect(pageNavigation(message(sibling), null, src, location)).toBeUndefined();
  });

  test('does not use javascript, external or non-archive hrefs', () => {
    for (const href of ['javascript:alert(1)', 'https://evil.example/api/archives/a', '//evil.example/api/archives/a', '/settings']) {
      expect(pageNavigation(message(href), frameWindow, src, location)).toBeUndefined();
    }
  });

  test('rejects malformed message fields', () => {
    for (const data of [null, { type: 'archivr:page', href: 1 },
      { type: 'archivr:page', href: sibling, title: {}, originalUrl: null },
      { type: 'archivr:page', href: sibling, title: 'Title', originalUrl: {} }]) {
      expect(pageNavigation({ source: frameWindow, data }, frameWindow, src, location)).toBeUndefined();
    }
    const event = message(sibling);
    event.data.originalUrl = null;
    expect(pageNavigation(event, frameWindow, src, location).originalUrl).toBeNull();
  });

  test('page sandbox runs scripts without same-origin access and offers an enabled Scripts control', () => {
    const markup = renderToStaticMarkup(<IframePreview src={src} type="page" title="Start" />);
    expect(markup).toContain('sandbox="allow-scripts allow-popups allow-popups-to-escape-sandbox allow-modals allow-forms allow-downloads"');
    expect(markup).not.toContain('allow-same-origin');
    expect(markup).toContain('allow="clipboard-write; autoplay"');
    expect(markup).toContain('type="checkbox"');
    expect(markup).toContain('checked=""');
    expect(markup).toContain('Scripts');
    expect(markup).toContain(`href="${src}"`);
  });

  test('PDF retains its existing sandbox and has no Scripts control', () => {
    const markup = renderToStaticMarkup(<IframePreview src={src} type="pdf" />);
    expect(markup).toContain('sandbox="allow-same-origin allow-popups"');
    expect(markup).not.toContain('allow-scripts');
    expect(markup).not.toContain('type="checkbox"');
    expect(markup).toContain('Open PDF');
  });

  test('disabling scripts adds scripts=0 while preserving queries and fragments', () => {
    expect(pageScriptsUrl(src, false)).toBe(`${src}?scripts=0`);
    expect(pageScriptsUrl(`${src}?vt=token#section`, false)).toBe(`${src}?vt=token&scripts=0#section`);
    expect(pageScriptsUrl(`${src}?scripts=1&vt=token`, false)).toBe(`${src}?scripts=0&vt=token`);
    expect(pageScriptsUrl(src, true)).toBe(src);
  });
});
