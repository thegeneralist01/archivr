# Remote & Tiered Storage Design

**Date:** 2026-12-19  
**Status:** Approved (advisor consultation, see section 12 for implementation notes)  
**Scope:** Local/mounted directories, SSH/SFTP hosts (Linux, NixOS, macOS, Windows), self-hosted S3 (Garage, MinIO), hosted S3 (AWS S3, Cloudflare R2, Backblaze B2), client-side encryption (`ARCHENC1`), DB snapshot backup & fresh-machine restore. Federation is explicitly out of scope.

---

## 1. Architecture Overview

Storage is separated into three independent layers:

1. **Local Spool (`<spool_dir>`, default `<store_path>/temp`):** Always local disk. All captures (server and CLI) download, mux, and stream-hash here before committing to the local store.
2. **Authoritative Placement (`blob_locations` across `local` + `0..N` remote backends):** Writes always commit locally first (`backend_id = 'local'`), then an async per-backend worker syncs to enabled remotes and optionally evicts local copies according to the archive's retention policy (`local_only`, `remote_primary`, `tiered`, `replicated`).
3. **Disposable Bounded LRU Read Cache (`<cache_dir>`, default `<store_path>/cache`):** Serves `materialize(sha256) -> MaterializedBlob` for local tools (ffmpeg/Whisper, yt-dlp subtitles, summarizer images, ZIP export, `lol_html` page mode) and small remote-only reads. Deleting this directory never loses data.

### Key Invariants

- **Store immutability:** Every persisted artifact (including migrated `raw_tweet_json`) is a content-addressed row in `blobs`. Nothing mutates a blob in place.
- **`relpath` immutability:** `blobs.raw_relpath` and `entry_artifacts.relpath` are frozen logical identifiers (tweet JSON embeds `raw/...` paths matched by exact equality in UI and export). Physical remote locations live exclusively in `blob_locations.object_key`.
- **No presigned URL redirects:** `archivr-server` proxies all remote reads (including HTTP `Range` streams) to preserve `sandbox` CSP, live `?vt=`/`?token=`/cookie authorization, private endpoints, and on-the-fly decryption.
- **No cross-archive deduplication:** Multiple archives may share one bucket/host via isolated prefixes (`archives/<archive_uid>` by default), keeping ACLs, encryption keys, GC, and restore independent.
- **No secrets in archive data or remote snapshots:** `.archivr/storage.toml` holds non-secret config only. Secrets resolve via `env:<VAR>`, `file:<PATH>`, or server-only `auth_db:<SECRET_ID>`.

---

## 2. SQLite Schema

All schema changes follow `database.rs`'s idempotent `CREATE TABLE/INDEX IF NOT EXISTS` and `ALTER TABLE` conventions. One-time data migrations record completion in `storage_migrations` under `BEGIN IMMEDIATE` so per-request `open_or_initialize` remains O(1).

### 2.1 Archive DB (`archivr.sqlite`)

```sql
-- Stable archive identity (singleton row id = 1, created on open)
CREATE TABLE IF NOT EXISTS archive_meta (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    archive_uid TEXT NOT NULL,             -- UUIDv4
    created_at TEXT NOT NULL
);

-- One-time data migration markers (e.g., 'backfill_local_blob_locations_v1', 'migrate_raw_tweets_v1')
CREATE TABLE IF NOT EXISTS storage_migrations (
    name TEXT PRIMARY KEY,
    applied_at TEXT NOT NULL
);

-- Column additions on existing `blobs` table (idempotent ALTER TABLE):
--   ALTER TABLE blobs ADD COLUMN pinned_local INTEGER NOT NULL DEFAULT 0;
--   ALTER TABLE blobs ADD COLUMN last_ingested_at TEXT; -- backfilled from created_at

-- Authoritative blob placement across 'local' and configured remote backends
CREATE TABLE IF NOT EXISTS blob_locations (
    blob_id INTEGER NOT NULL REFERENCES blobs(id) ON DELETE CASCADE,
    backend_id TEXT NOT NULL,              -- 'local' or slug from storage.toml
    state TEXT NOT NULL CHECK (state IN (
        'present',                         -- verified on backend
        'uploading',                       -- upload in progress
        'missing',                         -- detected missing on read or scrub
        'corrupt'                          -- AEAD or SHA3 mismatch on read or scrub
    )),
    object_key TEXT NOT NULL,              -- relative key on backend (or raw_relpath for 'local')
    stored_size INTEGER NOT NULL,          -- bytes stored (ciphertext size if encrypted)
    stored_sha256 TEXT,                    -- hex SHA-256 of stored bytes
    encrypted INTEGER NOT NULL DEFAULT 0,
    key_id TEXT,                           -- 16-hex key_id if encrypted
    verified_at TEXT,
    last_error TEXT,
    retry_count INTEGER NOT NULL DEFAULT 0,
    next_retry_at TEXT,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (blob_id, backend_id)
);
CREATE INDEX IF NOT EXISTS idx_blob_locations_backend_state
    ON blob_locations(backend_id, state, next_retry_at);
CREATE INDEX IF NOT EXISTS idx_blob_locations_object_key
    ON blob_locations(backend_id, object_key);

-- Durable tombstone queue so GC succeeds while remote backends are offline
CREATE TABLE IF NOT EXISTS storage_deletions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    backend_id TEXT NOT NULL,
    object_key TEXT NOT NULL,
    blob_sha256 TEXT NOT NULL,
    created_at TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_retry_at TEXT,
    last_error TEXT,
    UNIQUE(backend_id, object_key)
);
CREATE INDEX IF NOT EXISTS idx_storage_deletions_due
    ON storage_deletions(backend_id, next_retry_at);
CREATE INDEX IF NOT EXISTS idx_storage_deletions_sha
    ON storage_deletions(blob_sha256);

-- Crash-safe leases coordinating server workers and CLI commands
CREATE TABLE IF NOT EXISTS storage_leases (
    lease_key TEXT PRIMARY KEY,            -- 'backend:<id>', 'evict:local', 'backup', 'scrub:<id>', 'reconcile:<id>'
    owner_id TEXT NOT NULL,                -- '<hostname>:<pid>:<uuid>'
    acquired_at TEXT NOT NULL,
    expires_at TEXT NOT NULL               -- 60s TTL, renewed every 20s
);

-- Persisted backend health & backoff state
CREATE TABLE IF NOT EXISTS storage_backend_status (
    backend_id TEXT PRIMARY KEY,
    status TEXT NOT NULL CHECK (status IN ('online', 'degraded', 'offline', 'misconfigured')),
    last_ok_at TEXT,
    last_error_at TEXT,
    last_error TEXT,
    error_code TEXT,
    consecutive_failures INTEGER NOT NULL DEFAULT 0,
    next_probe_at TEXT,
    last_sync_at TEXT,
    last_backup_at TEXT,
    last_scrub_at TEXT
);

-- Execution log for sync, evict, backup, scrub, reconcile, migrate
CREATE TABLE IF NOT EXISTS storage_jobs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    job_kind TEXT NOT NULL CHECK (job_kind IN ('sync', 'evict', 'backup', 'scrub', 'reconcile', 'migrate')),
    backend_id TEXT,
    status TEXT NOT NULL CHECK (status IN ('running', 'completed', 'failed')),
    summary_json TEXT NOT NULL DEFAULT '{}',
    error_text TEXT,
    started_at TEXT NOT NULL,
    finished_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_storage_jobs_kind_started
    ON storage_jobs(job_kind, started_at DESC);
```

### 2.2 Auth DB (`auth.sqlite`)

```sql
-- Server-managed write-only secrets (ADMIN/OWNER editable, never serialized in GET responses)
CREATE TABLE IF NOT EXISTS storage_secrets (
    secret_id TEXT PRIMARY KEY,            -- e.g. 'backend:pc-sftp:passphrase', 'archive:main:master_key'
    value_text TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    updated_by INTEGER                     -- user id
);
```

---

## 3. Configuration (`<archive>/.archivr/storage.toml`) & Secrets

Absent `storage.toml` implies `local_only` mode with zero behavior change for existing archives.

### 3.1 Secret References

