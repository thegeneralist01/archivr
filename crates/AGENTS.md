# Rust workspace: core, storage, server, CLI

Repo-wide rules are in the root [AGENTS.md](../AGENTS.md). Read the [architecture overview](../docs/architecture/overview.md) before a structural change.

## Architecture & Data Flow

Four crates with a strict ownership split — **core owns truth; storage, CLI and server are adapters**:

- `crates/archivr-core` — domain library: capture orchestration, SQLite schema/CRUD, downloaders, hashing. New archive features start here.
- `crates/archivr-storage` — asynchronous directory/SFTP/S3 backends, ARCHENC1 encryption, read cache/resolver, sync/eviction/cleanup workers and backup/restore. Depends on synchronous core; never the reverse.
- `crates/archivr-server` — Axum HTTP API + auth + static frontend serving.
- `crates/archivr-cli` — clap-based CLI (`archivr` binary): `init`, `archive`, `storage`, `yt-dlp status|update` subcommands; global `--archive <path>` supports scripted use.

Capture flow: locator → `determine_source()` (`crates/archivr-core/src/capture.rs`) routes by platform/shorthand (`yt:`, `x:`, `tweet:` …) → platform downloader (`downloader/ytdlp.rs`, `tweets.rs`, `singlefile.rs`, `http.rs`, `local.rs`) stages into `temp/` → SHA3-256 dedup (`hash.rs`, `downloader/store.rs`) moves blobs to `raw/A/B/HASH.EXT` → rows written to `archivr.sqlite` (runs, entries, artifacts, blobs) → served via `/api/archives/:id/...`. `CaptureConfig` carries per-request toggles (uBlock, reader mode, Freedium mirror, YouTube subtitles, etc.); when `via_freedium` is set, the fetch URL is rewritten through `freedium-mirror.cfd` while the canonical DB URL stays the original locator.

YouTube playlists and channels produce a **parent container entry** with each video captured as a child entry. `downloader/ytdlp.rs` handles the flat-playlist probe (fetching per-video quality metadata before archiving); the multi-video download loop and sync mode (skipping already-archived videos when re-archiving a playlist or channel) live in `capture.rs`. Child order is persisted in `archived_entries.position` (append-only at insert in `database::create_archived_entry`; rewritten only by `database::reorder_child_entries` behind `PUT …/entries/:entry_uid/children/order` (allowed roles = `InstanceSettings::reorder_children_role_bits`, default ADMIN|OWNER, Owner-editable)).

YouTube videos (`Source::YouTubeVideo`: single videos and playlist/channel children; no other platform) also get up
to two subtitle tracks (English + original language, manual over auto, VTT/SRT) in the same yt-dlp call by default.
`CaptureConfig::download_subtitles` (manual `Default` = true) gates it; the API body field `download_subtitles` (absent
= true), the CaptureDialog "Download subtitles" toggle and CLI `archivr archive --no-subtitles` feed it. Files are
archived into `raw/` and registered as `subtitle` artifacts (`crates/archivr-core/src/subtitles.rs`). Subtitle
failures are `eprintln!` warnings, never capture failures.

Web URL captures with `CaptureConfig::crawl` set become crawls (`crates/archivr-core/src/crawl/`): the start page and
its in-scope links are archived breadth-first as children of one `web`/`site` container, reusing
`capture::stage_web_page`/`record_web_page` and the SingleFile link collector. Progress and the Stop request live in
`capture_jobs.notes_json.crawl` (merged with `database::merge_capture_job_notes`, never overwritten); stored pages are
unmodified and `serve_artifact` rewrites their links at serve time. Instance defaults are the `crawl_*` columns of
`instance_settings`.

Archived web pages keep their scripts and run them only in an opaque-origin sandbox: `serve_artifact` serves
`web`/`page` HTML in page mode (`page_view.rs`) with a `sandbox` CSP and view-token (`vt`) URLs for blobs and crawl
links. Never serve archived HTML with `allow-same-origin` together with scripts, and never relax the artifact or blob
CSP without that sandbox.

