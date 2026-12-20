import React, { useCallback, useEffect, useId, useRef, useState } from "react";
import { send } from "./bridge";
import { isWaitingCrawlState } from "./core";
import type { CaptureCollectionsResponse } from "./messages";

const NOTICE_TTLS: Record<Notice["type"], number> = {
  info: 3200,
  success: 3200,
  warning: 6000,
  error: 6000,
};
const EXIT_FALLBACK_MS = 600;

export type Notice = {
  id: string;
  message: string;
  type: "info" | "success" | "error" | "warning";
  locator?: string;
  jobUid?: string;
  jobUids?: string[];
  persistent?: boolean;
  detail?: string;
};
export type NoticeInput = Omit<Notice, "id"> & { id?: string };
const CAPTURING_MESSAGE = "Capturing… You can close this tab.";
/**
 * The capture-feedback notice for a crawl parked until the user acts in
 * Archivr, or null while it is not waiting. It occupies the job's notice slot
 * and its "Open in Archivr" action opens the crawl monitor.
 */
export function crawlWaitingNotice(
  jobUid: string,
  crawl: { state?: unknown; pending_review?: unknown } | null | undefined,
  locator?: string,
): NoticeInput | null {
  if (!isWaitingCrawlState(crawl?.state)) return null;
  const pending = crawl?.pending_review;
  const count = typeof pending === "number" && Number.isInteger(pending) && pending >= 0 ? pending : null;
  const review = crawl?.state === "awaiting_review";
  return {
    id: jobUid,
    jobUid,
    locator,
    type: "info",
    message: review
      ? count === null
        ? "Crawl waiting for review"
        : `Crawl waiting for review · ${count} ${count === 1 ? "link" : "links"}`
      : "Crawl paused",
    detail: review
      ? "Outside links wait for your approval. Approve, deny or finish the crawl in Archivr."
      : "The server restarted during this crawl. Resume or finish it in Archivr.",
  };
}
export function replaceNotice(current: Notice[], input: NoticeInput): Notice[] {
  const notice = { ...input, id: input.id || crypto.randomUUID() };
  return [...current.filter((item) => item.id !== notice.id), notice].slice(-5);
}
export function useNotifications() {
  const [notices, setNotices] = useState<Notice[]>([]);
  const notify = useCallback(
    (input: NoticeInput) => setNotices((items) => replaceNotice(items, input)),
    [],
  );
  const dismiss = useCallback(
    (id: string) =>
      setNotices((items) => items.filter((item) => item.id !== id)),
    [],
  );
  return { notices, notify, dismiss };
}
export function useCaptureNotifications(
  notify: (input: NoticeInput) => void,
  dismiss: (id: string) => void,
) {
  const jobs = useRef(new Map<string, { jobUid: string; locator: string; batchId?: string | null }>());
  const batches = useRef(new Map<string, string[]>());
  const waiting = useRef(new Set<string>());
  const settled = useRef<{ jobUid: string; locator: string } | undefined>(undefined);
  const capturing = (job: { jobUid: string; locator: string }) =>
    notify({
      id: job.jobUid,
      jobUid: job.jobUid,
      locator: job.locator,
      message: CAPTURING_MESSAGE,
      type: "info",
      persistent: true,
    });
  return {
    onJobStarted(job: { id: string; jobUid: string; locator: string; batchId?: string | null }) {
      jobs.current.set(job.id, job);
      capturing(job);
    },
    // Crawl progress arrives on every poll; the notice changes only when the
    // crawl starts or stops waiting for the user, never per poll.
    onJobProgress(id: string, crawl: { state?: unknown; pending_review?: unknown } | null) {
      const job = jobs.current.get(id);
      if (!job) return;
      const notice = crawlWaitingNotice(job.jobUid, crawl, job.locator);
      if (notice && !waiting.current.has(id)) {
        waiting.current.add(id);
        notify(notice);
      } else if (!notice && waiting.current.delete(id)) {
        capturing(job);
      }
    },
    onJobSettled(id: string, result?: { status: string }) {
      const job = jobs.current.get(id);
      if (!job) return;
      waiting.current.delete(id);
      settled.current = job;
      if (job.batchId && result?.status === "completed") {
        const completed = batches.current.get(job.batchId) || [];
        completed.push(job.jobUid);
        batches.current.set(job.batchId, completed);
      }
      jobs.current.delete(id);
      dismiss(job.jobUid);
    },
    onToast(
      message: string | null,
      locator: string | null,
      type?: string,
      headline?: string,
      metadata?: { batchId: string },
    ) {
      const job =
        locator && settled.current?.locator === locator
          ? settled.current
          : undefined;
      const kind = type === "success" || type === "warning" || type === "info" ? type : "error";
      notify({
        id: job?.jobUid,
        jobUid: job?.jobUid,
        jobUids: metadata?.batchId ? batches.current.get(metadata.batchId) : undefined,
        locator: locator || undefined,
        type: kind,
        message:
          headline ||
          (kind === "success"
            ? "Archived in Archivr."
            : kind === "warning"
              ? "Archived with warnings"
              : kind === "info"
                ? message || "Capture update"
                : "Capture failed"),
        detail: message || undefined,
      });
      settled.current = undefined;
      if (metadata?.batchId) batches.current.delete(metadata.batchId);
    },
  };
}