Every secret field accepts a URI-style reference (never raw secret text in `storage.toml`):
- `env:<VAR_NAME>` — environment variable (NixOS `EnvironmentFile`, Docker, CLI).
- `file:<PATH>` — file on disk (trimmed single line for passwords/keys, or raw PEM/OpenSSH key for SSH private keys). On Unix, non-key secret files and SSH private keys warn/fail if group/other readable (`mode & 0o077 != 0`, unless overridden by `ARCHIVR_STORAGE_ALLOW_INSECURE_PERMS=1`).
- `auth_db:<SECRET_ID>` — server-only lookup in `auth.sqlite::storage_secrets`. Follows `openai_api_key` PATCH semantics (omitted/null = unchanged, blank = clear, non-empty = set; GET returns `*_set: bool`).

Fixed env vars registered in `crates/archivr-server/src/effective_config.rs` under group `"storage"`:
- `ARCHIVR_STORAGE_SPOOL_DIR` (non-secret, optional override for `<store_path>/temp`)
- `ARCHIVR_STORAGE_CACHE_DIR` (non-secret, optional override for `<store_path>/cache`)
- `ARCHIVR_STORAGE_GC_GRACE_SECONDS` (non-secret, default `86400`)
- `ARCHIVR_STORAGE_SYNC_CONCURRENCY` (non-secret, default `4`)
- `ARCHIVR_STORAGE_ALLOW_INSECURE_PERMS` (non-secret, default `false`)

### 3.2 `storage.toml` Schema & Example

```toml
schema_version = 1

[local]
# 'local_only' | 'remote_primary' | 'tiered' | 'replicated'
mode = "remote_primary"
# Always keep small blobs locally (still synced to all remote backends).
# Default 1 MiB (1048576); set 0 for strict zero-local eviction.
keep_local_below_bytes = 1048576
# Used only in 'tiered' mode:
max_local_bytes = 10737418240            # 10 GiB
min_local_age_hours = 168                # 7 days
# Safety floor before accepting new captures/uploads:
min_free_disk_bytes = 2147483648         # 2 GiB
# Bounded disposable read cache for materialize() & small remote reads:
read_cache_max_bytes = 2147483648        # 2 GiB
read_cache_small_threshold_bytes = 4194304 # 4 MiB

[encryption]
enabled = true
algorithm = "archenc1"                   # AES-256-GCM 64 KiB chunks
chunk_size = 65536
key_id = "9f4c2a1b8e7d6c5a"              # non-secret 8-byte HKDF verifier (hex)
key_ref = "file:/run/secrets/archivr-master.key" # or env:... / auth_db:...

[backup]
enabled = true
target_backends = ["pc-sftp", "r2-cold"]
interval_minutes = 360                   # every 6h (also runs after batch syncs if dirty)
retain_count = 14
encrypt = true                           # defaults to encryption.enabled

# Example 1: Directory / External USB / SMB / NFS mount
[[backends]]
id = "usb-backup"
label = "USB Archive Disk"
kind = "directory"
enabled = false
priority = 10                            # lower = preferred read source
required_for_eviction = false
encrypt = false
prefix = "archives/550e8400-e29b-41d4-a716-446655440000"
path = "/mnt/usb/archivr-remote"
expected_uuid = "c7d2e8a1-9b4f-41c2-a3e1-8f01a2b3c4d5" # matches .archivr-backend.json

# Example 2: Remote PC over SSH/SFTP (Linux, NixOS, macOS, Windows OpenSSH)
[[backends]]
id = "pc-sftp"
label = "Home PC SSD"
kind = "sftp"
enabled = true
priority = 10
required_for_eviction = true
encrypt = true
prefix = "archives/550e8400-e29b-41d4-a716-446655440000"
host = "pc.example.ts.net"               # or LAN IP / public DNS
port = 22
username = "archivr"
root = "/data/archivr"                   # or "D:/archivr" on Windows OpenSSH
host_key_sha256 = "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU"
# auth_method: 'key' | 'agent' | 'password' | 'none' (Tailscale SSH)
auth_method = "key"
private_key_ref = "file:/Users/me/.ssh/id_archivr"
passphrase_ref = "auth_db:backend:pc-sftp:passphrase" # optional
pool_size = 3                            # persistent SFTP channels (1..8)

# Example 3: S3-compatible (Garage, MinIO, Cloudflare R2, Backblaze B2, AWS S3)
[[backends]]
id = "r2-cold"
label = "Cloudflare R2"
kind = "s3"
enabled = true
priority = 20
required_for_eviction = false
encrypt = true
prefix = "archives/550e8400-e29b-41d4-a716-446655440000"
bucket = "my-archivr-bucket"
region = "auto"
endpoint = "https://<account>.r2.cloudflarestorage.com"
path_style = true                        # true for Garage/MinIO/R2, false for AWS virtual-host
allow_http = false                       # explicit opt-in only for local/Tailscale HTTP testing
custom_ca_cert_path = ""                 # optional PEM path for self-signed TLS
access_key_id_ref = "env:ARCHIVR_R2_ACCESS_KEY_ID"
secret_access_key_ref = "auth_db:backend:r2-cold:secret_key"
```

---

## 4. Client-Side Encryption Specification (`ARCHENC1`)

All primitives use `aws_lc_rs`: `AES_256_GCM`, `HKDF_SHA256`, `HMAC_SHA256`, `SHA256`, `SystemRandom`.

### 4.1 Master Key & Recovery Key Encoding

- `master_key`: 32 cryptographically random bytes.
- Recovery key string: **Bech32m** (`bech32 0.12`), HRP `"archivrkey"`, 33-byte payload `[0x01 || master_key]` (~70 chars, e.g. `archivrkey1q...`).
- Web UI displays the recovery key **once** upon creation along with a downloadable `archivr-recovery-kit-<archive_uid>.txt` (recovery key, `key_id`, `archive_uid`, backend endpoints/buckets/prefixes — no backend passwords) and requires confirmation before enabling encryption.

### 4.2 Key Hierarchy

```text
prk                = HKDF-Extract(salt = "archivr-storage-v1", ikm = master_key)
key_id (8B)        = HKDF-Expand(prk, info = "archivr-v1-key-id",          len = 8)
object_key_mac_key = HKDF-Expand(prk, info = "archivr-v1-object-key-hmac", len = 32)
enc_base_key       = HKDF-Expand(prk, info = "archivr-v1-enc-base",        len = 32)
```

Per-object AES-256-GCM key (derived using fresh CSPRNG 16-byte `salt` stored in header):
```text
obj_prk = HKDF-Extract(salt = header.salt, ikm = enc_base_key)
obj_key = HKDF-Expand(obj_prk, info = "archivr-v1-obj-key" || header.object_type, len = 32)
```

### 4.3 Remote Object Key Naming

- **Unencrypted blob:** `<prefix>/blobs/<sha3[0..2]>/<sha3[2..4]>/<sha3>`
- **Encrypted blob:**
  ```text
  mac_hex = hex(HMAC-SHA256(object_key_mac_key, raw_32byte_sha3))
  key     = <prefix>/blobs/<mac_hex[0..2]>/<mac_hex[2..4]>/<mac_hex>
  ```
- **DB snapshots:**
  - `<prefix>/snapshots/<YYYYMMDDTHHMMSSZ>-<uuid8>.db` (or `.db.enc`)
  - `<prefix>/snapshots/<YYYYMMDDTHHMMSSZ>-<uuid8>.meta.json` (or `.meta.json.enc`)
  - `<prefix>/snapshots/latest.json` (unencrypted small JSON pointer: `{ schema_version, snapshot_id, created_at, db_key, meta_key, encrypted, key_id, compression: "none" }`)

### 4.4 Binary Wire Format

**64-byte fixed header:**

| Offset | Len | Field | Value |
|---|---|---|---|
| `0..8` | 8 | `magic` | `b"ARCHENC1"` |
| `8..12` | 4 | `chunk_size` | `u32` big-endian (`4096..=1_048_576`, default `65536`) |
| `12..20` | 8 | `key_id` | 8-byte key verifier |
| `20..36` | 16 | `salt` | CSPRNG per-object salt |
| `36..44` | 8 | `plaintext_len` | `u64` big-endian |
| `44..45` | 1 | `object_type` | `1 = blob`, `2 = snapshot_db`, `3 = snapshot_meta` |
| `45..64` | 19 | `reserved` | all `0x00` (non-zero rejected) |