Capture notes (`entry_note.rs`, `archived_entries.note`, max 4000 trimmed Unicode chars) attach user context to
top-level entries. `CaptureConfig::note` and `perform_text_capture_for_job` write them on the run's root entries via
`database::set_run_root_entry_notes` (so playlists/crawls annotate the container, sync reuses update only when a new
non-empty note is given, and note persistence warnings never fail a capture). `PUT /api/archives/:id/entries/:uid/note`
updates/clears them; `EntryDetail.note`, free-text search, exports, and `summarizer.rs` (`SummaryRequest.note` +
`summary_input_digest`) read them.

Pasted text takes a much shorter path: `perform_text_capture()` (`capture.rs`) skips source detection
and every downloader shell-out — `downloader/text.rs` stages the body under `temp/`, hashes it, and the
blob lands in `raw/` like any other artifact. Entrypoint is
`POST /api/archives/:archive_id/captures/text`. Its body is byte-preserving, its entry has no fabricated
`original_url`, and its normal text preview opens from the entry rail.

LLM summaries are a post-capture, manual-only subsystem: `crates/archivr-core/src/summarizer.rs` behind
`GET`/`POST /api/archives/:archive_id/entries/:entry_uid/summary`, cached in the `entry_summaries`
table per (entry, provider, model, prompt version, input hash). See the [architecture overview](../docs/architecture/overview.md) for the
provider set and the status lifecycle.

Video and audio entries are summarized from their best-ranked `subtitle` artifact reduced to a transcript, not the raw media.
With no usable track on a transcribable entry (YouTube or other video/audio media), the summary POST still returns 202: the row is created `pending` with the placeholder `input_sha256`
`pending-subtitle-fetch`, and the background task fetches subtitles if applicable (`build_summary_input_with_subtitle_fetch` →
`subtitles::fetch_subtitles_for_entry`), writes the real hash, then runs the provider. The order is fixed (user
requirement): archived subtitles → fetched subtitles (yt-dlp sources) → local transcription (`transcriber::transcribe_entry`, only when
the POST body names a `transcribe_engine` and earlier steps gave nothing) → error. If there are still none, the
row fails with `NO_SUBTITLES_SUMMARY_MESSAGE` (or a transcription-specific copy when an engine ran) and no provider is
called.

Standalone transcription (`GET`/`POST /api/archives/:archive_id/entries/:entry_uid/transcription`, tracked in `entry_transcriptions` with startup recovery) lets users transcribe any archived video or audio entry (`primary_media`/`media` artifacts or yt-dlp media URLs) on demand without running a summary; `EntryDetail` exposes `subtitle_tracks`, `latest_transcription`, `transcription_attempt`, and `transcribable` (all gated/redacted for guests). Transcripts are `subtitle` artifacts with `kind: "transcribed"`, `origin: "transcription"`, `engine`, `model`.
Spec + follow-up: [local transcription fallback](../docs/design/2026-10-05-local-transcription-fallback.md).

X thread titles: `POST /api/archives/:archive_id/entries/:entry_uid/thread-title` (`ROLE_USER`, same gate as title
PATCH; body `{provider}`) runs `thread_title::generate_thread_title` synchronously in one blocking task and saves
`Thread about <topic> — @author` via `database::update_entry_title`. Never touches `entry_summaries`.

The requested provider model is the cache identity; a provider-returned resolved model is display attribution.
At startup, pending/running attempts interrupted by shutdown are failed. A regeneration keeps the previous completed
summary visible until its replacement completes; public readers receive completed content only, never diagnostics.

