import React, { useCallback, useEffect, useRef, useState } from "react";
import { send } from "./bridge";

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
  persistent?: boolean;
  detail?: string;
};
export type NoticeInput = Omit<Notice, "id"> & { id?: string };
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
  const jobs = useRef(new Map<string, { jobUid: string; locator: string }>());
  const settled = useRef<{ jobUid: string; locator: string } | undefined>(undefined);
  return {
    onJobStarted(job: { id: string; jobUid: string; locator: string }) {
      jobs.current.set(job.id, job);
      notify({
        id: job.jobUid,
        jobUid: job.jobUid,
        locator: job.locator,
        message: "Capturing… You can close this tab.",
        type: "info",
        persistent: true,
      });
    },
    onJobSettled(id: string) {
      const job = jobs.current.get(id);
      if (!job) return;
      settled.current = job;
      jobs.current.delete(id);
      dismiss(job.jobUid);
    },
    onToast(
      message: string | null,
      locator: string | null,
      type?: string,
      headline?: string,
    ) {
      const job =
        locator && settled.current?.locator === locator
          ? settled.current
          : undefined;
      const kind = type === "success" || type === "warning" ? type : "error";
      notify({
        id: job?.jobUid,
        jobUid: job?.jobUid,
        locator: locator || undefined,
        type: kind,
        message:
          headline ||
          (kind === "success"
            ? "Archived in Archivr."
            : kind === "warning"
              ? "Archived with warnings"
              : "Capture failed"),
        detail: message || undefined,
      });
      settled.current = undefined;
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

  const remainingRef = useRef(ttl ?? 0);
  const startedAtRef = useRef<number | null>(null);
  const dismissedRef = useRef(false);

  const detailText = error || notice.detail || "";
  const hasDetail = Boolean(detailText);
  const paused =
    Boolean(notice.persistent) ||
    expanded ||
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
        data-expanded={hasDetail ? (expanded ? "true" : "false") : undefined}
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
                await send(
                  "OPEN_ARCHIVR",
                  notice.jobUid ? { jobUid: notice.jobUid } : {},
                );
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
        </div>
        {hasDetail && (
          <div
            className="toast-detail-wrap"
            aria-hidden={!expanded}
            inert={!expanded}
          >
            <div className="toast-detail-inner">
              <p
                className={
                  error || notice.type === "error"
                    ? "toast-error-detail"
                    : "toast-warning-detail"
                }
                role={error ? "alert" : undefined}
              >
                {detailText}
              </p>
            </div>
          </div>
        )}
      </div>
    </div>
  );
}
