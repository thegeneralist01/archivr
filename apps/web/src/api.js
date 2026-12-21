import {
  cachedJson,
  queryKeys,
  invalidateEntryQueries,
  invalidateArchiveQueries,
  ENGINES_TTL_MS,
} from './queryCache'

async function getJson(url, options) {
  const response = await fetch(url, options);
  if (!response.ok) {
    const err = new Error(`${response.status} ${response.statusText}`);
    err.status = response.status;
    throw err;
  }
  return response.json();
}

export async function fetchArchives() {
  return getJson("/api/archives");
}

export async function fetchEntries(archiveId, collectionUid = null, { limit, offset } = {}) {
  const params = new URLSearchParams();
  if (collectionUid) params.set("collection", collectionUid);
  if (limit != null) params.set("limit", String(limit));
  if (offset != null) params.set("offset", String(offset));
  const qs = params.toString();
  const url = `/api/archives/${archiveId}/entries${qs ? `?${qs}` : ""}`;
  return getJsonCached(url);
}

export async function searchEntries(archiveId, q, tag, collectionUid = null) {
  const params = new URLSearchParams();
  if (q) params.set("q", q);
  if (tag) params.set("tag", tag);
  if (collectionUid) params.set("collection", collectionUid);
  return getJson(`/api/archives/${archiveId}/entries/search?${params}`);
}

export async function fetchEntryDetail(archiveId, entryUid, { force = false } = {}) {
  return cachedJson(
    queryKeys.entryDetail(archiveId, entryUid),
    () => getJsonCached(`/api/archives/${archiveId}/entries/${entryUid}`),
    { force },
  );
}

// ── Entry summaries ────────────────────────────────────────────────────────
// Summaries are generated on demand, never at capture time. GET is safe for
// public sessions (the server applies the same visibility gate as entry detail).

export async function fetchEntrySummary(archiveId, entryUid, { signal } = {}) {
  return getJson(`/api/archives/${archiveId}/entries/${entryUid}/summary`, { signal });
}

// Local transcription engines that are enabled and configured on this server
// ([{ kind, label, english_only, languages }]); an empty list means the
// feature is off. Logged-in users only; callers treat errors as [].
export async function fetchTranscriptionEngines({ force = false } = {}) {
  return cachedJson(
    queryKeys.transcriptionEngines(),
    () => getJson('/api/summary/transcription-engines'),
    { ttlMs: ENGINES_TTL_MS, force },
  );
}

export async function fetchEntryTranscription(archiveId, entryUid, { signal } = {}) {
  return getJson(`/api/archives/${archiveId}/entries/${entryUid}/transcription`, { signal });
}

export async function requestEntryTranscription(archiveId, entryUid, { engine, language, signal } = {}) {
  const payload = { engine };
  if (typeof language === 'string' && language.trim()) {
    payload.language = language.trim();
  }
  const resp = await fetch(
    `/api/archives/${archiveId}/entries/${entryUid}/transcription`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
      signal,
    }
  );
  if (!resp.ok) {
    const detail = await resp.text();
    let message = detail.trim();
    try { message = JSON.parse(detail).error || message } catch { /* non-JSON body */ }
    const err = new Error(message || `Transcription request failed (${resp.status})`);
    err.status = resp.status;
    throw err;
  }
  invalidateEntryQueries(archiveId, entryUid);
  return resp.json();
}

// Kicks off generation. Resolves to either an existing completed summary (200)
// or a freshly claimed pending row (202) — both carry a summary_uid, so the
// caller polls fetchEntrySummary either way.
// The server returns 400 with the exact missing env var name when a provider is
// unconfigured, so its body is surfaced verbatim rather than replaced.
// `transcribeEngine` (a kind from fetchTranscriptionEngines) is sent only when
// non-empty; the server uses it only for YouTube videos without subtitles.
export async function requestEntrySummary(archiveId, entryUid, { provider, force = false, includeImages = false, transcribeEngine, signal } = {}) {
  const payload = { provider, force, include_images: includeImages };
  if (typeof transcribeEngine === 'string' && transcribeEngine.trim()) {
    payload.transcribe_engine = transcribeEngine.trim();
  }
  const resp = await fetch(
    `/api/archives/${archiveId}/entries/${entryUid}/summary`,
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
      signal,
    }
  );
  if (!resp.ok) {
    // ApiError renders as { "error": "..." }; that message is the useful part
    // (e.g. "missing required environment variable: ARCHIVR_ANTHROPIC_API_KEY"),
    // so surface it verbatim instead of a generic status string.
    const detail = await resp.text();
    let message = detail.trim();
    try { message = JSON.parse(detail).error || message } catch { /* non-JSON body */ }
    throw new Error(message || `Summary request failed (${resp.status})`);
  }
  invalidateEntryQueries(archiveId, entryUid);
  return resp.json();
}

// Saves a hand-edited summary as a new completed row (kind "manual"). The
// server refuses (409) when the entry has no summary yet: edit-only by design.
export async function saveEntrySummary(archiveId, entryUid, { tldr, summary, tags, signal } = {}) {
  const resp = await fetch(
    `/api/archives/${archiveId}/entries/${entryUid}/summary`,
    {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ kind: 'manual', tldr, summary, tags }),
      signal,
    }
  );
  if (!resp.ok) {
    const detail = await resp.text();
    let message = detail.trim();
    try { message = JSON.parse(detail).error || message } catch { /* non-JSON body */ }
    throw new Error(message || `Summary save failed (${resp.status})`);
  }
  invalidateEntryQueries(archiveId, entryUid);
  return resp.json();
}