`SummaryBuildOptions` keeps summaries text-only unless `include_images` is set. The input digest includes that flag and
the selected blobs' SHA-256, MIME types, and sizes, so a distinct image selection cannot reuse a text-only cache row.
Candidates are `media` artifacts only: `jpg`/`jpeg`, `png`, `webp`, `gif`, and `avif`, capped at four images, 5 MiB each,
and 12 MiB in aggregate. Anthropic HTTP, OpenAI-compatible HTTP, and Codex support images; Claude CLI does not. The core
remains synchronous: the server puts provider work in its blocking boundary rather than introducing async to
`archivr-core`.

Entry free-text search (`archive::search_entries`) requires every term from `search_index::search_terms` to match metadata,
the latest completed summary's TL;DR/text/tags, or `entry_search_text` of the entry or a direct child. `search_index.rs`
extracts that text (reusing `summarizer::artifact_text_content` and subtitle transcripts); the server's per-archive
background task (`spawn_content_indexer` in `main.rs`) indexes entries whose artifact signature or `INDEX_VERSION` changed,
so new write paths need no reindex hook. `search_index::with_matches` adds the `matches` snippets of the search response.
Pending and failed rows do not match, and a newer pending or failed request does not hide an older completed summary.

Per-archive layout: `.archivr/` (name, store_path, `archivr.sqlite`, optional non-secret `storage.toml`) + the configured store (`raw/` immutable content-addressed blobs, `temp/` local spool, `cache/` disposable read cache). New data never creates `raw_tweets/` or `structured/`; legacy tweet JSON migrates into `raw/` without changing artifact ordering, and new `structured_root_relpath` values are empty. Logical artifact relpaths stay immutable; `blob_locations` owns physical placement, and server/CLI inject the storage-backed core `BlobReader` for remote-capable reads. Server-level auth lives in a **separate** `archivr-auth.sqlite` (users, sessions, API tokens, write-only storage secrets, role bits GUEST=1/USER=2/ADMIN=4/OWNER=8; per-action role masks and per-provider thread-title models live on its `instance_settings` row). See [Storage and recovery](../docs/guide/storage.md) for user configuration and key-loss consequences.

The server mounts multiple archives from a TOML registry (`crates/archivr-server/src/registry.rs`); routes are parameterized by `:archive_id`.


## Commands

```bash
cargo build                        # whole workspace
cargo test --workspace             # all unit tests
cargo test -p archivr-core         # one crate
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release -p archivr-server
cargo run -p archivr-server -- path/to/archivr-server.toml
```

CI runs `cargo fmt --check`, clippy with `-D warnings` and `cargo test --workspace --locked`. Clippy is configured in `[workspace.lints]` of the root `Cargo.toml`; every crate opts in with `[lints] workspace = true`.

## Code Conventions & Common Patterns

