import { test, expect } from "bun:test";
import {
  normalizeOrigin,
  routeTarget,
  selectionItem,
  authorizeMessage,
  updateJob,
  isPending,
} from "../src/core";
test("normalizes explicit origins and bare host ports without guessing https", () => {
  expect(normalizeOrigin("example.com")).toBe("http://example.com");
  expect(normalizeOrigin("localhost:8080")).toBe("http://localhost:8080");
  expect(normalizeOrigin("example.com:443")).toBe("https://example.com");
  expect(normalizeOrigin("https://EXAMPLE.com/")).toBe("https://example.com");
  for (const input of [
    "https://u:p@host",
    "https://host/path",
    "https://host/?x=1",
    "file:///tmp",
    "https://host/#x",
    "https://host/../api",
  ])
    expect(() => normalizeOrigin(input)).toThrow();
});
test("clicked videos override playlist page and strip video lists", () => {
  expect(
    routeTarget(
      "https://youtube.com/playlist?list=PL123",
      "https://youtu.be/abcdefghi12?t=30",
    ),
  ).toEqual({
    kind: "url",
    locator: "https://www.youtube.com/watch?v=abcdefghi12",
  });
  expect(
    routeTarget("https://youtube.com/watch?v=abcdefghi12&list=PL1"),
  ).toEqual({
    kind: "url",
    locator: "https://www.youtube.com/watch?v=abcdefghi12",
  });
  expect(routeTarget("https://youtube.com/shorts/abcdefghi12")).toEqual({
    kind: "url",
    locator: "https://www.youtube.com/watch?v=abcdefghi12",
  });
  expect(routeTarget("https://youtube.com/@handle/videos")).toEqual({
    kind: "container",
    locator: "https://www.youtube.com/@handle",
  });
  expect(
    routeTarget(
      "https://youtube.com/watch?v=abcdefghi12",
      "https://youtube.com/playlist?list=PL1",
    ),
  ).toEqual({
    kind: "container",
    locator: "https://www.youtube.com/playlist?list=PL1",
  });
  expect(() => routeTarget("chrome://extensions")).toThrow();
});
test("X shorthands reach the normal URL capture route", () => {
  for (const shorthand of [
    "x:tweet:2107253221244715130",
    "x:thread:2107253221244715130",
    "x:trace:2107253221244715130",
    "x:media:2107253221244715130",
  ]) {
    expect(routeTarget("https://x.com/home", shorthand)).toEqual({
      kind: "url",
      locator: shorthand,
    });
  }
  expect(() => routeTarget("https://x.com/home", "x:media:not-an-id")).toThrow();
  expect(() => routeTarget("https://x.com/home", "x:trace:not-an-id")).toThrow();
});
test("selected plain text preserves body and uses first nonempty line title", () => {
  expect(selectionItem("\n  Hello   world\nsecond")).toEqual({
    kind: "text",
    title: "Hello world",
    body: "\n  Hello   world\nsecond",
    mime: "text/plain",
  });
  expect(selectionItem("x".repeat(200)).title.length).toBe(80);
});
test("content scripts cannot obtain settings, pair, or submit arbitrary requests", () => {
  const content = {
    id: "id",
    url: "https://example.com/",
    tab: { id: 1 },
    frameId: 0,
  };
  const trusted = { id: "id", url: "chrome-extension://id/app.html" };
  expect(authorizeMessage({ type: "STATUS" }, content, "id")).toBe(false);
  expect(
    authorizeMessage(
      { type: "PAIR_START", origin: "http://localhost:8080" },
      content,
      "id",
    ),
  ).toBe(false);
  expect(
    authorizeMessage(
      { type: "API", method: "getCaptureOptions", args: [] },
      content,
      "id",
    ),
  ).toBe(true);
  expect(
    authorizeMessage(
      { type: "API", method: "fetch", args: ["https://evil"] },
      trusted,
      "id",
    ),
  ).toBe(false);
  expect(authorizeMessage({ type: "STATUS" }, trusted, "id")).toBe(true);
  expect(
    authorizeMessage(
      {
        type: "API",
        method: "submitCapture",
        args: ["wrong", "https://x.com"],
      },
      { ...content, id: "other" },
      "id",
    ),
  ).toBe(false);
});
test("capture collection messages authorize bounded jobs only from trusted or top-frame content senders", () => {
  const content = { id: "id", url: "https://example.com/", tab: { id: 1 }, frameId: 0 };
  const trusted = { id: "id", url: "chrome-extension://id/app.html?capture=draft" };
  for (const type of ["GET_CAPTURE_COLLECTIONS", "ADD_CAPTURE_TO_COLLECTION"]) {
    const message = { type, jobUids: ["job"], collectionUid: "collection" };
    expect(authorizeMessage(message, content, "id")).toBe(true);
    expect(authorizeMessage(message, trusted, "id")).toBe(true);
    for (const sender of [
      { ...content, id: "foreign" },
      { ...content, frameId: 1 },
      { ...content, tab: undefined },
      { ...content, url: "file:///private" },
      { ...trusted, url: "chrome-extension://id/unknown.html" },
    ]) expect(authorizeMessage(message, sender, "id")).toBe(false);
    for (const jobUids of [undefined, [], [" "], [12], ["x".repeat(101)], Array(101).fill("job"), "job"])
      expect(authorizeMessage({ ...message, jobUids }, content, "id")).toBe(false);
  }
  for (const collectionUid of [undefined, "", " ", 12, "x".repeat(101)])
    expect(authorizeMessage({ type: "ADD_CAPTURE_TO_COLLECTION", jobUids: ["job"], collectionUid }, content, "id")).toBe(false);
  expect(authorizeMessage({ type: "GET_CAPTURE_COLLECTIONS", jobUid: "job" }, content, "id")).toBe(false);
});
test("job updates retain origin archive and terminal jobs stop polling", () => {
  const job = {
    job_uid: "job",
    origin: "http://localhost:8080",
    archiveId: "a",
    status: "pending",
    createdAt: 1,
  };
  const done = updateJob(job, {
    status: "completed",
    entry_uid: "e",
    origin: "https://evil",
    archiveId: "wrong",
  });
  expect(done.origin).toBe(job.origin);
  expect(done.archiveId).toBe("a");
  expect(isPending(done)).toBe(false);
  expect(isPending(job)).toBe(true);
});
import { validateLocator, validateText, menuTarget } from "../src/core";
test("manual capture permits Archivr public shorthands but blocks filesystem locators", () => {
  for (const value of [
    "yt:abcdefghi12",
    "x:user/status/123",
    "tweet:123",
    "https://example.com",
  ])
    expect(validateLocator(value)).toBe(value);
  for (const value of [
    "file:///tmp/private",
    "/tmp/private",
    "javascript:alert(1)",
    "data:text/plain,secret",
    "https://u:p@host",
    "yt:",
  ])
    expect(() => validateLocator(value)).toThrow();
});
test("text limits count UTF8 bytes, not JavaScript string length", () => {
  expect(validateText("a".repeat(2 * 1024 * 1024))).toBe(true);
  expect(() => validateText("é".repeat(1024 * 1024 + 1))).toThrow();
});
test("context target wins over page identity and stale targets are ignored", () => {
  const page = "https://www.youtube.com/@someone";
  expect(
    menuTarget(
      page,
      undefined,
      { url: "https://youtu.be/abcdefghi12", at: 900 },
      1000,
      true,
    ).kind,
  ).toBe("url");
  expect(
    menuTarget(
      page,
      undefined,
      { url: "https://youtu.be/abcdefghi12", at: 0 },
      200000,
      true,
    ).kind,
  ).toBe("container");
  expect(
    menuTarget(
      page,
      "https://www.youtube.com/playlist?list=PL1",
      { url: "https://youtu.be/abcdefghi12", at: 900 },
      1000,
      true,
    ).kind,
  ).toBe("container");
});
import { jobArchive } from "../src/core";
test("completed jobs open their saved archive and cannot cross the server or sender boundary", () => {
  const job = {
    job_uid: "old",
    origin: "http://server:8080",
    archiveId: "old-archive",
    status: "completed",
    createdAt: 1,
    tabId: 12,
  };
  expect(jobArchive([job], "old", "http://server:8080")).toBe("old-archive");
  expect(jobArchive([job], "old", "http://server:8080", 12)).toBe(
    "old-archive",
  );
  expect(() => jobArchive([job], "old", "https://evil")).toThrow();
  expect(() => jobArchive([job], "old", "http://server:8080", 13)).toThrow();
});
import {
  archivrUrl,
  crawlProgress,
  isWaiting,
  jobPollMinutes,
  ownedJob,
} from "../src/core";
const crawlJob = (crawl: Record<string, unknown>, status = "running") => ({
  status,
  notes_json: JSON.stringify({ crawl }),
});
test("job updates track crawl review state from notes or the job detail view", () => {
  const job = {
    job_uid: "crawl",
    origin: "http://server:8080",
    archiveId: "a",
    status: "running",
    createdAt: 1,
  };
  const waiting = updateJob(job, crawlJob({ state: "awaiting_review", pending_review: 12 }));
  expect(waiting).toMatchObject({ crawl: true, crawlState: "awaiting_review", pendingReview: 12 });
  expect(isPending(waiting)).toBe(true);
  expect(isWaiting(waiting)).toBe(true);
  expect(isWaiting(updateJob(job, crawlJob({ state: "paused_restart" })))).toBe(true);
  // The detail view wins over the coarser notes summary.
  expect(crawlProgress({
    ...crawlJob({ state: "crawling", pending_review: 1 }),
    crawl: { state: "awaiting_review", counts: { pending_review: 40 } },
  })).toEqual({ state: "awaiting_review", pendingReview: 40 });
  const resumed = updateJob({ ...waiting, reviewNotified: true }, crawlJob({ state: "crawling", pending_review: 0 }));
  expect(isWaiting(resumed)).toBe(false);
  expect(resumed.reviewNotified).toBe(true);
  // A finished crawl is no longer waiting even if its last notes said so.
  expect(isWaiting(updateJob(job, crawlJob({ state: "awaiting_review" }, "completed")))).toBe(false);
  // Non-crawl and malformed notes leave the job a plain capture.
  for (const response of [{ status: "running" }, { status: "running", notes_json: "{" }, { status: "running", notes_json: "{\"ublock_skipped\":true}" }]) {
    const plain = updateJob(job, response);
    expect(plain.crawl).toBeUndefined();
    expect(isWaiting(plain)).toBe(false);
  }
  expect(crawlProgress(crawlJob({ state: 7, pending_review: -1 }))).toEqual({ state: undefined, pendingReview: undefined });
});
test("background polling slows down only while every pending job waits for review", () => {
  const base = { origin: "o", archiveId: "a", createdAt: 1 };
  const waiting = { ...base, job_uid: "w", status: "running", crawl: true, crawlState: "awaiting_review" };
  const crawling = { ...base, job_uid: "c", status: "running", crawl: true, crawlState: "crawling" };
  const done = { ...base, job_uid: "d", status: "completed", crawlState: "awaiting_review" };
  expect(jobPollMinutes([])).toBeNull();
  expect(jobPollMinutes([done])).toBeNull();
  expect(jobPollMinutes([waiting, done])).toBe(2);
  expect(jobPollMinutes([waiting, crawling])).toBe(0.5);
  expect(jobPollMinutes([{ ...base, job_uid: "p", status: "pending" }])).toBe(0.5);
});
test("Open in Archivr deep-links crawl jobs only inside their own known archive", () => {
  const archives = [{ id: "a" }, { id: "b" }];
  expect(archivrUrl("http://server:8080", archives, "a", { archiveId: "b", jobUid: "job/1" })).toBe(
    "http://server:8080/?archive=b&job=job%2F1",
  );
  expect(archivrUrl("http://server:8080", archives, "a", { archiveId: "b" })).toBe(
    "http://server:8080/?archive=b",
  );
  // A removed archive falls back to the default archive without carrying the job over.
  expect(archivrUrl("http://server:8080", archives, "a", { archiveId: "gone", jobUid: "job" })).toBe(
    "http://server:8080/?archive=a",
  );
  expect(archivrUrl("http://server:8080", archives, "a", { locator: "https://x.test/p?q=1" })).toBe(
    "http://server:8080/?archive=a&capture=https%3A%2F%2Fx.test%2Fp%3Fq%3D1",
  );
  const job = { job_uid: "crawl", origin: "http://server:8080", archiveId: "b", status: "running", createdAt: 1, tabId: 4, crawl: true };
  expect(ownedJob([job], "crawl", "http://server:8080", 4)).toBe(job);
  expect(() => ownedJob([job], "crawl", "http://server:8080", 5)).toThrow();
  expect(() => ownedJob([job], "crawl", "https://evil")).toThrow();
});
import { recoverPairing } from "../src/core";
test("worker initialization recovers an interrupted mint before returning status", () => {
  expect(
    recoverPairing({ state: "minting", origin: "http://server" }).state,
  ).toBe("ambiguous");
  expect(
    recoverPairing({ state: "waiting", origin: "http://server" }).state,
  ).toBe("waiting");
});
import {
  isSocialHost,
  sessionAppliesTo,
  storageAppliesTo,
  validateBrowserSession,
  captureRequestOptions,
  cookieRows,
} from "../src/core";