// Text artifacts are served by the same entry-artifact endpoint as previews.
// Keep credentials explicit because this helper is also used by public/private
// archive views, and preserve the previous concise HTTP error contract.
// A storage failure (remote backend offline, …) keeps its JSON fields so the
// preview can say where the file lives.
export async function fetchArtifactText(src, { signal } = {}) {
  const response = await fetch(src, { credentials: 'same-origin', signal });
  if (!response.ok) {
    const err = await responseError(response);
    if (!isStorageError(err)) err.message = `HTTP ${response.status}`;
    throw err;
  }
  return response.text();
}

export async function fetchEntryChildren(archiveId, entryUid, { force = false } = {}) {
  return cachedJson(
    queryKeys.entryChildren(archiveId, entryUid),
    () => getJsonCached(`/api/archives/${archiveId}/entries/${entryUid}/children`),
    { force },
  );
}

// Persists a new sibling order for a parent's direct children. `childUids`
// must be exactly the parent's current children; the server answers 400
// when the set is stale (e.g. a sync added a video) — err.status carries it.
export async function reorderEntryChildren(archiveId, parentEntryUid, childUids) {
  const res = await fetch(
    `/api/archives/${archiveId}/entries/${parentEntryUid}/children/order`,
    {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ child_uids: childUids }),
    }
  );
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    const err = new Error(body.error || `HTTP ${res.status}`);
    err.status = res.status;
    throw err;
  }
  invalidateEntryQueries(archiveId, parentEntryUid);
}

// Fetch multiple artifact JSON payloads for an entry in parallel.
// Returns a Promise<Array> preserving index order.
export function fetchEntryArtifacts(archiveId, entryUid, indices) {
  return Promise.all(
    indices.map(idx =>
      getJson(`/api/archives/${archiveId}/entries/${entryUid}/artifacts/${idx}`)
    )
  );
}

// Resolve t.co short URLs server-side (HEAD→GET, no-follow).
// Returns a map { [tcoUrl]: expandedUrl }.
// Silently returns {} on failure — callers fall back to plain t.co links.
export async function resolveTcoUrls(urls) {
  if (!urls || urls.length === 0) return {};
  const res = await fetch('/api/util/resolve-tco', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(urls),
  });
  if (!res.ok) return {};
  return res.json();
}

export async function updateEntryTitle(archiveId, entryUid, title) {
  const res = await fetch(`/api/archives/${archiveId}/entries/${entryUid}`, {
    method: 'PATCH',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ title: title ?? null }),
  });
  if (!res.ok) throw new Error(await res.text());
  invalidateEntryQueries(archiveId, entryUid);
}

// Names an X thread with a cheap model on the server and saves it as the title.
// Resolves to { entry_uid, title }; the server's { error } text is surfaced verbatim
// (e.g. a missing API-key variable or the provider's failure).
export async function generateThreadTitle(archiveId, entryUid, { provider }) {
  const res = await fetch(`/api/archives/${archiveId}/entries/${entryUid}/thread-title`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ provider }),
  });
  if (!res.ok) {
    const detail = await res.text();
    let message = detail.trim();
    try {
      message = JSON.parse(detail).error || message;
    } catch {
      // non-JSON body
    }
    throw new Error(message || `Title generation failed (${res.status})`);
  }
  invalidateEntryQueries(archiveId, entryUid);
  return res.json();
}

export async function fetchEntryTags(archiveId, entryUid, { force = false } = {}) {
  return cachedJson(
    queryKeys.entryTags(archiveId, entryUid),
    () => getJsonCached(`/api/archives/${archiveId}/entries/${entryUid}/tags`),
    { force },
  );
}

export async function assignTag(archiveId, entryUid, tagPath) {
  const resp = await fetch(
    `/api/archives/${archiveId}/entries/${entryUid}/tags`,
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ tag_path: tagPath }),
    }
  );
  if (!resp.ok) throw new Error(`Failed to add tag (${resp.status})`);
  invalidateEntryQueries(archiveId, entryUid);
}

export async function removeTag(archiveId, entryUid, tagUid) {
  const resp = await fetch(
    `/api/archives/${archiveId}/entries/${entryUid}/tags/${tagUid}`,
    { method: "DELETE" }
  );
  if (!resp.ok) throw new Error(`Remove failed (${resp.status})`);
  invalidateEntryQueries(archiveId, entryUid);
}

export async function deleteEntry(archiveId, entryUid) {
  const resp = await fetch(
    `/api/archives/${archiveId}/entries/${entryUid}`,
    { method: 'DELETE' }
  );
  if (!resp.ok) throw new Error(`Delete failed (${resp.status})`);
  invalidateEntryQueries(archiveId, entryUid);
}

export async function renameTag(archiveId, tagUid, name) {
  const res = await fetch(
    `/api/archives/${archiveId}/tags/${tagUid}`,
    {
      method: 'PATCH',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ name }),
    }
  );
  if (!res.ok) throw new Error(await res.text());
  invalidateArchiveQueries(archiveId);
  return res.json(); // returns the updated Tag: { tag_uid, name, slug, full_path }
}

export async function deleteTag(archiveId, tagUid) {
  const res = await fetch(
    `/api/archives/${archiveId}/tags/${tagUid}`,
    { method: 'DELETE' }
  );
  if (!res.ok) throw new Error(await res.text());
  invalidateArchiveQueries(archiveId);
}

export async function createTag(archiveId, path) {
  const res = await fetch(`/api/archives/${archiveId}/tags`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ path }),
  });
  if (!res.ok) throw new Error(await res.text());
  invalidateArchiveQueries(archiveId);
  return res.json();
}

export async function moveTag(archiveId, tagUid, parentUid) {
  const res = await fetch(`/api/archives/${archiveId}/tags/${tagUid}/move`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ parent_uid: parentUid ?? null }),
  });
  if (!res.ok) throw new Error(await res.text());
  invalidateArchiveQueries(archiveId);
  return res.json();
}

