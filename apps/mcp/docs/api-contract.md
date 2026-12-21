> **Status: Contract.** The authoritative copy is the [MCP API extensions spec](../../../docs/design/2026-10-08-mcp-api-extensions.md)
> (status "Contract", exact JSON field names, status codes and limits). This file is the working copy the MCP tool
> modules are built against. Where the two disagree, the spec wins; update `../src/client/schemas.ts` to match it.
>
> Response shapes the client must parse, as implemented in archivr PR #40 (merged as `3b748fb`).
> Where the implementation differs from the spec, the client parses these shapes:
>
> - `DELETE /api/admin/roles/:slug` returns 200 with a body `{"slug","users_affected","reorder_mask_cleared"}`, not an empty body.
> - Effective config is flat: `env_vars`, `summary_providers`, `title_models`, `transcription_engines`, `extensions`, `server`.
> - Archive info (`GET /api/archives/:id/info`) also returns `name`, `child_entry_count` and `db_bytes`, beyond the fields listed in the archivr spec.
> - Read-scope requests that are not GET, HEAD or OPTIONS get 403 with the body text `read-only token`.

# Archivr API extensions (the contract)

Errors `{"error": msg}`; 401 unauth, 403 role/ownership, 404 missing, 409 state conflict, 400 validation.

**Conditional reads and entry pagination:** hot JSON `GET` responses carry a strong `ETag`, `Cache-Control: private, no-cache` and `Vary: Cookie, Authorization`; send `If-None-Match` to get `304 Not Modified` with no body. `GET /api/archives/:id/entries` accepts optional `limit` and `offset` query parameters and always returns `X-Total-Count`; without `limit`/`offset` it still returns the full JSON array for older clients. Pagination applies after visibility filtering.

**Shared guards** (new `archivr-server/src/guards.rs`):
- `ensure_can_manage`: OWNER bit required if target has OWNER **or ADMIN** (strict rule).
- `ensure_not_self`.
- `ensure_not_last_owner`: counts *active* owners.

| # | Endpoint | Role | Notes |
|---|---|---|---|
| U1 | `DELETE /api/admin/users/:uid` | ADMIN + guards | tx: NULL `user_roles.assigned_by_user_id` first (FK has no ON DELETE), then delete; rest cascades |
| U2 | `POST /api/admin/users/:uid/password` `{new_password>=8, revoke_tokens?}` | ADMIN + guards | always invalidates sessions |
| U3 | `DELETE /api/admin/users/:uid/sessions` | ADMIN + guards | |
| U4/U5 | `GET /api/admin/users/:uid/tokens`, `DELETE …/tokens/:token_uid` | ADMIN + guards | |
| R1 | `PATCH /api/admin/roles/:slug` `{name}` | ADMIN | custom roles only; slug immutable |
| R2 | `DELETE /api/admin/roles/:slug` | OWNER | tx: delete `user_roles`, invalidate holders' sessions, clear bit from `reorder_children_role_bits` |
| S1-S3 | `GET /api/auth/sessions`, `DELETE …/sessions/:handle`, `DELETE …/sessions` | own | `session_handle` = first 16 hex of `hash_token(session_uid)`. **`session_uid` is the cookie value and is never returned** |
| T1/T2 | extend `POST/GET /api/auth/tokens` | own | adds `expires_in_days`, `scope: full\|read`; returns `expires_at`, `last_used_at`, `scope` |
| M1 | `GET /api/auth/me` | any | additive: `user_uid`, `roles[]` |
| J1 | `GET /api/archives/:id/capture_jobs?status&limit&offset&created_by` | USER | own jobs only; ADMIN all; NULL-owner rows admin-only |
| J2 | extend `GET …/capture_jobs/:uid` | USER | adds `entry_uids`, `items[]` (from `archive_run_items.produced_entry_id`); non-owner non-admin gets 404 |
| J3 | `GET …/runs` | auth | **filter by access**: visible if admin, or caller created the job, or caller can see ≥1 produced entry (reuse the existing entry-visibility/collection filter). Pre-migration runs follow entry access |
| I1 | `GET /api/archives/:id/info` | ADMIN | counts and sizes only, no filesystem paths |
| I2 | `GET /api/admin/effective-config` | ADMIN | new `effective_config.rs` with static `ENV_VARS` table (name, group, description, secret, default). Secrets show `set` only; URLs lose userinfo/query. Reuses `thread_title::resolve_title_model`, `summarizer::provider_from_env`. Drift unit test greps `ARCHIVR_*` literals across crates |

