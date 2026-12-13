import { useEffect, useState } from 'react';

export default function IframePreview({ src, type, title, originalUrl }) {
  const [nav, setNav] = useState(null);
  const [frameKey, setFrameKey] = useState(0);
  useEffect(() => { setNav(null); }, [src]);
  const displayUrl = nav?.live ? 'Live page (not archived)' : nav ? nav.originalUrl || nav.href : originalUrl || src;
  const displayTitle = nav ? nav.title || null : title || null;

  function handleLoad(event) {
    if (type !== 'page') return;
    try {
      const frame = event.currentTarget;
      const href = frame.contentWindow.location.href;
      const start = new URL(src, window.location.href);
      const current = new URL(href);
      if (current.pathname !== start.pathname || current.search !== start.search) {
        const doc = frame.contentDocument;
        setNav({ href, title: doc.title, originalUrl: doc.querySelector('meta[name="archivr-original-url"]')?.content });
      } else {
        setNav(null);
      }
    } catch {
      setNav({ live: true });
    }
  }

  function backToStart() {
    setNav(null);
    setFrameKey(key => key + 1);
  }

  return (
    <div
      className="preview-iframe-wrap"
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
          {nav && <button type="button" className="btn-ghost" onClick={backToStart}>Back to start</button>}
          <a
            href={nav?.href || src}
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
      <iframe
        key={`${src}:${frameKey}`}
        src={src}
        onLoad={handleLoad}
        sandbox="allow-same-origin allow-popups"
        allow="autoplay 'none'"
        referrerPolicy="no-referrer"
        style={{ flex: 1, border: 'none', width: '100%', minHeight: 0 }}
        title={displayTitle || (type === 'pdf' ? 'PDF preview' : 'Page preview')}
      />
    </div>
  );
}