test("isSocialHost matches exact entries and subdomains", () => {
  expect(isSocialHost("www.reddit.com")).toBe(true);
  expect(isSocialHost("reddit.com")).toBe(true);
  expect(isSocialHost("x.com")).toBe(true);
  expect(isSocialHost("old.reddit.com")).toBe(true);
  expect(isSocialHost("example.com")).toBe(false);
  expect(isSocialHost("notreddit.com")).toBe(false);
});

test("sessionAppliesTo mirrors server applicability rules", () => {
  // Same hostname
  expect(sessionAppliesTo("https://www.example.com/a", "https://www.example.com/b")).toBe(true);
  // Different subdomain
  expect(sessionAppliesTo("https://www.example.com/a", "https://example.com/b")).toBe(false);
  // X family with tweet shorthand
  expect(sessionAppliesTo("https://twitter.com/home", "tweet:tweet:123456789012345678")).toBe(true);
  expect(sessionAppliesTo("https://x.com/home", "x:123456789012345678")).toBe(true);
  expect(sessionAppliesTo("https://x.com/home", "x:trace:123456789012345678")).toBe(true);
  // Non-X session with tweet shorthand
  expect(sessionAppliesTo("https://example.com/", "tweet:123456789012345678")).toBe(false);
  // x:media: requires exactly x.com
  expect(sessionAppliesTo("https://twitter.com/home", "x:media:123456789012345678")).toBe(false);
  expect(sessionAppliesTo("https://x.com/home", "x:media:123456789012345678")).toBe(true);
  // Unknown shorthand
  expect(sessionAppliesTo("https://example.com/", "yt:dQw4w9WgXcQ")).toBe(false);
  // YouTube URL
  expect(sessionAppliesTo("https://www.youtube.com/watch", "https://www.youtube.com/watch")).toBe(true);
});

