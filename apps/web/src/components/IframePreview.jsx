import { useEffect, useRef, useState } from 'react';
import StorageOfflineNotice, { useMediaStorageError } from './StorageOfflineNotice';
import { MatchNav, useHighlightTerms } from './Highlight';

// undefined means an untrusted or unrelated message; null means back at the start.
export function pageNavigation(event, frameWindow, src, location) {
  if (!frameWindow || event.source !== frameWindow || event.data?.type !== 'archivr:page') return undefined;
  const { href, title, originalUrl } = event.data;
  if (typeof href !== 'string' || typeof title !== 'string'
    || (originalUrl !== null && typeof originalUrl !== 'string')) return undefined;
  try {
    const current = new URL(href, location.href);
    const start = new URL(src, location.href);
    if (current.origin !== location.origin || !current.pathname.startsWith('/api/archives/')) return undefined;
    return current.pathname === start.pathname ? null : { href: current.href, title, originalUrl };
  } catch {
    return undefined;
  }
}

// The archived page's bridge relays an Escape the page left unhandled, because
// keys pressed inside the cross-origin frame never reach the app.
export function isRelayedEscape(event, frameWindow) {
  return !!frameWindow && event.source === frameWindow
    && event.data?.type === 'archivr:key' && event.data.key === 'Escape';
}

// The bridge answers every highlight request with the match count and the
// current match. Anything else, or a message from another window, is ignored.
export function highlightResult(event, frameWindow) {
  if (!frameWindow || event.source !== frameWindow || event.data?.type !== 'archivr:highlight-result') return null;
  const { count, index } = event.data;
  if (!Number.isInteger(count) || count < 0 || !Number.isInteger(index)) return null;
  return { count, index };
}

export function pageScriptsUrl(src, enabled) {
  if (enabled) return src;
  const hashIndex = src.indexOf('#');
  const hash = hashIndex === -1 ? '' : src.slice(hashIndex);
  const [path, query = ''] = (hashIndex === -1 ? src : src.slice(0, hashIndex)).split('?');
  const params = new URLSearchParams(query);
  params.set('scripts', '0');
  return `${path}?${params}${hash}`;
}

