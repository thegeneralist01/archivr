import { crawlProgressText } from '../crawl.js';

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

export default function SkeletonEntryRow({ locator = '', crawl = null, onStop }) {
  const locatorText = String(locator);
  const isCollection = isCollectionLocator(locatorText);

  return (
    <div className="in-progress-entry-row" role="status" aria-live="polite">
      <span className="cap-spinner in-progress-entry-row__spinner" aria-hidden="true" />
      <span className="in-progress-entry-row__locator" title={locatorText}>
        {truncateLocator(locatorText)}
      </span>
      <span className="in-progress-entry-row__status">
        {crawl ? 'Crawling…' : 'Archiving…'}
        {crawl ? <span className="in-progress-entry-row__kind">(site)</span> : isCollection && <span className="in-progress-entry-row__kind">(playlist)</span>}
        {crawl && crawl.pages_archived != null && <span className="in-progress-entry-row__progress">{crawlProgressText(crawl)}</span>}
      </span>
      {crawl && (crawl.cancel_requested
        ? <span className="in-progress-entry-row__progress">Stopping…</span>
        : <button type="button" className="in-progress-entry-row__stop" onClick={onStop}>Stop</button>)}
    </div>
  );
}
