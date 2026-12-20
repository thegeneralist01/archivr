import { expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { Notifications } from "../src/notifications";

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
