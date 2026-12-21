import { memo, useRef } from 'react';
import SkeletonEntryRow from './SkeletonEntryRow';
import { usePointerIntent } from '../pointerIntent';
import { useLongPress } from '../longPress';

import EntryRow from './EntryRow';

export default memo(function EntriesView({ entries, selectedUids, onRowClick, archiveId, pendingCaptures = [], foreignCaptures = [], deletedUids, renamedTitles, isPublicSession, canReorder = false, onChildReorderError, onStopCapture, onViewCapture, onEntryIntent, onRowContextMenu }) {
  const bodyRef = useRef(null);
  usePointerIntent(bodyRef, uid => onEntryIntent?.(uid));
  useLongPress(bodyRef);
  return (
    <section id="archive-view" className="view is-active">
      <div className="entry-table">
        <div className="entry-header-row">
          <div className="col-check" aria-hidden="true" />
          <div className="col-added">Added</div>
          <div className="col-title">Title</div>
          <div className="col-type">Type</div>
          <div className="col-size">Size</div>
          <div className="col-url">Original URL</div>
        </div>
        <div id="entries-body" ref={bodyRef}>
          {pendingCaptures.filter(c => c.archiveId === archiveId).reverse().map(cap => (
            <SkeletonEntryRow key={cap.id} locator={cap.locator} crawl={cap.crawl} reconnecting={!!cap.reconnecting} onStop={cap.crawl ? () => onStopCapture?.(cap) : undefined} onView={cap.crawl ? () => onViewCapture?.(cap) : undefined} />
          ))}
          {foreignCaptures.filter(c => c.archiveId === archiveId).map(cap => (
            <SkeletonEntryRow key={cap.id} locator={cap.locator} crawl={cap.crawl} onStop={cap.crawl ? () => onStopCapture?.(cap) : undefined} onView={cap.crawl ? () => onViewCapture?.(cap) : undefined} />
          ))}
          {entries.map((entry, idx) => (
            <EntryRow
              key={entry.entry_uid}
              entry={entry}
              rowIndex={idx}
              archiveId={archiveId}
              isSelected={selectedUids.size === 1 && selectedUids.has(entry.entry_uid)}
              isMultiSelected={selectedUids.size >= 2 && selectedUids.has(entry.entry_uid)}
              onRowClick={onRowClick}
              onRowContextMenu={onRowContextMenu}
              selectedUids={selectedUids}
              deletedUids={deletedUids}
              renamedTitles={renamedTitles}
              isPublicSession={isPublicSession}
              canReorder={canReorder}
              onReorderError={onChildReorderError}
            />
          ))}
        </div>
      </div>
    </section>
  );
});