export default function IframePreview({ src, type, title, originalUrl }) {
  const [nav, setNav] = useState(null);
  const [frameKey, setFrameKey] = useState(0);
  const [scriptsEnabled, setScriptsEnabled] = useState(true);
  const [matches, setMatches] = useState({ count: 0, index: -1 });
  const iframeRef = useRef(null);
  const terms = useHighlightTerms();
  const termsRef = useRef(terms);
  termsRef.current = terms;
  const frameSrc = type === 'page' ? pageScriptsUrl(src, scriptsEnabled) : src;
  // An iframe "loads" even when the server answered 503, so the first load of
  // each frame asks whether the document sits on an offline storage backend.
  const storage = useMediaStorageError(frameSrc);
  const checkedFrameRef = useRef(null);
  const frameId = `${frameSrc}:${frameKey}`;
  function handleFrameLoad() {
    if (checkedFrameRef.current === frameId) return;
    checkedFrameRef.current = frameId;
    storage.check();
  }
  function retryFrame() {
    storage.retry();
    setFrameKey(key => key + 1);
  }
  useEffect(() => { setNav(null); }, [src, type]);
  useEffect(() => {
    if (type !== 'page') return;
    function handleMessage(event) {
      const frameWindow = iframeRef.current?.contentWindow;
      if (isRelayedEscape(event, frameWindow)) {
        document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
        return;
      }
      const result = highlightResult(event, frameWindow);
      if (result) {
        setMatches(result);
        return;
      }
      const next = pageNavigation(event, frameWindow, src, window.location);
      if (next === undefined) return;
      setNav(next);
      // Every page load (first view, a followed link) gets the current terms.
      setMatches({ count: 0, index: -1 });
      if (termsRef.current.length) {
        frameWindow.postMessage({ type: 'archivr:highlight', terms: termsRef.current }, '*');
      }
    }
    window.addEventListener('message', handleMessage);
    return () => window.removeEventListener('message', handleMessage);
  }, [src, type]);
  // A new search while the page is open repaints it.
  useEffect(() => {
    if (type !== 'page') return;
    iframeRef.current?.contentWindow?.postMessage({ type: 'archivr:highlight', terms }, '*');
  }, [terms, type]);

  function stepMatch(delta) {
    iframeRef.current?.contentWindow?.postMessage({ type: 'archivr:highlight-step', delta }, '*');
  }
  const displayUrl = nav ? nav.originalUrl || nav.href : originalUrl || src;
  const displayTitle = nav ? nav.title || null : title || null;

  function toggleScripts(event) {
    setScriptsEnabled(event.target.checked);
    setNav(null);
    setFrameKey(key => key + 1);
  }

  function backToStart() {
    setNav(null);
    setFrameKey(key => key + 1);
  }

  return (
    <div
      className="preview-iframe-wrap"
      data-highlight-skip=""
      style={{ flex: 1, minHeight: 0, display: 'flex', flexDirection: 'column' }}
    >
      <div
        className="preview-iframe-toolbar"
        style={{
          display: 'flex',
          flexDirection: 'column',
          gap: '2px',
          padding: '6px 12px',
          borderBottom: '1px solid var(--line-soft)',
          background: 'var(--paper-2)',
          flexShrink: 0,
        }}
      >
        {displayTitle && (
          <span style={{
            fontSize: '0.85rem',
            fontWeight: 600,
            color: 'var(--ink)',
            fontFamily: 'var(--sans)',
            overflow: 'hidden',
            textOverflow: 'ellipsis',
            whiteSpace: 'nowrap',
          }}>
            {displayTitle}
          </span>
        )}
        <div style={{ display: 'flex', alignItems: 'center', gap: '8px' }}>
          <span style={{
            flex: 1,
            overflow: 'hidden',
            textOverflow: 'ellipsis',
            whiteSpace: 'nowrap',
            fontSize: '0.78rem',
            color: 'var(--muted)',
            fontFamily: 'var(--sans)',
          }}>
            {displayUrl}
          </span>
          {type === 'page' && (
            <label style={{ display: 'flex', alignItems: 'center', gap: '4px', fontSize: '0.78rem', color: 'var(--muted)' }}>
              <input type="checkbox" checked={scriptsEnabled} onChange={toggleScripts} />
              Scripts
            </label>
          )}
          {type === 'page' && <MatchNav count={matches.count} index={matches.index} onStep={stepMatch} />}
          {nav && <button type="button" className="btn-ghost" onClick={backToStart}>Back to start</button>}
          <a
            href={nav?.href || frameSrc}
            target="_blank"
            rel="noreferrer noopener"
            style={{
              fontSize: '0.78rem',
              color: 'var(--accent)',
              textDecoration: 'none',
              whiteSpace: 'nowrap',
              fontFamily: 'var(--sans)',
              flexShrink: 0,
            }}
          >
            {type === 'pdf' ? 'Open PDF ↗' : 'Open in new tab ↗'}
          </a>
        </div>
      </div>
      {storage.error ? (
        <StorageOfflineNotice error={storage.error} onRetry={retryFrame} />
      ) : (
        <iframe
          key={frameId}
          ref={iframeRef}
          onLoad={handleFrameLoad}
          src={frameSrc}
          sandbox={type === 'page'
            ? 'allow-scripts allow-popups allow-popups-to-escape-sandbox allow-modals allow-forms allow-downloads'
            : 'allow-same-origin allow-popups'}
          allow={type === 'page' ? 'clipboard-write; autoplay' : "autoplay 'none'"}
          referrerPolicy="no-referrer"
          style={{ flex: 1, border: 'none', width: '100%', minHeight: 0 }}
          title={displayTitle || (type === 'pdf' ? 'PDF preview' : 'Page preview')}
        />
      )}
    </div>
  );
}