// For URLs: show hostname/…/tail (drops protocol + middle path, keeps domain + identifier).
// For shorthands (yt:, x:, etc.): keep the tail since it's the whole identifier.
// CSS text-overflow:ellipsis on .toast-locator handles any remaining overflow.
function shortLocator(locator?: string): string | null {
  if (!locator) return null;
  if (locator.length <= 52) return locator;
  try {
    const { hostname, pathname, search } = new URL(locator);
    const segments = pathname.split("/").filter(Boolean);
    const tail = (segments[segments.length - 1] ?? "") + search;
    const candidate = tail ? `${hostname}/\u2026/${tail}` : hostname;
    return candidate.length <= 56
      ? candidate
      : `${candidate.slice(0, 53)}\u2026`;
  } catch {
    return `\u2026${locator.slice(-51)}`;
  }
}

function DismissCross() {
  return (
    <svg width="10" height="10" viewBox="0 0 10 10" fill="none" aria-hidden="true">
      <path
        d="M1.5 1.5L8.5 8.5M8.5 1.5L1.5 8.5"
        stroke="currentColor"
        strokeWidth="1"
        strokeLinecap="round"
      />
    </svg>
  );
}

function ChevronDown() {
  return (
    <svg width="10" height="10" viewBox="0 0 10 10" fill="none" aria-hidden="true">
      <path
        d="M2 3.5L5 6.5L8 3.5"
        stroke="currentColor"
        strokeWidth="1.2"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

export function Notifications({
  notices,
  onDismiss,
}: {
  notices: Notice[];
  onDismiss: (id: string) => void;
}) {
  if (!notices.length) return null;
  return (
    <div
      className="toast-stack extension-notifications"
      role="log"
      aria-live="polite"
      aria-label="Notifications"
    >
      {notices.map((notice) => (
        <Notification key={notice.id} notice={notice} onDismiss={onDismiss} />
      ))}
    </div>
  );
}

function Notification({
  notice,
  onDismiss,
}: {
  notice: Notice;
  onDismiss: (id: string) => void;
}) {
  const revisionKey = [
    notice.type,
    notice.persistent ? "1" : "0",
    notice.message,
    notice.detail ?? "",
    notice.locator ?? "",
    notice.jobUid ?? "",
    notice.jobUids?.join(",") ?? "",
  ].join("\0");
  return (
    <NotificationCard key={revisionKey} notice={notice} onDismiss={onDismiss} />
  );
}

function NotificationCard({
  notice,
  onDismiss,
}: {
  notice: Notice;
  onDismiss: (id: string) => void;
}) {
  const ttl = notice.persistent ? null : NOTICE_TTLS[notice.type];

  const [expanded, setExpanded] = useState(false);
  const [pressSeq, setPressSeq] = useState(0);
  const [hovered, setHovered] = useState(false);
  const [focused, setFocused] = useState(false);
  const [leaving, setLeaving] = useState(false);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [collectionOpen, setCollectionOpen] = useState(false);
  const [collectionData, setCollectionData] = useState<CaptureCollectionsResponse | null>(null);
  const [collectionUid, setCollectionUid] = useState("");
  const [collectionError, setCollectionError] = useState("");
  const [collectionResult, setCollectionResult] = useState("");
  const drawerId = useId();
  const collectionButton = useRef<HTMLButtonElement>(null);
  const collectionSelect = useRef<HTMLSelectElement>(null);
  const canFile = Boolean(notice.jobUid || notice.jobUids?.length) &&
    (notice.type === "success" || notice.type === "warning");
  const drawerOpen = expanded || collectionOpen;
  const selectedCollection = collectionData?.collections.find(item => item.collection_uid === collectionUid);

  useEffect(() => {
    if (collectionOpen && collectionData) collectionSelect.current?.focus();
  }, [collectionOpen, collectionData]);

  async function loadCollections() {
    setBusy(true);
    setCollectionError("");
    setCollectionResult("");
    setCollectionData(null);
    setCollectionUid("");
    try {
      const data: CaptureCollectionsResponse = await send("GET_CAPTURE_COLLECTIONS", {
        jobUids: notice.jobUids || [notice.jobUid!],
      });
      setCollectionData(data);
      setCollectionUid(data.collections.find(item => !item.already_added)?.collection_uid || "");
    } catch (error) {
      setCollectionError(error instanceof Error ? error.message : "Unable to load collections.");
    } finally {
      setBusy(false);
    }
  }

  useEffect(() => {
    if (collectionResult) collectionButton.current?.focus();
  }, [collectionResult]);

  async function addToCollection(event: React.FormEvent) {
    event.preventDefault();
    if (busy || !selectedCollection || leaving) return;
    setBusy(true);
    setCollectionError("");
    try {
      await send("ADD_CAPTURE_TO_COLLECTION", {
        jobUids: notice.jobUids || [notice.jobUid!],
        collectionUid,
      });
      setCollectionResult(`Added to ${selectedCollection.name}`);
      setCollectionData(null);
      setCollectionOpen(false);
    } catch (error) {
      setCollectionError(error instanceof Error ? error.message : "Unable to add to collection.");
    } finally {
      setBusy(false);
    }
  }

  const remainingRef = useRef(ttl ?? 0);
  const startedAtRef = useRef<number | null>(null);
  const dismissedRef = useRef(false);

  const detailText = error || notice.detail || "";
  const hasDetail = Boolean(detailText);
  const paused =
    Boolean(notice.persistent) ||
    expanded ||
    collectionOpen ||
    hovered ||
    focused ||
    busy ||
    Boolean(error);

  const finishDismiss = useCallback(() => {
    if (dismissedRef.current) return;
    dismissedRef.current = true;
    onDismiss(notice.id);
  }, [onDismiss, notice.id]);

  const beginLeave = useCallback(() => {
    setLeaving(true);
  }, []);

  const toggleExpanded = useCallback(() => {
    if (leaving) return;
    setPressSeq((seq) => seq + 1);
    setExpanded((value) => !value);
  }, [leaving]);

  // Auto-dismiss after per-type TTL; pauses on hover, focus within, expanded detail, or persistent jobs.
  useEffect(() => {
    if (ttl === null || leaving || paused) return;
    const wait = Math.max(0, remainingRef.current);
    startedAtRef.current = Date.now();
    const timer = window.setTimeout(beginLeave, wait);
    return () => {
      window.clearTimeout(timer);
      if (startedAtRef.current !== null) {
        remainingRef.current = Math.max(
          0,
          remainingRef.current - (Date.now() - startedAtRef.current),
        );
        startedAtRef.current = null;
      }
    };
  }, [ttl, leaving, paused, beginLeave]);

  // Fallback ensures removal if transitionend/animationend never fires (hidden tab, missed event).
  useEffect(() => {
    if (!leaving) return;
    const fallback = window.setTimeout(finishDismiss, EXIT_FALLBACK_MS);
    return () => window.clearTimeout(fallback);
  }, [leaving, finishDismiss]);

  const short = shortLocator(notice.locator);

  return (
    <div
      className={`toast-slot${leaving ? " toast-slot--leaving" : ""}`}
      onTransitionEnd={(event) => {
        if (
          leaving &&
          event.target === event.currentTarget &&
          event.propertyName === "grid-template-rows"
        ) {
          finishDismiss();
        }
      }}
    >
      <div
        className={`toast toast--${notice.type}`}
        role="alert"
        aria-atomic="true"
        data-paused={paused || leaving ? "true" : "false"}
        data-expandable={hasDetail ? "true" : undefined}
        data-expanded={hasDetail || canFile ? (drawerOpen ? "true" : "false") : undefined}
        data-press={pressSeq === 0 ? "idle" : pressSeq % 2 === 1 ? "a" : "b"}
        style={
          ttl !== null
            ? ({ "--toast-ttl": `${ttl}ms` } as React.CSSProperties)
            : undefined
        }
        onAnimationEnd={(event) => {
          if (
            leaving &&
            event.target === event.currentTarget &&
            event.animationName === "toast-fade-out"
          ) {
            finishDismiss();
          }
        }}
        onMouseEnter={() => setHovered(true)}
        onMouseLeave={() => setHovered(false)}
        onFocus={() => setFocused(true)}
        onBlur={(event) => {
          if (!event.currentTarget.contains(event.relatedTarget))
            setFocused(false);
        }}
      >
        <div
          className="toast-top"
          onClick={hasDetail ? toggleExpanded : undefined}
        >
          <span className="toast-icon" aria-hidden="true" />
          <div className="toast-body">
            <span className="toast-headline">{notice.message}</span>
            {short && (
              <span className="toast-locator" title={notice.locator}>
                {short}
              </span>
            )}
          </div>
          <div className="toast-btns">
            {hasDetail && (
              <button
                type="button"
                className="toast-chevron"
                onClick={(event) => {
                  event.stopPropagation();
                  toggleExpanded();
                }}
                aria-expanded={expanded}
                aria-controls={drawerId}
                aria-label={expanded ? "Hide details" : "Show details"}
              >
                <ChevronDown />
              </button>
            )}
            <button
              type="button"
              className="toast-dismiss"
              aria-label="Dismiss notification"
              onClick={(event) => {
                event.stopPropagation();
                beginLeave();
              }}
            >
              <DismissCross />
            </button>
          </div>
        </div>
        <div className="extension-notification-actions">
          <button
            type="button"
            className="toast-view-btn"
            disabled={busy}
            onClick={async (event) => {
              event.stopPropagation();
              if (leaving) return;
              setBusy(true);
              try {
                const jobUid = notice.jobUid || notice.jobUids?.[0];
                await send("OPEN_ARCHIVR", jobUid ? { jobUid } : {});
              } catch (e: unknown) {
                setError(
                  e instanceof Error && e.message
                    ? e.message
                    : "Unable to open Archivr.",
                );
                setExpanded(true);
              } finally {
                setBusy(false);
              }
            }}
          >
            Open in Archivr
          </button>
          {canFile && (
            <button
              ref={collectionButton}
              type="button"
              className="toast-view-btn"
              disabled={busy}
              aria-expanded={collectionOpen}
              aria-controls={drawerId}
              onClick={() => {
                if (leaving) return;
                setPressSeq(seq => seq + 1);
                setCollectionOpen(!collectionOpen);
                if (!collectionOpen) loadCollections();
              }}
            >
              Add to Collection
            </button>
          )}
        </div>
        {collectionResult && <p className="extension-collection-result" role="status">{collectionResult}</p>}
        {(hasDetail || canFile) && (
          <div
            id={drawerId}
            className="toast-detail-wrap"
            aria-hidden={!drawerOpen}
            inert={!drawerOpen}
          >
            <div className="toast-detail-inner">
              {hasDetail && <p hidden={!expanded}
                className={
                  error || notice.type === "error"
                    ? "toast-error-detail"
                    : "toast-warning-detail"
                }
                role={error ? "alert" : undefined}
              >
                {detailText}
              </p>}
              {collectionOpen && (
                <form className="extension-collection-picker" onSubmit={addToCollection} aria-busy={busy}
                  onKeyDown={event => {
                    if (event.key === "Escape" && !busy) {
                      event.stopPropagation();
                      setCollectionOpen(false);
                      collectionButton.current?.focus();
                    }
                  }}>
                  <label htmlFor={`${drawerId}-select`}>Collection</label>
                  {collectionData ? collectionData.collections.length ? (
                    <>
                      <div className="extension-collection-controls">
                        <select ref={collectionSelect} id={`${drawerId}-select`} value={collectionUid}
                          onChange={event => setCollectionUid(event.target.value)} disabled={busy}
                          aria-describedby={`${drawerId}-hint`}>
                          <option value="" disabled>Choose a collection</option>
                          {collectionData.collections.map(item => (
                            <option key={item.collection_uid} value={item.collection_uid} disabled={item.already_added}>
                              {item.name}{item.already_added ? " · Already added" : ""}
                            </option>
                          ))}
                        </select>
                        <button className="extension-collection-add" type="submit"
                          disabled={busy || !collectionUid || selectedCollection?.already_added}>
                          {busy ? "Adding…" : "Add"}
                        </button>
                      </div>
                      <p id={`${drawerId}-hint`} className="extension-collection-hint">
                        {selectedCollection && !selectedCollection.requires_auth && (selectedCollection.default_visibility_bits & 1)
                          ? "Public collection — this capture may become visible to visitors."
                          : collectionData.entryCount > 1
                            ? `Adds ${collectionData.entryCount} captured entries using this collection’s visibility settings.`
                            : "Uses this collection’s visibility settings."}
                      </p>
                    </>
                  ) : <p className="extension-collection-hint">No collections yet. Create one in Archivr.</p>
                    : busy ? <p className="extension-collection-hint" role="status">Loading collections…</p> : null}
                  {collectionError && (
                    <div className="extension-collection-error">
                      <p role="alert">{collectionError}</p>
                      {!collectionData && <button className="toast-view-btn" type="button" disabled={busy} onClick={loadCollections}>Retry</button>}
                    </div>
                  )}
                </form>
              )}
            </div>
          </div>
        )}
      </div>
    </div>
  );
}