export async function updateEntryNote(archiveId, entryUid, note) {
  const res = await fetch(`/api/archives/${archiveId}/entries/${entryUid}/note`, {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ note: note?.trim() || null }),
  });
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    throw new Error(body.error || `HTTP ${res.status}`);
  }
  invalidateEntryQueries(archiveId, entryUid);
  return res.json();
}

export async function fetchRuns(archiveId) {
  return getJsonCached(`/api/archives/${archiveId}/runs`);
}

export async function fetchTags(archiveId) {
  return getJsonCached(`/api/archives/${archiveId}/tags`);
}

export async function submitCapture(archiveId, locator, quality = null, extensions = null) {
  const payload = { locator }
  if (quality && quality !== 'best') payload.quality = quality
  // extensions: { ublock_enabled?: bool, reader_mode?: bool, cookie_ext_enabled?: bool, modal_closer_enabled?: bool, via_freedium?: bool, download_subtitles?: bool }
  if (extensions) {
    if (typeof extensions.ublock_enabled === 'boolean') payload.ublock_enabled = extensions.ublock_enabled
    if (typeof extensions.reader_mode === 'boolean') payload.reader_mode = extensions.reader_mode
    if (typeof extensions.cookie_ext_enabled === 'boolean') payload.cookie_ext_enabled = extensions.cookie_ext_enabled
    if (typeof extensions.modal_closer_enabled === 'boolean') payload.modal_closer_enabled = extensions.modal_closer_enabled
    if (typeof extensions.via_freedium === 'boolean') payload.via_freedium = extensions.via_freedium
    if (typeof extensions.download_subtitles === 'boolean') payload.download_subtitles = extensions.download_subtitles
    if (extensions.note?.trim()) payload.note = extensions.note.trim()
    if (extensions.per_item_quality && typeof extensions.per_item_quality === 'object' && Object.keys(extensions.per_item_quality).length > 0) payload.per_item_quality = extensions.per_item_quality
    if (extensions.sync === true) payload.sync = true
    if (extensions.crawl === true) payload.crawl = true
    for (const key of ['crawl_max_depth', 'crawl_max_pages', 'crawl_max_file_mib']) {
      if (Number.isInteger(extensions[key])) payload[key] = extensions[key]
    }
    if (extensions.crawl_scope === 'prefix' || extensions.crawl_scope === 'host') payload.crawl_scope = extensions.crawl_scope
    for (const key of ['crawl_respect_robots', 'crawl_include_files']) {
      if (typeof extensions[key] === 'boolean') payload[key] = extensions[key]
    }
    if (['off', 'prompt', 'preapprove_all'].includes(extensions.crawl_external_mode)) payload.crawl_external_mode = extensions.crawl_external_mode
    const perHost = extensions.crawl_max_pages_per_external_host
    if (Number.isInteger(perHost) && perHost >= 0 && perHost <= 1000) payload.crawl_max_pages_per_external_host = perHost
    if (typeof extensions.crawl_classify_external === 'boolean') payload.crawl_classify_external = extensions.crawl_classify_external
  }
  const res = await fetch(`/api/archives/${archiveId}/captures`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  });
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    const err = new Error(body.error || `HTTP ${res.status}`);
    err.status = res.status;
    // e.g. too_many_waiting_crawls: the creator sees the server's message.
    if (typeof body.code === 'string') err.code = body.code;
    throw err;
  }
  return res.json(); // { job_uid, status: "pending" }
}

export async function submitTextCapture(archiveId, {title, body, mime = 'text/markdown', note}) {
  const payload = { title, body };
  if (note?.trim()) payload.note = note.trim();
  if (mime && mime !== 'text/markdown') payload.mime = mime;

  const res = await fetch(`/api/archives/${archiveId}/captures/text`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  });
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    const err = new Error(body.error || `HTTP ${res.status}`);
    err.status = res.status;
    throw err;
  }
  return res.json(); // { job_uid, status: "pending" }
}

export async function getCaptureOptions() {
  return getJson('/api/captures/options');
}

export async function generateTextTitle(archiveId, { body, provider }) {
  const res = await fetch(`/api/archives/${encodeURIComponent(archiveId)}/captures/text/title`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ body, provider }),
  });
  const result = await res.json().catch(() => ({}));
  if (!res.ok) {
    const error = new Error(result.error || `HTTP ${res.status}`);
    error.status = res.status;
    throw error;
  }
  return result;
}

// Returns { has_video: bool, qualities: string[] } e.g. { has_video: true, qualities: ["1080p","720p","480p"] }
// Throws on network error; returns { has_video: false, qualities: [] } on non-video locators.
export async function probeCapture(archiveId, locator) {
  return getJson(`/api/archives/${archiveId}/captures/probe?locator=${encodeURIComponent(locator)}`);
}

export async function probePlaylist(archiveId, locator) {
  const res = await fetch(`/api/archives/${archiveId}/captures/probe-playlist`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ locator }),
  })
  if (!res.ok) {
    const body = await res.json().catch(() => ({}))
    throw new Error(body.error || `HTTP ${res.status}`)
  }
  return res.json()
}

export async function pollCaptureJob(archiveId, jobUid) {
  return getJson(`/api/archives/${archiveId}/capture_jobs/${jobUid}`);
}

export async function cancelCaptureJob(archiveId, jobUid) {
  const res = await fetch(`/api/archives/${archiveId}/capture_jobs/${jobUid}/cancel`, { method: 'POST' })
  if (!res.ok) {
    const body = await res.json().catch(() => ({}))
    const err = new Error(body.error || `HTTP ${res.status}`)
    err.status = res.status
    throw err
  }
  return res.json()
}

export async function listActiveCaptureJobs(archiveId) {
  return getJson(`/api/archives/${archiveId}/capture_jobs?status=active`);
}