**Hardening of existing endpoints** (found during design):
- `PATCH …/users/:uid/status`: guards; cannot disable self or last owner.
- `POST/DELETE …/users/:uid/roles`: granting `owner` or `admin` needs OWNER; unknown slug → 404 (currently 500); last-owner removal → 409 (currently 500).
- `capture_handler` accepts any `file://` locator, so a USER can capture `/etc/passwd` and read it back. Fix: `file://` allowed only for staged uploads (400 otherwise). CLI unaffected.
- Bearer auth never calls `touch_token`, so `last_used_at` is always NULL. Call it, throttled to 60 s.
- `patch_me`: enforce min password length 8, invalidate other sessions.
- `GET /api/archives` is unauthenticated and returns `archive_path`. Redact it for non-admins (check the frontend doesn't depend on it).
- **Read-scope tokens**: `api_tokens.scope` column + `token_scope.rs` middleware, so Bearer requests from `read` tokens get 403 on non-GET/HEAD.

**Migrations** follow the existing convention (no version table): `let _ = ALTER TABLE … ADD COLUMN` inside `initialize_schema` / `initialize_auth_schema`.
- `capture_jobs.created_by TEXT` (auth `user_uid`, plus index).
- `api_tokens.scope TEXT NOT NULL DEFAULT 'full'`.
- Add a migration test per column (legacy table, init twice).

**Not proposed (YAGNI):** entry metadata edit beyond title (`visibility` column is vestigial; real visibility is collection membership), job cancel, server-side entry pagination, frontend/UI updates, admin edit of email/display name.

**Tests** (follow the `oneshot` style in `routes.rs` `mod tests`; new helpers in `test_support.rs`): for every endpoint test guest 401, USER 403, ADMIN OK, ADMIN-vs-OWNER and ADMIN-vs-ADMIN 403, self 409, last-owner 409. Plus regressions: user delete after assigning roles, `session_uid` never in a response, secret canary absent from effective-config, back-dated `expires_at` → 401, read-scope token 403 on POST, job and run scoping, `file:///etc/hosts` → 400.

## Remote and tiered storage

Storage payloads and permissions follow [remote storage §13](../../../docs/design/2026-12-19-remote-storage.md#13-api-payloads-binding-contract-for-server-web-ui-and-mcp).
The MCP exposes admin status and sync/backup/scrub/reconcile actions, plus entry placement to callers who can read
the entry. Storage actions return numeric `storage_jobs.id` values, separate from capture jobs.
Blob cleanup keeps its legacy fields while adding grace and queued/pending remote deletion counts; older response
shapes remain accepted. `structured_root_relpath` may be empty for new entries.
Backend CRUD, secrets and encryption initialization are intentionally not MCP tools; use Settings → Storage.

## External-link crawls (design 2026-12-20)

Authoritative: [External links in crawls](../../../docs/design/2026-12-20-external-crawl.md). `POST …/captures` adds
`crawl_external_mode` (`off`|`prompt`|`preapprove_all`), `crawl_max_pages_per_external_host` (0–1000) and
`crawl_classify_external` (bool; 400 without a configured classifier; 409 `too_many_waiting_crawls` at 10 waiting
external crawls per user). `GET …/capture_jobs/:uid` adds `crawl` (state, mode, limits, counts, root entry, preview and
session flags, classifier usage, `revisions {data, policy, classifier}`) and `notes_json.crawl` adds `state`,
`external_mode`, `pending_review`, `queued`, `saved`, `denied`, `root_entry_uid`, `preview_ready`,
`needs_session_resupply`. A waiting crawl keeps `status: "running"` with `crawl.state` `awaiting_review` or
`paused_restart`.

Under `…/capture_jobs/:uid/crawl/` (creator or admin, else 404): `GET tree` (`parent`, `node_limit`, `host_limit`,
`node_cursor`, `host_cursor`, `host_q`), `GET nodes` (`parent`, `host`, `review_state`, `scope_bucket`, `verdict`, `q`,
`sort`, `limit`, `cursor`), `GET nodes/:id`, `POST decisions` and `POST session`. Decisions take
`{client_command_id, expected_policy_version, expected_classifier_revision?, action, ...params}` and return
`{command_id, policy_version, data_revision, queued_count, deferred_by_host_cap_count, deferred_node_ids, denied_count,
reverted_count, already_started_count, undo_available}`; a replay of the same id and payload returns the same body.
Errors carry `{"error", "code"}`; 409 codes `stale_policy_version`, `stale_classifier_revision`,
`host_budget_reached`, `command_conflict`, `crawl_finished`, 400 `invalid_command`. The MCP keeps `code` on
`ArchivrApiError` and appends it to error text. `nodes/:id` and `session` have no MCP tool: node sources and context
snippets stay in the web UI, and a browser session cannot come from an agent.

## Store transfer (design 2026-12-21)

Whole-store export/import endpoints follow [store transfer](../../../docs/design/2026-12-21-store-transfer.md).
All are ADMIN on the destination (and source for export). `GET /api/archives/:id/store/export` streams an
`archivr-store` ZIP (`application/zip`); `POST /api/archives/:id/store/import` is multipart with `options` JSON and
`file` ZIP; `POST /api/archives/:id/store/import/remote` takes `{source_url, source_archive_id, source_token?,
options}` and pulls from another instance; `GET /api/archives/:id/store/import_jobs[/{job_uid}]` returns
`{job_uid, kind, status, stage, error, report, created_at, updated_at, finished_at}`. Imports return `202
{job_uid}` (a store import job, not a capture job). The MCP exposes `export_store`, `import_store` and
`store_import_status` in the admin toolset; `import_store_remote` is in the opt-in `credentials` toolset because it
takes a source API token.

## Entry exports (Archivr PR #42)

`GET /api/archives/:id/export` accepts comma-separated `entries` (1–100 entry UIDs), `format=html|markdown`, `layout=together|separate` (default `together`), and `credit=true|false` (default `true`). It requires an authenticated user and works with a read-scope token. The response is always `application/zip`, including a single Markdown entry: the ZIP holds the document and accompanying assets. The MCP tool calls the `together` layout `combined` and saves the response locally, so its MCP annotation is `write` even though its HTTP request is GET.

## Agent-written and hand-edited summaries

`PUT /api/archives/:archive_id/entries/:entry_uid/summary`

Inserts a new completed summary row without going through the provider pipeline. The newest completed row becomes the displayed summary; earlier rows are retained and remain in `entry_summaries`.

**Request body**

```json
{
  "kind": "agent" | "manual",
  "tldr": "string (optional, default '')",
  "summary": "string (required)",
  "tags": ["string", ...] (optional, default []),
  "model": "string (optional, agent only)"
}
```

**Validation rules (enforced server-side; MCP zod mirrors them)**
- `kind`: must be `"agent"` or `"manual"`. Any provider kind (`"anthropic_http"` etc.) → 400.
- `tldr`: trimmed; empty allowed; no control characters; max 300 Unicode scalar values.
- `summary`: trimmed; must not be empty; control characters other than `\n`, `\r`, `\t` rejected; max 20 000 characters.
- `tags`: each tag trimmed and lowercased; empty tags silently dropped; deduped first-seen; no control characters; max 50 characters per tag; max 10 tags after dedupe.
- `model`: trimmed; optional; empty/absent → stored as `''` / NULL; no control characters; max 100 characters. `model` is accepted only when `kind == "agent"`; passing it with `kind == "manual"` → 400.

**Row attribution** (the `entry_summaries` columns written)
| Column | Value |
|---|---|
| `provider_kind` | `"agent"` or `"manual"` |
| `provider_model` | model label or `''` |
| `resolved_model` | model label or NULL |
| `prompt_version` | `"external"` |
| `input_sha256` | `"external"` |
| `status` | `"completed"` |
| `created_at = updated_at = completed_at` | server timestamp |

**Status codes**
| Code | Meaning |
|---|---|
| 201 | Created; body is the full `EntrySummaryRecord` JSON |
| 400 | Validation failure (bad kind, bad field value, model with manual) |
| 401 | Not authenticated |
| 403 | Insufficient role (requires USER) or read-scope token |
| 404 | Archive or entry not found (hidden entries return 404) |
| 409 | `{"error":"no summary to edit"}` — `kind:"manual"` and the entry has no completed summary yet |

**Notes**
- A read-scope Bearer token gets 403 (blocked by `token_scope.rs` for all non-GET/HEAD methods).
- A provider generation running concurrently will supersede this row when it completes; that is the existing regeneration semantics.
- Entry free-text search includes `summary_text` from the latest completed row, so the row is immediately searchable after the 201 response.
- `"agent"` and `"manual"` are **not** added to `summarizer::PROVIDER_KINDS`; `POST …/summary` cannot request them.
