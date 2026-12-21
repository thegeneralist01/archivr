import { memo, forwardRef, useCallback, useEffect, useImperativeHandle, useMemo, useRef, useState } from 'react';
import SkeletonEntryRow from './SkeletonEntryRow';
import { usePointerIntent } from '../pointerIntent';
import { useLongPress } from '../longPress';

import EntryRow from './EntryRow';

const OVERSCAN_PX = 500;
const ESTIMATE_DESKTOP = 36;
const ESTIMATE_COMPACT = 64;

export function estimateHeight(item, compact) {
  if (item.kind === 'skeleton') return compact ? 58 : ESTIMATE_DESKTOP;
  if (compact) return ESTIMATE_COMPACT;
  return item.entry.matches?.length ? 64 : ESTIMATE_DESKTOP;
}

export function findRange(rows, top, bottom) {
  if (rows.length === 0) return [0, 0];
  let lo = 0;
  let hi = rows.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (rows[mid].top + rows[mid].height <= top) lo = mid + 1;
    else hi = mid;
  }
  const start = lo;
  let l = start;
  let h = rows.length;
  while (l < h) {
    const mid = (l + h) >> 1;
    if (rows[mid].top < bottom) l = mid + 1;
    else h = mid;
  }
  return [start, Math.max(start, l)];
}

export function flattenEntries(entries, expandedUids, childrenByUid) {
  const out = [];
  for (const entry of entries) {
    out.push({ entry, parentUid: null });
    if (!expandedUids.has(entry.entry_uid)) continue;
    for (const child of childrenByUid.get(entry.entry_uid) ?? []) {
      out.push({ entry: child, parentUid: entry.entry_uid });
    }
  }
  return out;
}