// ── Crawl review (docs/design/2026-12-20-external-crawl.md) ─────────────────
// Crawl reads answer with revision ETags. A conditional GET that comes back 304
// returns the cached body itself, so an unchanged view keeps its identity and
// React skips the re-render.
const ETAG_CACHE_MAX = 400;
const etagCache = new Map(); // url → { etag, body }, oldest first
const etagInFlight = new Map(); // url → Promise<body> for signal-free GETs

export function clearEtagCache() {
  etagCache.clear();
  etagInFlight.clear();
}

export function invalidateEtagWhere(predicate) {
  for (const url of [...etagCache.keys()]) {
    if (predicate(url)) etagCache.delete(url);
  }
}

export async function getJsonCached(url, { signal } = {}) {
  if (!signal && etagInFlight.has(url)) return etagInFlight.get(url);
  const run = (async () => {
    const cached = etagCache.get(url);
    const res = await fetch(url, {
      signal,
      headers: cached ? { 'If-None-Match': cached.etag } : undefined,
    });
    if (res.status === 304 && cached) {
      etagCache.delete(url);
      etagCache.set(url, cached);
      return cached.body;
    }
    if (!res.ok) {
      etagCache.delete(url);
      throw await responseError(res);
    }
    const body = await res.json();
    const etag = res.headers?.get?.('ETag');
    etagCache.delete(url);
    if (etag) {
      etagCache.set(url, { etag, body });
      if (etagCache.size > ETAG_CACHE_MAX) etagCache.delete(etagCache.keys().next().value);
    }
    return body;
  })();
  if (!signal) {
    etagInFlight.set(url, run);
    run.finally(() => {
      if (etagInFlight.get(url) === run) etagInFlight.delete(url);
    }).catch(() => {});
  }
  return run;
}

const crawlUrl = (archiveId, jobUid, path = '') =>
  `/api/archives/${encodeURIComponent(archiveId)}/capture_jobs/${encodeURIComponent(jobUid)}${path}`;

function crawlQuery(params) {
  const query = new URLSearchParams();
  for (const [key, value] of Object.entries(params || {})) {
    if (value !== undefined && value !== null && value !== '') query.set(key, String(value));
  }
  const qs = query.toString();
  return qs ? `?${qs}` : '';
}

// Job detail with its `crawl` view, conditional on the revision ETag.
export function getCaptureJob(archiveId, jobUid, { signal } = {}) {
  return getJsonCached(crawlUrl(archiveId, jobUid), { signal });
}

// { parent, lineage, in_scope, outside_prefix, external, depth_capped, revisions }.
// params: parent, node_limit, host_limit, node_cursor, host_cursor, host_q.
export function getCrawlTree(archiveId, jobUid, params = {}, { signal } = {}) {
  return getJsonCached(crawlUrl(archiveId, jobUid, `/crawl/tree${crawlQuery(params)}`), { signal });
}

// { total, nodes, next_cursor, revisions }. params: parent, host, review_state,
// scope_bucket, verdict, q, sort (discovery|depth|host), limit, cursor.
export function getCrawlNodes(archiveId, jobUid, params = {}, { signal } = {}) {
  return getJsonCached(crawlUrl(archiveId, jobUid, `/crawl/nodes${crawlQuery(params)}`), { signal });
}

export function getCrawlNode(archiveId, jobUid, nodeId, { signal } = {}) {
  return getJsonCached(crawlUrl(archiveId, jobUid, `/crawl/nodes/${encodeURIComponent(nodeId)}`), { signal });
}

// One idempotent command endpoint. The body carries client_command_id,
// expected_policy_version and the action; a 409 keeps its `code`.
export async function postCrawlDecision(archiveId, jobUid, body) {
  const res = await fetch(crawlUrl(archiveId, jobUid, '/crawl/decisions'), {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  });
  if (!res.ok) throw await responseError(res);
  return res.json();
}

export async function postCrawlSession(archiveId, jobUid, browserSession) {
  const res = await fetch(crawlUrl(archiveId, jobUid, '/crawl/session'), {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ browser_session: browserSession }),
  });
  if (!res.ok) throw await responseError(res);
  return res.status === 202 || res.status === 204 ? null : res.json().catch(() => null);
}

// ── Auth helpers ─────────────────────────────────────────────────────────────

export async function checkSetup() {
  const r = await fetch('/api/auth/setup');
  const data = await r.json();
  return data.setup_required === true;
}

export async function doSetup(username, password) {
  const r = await fetch('/api/auth/setup', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ username, password }),
  });
  if (!r.ok) throw new Error((await r.json()).error || 'Setup failed');
  return r.json();
}

export async function login(username, password) {
  const r = await fetch('/api/auth/login', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ username, password }),
  });
  if (!r.ok) throw new Error((await r.json()).error || 'Login failed');
  return r.json();
}

export async function logout() {
  await fetch('/api/auth/logout', { method: 'POST' });
}

export async function fetchMe() {
  const r = await fetch('/api/auth/me');
  if (r.status === 401) return null;
  return r.json();
}

// ── Profile & settings helpers ───────────────────────────────────────────────

export async function updateProfile(displayName) {
  const res = await fetch('/api/auth/me', {
    method: 'PATCH',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ display_name: displayName }),
  });
  if (!res.ok) throw new Error(await res.text());
}

export async function patchMe(patch) {
  const res = await fetch('/api/auth/me', {
    method: 'PATCH',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(patch),
  });
  if (!res.ok) throw new Error(await res.text());
}

export async function changePassword(currentPassword, newPassword) {
  const res = await fetch('/api/auth/me', {
    method: 'PATCH',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ current_password: currentPassword, new_password: newPassword }),
  });
  if (!res.ok) {
    let msg = await res.text();
    try { msg = JSON.parse(msg).error ?? msg; } catch {}
    throw new Error(msg);
  }
}

export async function listTokens() {
  return getJson('/api/auth/tokens');
}