**Chunk sequence:**
- If `plaintext_len == 0`: **1 chunk** (`chunk_index = 0`, `is_final = 1`, empty plaintext, 16-byte tag → total ciphertext = `80` bytes).
- If `plaintext_len > 0`: `num_chunks = (plaintext_len - 1) / chunk_size + 1`.
  - For chunk `i` in `0..num_chunks`:
    - `is_final = (i == num_chunks - 1) as u8`
    - `nonce (12B) = i.to_be_bytes() || [is_final, 0, 0, 0]`
    - `aad (73B)   = header_64B || i.to_be_bytes() || [is_final]`
    - Output = `AES-256-GCM-Seal(obj_key, nonce, aad, chunk_plaintext)` (`len + 16` bytes)
- Deterministic ciphertext size:
  - `0` plaintext → `80`
  - `>0` plaintext → `64 + plaintext_len + num_chunks * 16`

### 4.5 O(1) HTTP Range Mapping

Given inclusive plaintext byte range `[start, end]` (`0 <= start <= end < plaintext_len`) and parsed `header_64B` (cached in a 4,096-entry in-memory LRU keyed by `(backend_id, object_key)`):

```text
C         = header.chunk_size as u64
CT_STRIDE = C + 16
c_start   = start / C
c_end     = end / C
ct_start  = 64 + c_start * CT_STRIDE
ct_end    = if c_end < num_chunks - 1 {
                64 + (c_end + 1) * CT_STRIDE - 1
            } else {
                64 + c_end * CT_STRIDE + (plaintext_len - c_end * C) + 16 - 1
            }
```

Single remote `get_range(ct_start..=ct_end)` streams directly through chunk decryption:
- For `c_start`: skip first `start % C` decrypted bytes.
- For `c_end`: emit up to `(end % C) + 1` bytes (if `c_start == c_end`, slice `[start % C ..= end % C]`).
- Any AEAD tag failure immediately aborts the stream, marks `blob_locations.state = 'corrupt'`, and fails the request.

---

## 5. Backend Implementations & Protocol Specifics

### 5.1 `StorageBackend` Trait (`crates/archivr-storage`)

```rust
#[async_trait]
pub trait StorageBackend: Send + Sync {
    fn id(&self) -> &str;
    fn kind(&self) -> BackendKind;
    fn capabilities(&self) -> BackendCapabilities;

    async fn health_check(&self) -> Result<HealthReport, StorageError>;
    async fn head(&self, key: &str) -> Result<Option<ObjectMeta>, StorageError>;
    async fn put_stream(
        &self,
        key: &str,
        body: BoxAsyncRead,
        expected_len: u64,
        sha256: Option<[u8; 32]>,
    ) -> Result<PutResult, StorageError>;
    async fn get_range(
        &self,
        key: &str,
        range: Range<u64>,
    ) -> Result<BoxByteStream, StorageError>;
    async fn delete(&self, key: &str) -> Result<(), StorageError>;
    async fn list(&self, prefix: &str) -> Result<BoxMetaStream, StorageError>;
}
```

### 5.2 Backend Rules

1. **`DirectoryBackend` (`tokio::fs`):**
   - Requires `<root>/.archivr-backend.json` containing `{ "schema": 1, "backend_uuid": "<uuid>" }`.
   - `verify_sentinel()` runs uncached before every `put`, `delete`, `list`, and `health_check` (and with a 2s TTL cache on `get_range`/`head`). Missing/unreadable/mismatched UUID returns `StorageError::Offline` — preventing writes into unmounted USB/autofs/SMB directories.
   - `put_stream` writes to `<parent>/.tmp-<uuid>`, calls `sync_all`, then `fs::rename` into place.
2. **`SftpBackend` (`russh 0.66` + `russh-sftp 4.0`):**
   - Custom `russh::client::Handler::check_server_key` computes SHA-256 of the server public key and compares strictly against `host_key_sha256`. Mismatch returns `StorageError::Misconfigured("host_key_mismatch")`.
   - Auth modes: OpenSSH key (with optional `passphrase_ref` via `load_secret_key`), SSH agent (`connect_env`/`connect_uds` on Unix; `connect_pageant`/`connect_named_pipe` on Windows), password, and `authenticate_none` (Tailscale SSH).
   - **Connection pool** (`pool_size`, default 3): persistent SFTP channels with keepalive and transparent reconnect on broken pipe.
   - **Cross-OS atomic write:** writes `<parent>/.tmp-<uuid>`, attempts `posix_rename(tmp, dest)`. If server reports unsupported (`Ok(false)` / extension error, e.g., Windows OpenSSH), falls back to `rename(tmp, dest)`; if `dest` already exists, removes `dest` then retries `rename(tmp, dest)` (always cleaning `tmp` on error).
3. **`S3Backend` (`object_store 0.14.3` `aws`):**
   - Configured with `with_endpoint`, `with_region`, `with_virtual_hosted_style_request(!path_style)`, `with_allow_http(allow_http)`, optional `with_root_certificate` from `custom_ca_cert_path`, and `with_checksum_algorithm(Checksum::SHA256)`.
   - Uses `buffered::BufWriter` for streaming multipart uploads (supports up to 10 GiB uploads with bounded memory).
   - Probes conditional PUT (`If-None-Match: *`) capability during `health_check`; since per-backend writes are serialized by `storage_leases`, `put_stream` works cleanly on Garage/MinIO/R2/B2/AWS regardless of conditional-PUT support.

---

## 6. State Machines

### 6.1 Unified Ingest (Sync, Local-First)

All 4 `raw/` writers + migrated `raw_tweet_json` go through `archivr_core::ingest::{ingest_file, ingest_bytes}`:

1. Check free disk space on `store_path` against `min_free_disk_bytes`; if low (in server context), trigger synchronous eviction of already-synced evictable blobs before proceeding (return `507` if still insufficient).
2. Stream-hash with SHA3-256 (64 KiB buffer — zero full-file allocation).
3. Under `BEGIN IMMEDIATE`:
   - Lookup `blobs` by `sha256`.
   - **Hit:** `UPDATE blobs SET last_ingested_at = ?now WHERE id = ?id`; `DELETE FROM storage_deletions WHERE blob_sha256 = ?sha`; commit; delete staged temp file; return existing `(blob_id, canonical_raw_relpath)`. Works even if blob is currently remote-only and remote is offline.
   - **Miss:** place file into `<store_path>/raw/<h0>/<h1>/<sha3><.ext>` (rename, falling back to copy+fsync+rename across devices); `INSERT INTO blobs(..., last_ingested_at = ?now)`; `INSERT INTO blob_locations(blob_id, 'local', 'present', raw_relpath, byte_size, ...)`; `DELETE FROM storage_deletions WHERE blob_sha256 = ?sha`; commit.

### 6.2 Per-Backend Worker Loop (Sync + Tombstone GC Drain)

One leased loop per enabled remote backend (`lease_key = "backend:<id>"`, 60s TTL, 20s heartbeat). Startup recovery resets any `blob_locations.state = 'uploading'` for expired leases back to unsynced (deletes the row) and marks interrupted `storage_jobs` as `failed`.

```text
acquire lease("backend:<id>")
  ├── if backend in backoff (now < next_probe_at): sleep until next_probe_at
  ├── health_check() -> if Offline/Misconfigured: update storage_backend_status + backoff (30s..15m), return
  ├── STEP 1 — Drain storage_deletions (serialized BEFORE sync to close TOCTOU race):
  │     for each due tombstone on backend_id:
  │       re-check SQLite: if blob_sha256 exists in blobs OR (backend_id, object_key) in blob_locations:
  │         delete tombstone row (blob was re-captured), continue
  │       backend.delete(object_key) -> on Ok or NotFound: delete tombstone; on Err: bump attempts + backoff
  └── STEP 2 — Sync pending uploads (bounded concurrency: ARCHIVR_STORAGE_SYNC_CONCURRENCY):
        query blobs with blob_locations('local', 'present')
          and NO blob_locations(backend_id, 'present')
          ordered by byte_size ASC (drains small objects fast, then videos)
        for each blob:
          compute object_key (plaintext or HMAC)
          INSERT OR REPLACE blob_locations(state = 'uploading')
          stream local file [-> ARCHENC1 encrypt] -> tee SHA-256 -> backend.put_stream()
          verify backend.head(object_key).size == expected_stored_size
          UPDATE blob_locations SET state = 'present', stored_size, stored_sha256, encrypted, key_id, verified_at = now
          on Offline/Auth/Key error: abort batch, update storage_backend_status, set backoff
          on per-blob error: mark retry_count += 1, next_retry_at = backoff
```

