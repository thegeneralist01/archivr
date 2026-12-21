import { crawlProgressText, isAwaitingReview } from '../crawl.js';

const COLLECTION_MARKERS = [
  'list=',
  '/playlist/',
  '/channel/',
  'yt:playlist:',
  'yt:channel:',
  'ytm:playlist:',
  'spotify:playlist:',
  'spotify:album:',
];

function isCollectionLocator(locator) {
  const normalized = locator.toLowerCase();
  return COLLECTION_MARKERS.some(marker => normalized.includes(marker));
}

function truncateLocator(locator) {
  return locator.length > 80 ? `${locator.slice(0, 79)}…` : locator;
}

export default function SkeletonEntryRow({ locator = '', crawl = null, reconnecting = false, onStop, onView, style, rowRef }) {
  const locatorText = String(locator);
  const isCollection = isCollectionLocator(locatorText);
  // Crawls that review outside links can be opened in the crawl monitor.
  const reviewed = !!crawl?.external_mode && crawl.external_mode !== 'off';
  const awaiting = isAwaitingReview(crawl);
  const pending = reviewed && crawl.pending_review > 0 ? crawl.pending_review : 0;

  return (
    <div className="in-progress-entry-row" role="status" aria-live="polite" style={style} ref={rowRef}>
      <span className={`cap-spinner in-progress-entry-row__spinner${awaiting ? ' is-waiting' : ''}`} aria-hidden="true" />
      <span className="in-progress-entry-row__locator" title={locatorText}>
        {truncateLocator(locatorText)}
      </span>
      <span className="in-progress-entry-row__status">
        {awaiting ? 'Awaiting review' : crawl ? 'Crawling…' : 'Archiving…'}
        {crawl ? <span className="in-progress-entry-row__kind">(site)</span> : isCollection && <span className="in-progress-entry-row__kind">(playlist)</span>}
        {crawl && crawl.pages_archived != null && <span className="in-progress-entry-row__progress">{crawlProgressText(crawl)}</span>}
        {pending > 0 && <span className="in-progress-entry-row__badge">{pending.toLocaleString('en-US')} to review</span>}
        {reconnecting && <span className="in-progress-entry-row__progress">Reconnecting…</span>}
      </span>
      {reviewed && onView && (
        <button type="button" className="in-progress-entry-row__stop in-progress-entry-row__view" onClick={onView}>View</button>
      )}
      {crawl && (crawl.cancel_requested
        ? <span className="in-progress-entry-row__progress">Stopping…</span>
        : <button type="button" className="in-progress-entry-row__stop" onClick={onStop}>Stop</button>)}
    </div>
  );
}