// `expiresInDays` null means the token never expires; `scope` is 'full' or 'read'.
// Omitting both sends the same behaviour as before (full access, no expiry).
export async function createToken(name, { expiresInDays = null, scope = 'full' } = {}) {
  const res = await fetch('/api/auth/tokens', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ name, expires_in_days: expiresInDays, scope }),
  });
  if (!res.ok) { const b = await res.json().catch(() => ({})); throw new Error(b.error || `HTTP ${res.status}`); }
  return res.json();
}

export async function deleteToken(tokenUid) {
  const res = await fetch(`/api/auth/tokens/${tokenUid}`, { method: 'DELETE' });
  if (!res.ok) throw new Error(await res.text());
}

// ── Sessions ──────────────────────────────────────────────────────────────────
// Rows: { session_handle, created_at, last_seen_at, expires_at, user_agent|null, current }.

export async function listSessions() {
  return getJson('/api/auth/sessions');
}

export async function revokeSession(sessionHandle) {
  const res = await fetch(`/api/auth/sessions/${encodeURIComponent(sessionHandle)}`, { method: 'DELETE' });
  if (!res.ok) { const b = await res.json().catch(() => ({})); throw new Error(b.error || `HTTP ${res.status}`); }
}

// Revokes every session except the caller's own. Resolves to { revoked: n }.
export async function revokeOtherSessions() {
  const res = await fetch('/api/auth/sessions', { method: 'DELETE' });
  if (!res.ok) { const b = await res.json().catch(() => ({})); throw new Error(b.error || `HTTP ${res.status}`); }
  return res.json();
}

export async function getInstanceSettings() {
  return getJson('/api/admin/instance-settings');
}

export async function updateInstanceSettings(patch) {
  const res = await fetch('/api/admin/instance-settings', {
    method: 'PATCH',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(patch),
  });
  if (!res.ok) { const b = await res.json().catch(() => ({})); throw new Error(b.error || `HTTP ${res.status}`); }
}

export async function fetchOpenAiModels(options = {}) {
  const res = await fetch('/api/admin/openai-models', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      base_url: options.baseUrl || undefined,
      api_key: options.apiKey || undefined,
    }),
  });
  if (!res.ok) {
    const b = await res.json().catch(() => ({}));
    throw new Error(b.error || `HTTP ${res.status}`);
  }
  return res.json();
}

export async function getYtDlpStatus({ signal } = {}) {
  return getJson('/api/admin/yt-dlp', { signal });
}

// Runs the yt-dlp + Deno update server-side (same as `archivr yt-dlp update`); can take minutes.
// err.status carries the HTTP status (409 = another update is running).
export async function updateYtDlp() {
  const res = await fetch('/api/admin/yt-dlp/update', { method: 'POST' });
  if (!res.ok) {
    const b = await res.json().catch(() => ({}));
    const err = new Error(b.error || `HTTP ${res.status}`);
    err.status = res.status;
    throw err;
  }
  return res.json();
}

// ── Admin helpers ─────────────────────────────────────────────────────────────

export async function listAdminUsers() {
  return getJson('/api/admin/users');
}

export async function createAdminUser(username, password, email) {
  const res = await fetch('/api/admin/users', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ username, password, email: email || undefined }),
  });
  if (!res.ok) { const b = await res.json().catch(() => ({})); throw new Error(b.error || `HTTP ${res.status}`); }
  return res.json();
}

export async function setUserStatus(userUid, status) {
  const res = await fetch(`/api/admin/users/${userUid}/status`, {
    method: 'PATCH',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ status }),
  });
  if (!res.ok) { const b = await res.json().catch(() => ({})); throw new Error(b.error || `HTTP ${res.status}`); }
  return res.json();
}

// Server removes the user with their sessions, API tokens and role rows. 204, no body.
export async function deleteAdminUser(userUid) {
  const res = await fetch(`/api/admin/users/${userUid}`, { method: 'DELETE' });
  if (!res.ok) { const b = await res.json().catch(() => ({})); throw new Error(b.error || `HTTP ${res.status}`); }
}

export async function assignRole(userUid, roleSlug) {
  const res = await fetch(`/api/admin/users/${userUid}/roles`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ role_slug: roleSlug }),
  });
  if (!res.ok) { const b = await res.json().catch(() => ({})); throw new Error(b.error || `HTTP ${res.status}`); }
}

export async function removeRole(userUid, roleSlug) {
  const res = await fetch(`/api/admin/users/${userUid}/roles/${encodeURIComponent(roleSlug)}`, {
    method: 'DELETE',
  });
  if (!res.ok && res.status !== 204) { const b = await res.json().catch(() => ({})); throw new Error(b.error || `HTTP ${res.status}`); }
}

export async function listRoles() {
  return getJson('/api/admin/roles');
}

export async function createRole(slug, name) {
  const res = await fetch('/api/admin/roles', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ slug, name }),
  });
  if (!res.ok) { const b = await res.json().catch(() => ({})); throw new Error(b.error || `HTTP ${res.status}`); }
  return res.json();
}

// ── Collection helpers ─────────────────────────────────────────────────────

export async function listCollections(archiveId, { force = false } = {}) {
  return cachedJson(
    queryKeys.archiveCollections(archiveId),
    () => getJsonCached(`/api/archives/${archiveId}/collections`),
    { force },
  );
}

export async function createCollection(archiveId, name, slug, defaultVisibilityBits = 2, requiresAuth = true) {
  const res = await fetch(`/api/archives/${archiveId}/collections`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ name, slug, default_visibility_bits: defaultVisibilityBits, requires_auth: requiresAuth }),
  });
  if (!res.ok) {
    const err = await res.json().catch(() => ({ error: res.statusText }));
    throw new Error(err.error || res.statusText);
  }
  invalidateArchiveQueries(archiveId);
  return res.json();
}

export async function getCollection(archiveId, collUid) {
  return getJson(`/api/archives/${archiveId}/collections/${collUid}`);
}