### 6.3 Local Eviction (`lease_key = "evict:local"`)

Runs after each sync cycle, on a 5-minute timer, and on low-disk-space pressure:
- If `mode` is `local_only` or `replicated`: no-op.
- Required remote set = all enabled backends with `required_for_eviction = true` (if none marked, any `>= 1` enabled remote backend). If required set is empty: no-op.
- Eligible blobs:
  - `blob_locations('local').state = 'present'`
  - `blobs.pinned_local = 0`
  - `blobs.byte_size > local.keep_local_below_bytes`
  - `blob_locations(b).state = 'present'` for EVERY `b` in required remote set
  - Under `tiered`: `blobs.last_ingested_at < now - min_local_age_hours`, evicting oldest/largest until `SUM(local bytes) <= max_local_bytes`.
  - Under `remote_primary`: evict all eligible blobs immediately.
- **Crash-safe eviction order:**
  1. `DELETE FROM blob_locations WHERE blob_id = ? AND backend_id = 'local'` inside `BEGIN IMMEDIATE` (re-verifying `pinned_local = 0` and required remote `present` rows).
  2. `fs::remove_file(local_path)` (ignoring `NotFound`). A crash between 1 and 2 leaves only a harmless local orphan reaped by reconciliation.

### 6.4 Garbage Collection & Orphan Reconciliation

- **Routine / Manual DB-Driven GC:**
  1. Manual endpoint checks `has_active_capture_jobs || has_pending_subtitle_fetches` → `409 Conflict`.
  2. Inside `BEGIN IMMEDIATE`: find `blobs` with no `entry_artifacts` references AND `last_ingested_at < now - grace_seconds` (24h automatic; 900s default manual).
  3. Copy every `blob_locations` row for those blobs into `storage_deletions` (for `'local'`, unlink immediately after commit; for remote backends, drained asynchronously by the backend worker — works while backends are offline).
  4. `DELETE FROM blobs WHERE id IN (...)` (cascades `blob_locations`).
- **Orphan Reconciliation (`reconcile:<id>`):**
  - Lists all keys under `<prefix>/blobs/` (or local `raw/`), subtracts keys referenced in `blob_locations` ∪ `storage_deletions`, filters objects with `last_modified < now - grace_seconds` (default 24h), reports in dry-run or deletes on confirm.

### 6.5 Integrity Scrub (`scrub:<id>`)

- **Fast mode:** `head()` every `present` row on `backend_id`, verify existence + `stored_size` (+ `e_tag`/checksum if present).
- **Deep mode (full or sampled %):** stream object, verify ARCHENC1 header & every AEAD chunk tag (if encrypted), compute plaintext SHA3-256, compare to `blobs.sha256`.
- **Auto-heal:** If a blob is marked `missing` or `corrupt` on backend A, and another backend (or `local`) has `state = 'present'`, delete the bad row for A so the next sync cycle automatically re-uploads a healthy copy from the healthy source (materializing via read cache if needed).

### 6.6 Backup & Fresh-Machine Restore

- **Backup (`lease_key = "backup"`):**
  1. Check if `archivr.sqlite` changed since last snapshot (compare `PRAGMA data_version` / max updated timestamps / blob count) or forced by manual trigger.
  2. `VACUUM INTO '<spool>/backup-<id>.sqlite'` (consistent, compacted snapshot without blocking readers).
  3. Compute `db_sha3_256` + build `meta.json` (`archive_uid`, `name`, non-secret `storage.toml`, `db_sha3_256`, `entry_count`, `blob_count`, `unflushed_local_blobs`, `created_at`).
  4. For each backend in `backup.target_backends`:
     - Upload `snapshots/<id>.db[.enc]` (`object_type = 2` if encrypted).
     - Upload `snapshots/<id>.meta.json[.enc]` (`object_type = 3` if encrypted).
     - Atomically write `snapshots/latest.json` last.
     - Prune snapshots beyond `backup.retain_count` (oldest first).
  5. Record result in `storage_jobs` and `storage_backend_status.last_backup_at`.
- **Restore (`archivr storage restore`):**
  1. Connects to specified source backend (CLI flags or `--config <file>`) + credentials + optional `--recovery-key` / `--key-file`.
  2. Fetches `snapshots/latest.json` (or `--snapshot <id>`).
  3. If `encrypted = true`: derives `key_id` from supplied recovery key and checks `derived_key_id == latest.key_id` **before** downloading the DB (fails fast on key mismatch/loss).
  4. Downloads + decrypts `.meta.json` and `.db`, verifies `SHA3-256(db) == meta.db_sha3_256`.
  5. Writes `<dest>/.archivr/{archivr.sqlite, name, store_path, storage.toml}` and creates `<store_path>/{raw,temp,cache}`.
  6. In restored `archivr.sqlite`: removes stale `blob_locations WHERE backend_id = 'local'` rows from the old machine, clears `storage_leases`, and runs a fast `list()` against the source backend to report `online_blobs`, `missing_blobs` (blobs that were unflushed on the old machine at snapshot time).
  7. Optionally hydrates `keep_local_below_bytes` blobs if `--hydrate-small` is passed; otherwise archive is immediately mountable in `remote_primary` mode.

---

## 7. Error & Status Model

### 7.1 `StorageError` Taxonomy

| Variant | Retryable | Backend Status Transition | HTTP Mapping (Read) |
|---|---|---|---|
| `NotFound` | No | unchanged | `404 Not Found` (marks location `missing`) |
| `Offline(msg)` (TCP refused, DNS, timeout, sentinel missing) | Yes (backoff) | `offline` | `503 Service Unavailable` + `Retry-After: 30` |
| `Transient(msg)` (5xx, S3 429, broken SFTP channel) | Yes (backoff) | `degraded` (→ `offline` after 3 fails) | `503 Service Unavailable` + `Retry-After: 10` |
| `AuthFailed(msg)` (S3 403, SSH auth rejected) | No | `misconfigured` | `503 Service Unavailable` (`storage_backend_misconfigured`) |
| `HostKeyMismatch { expected, actual }` | No | `misconfigured` | `503 Service Unavailable` (`storage_host_key_mismatch`) |
| `KeyUnavailable` / `KeyMismatch` | No | `misconfigured` | `503 Service Unavailable` (`storage_key_unavailable` / `storage_key_mismatch`) |
| `CorruptData(msg)` (AEAD tag / SHA3 mismatch) | No | unchanged (tries next replica) | `502 Bad Gateway` (`storage_blob_corrupt`) if no healthy replica |
| `InsufficientLocalSpace` | No | unchanged | `507 Insufficient Storage` (ingest/upload) |

Structured `503` JSON payload on media/blob endpoints (for clean Web UI banners):
```json
{
  "error": "storage_backend_offline",
  "message": "Storage backend \"Home PC SSD\" is currently unreachable.",
  "backend_id": "pc-sftp",
  "backend_label": "Home PC SSD",
  "retry_after_seconds": 30
}
```

---

## 8. HTTP API Contract

All per-archive admin routes live under `/api/archives/{archive_id}/storage/...` and **must** be matched by `apps/mcp/test/e2e/isolation.test.ts`.