test("storageAppliesTo requires the exact page origin", () => {
  expect(storageAppliesTo("https://example.com:8443/a", "https://example.com:8443/b")).toBe(true);
  expect(storageAppliesTo("https://example.com:8443/a", "https://example.com/b")).toBe(false);
  expect(storageAppliesTo("https://example.com:8443/a", "http://example.com:8443/b")).toBe(false);
  expect(storageAppliesTo("https://x.com/a", "x:tweet:123456789012345678")).toBe(false);
});

test("captureRequestOptions forwards only supported capture options", () => {
  const perItemQuality = { "video-id": "720" };
  expect(captureRequestOptions({
    ublock_enabled: true,
    reader_mode: false,
    cookie_ext_enabled: true,
    modal_closer_enabled: false,
    via_freedium: true,
    download_subtitles: false,
    sync: true,
    per_item_quality: perItemQuality,
    crawl: true,
    crawl_max_depth: 3,
    crawl_max_pages: 100,
    crawl_scope: "prefix",
    crawl_respect_robots: false,
    crawl_include_files: true,
    crawl_max_file_mib: 0,
    crawl_external_mode: "prompt",
    crawl_max_pages_per_external_host: 30,
    crawl_classify_external: true,
    browser_session: { cookies: { session: "private" } },
    locator: "https://untrusted.example",
    unknown: true,
  })).toEqual({
    ublock_enabled: true,
    reader_mode: false,
    cookie_ext_enabled: true,
    modal_closer_enabled: false,
    via_freedium: true,
    download_subtitles: false,
    sync: true,
    per_item_quality: perItemQuality,
    crawl: true,
    crawl_max_depth: 3,
    crawl_max_pages: 100,
    crawl_scope: "prefix",
    crawl_respect_robots: false,
    crawl_include_files: true,
    crawl_max_file_mib: 0,
    crawl_external_mode: "prompt",
    crawl_max_pages_per_external_host: 30,
    crawl_classify_external: true,
  });
});