export async function addEntryToCollection(archiveId, collUid, entryUid, visibilityBits = 2) {
  const res = await fetch(`/api/archives/${archiveId}/collections/${collUid}/entries`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ entry_uid: entryUid, visibility_bits: visibilityBits }),
  });
  if (!res.ok) {
    const err = await res.json().catch(() => ({ error: res.statusText }));
    throw new Error(err.error || res.statusText);
  }
  invalidateEntryQueries(archiveId, entryUid);
}

export async function removeEntryFromCollection(archiveId, collUid, entryUid) {
  const res = await fetch(`/api/archives/${archiveId}/collections/${collUid}/entries/${entryUid}`, {
    method: 'DELETE',
  });
  if (!res.ok) {
    const err = await res.json().catch(() => ({ error: res.statusText }));
    throw new Error(err.error || res.statusText);
  }
  invalidateEntryQueries(archiveId, entryUid);
}

export async function updateEntryVisibility(archiveId, collUid, entryUid, visibilityBits) {
  const res = await fetch(`/api/archives/${archiveId}/collections/${collUid}/entries/${entryUid}`, {
    method: 'PATCH',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ visibility_bits: visibilityBits }),
  });
  if (!res.ok) {
    const err = await res.json().catch(() => ({ error: res.statusText }));
    throw new Error(err.error || res.statusText);
  }
  invalidateEntryQueries(archiveId, entryUid);
}

export async function listEntryCollections(archiveId, entryUid, { force = false } = {}) {
  return cachedJson(
    queryKeys.entryCollections(archiveId, entryUid),
    () => getJsonCached(`/api/archives/${archiveId}/entries/${entryUid}/collections`),
    { force },
  );
}

export async function updateCollection(archiveId, collUid, patch) {
  const res = await fetch(`/api/archives/${archiveId}/collections/${collUid}`, {
    method: 'PATCH',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(patch),
  })
  if (!res.ok) { const e = await res.json().catch(() => ({})); throw new Error(e.error ?? res.statusText) }
  invalidateArchiveQueries(archiveId);
}

export async function deleteCollection(archiveId, collUid) {
  const res = await fetch(`/api/archives/${archiveId}/collections/${collUid}`, { method: 'DELETE' })
  if (!res.ok) { const e = await res.json().catch(() => ({})); throw new Error(e.error ?? res.statusText) }
  invalidateArchiveQueries(archiveId);
}

// ── Blob / orphan cleanup ─────────────────────────────────────────────────────
// `graceSeconds` (server minimum 60, default 900) skips blobs ingested more
// recently. GET adds `pending_remote_deletions`; DELETE adds
// `queued_remote_deletions` (remote copies are removed by the backend workers).
function blobCleanupUrl(archiveId, graceSeconds) {
  const query = Number.isInteger(graceSeconds) ? `?grace_seconds=${graceSeconds}` : ''
  return `/api/archives/${archiveId}/blob-cleanup${query}`
}

export async function scanOrphanBlobs(archiveId, { graceSeconds } = {}) {
  return storageRequest(blobCleanupUrl(archiveId, graceSeconds))
}

export async function deleteOrphanBlobs(archiveId, { graceSeconds } = {}) {
  return storageRequest(blobCleanupUrl(archiveId, graceSeconds), { method: 'DELETE' })
}

// ── Storage (design 2026-12-19-remote-storage §13) ──────────────────────────
// Every failure throws an Error with the server's message, `status`, and for
// storage failures the `code`, `backend_id`, `backend_label` and
// `retry_after_seconds` fields.

const STORAGE_ERROR_FIELDS = ['code', 'backend_id', 'backend_label', 'retry_after_seconds'];

async function responseError(res) {
  const text = await res.text().catch(() => '');
  let body = null;
  try { body = JSON.parse(text); } catch { /* non-JSON body */ }
  const err = new Error((typeof body?.error === 'string' && body.error) || `HTTP ${res.status}`);
  err.status = res.status;
  if (body && typeof body === 'object') {
    for (const key of STORAGE_ERROR_FIELDS) {
      if (body[key] != null) err[key] = body[key];
    }
  }
  if (err.retry_after_seconds == null) {
    const retryAfter = Number(res.headers?.get?.('Retry-After'));
    if (Number.isFinite(retryAfter) && retryAfter > 0) err.retry_after_seconds = retryAfter;
  }
  return err;
}

export function isStorageError(err) {
  return typeof err?.code === 'string' && err.code.startsWith('storage_');
}

async function storageRequest(url, { method = 'GET', body, signal } = {}) {
  const options = { method, signal };
  if (body !== undefined) {
    options.headers = { 'Content-Type': 'application/json' };
    options.body = JSON.stringify(body);
  }
  const res = await fetch(url, options);
  if (!res.ok) throw await responseError(res);
  return res.status === 204 ? null : res.json();
}

const storageUrl = (archiveId, path) => `/api/archives/${archiveId}/storage${path}`;
const backendUrl = (archiveId, backendId, suffix = '') =>
  storageUrl(archiveId, `/backends/${encodeURIComponent(backendId)}${suffix}`);

export async function fetchStorageStatus(archiveId, { signal } = {}) {
  return storageRequest(storageUrl(archiveId, '/status'), { signal });
}

// Both sections are full replacements. Resolves to the new status document.
export async function updateStoragePolicy(archiveId, { local, backup }) {
  return storageRequest(storageUrl(archiveId, '/policy'), { method: 'PUT', body: { local, backup } });
}

export async function createStorageBackend(archiveId, backend) {
  return storageRequest(storageUrl(archiveId, '/backends'), { method: 'POST', body: backend });
}

// Secret values: omitted = unchanged, "" = clear, non-empty = set.
export async function updateStorageBackend(archiveId, backendId, patch) {
  return storageRequest(backendUrl(archiveId, backendId), { method: 'PATCH', body: patch });
}