| Method | Path | Role | Request / Behavior | Response |
|---|---|---|---|---|
| `GET` | `/api/archives/{id}/storage/status` | ADMIN | Storage overview: policy, encryption status (`enabled`, `key_id`, `key_loaded`), local/cache/spool disk bytes, per-backend health, pending sync/delete counts, last backup/scrub | `200 JSON` |
| `PUT` | `/api/archives/{id}/storage/policy` | ADMIN | Update `[local]` and `[backup]` sections of `storage.toml` | `200 JSON` |
| `POST` | `/api/archives/{id}/storage/backends` | ADMIN | Add backend (non-secret fields + optional write-only secret inputs saved to `auth_db` when using UI-managed secrets) | `201 JSON` |
| `PATCH` | `/api/archives/{id}/storage/backends/{bid}` | ADMIN | Update backend config + write-only secret PATCH semantics (omitted=keep, blank=clear, value=set) | `200 JSON` |
| `DELETE` | `/api/archives/{id}/storage/backends/{bid}` | ADMIN | Remove backend from `storage.toml` (refuses `409` if blobs exist *only* on this backend unless `?force=true`) | `200 JSON` |
| `POST` | `/api/archives/{id}/storage/backends/{bid}/test` | ADMIN | Run live `health_check()` (+ optional write/read/delete probe, S3 conditional-PUT probe) | `200 JSON` |
| `POST` | `/api/archives/{id}/storage/sftp/probe-host-key` | ADMIN | `{ host, port }` → connect and return server `host_key_sha256` & key type for explicit user pinning | `200 JSON` |
| `POST` | `/api/archives/{id}/storage/encryption/init` | OWNER | Generate new master key (or import provided recovery key), persist secret ref, enable encryption; refuses `409` if already enabled | `201 JSON { key_id, recovery_key, recovery_kit_text }` (returned **once**) |
| `POST` | `/api/archives/{id}/storage/actions/sync` | ADMIN | Trigger immediate background sync + eviction cycle (optional `{ backend_id }`) | `202 JSON { job_id }` |
| `POST` | `/api/archives/{id}/storage/actions/backup` | ADMIN | Trigger immediate DB snapshot backup | `202 JSON { job_id }` |
| `POST` | `/api/archives/{id}/storage/actions/scrub` | ADMIN | `{ backend_id, mode: "fast" \| "deep", sample_percent?: number }` | `202 JSON { job_id }` |
| `POST` | `/api/archives/{id}/storage/actions/reconcile` | ADMIN | `{ backend_id, delete_orphans: bool, grace_seconds?: u64 }` | `202 JSON { job_id }` |
| `GET` | `/api/archives/{id}/storage/jobs` | ADMIN | Recent `storage_jobs` rows (filterable by `job_kind`) | `200 JSON` |
| `GET` | `/api/archives/{id}/entries/{uid}/storage` | USER (entry read) | Per-artifact placement summary (`local`, remote backend ids/states, `pinned_local`, `offline_only: bool`) | `200 JSON` |
| `POST` | `/api/archives/{id}/entries/{uid}/storage/pin` | ADMIN | `{ pinned_local: bool }` — sets `blobs.pinned_local` for all entry blobs; if `true` and remote-only, queues background hydration to local | `200 JSON` |
| `POST` | `/api/archives/{id}/entries/{uid}/storage/offload` | ADMIN | Clears `pinned_local`, triggers sync + eviction of entry blobs | `202 JSON` |
| `GET`/`DELETE` | `/api/archives/{id}/blob-cleanup` | ADMIN | Upgraded: DB-driven orphan report + optional `?include_remote=true` + `?grace_seconds=900`; `DELETE` enqueues remote `storage_deletions` and deletes local orphans immediately | `200 JSON` (backward-compatible fields kept for MCP) |

Read path header updates on `GET /api/archives/{id}/blobs/{sha256}` and `GET /api/archives/{id}/artifacts/{idx}`:
- Non-page-mode responses add `ETag: "<sha3>"`, `Cache-Control: private, no-cache`, `Accept-Ranges: bytes`, honor `If-None-Match` (`304`) and `Range` (`206`), and keep existing `sandbox` CSP + `?vt=` CORS.
- Page-mode HTML (`lol_html`) keeps `Cache-Control: private, no-store` and materializes remote HTML into the read cache before rewriting.

---

## 9. CLI Surface (`archivr storage ...`)

All commands locate the archive by walking up from `cwd` (and accept a new global `--archive <path>` flag on `archivr-cli` for scripted/systemd use):

- `archivr storage status` — table of local/cache/spool usage, backend health, sync lag, pending deletions, last backup.
- `archivr storage init-directory <path>` — writes `.archivr-backend.json` sentinel and prints the `expected_uuid` snippet for `storage.toml`.
- `archivr storage probe-host-key <host> [--port 22]` — fetches and prints `host_key_sha256` for pinning.
- `archivr storage keygen [--out <file>]` — generates a Bech32m recovery key (`0600` if written to file) and prints `key_id`.
- `archivr storage sync [--backend <id>] [--evict]` — runs sync (and optional eviction) synchronously using `storage_leases`.
- `archivr storage evict [--dry-run]` — runs local eviction policy pass.
- `archivr storage backup [--backend <id>]` — creates and uploads a DB snapshot immediately.
- `archivr storage restore --dest <dir> --kind <directory|sftp|s3> ... [--recovery-key-file <path>] [--snapshot <id>] [--hydrate-small]` — full fresh-machine restore.
- `archivr storage scrub --backend <id> [--mode fast|deep] [--sample <1-100>] [--heal]` — verifies remote integrity and optionally queues auto-heal.
- `archivr storage reconcile --backend <id> [--delete] [--grace-hours 24]` — scans and optionally deletes remote/local orphans.
- `archivr storage migrate --from <backend|local> --to <backend> [--delete-source]` — copies all blobs from source to target and verifies before optional source removal.

---

## 10. Web UI Surfaces

1. **Settings → Storage (`StorageTab` in `SettingsView.jsx`, ADMIN):**
   - **Overview & Local Policy card:** mode selector (`local_only` / `remote_primary` / `tiered` / `replicated`), `keep_local_below_bytes`, cache/spool usage meters, free disk space indicator.
   - **Backends list + Add/Edit modal:** supports `directory`, `sftp` (with inline "Probe Host Key" button that displays fingerprint for one-click pin), and `s3` (presets for AWS S3, Cloudflare R2, Backblaze B2, MinIO, Garage). Write-only secret inputs matching `openai_api_key` UX (`saved — enter new value to replace` + Clear button) + "Test Connection" button.
   - **Encryption card (OWNER to init):** status badge (`Enabled · Key ID 9f4c...`), one-time Setup Wizard with downloadable Recovery Kit `.txt` and confirmation checkbox.
   - **Backup & Integrity card:** schedule config, "Backup Now", "Sync Now", "Fast Scrub" / "Deep Scrub" buttons, recent `storage_jobs` table, plus existing Orphan Blob Cleanup panel (upgraded to show queued remote deletions).
2. **Entry Detail (`ContextRail.jsx` / `PreviewPanel.jsx`):**
   - Remove legacy "Root" metadata row (`structured_root_relpath` at `ContextRail.jsx:609`).
   - Add compact **Storage badge** showing where entry blobs live (`Local`, `Remote: Home PC SSD`, `Local + Remote`, or amber `Offline: Home PC SSD` when a required media blob is on an unreachable backend).
   - Add **Pin Locally / Allow Offload** toggle button for ADMIN users.
   - Media/preview components handle `503` with `error: "storage_backend_offline"` gracefully ("Stored on Home PC SSD, which is currently offline — Retry" instead of a broken media icon).

---

## 11. Phased Implementation Plan

Each phase is independently mergeable, leaves `cargo test --workspace` green, and verifies its own invariants before moving to the next.

### Phase 1 — Foundation: Streaming Hash, Unified Ingest, `raw_tweets` Migration, Drop `structured/`
- **New modules:**
  - `crates/archivr-core/src/ingest.rs`: `ingest_file`, `ingest_bytes`, cross-device-safe `move_or_copy_file`, canonical `raw_relpath` dedup, `last_ingested_at` update, `storage_deletions` clearing.
  - `crates/archivr-core/src/spool.rs`: `SpoolPaths` resolving `spool_dir` (`ARCHIVR_STORAGE_SPOOL_DIR` override or `<store_path>/temp`).