test("captureRequestOptions forwards a typed note and omits blank or invalid notes", () => {
  expect(captureRequestOptions({ note: "  Save this section\nfor later.  " })).toEqual({
    note: "Save this section\nfor later.",
  });
  for (const note of ["", " \n\t ", null, 123, {}]) {
    expect(captureRequestOptions({ note })).toEqual({});
  }
});

test("captureRequestOptions drops wrong types and out-of-range numbers", () => {
  expect(captureRequestOptions({
    ublock_enabled: 1,
    reader_mode: "false",
    cookie_ext_enabled: null,
    modal_closer_enabled: [],
    via_freedium: {},
    download_subtitles: undefined,
    sync: "true",
    per_item_quality: "720",
    crawl: 1,
    crawl_max_depth: "3",
    crawl_max_pages: 1.5,
    crawl_scope: "section",
    crawl_respect_robots: "false",
    crawl_include_files: null,
    crawl_max_file_mib: -1,
    crawl_external_mode: "ask",
    crawl_max_pages_per_external_host: "30",
    crawl_classify_external: "true",
  })).toEqual({});
  for (const value of [-1, 1001, 2.5, NaN, Infinity, null, true]) {
    expect(captureRequestOptions({ crawl_max_pages_per_external_host: value })).toEqual({});
  }
  for (const value of ["Prompt", "preapprove-all", "", 1, null, ["prompt"]]) {
    expect(captureRequestOptions({ crawl_external_mode: value })).toEqual({});
  }
  for (const value of [-1, 1048577, NaN, Infinity, null, true]) {
    expect(captureRequestOptions({
      crawl_max_depth: value,
      crawl_max_pages: value,
      crawl_max_file_mib: value,
    })).toEqual({});
  }
  for (const value of [undefined, null, false, "options", 3]) {
    expect(captureRequestOptions(value)).toEqual({});
  }
});