// 409 when blobs exist only on this backend; `force` removes it anyway.
export async function deleteStorageBackend(archiveId, backendId, { force = false } = {}) {
  return storageRequest(backendUrl(archiveId, backendId, force ? '?force=true' : ''), { method: 'DELETE' });
}

// A failed check is still HTTP 200 with `ok: false`, `error_code` and `error`.
export async function testStorageBackend(archiveId, backendId, { writeProbe = false } = {}) {
  return storageRequest(backendUrl(archiveId, backendId, '/test'), { method: 'POST', body: { write_probe: writeProbe } });
}

// Resolves to { host_key_sha256, key_type } for the user to verify and pin.
export async function probeSftpHostKey(archiveId, { host, port }) {
  return storageRequest(storageUrl(archiveId, '/sftp/probe-host-key'), { method: 'POST', body: { host, port } });
}

// OWNER. Resolves once to { key_id, recovery_key, recovery_kit_text }; 409 when
// encryption is already enabled. A null keyRef stores the key in the auth DB.
export async function initStorageEncryption(archiveId, { recoveryKey = null, keyRef = null } = {}) {
  return storageRequest(storageUrl(archiveId, '/encryption/init'), {
    method: 'POST',
    body: { recovery_key: recoveryKey, key_ref: keyRef },
  });
}

// Storage actions resolve to { job_id }.
export async function runStorageSync(archiveId, { backendId = null } = {}) {
  return storageRequest(storageUrl(archiveId, '/actions/sync'), { method: 'POST', body: { backend_id: backendId } });
}

export async function runStorageBackup(archiveId) {
  return storageRequest(storageUrl(archiveId, '/actions/backup'), { method: 'POST', body: {} });
}

export async function runStorageScrub(archiveId, { backendId, mode, samplePercent = 100 }) {
  return storageRequest(storageUrl(archiveId, '/actions/scrub'), {
    method: 'POST',
    body: { backend_id: backendId, mode, sample_percent: samplePercent },
  });
}

export async function runStorageReconcile(archiveId, { backendId, deleteOrphans = false, graceSeconds = 86400 }) {
  return storageRequest(storageUrl(archiveId, '/actions/reconcile'), {
    method: 'POST',
    body: { backend_id: backendId, delete_orphans: deleteOrphans, grace_seconds: graceSeconds },
  });
}

export async function fetchStorageJobs(archiveId, { kind, limit, signal } = {}) {
  const params = new URLSearchParams();
  if (kind) params.set('kind', kind);
  if (limit) params.set('limit', String(limit));
  const query = params.toString() ? `?${params}` : '';
  return storageRequest(storageUrl(archiveId, `/jobs${query}`), { signal });
}

export async function fetchEntryStorage(archiveId, entryUid, { signal } = {}) {
  return storageRequest(`/api/archives/${archiveId}/entries/${entryUid}/storage`, { signal });
}

// Resolves to the entry placement document.
export async function setEntryStoragePin(archiveId, entryUid, pinnedLocal) {
  return storageRequest(`/api/archives/${archiveId}/entries/${entryUid}/storage/pin`, {
    method: 'POST',
    body: { pinned_local: pinnedLocal },
  });
}

// Clears the pin and queues sync + eviction. Resolves to { job_id }.
export async function offloadEntryStorage(archiveId, entryUid) {
  return storageRequest(`/api/archives/${archiveId}/entries/${entryUid}/storage/offload`, { method: 'POST', body: {} });
}

// <img>, <video> and <iframe> cannot read a failed response, so after a load
// error the preview re-requests one byte of the same URL to learn why.
// Resolves to the storage error (see responseError) or null when the URL loads
// or failed for another reason.
export async function probeStorageError(url, { signal } = {}) {
  let res;
  try {
    res = await fetch(url, { headers: { Range: 'bytes=0-0' }, credentials: 'same-origin', signal });
  } catch {
    return null;
  }
  if (res.ok) {
    res.body?.cancel?.().catch?.(() => {});
    return null;
  }
  const err = await responseError(res);
  return isStorageError(err) ? err : null;
}

// ── Re-archive ────────────────────────────────────────────────────────────────
export async function rearchiveEntry(archiveId, entryUid) {
  const res = await fetch(`/api/archives/${archiveId}/entries/${entryUid}/rearchive`, {
    method: 'POST',
  })
  if (!res.ok) {
    const body = await res.json().catch(() => ({}))
    throw new Error(body.message || `rearchive failed: ${res.status}`)
  }
  invalidateEntryQueries(archiveId, entryUid);
  return res.json() // { job_uid, status: 'pending' }
}

// ── Media token ────────────────────────────────────────────────────────────────
// Issues a short-lived signed URL for one artifact — used so Cast / AirPlay
// devices (no session cookie) can fetch the media file directly.
// Returns { url: string, expires_in_secs: number }.
export async function issueMediaToken(archiveId, entryUid, artifactIndex) {
  const res = await fetch(
    `/api/archives/${archiveId}/entries/${entryUid}/artifacts/${artifactIndex}/media-token`,
    { method: 'POST' }
  )
  if (!res.ok) throw new Error(`media-token ${res.status}`)
  return res.json()
}

// ── Cookie rules ──────────────────────────────────────────────────────────────

export async function listCookieRules() {
  return getJson('/api/admin/cookie-rules')
}

export async function createCookieRule(urlPattern, patternKind, cookiesJson) {
  const res = await fetch('/api/admin/cookie-rules', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      url_pattern: urlPattern || null,
      pattern_kind: patternKind,
      cookies_json: cookiesJson,
    }),
  })
  if (!res.ok) {
    const body = await res.json().catch(() => ({}))
    throw new Error(body.message || `HTTP ${res.status}`)
  }
  return res.json()
}