- **Errors**: `anyhow::Result<T>` everywhere in core; no custom error enums. The server converts to `ApiError { status, message }` (`routes.rs`) with helpers `not_found`/`bad_request`/`unauthorized`/`forbidden`; any `anyhow` error maps to 500.
- **Async**: Tokio at the server and storage boundaries (backend I/O and background workers). **Core is synchronous** — blocking `reqwest`, subprocess downloaders, sync `rusqlite`, synchronous `BlobReader` trait. Server and CLI inject the storage bridge; don't introduce async or a dependency on `archivr-storage` into core.
- **State**: Axum `AppState { registry, auth_db_path, login_attempts }` via `State` extractor; middleware stack = `setup_guard` (503 until owner exists) → `login_rate_limit` (5/15min per IP) → `security_headers`.
- **Auth extraction**: `AuthUser` implements `FromRequestParts` — session cookie (`session`) or `Authorization: Bearer` token (stored SHA3-256-hashed). Passwords are Argon2. Read-scope Bearer tokens are limited to GET/HEAD/OPTIONS by `token_scope.rs`. Target-aware admin rules (manage, not self, last owner) go through `guards.rs`; don't re-implement them inline. Keep `file://` capture locators limited to staged uploads (`temp/uploads/`) in the API; the CLI is the only place local paths are read directly.
- **Logging**: `eprintln!` with `info:`/`warn:` prefixes. No `tracing`/`log` — don't add structured logging piecemeal.
- **Storage env**: `ARCHIVR_STORAGE_SPOOL_DIR` and `ARCHIVR_STORAGE_CACHE_DIR` override local working/cache paths; `ARCHIVR_STORAGE_GC_GRACE_SECONDS` defaults to 86400, `ARCHIVR_STORAGE_SYNC_CONCURRENCY` to 4, and `ARCHIVR_STORAGE_ALLOW_INSECURE_PERMS` to false. Register changes in effective config's `storage` group. `storage.toml` stores only `env:`/`file:`/server-only `auth_db:` secret references; CLI cannot resolve `auth_db:`. Storage has typed `StorageError` for retry/HTTP classification; core still uses `anyhow`.
- **External tools by env var**: `ARCHIVR_YT_DLP`, `ARCHIVR_DENO`, `ARCHIVR_JS_RUNTIME`, `ARCHIVR_CHROME`, `ARCHIVR_SINGLE_FILE`, `ARCHIVR_TWEET_PYTHON`, `ARCHIVR_TWEET_SCRAPER`, `ARCHIVR_STATIC_DIR`, `ARCHIVR_BIND`, `ARCHIVR_FFMPEG`. Local transcription: `ARCHIVR_TRANSCRIBE_ENGINES` (the gate; unset = off), `ARCHIVR_TRANSCRIBE_TIMEOUT` (default 3600s, whole job), `ARCHIVR_WHISPER_BACKEND` (`whisper_cpp`|`script`) / `ARCHIVR_WHISPER_CLI` / `ARCHIVR_WHISPER_MODEL` / `ARCHIVR_WHISPER_LANGUAGES`, `ARCHIVR_PARAKEET_CLI` / `ARCHIVR_PARAKEET_MODEL` / `ARCHIVR_PARAKEET_LANGUAGES`, `ARCHIVR_PHONON2_CLI` / `ARCHIVR_PHONON2_MODEL`. Downloaders shell out to subprocesses; resolve binaries through these vars. Env helpers (`required_env`, `env_or`, `optional_env`, `env_timeout`, `resolve_cli`) live in `env_config.rs`; bounded subprocesses go through `process::run_with_timeout` (yt-dlp calls keep `ytdlp.rs`'s private runner).
- **yt-dlp is resolved, not just read**: `ARCHIVR_YT_DLP` (set by the flake wrappers) is only the
  *pinned candidate* handed to `resolve_yt_dlp()` (`downloader/ytdlp.rs`), which compares it against a
  self-updated copy in the state dir. `ARCHIVR_YT_DLP_FORCE` (absolute path) bypasses that comparison
  entirely; `archivr yt-dlp status` shows and chooses that forced candidate when it applies; `ARCHIVR_STATE_DIR`
  relocates the state dir. The JS runtime works the same way: `resolve_js_runtime()` (`downloader/js_runtime.rs`)
  picks the newest Deno ≥ 2.3.0 from `ARCHIVR_DENO` and `<state_dir>/deno/deno` (ties → state dir), then PATH;
  `ARCHIVR_JS_RUNTIME=RUNTIME[:ABS_PATH]` forces it. Both caches are `RwLock`s refreshed by `refresh_yt_dlp()` /
  `refresh_js_runtime()` after each successful component install (`ytdlp_tools::update_tools`), so a UI update needs
  no restart; `resolve_js_runtime()` returns an owned `Option<JsRuntime>`. Never cache a resolved path across
  operations. Never spawn bare yt-dlp — build every command with
  `yt_dlp_command()` so the resolver-chosen binary *and* `--js-runtimes` args are applied.
- **LLM summaries by env var**: `ARCHIVR_ANTHROPIC_API_KEY` / `ARCHIVR_ANTHROPIC_URL` / `ARCHIVR_ANTHROPIC_MODEL`, `ARCHIVR_OPENAI_API_KEY` / `ARCHIVR_OPENAI_URL` / `ARCHIVR_OPENAI_MODEL`, `ARCHIVR_CLAUDE_CLI` / `ARCHIVR_CLAUDE_MODEL`, `ARCHIVR_CODEX_CLI` / `ARCHIVR_CODEX_MODEL`, plus `ARCHIVR_SUMMARY_HTTP_TIMEOUT` (default 120s) and `ARCHIVR_SUMMARY_CLI_TIMEOUT` (default 300s). Thread titles use `ARCHIVR_ANTHROPIC_TITLE_MODEL` (default `claude-haiku-4-5`), `ARCHIVR_OPENAI_TITLE_MODEL` (`gpt-4o-mini`), `ARCHIVR_CLAUDE_TITLE_MODEL` (`haiku`), `ARCHIVR_CODEX_TITLE_MODEL` (`gpt-6-luna`, override if unavailable) — never the summary model; `thread_title.rs` reuses provider transports via `summarizer::complete_plain`. The exceptions to env-only config: admins may override the title model per provider (`instance_settings.title_model_{anthropic_http,openai_compatible,claude_cli,codex_cli}`) and the OpenAI-compatible endpoint, API key, and model (`instance_settings.openai_{base_url,api_key,model}`; PATCH `/api/admin/instance-settings` trims, blank clears, rejects overlong or whitespace/control chars; GET returns `title_models.<kind>` and `openai_api_key_set` without exposing keys; `POST /api/admin/openai-models` lists remote models). Precedence instance > `ARCHIVR_*` env > default; the server passes instance values to core as overrides — core never reads the auth DB. Users may persist their preferred summary provider across devices via `users.summary_provider` (`PATCH /api/auth/me`). Same convention as above — never TOML, which also keeps API keys out of anything the archive persists. Summaries are manual-only: nothing in `capture.rs` triggers them. The two CLI vars are optional overrides: unset, `resolve_cli()` auto-discovers well-known absolute installs first (`/opt/homebrew/bin/claude`, `/usr/local/bin/claude`; `/Applications/ChatGPT.app/Contents/Resources/codex`, `/opt/homebrew/bin/codex`, `/usr/local/bin/codex`), then `$HOME/.local/bin/<name>`, then the bare name on PATH — the absolute defaults matter because the ChatGPT desktop app ships `codex` off PATH. Frontend static output is generated; never hand-edit `crates/archivr-server/static/`.
- **CLI providers parse a file, not stdout**: `codex` is invoked as `codex exec --skip-git-repo-check --sandbox read-only --output-last-message <tempfile> -` (prompt on stdin) and the reply is read back from that file — raw stdout carries a runtime header, an echo of the user prompt, and a `tokens used` footer that the JSON extractor will happily mistake for the answer. `--skip-git-repo-check` permits execution outside a trusted git repository and `--sandbox read-only` enforces safety. There is a positional-prompt fallback for older builds that reject `-`. Keep any new CLI provider on the same "give me only the final message" contract.
- **Transcription engines follow the same rule**: whisper.cpp writes `-ovtt`; script engines (Whisper `script`, Parakeet) are run as `<script> --input <wav> --output <vtt> --model <m> [--language xx]` and must write WebVTT to `--output` (optional `<output>.lang`); the only stdout parsed is Phonon-2's documented `--json`, converted to VTT by `phonon_json_to_vtt`. Phonon-2 is English-only, hard-coded. One job at a time (process-wide slot).
- **Log prefixes**: `info:`/`warn:` only. The one exception is the yt-dlp installer's `warning: python3 was not found on PATH …` (`ytdlp_tools.rs`), kept verbatim for byte-identical CLI stderr.
- **Naming (Rust)**: standard snake_case/PascalCase; visibility and roles are bitflag `u32`s, not enums.

## Important Files

- `crates/archivr-server/src/main.rs` — server bootstrap: config load, archive mounting, auth DB init, stalled-job recovery (running → failed on startup), X Article title backfill (`capture::backfill_x_article_titles`; idempotent, startup only — CLI-only installs never run it).
- `crates/archivr-server/src/routes.rs` — HTTP router and most handlers; grep here first for API work. Newer account/admin/job handlers live in the modules below, but their routes are still registered in this file's router.
- `crates/archivr-server/src/admin_users.rs` — admin user delete and status, role CRUD (`/api/admin/roles`), and user role assignment.
- `crates/archivr-server/src/credentials.rs` — own sessions (`/api/auth/sessions`), API token scope/expiry, admin password reset and per-user session/token revocation.
- `crates/archivr-server/src/guards.rs` — `ensure_can_manage`, `ensure_not_self`, `ensure_not_last_owner` shared by the admin and credential handlers.
- `crates/archivr-server/src/token_scope.rs` — middleware that enforces read-scope tokens (GET/HEAD/OPTIONS only).
- `crates/archivr-server/src/jobs.rs` — capture job list and detail (`created_by` filter, `items_truncated` at 200 items), with the `created_by` visibility rule.
- `crates/archivr-server/src/effective_config.rs` — `GET /api/admin/effective-config`, the `ENV_VARS` registry and its drift test, and `GET /api/archives/:id/info`.
- `crates/archivr-server/src/entry_access.rs` — router tests for entry visibility. Every handler that takes an entry uid (or a blob sha) must call `routes::ensure_entry_visible` (or `database::caller_can_access_blob`) so a hidden entry answers 404 like a missing one.
- `crates/archivr-server/src/test_support.rs` — shared test helpers (router, auth DB and user/session setup) for the `oneshot` tests.
- `crates/archivr-core/src/capture.rs` — `perform_capture()`, `Source` enum, shorthand parsing; tweet titles prefer an X Article's `article.title` (`<title> — @handle`).
- `crates/archivr-core/src/downloader/ytdlp.rs` — every yt-dlp shell-out (playlist/channel probe and download, sync mode, subtitle planning/args/staging, the combined media+subtitle call with its media-only retry, and the subtitles-only `download_subtitles`) **plus** the binary resolver: `resolve_yt_dlp()`, `state_dir()`, `probe_version()`.
- `crates/archivr-core/src/subtitles.rs` — `subtitle` artifacts: archive/register (deduped per entry+blob), `subtitle_to_transcript()` (VTT/SRT reduction, rolling-caption dedup), `subtitle_track_rank()`, and summary-time `fetch_subtitles_for_entry()`.
- `crates/archivr-core/src/downloader/text.rs` — pasted-text staging + hashing (`save()` → `StagedText`); accepts only `text/plain` and `text/markdown`.
- `crates/archivr-core/src/search_index.rs` — content search: `entry_search_text`/`entry_search_index` upkeep (`index_pending`, `pending_entry_ids`), term parsing and `LIKE` escaping, summary text SQL, match snippets (`with_matches`). The page bridge's `archivr:highlight` handler lives in `page_view.rs` `BRIDGE_SCRIPT`.
- `crates/archivr-core/src/summarizer.rs` — the `SummaryProvider` trait and its four implementations (Anthropic HTTP, OpenAI-compatible HTTP, `claude` CLI, `codex` CLI), `PROMPT_VERSION`, `resolve_cli()`, prompt assembly, `build_summary_input()` (artifact selection + HTML/text/JSON reduction; video and audio entries via subtitle transcript), `build_summary_input_with_subtitle_fetch()`, and the no-subtitles error/copy.
- `crates/archivr-core/src/transcriber.rs` — local transcription: engine config from env (`transcriber_from_env`, `available_transcribers`), whisper.cpp/script/Phonon-2 adapters, audio acquisition + ffmpeg, the process-wide job slot, `transcribe_entry`, user-facing error copy.
- `crates/archivr-core/src/process.rs` — `run_with_timeout` (kill on deadline, stderr tail) and the `ProcessTimedOut` sentinel; also backs summarizer `run_cli`.
- `crates/archivr-core/src/env_config.rs` — shared `ARCHIVR_*` env helpers (`required_env`, `env_or`, `optional_env`, `env_timeout`, `resolve_cli`).
- `crates/archivr-core/src/thread_title.rs` — thread-title prompt, topic sanitization, `Thread about … — @author` format, per-provider title model via `resolve_title_model` (precedence: instance setting `instance_settings.title_model_<kind>` passed in by the server > `ARCHIVR_*_TITLE_MODEL` > cheap default; core never reads the auth DB).
- `crates/archivr-core/src/downloader/ytdlp_tools.rs` — yt-dlp + Deno update orchestration (`update_tools`, `install_yt_dlp`) and the status model (`tools_status`), shared by `archivr yt-dlp` and `/api/admin/yt-dlp[/update]`.
- `crates/archivr-core/src/downloader/js_runtime.rs` — JS runtime for yt-dlp: `ARCHIVR_JS_RUNTIME` parsing, `DenoVersion`, `deno_candidates()`, `JsRuntimeRole` + `resolve_js_runtime_with_role()` (uncached; reports the winning slot so `status` stars exactly one row), `resolve_js_runtime()` (cached `RwLock`, owned clone, warns per resolution), `refresh_js_runtime()` and `js_runtime_args()`.
- `crates/archivr-cli/src/main.rs` — CLI entry point; `archivr yt-dlp update|status` is a thin renderer over core `ytdlp_tools`.
- `crates/archivr-core/src/downloader/deno_install.rs` — Deno release lookup, per-platform asset, staged + `--version`-verified atomic install into `<state_dir>/deno/deno`.
- `.github/workflows/update-ytdlp.yml` — weekly (`0 6 * * 1`) + manual auto-bump of the `flake.nix` yt-dlp pin.
- `crates/archivr-core/src/database.rs` — single source of truth for all SQLite schema and queries (both archive and auth DBs).
- `crates/archivr-core/src/store_transfer/` — whole-store `archivr-store` ZIP export/import, import policies (dates, collections, tags, visibility, entry IDs), and the shared bundle model. Import jobs and import-only SQL helpers live in `database/store_transfer.rs`.
- `crates/archivr-server/src/store_transfer.rs` — admin-only store export download, multipart import, direct remote pull, and import job status/list routes. Jobs are durable in `store_transfer_jobs` and recovered as failed at startup.

## Runtime and tooling

- **Rust edition 2024** (root `Cargo.toml`); shared deps live in `[workspace.dependencies]` — add new deps there and reference with `workspace = true`.
- Runtime binaries the app expects on PATH or via env vars: `yt-dlp`, Deno (≥ 2.3.0, YouTube challenge solving), Chromium, `single-file` (Node), Python 3 with `twitter-api-client`, `ffmpeg`. `nix develop` provides the dev subset.
- **yt-dlp is pinned to a specific GitHub release** in the `ytDlp` derivation in `flake.nix` (zipapp
  fetched from `github.com/yt-dlp/yt-dlp/releases`, wrapped with `python312` + `ffmpeg`) — not taken
  from nixpkgs. Both the `archivr` and `archivr-server` wrappers set `ARCHIVR_YT_DLP` from it. Three
  ways to bump: the weekly `Update yt-dlp` workflow (automatic PR), `archivr yt-dlp update`
  (per-machine, into the state dir), or editing the three fields of the `ytDlp` block by hand. Which
  binary actually runs is decided at runtime by `resolve_yt_dlp()` in `downloader/ytdlp.rs`; use
  `archivr yt-dlp status` to see the candidates and the winner.
- **Deno** comes from nixpkgs `pkgs.deno` in both wrappers (`ARCHIVR_DENO`, also on their PATH) and the devShell.
  The `Dockerfile` pins Deno 2.9.7 with a sha256 per arch — no auto-bump; change version and both hashes together.
  Docker installs yt-dlp via pip as `"yt-dlp[default]==<version>"`; the `[default]` extra pulls `yt-dlp-ejs`
  (the challenge solver) — dropping it brings back YouTube 403s even with Deno. The weekly `Update yt-dlp`
  workflow only bumps `flake.nix`, never the Dockerfile pin. Docker sets `ARCHIVR_STATE_DIR=/data/archivr-state`
  (on the persistent `/data` volume) so in-container `archivr yt-dlp update` survives restarts. On NixOS
  without `programs.nix-ld` the upstream Deno can't execute: `install_deno` (`archivr-core/src/downloader/deno_install.rs`)
  detects the spawn `NotFound`, skips, and keeps the pinned `ARCHIVR_DENO` if it is usable (≥ 2.3.0) —
  reported as ok, not a failure (exit 0 unless yt-dlp itself failed); with no usable pin it errors.

## Testing

- **Rust**: unit tests only, in `#[cfg(test)]` modules inside source files (e.g. `capture.rs`, `database.rs`, `registry.rs`, `routes.rs`, `hash.rs`, and newer: `summarizer.rs` — 53 tests over provider construction, CLI/env resolution, output extraction, HTML/text/JSON input reduction, tweet-thread joining, YouTube subtitle selection/digest/no-subtitles errors and the transcription fallback order; `downloader/ytdlp.rs` — tests covering resolver priority and refresh, version tie-breaking, `yt_dlp_command_with` args, subtitle planning, argument construction, staging, the media-only retry decision and the timeout runner; `downloader/js_runtime.rs` — runtime spec parsing, Deno version parsing, candidate priority/ties/minimum version and the winning role, PATH fallback via `resolve_js_runtime_with_path` (never mutate the process `PATH`), refresh and `--js-runtimes` args; `downloader/deno_install.rs` — 7 tests: asset selection, release parsing and `verify_staged` (version mismatch, the "cannot execute" case); `downloader/ytdlp_tools.rs` — 2; `subtitles.rs` — 13 tests over VTT/SRT reduction, rolling-caption dedup, track ranking and artifact dedup; `transcriber.rs` — 40 (env config, argument builders, Phonon JSON → VTT against a real sample, language gating, end-to-end with fake engines); `process.rs` — 5; `env_config.rs` — 2; `thread_title.rs` — 8). Test locks: tests that set resolver env vars take `downloader::RESOLVER_ENV_LOCK` and call `refresh_*()` on cleanup so the cache never points into a deleted tempdir; tests that set transcription env vars or run `transcribe_entry` (including `summarizer.rs`'s fallback tests) take `transcriber::TRANSCRIBE_TEST_LOCK`; `summarizer.rs` and `env_config.rs` provider-env tests use their module-local `ENV_LOCK`. Tests that exec a freshly written script write it to a fresh path and wait out ETXTBSY first (`fake_deno`/`deno_install::tests::write_script` in core, `write_script` in the CLI). No `tests/` integration dir. Server `oneshot` tests share their helpers in `crates/archivr-server/src/test_support.rs` (router, auth DB, owner/admin/user/guest session fixtures, API token setup); reuse those rather than copying setup code. Patterns: `tempfile` for scratch archives, config round-trip assertions, regex/parser validation. Run `cargo test` or `cargo test -p <crate>`.
- **Env var registry**: when you add an `ARCHIVR_*` env var, add it to `ENV_VARS` in `crates/archivr-server/src/effective_config.rs` (name, group, description, secret flag, default). `GET /api/admin/effective-config` serves that table (secrets as `set` only, URLs without userinfo/query), and a drift test greps every crate's `src/**/*.rs` for `"ARCHIVR_*"` literals and fails on any missing entry (test-only `ARCHIVR_TEST_*` names are ignored).
- Manual smoke test for server changes: build the web UI (`bun run build` in `apps/web`), `cargo run -p archivr-server -- <config.toml>`, exercise `/api/*`.