test("captureRequestOptions preserves existing quality rules and crawl boundaries", () => {
  const qualities: string[] = [];
  expect(captureRequestOptions({
    per_item_quality: qualities,
    crawl: false,
    crawl_max_depth: 0,
    crawl_max_pages: 1048576,
    crawl_max_file_mib: 1048576,
    crawl_scope: "host",
  })).toEqual({
    per_item_quality: qualities,
    crawl: false,
    crawl_max_depth: 0,
    crawl_max_pages: 1048576,
    crawl_max_file_mib: 1048576,
    crawl_scope: "host",
  });
  expect(captureRequestOptions({ per_item_quality: null })).toEqual({});
});

test("captureRequestOptions forwards external crawl boundaries and every mode", () => {
  for (const mode of ["off", "prompt", "preapprove_all"]) {
    expect(captureRequestOptions({ crawl_external_mode: mode })).toEqual({ crawl_external_mode: mode });
  }
  expect(captureRequestOptions({
    crawl_max_pages_per_external_host: 0,
    crawl_classify_external: false,
  })).toEqual({ crawl_max_pages_per_external_host: 0, crawl_classify_external: false });
  expect(captureRequestOptions({ crawl_max_pages_per_external_host: 1000 })).toEqual({
    crawl_max_pages_per_external_host: 1000,
  });
});