export async function updateCookieRule(ruleUid, patch) {
  const res = await fetch(`/api/admin/cookie-rules/${ruleUid}`, {
    method: 'PATCH',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(patch),
  })
  if (!res.ok) {
    const body = await res.json().catch(() => ({}))
    throw new Error(body.message || `HTTP ${res.status}`)
  }
}

export async function deleteCookieRule(ruleUid) {
  const res = await fetch(`/api/admin/cookie-rules/${ruleUid}`, { method: 'DELETE' })
  if (!res.ok) {
    const body = await res.json().catch(() => ({}))
    throw new Error(body.message || `HTTP ${res.status}`)
  }
}

// Returns { promise, abort } so callers can cancel an in-flight upload.
// Aborting rejects the promise with "Upload cancelled" and lets the server's
// partial-upload cleanup handle any bytes already written to temp/uploads/.
export function uploadFile(archiveId, file, onProgress) {
  let xhr
  const promise = new Promise((resolve, reject) => {
    const formData = new FormData()
    formData.append('file', file)
    xhr = new XMLHttpRequest()
    xhr.open('POST', `/api/archives/${archiveId}/uploads`)
    xhr.upload.addEventListener('progress', e => {
      if (e.lengthComputable && onProgress) onProgress(Math.round((e.loaded / e.total) * 100))
    })
    xhr.addEventListener('load', () => {
      if (xhr.status >= 200 && xhr.status < 300) {
        try { resolve(JSON.parse(xhr.responseText)) }
        catch { reject(new Error('Invalid server response')) }
      } else {
        let msg = `Upload failed (${xhr.status})`
        try { msg = JSON.parse(xhr.responseText).message || msg } catch {}
        reject(new Error(msg))
      }
    })
    xhr.addEventListener('error', () => reject(new Error('Network error during upload')))
    xhr.addEventListener('abort', () => reject(new Error('Upload cancelled')))
    xhr.send(formData)
  })
  return { promise, abort: () => xhr?.abort() }
}

// Best-effort discard of a staged upload file (DELETE /archives/:id/uploads).
// Errors are swallowed — the server also prunes stale dirs on startup.
export async function deleteUpload(archiveId, locator) {
  try {
    await fetch(`/api/archives/${archiveId}/uploads`, {
      method: 'DELETE',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ locator }),
    })
  } catch {}
}

// Builds the export on the server and returns { blob, filename }.
// Errors carry the server's {error} text.
export async function downloadEntryExport(archiveId, { entryUids, format, layout, credit }) {
  const params = new URLSearchParams({
    entries: entryUids.join(','),
    format,
    layout,
    credit: String(credit),
  });
  const res = await fetch(`/api/archives/${archiveId}/export?${params}`, {
    credentials: 'same-origin',
  });
  if (!res.ok) {
    const detail = await res.text();
    let message = detail.trim();
    try {
      message = JSON.parse(detail).error || message;
    } catch {
      // non-JSON body
    }
    throw new Error(message || `Export failed (${res.status} ${res.statusText})`);
  }
  const disposition = res.headers.get('Content-Disposition') || '';
  const filename = /filename="([^"]+)"/.exec(disposition)?.[1] || 'export';
  return { blob: await res.blob(), filename };
}



// ── Store transfer ────────────────────────────────────────────────────────────

function parseApiError(text, fallback) {
  let message = (text || '').trim()
  try { message = JSON.parse(text).error || message } catch { /* non-JSON body */ }
  return message || fallback
}

export function storeExportUrl(archiveId) {
  return `/api/archives/${encodeURIComponent(archiveId)}/store/export`
}

// Uploads a bundle with progress. Returns { promise, abort } like uploadFile.
export function uploadStoreImport(archiveId, file, options, onProgress) {
  let xhr
  const promise = new Promise((resolve, reject) => {
    const formData = new FormData()
    formData.append('options', JSON.stringify(options || {}))
    formData.append('file', file)
    xhr = new XMLHttpRequest()
    xhr.open('POST', `/api/archives/${encodeURIComponent(archiveId)}/store/import`)
    xhr.upload.addEventListener('progress', e => {
      if (e.lengthComputable && onProgress) onProgress(Math.round((e.loaded / e.total) * 100))
    })
    xhr.addEventListener('load', () => {
      if (xhr.status >= 200 && xhr.status < 300) {
        try { resolve(JSON.parse(xhr.responseText)) }
        catch { reject(new Error('Invalid server response')) }
      } else {
        reject(new Error(parseApiError(xhr.responseText, `Import failed (${xhr.status})`)))
      }
    })
    xhr.addEventListener('error', () => reject(new Error('Network error during upload')))
    xhr.addEventListener('abort', () => reject(new Error('Upload cancelled')))
    xhr.send(formData)
  })
  return { promise, abort: () => xhr?.abort() }
}

export async function importStoreRemote(archiveId, payload) {
  const res = await fetch(`/api/archives/${encodeURIComponent(archiveId)}/store/import/remote`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(payload),
  })
  if (!res.ok) {
    throw new Error(parseApiError(await res.text(), `Import failed (${res.status})`))
  }
  return res.json()
}

export async function getStoreImportJob(archiveId, jobUid) {
  return getJson(`/api/archives/${encodeURIComponent(archiveId)}/store/import_jobs/${encodeURIComponent(jobUid)}`)
}

export async function listStoreImportJobs(archiveId, limit = 20) {
  return getJson(`/api/archives/${encodeURIComponent(archiveId)}/store/import_jobs?limit=${limit}`)
}


// ── 401 interceptor ───────────────────────────────────────────────────────────
const _origFetch = window.fetch;
window.fetch = async (...args) => {
  const r = await _origFetch(...args);
  if (r.status === 401) {
    const url = typeof args[0] === 'string' ? args[0] : args[0]?.url ?? '';
    if (!url.includes('/api/auth/')) {
      window.dispatchEvent(new CustomEvent('auth:expired'));
    }
  }
  return r;
};