- **Existing files/functions changed:**
  - `crates/archivr-core/src/hash.rs`: replace `std::fs::read` in `hash_file` with 64 KiB streaming `BufReader` SHA3-256.
  - `crates/archivr-core/src/database.rs`: add `archive_meta` (auto-generate UUIDv4 on open), `storage_migrations`, `blobs.last_ingested_at` (backfilled from `created_at`), `blobs.pinned_local`; add one-time `migrate_raw_tweets_v1` (hashes existing `raw_tweets/tweet-*.json`, moves to `raw/`, `UPDATE entry_artifacts SET storage_area='raw', relpath=?, blob_id=?, logical_path='tweet-<id>.json' WHERE id=?` **in place** to preserve `ea.id ASC` indices).
  - Unify all 4 raw write sites onto `ingest`: `capture.rs::move_temp_to_raw`, `downloader/store.rs::archive_staged_file`, `font_extractor.rs:76-83`, `page_media.rs:180-185`.
  - Update all 12 `temp/` creation sites (`http.rs`, `local.rs`, `text.rs`, `singlefile.rs`, `ytdlp.rs`, `tweets.rs`, `transcriber.rs`, `export/mod.rs`, `routes.rs`) to use `SpoolPaths`; fix leaked temp dirs in `tweets.rs` and `capture.rs:2394`.
  - Stop creating `structured/` directories (`capture.rs::create_structured_root` removed; `structured_root_relpath` stored as `""`).
  - Update tweet JSON readers to resolve via `entry_artifacts` (`logical_path`): `tweets.rs:292` (check `source_identities` + `entry_artifacts` instead of `exists()`), `capture.rs::record_tweet_entry`, `capture.rs::backfill_x_article_titles`, `thread_title.rs:254-269` (sort root-first via `logical_path`), `summarizer.rs` (preserve legacy `primary_media` fallback).
  - `crates/archivr-core/src/archive.rs`: expose `ArchivePaths { archive_path, store_path, spool_path, cache_path, name, archive_uid }`.
- **Verification & tests:**
  - Streaming `hash_file` test over multi-MiB generated stream verifying identical SHA3-256 to in-memory hash.
  - Dedup test: ingest identical bytes with `.jpg` then `.jpeg` → single `blobs` row, single file, canonical `raw_relpath` returned to caller (and embedded verbatim in tweet JSON).
  - `migrate_raw_tweets_v1` test on a fixture archive with threads + single tweets: verifies `ea.id` ordering unchanged, `logical_path` populated, `thread_title` root sorting works, `backfill_x_article_titles` works, zero `raw_tweets/` or `structured/` dirs created on new captures.
  - Cross-device `move_or_copy_file` fallback test (simulated `EXDEV` helper).

### Phase 2 — `archivr-storage` Crate: Trait, `ARCHENC1` Crypto, Directory + SFTP + S3 Backends
- **Workspace Cargo.toml additions (`[workspace.dependencies]`):** `object_store = { version = "0.14", features = ["aws"] }`, `russh = "0.66"`, `russh-sftp = "4"`, `aws-lc-rs = "1"`, `bech32 = "0.12"`, `async-trait = "0.1"`, `futures = "0.3"`, `bytes = "1"`.
- **New crate `crates/archivr-storage`:**
  - `src/lib.rs`, `src/error.rs` (`StorageError` taxonomy), `src/config.rs` (`storage.toml` structs, validation, secret URI resolver `env:`/`file:`/`auth_db:`).
  - `src/crypto.rs`: `MasterKey` (Bech32m encode/decode), HKDF key hierarchy, HMAC object key derivation, `ARCHENC1` streaming encryptor + streaming Range decryptor + header LRU cache.
  - `src/backend/mod.rs`: `StorageBackend` trait, `BackendRegistry`.
  - `src/backend/directory.rs`: `DirectoryBackend` + `.archivr-backend.json` sentinel init & verification.
  - `src/backend/sftp.rs`: `SftpBackend` (`russh` + `russh-sftp`, host-key SHA-256 verification, `probe_host_key`, key+passphrase/agent/password/`authenticate_none`, connection pool, POSIX rename + Windows fallback).
  - `src/backend/s3.rs`: `S3Backend` (`object_store`, custom endpoint/path-style/CA cert/SHA256 checksums, `BufWriter` multipart, conditional-PUT probe).
  - `src/blocking.rs`: `BlockingStorage` thin sync facade for `archivr-cli` and sync callers.
- **Verification & tests:**
  - `ARCHENC1` property/unit tests: 0-byte file, exact chunk boundary (`65536`), `chunk_size + 1`, arbitrary byte ranges **crossing chunk boundaries** (single-chunk, two-chunk, multi-chunk, last partial chunk), flipped ciphertext/header/AAD bit → `CorruptData`, wrong `key_id` → `KeyMismatch`, Bech32m typo rejection.
  - `DirectoryBackend` tests: sentinel creation, happy path `put`/`get_range`/`head`/`list`/`delete`, **unplugged/unmounted directory test** (removing or changing `.archivr-backend.json` immediately returns `StorageError::Offline` and refuses writes).
  - `SftpBackend` tests: embedded `russh::server` test harness covering pinned host-key match & mismatch, passphrase-protected key, `authenticate_none`, ranged reads, and **Windows SFTP rename fallback** (mock server advertising no `posix-rename@openssh.com` and rejecting `rename` when destination exists).
  - `S3Backend` tests: `object_store::memory` / local HTTP mock S3 test covering multipart upload, ranged read, SHA-256 checksum header, and path-style requests.
  - `nix build` verification on `aarch64-darwin` and `x86_64-linux`.

### Phase 3 — Placement Schema, Read Cache, Sync `BlobReader` Bridge & Proxied Range Serve Paths
- **New modules:**
  - `crates/archivr-core/src/blob_reader.rs`: `BlobReader` trait + `MaterializedBlob` RAII pin guard + `LocalOnlyBlobReader` default.
  - `crates/archivr-storage/src/cache.rs`: bounded LRU read cache (`<cache_dir>`) with in-memory pin refcounts (never evicts active `MaterializedBlob`), single-flight `DashMap`/watch deduplication, SHA3-256 verification on populate.
  - `crates/archivr-storage/src/resolver.rs`: `StorageResolver` combining local store + read cache + prioritized online remote backends (`open_range_stream` with transparent `ARCHENC1` decryption, and `materialize`).
- **Existing files/functions changed:**
  - `crates/archivr-core/src/database.rs`: add `blob_locations`, `storage_deletions`, `storage_leases`, `storage_backend_status`, `storage_jobs`; add `backfill_local_blob_locations_v1` migration; add auth DB `storage_secrets` table + CRUD helpers.
  - `crates/archivr-core/src/{transcriber.rs, summarizer.rs, subtitles.rs, thread_title.rs, export/model.rs}`: replace direct `store_path.join(relpath)` / `resolve_artifact_path` calls with `blob_reader.materialize(sha256)`.
  - `crates/archivr-server/src/routes.rs`: upgrade `serve_blob`, `serve_artifact`, and `serve_entry_favicon` to use `StorageResolver`:
    - `ETag: "<sha3>"` + `Cache-Control: private, no-cache` + `If-None-Match` (`304`) on static/streamed responses; `private, no-store` preserved on `lol_html` page mode.
    - Direct async HTTP `Range` (`206` / `416`) streaming for remote blobs `> read_cache_small_threshold_bytes` (with streaming `ARCHENC1` decryption).
    - Structured `503` JSON (`storage_backend_offline` / `storage_key_unavailable`) when no holding backend is reachable.
  - `crates/archivr-server/src/effective_config.rs`: register all 5 `ARCHIVR_STORAGE_*` vars under new `"storage"` group and update the drift test allowed groups.
- **Verification & tests:**
  - End-to-end HTTP `serve_blob` / `serve_artifact` tests against an encrypted remote-only backend: full GET, `If-None-Match` → `304` (asserting 0 remote calls), **HTTP `Range` crossing chunk boundaries** (`206 Partial Content`, exact byte slice, `sandbox` CSP + `?vt=` CORS headers preserved), `lol_html` page-mode rewrite from remote HTML.
  - **Offline backend test:** mark/bring remote offline → `serve_blob` returns `503` with `storage_backend_offline` JSON and `Retry-After`, while local `keep_local_below_bytes` blobs still return `200`.
  - **Key loss test:** remove/corrupt master key → encrypted read returns `503` (`storage_key_unavailable` / `storage_key_mismatch`), unencrypted local blobs unaffected.
  - Concurrent burst test: 20 simultaneous requests for the same uncached remote font → single remote fetch (single-flight) + LRU eviction respects pinned `MaterializedBlob`.
  - `effective_config` drift test passes.

