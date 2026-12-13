# Crawl archiving (recursive same-site capture)

Date: 2026-12-13

## Goal

Capture a web page together with the in-scope pages it links to, archive.is-style for a whole docs site (for example
`https://spinningup.openai.com/en/latest/`). An archived page's links to other pages of the same crawl open the archived
copies; all other links open the live site in a new tab.

## Decisions

- Opt-in per capture (`crawl: true`). Defaults: depth 3, 100 pages; hard caps depth 10, 1000 pages.
- `robots.txt` is respected by default (per-capture switch, instance default in Settings).
- In-scope non-HTML links are archived as file children; the file size limit is unlimited by default and configurable
  in Settings and per capture. "Include linked files" defaults to on.
- Running crawls can be stopped; pages archived before the stop are kept.
- Crawls never use the Freedium mirror: mirror URLs break scoping.
- Core owns the behavior; server, web, extension and MCP are adapters. No new `ARCHIVR_*` variables.

## Data model

- **Container** (root): `web` / `site` / `container`, no primary media, a copy of the start page's `favicon` artifact
  (same blob). Title: the start page's title, else `host + path`. `source_metadata_json`:
  `{requested_locator, canonical_locator, crawl: {scope, scope_url, max_depth, max_pages, respect_robots,
  include_files, max_file_mib}}`.
- **Children**: pages `web` / `page` / `webpage` (the existing SingleFile pipeline) and files `web` / `file` / `file`
  (the existing HTTP download), `parent_entry_id = root_entry_id = container`, appended in BFS order (position 0 is
  the start page). `source_metadata_json`: `{requested_locator, canonical_locator, final_url, crawl_depth,
  discovered_from}`.
- **Run items**: ordinal 0 is the container; each attempted URL gets a child item. Skipped URLs get none.
- **Progress**: `capture_jobs.notes_json.crawl` (counters, `robots`, `stop_reason`, `finished`), merged with SQLite
  `json_patch` so the locator, crawl progress and the Stop flag (`cancel_requested`, set only by the cancel endpoint)
  never overwrite each other.

## Crawl algorithm

1. Probe the start URL; 404/410 or a file fails the capture. Stage it with SingleFile (link collection on, 180 s
   deadline that kills the process group). Only after it succeeds is the container created.
2. The scope comes from the start page's final URL: **prefix** (its directory) or **host**. `page_key` (scheme-,
   `www.`-, fragment-, `index.html`- and tracking-parameter-insensitive) dedupes URLs and keys the link map.
3. `robots.txt` (RFC 9309, product token `archivr`, else `*`) is fetched once per origin. 4xx allows all; 5xx or a
   network failure disallows everything but the start page. The pace is one fetch per second, or the scope origin's
   `Crawl-delay` capped at 60 s.
4. BFS over a frontier of at most 10 000 URLs. Each URL is probed (redirects into already-seen or out-of-scope URLs
   are skipped), then archived as a file (2xx non-HTML) or a page (everything else, including 401/403/429/5xx, so the
   browser can try). Links of pages above the depth limit are enqueued. Item and recording failures mark the item
   failed and never abort the crawl.
5. Between pages the crawl stops at `max_pages` or when Stop was requested. The run is finished as usual; a run with
   failed children reports `failed` with a non-zero completed-child count, which the server treats as completed.

Link discovery runs in the browser, first in SingleFile's before-capture hook (before script removal and reader mode),
and stores `{url: location.href, links}` base64 JSON in a `meta[name="archivr-crawl-links"]` tag that the Rust side
reads and removes before the snapshot is hashed.

## Link rewriting

Stored pages stay byte-identical to the capture. `serve_artifact` rewrites a child page of a site container on the
way out (`crawl/rewrite.rs`, lol_html): `<base>` is removed; each `a`/`area` link is resolved against the page URL and
looked up by `page_key` among the crawl's children the caller may see. A hit points at
`/api/archives/{id}/entries/{uid}/artifacts/{primary_index}` (keeping the fragment); a miss becomes the absolute live
URL with `target="_blank" rel="noopener noreferrer"`. A `meta[name="archivr-original-url"]` tag lets the preview
toolbar show which page is open. Files over 64 MiB, non-UTF-8 files and rewrite failures are served unchanged.

## Surfaces

- API: `crawl*` fields on `POST /api/archives/:id/captures`; capture options and instance settings expose the
  defaults and caps; `POST /api/archives/:id/capture_jobs/:job_uid/cancel` (creator or admin, 409 when finished or not
  a crawl).
- Web: crawl controls in the capture dialog, progress and Stop on the in-progress row, a completion summary toast,
  a site preview that starts at the first page and follows archived links, and Settings → Instance → Crawling.
- CLI: `archivr archive --crawl` with depth, page, scope, robots and file flags.
- Extension: forwards the crawl options; it has no Stop control (no in-progress job surface with actions).
- MCP: crawl options on `capture_url`, a `cancel_capture_job` tool.
