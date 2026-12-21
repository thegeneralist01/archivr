// Bottom tab bar for the compact layout (signed-in users). Runs, Admin,
// Settings, the theme and Log out live behind More.

const ICONS = {
  archive: <><path d="M4 6h16M4 12h16M4 18h10" /></>,
  tags: <><path d="M3 12.6V4a1 1 0 0 1 1-1h8.6a1 1 0 0 1 .7.3l7.4 7.4a1 1 0 0 1 0 1.4l-8.6 8.6a1 1 0 0 1-1.4 0L3.3 13.3a1 1 0 0 1-.3-.7z" /><circle cx="8" cy="8" r="1.5" /></>,
  collections: <><path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z" /></>,
  more: <><circle cx="5" cy="12" r="1.4" /><circle cx="12" cy="12" r="1.4" /><circle cx="19" cy="12" r="1.4" /></>,
  capture: <><path d="M12 5v14M5 12h14" /></>,
}

function Icon({ name }) {
  return (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      {ICONS[name]}
    </svg>
  )
}

// Views reached through More; the tab is marked active while one is shown.
export const MORE_VIEWS = ['runs', 'admin', 'settings']

export default function MobileNav({ view, onViewChange, onCaptureClick, onMoreClick, moreOpen, onPreloadView, onPreloadCapture }) {
  const tab = (name, label) => (
    <button
      type="button"
      className={`mobile-nav-item${view === name ? ' is-active' : ''}`}
      aria-current={view === name ? 'page' : undefined}
      onPointerEnter={() => onPreloadView?.(name)}
      onFocus={() => onPreloadView?.(name)}
      onClick={() => onViewChange(name)}
    >
      <Icon name={name} />
      <span>{label}</span>
    </button>
  )
  return (
    <nav className="mobile-nav" aria-label="Primary">
      {tab('archive', 'Archive')}
      {tab('tags', 'Tags')}
      <button type="button" className="mobile-nav-item mobile-nav-capture"
        onPointerEnter={onPreloadCapture}
        onFocus={onPreloadCapture}
        onClick={onCaptureClick}>
        <span className="mobile-nav-capture-disc"><Icon name="capture" /></span>
        <span>Capture</span>
      </button>
      {tab('collections', 'Collections')}
      <button
        type="button"
        className={`mobile-nav-item${MORE_VIEWS.includes(view) ? ' is-active' : ''}`}
        aria-haspopup="menu"
        aria-expanded={moreOpen}
        onPointerEnter={() => { for (const name of MORE_VIEWS) onPreloadView?.(name) }}
        onFocus={() => { for (const name of MORE_VIEWS) onPreloadView?.(name) }}
        onClick={onMoreClick}
      >
        <Icon name="more" />
        <span>More</span>
      </button>
    </nav>
  )
}