### Phase 4 — Background Workers (Sync, Eviction, Tombstone GC, Scrub), DB Backup/Restore & CLI
- **New modules:**
  - `crates/archivr-storage/src/workers.rs`: lease manager (`acquire`/`renew`/`release`), per-backend `drain_deletions` + `sync_uploads` loop with exponential backoff, `evict_local` engine, `scrub_backend` (fast/deep + auto-heal), `reconcile_backend`, `migrate_backend`.
  - `crates/archivr-storage/src/backup.rs`: `VACUUM INTO` snapshot creation, encrypted upload, `latest.json` atomic pointer update, retention pruning, and `restore_archive` fresh-machine rebuild.
  - `crates/archivr-cli/src/storage_cmd.rs`: `archivr storage <status|init-directory|probe-host-key|keygen|sync|evict|backup|restore|scrub|reconcile|migrate>`.
- **Existing files/functions changed:**
  - `crates/archivr-server/src/main.rs`: instantiate `StorageManager` per mounted archive in `AppState`; startup recovery resets expired `storage_leases`, stale `uploading` rows, and interrupted `storage_jobs`; spawn per-archive background coordinator tasks (sync/drain, eviction, scheduled backup).
  - `crates/archivr-server/src/routes.rs`: upgrade `GET`/`DELETE /api/archives/{id}/blob-cleanup` to DB-driven GC with `last_ingested_at` grace window + remote `storage_deletions` queueing.
  - `crates/archivr-cli/src/main.rs`: add `--archive <path>` flag, wire `BlockingStorage` into `archivr export`, register `storage` subcommand.
- **Verification & tests:**
  - **Offline spool → wake → drain → evict test:** capture blobs while remote backend is offline (succeeds locally) → bring backend online → sync uploads + verifies `stored_sha256` → `remote_primary` evicts `> 1 MiB` blobs while keeping `<= 1 MiB` blobs locally → reads succeed for both.
  - **GC vs re-ingest race test:** unreferenced blob older than grace is re-ingested → `last_ingested_at` bumped and tombstone cleared → GC skips it; second test queues a tombstone while remote is offline, re-ingests identical bytes before drain, brings remote online → `drain_deletions` sees active blob and aborts remote delete.
  - **Scrub & auto-heal test:** corrupt 1 byte of remote ciphertext on Backend A (with healthy copy on Backend B) → deep scrub detects AEAD failure, marks `corrupt`, auto-heals from Backend B → subsequent deep scrub passes.
  - **Fresh-machine restore test:** archive with encrypted blobs + migrated tweets + `remote_primary` → run `backup` → delete entire local archive dir → run `archivr storage restore` with recovery key into brand-new directory → verify wrong recovery key fails fast on `key_id` → valid key restores DB + `storage.toml` → mount in server → serve migrated tweet + Range-stream encrypted video with zero prior local download.

### Phase 5 — Admin/User APIs, React Web UI, MCP/Extension/NixOS Updates & Docs
- **Existing files/functions changed:**
  - `crates/archivr-server/src/routes.rs` (or new `crates/archivr-server/src/storage_routes.rs`): implement all storage API routes from Section 8 with exact role checks (ADMIN / OWNER / USER) and `storage_secrets` PATCH semantics.
  - `apps/web/src/api.js`: add storage API client functions.
  - `apps/web/src/components/SettingsView.jsx`: expand existing `StorageTab` (`:789-909`) with policy editor, backend CRUD + SFTP host-key probe + connection tester, OWNER encryption setup wizard + Recovery Kit download, backup/sync/scrub actions + job log, and upgraded orphan cleanup view.
  - `apps/web/src/components/ContextRail.jsx` & `PreviewPanel.jsx`: remove "Root" (`structured_root_relpath`) row, add storage placement badge, ADMIN Pin Locally / Allow Offload toggle, and graceful `503 storage_backend_offline` retry banner.
  - `apps/mcp/test/e2e/isolation.test.ts`: extend route-discovery regex to `/api/archives/{archive_id}/(info|blob-cleanup|storage/.*)` and add all new admin storage routes to `ADMIN_ROUTES`.
  - `apps/mcp/src/client/schemas.ts`: verify backward compatibility of `blob-cleanup` and `EntryDetail` schemas.
  - `flake.nix` / NixOS module (`services.archivr-server`): document optional `EnvironmentFile` / secret file paths for `storage.toml` references.
  - `docs/design/2026-12-19-remote-storage.md` + user storage docs.
- **Verification & tests:**
  - Server route auth tests (401/403 for GUEST/USER on ADMIN routes; 403 for ADMIN on OWNER `encryption/init`; `storage_secrets` never leaked in GET responses).
  - Full `cargo test --workspace`, `apps/mcp` e2e isolation test, frontend `bun run build` + `bun run test` (apps/web), and `nix build` on `aarch64-darwin` + `x86_64-linux`.

---

## 12. Implementation Notes (binding refinements to the sections above)

These refinements were made while checking the design against the code. Where they conflict with an earlier
section, this section wins.

1. **Ingest never holds the SQLite write lock during file I/O.** Connections use a 5 s `busy_timeout`, and a
   cross-device copy of a multi-GiB upload inside `BEGIN IMMEDIATE` would starve every other writer. `ingest`
   stream-hashes, places the file at its content-addressed destination (atomic temp-file + rename inside the
   destination directory; a pre-existing destination with the same content is kept), and only then opens the
   short `BEGIN IMMEDIATE` transaction that looks up / inserts `blobs`, bumps `last_ingested_at`, upserts the
   `blob_locations('local')` row and clears matching `storage_deletions`. If the transaction finds an existing row
   whose canonical `raw_relpath` differs from the path just placed, the newly placed file is removed and the
   canonical relpath is returned.
   *Refinement (race with GC):* hashing, copying and fsync of a temporary file in the destination directory happen
   outside the lock; the final same-directory `rename` into the canonical path (or dropping the temporary file when
   the canonical file already exists) happens inside that short transaction. GC and local reconciliation unlink
   files only inside a `BEGIN IMMEDIATE` transaction that re-checks no blob row or location still references them,
   so placement and deletion of one path are serialized by the SQLite write lock. The parent-directory fsync may
   follow the commit.
2. **A dedup hit whose blob has no `present` location anywhere is re-placed locally** (the staged bytes are kept
   instead of being discarded), so a blob marked `missing`/`corrupt` everywhere heals on re-capture.
3. **`archivr-core` stays synchronous** (repo rule). `ingest` checks `min_free_disk_bytes` and fails with a clear
   error when the floor is breached; evicting on disk pressure is the server's storage coordinator's job, not
   core's. SQL for every new table lives in `crates/archivr-core/src/database.rs` (single source of truth for
   schema and queries); `archivr-storage` depends on `archivr-core`, never the reverse. Core exposes the
   `BlobReader` trait; the server and CLI inject the `archivr-storage` implementation.
4. **`StorageBackend::put_stream` takes no caller-supplied SHA-256.** The worker tees the stored bytes through
   SHA-256 itself (for `blob_locations.stored_sha256`), and the S3 backend lets `object_store` compute and send
   `x-amz-checksum-sha256` (`with_checksum_algorithm(Checksum::SHA256)`). The S3 backend wraps an
   `Arc<dyn ObjectStore>` so tests run against `object_store::memory::InMemory`.
5. **`archivr-storage` defines its own `StorageError` enum.** The "anyhow everywhere, no custom error enums" rule is
   for `archivr-core`; storage needs typed classification to drive backoff, status and HTTP mapping.
6. **CLI and `auth_db:` secrets.** The CLI cannot read the server's auth DB. A `key_ref`/credential that uses
   `auth_db:` resolves to `KeyUnavailable` in the CLI; CLI-driven remote reads of encrypted blobs need an `env:` or
   `file:` reference. Local-first captures from the CLI are unaffected.
