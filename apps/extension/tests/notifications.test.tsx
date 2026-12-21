import { expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import {
  crawlWaitingNotice,
  Notifications,
  useCaptureNotifications,
  type NoticeInput,
} from "../src/notifications";

test("renders nothing when there are no notices", () => {
  expect(
    renderToStaticMarkup(<Notifications notices={[]} onDismiss={() => {}} />),
  ).toBe("");
});

test("renders per-type TTLs, persistent info filament, short locator, and collapsible detail drawer", () => {
  const markup = renderToStaticMarkup(
    <Notifications
      notices={[
        {
          id: "job-1",
          jobUid: "job-1",
          type: "info",
          persistent: true,
          message: "Capturing… You can close this tab.",
          locator: "https://example.com/very/long/path/segment/article-slug-here?ref=ext",
        },
        {
          id: "job-2",
          jobUid: "job-2",
          type: "success",
          message: "Archived in Archivr.",
          locator: "https://example.com/short",
        },
        {
          id: "job-3",
          jobUid: "job-3",
          type: "warning",
          message: "Archived with warnings",
          locator: "https://example.com/warn",
          detail: "uBlock unavailable",
        },
        {
          id: "job-4",
          jobUid: "job-4",
          type: "error",
          message: "Capture failed",
          detail: "Connection refused",
        },
      ]}
      onDismiss={() => {}}
    />,
  );

  expect(markup).toContain('class="toast-stack extension-notifications"');
  expect(markup).toContain('role="log"');
  expect(markup).toContain('class="toast-slot"');

  // Persistent info notice omits --toast-ttl so the xenon filament stays steady and stays paused.
  expect(markup).toContain('class="toast toast--info"');
  expect(markup).toContain('data-paused="true"');
  expect(markup).toContain("example.com/…/article-slug-here?ref=ext");

  // Success keeps its 3200ms TTL; collection interaction pauses dismissal.
  expect(markup).toContain('class="toast toast--success"');
  expect(markup).toContain("--toast-ttl:3200ms");
  expect(markup).toContain('data-paused="false"');

  // Warning and error use 6000ms TTL, collapsed inert drawer, chevron, and SVG dismiss cross.
  expect(markup).toContain('class="toast toast--warning"');
  expect(markup).toContain("--toast-ttl:6000ms");
  expect(markup).toContain('class="toast-chevron"');
  expect(markup).toContain('aria-expanded="false"');
  expect(markup).toContain('aria-label="Show details"');
  expect(markup).toContain('data-expandable="true"');
  expect(markup).toContain('data-expanded="false"');
  expect(markup).toContain('data-press="idle"');
  expect(markup).toContain('class="toast-detail-wrap" aria-hidden="true" inert=""');
  expect(markup).toContain("uBlock unavailable");

  expect(markup).toContain('class="toast toast--error"');
  expect(markup).toContain("Connection refused");
  expect(markup).toContain('aria-label="Dismiss notification"');
  expect(markup).toContain(">Open in Archivr</button>");
  expect(markup).not.toContain(">×<");
});

test("a crawl waiting for review raises one dismissible notice per waiting period with an Open action", () => {
  const raised: NoticeInput[] = [];
  let feedback!: ReturnType<typeof useCaptureNotifications>;
  function Harness() {
    feedback = useCaptureNotifications((input) => raised.push(input), () => {});
    return null;
  }
  renderToStaticMarkup(<Harness />);
  feedback.onJobStarted({ id: "bg", jobUid: "job-1", locator: "https://docs.example/guide/" });
  expect(raised.at(-1)?.message).toBe("Capturing… You can close this tab.");

  // Polls repeat progress; only the first waiting poll raises a notice.
  feedback.onJobProgress("bg", { state: "crawling", pending_review: 0 });
  feedback.onJobProgress("bg", { state: "awaiting_review", pending_review: 12 });
  feedback.onJobProgress("bg", { state: "awaiting_review", pending_review: 12 });
  feedback.onJobProgress("bg", { state: "awaiting_review", pending_review: 11 });
  expect(raised).toHaveLength(2);
  expect(raised[1]).toMatchObject({
    id: "job-1",
    jobUid: "job-1",
    type: "info",
    locator: "https://docs.example/guide/",
    message: "Crawl waiting for review · 12 links",
  });

  // Approving in Archivr resumes the crawl; the slot returns to its progress notice.
  feedback.onJobProgress("bg", { state: "crawling" });
  expect(raised).toHaveLength(3);
  expect(raised[2].message).toBe("Capturing… You can close this tab.");
  // Unknown jobs are ignored.
  feedback.onJobProgress("other", { state: "awaiting_review", pending_review: 1 });
  expect(raised).toHaveLength(3);

  const markup = renderToStaticMarkup(
    <Notifications notices={[{ ...raised[1], id: "job-1" }]} onDismiss={() => {}} />,
  );
  expect(markup).toContain('class="toast toast--info"');
  expect(markup).toContain('data-paused="false"');
  expect(markup).toContain("Crawl waiting for review · 12 links");
  expect(markup).toContain('class="toast-chevron"');
  expect(markup).toContain(">Open in Archivr</button>");
  expect(markup).not.toContain("Add to Collection");
});

test("waiting notice text covers singular, unknown counts, paused crawls and non-waiting states", () => {
  expect(crawlWaitingNotice("j", { state: "awaiting_review", pending_review: 1 })?.message).toBe(
    "Crawl waiting for review · 1 link",
  );
  expect(crawlWaitingNotice("j", { state: "awaiting_review" })?.message).toBe("Crawl waiting for review");
  expect(crawlWaitingNotice("j", { state: "paused_restart", pending_review: 3 })?.message).toBe("Crawl paused");
  for (const state of ["submitted", "crawling", "cooling_down", "completed", undefined])
    expect(crawlWaitingNotice("j", { state })).toBeNull();
  expect(crawlWaitingNotice("j", null)).toBeNull();
});

test("collection action is available only for completed capture feedback", () => {
  for (const type of ["success", "warning", "error", "info"] as const) {
    const markup = renderToStaticMarkup(
      <Notifications notices={[{ id: type, jobUid: "job", type, message: type }]} onDismiss={() => {}} />,
    );
    expect(markup.includes(">Add to Collection</button>")).toBe(type === "success" || type === "warning");
  }
  expect(renderToStaticMarkup(
    <Notifications notices={[{ id: "batch", jobUids: ["a", "b"], type: "success", message: "2 archived" }]} onDismiss={() => {}} />,
  )).toContain(">Add to Collection</button>");
  expect(renderToStaticMarkup(
    <Notifications notices={[{ id: "unrelated", type: "success", message: "Saved settings" }]} onDismiss={() => {}} />,
  )).not.toContain("Add to Collection");
});
