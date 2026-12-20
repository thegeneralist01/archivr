# External links in crawls (reviewed cross-site capture)

Date: 2026-12-20

## Goal

Let a crawl capture pages outside its own scope (other hosts, and same-host pages outside the seed directory) without
turning a crawl into an unbounded web crawl. The user decides which outside links are fetched: one by one, per host,
per branch, in bulk, or ahead of time. They can watch and steer the crawl from any device while it waits, and can
already open the pages it has saved. Same-site crawling stays exactly as it is unless the user opts in.

Builds on [Crawl archiving](2026-12-13-crawl-archiving.md). The depth-column layout was approved using an interactive
desktop and mobile prototype.

## Decisions

- **Opt-in.** `crawl_external_mode`: `off` (default, today's behavior), `prompt` (outside links wait for review),
  `preapprove_all` (outside links are approved automatically, inside every limit and safety rule).
- **No fetch before approval.** In `prompt` mode the server never crawls, probes or navigates to an unapproved
  outside link. An approved page still loads its own embedded resources (images, styles, scripts, frames) under the
  server's egress rules. That is the whole promise; it is only made once security gates G1–G4 pass.
- **Scope buckets.** `in_scope` (automatic), `same_host_out_of_prefix` (needs approval in `prefix` mode, automatic in
  `host` mode), `external_host` (needs approval). URL/asset exclusions run before a link can enter review.
- **Approve means page + same-host continuation.** Approving an outside page also follows that page's same-host
  links along that branch for the remaining depth; links to new hosts prompt again. Other actions: page only,
  pre-approve host, deny URL, deny host, and approve/pre-approve/deny branch. File nodes have no links, so they only
  offer Approve (`fetch_only`). Links found on a page-only page are recorded as skipped (`unreachable`), not offered
  for review: page only means the crawl does not continue from that page.
- **Depth does not reset at a host boundary.** Seed is depth 0, every link +1, redirects +0 (at most 10 hops). An
  outside page found at depth 3 of 5 has 2 hops left.
- **Grants carry their own depth and authority.** A grant is `(mode, scope, branch root, min depth)`. Depth from one
  grant never combines with continuation authority from another, so a page reached shallowly by a page-only approval
  and deeply by a branch approval cannot expand beyond either.
- **Two kinds of denial.** URL and host denials are global and sticky: bulk or future approvals don't override them,
  only an explicit override does. A branch denial only stops grants flowing out of that branch; a page also reachable
  through an approved path keeps that path's grant. Grants are recomputed to a fixed point after every branch
  denial or undo, so the result doesn't depend on discovery order.
- **Waiting is indefinite and idle.** With nothing approved left to fetch, the crawl parks in `awaiting_review`
  holding no browser, worker or transaction until the user approves more, finishes or stops. Saved pages are
  previewable meanwhile.
- **Per-external-host cap 30** (configurable, `0` = global cap only). A bulk approval past the cap queues up to the
  cap (recommended first, then shallowest, then discovery order) and leaves the rest pending with reason
  `host_budget`; a single approval at the cap is refused with `409 host_budget_reached`. Undo reverts approvals
  that haven't started.
- **Relevance suggestions are advisory only.** Local heuristics always tag boilerplate links (nav, footer, share,
  login) as likely skips, without hiding or denying them. An LLM classifier is opt-in per crawl, uses its own admin
  settings, never approves, and never fetches the destination.
- **Clients.** The web UI and MCP fully control a crawl remotely. The extension forwards the new options, notifies
  when a crawl is waiting, and deep-links to it. The CLI stays local/SSH and has no `prompt` mode.
- **One release.** Engine, API, UI, extension, MCP, classifier and security gates ship together.

## Data model

New columns on `capture_jobs`: `crawl_state` (`NULL` for non-crawl jobs; `submitted`, `crawling`, `cooling_down`,
`awaiting_review`, `paused_restart`, `finalizing`, `completed`, `cancelled`), `worker_lease_id`,
`worker_lease_epoch`, `lease_expires_at`. `crawl_state = 'submitted'` is written with the job row. While waiting,
`status` stays `running` so released clients keep working.

New tables, all cascading from `crawl_sessions`:

- **`crawl_sessions`** (one per crawl run): seed, scope, mode, limits, non-secret capture recipe (only real
  `CaptureConfig` fields; browser sessions stay in memory), root entry and preview readiness, global slot counters,
  `policy_version`, `data_revision`, `classifier_revision`, discovery and context caps, classifier usage, next wakeup.
- **`crawl_nodes`**: one row per request target, `UNIQUE(run_uid, request_key)`. `request_key` is exact origin
  (scheme, host, port) plus normalized path/query; `page_key` (the existing archival key) is a non-unique column used
  only for dedupe and link rewriting. Three separate states: `acquisition_state` (`unfetched`, `queued`,
  `in_progress`, `saved`, `deduped_saved`, `failed`, `redirected`), `review_state` (`auto`, `pending_review`,
  `approved`, `denied`, `finished_skipped`, `cancelled_skipped`) and `skip_reason`. Also scope bucket, immutable
  primary parent and discovery ordinal (stable UI order), branch-denial barrier, budget/attempt counters, produced
  entry, classifier verdict.
- **`crawl_node_grants`**: key `(run_uid, node_id, grant_mode, scope_key, branch_root_node_id)`, `min_depth`
  (smaller wins within the same key; different keys never merge).
- **`crawl_edges`**: link/redirect edges with raw href, anchor text (≤160 B), context snippet (≤240 B, at most two
  per outside target) and DOM zone.
- **`crawl_policies`**: versioned approve/deny rules (job-wide, branch, node; target node/host/prefix/bucket/all
  external; existing-pending or future-and-pending or explicit override).
- **`crawl_origin_state`** (robots and pacing per exact origin), **`crawl_host_budget`** (committed and queued slots
  per normalized host, across schemes and ports), **`crawl_commands`** (idempotency and undo,
  `PRIMARY KEY (run_uid, client_command_id)`, request hash includes the actor), **`crawl_classifier_cache`**.

Reusing an already-saved alias by `page_key` is allowed only for the same exact origin, a recorded redirect, or HTTPS
satisfying HTTP on default ports; never the reverse and never across ports.

Deleting a child entry clears `produced_entry_id`. Deleting the root while the crawl runs is a `409`; once finished,
it deletes the session (and its graph) but keeps the run and job rows.

## Crawl algorithm

`archivr-core` stays synchronous; Tokio is only used for scheduling in the server.

1. **Submit.** Reject at the per-user waiting-crawl limit (10). In one transaction insert the job
   (`crawl_state = 'submitted'`), run, session and seed node with an `in_scope_crawl` grant at depth 0. A dispatcher
   runs at most two crawl workers.
2. **Claim (Tx1).** Compare-and-set the lease (`status = 'running'`, new lease ID, epoch + 1, expiry 90 s) when it is
   free or expired; losers exit without side effects. A heartbeat thread on its own connection renews the lease every
   20 s. If renewal is fenced out, or fails for more than 60 s, it kills the capture subprocess and flags the lease as
   lost. Every later worker write checks lease ID and epoch.
3. **Pick (Tx2).** The queued node with the smallest grant depth (then discovery order) whose origin is ready.
   Mark it in progress, count the attempt and create its run item.
4. **Stage (no write lock).** Check Stop and lease. Fetch robots per origin through the same guards. Resolve
   credentials per destination: outside hosts get no browser session and no global cookie rule, only matching
   URL-pattern rules. Probe with manual redirects; a redirect to an unauthorized host, an HTTPS→HTTP downgrade or a
   port change stops with no request to the target and records a `redirect` edge. Capture with the guarded browser,
   collecting link context even at max depth. Every blob (HTML, favicon, fonts, page media) is published in its own
   short `commit_ingested_blob` transaction before Tx3, each after a lease check.
5. **Commit (Tx3, pure SQL).** On the seed, create the site container and record the root entry. Record the entry,
   artifacts (optional favicon/font rows inside a savepoint), run item and cached bytes. Mark the node saved and move
   its slot from queued to committed. Then expand its links by grant, replacing today's scope-only check in
   `crawl/mod.rs`. Order per edge: hard limits and safety rules; explicit node override; global/host denials and the
   parent's branch barrier; inherited grants and approve policies; otherwise `pending_review`. Bump `data_revision`.
6. **Park or finish (Tx4).** Re-check inside the transaction, so an approval committed meanwhile is never lost:
   - Stop: remaining nodes become `cancelled_skipped`. `stop_reason = "cancelled"`, and the job is completed if
     anything was saved, as today.
   - Ready work: keep the lease and continue.
   - Only cooling-down origins: `cooling_down` with a wakeup timer.
   - Pending review: `awaiting_review`.
   - Otherwise: completed.

   The lease is released in every case except continue. An approval that commits after the release finds no lease
   and dispatches a worker.
7. **GC.** Orphan GC is blocked by any non-crawl job that is pending or running, any crawl holding a lease or in
   `submitted`/`finalizing`, and pending subtitle fetches. A waiting, cooling or paused crawl does not block it.
   Blobs published by a worker that died before Tx3 are ordinary orphans.
8. **Restart.** Non-crawl pending and running jobs fail as today. Durable crawls keep their job and run. Leases are
   cleared, and in-progress nodes are settled (saved if they produced an entry, else retried while attempts < 2).
   Crawls then resume, re-arm their timers, keep waiting, or pause for a browser-session resupply when the queued
   work needs the seed origin's session.

## Limits

| Limit | Value |
| --- | --- |
| Depth / global pages | Existing defaults and caps (3/10, 100/1000) |
| Pages per external host | 30 default, configurable, `0` = global only |
| Links per page | Collector scans up to 5000; 2000 retained after exclusions, in-scope and main content first; omitted count recorded |
| Graph per crawl | 10 000 nodes, 30 000 edges, 2 MiB context text; beyond that, nodes stay reviewable without snippets and the cap is shown |
| Attempts per node | 2 (crash retries) |
| Waiting external crawls per user | 10, enforced at submission |
| Classifier | 25 candidates and 16 KiB per call, 64 KiB response, 30 s; 200 candidates automatic, 40 calls per crawl in total |

## Security gates (block the merge)

- **G1** Pin `single-file-cli` 1.1.49 in the `Dockerfile` to match `flake.nix`; test on the production Node runtime.
- **G2** Rust HTTP: cross-host, downgrade and port-change redirects make no request to the target. Browser sessions
  and global cookie rules never reach outside hosts or survive cross-host redirects. `robots.txt` follows the
  same rules.
- **G3** Browser: HTTP redirects, meta refresh, JS navigation, popups and SingleFile's retry path make no request
  to an unapproved host and never save a `chrome-error://` page. If the stock CLI's retry path can't be guarded,
  ship a small first-party Puppeteer + `single-file-core` runner in Nix and Docker in this release.
- **G4** Egress: Rust HTTP rejects loopback, private, CGNAT, link-local, metadata, ULA and IPv4-mapped addresses
  for both DNS results and IP literals, keeping TLS hostname checks. Chromium goes through a loopback Rust
  HTTP/CONNECT proxy enforcing the same rule, with non-proxied UDP and QUIC disabled and conflicting
  `ARCHIVR_CHROME_ARGS` rejected. An admin allowlist (CIDRs/hosts) permits LAN or Tailnet targets; clients
  can never bypass it.

## Surfaces

- **API.** `POST …/captures` adds `crawl_external_mode`, `crawl_max_pages_per_external_host` and
  `crawl_classify_external`. The job detail adds crawl state, revisions, pending count, root entry, preview
  readiness, session-resupply and cap flags. New routes under `…/capture_jobs/:job_uid/crawl/`:
  - `tree`: paged lineage, buckets and host clusters.
  - `nodes`: the review queue.
  - `nodes/:id`: details, sources and policy provenance.
  - `decisions`: one idempotent command endpoint for approve, deny, bulk, policy, override, undo, classify, finish
    and resume. It authorizes first, replays by command ID, then checks the expected versions.
  - `session`: in-memory session resupply.

  Reads send revision ETags and honor `If-None-Match`. Creator or admin only; read-only tokens can't mutate.
- **Settings.** Classifier provider, model, token and timeout as admin instance settings with `ARCHIVR_CLASSIFIER_*`
  fallbacks registered in `effective_config.rs`.
- **Web.** Crawl options and classifier disclosure in the capture dialog. A **View** button and pending badge on the
  in-progress row. `?job=` routing. Polling backs off on network errors and reports 401/403/404 at once. A
  code-split crawl monitor in the approved depth-column layout:
  - one-row header with limits popover, Columns/Queue, Finish and a menu;
  - hairline depth columns with collapsed ancestor strips and inline host clusters;
  - ✓ ✕ ⋯ on hover and focus;
  - an inspector with a pinned action strip, Undo, and Details/Preview;
  - keyboard triage in the queue;
  - a mobile breadcrumb and bottom sheet.
- **Extension.** Forward the new options through the `core.ts` allowlist, track `crawl_state` and the pending count,
  notify on `awaiting_review`, and open `/?archive=…&job=…`.
- **MCP.** Forward the new options; show the new job fields. `waitForJob` returns early with an actionable summary
  on `awaiting_review` or `paused_restart`. Add `get_crawl_tree_branch`, `list_crawl_review_nodes`,
  `decide_crawl_links` and `classify_crawl_links`.
- **CLI.** `--external-links off|preapprove-all` and `--crawl-max-pages-per-external-host`; `prompt` is refused with
  a pointer to the web UI or MCP.

## Plan

One feature branch, one release. Milestones are internal:

1. **Security foundations (G1–G4):** Docker pin, manual redirects and per-destination credentials, guarded browser
   capture, egress guard and proxy.
2. **Durable engine:** schema, leases and heartbeat, the stage/commit split, grants and denials, pacing, host cap
   and undo, GC guard, restart recovery, CLI flags.
3. **API and classifier:** crawl routes, revisions, idempotency, dispatcher, classifier settings, worker and cache.
4. **Clients and docs:** web monitor, extension, MCP, user guide and configuration docs.
