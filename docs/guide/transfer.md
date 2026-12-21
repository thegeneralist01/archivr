# Moving an archive between instances

Archivr can export an entire archive as an `archivr-store` ZIP and import it into another Archivr instance. There are two paths:

1. **Offline (file/ZIP):** download the bundle from the source instance, move the file however you like, then upload it on the destination.
2. **Direct instance-to-instance:** the destination instance fetches the bundle from the source instance over HTTP and imports it in one job.

Both paths use the same bundle and the same import options. Export and import require the **admin** role (the owner account includes it).

## Exporting

- **Web UI:** Settings → **Transfer** → **Download store bundle**.
- **CLI:** `archivr transfer export --output-dir ./bundles` (or `--archive /path/to/archive`).
- **REST:** `GET /api/archives/{archive_id}/store/export` with an admin session cookie or API token.

The ZIP contains entries, artifacts, blobs, legacy files, tags, collections, notes, completed summaries and transcriptions, and run history. It does **not** contain accounts, passwords, API tokens, storage backend settings or secrets, encryption keys, capture jobs, crawl graphs, or derived search indexes. The source archive keeps its own archive ID; importing does not overwrite the destination's archive identity.

Remote-only blobs are fetched from the source's configured storage backend during export. Export builds the ZIP in the archive spool directory before streaming, so the source needs free spool space for the bundle.

## Importing a bundle file

On the destination:

1. Open Settings → **Transfer**.
2. Choose **Upload bundle**.
3. Select the `archivr-store` ZIP.
4. Pick the import options below and click **Import bundle**.
5. The server returns a job ID and imports in the background. The page polls the job and refreshes entries, collections, tags and runs when it completes.

CLI equivalent:

```sh
archivr transfer import ./archivr-store-personal.zip \
  --dates preserve \
  --collections new \
  --tags merge \
  --visibility preserve \
  --ids preserve
```

The CLI prints a summary and exits non-zero if the bundle is invalid or the import fails. The web UI and HTTP API return a job record; use `GET /api/archives/{archive_id}/store/import_jobs/{job_uid}` to follow it.

## Importing directly from another instance

On the destination instance:

1. On the **source** instance, create an API token for an admin/owner account. A read-scope token is enough because export is a GET.
2. On the destination, open Settings → **Transfer** → **From another Archivr instance**.
3. Enter the source URL (for example `https://archivr-a.example`), the source archive ID (as configured in the source server's TOML registry), and the token.
4. Pick the import options and click **Pull and import**.

The destination server calls `GET {source_url}/api/archives/{source_archive_id}/store/export` with the bearer token, downloads the ZIP to its spool directory, and runs the same import job. The token is held in memory for that request only; it is not saved in the job record, logs, or report. Use HTTPS when the two instances are not on a trusted network.

The source URL must use `http` or `https`. If the source is behind a reverse proxy with a path prefix, include the prefix in the URL. A redirect chain is followed up to five hops.

## Import options

| Option | Choices | Effect |
| --- | --- | --- |
| **Entry dates** | `preserve` (default), `now` | `preserve` keeps each entry's original `archived_at`, collection `added_at`, and run timestamps. `now` stamps imported entries, collection memberships and runs with the import time. The content's `original_published_at` is always kept. |
| **Collections** | `new` (default), `merge` | `new` recreates source collections as new collections; if a slug already exists, the new collection gets a suffix (`-2`, `-3`, …). `merge` adds entries to existing destination collections with the same slug and creates any missing collections. The destination's default collection always receives every imported entry. |
| **Tags** | `merge` (default), `skip` | `merge` creates missing tag paths and assigns them. `skip` does not touch destination tags. |
| **Visibility** | `preserve` (default), `private` | `preserve` keeps source entry visibility and per-collection visibility bits. `private` forces imported entries to `private`, sets every collection membership to 0, and creates new collections with `default_visibility_bits = 0` and `requires_auth = true`. Use this when importing untrusted or public source data into a private instance. |
| **Entry IDs** | `preserve` (default), `new` | `preserve` keeps source entry UIDs; an entry whose UID already exists in the destination is skipped (along with its artifacts, tags, memberships, summaries and transcriptions). Re-importing the same bundle with `preserve` is therefore idempotent. `new` assigns fresh entry UIDs and always adds entries, which can duplicate content. |

## Storage, deduplication and conflicts

- Blobs are content-addressed. Import verifies each blob's size and SHA3-256 digest before ingesting it. Archives written before raw-byte hashing used a lossy UTF-8 digest for binary blobs; import recognizes that legacy digest, verifies the staged bytes against it, and re-keys the blob under the canonical raw SHA3-256 digest. A genuinely corrupt blob still aborts the import. A blob already present in the destination is reused instead of stored twice.
- Imported blobs are written locally first. The destination's storage policy and background workers then sync, evict, or replicate them like captured blobs.
- Existing destination blobs keep their canonical path and metadata. Blob-backed artifacts use that canonical path; legacy blobless files keep their relative path after traversal checks. An existing legacy file with different content aborts the import.
- Import writes blobs before metadata and commits all metadata in one SQLite transaction. If metadata import fails, unreferenced blobs are left for normal orphan cleanup; no partial entries are committed.
- A missing or corrupt bundle entry, invalid manifest/version, unknown entry/collection/run reference, or path traversal fails the job with an error. The job status keeps the error message for the UI/API.
- If the server restarts during an import, the job is marked failed at startup. Re-run the import; with `ids=preserve` entries already committed by a prior successful import are skipped.

## Large archives

Uploads, downloads and imports stream through the archive spool directory instead of being buffered in memory. Ensure the source and destination have free space for the ZIP (and, on import, for the extracted blobs plus the final store copy). The destination's minimum free disk floor and storage checks still apply.

## CLI reference

```sh
archivr transfer export [--output-dir DIR]
archivr transfer import BUNDLE.zip \
  [--dates preserve|now] \
  [--collections new|merge] \
  [--tags merge|skip] \
  [--visibility preserve|private] \
  [--ids preserve|new]
```

The global `--archive PATH` selects the archive. `export` refuses to overwrite an existing bundle filename in the output directory.