7. **Logging** stays `eprintln!` with `info:`/`warn:` prefixes (repo rule); no `tracing`.
8. **Module paths:** the web UI lives in `apps/web` and is built and tested with `bun`.

---

## 13. API Payloads (binding contract for server, web UI and MCP)

All error responses keep the server's existing shape `{"error": "<message>"}`. Storage read failures add fields:

```json
{ "error": "Storage backend \"Home PC SSD\" is currently unreachable.",
  "code": "storage_backend_offline", "backend_id": "pc-sftp", "backend_label": "Home PC SSD",
  "retry_after_seconds": 30 }
```

`code` is `StorageError::code()`: `storage_backend_offline`, `storage_backend_transient`,
`storage_backend_misconfigured`, `storage_host_key_mismatch`, `storage_key_unavailable`, `storage_key_mismatch`,
`storage_blob_corrupt`, `storage_insufficient_local_space`. Offline/transient responses also send `Retry-After`.

### `GET /api/archives/{id}/storage/status` (ADMIN)

```json
{
  "archive_uid": "550e8400-...", "configured": true,
  "policy": { "mode": "remote_primary", "keep_local_below_bytes": 1048576, "max_local_bytes": null,
              "min_local_age_hours": 168, "min_free_disk_bytes": 2147483648,
              "read_cache_max_bytes": 2147483648, "read_cache_small_threshold_bytes": 4194304 },
  "backup": { "enabled": true, "target_backends": ["pc-sftp"], "interval_minutes": 360, "retain_count": 14,
              "encrypt": true, "last_backup_at": "2026-12-19T10:00:00Z" },
  "encryption": { "enabled": true, "key_id": "9f4c2a1b8e7d6c5a", "key_loaded": true, "key_ref_kind": "auth_db" },
  "local": { "blob_count": 3097, "blob_bytes": 6497582326, "cache_bytes": 0, "spool_bytes": 0,
             "disk_free_bytes": 1500000000000, "disk_total_bytes": 2000000000000 },
  "only_local_count": 12, "only_local_bytes": 1048576,
  "backends": [ <Backend> ]
}
```

`configured` is false when `storage.toml` is absent (then `policy` holds the defaults with `mode = "local_only"`
and `backends` is empty). `key_ref_kind` is `env` | `file` | `auth_db` | `null`.

`<Backend>`:

```json
{ "id": "pc-sftp", "label": "Home PC SSD", "kind": "sftp", "enabled": true, "priority": 10,
  "required_for_eviction": true, "encrypt": true, "prefix": "archives/550e8400-...",
  "config": { "host": "pc.example.ts.net", "port": 22, "username": "archivr", "root": "/data/archivr",
              "host_key_sha256": "SHA256:...", "auth_method": "key", "pool_size": 3 },
  "secrets": { "private_key": "auth_db", "passphrase": "auth_db", "password": null },
  "status": "online", "error_code": null, "last_error": null, "last_ok_at": "...", "last_sync_at": "...",
  "last_backup_at": null, "last_scrub_at": null,
  "present_count": 3085, "present_bytes": 6496533750,
  "pending_upload_count": 12, "pending_upload_bytes": 1048576, "pending_delete_count": 0 }
```

`config` holds only the non-secret kind fields of `storage.toml` (`directory`: `path`, `expected_uuid`; `sftp`: as
above; `s3`: `bucket`, `region`, `endpoint`, `path_style`, `allow_http`, `custom_ca_cert_path`). `secrets` maps each
secret slot of the kind to the kind of reference configured (`env` | `file` | `auth_db`) or `null`; values are never
returned. Secret slots: `sftp` → `private_key`, `passphrase`, `password`; `s3` → `access_key_id`,
`secret_access_key`; `directory` → none. `status` is `online` | `degraded` | `offline` | `misconfigured` | `unknown`.

### Mutations

- `PUT /storage/policy` (ADMIN), body `{ "local": {<LocalPolicy>}, "backup": {<BackupConfig>} }` (both full
  sections) → `200` status document.
- `POST /storage/backends` (ADMIN), body
  `{ id, label, kind, enabled, priority, required_for_eviction, encrypt, prefix, config: {...},
     secrets: { "<slot>": "<value>" }, secret_refs: { "<slot>": "env:VAR" | "file:/path" },
     init_directory: false }`
  → `201 <Backend>`. A value in `secrets` is stored in the auth DB under `backend:<id>:<slot>` and referenced as
  `auth_db:`; `secret_refs` sets an `env:`/`file:` reference instead. `init_directory: true` (directory kind)
  creates the sentinel when missing and fills `expected_uuid`.
- `PATCH /storage/backends/{bid}` (ADMIN), same fields, all optional; `id` and `kind` are immutable. Secret values
  follow the `openai_api_key` rules: omitted/null = unchanged, `""` = clear, non-empty = set. → `200 <Backend>`.
- `DELETE /storage/backends/{bid}[?force=true]` (ADMIN) → `200 {"deleted": true}`; `409` when blobs exist only on
  that backend and `force` is absent.
- `POST /storage/backends/{bid}/test` (ADMIN), body `{ "write_probe": false }` →
  `200 { "ok": true, "latency_ms": 41, "detail": "...", "error_code": null, "error": null,
         "capabilities": { "conditional_put": true, "server_side_sha256": true } }` (failures are `ok: false`
  with `error_code`/`error`, still HTTP 200).
- `POST /storage/sftp/probe-host-key` (ADMIN), body `{ "host": "...", "port": 22 }` →
  `200 { "host_key_sha256": "SHA256:...", "key_type": "ssh-ed25519" }`.
- `POST /storage/encryption/init` (OWNER), body `{ "recovery_key": null | "archivrkey1...",
  "key_ref": null | "env:VAR" | "file:/path" }` (null `key_ref` stores the key in the auth DB as
  `archive:<archive_id>:master_key`) → `201 { "key_id", "recovery_key", "recovery_kit_text" }`; `409` if
  encryption is already enabled.
- `POST /storage/actions/sync` `{ "backend_id": null }`, `/actions/backup` `{}`,
  `/actions/scrub` `{ "backend_id", "mode": "fast" | "deep", "sample_percent": 100 }`,
  `/actions/reconcile` `{ "backend_id", "delete_orphans": false, "grace_seconds": 86400 }` (ADMIN) →
  `202 { "job_id": 17 }` (`storage_jobs.id`).
- `GET /storage/jobs[?kind=backup&limit=50]` (ADMIN) →
  `{ "jobs": [ { "id", "job_kind", "backend_id", "status", "summary": {...}, "error_text", "started_at",
  "finished_at" } ] }`.

### Entry placement

- `GET /api/archives/{id}/entries/{uid}/storage` (any caller who can see the entry; hidden entries answer 404) →
  ```json
  { "pinned_local": false,
    "summary": { "all_local": false, "remote_backends": ["pc-sftp"], "offline_only": false },
    "artifacts": [ { "artifact_index": 0, "artifact_role": "primary_media", "sha256": "…", "byte_size": 953_000_000,
                     "pinned_local": false, "local": false, "available": true,
                     "locations": [ { "backend_id": "pc-sftp", "backend_label": "Home PC SSD", "state": "present",
                                      "encrypted": true, "backend_status": "online" } ] } ] }
  ```
  `available` is true when the blob is local or on a backend whose status is not `offline`/`misconfigured`;
  `offline_only` is true when some artifact is unavailable.
- `POST /entries/{uid}/storage/pin` (ADMIN) `{ "pinned_local": true }` → `200` entry placement document;
  pinning a remote-only blob queues hydration back to local.
- `POST /entries/{uid}/storage/offload` (ADMIN) `{}` → `202 { "job_id": 18 }`.

### `blob-cleanup` (ADMIN)

`GET` keeps `orphaned_blob_rows`, `deletable_files`, `total_bytes` and adds `grace_seconds`,
`pending_remote_deletions`; `DELETE` keeps its existing fields and adds `queued_remote_deletions`. Both accept
`?grace_seconds=` (minimum 60, default 900) and keep the `409` active-capture guard.
