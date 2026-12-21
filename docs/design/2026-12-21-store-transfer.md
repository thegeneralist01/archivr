# Store-to-store export and import

**Date:** 2026-12-21  
**Status:** Implemented

## Problem

Archivr could export selected entries as shareable HTML or Markdown, and storage backups could restore a whole SQLite snapshot plus remote blob placement to a fresh machine, but there was no way to move an archive's entries, artifacts, tags, collections, notes, summaries and run history into another Archivr instance. Moving between machines needed either copying an entire archive directory with all storage configuration or recreating metadata by hand. Users also need explicit control over entry dates and collections when importing into an instance that already has data.

## Design

### 1. Bundle format

`archivr-core::store_transfer` defines a ZIP bundle with:

- `manifest.json` — `format: "archivr-store"`, `version: 1`, `exported_at`, source archive UID/name and counts.
- `metadata.json` — entries, source identities, artifacts, tags and assignments, collections and memberships, runs and run items, completed summaries, completed transcriptions, blob records and legacy file records.
- `blobs/<sha3-256>` — every referenced content-addressed blob, stored without compression.
- `files/<sha3-256>` — legacy blobless artifact files, stored without compression.

Entry references use `entry_uid` (never source integer row IDs). Runs are keyed by `run_uid`; tags by `full_path`; collections by `collection_uid` plus slug metadata. Export queries run in one SQLite read transaction so the metadata is a consistent snapshot. Blob bytes are read through the injected `BlobReader`, so remote-only blobs are materialized from storage during export.

### 2. Import policies

`ImportOptions` is shared by the REST API, CLI and web UI:

| Field | Values | Behavior |
| --- | --- | --- |
| `dates` | `preserve` (default), `now` | `preserve` keeps `archived_at`, collection `added_at` and run timestamps. `now` stamps imported entries, collection memberships and runs with the import time. `original_published_at` always keeps the content publication date. |
| `collections` | `new` (default), `merge` | `new` recreates source collections as new collections, suffixing slugs (`-2`, `-3`, …) on collision. `merge` maps by slug into existing collections and creates missing ones. `_default_` always maps to the destination default collection. |
| `tags` | `merge` (default), `skip` | `merge` creates missing tag paths and assigns them. `skip` leaves the destination taxonomy untouched. |
| `visibility` | `preserve` (default), `private` | `preserve` keeps entry visibility and collection membership bits. `private` forces entry visibility `private`, membership bits `0`, and new collections to `default_visibility_bits = 0` with `requires_auth = true`. |
| `ids` | `preserve` (default), `new` | `preserve` keeps source entry UIDs; an existing UID skips that entry (and its artifacts, tags, memberships, summaries and transcriptions), making re-import idempotent. `new` assigns fresh entry UIDs and always creates entries. |

`_default_` membership is always present for imported entries. Empty source tags are created only when at least one entry is imported, so an all-skipped re-import does not duplicate taxonomy.

### 3. Blob and artifact handling

Import extracts each blob to a temporary spool file, verifies its size and SHA3-256 digest, and calls `ingest::ingest_file_verified`, which checks the digest before moving the file into the content-addressed store. If the manifest carries a digest from the pre-raw-byte hashing bug (SHA3-256 of `String::from_utf8_lossy`), import recomputes that legacy digest, accepts the blob only when it matches, and stores it under the canonical raw-byte SHA3-256 digest; genuinely corrupt blobs still abort. Existing destination blobs are reused by digest; their canonical `raw_relpath` and metadata win. Blob-backed artifacts use the destination blob's canonical relpath. Legacy blobless artifacts keep their relative path after traversal and symlink checks; an existing file with different content aborts the import.

Import writes blobs first (each ingest commits its own placement) and then applies all metadata in one `BEGIN IMMEDIATE` transaction. A failed metadata step leaves unreferenced blobs for normal orphan cleanup but never partial entries. `cached_bytes` is recomputed for imported entries and every destination entry sharing an imported blob.

### 4. Runs, summaries and exclusions

Run history and run items are imported for runs referenced by imported entries. With `ids=preserve`, existing runs/items with the same UID are reused; with `ids=new`, new run/item UIDs are generated. Completed summaries and completed transcriptions are copied; pending, running and failed attempts are skipped. Search indexes are derived data and are rebuilt by the server's content indexer.

Not included in a bundle: users/passwords/sessions/API tokens, storage backend configuration and secrets, encryption keys, capture jobs, crawl graphs, instance settings, and derived search index rows. Imported entries are attributed to the destination archive's local default user. Each archive keeps its own `archive_uid`; the source UID is informational in the manifest.

### 5. HTTP and direct transfer

All endpoints require `ROLE_ADMIN` on the destination (and source for export):

| Method | Path | Purpose |
| --- | --- | --- |
| `GET` | `/api/archives/{id}/store/export` | Stream the whole-store ZIP. |
| `POST` | `/api/archives/{id}/store/import` | Multipart upload: `options` JSON field and `file` ZIP field. Returns `202 {job_uid}`. |
| `POST` | `/api/archives/{id}/store/import/remote` | Pull from another instance: `{source_url, source_archive_id, source_token?, options}`. Returns `202 {job_uid}`. |
| `GET` | `/api/archives/{id}/store/import_jobs/{job_uid}` | Job status, stage, error and report. |
| `GET` | `/api/archives/{id}/store/import_jobs` | Recent import jobs (`limit` 1–100). |

Imports are durable jobs in `store_transfer_jobs` (pending/running/completed/failed) so uploads and long imports can be polled. Startup recovery marks interrupted jobs failed. Direct transfer is destination-initiated: the destination fetches `{source_url}/api/archives/{source_archive_id}/store/export` with `Authorization: Bearer <source_token>`. The source endpoint is the same export endpoint used for downloads, so a read-scope admin API token is sufficient. The token is used once in memory and never stored in the job row or error text. `source_url` must be `http` or `https`; archive IDs are validated and URL-encoded. Uploads/downloads stream to spool directories; bundles are built in a temp directory and removed after streaming or import.

The web UI adds Settings → **Transfer** for admins (export download, file upload and direct pull with all options). The CLI adds `archivr transfer export` and `archivr transfer import` with matching flags. The extension is a capture surface and has no transfer UI.

## Verification

- Core round-trip test: entries, parent/child order, blobs, legacy blobless files, tags, collections, notes, summaries, run history and idempotent re-import.
- Policy tests: preserve vs `now` dates; collection `new` unique slugs vs `merge` by slug; visibility `private`; `ids=new` blob reuse; path-traversal rejection.
- Server tests: admin gating, multipart upload job completion, direct remote pull from a second test server with a read-scope token, and remote error redaction.
- Web tests: default options and export URL; CLI compiles with transfer subcommands.
