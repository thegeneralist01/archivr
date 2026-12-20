export function normalizeOrigin(input: string): string {
  const raw = input.trim();
  if (
    !/^https?:\/\//i.test(raw) &&
    !/^(?:\[[\da-f:]+\]|[a-z\d.-]+)(?::\d+)?\/?$/i.test(raw)
  )
    throw new Error("Enter an http(s) origin or server hostname.");
  const explicit = /^https?:\/\//i.test(raw);
  const value = explicit
    ? raw
    : `${/:443\/?$/.test(raw) ? "https" : "http"}://${raw}`;
  // Reject dot-path normalization too: the entered value must already be a root origin.
  if (!/^https?:\/\/[^/?#]+\/?$/i.test(value))
    throw new Error(
      "Use only the server origin, without a path, query, or fragment.",
    );
  const url = new URL(value);
  if (
    !["http:", "https:"].includes(url.protocol) ||
    url.username ||
    url.password ||
    !url.hostname ||
    url.pathname !== "/" ||
    url.search ||
    url.hash
  )
    throw new Error("Invalid server origin.");
  return url.origin;
}
export function routeTarget(
  page: string,
  clicked?: string,
): { kind: "url" | "container"; locator: string } {
  const shorthand = clicked || page;
  if (/^x:(?:tweet|thread|trace|media):\d+$/i.test(shorthand))
    return { kind: "url", locator: shorthand };
  const url = new URL(clicked || page);
  if (
    !["http:", "https:"].includes(url.protocol) ||
    url.username ||
    url.password
  )
    throw new Error(
      "Chrome cannot capture this page. Open a normal HTTP or HTTPS page, or paste a URL in Archivr.",
    );
  const host = url.hostname.toLowerCase().replace(/^www\./, "");
  if (
    ["youtube.com", "m.youtube.com", "music.youtube.com", "youtu.be"].includes(
      host,
    )
  ) {
    const video =
      host === "youtu.be"
        ? url.pathname.split("/")[1]
        : url.pathname === "/watch"
          ? url.searchParams.get("v")
          : /^\/(shorts|live|embed)\//.test(url.pathname)
            ? url.pathname.split("/")[2]
            : null;
    if (video && /^[a-zA-Z0-9_-]{11}$/.test(video))
      return {
        kind: "url",
        locator: `https://www.youtube.com/watch?v=${video}`,
      };
    const list = url.searchParams.get("list");
    if (url.pathname === "/playlist" && list)
      return {
        kind: "container",
        locator: `https://www.youtube.com/playlist?list=${encodeURIComponent(list)}`,
      };
    const channel = url.pathname.match(
      /^\/(?:@[^/]+|(?:channel|c|user)\/[^/]+)/,
    )?.[0];
    if (channel)
      return {
        kind: "container",
        locator: `https://www.youtube.com${channel}`,
      };
  }
  return { kind: "url", locator: url.href };
}
export function selectionItem(body: string) {
  return {
    kind: "text" as const,
    title: (body.split(/\r?\n/).find((line) => line.trim()) || "Selected text")
      .trim()
      .replace(/\s+/g, " ")
      .slice(0, 80),
    body,
    mime: "text/plain",
  };
}
export const API_METHODS = [
  "submitCapture",
  "submitTextCapture",
  "pollCaptureJob",
  "probeCapture",
  "probePlaylist",
  "getCaptureOptions",
  "generateTextTitle",
  "deleteUpload",
] as const;
export function authorizeMessage(
  message: any,
  sender: any,
  extensionId: string,
) {
  if (
    sender.id !== extensionId ||
    !message ||
    typeof message !== "object" ||
    typeof message.type !== "string"
  )
    return false;
  const trusted =
    typeof sender.url === "string" &&
    ["app.html", "popup.html"].some(
      (path) =>
        sender.url.split("?")[0] ===
        `chrome-extension://${extensionId}/${path}`,
    );
  const content =
    sender.tab?.id != null &&
    sender.frameId === 0 &&
    /^https?:\/\//.test(sender.url || "");
  if (["GET_CAPTURE_COLLECTIONS", "ADD_CAPTURE_TO_COLLECTION"].includes(message.type)) {
    const validUid = (value: unknown) =>
      typeof value === "string" && value.trim().length > 0 && value.length <= 100;
    return (
      (trusted || content) &&
      Array.isArray(message.jobUids) &&
      message.jobUids.length > 0 &&
      message.jobUids.length <= 100 &&
      message.jobUids.every(validUid) &&
      (message.type !== "ADD_CAPTURE_TO_COLLECTION" || validUid(message.collectionUid))
    );
  }
  if (message.type === "API")
    return (
      (trusted || content) &&
      API_METHODS.includes(message.method) &&
      Array.isArray(message.args)
    );
  if (message.type === "OPEN_TARGET")
    return (
      content && typeof message.url === "string" && message.url.length <= 10000
    );
  if (message.type === "CONTEXT_TARGET")
    return (
      content &&
      (message.url === undefined ||
        (typeof message.url === "string" && message.url.length <= 10000))
    );
  if (["CAPTURE_CONTEXT", "OPEN_ARCHIVR", "BROWSER_SESSION", "OPEN_SETTINGS"].includes(message.type) && content)
    return true;
  return (
    trusted &&
    [
      "STATUS",
      "PAIR_START",
      "PAIR_CHECK",
      "SELECT_ARCHIVE",
      "DISCONNECT",
      "FORGET_CONNECTION",
      "CURRENT_TARGET",
      "CAPTURE_PAGE",
      "OPEN_ARCHIVR",
      "OPEN_SETTINGS",
      "GET_DRAFT",
    ].includes(message.type)
  );
}
export type Job = {
  job_uid: string;
  origin: string;
  archiveId: string;
  status: string;
  createdAt: number;
  tabId?: number;
  entry_uid?: string;
  error?: string;
  /** Set once a server response shows this job is a crawl. */
  crawl?: boolean;
  crawlState?: string;
  pendingReview?: number;
  /** The single "waiting for review" notice for this job has been sent. */
  reviewNotified?: boolean;
  [key: string]: unknown;
};
/** Crawl states in which a running crawl idles until the user acts in Archivr. */
export const WAITING_CRAWL_STATES = ["awaiting_review", "paused_restart"] as const;
export function isWaitingCrawlState(state: unknown) {
  return (WAITING_CRAWL_STATES as readonly unknown[]).includes(state);
}
function record(value: unknown): Record<string, unknown> | undefined {
  return value && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : undefined;
}
/**
 * Crawl progress from a capture-job response: the job detail's `crawl` view
 * when present, otherwise `notes_json.crawl` (a JSON string on the wire).
 */
export function crawlProgress(
  response: unknown,
): { state?: string; pendingReview?: number } | null {
  const body = record(response);
  let notes: Record<string, unknown> | undefined;
  if (typeof body?.notes_json === "string") {
    try {
      notes = record(record(JSON.parse(body.notes_json))?.crawl);
    } catch {}
  }
  const view = record(body?.crawl);
  if (!view && !notes) return null;
  const state = typeof view?.state === "string" ? view.state : notes?.state;
  const pending = record(view?.counts)?.pending_review ?? notes?.pending_review;
  return {
    state: typeof state === "string" ? state : undefined,
    pendingReview:
      typeof pending === "number" && Number.isInteger(pending) && pending >= 0
        ? pending
        : undefined,
  };
}
export function updateJob(job: Job, response: any): Job {
  const crawl = crawlProgress(response);
  return {
    ...job,
    status: typeof response.status === "string" ? response.status : job.status,
    entry_uid: response.entry_uid || job.entry_uid,
    error: response.error_text || response.error || undefined,
    ...(crawl
      ? { crawl: true, crawlState: crawl.state, pendingReview: crawl.pendingReview }
      : {}),
    updatedAt: Date.now(),
  };
}
export function isPending(job: Job) {
  return ["pending", "running"].includes(job.status);
}
/** A running crawl parked until the user reviews links or resumes it in Archivr. */
export function isWaiting(job: Job) {
  return isPending(job) && isWaitingCrawlState(job.crawlState);
}
/**
 * Background polling period in minutes: 0.5 while any job is actively
 * running, 2 while every pending job is a crawl waiting for the user, and
 * null (stop polling) when nothing is pending.
 */
export function jobPollMinutes(jobs: Job[]): number | null {
  const pending = jobs.filter(isPending);
  if (!pending.length) return null;
  return pending.every(isWaiting) ? 2 : 0.5;
}
/** Archivr web URL for an archive, optionally prefilling a capture or opening a crawl job. */
export function archivrUrl(
  origin: string,
  archives: { id: string }[],
  defaultArchiveId: string,
  target: { archiveId?: string; locator?: string; jobUid?: string } = {},
) {
  const url = new URL("/", origin);
  const known =
    target.archiveId !== undefined &&
    archives.some((archive) => archive.id === target.archiveId);
  url.searchParams.set("archive", known ? target.archiveId! : defaultArchiveId);
  if (target.locator) url.searchParams.set("capture", target.locator);
  // A job UID belongs to its own archive; never attach it to a fallback archive.
  if (known && target.jobUid) url.searchParams.set("job", target.jobUid);
  return url.href;
}
export function validateLocator(locator: unknown): string {
  if (typeof locator !== "string" || !locator.trim() || locator.length > 10000)
    throw new Error("Enter a valid capture URL or Archivr source shorthand.");
  const value = locator.trim();
  if (
    /^(?:yt|youtube|ytm|x|tweet|twitter|instagram|ig|facebook|fb|tiktok|reddit|spotify|snapchat):\S+$/i.test(
      value,
    )
  )
    return value;
  routeTarget(value);
  return value;
}
export function validateText(body: unknown) {
  if (
    typeof body !== "string" ||
    new TextEncoder().encode(body).length > 2 * 1024 * 1024
  )
    throw new Error("Text must be at most 2 MiB.");
  return true;
}
export function menuTarget(
  page: string,
  link?: string,
  context?: { url?: string; at: number },
  now = Date.now(),
  useContext = false,
) {
  return routeTarget(
    page,
    link ||
      (useContext && context && now - context.at < 120000
        ? context.url
        : undefined),
  );
}
/** The recorded job for this server (and sender tab, for content senders). */
export function ownedJob(
  jobs: Job[],
  jobUid: string,
  origin: string,
  tabId?: number,
) {
  const job = jobs.find(
    (job) =>
      job.job_uid === jobUid &&
      job.origin === origin &&
      (tabId === undefined || job.tabId === tabId),
  );
  if (!job)
    throw new Error("This capture is not available for the connected server.");
  return job;
}
export function jobArchive(
  jobs: Job[],
  jobUid: string,
  origin: string,
  tabId?: number,
) {
  return ownedJob(jobs, jobUid, origin, tabId).archiveId;
}
export function recoverPairing<T extends { state: string; error?: string }>(
  pairing: T,
): T {
  return pairing.state === "minting"
    ? {
        ...pairing,
        state: "ambiguous",
        error:
          "Token creation was interrupted. Check API tokens in Archivr before resetting pairing.",
      }
    : pairing;
}
// ── Browser session helpers ────────────────────────────────────────────────

// Hosts where both "Use my cookies" and "Include localStorage" default to off.
// Matched exactly or as a subdomain (e.g. "www.reddit.com" → matches "reddit.com").
const SOCIAL_HOSTS = [
  "x.com", "twitter.com", "instagram.com", "facebook.com", "fb.watch",
  "threads.net", "threads.com", "tiktok.com", "reddit.com", "redd.it",
  "snapchat.com", "youtube.com", "youtu.be", "linkedin.com", "bsky.app",
  "pinterest.com", "tumblr.com", "discord.com", "vk.com", "weibo.com",
] as const;

/** True when `hostname` is in the social list or is a subdomain of one. */
export function isSocialHost(hostname: string): boolean {
  const h = hostname.toLowerCase();
  for (const entry of SOCIAL_HOSTS) {
    if (h === entry || h.endsWith("." + entry)) return true;
  }
  return false;
}

/**
 * Client-side mirror of the server's `BrowserSession::applies_to`.
 * Must never be more permissive than the server rule.
 */
export function sessionAppliesTo(pageUrl: string, locator: string): boolean {
  try {
    const pageHost = new URL(pageUrl).hostname.toLowerCase();
    // x:media:ID — page must be exactly x.com
    if (/^(?:x|twitter|tweet):media:/i.test(locator)) {
      return pageHost === "x.com";
    }
    // Any other x/twitter/tweet shorthand — page must be X-family
    if (/^(?:x|twitter|tweet):/i.test(locator)) {
      return pageHost === "x.com" || pageHost === "twitter.com" ||
        pageHost.endsWith(".x.com") || pageHost.endsWith(".twitter.com");
    }
    // http(s) URL — hostnames must be identical
    const locatorHost = new URL(locator).hostname.toLowerCase();
    return locatorHost.length > 0 && locatorHost === pageHost;
  } catch {
    return false;
  }
}

/** localStorage is isolated by scheme, host, and port, unlike cookies. */
export function storageAppliesTo(pageUrl: string, locator: string): boolean {
  try {
    const page = new URL(pageUrl);
    const target = new URL(locator);
    return ["http:", "https:"].includes(target.protocol) && page.origin === target.origin;
  } catch {
    return false;
  }
}

// ── Wire limits (mirrored from browser_session.rs and apps/web/src/browserData.js) ──
const BS_MAX_COOKIES = 300;
const BS_MAX_COOKIE_NAME_BYTES = 256;
const BS_MAX_COOKIE_VALUE_BYTES = 8192;
const BS_MAX_COOKIES_TOTAL_BYTES = 65536;
const BS_MAX_STORAGE_ITEMS = 2000;
const BS_MAX_STORAGE_KEY_BYTES = 1024;
const BS_MAX_STORAGE_TOTAL_BYTES = 1_048_576;
const BS_MAX_URL_BYTES = 10_000;

function bsBytes(s: string): number {
  return new TextEncoder().encode(s).length;
}

/** Allowlisted capture options; the server owns crawl defaults and limit validation. */
export function captureRequestOptions(options: unknown): Record<string, unknown> {
  const payload: Record<string, unknown> = {};
  if (typeof options !== "object" || options === null) return payload;
  const values = options as Record<string, unknown>;
  if (typeof values.note === "string" && values.note.trim()) {
    payload.note = values.note.trim();
  }
  for (const key of [
    "ublock_enabled",
    "reader_mode",
    "cookie_ext_enabled",
    "modal_closer_enabled",
    "via_freedium",
    "download_subtitles",
    "sync",
    "crawl",
    "crawl_respect_robots",
    "crawl_include_files",
    "crawl_classify_external",
  ]) {
    if (typeof values[key] === "boolean") payload[key] = values[key];
  }
  if (values.per_item_quality && typeof values.per_item_quality === "object") {
    payload.per_item_quality = values.per_item_quality;
  }
  for (const key of ["crawl_max_depth", "crawl_max_pages", "crawl_max_file_mib"]) {
    const value = values[key];
    if (typeof value === "number" && Number.isInteger(value) && value >= 0 && value <= 1048576) {
      payload[key] = value;
    }
  }
  if (values.crawl_scope === "prefix" || values.crawl_scope === "host") {
    payload.crawl_scope = values.crawl_scope;
  }
  const perHost = values.crawl_max_pages_per_external_host;
  if (typeof perHost === "number" && Number.isInteger(perHost) && perHost >= 0 && perHost <= 1000) {
    payload.crawl_max_pages_per_external_host = perHost;
  }
  if (["off", "prompt", "preapprove_all"].includes(values.crawl_external_mode as string)) {
    payload.crawl_external_mode = values.crawl_external_mode;
  }
  return payload;
}

/**
 * Validates and sanitizes a browser session value from a content-script extension message.
 * Throws `Error` on any failure.
 * Returns a clean `{ url, cookies, local_storage }` object.
 */
export function validateBrowserSession(
  value: unknown,
  locator: string,
  senderUrl: string,
): { url: string; cookies: Record<string, string>; local_storage: Record<string, string> } {
  // Shape
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new Error("Invalid browser data.");
  }
  const v = value as Record<string, unknown>;

  // url: must be string, http(s), same origin as senderUrl, and appliesTo locator
  const url = v["url"];
  if (typeof url !== "string" || bsBytes(url) > BS_MAX_URL_BYTES) {
    throw new Error("Invalid browser data.");
  }
  let parsedUrl: URL;
  try {
    parsedUrl = new URL(url);
    if (!["http:", "https:"].includes(parsedUrl.protocol)) throw new Error();
  } catch {
    throw new Error("Browser data does not match this page.");
  }
  // Origin must match senderUrl
  try {
    if (new URL(url).origin !== new URL(senderUrl).origin) {
      throw new Error("Browser data does not match this page.");
    }
  } catch (e) {
    if ((e as Error).message === "Browser data does not match this page.") throw e;
    throw new Error("Browser data does not match this page.");
  }
  if (!sessionAppliesTo(url, locator)) {
    throw new Error("Browser data does not match this page.");
  }

  // cookies
  const rawCookies = v["cookies"];
  const cookies: Record<string, string> = Object.create(null);
  if (rawCookies !== undefined && rawCookies !== null) {
    if (typeof rawCookies !== "object" || Array.isArray(rawCookies)) {
      throw new Error("Invalid browser data.");
    }
    const cookieMap = rawCookies as Record<string, unknown>;
    const entries = Object.keys(cookieMap);
    if (entries.length > BS_MAX_COOKIES) {
      throw new Error("Browser data is too large.");
    }
    let totalBytes = 0;
    for (const name of entries) {
      const val = cookieMap[name];
      if (typeof val !== "string") throw new Error("Invalid browser data.");
      const nameBytes = bsBytes(name);
      if (!name || nameBytes > BS_MAX_COOKIE_NAME_BYTES || /[\x00-\x1f\x7f ;=]/.test(name)) {
        throw new Error("Invalid cookie name or value.");
      }
      const valBytes = bsBytes(val);
      if (valBytes > BS_MAX_COOKIE_VALUE_BYTES || /[\x00-\x1f\x7f;]/.test(val)) {
        throw new Error("Invalid cookie name or value.");
      }
      totalBytes += nameBytes + valBytes;
      if (totalBytes > BS_MAX_COOKIES_TOTAL_BYTES) {
        throw new Error("Browser data is too large.");
      }
      cookies[name] = val;
    }
  }

  // local_storage
  const rawStorage = v["local_storage"];
  const local_storage: Record<string, string> = Object.create(null);
  if (rawStorage !== undefined && rawStorage !== null) {
    if (typeof rawStorage !== "object" || Array.isArray(rawStorage)) {
      throw new Error("Invalid browser data.");
    }
    const storageMap = rawStorage as Record<string, unknown>;
    const keys = Object.keys(storageMap);
    if (keys.length > 0 && !storageAppliesTo(url, locator)) {
      throw new Error("Browser localStorage requires the same origin as the capture URL.");
    }
    if (keys.length > BS_MAX_STORAGE_ITEMS) {
      throw new Error("Browser data is too large.");
    }
    let totalBytes = 0;
    for (const key of keys) {
      const val = storageMap[key];
      if (typeof val !== "string") throw new Error("Invalid browser data.");
      const keyBytes = bsBytes(key);
      if (!key || keyBytes > BS_MAX_STORAGE_KEY_BYTES) {
        throw new Error("Browser data is too large.");
      }
      totalBytes += keyBytes + bsBytes(val);
      if (totalBytes > BS_MAX_STORAGE_TOTAL_BYTES) {
        throw new Error("Browser data is too large.");
      }
      local_storage[key] = val;
    }
  }

  return { url, cookies, local_storage };
}

/**
 * De-duplicates a raw cookie list (first occurrence per name wins, matching
 * the order `chrome.cookies.getAll` returns — longest path first).
 */
export function cookieRows(
  list: Array<{ name: string; value: string; domain: string; path: string; httpOnly: boolean; secure: boolean }>,
): Array<{ name: string; value: string; domain: string; path: string; httpOnly: boolean; secure: boolean }> {
  const seen = new Set<string>();
  const result = [];
  for (const c of list) {
    if (!seen.has(c.name)) {
      seen.add(c.name);
      result.push({ name: c.name, value: c.value, domain: c.domain, path: c.path, httpOnly: c.httpOnly, secure: c.secure });
    }
  }
  return result;
}

/** True when `s` contains a lone surrogate (unpaired high or low surrogate). */
export function hasLoneSurrogate(s: string): boolean {
  return /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/.test(s);
}