test("validateBrowserSession rejects cross-origin url", () => {
  expect(() =>
    validateBrowserSession(
      { url: "https://other.com/", cookies: {}, local_storage: {} },
      "https://example.com/a",
      "https://example.com/page",
    )
  ).toThrow("Browser data does not match this page.");
});

test("validateBrowserSession rejects localStorage for a different port while allowing cookies", () => {
  const session = { url: "https://example.com/a", cookies: { session: "abc" }, local_storage: { pref: "dark" } };
  expect(() => validateBrowserSession(session, "https://example.com:8443/b", "https://example.com/a"))
    .toThrow("same origin");
  expect(validateBrowserSession({ ...session, local_storage: {} }, "https://example.com:8443/b", "https://example.com/a").cookies.session)
    .toBe("abc");
});

test("validateBrowserSession rejects non-object value", () => {
  expect(() =>
    validateBrowserSession("not-an-object", "https://example.com/a", "https://example.com/page")
  ).toThrow("Invalid browser data.");
});

test("validateBrowserSession rejects 301 cookies", () => {
  const cookies: Record<string, string> = {};
  for (let i = 0; i < 301; i++) cookies[`k${i}`] = "v";
  expect(() =>
    validateBrowserSession(
      { url: "https://example.com/", cookies, local_storage: {} },
      "https://example.com/a",
      "https://example.com/page",
    )
  ).toThrow("Browser data is too large.");
});

test("validateBrowserSession returns only copied string props", () => {
  const result = validateBrowserSession(
    {
      url: "https://example.com/page",
      cookies: { session: "abc" },
      local_storage: { pref: "dark" },
      extra_field: "ignored",
    },
    "https://example.com/a",
    "https://example.com/page",
  );
  expect(result.url).toBe("https://example.com/page");
  expect(result.cookies).toEqual({ session: "abc" });
  expect(result.local_storage).toEqual({ pref: "dark" });
  expect(Object.keys(result)).not.toContain("extra_field");
});

test("validateBrowserSession keeps own __proto__ storage and cookie keys", () => {
  const result = validateBrowserSession(
    JSON.parse('{"url":"https://example.com/page","cookies":{"__proto__":"cookie"},"local_storage":{"__proto__":"stored"}}'),
    "https://example.com/a",
    "https://example.com/page",
  );
  expect(Object.keys(result.cookies)).toEqual(["__proto__"]);
  expect(Object.keys(result.local_storage)).toEqual(["__proto__"]);
  expect(result.cookies["__proto__"]).toBe("cookie");
  expect(result.local_storage["__proto__"]).toBe("stored");
});

test("cookieRows deduplicates by name keeping first occurrence", () => {
  const list = [
    { name: "session", value: "abc", domain: "example.com", path: "/secure", httpOnly: true, secure: true },
    { name: "session", value: "xyz", domain: "example.com", path: "/", httpOnly: false, secure: false },
    { name: "theme", value: "dark", domain: "example.com", path: "/", httpOnly: false, secure: false },
  ];
  const rows = cookieRows(list);
  expect(rows).toHaveLength(2);
  expect(rows[0].name).toBe("session");
  expect(rows[0].value).toBe("abc"); // first occurrence wins
  expect(rows[1].name).toBe("theme");
});

test("authorizeMessage allows BROWSER_SESSION from content top-frame sender", () => {
  const content = { id: "ext", tab: { id: 1 }, frameId: 0, url: "https://example.com/" };
  expect(authorizeMessage({ type: "BROWSER_SESSION" }, content, "ext")).toBe(true);
  // trusted sender (extension page) should NOT be allowed
  const trusted = { id: "ext", url: "chrome-extension://ext/app.html", tab: { id: 1 }, frameId: 0 };
  expect(authorizeMessage({ type: "BROWSER_SESSION" }, trusted, "ext")).toBe(false);
  // sub-frame should NOT be allowed
  const subframe = { id: "ext", tab: { id: 1 }, frameId: 1, url: "https://example.com/" };
  expect(authorizeMessage({ type: "BROWSER_SESSION" }, subframe, "ext")).toBe(false);
});