export default memo(forwardRef(function EntriesView({
  entries, selectedUids, onRowClick, archiveId, pendingCaptures = [], foreignCaptures = [],
  deletedUids, renamedTitles, isPublicSession, canReorder = false, onChildReorderError,
  onStopCapture, onViewCapture, onEntryIntent, onRowContextMenu, onVisibleEntriesChange,
  compact = false,
}, ref) {
  const bodyRef = useRef(null);
  usePointerIntent(bodyRef, uid => onEntryIntent?.(uid));
  useLongPress(bodyRef);

  const [expandedUids, setExpandedUids] = useState(() => new Set());
  const [childrenByUid, setChildrenByUid] = useState(() => new Map());
  const [heights, setHeights] = useState(() => new Map());
  const heightsRef = useRef(heights);
  const [range, setRange] = useState({ start: 0, end: 40 });
  const elementsRef = useRef(new Map());
  const rowRefCallbacks = useRef(new Map());
  const observerRef = useRef(null);
  const frameRef = useRef(0);

  useEffect(() => {
    setExpandedUids(new Set());
    setChildrenByUid(new Map());
    setHeights(new Map());
    heightsRef.current = new Map();
  }, [archiveId]);

  useEffect(() => {
    setHeights(new Map());
    heightsRef.current = new Map();
  }, [compact]);

  const handleExpandedChange = useCallback((uid, expanded) => {
    setExpandedUids(prev => {
      if (prev.has(uid) === expanded) return prev;
      const next = new Set(prev);
      if (expanded) next.add(uid);
      else next.delete(uid);
      return next;
    });
  }, []);

  const handleChildrenChange = useCallback((uid, children) => {
    setChildrenByUid(prev => {
      const existing = prev.get(uid);
      if (existing && existing.length === children.length
        && existing.every((child, index) => child.entry_uid === children[index].entry_uid
          && child.title === children[index].title)) {
        return prev;
      }
      const next = new Map(prev);
      next.set(uid, children);
      return next;
    });
  }, []);

  // The visible order the keyboard uses: roots, plus expanded children.
  const flatItems = useMemo(
    () => flattenEntries(entries, expandedUids, childrenByUid),
    [entries, expandedUids, childrenByUid],
  );

  useEffect(() => {
    onVisibleEntriesChange?.(flatItems);
  }, [flatItems, onVisibleEntriesChange]);

  const items = useMemo(() => {
    const out = [];
    for (const cap of pendingCaptures.filter(c => c.archiveId === archiveId).reverse()) {
      out.push({ kind: 'skeleton', key: `p-${cap.id}`, cap, pending: true });
    }
    for (const cap of foreignCaptures.filter(c => c.archiveId === archiveId)) {
      out.push({ kind: 'skeleton', key: `f-${cap.id}`, cap, pending: false });
    }
    entries.forEach((entry, rowIndex) => {
      out.push({ kind: 'entry', key: entry.entry_uid, entry, rowIndex });
    });
    return out;
  }, [pendingCaptures, foreignCaptures, archiveId, entries]);

  const layout = useMemo(() => {
    let top = 0;
    const rows = items.map(item => {
      const height = heights.get(item.key) ?? estimateHeight(item, compact);
      const row = { ...item, top, height };
      top += height;
      return row;
    });
    return { rows, total: top };
  }, [items, heights, compact]);

  const updateRange = useCallback(() => {
    const body = bodyRef.current;
    if (!body || layout.rows.length === 0) {
      setRange(prev => (prev.start === 0 && prev.end === 0 ? prev : { start: 0, end: 0 }));
      return;
    }
    const bodyRect = body.getBoundingClientRect();
    const workspace = body.closest('.workspace');
    let viewportTop = 0;
    let viewportBottom = window.innerHeight;
    if (workspace) {
      const wsRect = workspace.getBoundingClientRect();
      const overflow = getComputedStyle(workspace).overflowY;
      if (overflow !== 'visible' && wsRect.height > 0) {
        viewportTop = Math.max(0, wsRect.top);
        viewportBottom = Math.min(window.innerHeight, wsRect.bottom);
      }
    }
    const top = Math.max(0, viewportTop - bodyRect.top - OVERSCAN_PX);
    const bottom = Math.max(top, viewportBottom - bodyRect.top + OVERSCAN_PX);
    const [start, end] = findRange(layout.rows, top, bottom);
    setRange(prev => (prev.start === start && prev.end === end ? prev : { start, end }));
  }, [layout.rows]);

  useEffect(() => {
    updateRange();
    const body = bodyRef.current;
    const workspace = body?.closest('.workspace');
    const schedule = () => {
      if (frameRef.current) return;
      frameRef.current = requestAnimationFrame(() => {
        frameRef.current = 0;
        updateRange();
      });
    };
    workspace?.addEventListener('scroll', schedule, { passive: true });
    window.addEventListener('scroll', schedule, { passive: true });
    window.addEventListener('resize', schedule);
    return () => {
      workspace?.removeEventListener('scroll', schedule);
      window.removeEventListener('scroll', schedule);
      window.removeEventListener('resize', schedule);
      if (frameRef.current) cancelAnimationFrame(frameRef.current);
      frameRef.current = 0;
    };
  }, [updateRange]);

  useEffect(() => {
    if (typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver(observed => {
      let changed = false;
      const next = new Map(heightsRef.current);
      for (const entry of observed) {
        const key = entry.target.dataset.virtualKey;
        if (!key) continue;
        const box = entry.borderBoxSize?.[0];
        const height = Math.ceil(box ? box.blockSize : entry.contentRect.height);
        if (height > 0 && Math.abs((next.get(key) ?? 0) - height) > 0.5) {
          next.set(key, height);
          changed = true;
        }
      }
      if (changed) {
        heightsRef.current = next;
        setHeights(next);
      }
    });
    observerRef.current = observer;
    for (const element of elementsRef.current.values()) observer.observe(element);
    return () => {
      observer.disconnect();
      observerRef.current = null;
    };
  }, []);

  const setRowRef = useCallback((key, element) => {
    const previous = elementsRef.current.get(key);
    if (previous && previous !== element) {
      observerRef.current?.unobserve(previous);
      elementsRef.current.delete(key);
    }
    if (element) {
      element.dataset.virtualKey = key;
      elementsRef.current.set(key, element);
      observerRef.current?.observe(element);
    }
  }, []);

  const rowRefFor = useCallback((key) => {
    let callback = rowRefCallbacks.current.get(key);
    if (!callback) {
      callback = element => setRowRef(key, element);
      rowRefCallbacks.current.set(key, callback);
    }
    return callback;
  }, [setRowRef]);

  useImperativeHandle(ref, () => ({
    scrollToUid(uid) {
      const flat = flatItems.find(item => item.entry.entry_uid === uid);
      const targetUid = flat?.parentUid ?? uid;
      const row = layout.rows.find(r => r.kind === 'entry' && r.entry.entry_uid === targetUid);
      const body = bodyRef.current;
      if (!row || !body) return;
      const bodyRect = body.getBoundingClientRect();
      const workspace = body.closest('.workspace');
      const workspaceScrolls = workspace && getComputedStyle(workspace).overflowY !== 'visible';
      const targetTop = bodyRect.top + row.top - 80;
      if (workspaceScrolls) {
        workspace.scrollTop += targetTop - workspace.getBoundingClientRect().top;
      } else {
        window.scrollBy(0, targetTop);
      }
      updateRange();
      requestAnimationFrame(() => {
        const element = body.querySelector(`[data-entry-uid="${CSS.escape(uid)}"]`);
        element?.scrollIntoView({ block: 'nearest' });
      });
    },
    expand(uid) { handleExpandedChange(uid, true); },
    collapse(uid) { handleExpandedChange(uid, false); },
    isExpanded(uid) { return expandedUids.has(uid); },
  }), [flatItems, layout.rows, handleExpandedChange, expandedUids, updateRange]);

  const visibleRows = layout.rows.slice(range.start, range.end);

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
        <div
          id="entries-body"
          ref={bodyRef}
          style={{ position: 'relative', height: layout.total || undefined }}
        >
          {visibleRows.map(row => row.kind === 'skeleton' ? (
            <SkeletonEntryRow
              key={row.key}
              rowRef={rowRefFor(row.key)}
              style={{ position: 'absolute', top: row.top, left: 0, right: 0 }}
              locator={row.cap.locator}
              crawl={row.cap.crawl}
              reconnecting={!!row.cap.reconnecting}
              onStop={row.cap.crawl ? () => onStopCapture?.(row.cap) : undefined}
              onView={row.cap.crawl ? () => onViewCapture?.(row.cap) : undefined}
            />
          ) : (
            <EntryRow
              key={row.key}
              entry={row.entry}
              rowIndex={row.rowIndex}
              archiveId={archiveId}
              isSelected={selectedUids.size === 1 && selectedUids.has(row.entry.entry_uid)}
              isMultiSelected={selectedUids.size >= 2 && selectedUids.has(row.entry.entry_uid)}
              onRowClick={onRowClick}
              onRowContextMenu={onRowContextMenu}
              selectedUids={selectedUids}
              deletedUids={deletedUids}
              renamedTitles={renamedTitles}
              isPublicSession={isPublicSession}
              canReorder={canReorder}
              onReorderError={onChildReorderError}
              style={{ position: 'absolute', top: row.top, left: 0, right: 0 }}
              rowRef={rowRefFor(row.key)}
              expanded={expandedUids.has(row.entry.entry_uid)}
              onExpandedChange={expanded => handleExpandedChange(row.entry.entry_uid, expanded)}
              onChildrenChange={handleChildrenChange}
            />
          ))}
        </div>
      </div>
    </section>
  );
}));
