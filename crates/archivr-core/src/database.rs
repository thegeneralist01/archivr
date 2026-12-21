pub(crate) mod crawl_store;
pub mod placement;
pub mod storage_admin;
pub mod storage_ops;
pub mod store_transfer;

use anyhow::{Context, Result, bail};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub const DATABASE_FILE_NAME: &str = "archivr.sqlite";
pub const DEFAULT_USERNAME: &str = "local-admin";

// Archive and auth databases are separate files. Bump the relevant version whenever
// adding a migration; version zero includes all databases predating versioning.
const ARCHIVE_SCHEMA_VERSION: i64 = 1;
const AUTH_SCHEMA_VERSION: i64 = 1;

fn migrate_schema(
    conn: &Connection,
    version: i64,
    migrate: impl FnOnce(&Connection) -> Result<()>,
) -> Result<()> {
    // Foreign keys are connection-local, unlike journal_mode and user_version.
    conn.pragma_update(None, "foreign_keys", "ON")?;
    let current: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if current > version {
        bail!("database schema version {current} is newer than supported version {version}");
    }
    if current == version {
        return Ok(());
    }
    // Concurrent first opens can both hold a read lock while switching DELETE
    // to WAL. SQLite returns BUSY for that lock upgrade without invoking its
    // busy handler; retry only this transition, within the connection's timeout.
    let timeout_ms: u32 = conn.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
    let deadline = std::time::Duration::from_millis(u64::from(timeout_ms));
    let started = std::time::Instant::now();
    loop {
        match conn.pragma_update(None, "journal_mode", "WAL") {
            Err(error)
                if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                    && started.elapsed() < deadline =>
            {
                std::thread::sleep(
                    std::time::Duration::from_millis(10)
                        .min(deadline.saturating_sub(started.elapsed())),
                );
            }
            result => {
                result?;
                break;
            }
        }
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    // Another process may have migrated while we waited for the write lock.
    let current: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if current > version {
        bail!("database schema version {current} is newer than supported version {version}");
    }
    if current < version {
        migrate(&tx)?;
        tx.pragma_update(None, "user_version", version)?;
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn test_connection() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();
    conn
}

#[derive(Debug, Clone)]
pub struct ArchiveRun {
    pub id: i64,
    pub run_uid: String,
}

#[derive(Debug, Clone)]
pub struct ArchiveRunItem {
    pub id: i64,
    pub item_uid: String,
}

#[derive(Debug, Clone)]
pub struct ArchivedEntry {
    pub id: i64,
    pub entry_uid: String,
    pub structured_root_relpath: String,
}

#[derive(Debug, Clone)]
pub struct BlobRecord {
    pub sha256: String,
    pub byte_size: i64,
    pub mime_type: Option<String>,
    pub extension: Option<String>,
    pub raw_relpath: String,
}

#[derive(Debug, Clone)]
pub struct NewEntry {
    pub source_identity_id: i64,
    pub archive_run_id: i64,
    pub parent_entry_id: Option<i64>,
    pub root_entry_id: Option<i64>,
    pub created_by_user_id: i64,
    pub owned_by_user_id: i64,
    pub source_kind: String,
    pub entity_kind: String,
    pub title: Option<String>,
    pub visibility: String,
    pub representation_kind: String,
    pub source_metadata_json: String,
    pub display_metadata_json: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewArtifact {
    pub entry_id: i64,
    pub artifact_role: String,
    pub storage_area: String,
    pub relpath: String,
    pub blob_id: Option<i64>,
    pub logical_path: Option<String>,
    pub metadata_json: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TagRecord {
    pub id: i64,
    pub tag_uid: String,
    pub parent_tag_id: Option<i64>,
    pub name: String,
    pub slug: String,
    pub full_path: String,
}

#[derive(Debug, Clone)]
pub struct AuthUserRecord {
    pub id: i64,
    pub user_uid: String,
    pub username: String,
    pub password_hash: String,
    pub status: String,
}

#[derive(Debug, Clone)]
pub struct SessionRecord {
    pub user_id: i64,
    pub role_bits: u32,
    pub last_seen_at: String,
    pub session_uid: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ApiTokenRecord {
    pub token_uid: String,
    pub name: String,
    pub created_at: String,
    pub last_used_at: Option<String>,
    pub expires_at: Option<String>,
    /// `full` or `read`; read-scope tokens may only issue GET/HEAD requests.
    pub scope: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct CaptureJobRecord {
    pub job_uid: String,
    pub archive_id: String,
    pub run_uid: Option<String>,
    pub status: String,
    pub error_text: Option<String>,
    pub notes_json: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// Auth-DB `user_uid` of the submitter; None for CLI/legacy jobs.
    pub created_by: Option<String>,
}

/// One row of `entry_summaries` — a regenerable LLM summary of an entry.
///
/// `provider_model` is stored as `''` (not NULL) when a provider has no explicit
/// model, because SQLite treats NULLs as distinct inside a UNIQUE index and a
/// NULL model would defeat the `(entry_id, provider_kind, provider_model,
/// prompt_version, input_sha256)` dedupe key. Readers map `''` back to `None`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct EntrySummaryRecord {
    pub summary_uid: String,
    pub entry_uid: String,
    pub provider_kind: String,
    /// Model selected by the provider after resolving the requested cache-key alias.
    pub resolved_model: Option<String>,
    pub provider_model: Option<String>,
    pub prompt_version: String,
    pub input_sha256: String,
    pub status: String,
    pub summary_text: Option<String>,
    pub error_text: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
}

/// One row of `entry_transcriptions` — a standalone local transcription job.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct EntryTranscriptionRecord {
    pub transcription_uid: String,
    pub entry_uid: String,
    pub engine_kind: String,
    pub engine_model: Option<String>,
    pub language: Option<String>,
    pub status: String,
    pub error_text: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct UserSummary {
    pub user_uid: String,
    pub username: String,
    pub email: Option<String>,
    pub status: String,
    pub created_at: String,
    pub role_slugs: Vec<String>,
    pub role_bits: u32,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct RoleRecord {
    pub role_uid: String,
    pub slug: String,
    pub name: String,
    pub level: i64,
    pub bit_position: i64,
    pub is_builtin: bool,
}

/// Default reorder permission: ADMIN (bit 2) | OWNER (bit 3). Keep in sync with the SQL DEFAULT 12 in `initialize_auth_schema`.
pub const DEFAULT_REORDER_CHILDREN_ROLE_BITS: u32 = 0b1100;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct InstanceSettings {
    pub public_index_enabled: bool,
    pub public_entry_content_enabled: bool,
    pub open_registration_enabled: bool, // maps to public_archive_submission_enabled column
    pub default_entry_visibility: u32,
    /// Global default for ad-blocking via uBlock Origin Lite during WebPage captures.
    /// Per-capture requests can override this.
    pub ublock_enabled: bool,
    /// Global default for cookie-consent banner dismissal via extension during WebPage captures.
    pub cookie_ext_enabled: bool,
    /// Global default for modal-closer browser-script behavior during WebPage captures.
    pub modal_closer_enabled: bool,
    /// Role bits allowed to reorder child entries (`PUT …/children/order`).
    /// A caller may reorder iff `role_bits & reorder_children_role_bits != 0`.
    /// Only the Owner may change it. Never contains the Guest bit.
    pub reorder_children_role_bits: u32,
    /// Admin overrides for the thread-title model per summary provider kind.
    /// `None` = fall back to `ARCHIVR_*_TITLE_MODEL` env, then built-in default.
    pub title_model_anthropic_http: Option<String>,
    pub title_model_openai_compatible: Option<String>,
    pub title_model_claude_cli: Option<String>,
    pub title_model_codex_cli: Option<String>,
    /// Optional base URL for an OpenAI-compatible endpoint (e.g. `http://localhost:8318/v1`).
    pub openai_base_url: Option<String>,
    /// Optional API key for the OpenAI-compatible endpoint. Never serialized in API responses.
    #[serde(skip_serializing)]
    pub openai_api_key: Option<String>,
    /// Optional default model for the OpenAI-compatible endpoint.
    pub openai_model: Option<String>,
    /// Generate a title for every newly captured X thread (server captures only). Default off.
    pub auto_thread_title_enabled: bool,
    /// Summary provider kinds tried in order for automatic thread titles; unique, known kinds
    /// (validated by the server). Stored as a JSON array.
    pub auto_thread_title_providers: Vec<String>,
    /// Crawl defaults for captures that do not set them (see `crawl::CrawlOptions`).
    pub crawl_max_depth: u32,
    pub crawl_max_pages: u32,
    pub crawl_respect_robots: bool,
    pub crawl_include_files: bool,
    /// 0 = no limit.
    pub crawl_max_file_mib: u32,
    /// Provider kind for crawl link suggestions (`summarizer::PROVIDER_KINDS`); `None` =
    /// fall back to `ARCHIVR_CLASSIFIER_PROVIDER`, then off. See `crawl::classify`.
    pub crawl_classifier_provider: Option<String>,
    /// Classifier model override; `None` = `ARCHIVR_CLASSIFIER_MODEL`, then the title model.
    pub crawl_classifier_model: Option<String>,
    /// Output token limit (Anthropic only); `None` = `ARCHIVR_CLASSIFIER_MAX_TOKENS`, then built-in.
    pub crawl_classifier_max_tokens: Option<u32>,
    /// Per-request time limit; `None` = `ARCHIVR_CLASSIFIER_TIMEOUT_SECS`, then 30 s.
    pub crawl_classifier_timeout_secs: Option<u32>,
}

impl InstanceSettings {
    pub fn can_reorder_children(&self, role_bits: u32) -> bool {
        role_bits & self.reorder_children_role_bits != 0
    }

    /// Instance title-model override for a provider kind (trimmed, non-empty).
    pub fn title_model_override(&self, kind: &str) -> Option<&str> {
        self.title_model_slot(kind)?
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
    }

    /// Mutable column for a provider kind's title model; `None` for unknown kinds.
    pub fn title_model_slot_mut(&mut self, kind: &str) -> Option<&mut Option<String>> {
        match kind {
            "anthropic_http" => Some(&mut self.title_model_anthropic_http),
            "openai_compatible" => Some(&mut self.title_model_openai_compatible),
            "claude_cli" => Some(&mut self.title_model_claude_cli),
            "codex_cli" => Some(&mut self.title_model_codex_cli),
            _ => None,
        }
    }

    fn title_model_slot(&self, kind: &str) -> Option<&Option<String>> {
        match kind {
            "anthropic_http" => Some(&self.title_model_anthropic_http),
            "openai_compatible" => Some(&self.title_model_openai_compatible),
            "claude_cli" => Some(&self.title_model_claude_cli),
            "codex_cli" => Some(&self.title_model_codex_cli),
            _ => None,
        }
    }
    /// Returns instance-level overrides for the OpenAI-compatible provider, if any are set.
    pub fn openai_compatible_overrides(&self) -> crate::summarizer::OpenAiCompatibleOverrides {
        crate::summarizer::OpenAiCompatibleOverrides {
            base_url: self
                .openai_base_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
            api_key: self
                .openai_api_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
            model: self
                .openai_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CookieRule {
    pub rule_uid: String,
    pub url_pattern: Option<String>,
    pub pattern_kind: String,
    pub cookies_json: String,
    pub ordinal: i64,
    pub created_at: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct CollectionRecord {
    pub id: i64,
    pub collection_uid: String,
    pub name: String,
    pub slug: String,
    pub default_visibility_bits: u32,
    pub requires_auth: bool,
    pub created_at: String,
}

pub fn database_path(archive_path: &Path) -> PathBuf {
    archive_path.join(DATABASE_FILE_NAME)
}

pub fn open_or_initialize(archive_path: &Path) -> Result<Connection> {
    let conn = Connection::open(database_path(archive_path)).with_context(|| {
        format!(
            "failed to open archive database in {}",
            archive_path.display()
        )
    })?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    initialize_schema(&conn)?;
    Ok(conn)
}

/// Opens an archive database that `open_or_initialize` has already set up, without running the
/// schema/migration pass. That pass writes, so a connection opened while another connection on the
/// same thread holds a write transaction (a capture reading back a blob it just ingested) would
/// wait out `busy_timeout` and fail. Storage read paths and workers use this.
pub fn open_existing(archive_path: &Path) -> Result<Connection> {
    let conn = Connection::open(database_path(archive_path)).with_context(|| {
        format!(
            "failed to open archive database in {}",
            archive_path.display()
        )
    })?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(conn)
}

pub fn initialize_schema(conn: &Connection) -> Result<()> {
    migrate_schema(conn, ARCHIVE_SCHEMA_VERSION, migrate_archive_schema)
}

fn migrate_archive_schema(conn: &Connection) -> Result<()> {
    // Backfill legacy entries once; create_archived_entry enrolls new entries atomically.
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS users (
            id INTEGER PRIMARY KEY,
            user_uid TEXT NOT NULL UNIQUE,
            username TEXT NOT NULL UNIQUE,
            email TEXT UNIQUE,
            password_hash TEXT NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('active', 'disabled')),
            role TEXT NOT NULL CHECK (role IN ('admin', 'user')),
            created_at TEXT NOT NULL,
            last_login_at TEXT
        );

        CREATE TABLE IF NOT EXISTS instance_settings (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            public_index_enabled INTEGER NOT NULL DEFAULT 0 CHECK (public_index_enabled IN (0, 1)),
            public_entry_content_enabled INTEGER NOT NULL DEFAULT 0 CHECK (public_entry_content_enabled IN (0, 1)),
            public_archive_submission_enabled INTEGER NOT NULL DEFAULT 0 CHECK (public_archive_submission_enabled IN (0, 1)),
            cookie_ext_enabled INTEGER NOT NULL DEFAULT 1 CHECK (cookie_ext_enabled IN (0, 1))
        );

        INSERT OR IGNORE INTO instance_settings (
            id,
            public_index_enabled,
            public_entry_content_enabled,
            public_archive_submission_enabled
        ) VALUES (1, 0, 0, 0);

        CREATE TABLE IF NOT EXISTS archive_runs (
            id INTEGER PRIMARY KEY,
            run_uid TEXT NOT NULL UNIQUE,
            created_by_user_id INTEGER NOT NULL REFERENCES users(id),
            started_at TEXT NOT NULL,
            finished_at TEXT,
            status TEXT NOT NULL CHECK (status IN ('in_progress', 'completed', 'failed')),
            requested_count INTEGER NOT NULL DEFAULT 0,
            discovered_count INTEGER NOT NULL DEFAULT 0,
            completed_count INTEGER NOT NULL DEFAULT 0,
            failed_count INTEGER NOT NULL DEFAULT 0,
            error_summary TEXT
        );

        CREATE TABLE IF NOT EXISTS archive_run_items (
            id INTEGER PRIMARY KEY,
            run_id INTEGER NOT NULL REFERENCES archive_runs(id) ON DELETE CASCADE,
            item_uid TEXT NOT NULL UNIQUE,
            parent_item_id INTEGER REFERENCES archive_run_items(id),
            ordinal INTEGER NOT NULL,
            requested_locator TEXT NOT NULL,
            canonical_locator TEXT,
            source_kind TEXT NOT NULL,
            entity_kind TEXT NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('pending', 'in_progress', 'completed', 'failed')),
            error_text TEXT,
            produced_entry_id INTEGER REFERENCES archived_entries(id)
        );

        CREATE TABLE IF NOT EXISTS source_identities (
            id INTEGER PRIMARY KEY,
            source_kind TEXT NOT NULL,
            entity_kind TEXT NOT NULL,
            external_id TEXT,
            canonical_url TEXT,
            normalized_locator TEXT NOT NULL,
            identity_key TEXT NOT NULL UNIQUE
        );

        CREATE TABLE IF NOT EXISTS archived_entries (
            id INTEGER PRIMARY KEY,
            entry_uid TEXT NOT NULL UNIQUE,
            source_identity_id INTEGER NOT NULL REFERENCES source_identities(id),
            archive_run_id INTEGER NOT NULL REFERENCES archive_runs(id),
            parent_entry_id INTEGER REFERENCES archived_entries(id),
            root_entry_id INTEGER REFERENCES archived_entries(id),
            created_by_user_id INTEGER NOT NULL REFERENCES users(id),
            owned_by_user_id INTEGER NOT NULL REFERENCES users(id),
            source_kind TEXT NOT NULL,
            entity_kind TEXT NOT NULL,
            title TEXT,
            visibility TEXT NOT NULL CHECK (visibility IN ('private', 'unlisted', 'public')),
            archived_at TEXT NOT NULL,
            original_published_at TEXT,
            structured_root_relpath TEXT NOT NULL,
            representation_kind TEXT NOT NULL,
            source_metadata_json TEXT NOT NULL DEFAULT '{}',
            display_metadata_json TEXT,
            cached_bytes INTEGER NOT NULL DEFAULT 0,
            position INTEGER,
            note TEXT
        );

        CREATE TABLE IF NOT EXISTS blobs (
            id INTEGER PRIMARY KEY,
            sha256 TEXT NOT NULL UNIQUE,
            byte_size INTEGER NOT NULL,
            mime_type TEXT,
            extension TEXT,
            raw_relpath TEXT NOT NULL,
            created_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS entry_artifacts (
            id INTEGER PRIMARY KEY,
            entry_id INTEGER NOT NULL REFERENCES archived_entries(id) ON DELETE CASCADE,
            artifact_role TEXT NOT NULL,
            storage_area TEXT NOT NULL CHECK (storage_area IN ('raw', 'raw_tweets', 'structured')),
            relpath TEXT NOT NULL,
            blob_id INTEGER REFERENCES blobs(id),
            logical_path TEXT,
            metadata_json TEXT
        );

        CREATE TABLE IF NOT EXISTS tags (
            id INTEGER PRIMARY KEY,
            tag_uid TEXT NOT NULL UNIQUE,
            parent_tag_id INTEGER REFERENCES tags(id),
            name TEXT NOT NULL,
            slug TEXT NOT NULL,
            full_path TEXT NOT NULL UNIQUE
        );

        CREATE TABLE IF NOT EXISTS entry_tag_assignments (
            entry_id INTEGER NOT NULL REFERENCES archived_entries(id) ON DELETE CASCADE,
            tag_id INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
            PRIMARY KEY (entry_id, tag_id)
        );

        CREATE TABLE IF NOT EXISTS capture_jobs (
            id          INTEGER PRIMARY KEY,
            job_uid     TEXT NOT NULL UNIQUE,
            archive_id  TEXT NOT NULL,
            run_uid     TEXT,
            status      TEXT NOT NULL CHECK (status IN ('pending','running','completed','failed')) DEFAULT 'pending',
            error_text  TEXT,
            notes_json  TEXT,
            created_at  TEXT NOT NULL,
            updated_at  TEXT NOT NULL,
            created_by  TEXT
        );
        CREATE TABLE IF NOT EXISTS entry_summaries (
            id INTEGER PRIMARY KEY,
            summary_uid TEXT NOT NULL UNIQUE,
            entry_id INTEGER NOT NULL REFERENCES archived_entries(id) ON DELETE CASCADE,
            provider_kind TEXT NOT NULL,
            provider_model TEXT NOT NULL DEFAULT '',
            resolved_model TEXT,
            prompt_version TEXT NOT NULL,
            input_sha256 TEXT NOT NULL,
            status TEXT NOT NULL CHECK(status IN ('pending','running','completed','failed')),
            summary_text TEXT,
            error_text TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            completed_at TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_entry_summaries_entry_updated
            ON entry_summaries(entry_id, updated_at DESC);
        CREATE INDEX IF NOT EXISTS idx_entry_summaries_cache_lookup
            ON entry_summaries(entry_id, provider_kind, provider_model, prompt_version, input_sha256, status);
        CREATE TABLE IF NOT EXISTS entry_transcriptions (
            id INTEGER PRIMARY KEY,
            transcription_uid TEXT NOT NULL UNIQUE,
            entry_id INTEGER NOT NULL REFERENCES archived_entries(id) ON DELETE CASCADE,
            engine_kind TEXT NOT NULL,
            engine_model TEXT NOT NULL DEFAULT '',
            language TEXT,
            status TEXT NOT NULL CHECK(status IN ('pending','running','completed','failed')),
            error_text TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            completed_at TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_entry_transcriptions_entry_updated
            ON entry_transcriptions(entry_id, updated_at DESC);
        CREATE TABLE IF NOT EXISTS entry_search_text (
            entry_id INTEGER NOT NULL REFERENCES archived_entries(id) ON DELETE CASCADE,
            field TEXT NOT NULL,
            text TEXT NOT NULL,
            PRIMARY KEY (entry_id, field)
        );
        CREATE TABLE IF NOT EXISTS entry_search_index (
            entry_id INTEGER PRIMARY KEY REFERENCES archived_entries(id) ON DELETE CASCADE,
            version INTEGER NOT NULL,
            artifact_sig TEXT NOT NULL,
            indexed_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_capture_jobs_status ON capture_jobs(status);
        CREATE INDEX IF NOT EXISTS idx_archive_run_items_run_id ON archive_run_items(run_id);
        CREATE INDEX IF NOT EXISTS idx_archived_entries_source_identity_id ON archived_entries(source_identity_id);
        CREATE INDEX IF NOT EXISTS idx_archived_entries_created_by_user_id ON archived_entries(created_by_user_id);
        CREATE INDEX IF NOT EXISTS idx_archived_entries_parent_entry_id ON archived_entries(parent_entry_id);
        CREATE INDEX IF NOT EXISTS idx_archived_entries_root_entry_id ON archived_entries(root_entry_id);
        CREATE INDEX IF NOT EXISTS idx_archived_entries_visibility ON archived_entries(visibility);
        CREATE INDEX IF NOT EXISTS idx_entry_artifacts_entry_id ON entry_artifacts(entry_id);
        CREATE INDEX IF NOT EXISTS idx_entry_artifacts_blob_id ON entry_artifacts(blob_id);
        CREATE INDEX IF NOT EXISTS idx_tags_parent_tag_id ON tags(parent_tag_id);
        CREATE INDEX IF NOT EXISTS idx_entry_tag_assignments_tag_id ON entry_tag_assignments(tag_id);

        CREATE TABLE IF NOT EXISTS collections (
            id                      INTEGER PRIMARY KEY,
            collection_uid          TEXT NOT NULL UNIQUE,
            name                    TEXT NOT NULL,
            slug                    TEXT NOT NULL UNIQUE,
            default_visibility_bits INTEGER NOT NULL DEFAULT 2,
            requires_auth           INTEGER NOT NULL DEFAULT 1,
            created_at              TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS collection_entries (
            collection_id   INTEGER NOT NULL REFERENCES collections(id) ON DELETE CASCADE,
            entry_id        INTEGER NOT NULL REFERENCES archived_entries(id) ON DELETE CASCADE,
            visibility_bits INTEGER NOT NULL DEFAULT 2,
            added_at        TEXT NOT NULL,
            PRIMARY KEY (collection_id, entry_id)
        );

        CREATE INDEX IF NOT EXISTS idx_collection_entries_entry_id ON collection_entries(entry_id);
        CREATE INDEX IF NOT EXISTS idx_collection_entries_collection_id ON collection_entries(collection_id);

        -- Seed default collection (idempotent)
        INSERT OR IGNORE INTO collections (collection_uid, name, slug, default_visibility_bits, created_at)
        VALUES ('coll_default', 'All Entries', '_default_', 2, datetime('now'));

        -- Migrate existing entries to default collection (idempotent)
        INSERT OR IGNORE INTO collection_entries (collection_id, entry_id, visibility_bits, added_at)
        SELECT
            (SELECT id FROM collections WHERE slug = '_default_'),
            ae.id,
            CASE ae.visibility
                WHEN 'public'   THEN 3
                WHEN 'unlisted' THEN 2
                ELSE            0
            END,
            ae.archived_at
        FROM archived_entries ae;
        "#,
    )?;

    // Migration: add cached_bytes column to existing databases.
    // New databases already have it from the DDL above; the column check is
    // the idiomatic SQLite way to run a migration exactly once.
    let column_exists: bool = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('archived_entries') WHERE name = 'cached_bytes'",
        [],
        |row| row.get::<_, i64>(0),
    )? > 0;
    if !column_exists {
        conn.execute_batch(
            "ALTER TABLE archived_entries ADD COLUMN cached_bytes INTEGER NOT NULL DEFAULT 0;
             UPDATE archived_entries
             SET cached_bytes = (
                 SELECT COALESCE(SUM(b.byte_size), 0)
                 FROM entry_artifacts ea
                 JOIN blobs b ON b.id = ea.blob_id
                 WHERE ea.entry_id = archived_entries.id
                   AND ea.blob_id IS NOT NULL
                   AND ea.artifact_role != 'avatar'
                   AND EXISTS (
                       SELECT 1
                       FROM entry_artifacts ea2
                       JOIN archived_entries e2 ON e2.id = ea2.entry_id
                       WHERE ea2.blob_id = ea.blob_id
                         AND (e2.archived_at < archived_entries.archived_at
                              OR (e2.archived_at = archived_entries.archived_at
                                  AND e2.id < archived_entries.id))
                   )
             );",
        )?;
    } else {
        // Re-migration: strip avatar blobs from cached_bytes on entries that
        // already had the column populated before this filter was introduced.
        // Scoped to entries with avatar artifacts only; fast and idempotent.
        conn.execute_batch(
            "UPDATE archived_entries
             SET cached_bytes = (
                 SELECT COALESCE(SUM(b.byte_size), 0)
                 FROM entry_artifacts ea
                 JOIN blobs b ON b.id = ea.blob_id
                 WHERE ea.entry_id = archived_entries.id
                   AND ea.blob_id IS NOT NULL
                   AND ea.artifact_role != 'avatar'
                   AND EXISTS (
                       SELECT 1
                       FROM entry_artifacts ea2
                       JOIN archived_entries e2 ON e2.id = ea2.entry_id
                       WHERE ea2.blob_id = ea.blob_id
                         AND (e2.archived_at < archived_entries.archived_at
                              OR (e2.archived_at = archived_entries.archived_at
                                  AND e2.id < archived_entries.id))
                   )
             )
             WHERE id IN (
                 SELECT DISTINCT entry_id FROM entry_artifacts WHERE artifact_role = 'avatar'
             );",
        )?;
    }

    initialize_storage_schema(conn)?;

    // Migration: add notes_json column to existing capture_jobs tables.
    // Silently ignored when the column already exists (idempotent).
    let _ = conn.execute("ALTER TABLE capture_jobs ADD COLUMN notes_json TEXT", []);
    // Migration: add created_by (auth-DB `user_uid` of the submitter; NULL for
    // pre-migration and CLI rows). The index follows the ALTER so legacy tables
    // have the column by the time it is created.
    let _ = conn.execute("ALTER TABLE capture_jobs ADD COLUMN created_by TEXT", []);
    crawl_store::initialize_crawl_schema(conn)?;
    store_transfer::initialize_schema(conn)?;
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_capture_jobs_created_by ON capture_jobs(created_by);",
    )?;
    // Provider responses may resolve a requested alias to a concrete model.
    // Keep that display-only value outside the cache key.
    let _ = conn.execute(
        "ALTER TABLE entry_summaries ADD COLUMN resolved_model TEXT",
        [],
    );
    // Migration: user-written capture note (`entry_note`). Silently ignored
    // when the column already exists (idempotent).
    let _ = conn.execute("ALTER TABLE archived_entries ADD COLUMN note TEXT", []);
    // Migration: add requires_auth column to existing collections tables.
    // Silently ignored when the column already exists (idempotent).
    let _ = conn.execute(
        "ALTER TABLE collections ADD COLUMN requires_auth INTEGER NOT NULL DEFAULT 1",
        [],
    );

    // Migration: persisted sibling order for child entries (`position`).
    // NULL for roots; 0-based per parent for children. The backfill reproduces
    // the previous implicit child order (archived_at ASC, id ASC) so existing
    // archives render unchanged. New DBs get the column from the DDL above and
    // skip this (they have no rows to backfill).
    let has_position = |conn: &Connection| -> Result<bool> {
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('archived_entries') WHERE name = 'position'",
            [],
            |row| row.get::<_, i64>(0),
        )? > 0)
    };
    if !has_position(conn)? {
        conn.execute_batch(
            "ALTER TABLE archived_entries ADD COLUMN position INTEGER;
             UPDATE archived_entries
             SET position = (
                 SELECT COUNT(*) FROM archived_entries s
                 WHERE s.parent_entry_id = archived_entries.parent_entry_id
                   AND (s.archived_at < archived_entries.archived_at
                        OR (s.archived_at = archived_entries.archived_at
                            AND s.id < archived_entries.id))
             )
             WHERE parent_entry_id IS NOT NULL;",
        )?;
    }
    // Sibling-order lookups: list_child_entries ORDER BY and the MAX(position)
    // append in create_archived_entry. Created after the migration because the
    // column may not exist yet when the main DDL batch runs.
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_archived_entries_parent_position
             ON archived_entries(parent_entry_id, position)",
        [],
    )?;

    // Summary attempts used to be unique by cache key, which meant forced
    // regeneration erased the last completed result. Rebuild that small table
    // without the cache-key constraint while retaining all existing rows.
    let summary_table_sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'entry_summaries'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if summary_table_sql.as_deref().is_some_and(|sql| {
        sql.contains(
            "UNIQUE(entry_id, provider_kind, provider_model, prompt_version, input_sha256)",
        )
    }) {
        conn.execute_batch(
            "CREATE TABLE entry_summaries_rebuilt (
                 id INTEGER PRIMARY KEY,
                 summary_uid TEXT NOT NULL UNIQUE,
                 entry_id INTEGER NOT NULL REFERENCES archived_entries(id) ON DELETE CASCADE,
                 provider_kind TEXT NOT NULL,
                 provider_model TEXT NOT NULL DEFAULT '',
                 resolved_model TEXT,
                 prompt_version TEXT NOT NULL,
                 input_sha256 TEXT NOT NULL,
                 status TEXT NOT NULL CHECK(status IN ('pending','running','completed','failed')),
                 summary_text TEXT,
                 error_text TEXT,
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL,
                 completed_at TEXT
             );
             INSERT INTO entry_summaries_rebuilt
             SELECT id, summary_uid, entry_id, provider_kind, COALESCE(provider_model, ''),
                    resolved_model, prompt_version, input_sha256, status, summary_text, error_text,
                    created_at, updated_at, completed_at
             FROM entry_summaries;
             DROP TABLE entry_summaries;
             ALTER TABLE entry_summaries_rebuilt RENAME TO entry_summaries;
             CREATE INDEX idx_entry_summaries_entry_updated
                 ON entry_summaries(entry_id, updated_at DESC);
             CREATE INDEX idx_entry_summaries_cache_lookup
                 ON entry_summaries(entry_id, provider_kind, provider_model, prompt_version, input_sha256, status);",
        )?;
    }

    Ok(())
}

/// Stable archive identity, created once even when several processes open an archive.
pub fn archive_uid(conn: &Connection) -> Result<String> {
    Ok(conn.query_row(
        "SELECT archive_uid FROM archive_meta WHERE id = 1",
        [],
        |row| row.get(0),
    )?)
}

fn initialize_storage_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS archive_meta (
            id INTEGER PRIMARY KEY CHECK(id = 1), archive_uid TEXT NOT NULL, created_at TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS storage_migrations (name TEXT PRIMARY KEY, applied_at TEXT NOT NULL);
         CREATE INDEX IF NOT EXISTS idx_blobs_raw_relpath ON blobs(raw_relpath);
         CREATE TABLE IF NOT EXISTS blob_locations (
            blob_id INTEGER NOT NULL REFERENCES blobs(id) ON DELETE CASCADE,
            backend_id TEXT NOT NULL,
            state TEXT NOT NULL CHECK(state IN ('present','uploading','missing','corrupt')),
            object_key TEXT NOT NULL, stored_size INTEGER NOT NULL, stored_sha256 TEXT,
            encrypted INTEGER NOT NULL DEFAULT 0, key_id TEXT, verified_at TEXT, last_error TEXT,
            retry_count INTEGER NOT NULL DEFAULT 0, next_retry_at TEXT, updated_at TEXT NOT NULL,
            PRIMARY KEY(blob_id, backend_id));
         CREATE INDEX IF NOT EXISTS idx_blob_locations_backend_state ON blob_locations(backend_id,state,next_retry_at);
         CREATE INDEX IF NOT EXISTS idx_blob_locations_object_key ON blob_locations(backend_id,object_key);
         CREATE TABLE IF NOT EXISTS storage_deletions (
            id INTEGER PRIMARY KEY AUTOINCREMENT, backend_id TEXT NOT NULL, object_key TEXT NOT NULL,
            blob_sha256 TEXT NOT NULL, created_at TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
            next_retry_at TEXT, last_error TEXT, UNIQUE(backend_id,object_key));
         CREATE INDEX IF NOT EXISTS idx_storage_deletions_due ON storage_deletions(backend_id,next_retry_at);
         CREATE INDEX IF NOT EXISTS idx_storage_deletions_sha ON storage_deletions(blob_sha256);
         CREATE TABLE IF NOT EXISTS storage_leases (
            lease_key TEXT PRIMARY KEY, owner_id TEXT NOT NULL, acquired_at TEXT NOT NULL, expires_at TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS storage_backend_status (
            backend_id TEXT PRIMARY KEY, status TEXT NOT NULL CHECK(status IN ('online','degraded','offline','misconfigured')),
            last_ok_at TEXT, last_error_at TEXT, last_error TEXT, error_code TEXT,
            consecutive_failures INTEGER NOT NULL DEFAULT 0, next_probe_at TEXT,
            last_sync_at TEXT, last_backup_at TEXT, last_scrub_at TEXT);
         CREATE TABLE IF NOT EXISTS storage_jobs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            job_kind TEXT NOT NULL CHECK(job_kind IN ('sync','evict','backup','scrub','reconcile','migrate')),
            backend_id TEXT, status TEXT NOT NULL CHECK(status IN ('running','completed','failed')),
            summary_json TEXT NOT NULL DEFAULT '{}', error_text TEXT, started_at TEXT NOT NULL, finished_at TEXT);
         CREATE INDEX IF NOT EXISTS idx_storage_jobs_kind_started ON storage_jobs(job_kind,started_at DESC);"
    )?;
    let _ = conn.execute(
        "ALTER TABLE blobs ADD COLUMN pinned_local INTEGER NOT NULL DEFAULT 0",
        [],
    );
    let _ = conn.execute("ALTER TABLE blobs ADD COLUMN last_ingested_at TEXT", []);
    let has_identity: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM archive_meta WHERE id=1)",
        [],
        |row| row.get(0),
    )?;
    if !has_identity {
        conn.execute(
            "INSERT OR IGNORE INTO archive_meta(id,archive_uid,created_at) VALUES(1,?1,?2)",
            params![Uuid::new_v4().to_string(), now_timestamp()],
        )?;
    }
    if !storage_migration_applied(conn, "backfill_local_blob_locations_v1")? {
        conn.execute(
            "UPDATE blobs SET last_ingested_at = created_at WHERE last_ingested_at IS NULL",
            [],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO blob_locations(blob_id,backend_id,state,object_key,stored_size,updated_at)
             SELECT id,'local','present',raw_relpath,byte_size,?1 FROM blobs",
            [now_timestamp()],
        )?;
        mark_storage_migration(conn, "backfill_local_blob_locations_v1")?;
    }
    Ok(())
}

pub fn storage_migration_applied(conn: &Connection, name: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM storage_migrations WHERE name = ?1)",
        [name],
        |row| row.get(0),
    )?)
}

pub fn mark_storage_migration(conn: &Connection, name: &str) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO storage_migrations(name,applied_at) VALUES(?1,?2)",
        params![name, now_timestamp()],
    )?;
    Ok(())
}

/// Chooses the canonical path and publishes prepared bytes under the same short
/// write lock as placement metadata. `publish` may only perform the final atomic
/// rename/unlink and SQL reads: hashing, copying and file fsync must finish first.
pub(crate) fn commit_ingested_blob(
    conn: &Connection,
    blob: &BlobRecord,
    publish: impl FnOnce(&Connection, &BlobRecord) -> Result<()>,
) -> Result<(i64, BlobRecord, bool)> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    crate::crawl::check_publication_fence(&tx)?;
    let existing = get_blob_by_sha256(&tx, &blob.sha256)?;
    let reused = existing.is_some();
    let canonical = existing.unwrap_or_else(|| blob.clone());
    publish(&tx, &canonical)?;
    tx.execute(
        "INSERT OR IGNORE INTO blobs(sha256,byte_size,mime_type,extension,raw_relpath,created_at,last_ingested_at)
         VALUES(?1,?2,?3,?4,?5,?6,?6)",
        params![blob.sha256,blob.byte_size,blob.mime_type,blob.extension,blob.raw_relpath,now_timestamp()],
    )?;
    let id = blob_id_by_sha256(&tx, &blob.sha256)?.context("ingested blob disappeared")?;
    tx.execute(
        "UPDATE blobs SET last_ingested_at = ?1 WHERE id = ?2",
        params![now_timestamp(), id],
    )?;
    tx.execute(
        "DELETE FROM storage_deletions WHERE blob_sha256 = ?1",
        [&blob.sha256],
    )?;
    tx.execute(
        "INSERT INTO blob_locations(blob_id,backend_id,state,object_key,stored_size,verified_at,updated_at)
         VALUES(?1,'local','present',?2,?3,?4,?4)
         ON CONFLICT(blob_id,backend_id) DO UPDATE SET state='present',object_key=excluded.object_key,
         stored_size=excluded.stored_size,encrypted=0,key_id=NULL,stored_sha256=NULL,
         verified_at=excluded.verified_at,updated_at=excluded.updated_at,last_error=NULL,retry_count=0,next_retry_at=NULL",
        params![id,canonical.raw_relpath,canonical.byte_size,now_timestamp()],
    )?;
    tx.commit()?;
    Ok((id, canonical, reused))
}

/// Marks an existing blob as re-captured without claiming any new physical placement.
pub fn touch_ingested_blob(conn: &Connection, blob_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE blobs SET last_ingested_at=?1 WHERE id=?2",
        params![now_timestamp(), blob_id],
    )?;
    conn.execute(
        "DELETE FROM storage_deletions WHERE blob_sha256=(SELECT sha256 FROM blobs WHERE id=?1)",
        [blob_id],
    )?;
    Ok(())
}

pub(crate) fn local_blob_is_present(conn: &Connection, sha256: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM blob_locations l JOIN blobs b ON b.id=l.blob_id
         WHERE b.sha256=?1 AND l.backend_id='local' AND l.state='present')",
        [sha256],
        |row| row.get(0),
    )?)
}

pub fn blob_id_by_sha256(conn: &Connection, sha256: &str) -> Result<Option<i64>> {
    Ok(conn
        .query_row("SELECT id FROM blobs WHERE sha256 = ?1", [sha256], |row| {
            row.get(0)
        })
        .optional()?)
}

pub fn blob_by_relpath(conn: &Connection, relpath: &str) -> Result<Option<(i64, BlobRecord)>> {
    Ok(conn.query_row(
        "SELECT id,sha256,byte_size,mime_type,extension,raw_relpath FROM blobs WHERE raw_relpath=?1",
        [relpath], |row| Ok((row.get(0)?, BlobRecord {
            sha256:row.get(1)?, byte_size:row.get(2)?, mime_type:row.get(3)?,
            extension:row.get(4)?, raw_relpath:row.get(5)?,
        })),
    ).optional()?)
}

/// Resolves logical tweet filenames without depending on their physical storage layout.
pub fn tweet_artifact_relpath(
    conn: &Connection,
    entry_id: i64,
    tweet_id: &str,
) -> Result<Option<String>> {
    Ok(conn.query_row(
        "SELECT relpath FROM entry_artifacts WHERE entry_id = ?1 AND artifact_role = 'raw_tweet_json'
         AND logical_path = ?2 ORDER BY id LIMIT 1",
        params![entry_id,format!("tweet-{tweet_id}.json")], |row| row.get(0),
    ).optional()?)
}

pub fn existing_tweet_relpath(conn: &Connection, tweet_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT ea.relpath FROM entry_artifacts ea JOIN archived_entries e ON e.id=ea.entry_id
         JOIN source_identities si ON si.id=e.source_identity_id
         WHERE si.source_kind='x' AND si.external_id=?1 AND ea.artifact_role='raw_tweet_json'
         AND ea.logical_path=?2 ORDER BY ea.id DESC LIMIT 1",
            params![tweet_id, format!("tweet-{tweet_id}.json")],
            |row| row.get(0),
        )
        .optional()?)
}

pub fn legacy_tweet_artifacts(conn: &Connection) -> Result<Vec<(i64, String)>> {
    let mut stmt=conn.prepare("SELECT id,relpath FROM entry_artifacts WHERE storage_area='raw_tweets' AND artifact_role='raw_tweet_json' ORDER BY id")?;
    Ok(stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn migrate_tweet_artifact(
    conn: &Connection,
    id: i64,
    relpath: &str,
    blob_id: i64,
    logical_path: &str,
) -> Result<()> {
    conn.execute("UPDATE entry_artifacts SET storage_area='raw',relpath=?1,blob_id=?2,logical_path=?3 WHERE id=?4 AND storage_area='raw_tweets'",
        params![relpath,blob_id,logical_path,id])?;
    Ok(())
}

pub fn get_storage_secret(conn: &Connection, secret_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT value_text FROM storage_secrets WHERE secret_id=?1",
            [secret_id],
            |row| row.get(0),
        )
        .optional()?)
}
pub fn set_storage_secret(
    conn: &Connection,
    secret_id: &str,
    value: &str,
    updated_by: Option<i64>,
) -> Result<()> {
    conn.execute("INSERT INTO storage_secrets(secret_id,value_text,updated_at,updated_by) VALUES(?1,?2,?3,?4)
        ON CONFLICT(secret_id) DO UPDATE SET value_text=excluded.value_text,updated_at=excluded.updated_at,updated_by=excluded.updated_by",
        params![secret_id,value,now_timestamp(),updated_by])?;
    Ok(())
}
pub fn delete_storage_secret(conn: &Connection, secret_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM storage_secrets WHERE secret_id=?1",
        [secret_id],
    )?;
    Ok(())
}
pub fn storage_secret_is_set(conn: &Connection, secret_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM storage_secrets WHERE secret_id=?1)",
        [secret_id],
        |row| row.get(0),
    )?)
}

pub fn initialize_auth_schema(conn: &Connection) -> Result<()> {
    migrate_schema(conn, AUTH_SCHEMA_VERSION, migrate_auth_schema)
}

fn migrate_auth_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS roles (
            id           INTEGER PRIMARY KEY,
            role_uid     TEXT NOT NULL UNIQUE,
            slug         TEXT NOT NULL UNIQUE,
            name         TEXT NOT NULL,
            level        INTEGER NOT NULL,
            bit_position INTEGER NOT NULL UNIQUE,
            is_builtin   INTEGER NOT NULL DEFAULT 0 CHECK (is_builtin IN (0, 1))
        );

        INSERT OR IGNORE INTO roles (role_uid, slug, name, level, bit_position, is_builtin) VALUES
            ('role-guest', 'guest', 'Guest',  0, 0, 1),
            ('role-user',  'user',  'User',   1, 1, 1),
            ('role-admin', 'admin', 'Admin',  3, 2, 1),
            ('role-owner', 'owner', 'Owner',  4, 3, 1);

        CREATE TABLE IF NOT EXISTS user_roles (
            user_id             INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            role_id             INTEGER NOT NULL REFERENCES roles(id),
            assigned_at         TEXT NOT NULL,
            assigned_by_user_id INTEGER REFERENCES users(id),
            PRIMARY KEY (user_id, role_id)
        );

        CREATE TABLE IF NOT EXISTS sessions (
            id           INTEGER PRIMARY KEY,
            session_uid  TEXT NOT NULL UNIQUE,
            user_id      INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            role_bits    INTEGER NOT NULL,
            created_at   TEXT NOT NULL,
            last_seen_at TEXT NOT NULL,
            expires_at   TEXT NOT NULL,
            user_agent   TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_sessions_user_id ON sessions(user_id);

        CREATE TABLE IF NOT EXISTS api_tokens (
            id           INTEGER PRIMARY KEY,
            token_uid    TEXT NOT NULL UNIQUE,
            user_id      INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            token_hash   TEXT NOT NULL UNIQUE,
            name         TEXT NOT NULL,
            created_at   TEXT NOT NULL,
            last_used_at TEXT,
            expires_at   TEXT,
            scope        TEXT NOT NULL DEFAULT 'full'
        );
        CREATE INDEX IF NOT EXISTS idx_api_tokens_user_id ON api_tokens(user_id);

        CREATE TABLE IF NOT EXISTS instance_settings (
            id                                 INTEGER PRIMARY KEY CHECK (id = 1),
            public_index_enabled               INTEGER NOT NULL DEFAULT 0 CHECK (public_index_enabled IN (0, 1)),
            public_entry_content_enabled       INTEGER NOT NULL DEFAULT 0 CHECK (public_entry_content_enabled IN (0, 1)),
            public_archive_submission_enabled  INTEGER NOT NULL DEFAULT 0 CHECK (public_archive_submission_enabled IN (0, 1)),
            default_entry_visibility           INTEGER NOT NULL DEFAULT 2,
            ublock_enabled                     INTEGER NOT NULL DEFAULT 1 CHECK (ublock_enabled IN (0, 1)),
            cookie_ext_enabled                 INTEGER NOT NULL DEFAULT 1 CHECK (cookie_ext_enabled IN (0, 1)),
            modal_closer_enabled               INTEGER NOT NULL DEFAULT 1 CHECK (modal_closer_enabled IN (0, 1)),
            reorder_children_role_bits         INTEGER NOT NULL DEFAULT 12,
            title_model_anthropic_http         TEXT,
            title_model_openai_compatible      TEXT,
            title_model_claude_cli             TEXT,
            title_model_codex_cli              TEXT,
            openai_base_url                    TEXT,
            openai_api_key                     TEXT,
            openai_model                       TEXT
        );

        INSERT OR IGNORE INTO instance_settings
            (id, public_index_enabled, public_entry_content_enabled,
             public_archive_submission_enabled, default_entry_visibility)
        VALUES (1, 0, 0, 0, 2);

        CREATE TABLE IF NOT EXISTS users (
            id            INTEGER PRIMARY KEY,
            user_uid      TEXT NOT NULL UNIQUE,
            username      TEXT NOT NULL UNIQUE,
            email         TEXT UNIQUE,
            password_hash TEXT NOT NULL,
            display_name  TEXT,
            status        TEXT NOT NULL CHECK (status IN ('active', 'disabled')),
            role          TEXT NOT NULL CHECK (role IN ('admin', 'user')),
            created_at    TEXT NOT NULL,
            last_login_at TEXT,
            summary_provider TEXT
        );

        CREATE TABLE IF NOT EXISTS storage_secrets (
            secret_id TEXT PRIMARY KEY,
            value_text TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            updated_by INTEGER
        );

        CREATE TABLE IF NOT EXISTS cookie_rules (
            id           INTEGER PRIMARY KEY,
            rule_uid     TEXT NOT NULL UNIQUE,
            url_pattern  TEXT,
            pattern_kind TEXT NOT NULL DEFAULT 'global',
            cookies_json TEXT NOT NULL DEFAULT '{}',
            ordinal      INTEGER NOT NULL DEFAULT 0,
            created_at   TEXT NOT NULL
        );

        -- Every custom-role bit ever handed out, including bits whose role was deleted.
        -- Bits are never reused: archives store visibility masks
        -- (collection_entries.visibility_bits) that still carry a deleted role's bit,
        -- so a new role given that bit would inherit access to the old hidden entries.
        -- No foreign key on purpose: the row must outlive the roles row it describes.
        CREATE TABLE IF NOT EXISTS role_bit_allocations (
            bit_position INTEGER PRIMARY KEY,
            role_uid     TEXT NOT NULL,
            allocated_at TEXT NOT NULL
        );
        "#,
    )?;
    // Add display_name column to users if not present (idempotent migration)
    let _ = conn.execute("ALTER TABLE users ADD COLUMN display_name TEXT", []);
    // Add humanize_slugs column to users if not present (idempotent migration)
    let _ = conn.execute(
        "ALTER TABLE users ADD COLUMN humanize_slugs INTEGER NOT NULL DEFAULT 0",
        [],
    );
    // Add summary_provider column to users if not present (idempotent migration)
    let _ = conn.execute("ALTER TABLE users ADD COLUMN summary_provider TEXT", []);

    // Add scope column to api_tokens if not present ('full' | 'read'; idempotent migration)
    let _ = conn.execute(
        "ALTER TABLE api_tokens ADD COLUMN scope TEXT NOT NULL DEFAULT 'full'",
        [],
    );

    // Add ublock_enabled column to instance_settings if not present (idempotent migration)
    let _ = conn.execute(
        "ALTER TABLE instance_settings ADD COLUMN ublock_enabled INTEGER NOT NULL DEFAULT 1",
        [],
    );
    // Add cookie_ext_enabled column to instance_settings if not present (idempotent migration)
    let _ = conn.execute(
        "ALTER TABLE instance_settings ADD COLUMN cookie_ext_enabled INTEGER NOT NULL DEFAULT 1",
        [],
    );
    // Add modal_closer_enabled column to instance_settings if not present (idempotent migration)
    let _ = conn.execute(
        "ALTER TABLE instance_settings ADD COLUMN modal_closer_enabled INTEGER NOT NULL DEFAULT 1",
        [],
    );
    // Add reorder_children_role_bits (ADMIN|OWNER = 12 by default) if not present (idempotent migration)
    let _ = conn.execute(
        "ALTER TABLE instance_settings ADD COLUMN reorder_children_role_bits INTEGER NOT NULL DEFAULT 12",
        [],
    );
    // Add nullable per-provider thread-title model overrides (idempotent migration)
    for column in [
        "title_model_anthropic_http",
        "title_model_openai_compatible",
        "title_model_claude_cli",
        "title_model_codex_cli",
    ] {
        let _ = conn.execute(
            &format!("ALTER TABLE instance_settings ADD COLUMN {column} TEXT"),
            [],
        );
    }
    // Add OpenAI-compatible configuration to instance_settings if not present (idempotent migration)
    for column in ["openai_base_url", "openai_api_key", "openai_model"] {
        let _ = conn.execute(
            &format!("ALTER TABLE instance_settings ADD COLUMN {column} TEXT"),
            [],
        );
    }
    // Automatic thread titles: off by default, ordered provider kinds as a JSON array (idempotent migration)
    let _ = conn.execute(
        "ALTER TABLE instance_settings ADD COLUMN auto_thread_title_enabled INTEGER NOT NULL DEFAULT 0",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE instance_settings ADD COLUMN auto_thread_title_providers TEXT NOT NULL DEFAULT '[]'",
        [],
    );
    // Crawl capture defaults (idempotent migration)
    for (column, default) in [
        ("crawl_max_depth", 3),
        ("crawl_max_pages", 100),
        ("crawl_respect_robots", 1),
        ("crawl_include_files", 1),
        ("crawl_max_file_mib", 0),
    ] {
        let _ = conn.execute(
            &format!(
                "ALTER TABLE instance_settings ADD COLUMN {column} INTEGER NOT NULL DEFAULT {default}"
            ),
            [],
        );
    }
    // Crawl link classifier settings, all nullable = env / built-in fallback (idempotent migration)
    for (column, kind) in [
        ("crawl_classifier_provider", "TEXT"),
        ("crawl_classifier_model", "TEXT"),
        ("crawl_classifier_max_tokens", "INTEGER"),
        ("crawl_classifier_timeout_secs", "INTEGER"),
    ] {
        let _ = conn.execute(
            &format!("ALTER TABLE instance_settings ADD COLUMN {column} {kind}"),
            [],
        );
    }

    // Backfill allocations for custom roles created before role_bit_allocations existed.
    // Roles deleted before this migration left no record here, so their bits cannot be
    // recovered from the auth DB.
    conn.execute(
        "INSERT OR IGNORE INTO role_bit_allocations (bit_position, role_uid, allocated_at)
         SELECT bit_position, role_uid, ?1 FROM roles WHERE bit_position >= 4",
        [now_timestamp()],
    )?;

    Ok(())
}

pub fn open_auth_db(auth_db_path: &Path) -> Result<Connection> {
    if let Some(parent) = auth_db_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create auth DB directory {}", parent.display()))?;
    }
    let conn = Connection::open(auth_db_path)
        .with_context(|| format!("failed to open auth database at {}", auth_db_path.display()))?;
    // Owner-guarded writes take BEGIN IMMEDIATE; wait for a concurrent writer
    // instead of failing with SQLITE_BUSY.
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    initialize_auth_schema(&conn)?;
    Ok(conn)
}

/// Returns true if an owner account exists.
pub fn ensure_owner_exists(conn: &Connection) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM user_roles ur
         JOIN roles r ON r.id = ur.role_id
         WHERE r.slug = 'owner'",
        [],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// Creates a user and assigns all roles from `user` up to `owner` (cumulative).
/// `password_hash` must already be hashed by the caller.
pub fn create_owner(conn: &Connection, username: &str, password_hash: &str) -> Result<i64> {
    let user_uid = public_id("usr");
    conn.execute(
        "INSERT INTO users (user_uid, username, email, password_hash, status, role, created_at)
         VALUES (?1, ?2, NULL, ?3, 'active', 'admin', ?4)",
        params![user_uid, username, password_hash, now_timestamp()],
    )?;
    let user_id = conn.last_insert_rowid();
    for slug in &["user", "admin", "owner"] {
        let role_id: i64 =
            conn.query_row("SELECT id FROM roles WHERE slug = ?1", [slug], |row| {
                row.get(0)
            })?;
        conn.execute(
            "INSERT OR IGNORE INTO user_roles (user_id, role_id, assigned_at)
             VALUES (?1, ?2, ?3)",
            params![user_id, role_id, now_timestamp()],
        )?;
    }
    Ok(user_id)
}

pub fn get_user_by_username(conn: &Connection, username: &str) -> Result<Option<AuthUserRecord>> {
    conn.query_row(
        "SELECT id, user_uid, username, password_hash, status FROM users WHERE username = ?1",
        [username],
        |row| {
            Ok(AuthUserRecord {
                id: row.get(0)?,
                user_uid: row.get(1)?,
                username: row.get(2)?,
                password_hash: row.get(3)?,
                status: row.get(4)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

/// Computes role_bits = ROLE_GUEST (1) | OR(assigned role bit values).
pub fn compute_role_bits(conn: &Connection, user_id: i64) -> Result<u32> {
    let mut stmt = conn.prepare(
        "SELECT (1 << r.bit_position) FROM user_roles ur
         JOIN roles r ON r.id = ur.role_id
         WHERE ur.user_id = ?1",
    )?;
    let bits: u32 = stmt
        .query_map([user_id], |row| row.get::<_, i64>(0))?
        .try_fold(1u32, |acc, val| val.map(|v| acc | v as u32))?;
    Ok(bits)
}

/// True when the user row exists and its status is `active`. A disabled or deleted user is not.
/// Used to re-check credentials that were issued earlier (media tokens) against current state.
pub fn user_is_active(conn: &Connection, user_id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM users WHERE id = ?1 AND status = 'active')",
        [user_id],
        |row| row.get(0),
    )?)
}

/// Returns a new session_uid (UUID).
pub fn create_session(
    conn: &Connection,
    user_id: i64,
    role_bits: u32,
    user_agent: Option<&str>,
) -> Result<String> {
    let session_uid = public_id("sess");
    let now = now_timestamp();
    let expires_at = chrono::Utc::now()
        .checked_add_signed(chrono::Duration::days(30))
        .unwrap()
        .to_rfc3339();
    conn.execute(
        "INSERT INTO sessions (session_uid, user_id, role_bits, created_at, last_seen_at, expires_at, user_agent)
         VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6)",
        params![session_uid, user_id, role_bits as i64, now, expires_at, user_agent],
    )?;
    Ok(session_uid)
}

/// Returns session if it exists, the user is active, and it has not expired.
pub fn get_session(conn: &Connection, session_uid: &str) -> Result<Option<SessionRecord>> {
    let now = now_timestamp();
    conn.query_row(
        "SELECT s.user_id, s.role_bits, s.last_seen_at, s.session_uid
         FROM sessions s
         JOIN users u ON u.id = s.user_id
         WHERE s.session_uid = ?1
           AND u.status = 'active'
           AND s.expires_at > ?2",
        params![session_uid, now],
        |row| {
            Ok(SessionRecord {
                user_id: row.get(0)?,
                role_bits: row.get::<_, i64>(1)? as u32,
                last_seen_at: row.get(2)?,
                session_uid: row.get(3)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

pub fn delete_session(conn: &Connection, session_uid: &str) -> Result<()> {
    conn.execute("DELETE FROM sessions WHERE session_uid = ?1", [session_uid])?;
    Ok(())
}

/// Updates last_seen_at and extends expires_at by 30 days.
pub fn touch_session(conn: &Connection, session_uid: &str) -> Result<()> {
    let now = now_timestamp();
    let new_expires = chrono::Utc::now()
        .checked_add_signed(chrono::Duration::days(30))
        .unwrap()
        .to_rfc3339();
    conn.execute(
        "UPDATE sessions SET last_seen_at = ?1, expires_at = ?2 WHERE session_uid = ?3",
        params![now, new_expires, session_uid],
    )?;
    Ok(())
}

pub fn delete_expired_sessions(conn: &Connection) -> Result<usize> {
    let now = now_timestamp();
    let n = conn.execute("DELETE FROM sessions WHERE expires_at <= ?1", [now])?;
    Ok(n)
}

/// Creates an API token. `token_hash` is SHA3-256 hex of the raw token.
/// `expires_at` is an RFC 3339 timestamp (None = never expires); `scope` is
/// `full` or `read`.
pub fn create_api_token(
    conn: &Connection,
    user_id: i64,
    token_hash: &str,
    name: &str,
    expires_at: Option<&str>,
    scope: &str,
) -> Result<String> {
    let token_uid = public_id("tok");
    conn.execute(
        "INSERT INTO api_tokens (token_uid, user_id, token_hash, name, created_at, expires_at, scope)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![token_uid, user_id, token_hash, name, now_timestamp(), expires_at, scope],
    )?;
    Ok(token_uid)
}

/// Returns `(user_id, token_uid)` for a given token hash, if the token is valid
/// (unexpired) and its user is active.
pub fn get_user_for_token(conn: &Connection, token_hash: &str) -> Result<Option<(i64, String)>> {
    let now = now_timestamp();
    conn.query_row(
        "SELECT t.user_id, t.token_uid FROM api_tokens t
         JOIN users u ON u.id = t.user_id
         WHERE t.token_hash = ?1
           AND u.status = 'active'
           AND (t.expires_at IS NULL OR t.expires_at > ?2)",
        params![token_hash, now],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(Into::into)
}

pub fn touch_token(conn: &Connection, token_uid: &str) -> Result<()> {
    conn.execute(
        "UPDATE api_tokens SET last_used_at = ?1 WHERE token_uid = ?2",
        params![now_timestamp(), token_uid],
    )?;
    Ok(())
}

/// Returns true if the token was found and deleted (user_id must match).
pub fn delete_api_token(conn: &Connection, token_uid: &str, user_id: i64) -> Result<bool> {
    let n = conn.execute(
        "DELETE FROM api_tokens WHERE token_uid = ?1 AND user_id = ?2",
        params![token_uid, user_id],
    )?;
    Ok(n > 0)
}

pub fn list_user_tokens(conn: &Connection, user_id: i64) -> Result<Vec<ApiTokenRecord>> {
    let mut stmt = conn.prepare(
        "SELECT token_uid, name, created_at, last_used_at, expires_at, scope
         FROM api_tokens WHERE user_id = ?1 ORDER BY created_at DESC",
    )?;
    let records = stmt
        .query_map([user_id], |row| {
            Ok(ApiTokenRecord {
                token_uid: row.get(0)?,
                name: row.get(1)?,
                created_at: row.get(2)?,
                last_used_at: row.get(3)?,
                expires_at: row.get(4)?,
                scope: row.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(records)
}

pub fn get_instance_settings(conn: &Connection) -> Result<InstanceSettings> {
    conn.query_row(
        "SELECT public_index_enabled, public_entry_content_enabled,
                public_archive_submission_enabled, default_entry_visibility,
                COALESCE(ublock_enabled, 1),
                COALESCE(cookie_ext_enabled, 1),
                COALESCE(modal_closer_enabled, 1),
                COALESCE(reorder_children_role_bits, 12),
                title_model_anthropic_http, title_model_openai_compatible,
                title_model_claude_cli, title_model_codex_cli,
                openai_base_url, openai_api_key, openai_model,
                COALESCE(auto_thread_title_enabled, 0),
                COALESCE(auto_thread_title_providers, '[]'),
                COALESCE(crawl_max_depth, 3),
                COALESCE(crawl_max_pages, 100),
                COALESCE(crawl_respect_robots, 1),
                COALESCE(crawl_include_files, 1),
                COALESCE(crawl_max_file_mib, 0),
                crawl_classifier_provider, crawl_classifier_model,
                crawl_classifier_max_tokens, crawl_classifier_timeout_secs
         FROM instance_settings WHERE id = 1",
        [],
        |row| {
            Ok(InstanceSettings {
                public_index_enabled: row.get::<_, i64>(0)? != 0,
                public_entry_content_enabled: row.get::<_, i64>(1)? != 0,
                open_registration_enabled: row.get::<_, i64>(2)? != 0,
                default_entry_visibility: row.get::<_, i64>(3)? as u32,
                ublock_enabled: row.get::<_, i64>(4)? != 0,
                cookie_ext_enabled: row.get::<_, i64>(5)? != 0,
                modal_closer_enabled: row.get::<_, i64>(6)? != 0,
                reorder_children_role_bits: row.get::<_, i64>(7)? as u32,
                title_model_anthropic_http: row.get(8)?,
                title_model_openai_compatible: row.get(9)?,
                title_model_claude_cli: row.get(10)?,
                title_model_codex_cli: row.get(11)?,
                openai_base_url: row.get(12)?,
                openai_api_key: row.get(13)?,
                openai_model: row.get(14)?,
                auto_thread_title_enabled: row.get::<_, i64>(15)? != 0,
                // A malformed value (never written by this code) reads as "no providers".
                auto_thread_title_providers: serde_json::from_str(&row.get::<_, String>(16)?)
                    .unwrap_or_default(),
                crawl_max_depth: row.get::<_, i64>(17)? as u32,
                crawl_max_pages: row.get::<_, i64>(18)? as u32,
                crawl_respect_robots: row.get::<_, i64>(19)? != 0,
                crawl_include_files: row.get::<_, i64>(20)? != 0,
                crawl_max_file_mib: row.get::<_, i64>(21)? as u32,
                crawl_classifier_provider: row.get(22)?,
                crawl_classifier_model: row.get(23)?,
                crawl_classifier_max_tokens: row
                    .get::<_, Option<i64>>(24)?
                    .and_then(|v| u32::try_from(v).ok()),
                crawl_classifier_timeout_secs: row
                    .get::<_, Option<i64>>(25)?
                    .and_then(|v| u32::try_from(v).ok()),
            })
        },
    )
    .map_err(Into::into)
}

pub fn update_instance_settings(conn: &Connection, settings: &InstanceSettings) -> Result<()> {
    conn.execute(
        "UPDATE instance_settings
         SET public_index_enabled = ?1,
             public_entry_content_enabled = ?2,
             public_archive_submission_enabled = ?3,
             default_entry_visibility = ?4,
             ublock_enabled = ?5,
             cookie_ext_enabled = ?6,
             modal_closer_enabled = ?7,
             reorder_children_role_bits = ?8,
             title_model_anthropic_http = ?9,
             title_model_openai_compatible = ?10,
             title_model_claude_cli = ?11,
             title_model_codex_cli = ?12,
             openai_base_url = ?13,
             openai_api_key = ?14,
             openai_model = ?15,
             auto_thread_title_enabled = ?16,
             auto_thread_title_providers = ?17,
             crawl_max_depth = ?18,
             crawl_max_pages = ?19,
             crawl_respect_robots = ?20,
             crawl_include_files = ?21,
             crawl_max_file_mib = ?22,
             crawl_classifier_provider = ?23,
             crawl_classifier_model = ?24,
             crawl_classifier_max_tokens = ?25,
             crawl_classifier_timeout_secs = ?26
         WHERE id = 1",
        params![
            settings.public_index_enabled as i64,
            settings.public_entry_content_enabled as i64,
            settings.open_registration_enabled as i64,
            settings.default_entry_visibility as i64,
            settings.ublock_enabled as i64,
            settings.cookie_ext_enabled as i64,
            settings.modal_closer_enabled as i64,
            settings.reorder_children_role_bits as i64,
            settings.title_model_anthropic_http,
            settings.title_model_openai_compatible,
            settings.title_model_claude_cli,
            settings.title_model_codex_cli,
            settings.openai_base_url,
            settings.openai_api_key,
            settings.openai_model,
            settings.auto_thread_title_enabled as i64,
            serde_json::to_string(&settings.auto_thread_title_providers)?,
            settings.crawl_max_depth as i64,
            settings.crawl_max_pages as i64,
            settings.crawl_respect_robots as i64,
            settings.crawl_include_files as i64,
            settings.crawl_max_file_mib as i64,
            settings.crawl_classifier_provider,
            settings.crawl_classifier_model,
            settings.crawl_classifier_max_tokens.map(i64::from),
            settings.crawl_classifier_timeout_secs.map(i64::from),
        ],
    )?;
    Ok(())
}

pub fn list_cookie_rules(conn: &Connection) -> Result<Vec<CookieRule>> {
    let mut stmt = conn.prepare(
        "SELECT rule_uid, url_pattern, pattern_kind, cookies_json, ordinal, created_at
         FROM cookie_rules ORDER BY ordinal ASC, created_at ASC",
    )?;
    let records = stmt
        .query_map([], |row| {
            Ok(CookieRule {
                rule_uid: row.get(0)?,
                url_pattern: row.get(1)?,
                pattern_kind: row.get(2)?,
                cookies_json: row.get(3)?,
                ordinal: row.get(4)?,
                created_at: row.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(records)
}

pub fn create_cookie_rule(
    conn: &Connection,
    url_pattern: Option<&str>,
    pattern_kind: &str,
    cookies_json: &str,
) -> Result<CookieRule> {
    let rule_uid = format!("cr_{}", Uuid::new_v4().simple());
    let now = Utc::now().to_rfc3339();
    let ordinal: i64 = conn.query_row(
        "SELECT COALESCE(MAX(ordinal), -1) + 1 FROM cookie_rules",
        [],
        |r| r.get(0),
    )?;
    conn.execute(
        "INSERT INTO cookie_rules (rule_uid, url_pattern, pattern_kind, cookies_json, ordinal, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![rule_uid, url_pattern, pattern_kind, cookies_json, ordinal, now],
    )?;
    Ok(CookieRule {
        rule_uid,
        url_pattern: url_pattern.map(str::to_string),
        pattern_kind: pattern_kind.to_string(),
        cookies_json: cookies_json.to_string(),
        ordinal,
        created_at: now,
    })
}

pub fn update_cookie_rule(
    conn: &Connection,
    rule_uid: &str,
    url_pattern: Option<&str>,
    pattern_kind: &str,
    cookies_json: &str,
    ordinal: i64,
) -> Result<()> {
    let rows = conn.execute(
        "UPDATE cookie_rules
         SET url_pattern = ?1, pattern_kind = ?2, cookies_json = ?3, ordinal = ?4
         WHERE rule_uid = ?5",
        params![url_pattern, pattern_kind, cookies_json, ordinal, rule_uid],
    )?;
    if rows == 0 {
        anyhow::bail!("cookie rule not found: {rule_uid}");
    }
    Ok(())
}

pub fn delete_cookie_rule(conn: &Connection, rule_uid: &str) -> Result<()> {
    let rows = conn.execute("DELETE FROM cookie_rules WHERE rule_uid = ?1", [rule_uid])?;
    if rows == 0 {
        anyhow::bail!("cookie rule not found: {rule_uid}");
    }
    Ok(())
}

pub fn get_user_password_hash(conn: &Connection, user_id: i64) -> Result<Option<String>> {
    conn.query_row(
        "SELECT password_hash FROM users WHERE id = ?1",
        [user_id],
        |r| r.get(0),
    )
    .optional()
    .map_err(Into::into)
}

pub fn update_user_password(conn: &Connection, user_id: i64, new_hash: &str) -> Result<()> {
    conn.execute(
        "UPDATE users SET password_hash = ?1 WHERE id = ?2",
        params![new_hash, user_id],
    )?;
    Ok(())
}

pub fn update_user_display_name(
    conn: &Connection,
    user_id: i64,
    display_name: Option<&str>,
) -> Result<()> {
    conn.execute(
        "UPDATE users SET display_name = ?1 WHERE id = ?2",
        params![display_name, user_id],
    )?;
    Ok(())
}

pub fn update_user_humanize_slugs(conn: &Connection, user_id: i64, value: bool) -> Result<()> {
    conn.execute(
        "UPDATE users SET humanize_slugs = ?1 WHERE id = ?2",
        params![value as i64, user_id],
    )?;
    Ok(())
}

pub fn update_user_summary_provider(
    conn: &Connection,
    user_id: i64,
    provider: Option<&str>,
) -> Result<()> {
    conn.execute(
        "UPDATE users SET summary_provider = ?1 WHERE id = ?2",
        params![provider, user_id],
    )?;
    Ok(())
}

pub fn get_user_summary_provider(conn: &Connection, user_id: i64) -> Result<Option<String>> {
    conn.query_row(
        "SELECT summary_provider FROM users WHERE id = ?1",
        [user_id],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

/// Updates the user-visible title of an archived entry.
/// Returns `Ok(true)` if a row was updated, `Ok(false)` if the entry_uid was not found.
pub fn update_entry_title(conn: &Connection, entry_uid: &str, title: Option<&str>) -> Result<bool> {
    let n = conn.execute(
        "UPDATE archived_entries SET title = ?1 WHERE entry_uid = ?2",
        params![title, entry_uid],
    )?;
    Ok(n > 0)
}

/// Sets or clears (`None`) an entry's capture note; callers normalize it with
/// [`crate::entry_note::normalize`]. Returns `Ok(false)` if the entry_uid was not found.
pub fn update_entry_note(conn: &Connection, entry_uid: &str, note: Option<&str>) -> Result<bool> {
    let n = conn.execute(
        "UPDATE archived_entries SET note = ?1 WHERE entry_uid = ?2",
        params![note, entry_uid],
    )?;
    Ok(n > 0)
}

/// The capture note of an entry; `None` when it has none or does not exist.
pub fn get_entry_note(conn: &Connection, entry_uid: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT note FROM archived_entries WHERE entry_uid = ?1",
            [entry_uid],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

/// Sets `note` on the top-level entries produced by run `run_uid`: a single
/// item, or the container of a playlist/channel/crawl (children are skipped).
/// Returns the number of entries updated.
pub fn set_run_root_entry_notes(conn: &Connection, run_uid: &str, note: &str) -> Result<usize> {
    Ok(conn.execute(
        "UPDATE archived_entries SET note = ?1
         WHERE parent_entry_id IS NULL
           AND id IN (
               SELECT i.produced_entry_id FROM archive_run_items i
               JOIN archive_runs r ON r.id = i.run_id
               WHERE r.run_uid = ?2 AND i.produced_entry_id IS NOT NULL
           )",
        params![note, run_uid],
    )?)
}

/// Sets `title` only while the entry's title is still `expected` (compare-and-set), so a rename
/// made in the meantime wins. Returns `Ok(false)` when the title changed or the entry is gone.
pub fn update_entry_title_if_unchanged(
    conn: &Connection,
    entry_uid: &str,
    expected: Option<&str>,
    title: &str,
) -> Result<bool> {
    let n = conn.execute(
        "UPDATE archived_entries SET title = ?1 WHERE entry_uid = ?2 AND title IS ?3",
        params![title, entry_uid, expected],
    )?;
    Ok(n > 0)
}

/// `(entry_uid, title)` of the root X-thread entries created by run `run_uid`, in insertion order.
pub fn list_run_thread_entries(
    conn: &Connection,
    run_uid: &str,
) -> Result<Vec<(String, Option<String>)>> {
    let mut stmt = conn.prepare(
        "SELECT e.entry_uid, e.title FROM archived_entries e
         JOIN archive_runs r ON r.id = e.archive_run_id
         WHERE r.run_uid = ?1 AND e.entity_kind IN ('tweet_thread', 'tweet_trace') AND e.parent_entry_id IS NULL
         ORDER BY e.id",
    )?;
    let rows = stmt.query_map([run_uid], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// An `x`/`tweet` entry whose title may be a legacy bare-link auto title.
#[derive(Debug, Clone)]
pub struct TweetTitleCandidate {
    pub id: i64,
    pub title: String,
    pub source_metadata_json: String,
}

/// Root or child `x`/`tweet` entries whose title starts with "http" (bare-link auto titles).
pub fn list_bare_link_tweet_titles(conn: &Connection) -> Result<Vec<TweetTitleCandidate>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, source_metadata_json FROM archived_entries
         WHERE source_kind = 'x' AND entity_kind = 'tweet' AND title LIKE 'http%'
         ORDER BY id",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(TweetTitleCandidate {
            id: row.get(0)?,
            title: row.get(1)?,
            source_metadata_json: row.get(2)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Compare-and-set title update: only writes when the stored title still equals
/// `expected`, so a concurrent rename always wins. `Ok(true)` iff one row changed.
pub fn replace_entry_title_if_unchanged(
    conn: &Connection,
    entry_id: i64,
    expected: &str,
    new_title: &str,
) -> Result<bool> {
    let n = conn.execute(
        "UPDATE archived_entries SET title = ?1 WHERE id = ?2 AND title = ?3",
        params![new_title, entry_id, expected],
    )?;
    Ok(n == 1)
}

/// Outcome of [`reorder_child_entries`]; the server maps it to 204/404/400.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReorderChildrenOutcome {
    Reordered,
    ParentNotFound,
    /// `ordered_child_uids` was not exactly the parent's current direct
    /// children (missing, extra, foreign or duplicate UID).
    ChildSetMismatch,
}

/// Replaces the sibling order of the direct children of `parent_entry_uid`.
/// `ordered_child_uids` must be a permutation of the current children; child
/// at index `i` gets `position = i`. Nothing is written on mismatch.
/// Wrap in a transaction at the call site so the set check and the writes
/// are atomic against concurrent child inserts (sync capture).
pub fn reorder_child_entries(
    conn: &Connection,
    parent_entry_uid: &str,
    ordered_child_uids: &[String],
) -> Result<ReorderChildrenOutcome> {
    let Some(parent_id) = entry_id_for_uid(conn, parent_entry_uid)? else {
        return Ok(ReorderChildrenOutcome::ParentNotFound);
    };
    let current: HashSet<String> = {
        let mut stmt =
            conn.prepare("SELECT entry_uid FROM archived_entries WHERE parent_entry_id = ?1")?;
        stmt.query_map([parent_id], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?
    };
    let requested: HashSet<&str> = ordered_child_uids.iter().map(String::as_str).collect();
    if requested.len() != ordered_child_uids.len()
        || requested.len() != current.len()
        || !requested.iter().all(|uid| current.contains(*uid))
    {
        return Ok(ReorderChildrenOutcome::ChildSetMismatch);
    }
    let mut update = conn.prepare(
        "UPDATE archived_entries SET position = ?1
         WHERE parent_entry_id = ?2 AND entry_uid = ?3",
    )?;
    for (index, uid) in ordered_child_uids.iter().enumerate() {
        update.execute(params![index as i64, parent_id, uid])?;
    }
    Ok(ReorderChildrenOutcome::Reordered)
}

/// True when `caller_bits` can see every direct child of `parent_entry_uid`
/// under the rule `archive::list_child_entries` applies: ADMIN/OWNER (bits 12)
/// see everything, otherwise the parent must be in a collection whose
/// `visibility_bits` overlap the caller's bits (children inherit it). A caller
/// who sees only individually-shared children cannot submit a full order, so
/// that case is false too. False for an unknown parent.
pub fn caller_sees_all_children(
    conn: &Connection,
    parent_entry_uid: &str,
    caller_bits: u32,
) -> Result<bool> {
    if caller_bits & 12 != 0 {
        return Ok(entry_id_for_uid(conn, parent_entry_uid)?.is_some());
    }
    let visible: bool = conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM collection_entries ce
             JOIN archived_entries p ON p.id = ce.entry_id
             WHERE p.entry_uid = ?1 AND ce.visibility_bits & ?2 != 0
         )",
        params![parent_entry_uid, caller_bits as i64],
        |row| row.get(0),
    )?;
    Ok(visible)
}

pub fn get_user_display_name(conn: &Connection, user_id: i64) -> Result<Option<String>> {
    conn.query_row(
        "SELECT display_name FROM users WHERE id = ?1",
        [user_id],
        |r| r.get(0),
    )
    .optional()
    .map_err(Into::into)
}

/// Deletes all sessions for a user. Called on ban or role change.
pub fn invalidate_user_sessions(conn: &Connection, user_id: i64) -> Result<usize> {
    let n = conn.execute("DELETE FROM sessions WHERE user_id = ?1", [user_id])?;
    Ok(n)
}

/// Returns the `user_uid` for an integer user id, or None if not found.
pub fn get_user_uid(conn: &Connection, user_id: i64) -> Result<Option<String>> {
    conn.query_row("SELECT user_uid FROM users WHERE id = ?1", [user_id], |r| {
        r.get(0)
    })
    .optional()
    .map_err(Into::into)
}

/// Returns the integer id for a user_uid, or None if not found.
pub fn get_user_id_by_uid(conn: &Connection, user_uid: &str) -> Result<Option<i64>> {
    conn.query_row(
        "SELECT id FROM users WHERE user_uid = ?1",
        [user_uid],
        |r| r.get(0),
    )
    .optional()
    .map_err(Into::into)
}

/// Lists all users with their assigned roles and computed role_bits.
pub fn list_users(conn: &Connection) -> Result<Vec<UserSummary>> {
    let mut stmt = conn.prepare(
        "SELECT id, user_uid, username, email, status, created_at FROM users ORDER BY created_at ASC",
    )?;
    let rows: Vec<(i64, String, String, Option<String>, String, String)> = stmt
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?
        .collect::<Result<_, _>>()?;

    rows.into_iter()
        .map(|(id, user_uid, username, email, status, created_at)| {
            let role_bits = compute_role_bits(conn, id)?;
            let mut rs = conn.prepare(
                "SELECT r.slug FROM user_roles ur JOIN roles r ON r.id = ur.role_id
                 WHERE ur.user_id = ?1 ORDER BY r.level, r.bit_position",
            )?;
            let role_slugs: Vec<String> = rs
                .query_map([id], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            Ok(UserSummary {
                user_uid,
                username,
                email,
                status,
                created_at,
                role_slugs,
                role_bits,
            })
        })
        .collect()
}

/// Gets a single user by user_uid with roles and role_bits.
pub fn get_user_by_uid(conn: &Connection, user_uid: &str) -> Result<Option<UserSummary>> {
    let row = conn
        .query_row(
            "SELECT id, user_uid, username, email, status, created_at FROM users WHERE user_uid = ?1",
            [user_uid],
            |r| Ok((r.get::<_, i64>(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .optional()?;
    match row {
        None => Ok(None),
        Some((id, user_uid, username, email, status, created_at)) => {
            let role_bits = compute_role_bits(conn, id)?;
            let mut rs = conn.prepare(
                "SELECT r.slug FROM user_roles ur JOIN roles r ON r.id = ur.role_id
                 WHERE ur.user_id = ?1 ORDER BY r.level, r.bit_position",
            )?;
            let role_slugs: Vec<String> = rs
                .query_map([id], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            Ok(Some(UserSummary {
                user_uid,
                username,
                email,
                status,
                created_at,
                role_slugs,
                role_bits,
            }))
        }
    }
}

/// Creates a new user (admin-created account) and assigns the 'user' role.
/// Returns the new user_uid.
pub fn create_user(
    conn: &Connection,
    username: &str,
    email: Option<&str>,
    password_hash: &str,
    created_by_user_id: i64,
) -> Result<String> {
    let user_uid = public_id("usr");
    conn.execute(
        "INSERT INTO users (user_uid, username, email, password_hash, status, role, created_at)
         VALUES (?1, ?2, ?3, ?4, 'active', 'user', ?5)",
        params![user_uid, username, email, password_hash, now_timestamp()],
    )?;
    let user_id = conn.last_insert_rowid();
    let role_id: i64 =
        conn.query_row("SELECT id FROM roles WHERE slug = 'user'", [], |r| r.get(0))?;
    conn.execute(
        "INSERT OR IGNORE INTO user_roles (user_id, role_id, assigned_at, assigned_by_user_id)
         VALUES (?1, ?2, ?3, ?4)",
        params![user_id, role_id, now_timestamp(), created_by_user_id],
    )?;
    Ok(user_uid)
}

/// Sets a user's status ('active' | 'disabled'). Invalidates sessions when disabling.
/// Returns true if the user was found.
pub fn set_user_status(conn: &Connection, user_uid: &str, status: &str) -> Result<bool> {
    if status == "disabled" {
        let id: Option<i64> = conn
            .query_row(
                "SELECT id FROM users WHERE user_uid = ?1",
                [user_uid],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = id {
            invalidate_user_sessions(conn, id)?;
        }
    }
    let n = conn.execute(
        "UPDATE users SET status = ?1 WHERE user_uid = ?2",
        params![status, user_uid],
    )?;
    Ok(n > 0)
}

/// Assigns a role to a user (cumulative: also ensures 'user' for any non-guest role,
/// and 'admin' for 'owner'). Invalidates the user's sessions so changes take effect on re-login.
pub fn assign_role(
    conn: &Connection,
    target_user_id: i64,
    role_slug: &str,
    assigned_by_user_id: i64,
) -> Result<()> {
    let role_id: i64 = conn
        .query_row("SELECT id FROM roles WHERE slug = ?1", [role_slug], |r| {
            r.get(0)
        })
        .map_err(|_| anyhow::anyhow!("role '{}' not found", role_slug))?;
    conn.execute(
        "INSERT OR IGNORE INTO user_roles (user_id, role_id, assigned_at, assigned_by_user_id)
         VALUES (?1, ?2, ?3, ?4)",
        params![
            target_user_id,
            role_id,
            now_timestamp(),
            assigned_by_user_id
        ],
    )?;
    // Cumulative: ensure 'user' whenever any non-guest role is assigned
    if role_slug != "user" && role_slug != "guest" {
        let uid: i64 =
            conn.query_row("SELECT id FROM roles WHERE slug = 'user'", [], |r| r.get(0))?;
        conn.execute(
            "INSERT OR IGNORE INTO user_roles (user_id, role_id, assigned_at, assigned_by_user_id)
             VALUES (?1, ?2, ?3, ?4)",
            params![target_user_id, uid, now_timestamp(), assigned_by_user_id],
        )?;
    }
    // Also ensure 'admin' when assigning 'owner'
    if role_slug == "owner" {
        let aid: i64 = conn.query_row("SELECT id FROM roles WHERE slug = 'admin'", [], |r| {
            r.get(0)
        })?;
        conn.execute(
            "INSERT OR IGNORE INTO user_roles (user_id, role_id, assigned_at, assigned_by_user_id)
             VALUES (?1, ?2, ?3, ?4)",
            params![target_user_id, aid, now_timestamp(), assigned_by_user_id],
        )?;
    }
    invalidate_user_sessions(conn, target_user_id)?;
    Ok(())
}

/// Removes a role from a user. Guards: can't remove the only owner's 'owner' role.
/// Invalidates the user's sessions.
pub fn remove_role(conn: &Connection, target_user_id: i64, role_slug: &str) -> Result<()> {
    if role_slug == "owner" {
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM user_roles ur JOIN roles r ON r.id = ur.role_id WHERE r.slug = 'owner'",
            [],
            |r| r.get(0),
        )?;
        if count <= 1 {
            anyhow::bail!("cannot remove the last owner");
        }
    }
    let role_id: i64 = conn
        .query_row("SELECT id FROM roles WHERE slug = ?1", [role_slug], |r| {
            r.get(0)
        })
        .map_err(|_| anyhow::anyhow!("role '{}' not found", role_slug))?;
    conn.execute(
        "DELETE FROM user_roles WHERE user_id = ?1 AND role_id = ?2",
        params![target_user_id, role_id],
    )?;
    invalidate_user_sessions(conn, target_user_id)?;
    Ok(())
}

/// Lists all roles ordered by level then bit_position.
pub fn list_roles(conn: &Connection) -> Result<Vec<RoleRecord>> {
    let mut stmt = conn.prepare(
        "SELECT role_uid, slug, name, level, bit_position, is_builtin FROM roles
         ORDER BY level, bit_position",
    )?;
    stmt.query_map([], |r| {
        Ok(RoleRecord {
            role_uid: r.get(0)?,
            slug: r.get(1)?,
            name: r.get(2)?,
            level: r.get(3)?,
            bit_position: r.get(4)?,
            is_builtin: r.get::<_, i64>(5)? != 0,
        })
    })?
    .collect::<Result<_, _>>()
    .map_err(Into::into)
}

/// OR of `1 << bit_position` over every role except Guest (bit 0): the bits a
/// role-permission mask may contain. Guest is excluded because every signed-in
/// account carries it, so granting it would mean "everyone".
pub fn grantable_role_bits(conn: &Connection) -> Result<u32> {
    let mut stmt = conn.prepare("SELECT bit_position FROM roles WHERE bit_position > 0")?;
    let bits = stmt
        .query_map([], |row| row.get::<_, i64>(0))?
        .try_fold(0u32, |acc, b| b.map(|b| acc | (1u32 << b)))?;
    Ok(bits)
}

/// Returns the bitwise OR of every visibility mask stored in an archive:
/// `collection_entries.visibility_bits` and `collections.default_visibility_bits`.
/// Bits in this mask may still belong to a role that no longer exists, so role creation
/// must not hand them out again (see `create_custom_role_avoiding`).
pub fn used_visibility_bits(conn: &Connection) -> Result<u32> {
    let mut stmt = conn.prepare(
        "SELECT visibility_bits FROM collection_entries
         UNION
         SELECT default_visibility_bits FROM collections",
    )?;
    let bits = stmt
        .query_map([], |row| row.get::<_, i64>(0))?
        .try_fold(0u32, |acc, b| b.map(|b| acc | (b as u32)))?;
    Ok(bits)
}

/// Creates a new custom role (level=2). Equivalent to `create_custom_role_avoiding` with
/// no reserved bits.
pub fn create_custom_role(conn: &Connection, slug: &str, name: &str) -> Result<RoleRecord> {
    create_custom_role_avoiding(conn, slug, name, 0)
}

/// Creates a new custom role (level=2). Its bit_position is one above the highest bit
/// ever allocated (min 4), counting deleted roles via `role_bit_allocations`, so a bit
/// is never reused. Bits set in `reserved_mask` (typically `used_visibility_bits` of the
/// mounted archives, which can carry bits of roles deleted before allocations were
/// recorded) are skipped and recorded as allocated. Fails once bit 31 is allocated
/// (`maximum number of custom roles reached`); because bits are never freed, that is a
/// lifetime cap per instance. Returns the created RoleRecord.
pub fn create_custom_role_avoiding(
    conn: &Connection,
    slug: &str,
    name: &str,
    reserved_mask: u32,
) -> Result<RoleRecord> {
    if slug.is_empty() || !slug.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        anyhow::bail!(
            "role slug must be non-empty and contain only ASCII letters, digits, or hyphens"
        );
    }
    let tx = conn.unchecked_transaction()?;
    let mut next_bit: i64 = tx.query_row(
        "SELECT COALESCE(MAX(bit_position) + 1, 4) FROM (
             SELECT bit_position FROM role_bit_allocations
             UNION ALL
             SELECT bit_position FROM roles
         ) WHERE bit_position >= 4",
        [],
        |r| r.get(0),
    )?;
    let now = now_timestamp();
    while next_bit < 32 && reserved_mask & (1u32 << next_bit) != 0 {
        tx.execute(
            "INSERT OR IGNORE INTO role_bit_allocations (bit_position, role_uid, allocated_at)
             VALUES (?1, 'reserved', ?2)",
            params![next_bit, now],
        )?;
        next_bit += 1;
    }
    if next_bit >= 32 {
        anyhow::bail!("maximum number of custom roles reached");
    }
    let role_uid = public_id("role");
    tx.execute(
        "INSERT INTO roles (role_uid, slug, name, level, bit_position, is_builtin)
         VALUES (?1, ?2, ?3, 2, ?4, 0)",
        params![role_uid, slug, name, next_bit],
    )?;
    tx.execute(
        "INSERT INTO role_bit_allocations (bit_position, role_uid, allocated_at)
         VALUES (?1, ?2, ?3)",
        params![next_bit, role_uid, now],
    )?;
    tx.commit()?;
    Ok(RoleRecord {
        role_uid,
        slug: slug.to_string(),
        name: name.to_string(),
        level: 2,
        bit_position: next_bit,
        is_builtin: false,
    })
}

pub fn ensure_default_user(conn: &Connection) -> Result<i64> {
    if let Some(id) = conn
        .query_row(
            "SELECT id FROM users WHERE username = ?1",
            [DEFAULT_USERNAME],
            |row| row.get(0),
        )
        .optional()?
    {
        return Ok(id);
    }

    conn.execute(
        "INSERT INTO users (
            user_uid, username, email, password_hash, status, role, created_at, last_login_at
        ) VALUES (?1, ?2, NULL, ?3, 'active', 'admin', ?4, NULL)",
        params![
            public_id("usr"),
            DEFAULT_USERNAME,
            "disabled-local-password",
            now_timestamp()
        ],
    )?;

    Ok(conn.last_insert_rowid())
}

/// Creates a pending capture job. Returns the new `job_uid`.
pub fn create_capture_job(conn: &Connection, archive_id: &str) -> Result<String> {
    create_capture_job_as(conn, archive_id, None)
}

/// Creates a pending capture job attributed to `created_by` (the submitter's
/// auth-DB `user_uid`; None for CLI/legacy callers). Returns the new `job_uid`.
pub fn create_capture_job_as(
    conn: &Connection,
    archive_id: &str,
    created_by: Option<&str>,
) -> Result<String> {
    let job_uid = public_id("job");
    let now = now_timestamp();
    conn.execute(
        "INSERT INTO capture_jobs (job_uid, archive_id, run_uid, status, error_text, created_at, updated_at, created_by)
         VALUES (?1, ?2, NULL, 'pending', NULL, ?3, ?3, ?4)",
        rusqlite::params![job_uid, archive_id, now, created_by],
    )?;
    Ok(job_uid)
}

/// Updates the status (and optionally run_uid / error_text / notes_json) of a capture job.
pub fn update_capture_job_status(
    conn: &Connection,
    job_uid: &str,
    status: &str,
    run_uid: Option<&str>,
    error_text: Option<&str>,
    notes_json: Option<&str>,
) -> Result<()> {
    let now = now_timestamp();
    conn.execute(
        "UPDATE capture_jobs SET status = ?1, run_uid = COALESCE(?2, run_uid),
         error_text = ?3, notes_json = COALESCE(?4, notes_json), updated_at = ?5
         WHERE job_uid = ?6",
        rusqlite::params![status, run_uid, error_text, notes_json, now, job_uid],
    )?;
    Ok(())
}

/// Links a capture job to the run it is executing, once, as soon as the run exists. Does
/// nothing if the job already has a run (the final status update sets it again anyway).
pub fn link_capture_job_run(conn: &Connection, job_uid: &str, run_uid: &str) -> Result<()> {
    conn.execute(
        "UPDATE capture_jobs SET run_uid = ?2, updated_at = ?3 \
         WHERE job_uid = ?1 AND run_uid IS NULL",
        params![job_uid, run_uid, now_timestamp()],
    )?;
    Ok(())
}

/// Sets (or overwrites) the `notes_json` field of a capture job.
/// Used to store a display locator immediately after job creation.
pub fn update_capture_job_notes(conn: &Connection, job_uid: &str, notes_json: &str) -> Result<()> {
    conn.execute(
        "UPDATE capture_jobs SET notes_json = ?1, updated_at = ?2 WHERE job_uid = ?3",
        params![notes_json, now_timestamp(), job_uid],
    )?;
    Ok(())
}

/// Merges `patch` into the job's `notes_json` (RFC 7396 merge patch), so
/// concurrent writers of different keys never overwrite each other.
pub fn merge_capture_job_notes(
    conn: &Connection,
    job_uid: &str,
    patch: &serde_json::Value,
) -> Result<()> {
    conn.execute(
        "UPDATE capture_jobs SET notes_json = json_patch(COALESCE(notes_json, '{}'), ?1), \
         updated_at = ?2 WHERE job_uid = ?3",
        params![patch.to_string(), now_timestamp(), job_uid],
    )?;
    Ok(())
}

/// True once a Stop was requested for the crawl job (`notes_json.crawl.cancel_requested`).
/// A missing job reads as `false`.
pub fn capture_job_cancel_requested(conn: &Connection, job_uid: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT COALESCE(json_extract(notes_json, '$.crawl.cancel_requested'), 0) \
             FROM capture_jobs WHERE job_uid = ?1",
            [job_uid],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .is_some_and(|v| v != 0))
}

/// Returns a capture job by uid.
pub fn get_capture_job(conn: &Connection, job_uid: &str) -> Result<Option<CaptureJobRecord>> {
    conn.query_row(
        "SELECT job_uid, archive_id, run_uid, status, error_text, notes_json, created_at, updated_at, created_by
         FROM capture_jobs WHERE job_uid = ?1",
        [job_uid],
        |row| {
            Ok(CaptureJobRecord {
                job_uid: row.get(0)?,
                archive_id: row.get(1)?,
                run_uid: row.get(2)?,
                status: row.get(3)?,
                error_text: row.get(4)?,
                notes_json: row.get(5)?,
                created_at: row.get(6)?,
                updated_at: row.get(7)?,
                created_by: row.get(8)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

/// Marks a capture job failed together with its linked run, when that run is still
/// `in_progress`: its in-progress items and the run itself fail with `error_text`.
/// A capture that errors out early or panics never finishes its run, which would
/// otherwise stay `in_progress` until the next server restart.
pub fn fail_capture_job_and_run(conn: &Connection, job_uid: &str, error_text: &str) -> Result<()> {
    update_capture_job_status(conn, job_uid, "failed", None, Some(error_text), None)?;
    let Some(run_uid) = get_capture_job(conn, job_uid)?.and_then(|job| job.run_uid) else {
        return Ok(());
    };
    let run_id: Option<i64> = conn
        .query_row(
            "SELECT id FROM archive_runs WHERE run_uid = ?1 AND status = 'in_progress'",
            [&run_uid],
            |row| row.get(0),
        )
        .optional()?;
    let Some(run_id) = run_id else {
        return Ok(());
    };
    conn.execute(
        "UPDATE archive_run_items SET status = 'failed', error_text = ?1
         WHERE run_id = ?2 AND status = 'in_progress'",
        params![error_text, run_id],
    )?;
    fail_archive_run(conn, run_id, error_text)
}

/// Marks all interrupted capture jobs, runs, and run items as failed.
/// Called at server startup to recover from a hard shutdown mid-capture.
///
/// `capture_jobs.run_uid` is NULL when the server crashes before `perform_capture`
/// returns, so we cannot join; instead we fail every `archive_runs` row still
/// `in_progress` directly — any run that survived shutdown unfinished was interrupted.
///
/// Returns the number of `capture_jobs` rows updated (used for the startup log).
pub fn fail_stalled_capture_jobs(conn: &Connection) -> Result<usize> {
    let now = now_timestamp();

    // 1. Fail in-progress run items.
    conn.execute(
        "UPDATE archive_run_items
         SET status = 'failed', error_text = 'interrupted by server restart'
         WHERE status = 'in_progress'
           AND run_id NOT IN (SELECT r.id FROM archive_runs r
                              JOIN crawl_sessions s ON s.run_uid = r.run_uid)",
        [],
    )?;

    // 2. Fail in-progress archive runs; recount failed items from the updated rows.
    conn.execute(
        "UPDATE archive_runs
         SET status     = 'failed',
             finished_at = ?1,
             failed_count = (
                 SELECT COUNT(*) FROM archive_run_items
                 WHERE run_id = archive_runs.id AND status = 'failed'
             ),
             error_summary = 'interrupted by server restart'
         WHERE status = 'in_progress'
           AND run_uid NOT IN (SELECT run_uid FROM crawl_sessions)",
        [now.clone()],
    )?;

    // 3. Fail running capture jobs (the polling layer).
    let n = conn.execute(
        "UPDATE capture_jobs SET status = 'failed',
         error_text = 'interrupted by server restart',
         updated_at = ?1
         WHERE status IN ('pending', 'running') AND crawl_state IS NULL",
        [now],
    )?;

    Ok(n)
}

/// Marks summary attempts left pending or running by a previous process as
/// failed. The message is deliberately stable and does not expose internals.
pub fn fail_stalled_entry_summaries(conn: &Connection) -> Result<usize> {
    let now = now_timestamp();
    conn.execute(
        "UPDATE entry_summaries
         SET status = 'failed',
             error_text = 'Summary generation was interrupted by a server restart.',
             updated_at = ?1
         WHERE status IN ('pending', 'running')",
        [now],
    )
    .map_err(Into::into)
}

/// Marks transcription attempts left pending or running by a previous process as
/// failed. The message is deliberately stable and does not expose internals.
pub fn fail_stalled_entry_transcriptions(conn: &Connection) -> Result<usize> {
    let now = now_timestamp();
    conn.execute(
        "UPDATE entry_transcriptions
         SET status = 'failed',
             error_text = 'Transcription was interrupted by a server restart.',
             updated_at = ?1
         WHERE status IN ('pending', 'running')",
        [now],
    )
    .map_err(Into::into)
}

// ── entry_summaries ────────────────────────────────────────────────────────
//
// Summaries are a regenerable child record of an entry, never a column on
// `archived_entries`: an entry can carry several (one per provider/model/prompt
// version), and any of them can be thrown away and recomputed. Generation is
// manual-only — nothing in `capture.rs` writes here.

/// `SELECT` list shared by every `entry_summaries` read, so all readers build
/// an identical `EntrySummaryRecord` from the same column ordering.
const ENTRY_SUMMARY_COLS: &str =
    "SELECT s.summary_uid, e.entry_uid, s.provider_kind, s.provider_model, s.resolved_model,
                s.prompt_version, s.input_sha256, s.status, s.summary_text,
                s.error_text, s.created_at, s.updated_at, s.completed_at
         FROM entry_summaries s
         JOIN archived_entries e ON e.id = s.entry_id";

fn map_entry_summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<EntrySummaryRecord> {
    Ok(EntrySummaryRecord {
        summary_uid: row.get(0)?,
        entry_uid: row.get(1)?,
        provider_kind: row.get(2)?,
        // '' is the stored stand-in for "this provider has no model"; see the
        // doc comment on EntrySummaryRecord for why it is not NULL.
        provider_model: row.get::<_, Option<String>>(3)?.filter(|m| !m.is_empty()),
        resolved_model: row.get(4)?,
        prompt_version: row.get(5)?,
        input_sha256: row.get(6)?,
        status: row.get(7)?,
        summary_text: row.get(8)?,
        error_text: row.get(9)?,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
        completed_at: row.get(12)?,
    })
}

/// Resolves `entry_uid` to its integer primary key. `Ok(None)` if absent.
pub fn entry_id_for_uid(conn: &Connection, entry_uid: &str) -> Result<Option<i64>> {
    conn.query_row(
        "SELECT id FROM archived_entries WHERE entry_uid = ?1",
        [entry_uid],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

/// An entry's id plus the source identity fields needed to re-fetch it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntrySourceInfo {
    pub entry_id: i64,
    pub source_kind: String,
    pub entity_kind: String,
    pub canonical_url: Option<String>,
}

/// Looks up `entry_uid` with its source identity's canonical URL. `Ok(None)` if absent.
pub fn entry_source_info(conn: &Connection, entry_uid: &str) -> Result<Option<EntrySourceInfo>> {
    conn.query_row(
        "SELECT e.id, e.source_kind, e.entity_kind, si.canonical_url
         FROM archived_entries e
         JOIN source_identities si ON si.id = e.source_identity_id
         WHERE e.entry_uid = ?1",
        [entry_uid],
        |row| {
            Ok(EntrySourceInfo {
                entry_id: row.get(0)?,
                source_kind: row.get(1)?,
                entity_kind: row.get(2)?,
                canonical_url: row.get(3)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

fn new_summary_uid() -> String {
    format!("sum_{}", &Uuid::new_v4().simple().to_string()[..10])
}

/// Creates a fresh pending summary attempt for one cache key.
///
/// Attempts are intentionally not unique by cache key: a forced regeneration
/// must leave an older completed result available while the new attempt runs.
pub fn upsert_pending_entry_summary(
    conn: &Connection,
    entry_id: i64,
    provider_kind: &str,
    provider_model: Option<&str>,
    prompt_version: &str,
    input_sha256: &str,
) -> Result<String> {
    let summary_uid = new_summary_uid();
    let now = now_timestamp();
    let model = provider_model.unwrap_or("");
    conn.execute(
        "INSERT INTO entry_summaries
             (summary_uid, entry_id, provider_kind, provider_model, prompt_version,
              input_sha256, status, summary_text, error_text, created_at, updated_at, completed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', NULL, NULL, ?7, ?7, NULL)",
        rusqlite::params![
            summary_uid,
            entry_id,
            provider_kind,
            model,
            prompt_version,
            input_sha256,
            now
        ],
    )?;
    Ok(summary_uid)
}

/// Completes a summary while retaining the provider's concrete response model
/// for display. The requested provider model remains the cache-key identity.
pub fn update_entry_summary_completed(
    conn: &Connection,
    summary_uid: &str,
    summary_text: &str,
    resolved_model: Option<&str>,
) -> Result<()> {
    let now = now_timestamp();
    conn.execute(
        "UPDATE entry_summaries
         SET status = 'completed', summary_text = ?1, error_text = NULL,
             resolved_model = ?2, completed_at = ?3, updated_at = ?3
         WHERE summary_uid = ?4",
        rusqlite::params![summary_text, resolved_model, now, summary_uid],
    )?;
    Ok(())
}

/// Inserts an already-completed summary written outside the provider pipeline
/// (an agent via the API, or a hand edit). Returns the new `summary_uid`.
pub fn insert_completed_entry_summary(
    conn: &Connection,
    entry_id: i64,
    provider_kind: &str,
    model: Option<&str>,
    prompt_version: &str,
    input_sha256: &str,
    summary_text: &str,
) -> Result<String> {
    let summary_uid = new_summary_uid();
    let now = now_timestamp();
    conn.execute(
        "INSERT INTO entry_summaries
             (summary_uid, entry_id, provider_kind, provider_model, prompt_version,
              input_sha256, status, summary_text, resolved_model, error_text,
              created_at, updated_at, completed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'completed', ?7, ?8, NULL, ?9, ?9, ?9)",
        rusqlite::params![
            summary_uid,
            entry_id,
            provider_kind,
            model.unwrap_or(""),
            prompt_version,
            input_sha256,
            summary_text,
            model,
            now
        ],
    )?;
    Ok(summary_uid)
}

/// Moves a summary row through `running` → `completed` / `failed`.
/// `completed_at` is stamped only on the terminal `completed` transition.
pub fn update_entry_summary_status(
    conn: &Connection,
    summary_uid: &str,
    status: &str,
    summary_text: Option<&str>,
    error_text: Option<&str>,
) -> Result<()> {
    let now = now_timestamp();
    let completed_at = if status == "completed" {
        Some(now.clone())
    } else {
        None
    };
    conn.execute(
        "UPDATE entry_summaries
         SET status = ?1, summary_text = ?2, error_text = ?3,
             completed_at = ?4, updated_at = ?5
         WHERE summary_uid = ?6",
        rusqlite::params![
            status,
            summary_text,
            error_text,
            completed_at,
            now,
            summary_uid
        ],
    )?;
    Ok(())
}

/// Replaces a summary row's input digest (used once a deferred input is built).
/// Also bumps `updated_at`.
pub fn update_entry_summary_input_sha256(
    conn: &Connection,
    summary_uid: &str,
    input_sha256: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE entry_summaries SET input_sha256 = ?1, updated_at = ?2 WHERE summary_uid = ?3",
        params![input_sha256, now_timestamp(), summary_uid],
    )?;
    Ok(())
}

/// Returns one summary by its public uid.
pub fn get_entry_summary_by_uid(
    conn: &Connection,
    summary_uid: &str,
) -> Result<Option<EntrySummaryRecord>> {
    conn.query_row(
        &format!("{ENTRY_SUMMARY_COLS} WHERE s.summary_uid = ?1"),
        [summary_uid],
        map_entry_summary,
    )
    .optional()
    .map_err(Into::into)
}

/// Looks up the row for one exact cache key — used to short-circuit a POST when
/// a completed summary for identical input already exists and `force` is false.
pub fn find_entry_summary(
    conn: &Connection,
    entry_id: i64,
    provider_kind: &str,
    provider_model: Option<&str>,
    prompt_version: &str,
    input_sha256: &str,
) -> Result<Option<EntrySummaryRecord>> {
    conn.query_row(
        &format!(
            "{ENTRY_SUMMARY_COLS}
             WHERE s.entry_id = ?1 AND s.provider_kind = ?2 AND s.provider_model = ?3
               AND s.prompt_version = ?4 AND s.input_sha256 = ?5
             ORDER BY CASE WHEN s.status = 'completed' THEN 0 ELSE 1 END,
                      s.completed_at DESC, s.updated_at DESC, s.id DESC"
        ),
        rusqlite::params![
            entry_id,
            provider_kind,
            provider_model.unwrap_or(""),
            prompt_version,
            input_sha256
        ],
        map_entry_summary,
    )
    .optional()
    .map_err(Into::into)
}

/// Most recently touched summary for an entry, whatever its status.
/// Used where a caller explicitly needs the most recent attempt regardless of
/// whether it has completed.
pub fn latest_entry_summary(
    conn: &Connection,
    entry_id: i64,
) -> Result<Option<EntrySummaryRecord>> {
    conn.query_row(
        &format!(
            "{ENTRY_SUMMARY_COLS} WHERE s.entry_id = ?1
             ORDER BY s.updated_at DESC, s.id DESC LIMIT 1"
        ),
        [entry_id],
        map_entry_summary,
    )
    .optional()
    .map_err(Into::into)
}

/// The most recent completed summary, excluding in-flight and failed attempts.
/// This is the stable summary shown in entry detail and used by free-text search.
pub fn latest_completed_entry_summary(
    conn: &Connection,
    entry_id: i64,
) -> Result<Option<EntrySummaryRecord>> {
    conn.query_row(
        &format!(
            "{ENTRY_SUMMARY_COLS} WHERE s.entry_id = ?1 AND s.status = 'completed'
             ORDER BY s.completed_at DESC, s.updated_at DESC, s.id DESC LIMIT 1"
        ),
        [entry_id],
        map_entry_summary,
    )
    .optional()
    .map_err(Into::into)
}

/// The newest non-completed replacement attempt after the retained completed
/// result. This includes failed rows so authenticated callers can show a recent
/// failure beside readable content, but suppresses historical failures after a
/// newer successful regeneration.
pub fn latest_entry_summary_attempt(
    conn: &Connection,
    entry_id: i64,
) -> Result<Option<EntrySummaryRecord>> {
    conn.query_row(
        &format!(
            "{ENTRY_SUMMARY_COLS} WHERE s.entry_id = ?1 AND s.status != 'completed'
               AND (
                   NOT EXISTS (
                       SELECT 1 FROM entry_summaries c
                       WHERE c.entry_id = s.entry_id AND c.status = 'completed'
                   )
                   OR (s.updated_at, s.id) > (
                       SELECT c.updated_at, c.id FROM entry_summaries c
                       WHERE c.entry_id = s.entry_id AND c.status = 'completed'
                       ORDER BY c.completed_at DESC, c.updated_at DESC, c.id DESC LIMIT 1
                   )
               )
             ORDER BY s.updated_at DESC, s.id DESC LIMIT 1"
        ),
        [entry_id],
        map_entry_summary,
    )
    .optional()
    .map_err(Into::into)
}

// ── entry_transcriptions ───────────────────────────────────────────────────

const ENTRY_TRANSCRIPTION_COLS: &str =
    "SELECT t.transcription_uid, e.entry_uid, t.engine_kind, t.engine_model,
            t.language, t.status, t.error_text, t.created_at, t.updated_at, t.completed_at
     FROM entry_transcriptions t
     JOIN archived_entries e ON e.id = t.entry_id";

fn map_entry_transcription(row: &rusqlite::Row<'_>) -> rusqlite::Result<EntryTranscriptionRecord> {
    Ok(EntryTranscriptionRecord {
        transcription_uid: row.get(0)?,
        entry_uid: row.get(1)?,
        engine_kind: row.get(2)?,
        engine_model: row.get::<_, Option<String>>(3)?.filter(|m| !m.is_empty()),
        language: row.get(4)?,
        status: row.get(5)?,
        error_text: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
        completed_at: row.get(9)?,
    })
}

fn new_transcription_uid() -> String {
    format!("trn_{}", &Uuid::new_v4().simple().to_string()[..10])
}

/// Atomically creates a `'pending'` transcription attempt for `entry_id` unless
/// one is already `'pending'` or `'running'`, returning `Ok(None)` in that case.
pub fn try_insert_pending_entry_transcription(
    conn: &Connection,
    entry_id: i64,
    engine_kind: &str,
    engine_model: Option<&str>,
    language: Option<&str>,
) -> Result<Option<String>> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let active: bool = tx.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM entry_transcriptions
            WHERE entry_id = ?1 AND status IN ('pending', 'running')
        )",
        [entry_id],
        |row| row.get(0),
    )?;
    if active {
        return Ok(None);
    }
    let uid = new_transcription_uid();
    let now = now_timestamp();
    let model = engine_model.unwrap_or("");
    tx.execute(
        "INSERT INTO entry_transcriptions
             (transcription_uid, entry_id, engine_kind, engine_model, language,
              status, error_text, created_at, updated_at, completed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'pending', NULL, ?6, ?6, NULL)",
        params![uid, entry_id, engine_kind, model, language, now],
    )?;
    tx.commit()?;
    Ok(Some(uid))
}

/// Moves a transcription row through `pending` → `running` → `completed` / `failed`.
/// `completed_at` is stamped only on the terminal `completed` transition.
pub fn update_entry_transcription_status(
    conn: &Connection,
    transcription_uid: &str,
    status: &str,
    error_text: Option<&str>,
) -> Result<()> {
    let now = now_timestamp();
    let completed_at = (status == "completed").then(|| now.clone());
    conn.execute(
        "UPDATE entry_transcriptions
         SET status = ?1, error_text = ?2, completed_at = ?3, updated_at = ?4
         WHERE transcription_uid = ?5",
        params![status, error_text, completed_at, now, transcription_uid],
    )?;
    Ok(())
}

pub fn get_entry_transcription_by_uid(
    conn: &Connection,
    transcription_uid: &str,
) -> Result<Option<EntryTranscriptionRecord>> {
    conn.query_row(
        &format!("{ENTRY_TRANSCRIPTION_COLS} WHERE t.transcription_uid = ?1"),
        [transcription_uid],
        map_entry_transcription,
    )
    .optional()
    .map_err(Into::into)
}

pub fn latest_completed_entry_transcription(
    conn: &Connection,
    entry_id: i64,
) -> Result<Option<EntryTranscriptionRecord>> {
    conn.query_row(
        &format!(
            "{ENTRY_TRANSCRIPTION_COLS} WHERE t.entry_id = ?1 AND t.status = 'completed'
             ORDER BY t.completed_at DESC, t.updated_at DESC, t.id DESC LIMIT 1"
        ),
        [entry_id],
        map_entry_transcription,
    )
    .optional()
    .map_err(Into::into)
}

/// Newest non-completed attempt after the latest completed transcription, or any
/// active/failed attempt when none has completed yet.
pub fn latest_entry_transcription_attempt(
    conn: &Connection,
    entry_id: i64,
) -> Result<Option<EntryTranscriptionRecord>> {
    conn.query_row(
        &format!(
            "{ENTRY_TRANSCRIPTION_COLS} WHERE t.entry_id = ?1 AND t.status != 'completed'
               AND (
                   NOT EXISTS (
                       SELECT 1 FROM entry_transcriptions c
                       WHERE c.entry_id = t.entry_id AND c.status = 'completed'
                   )
                   OR (t.updated_at, t.id) > (
                       SELECT c.updated_at, c.id FROM entry_transcriptions c
                       WHERE c.entry_id = t.entry_id AND c.status = 'completed'
                       ORDER BY c.completed_at DESC, c.updated_at DESC, c.id DESC LIMIT 1
                   )
               )
             ORDER BY t.updated_at DESC, t.id DESC LIMIT 1"
        ),
        [entry_id],
        map_entry_transcription,
    )
    .optional()
    .map_err(Into::into)
}

pub fn create_archive_run(
    conn: &Connection,
    created_by_user_id: i64,
    requested_count: i64,
) -> Result<ArchiveRun> {
    let run_uid = public_id("run");
    conn.execute(
        "INSERT INTO archive_runs (
            run_uid, created_by_user_id, started_at, status, requested_count
        ) VALUES (?1, ?2, ?3, 'in_progress', ?4)",
        params![
            run_uid,
            created_by_user_id,
            now_timestamp(),
            requested_count
        ],
    )?;

    Ok(ArchiveRun {
        id: conn.last_insert_rowid(),
        run_uid,
    })
}

pub fn create_archive_run_item(
    conn: &Connection,
    run_id: i64,
    parent_item_id: Option<i64>,
    ordinal: i64,
    requested_locator: &str,
    canonical_locator: Option<&str>,
    source_kind: &str,
    entity_kind: &str,
) -> Result<ArchiveRunItem> {
    let item_uid = public_id("item");
    conn.execute(
        "INSERT INTO archive_run_items (
            run_id, item_uid, parent_item_id, ordinal, requested_locator, canonical_locator,
            source_kind, entity_kind, status
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'in_progress')",
        params![
            run_id,
            item_uid,
            parent_item_id,
            ordinal,
            requested_locator,
            canonical_locator,
            source_kind,
            entity_kind
        ],
    )?;

    Ok(ArchiveRunItem {
        id: conn.last_insert_rowid(),
        item_uid,
    })
}

pub fn complete_archive_run_item(
    conn: &Connection,
    item_id: i64,
    produced_entry_id: i64,
) -> Result<()> {
    conn.execute(
        "UPDATE archive_run_items
         SET status = 'completed', produced_entry_id = ?1, error_text = NULL
         WHERE id = ?2",
        params![produced_entry_id, item_id],
    )?;
    refresh_run_counters(conn, run_id_for_item(conn, item_id)?)?;
    Ok(())
}

pub fn fail_archive_run_item(conn: &Connection, item_id: i64, error_text: &str) -> Result<()> {
    conn.execute(
        "UPDATE archive_run_items
         SET status = 'failed', error_text = ?1
         WHERE id = ?2",
        params![error_text, item_id],
    )?;
    refresh_run_counters(conn, run_id_for_item(conn, item_id)?)?;
    Ok(())
}

pub fn finish_archive_run(conn: &Connection, run_id: i64) -> Result<()> {
    refresh_run_counters(conn, run_id)?;
    let failed_count: i64 = conn.query_row(
        "SELECT failed_count FROM archive_runs WHERE id = ?1",
        [run_id],
        |row| row.get(0),
    )?;
    let status = if failed_count > 0 {
        "failed"
    } else {
        "completed"
    };
    conn.execute(
        "UPDATE archive_runs SET status = ?1, finished_at = ?2 WHERE id = ?3",
        params![status, now_timestamp(), run_id],
    )?;
    Ok(())
}

/// Returns the number of completed **child** archive_run_items for a run.
///
/// Excludes the container item (parent_item_id IS NULL) so that a playlist
/// where every video fails still returns 0 even though the container item
/// itself was completed before child downloads started.
pub fn get_run_completed_child_count(conn: &Connection, run_id: i64) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM archive_run_items
         WHERE run_id = ?1 AND status = 'completed' AND parent_item_id IS NOT NULL",
        [run_id],
        |row| row.get(0),
    )?)
}

pub fn fail_archive_run(conn: &Connection, run_id: i64, error_summary: &str) -> Result<()> {
    refresh_run_counters(conn, run_id)?;
    conn.execute(
        "UPDATE archive_runs
         SET status = 'failed', finished_at = ?1, error_summary = ?2
         WHERE id = ?3",
        params![now_timestamp(), error_summary, run_id],
    )?;
    Ok(())
}

pub fn upsert_source_identity(
    conn: &Connection,
    source_kind: &str,
    entity_kind: &str,
    external_id: Option<&str>,
    canonical_url: Option<&str>,
    normalized_locator: &str,
) -> Result<i64> {
    let identity_key = identity_key(
        source_kind,
        entity_kind,
        external_id,
        canonical_url,
        normalized_locator,
    );
    conn.execute(
        "INSERT OR IGNORE INTO source_identities (
            source_kind, entity_kind, external_id, canonical_url, normalized_locator, identity_key
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            source_kind,
            entity_kind,
            external_id,
            canonical_url,
            normalized_locator,
            identity_key
        ],
    )?;

    let id = conn.query_row(
        "SELECT id FROM source_identities WHERE identity_key = ?1",
        [identity_key],
        |row| row.get(0),
    )?;
    Ok(id)
}

/// Computes and stores `cached_bytes` for a single entry.
///
/// Must be called after all artifacts for the entry have been inserted so the
/// correlated subquery sees the complete artifact set. Ordering by `archived_at`
/// (tiebreak: `id`) matches the display ordering used in listings.
pub fn refresh_entry_cached_bytes(conn: &Connection, entry_id: i64) -> Result<()> {
    let cached: i64 = conn.query_row(
        "SELECT COALESCE(SUM(b.byte_size), 0)
         FROM entry_artifacts ea
         JOIN blobs b ON b.id = ea.blob_id
         JOIN archived_entries e ON e.id = ea.entry_id
         WHERE ea.entry_id = ?1
           AND ea.blob_id IS NOT NULL
           AND ea.artifact_role != 'avatar'
           AND EXISTS (
               SELECT 1
               FROM entry_artifacts ea2
               JOIN archived_entries e2 ON e2.id = ea2.entry_id
               WHERE ea2.blob_id = ea.blob_id
                 AND (e2.archived_at < e.archived_at
                      OR (e2.archived_at = e.archived_at AND e2.id < ?1))
           )",
        [entry_id],
        |row| row.get(0),
    )?;
    conn.execute(
        "UPDATE archived_entries SET cached_bytes = ?1 WHERE id = ?2",
        params![cached, entry_id],
    )?;
    Ok(())
}

/// Recomputes `cached_bytes` for entries that shared blobs with `entry_id` and
/// were archived after it.
///
/// Must be called **before** the entry row is deleted so that the shared-blob
/// lookup still works. The inner EXISTS deliberately excludes `entry_id` so each
/// affected entry is recomputed as if that entry no longer exists.
///
/// Intended to be dispatched asynchronously: acknowledge the delete to the user
/// first, then call this on a background thread.
pub fn cascade_cached_bytes_after_delete(conn: &Connection, entry_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE archived_entries
         SET cached_bytes = (
             SELECT COALESCE(SUM(b.byte_size), 0)
             FROM entry_artifacts ea
             JOIN blobs b ON b.id = ea.blob_id
             WHERE ea.entry_id = archived_entries.id
               AND ea.blob_id IS NOT NULL
               AND ea.artifact_role != 'avatar'
               AND EXISTS (
                   SELECT 1
                   FROM entry_artifacts ea3
                   JOIN archived_entries e3 ON e3.id = ea3.entry_id
                   WHERE ea3.blob_id = ea.blob_id
                     AND e3.id != ?1
                     AND (e3.archived_at < archived_entries.archived_at
                          OR (e3.archived_at = archived_entries.archived_at
                              AND e3.id < archived_entries.id))
               )
         )
         WHERE id IN (
             SELECT DISTINCT ea2.entry_id
             FROM entry_artifacts ea_del
             JOIN entry_artifacts ea2   ON ea2.blob_id = ea_del.blob_id
             JOIN archived_entries e_del ON e_del.id = ea_del.entry_id
             JOIN archived_entries e2   ON e2.id = ea2.entry_id
             WHERE ea_del.entry_id = ?1
               AND ea2.entry_id != ?1
               AND (e2.archived_at > e_del.archived_at
                    OR (e2.archived_at = e_del.archived_at AND e2.id > ?1))
         )",
        [entry_id],
    )?;
    Ok(())
}

/// Recalculates `cached_bytes` for every entry that shares a blob with any member of
/// `subtree_ids` and was archived after that member, treating the whole subtree as absent.
///
/// Unlike `cascade_cached_bytes_after_delete` (single-entry), this excludes **all** subtree IDs
/// from the EXISTS check in one SQL pass, so sibling entries don't falsely count each other as
/// "still there" during the recalculation.
///
/// Must be called before any subtree rows are deleted so the `entry_artifacts` JOIN resolves.
fn cascade_cached_bytes_after_subtree_delete(conn: &Connection, subtree_ids: &[i64]) -> Result<()> {
    if subtree_ids.is_empty() {
        return Ok(());
    }
    // Build ?1,?2,…,?N — positional params can be re-referenced multiple times in one statement.
    let ph: String = (1..=subtree_ids.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "UPDATE archived_entries
         SET cached_bytes = (
             SELECT COALESCE(SUM(b.byte_size), 0)
             FROM entry_artifacts ea
             JOIN blobs b ON b.id = ea.blob_id
             WHERE ea.entry_id = archived_entries.id
               AND ea.blob_id IS NOT NULL
               AND ea.artifact_role != 'avatar'
               AND EXISTS (
                   SELECT 1
                   FROM entry_artifacts ea3
                   JOIN archived_entries e3 ON e3.id = ea3.entry_id
                   WHERE ea3.blob_id = ea.blob_id
                     AND e3.id NOT IN ({ph})
                     AND (e3.archived_at < archived_entries.archived_at
                          OR (e3.archived_at = archived_entries.archived_at
                              AND e3.id < archived_entries.id))
               )
         )
         WHERE id NOT IN ({ph})
           AND id IN (
               SELECT DISTINCT ea2.entry_id
               FROM entry_artifacts ea_sub
               JOIN entry_artifacts ea2  ON ea2.blob_id  = ea_sub.blob_id
               JOIN archived_entries e_sub ON e_sub.id   = ea_sub.entry_id
               JOIN archived_entries e2    ON e2.id      = ea2.entry_id
               WHERE ea_sub.entry_id IN ({ph})
                 AND ea2.entry_id NOT IN ({ph})
                 AND (e2.archived_at > e_sub.archived_at
                      OR (e2.archived_at = e_sub.archived_at
                          AND e2.id > e_sub.id))
           )"
    );
    conn.execute(&sql, rusqlite::params_from_iter(subtree_ids.iter()))?;
    Ok(())
}

/// Deletes an entry and every descendant in its tree (identified by `root_entry_id = entry_id`).
///
/// Call order matters:
/// 1. Collect all subtree IDs while the rows still exist.
/// 2. Run `cascade_cached_bytes_after_subtree_delete` in one SQL pass that excludes the entire
///    subtree — necessary so sibling blobs don't falsely satisfy the EXISTS check for each other.
/// 3. NULL `archive_run_items.produced_entry_id` for every subtree entry (FK has no ON DELETE
///    action; would otherwise block with `PRAGMA foreign_keys = ON`).
/// 4. Delete children before root (self-referential `parent_entry_id` FK has no cascade).
/// 5. Delete the root entry; CASCADE handles `entry_artifacts`, `entry_tag_assignments`,
///    and `collection_entries` automatically.
///
/// Returns `Ok(false)` if no entry with `entry_uid` was found; `Ok(true)` otherwise.
/// Wrap in a transaction at the call site for atomicity.
pub fn delete_entry(conn: &Connection, entry_uid: &str) -> Result<bool> {
    let entry_id: Option<i64> = conn
        .query_row(
            "SELECT id FROM archived_entries WHERE entry_uid = ?1",
            [entry_uid],
            |row| row.get(0),
        )
        .optional()?;

    let entry_id = match entry_id {
        Some(id) => id,
        None => return Ok(false),
    };

    // Collect the full subtree (entry itself + any descendants) while rows still exist.
    // Must include the entry itself: for a child entry root_entry_id = ?1 returns nothing
    // (no grandchildren), so without `id = ?1` the set would be empty and
    // cascade_cached_bytes_after_subtree_delete would not recalculate shared-blob totals.
    let subtree_ids: Vec<i64> = {
        let mut stmt =
            conn.prepare("SELECT id FROM archived_entries WHERE id = ?1 OR root_entry_id = ?1")?;
        stmt.query_map([entry_id], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?
    };

    // One-pass set-aware cascade: recalculate cached_bytes for all external entries that
    // shared blobs with any subtree member, excluding every subtree ID simultaneously.
    cascade_cached_bytes_after_subtree_delete(conn, &subtree_ids)?;

    // Null the FK that has no ON DELETE action. Must cover:
    // - The entry itself (child entry: root_entry_id = playlist root, not self)
    // - All descendants (root entry: children have root_entry_id = entry_id)
    conn.execute(
        "UPDATE archive_run_items SET produced_entry_id = NULL
         WHERE produced_entry_id = ?1
            OR produced_entry_id IN (
               SELECT id FROM archived_entries WHERE root_entry_id = ?1
            )",
        [entry_id],
    )?;

    // Children first — self-referential parent_entry_id FK has no cascade.
    conn.execute(
        "DELETE FROM archived_entries WHERE root_entry_id = ?1 AND id != ?1",
        [entry_id],
    )?;

    // Root entry: CASCADE handles entry_artifacts, entry_tag_assignments, collection_entries.
    conn.execute("DELETE FROM archived_entries WHERE id = ?1", [entry_id])?;

    Ok(true)
}

/// Metadata-only compatibility helper for fixtures and legacy callers.
/// Production writers must use `ingest_file`/`ingest_bytes`, which ensure durable
/// placement before committing metadata. This helper also records local placement.
pub fn upsert_blob(conn: &Connection, blob: &BlobRecord) -> Result<i64> {
    conn.execute(
        "INSERT OR IGNORE INTO blobs (
            sha256, byte_size, mime_type, extension, raw_relpath, created_at, last_ingested_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        params![
            blob.sha256,
            blob.byte_size,
            blob.mime_type,
            blob.extension,
            blob.raw_relpath,
            now_timestamp()
        ],
    )?;

    let id = conn.query_row(
        "SELECT id FROM blobs WHERE sha256 = ?1",
        [blob.sha256.as_str()],
        |row| row.get(0),
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO blob_locations(blob_id,backend_id,state,object_key,stored_size,updated_at)
         SELECT id,'local','present',raw_relpath,byte_size,?1 FROM blobs WHERE id=?2",
        params![now_timestamp(),id],
    )?;
    Ok(id)
}

/// Returns the `BlobRecord` for the given SHA-256 hex digest, or `None` if not found.
pub fn get_blob_by_sha256(conn: &Connection, sha256: &str) -> Result<Option<BlobRecord>> {
    conn.query_row(
        "SELECT sha256, byte_size, mime_type, extension, raw_relpath
         FROM blobs WHERE sha256 = ?1",
        [sha256],
        |row| {
            Ok(BlobRecord {
                sha256: row.get(0)?,
                byte_size: row.get(1)?,
                mime_type: row.get(2)?,
                extension: row.get(3)?,
                raw_relpath: row.get(4)?,
            })
        },
    )
    .optional()
    .map_err(anyhow::Error::from)
}

/// Active publication work, not merely a job waiting for a human or an origin timer.
/// Call again inside a deletion transaction to close the publication/GC race.
pub fn has_active_capture_work(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM capture_jobs
         WHERE (crawl_state IS NULL AND status IN ('pending','running'))
            OR (crawl_state IS NOT NULL AND
                (worker_lease_id IS NOT NULL OR crawl_state IN ('submitted','finalizing'))))
         OR EXISTS(SELECT 1 FROM entry_summaries WHERE status IN ('pending','running')
                   AND input_sha256=?1)",
        [crate::summarizer::SUBTITLE_FETCH_PENDING_INPUT_SHA256],
        |r| r.get(0),
    )?)
}

/// Running crawl roots cannot be removed while workers or review commands reference them.
pub fn crawl_root_is_active(conn: &Connection, entry_id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM crawl_sessions s JOIN capture_jobs j ON j.job_uid=s.job_uid
         WHERE s.root_entry_id=?1 AND j.crawl_state NOT IN ('completed','cancelled'))",
        [entry_id],
        |r| r.get(0),
    )?)
}

/// Remove only a terminal crawl's graph; the archive run and job remain available.
pub fn delete_finished_crawl_for_root(conn: &Connection, entry_id: i64) -> Result<()> {
    conn.execute(
        "DELETE FROM crawl_sessions WHERE root_entry_id=?1 AND job_uid IN
         (SELECT job_uid FROM capture_jobs WHERE crawl_state IN ('completed','cancelled'))",
        [entry_id],
    )?;
    Ok(())
}

/// Returns `true` while a summary-time subtitle fetch is in flight (a
/// `pending`/`running` summary row still carrying the placeholder digest).
/// Like a capture, the fetch moves files into `raw/` before writing DB rows.
pub fn has_pending_subtitle_fetches(conn: &Connection) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM entry_summaries
         WHERE status IN ('pending', 'running') AND input_sha256 = ?1",
        [crate::summarizer::SUBTITLE_FETCH_PENDING_INPUT_SHA256],
        |row| row.get(0),
    )?;
    Ok(n > 0)
}

/// Returns `(id, raw_relpath, byte_size)` for every blob row not referenced by any
/// `entry_artifacts.blob_id`.  These DB rows are safe to delete regardless of whether
/// a disk file still exists at their `raw_relpath`.
pub fn list_orphaned_blob_rows(conn: &Connection) -> Result<Vec<(i64, String, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT id, raw_relpath, byte_size FROM blobs \
         WHERE id NOT IN \
           (SELECT DISTINCT blob_id FROM entry_artifacts WHERE blob_id IS NOT NULL)",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Returns the set of all file relpaths (relative to `store_path`) that are currently
/// referenced by at least one live entry_artifact, either directly via
/// `entry_artifacts.relpath` or indirectly via a live blob's `raw_relpath`.
/// Any disk file whose relpath is in this set must NOT be deleted.
pub fn all_referenced_file_relpaths(
    conn: &Connection,
) -> Result<std::collections::HashSet<String>> {
    let mut set = std::collections::HashSet::new();
    {
        let mut stmt = conn.prepare("SELECT DISTINCT relpath FROM entry_artifacts")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            set.insert(row.get::<_, String>(0)?);
        }
    }
    {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT raw_relpath FROM blobs \
             WHERE id IN \
               (SELECT DISTINCT blob_id FROM entry_artifacts WHERE blob_id IS NOT NULL)",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            set.insert(row.get::<_, String>(0)?);
        }
    }
    Ok(set)
}

/// Delete every blob row not referenced by any `entry_artifacts.blob_id`.
/// Returns the number of rows deleted.
pub fn delete_orphaned_blob_rows(conn: &Connection) -> Result<usize> {
    Ok(conn.execute(
        "DELETE FROM blobs WHERE id NOT IN \
           (SELECT DISTINCT blob_id FROM entry_artifacts WHERE blob_id IS NOT NULL)",
        [],
    )?)
}

/// Inserts an entry and enrolls it in the default collection atomically. Every
/// `open_or_initialize` re-runs the default-collection backfill, which enrolls a `private`
/// entry with bits 0; if another connection could see the entry row before its enrollment,
/// that backfill would win the `INSERT OR IGNORE` and hide the new entry from users.
pub fn create_archived_entry(conn: &Connection, entry: &NewEntry) -> Result<ArchivedEntry> {
    validate_visibility(&entry.visibility)?;
    conn.execute_batch("SAVEPOINT create_archived_entry")?;
    match insert_and_enroll_entry(conn, entry) {
        Ok(created) => {
            conn.execute_batch("RELEASE create_archived_entry")?;
            Ok(created)
        }
        Err(e) => {
            conn.execute_batch("ROLLBACK TO create_archived_entry; RELEASE create_archived_entry")?;
            Err(e)
        }
    }
}

fn insert_and_enroll_entry(conn: &Connection, entry: &NewEntry) -> Result<ArchivedEntry> {
    let entry_uid = public_id("entry");
    let structured_root_relpath = String::new();

    conn.execute(
        "INSERT INTO archived_entries (
            entry_uid, source_identity_id, archive_run_id, parent_entry_id, root_entry_id,
            created_by_user_id, owned_by_user_id, source_kind, entity_kind, title, visibility,
            archived_at, original_published_at, structured_root_relpath, representation_kind,
            source_metadata_json, display_metadata_json, position
        ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
            ?12, NULL, ?13, ?14, ?15, ?16,
            CASE WHEN ?4 IS NULL THEN NULL ELSE (
                SELECT COALESCE(MAX(position), -1) + 1
                FROM archived_entries WHERE parent_entry_id = ?4
            ) END
        )",
        params![
            entry_uid,
            entry.source_identity_id,
            entry.archive_run_id,
            entry.parent_entry_id,
            entry.root_entry_id,
            entry.created_by_user_id,
            entry.owned_by_user_id,
            entry.source_kind,
            entry.entity_kind,
            entry.title,
            entry.visibility,
            now_timestamp(),
            structured_root_relpath,
            entry.representation_kind,
            entry.source_metadata_json,
            entry.display_metadata_json
        ],
    )?;
    let id = conn.last_insert_rowid();

    if entry.root_entry_id.is_none() {
        conn.execute(
            "UPDATE archived_entries SET root_entry_id = ?1 WHERE id = ?1",
            [id],
        )?;
    }

    // Auto-enroll in the default collection.
    // Root entries: use the collection's configured default_visibility_bits so the
    // archive owner's visibility setting is respected — capture always passes
    // "private" (visibility_to_bits → 0) as a safe fallback regardless of intent.
    // Child entries (parent_entry_id IS NOT NULL): keep visibility_to_bits(entry.visibility)
    // so they inherit the private/unlisted bits set by the parent capture path;
    // list_child_entries_inherits_parent_visibility documents this contract.
    let default_coll_id = ensure_default_collection(conn)?;
    let vbits: u32 = if entry.parent_entry_id.is_none() {
        conn.query_row(
            "SELECT default_visibility_bits FROM collections WHERE id = ?1",
            [default_coll_id],
            |row| row.get::<_, i64>(0).map(|v| v as u32),
        )?
    } else {
        visibility_to_bits(&entry.visibility)
    };
    add_entry_to_collection(conn, default_coll_id, id, vbits)?;

    Ok(ArchivedEntry {
        id,
        entry_uid,
        structured_root_relpath,
    })
}

pub fn add_entry_artifact(conn: &Connection, artifact: &NewArtifact) -> Result<i64> {
    conn.execute(
        "INSERT INTO entry_artifacts (
            entry_id, artifact_role, storage_area, relpath, blob_id, logical_path, metadata_json
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            artifact.entry_id,
            artifact.artifact_role,
            artifact.storage_area,
            artifact.relpath,
            artifact.blob_id,
            artifact.logical_path,
            artifact.metadata_json
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// One artifact of a given role, with its blob MIME type when it has a blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleArtifact {
    pub id: i64,
    pub relpath: String,
    pub mime_type: Option<String>,
    pub metadata_json: Option<String>,
}

/// Lists an entry's artifacts with `role`, in insertion (id) order.
pub fn list_entry_artifacts_by_role(
    conn: &Connection,
    entry_id: i64,
    role: &str,
) -> Result<Vec<RoleArtifact>> {
    let mut stmt = conn.prepare(
        "SELECT ea.id, ea.relpath, b.mime_type, ea.metadata_json
         FROM entry_artifacts ea
         LEFT JOIN blobs b ON b.id = ea.blob_id
         WHERE ea.entry_id = ?1 AND ea.artifact_role = ?2
         ORDER BY ea.id ASC",
    )?;
    let rows = stmt
        .query_map(params![entry_id, role], |row| {
            Ok(RoleArtifact {
                id: row.get(0)?,
                relpath: row.get(1)?,
                mime_type: row.get(2)?,
                metadata_json: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// True if the entry already has an artifact with `role` pointing at `blob_id`.
/// `entry_artifacts` has no uniqueness constraint, so callers dedupe with this.
pub fn entry_has_artifact_blob(
    conn: &Connection,
    entry_id: i64,
    role: &str,
    blob_id: i64,
) -> Result<bool> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM entry_artifacts
             WHERE entry_id = ?1 AND artifact_role = ?2 AND blob_id = ?3
         )",
        params![entry_id, role, blob_id],
        |row| row.get(0),
    )?;
    Ok(exists)
}

pub fn remove_entry_tag_assignment(conn: &Connection, entry_id: i64, tag_id: i64) -> Result<()> {
    conn.execute(
        "DELETE FROM entry_tag_assignments WHERE entry_id = ?1 AND tag_id = ?2",
        params![entry_id, tag_id],
    )?;
    Ok(())
}

pub fn list_all_tags(conn: &Connection) -> Result<Vec<TagRecord>> {
    let mut stmt = conn.prepare(
        "SELECT id, tag_uid, parent_tag_id, name, slug, full_path
         FROM tags
         ORDER BY full_path",
    )?;
    let records = stmt
        .query_map([], |row| {
            Ok(TagRecord {
                id: row.get(0)?,
                tag_uid: row.get(1)?,
                parent_tag_id: row.get(2)?,
                name: row.get(3)?,
                slug: row.get(4)?,
                full_path: row.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()
        .context("failed to list tags")?;
    Ok(records)
}

pub fn list_tags_for_entry(conn: &Connection, entry_id: i64) -> Result<Vec<TagRecord>> {
    let mut stmt = conn.prepare(
        "SELECT t.id, t.tag_uid, t.parent_tag_id, t.name, t.slug, t.full_path
         FROM tags t
         JOIN entry_tag_assignments eta ON eta.tag_id = t.id
         WHERE eta.entry_id = ?1
         ORDER BY t.full_path",
    )?;
    let records = stmt
        .query_map([entry_id], |row| {
            Ok(TagRecord {
                id: row.get(0)?,
                tag_uid: row.get(1)?,
                parent_tag_id: row.get(2)?,
                name: row.get(3)?,
                slug: row.get(4)?,
                full_path: row.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()
        .context("failed to list tags for entry")?;
    Ok(records)
}

pub fn get_tag_by_uid(conn: &Connection, tag_uid: &str) -> Result<Option<TagRecord>> {
    conn.query_row(
        "SELECT id, tag_uid, parent_tag_id, name, slug, full_path
         FROM tags WHERE tag_uid = ?1",
        [tag_uid],
        |row| {
            Ok(TagRecord {
                id: row.get(0)?,
                tag_uid: row.get(1)?,
                parent_tag_id: row.get(2)?,
                name: row.get(3)?,
                slug: row.get(4)?,
                full_path: row.get(5)?,
            })
        },
    )
    .optional()
    .context("failed to get tag by uid")
}

pub fn get_tag_by_path(conn: &Connection, full_path: &str) -> Result<Option<TagRecord>> {
    conn.query_row(
        "SELECT id, tag_uid, parent_tag_id, name, slug, full_path
         FROM tags WHERE full_path = ?1",
        [full_path],
        |row| {
            Ok(TagRecord {
                id: row.get(0)?,
                tag_uid: row.get(1)?,
                parent_tag_id: row.get(2)?,
                name: row.get(3)?,
                slug: row.get(4)?,
                full_path: row.get(5)?,
            })
        },
    )
    .optional()
    .context("failed to get tag by path")
}

#[cfg(test)]
pub fn set_public_settings(
    conn: &Connection,
    public_index_enabled: bool,
    public_entry_content_enabled: bool,
    public_archive_submission_enabled: bool,
) -> Result<()> {
    conn.execute(
        "UPDATE instance_settings
         SET public_index_enabled = ?1,
             public_entry_content_enabled = ?2,
             public_archive_submission_enabled = ?3
         WHERE id = 1",
        params![
            public_index_enabled as i64,
            public_entry_content_enabled as i64,
            public_archive_submission_enabled as i64
        ],
    )?;
    Ok(())
}

#[cfg(test)]
pub fn public_index_entry_count(conn: &Connection) -> Result<i64> {
    let count = conn.query_row(
        "SELECT COUNT(*)
         FROM archived_entries
         WHERE parent_entry_id IS NULL
           AND visibility = 'public'
           AND (SELECT public_index_enabled FROM instance_settings WHERE id = 1) = 1
           AND (SELECT public_entry_content_enabled FROM instance_settings WHERE id = 1) = 1",
        [],
        |row| row.get(0),
    )?;
    Ok(count)
}

#[cfg(test)]
pub fn main_archive_entry_count(conn: &Connection) -> Result<i64> {
    let count = conn.query_row(
        "SELECT COUNT(*) FROM archived_entries WHERE parent_entry_id IS NULL",
        [],
        |row| row.get(0),
    )?;
    Ok(count)
}

pub fn create_tag_path(conn: &Connection, full_path: &str) -> Result<i64> {
    let raw_segments = normalized_tag_segments(full_path)?;
    // Slugify each segment consistently with rename_tag.
    let segments: Vec<String> = raw_segments
        .into_iter()
        .map(slugify_segment)
        .collect::<Result<Vec<_>>>()?;

    let mut parent_tag_id: Option<i64> = None;
    let mut current_path = String::new();
    let mut current_id: i64 = 0;

    for segment in &segments {
        current_path.push('/');
        current_path.push_str(segment);

        if let Some(id) = conn
            .query_row(
                "SELECT id FROM tags WHERE full_path = ?1",
                [current_path.as_str()],
                |row| row.get(0),
            )
            .optional()?
        {
            current_id = id;
            parent_tag_id = Some(id);
            continue;
        }

        conn.execute(
            "INSERT INTO tags (tag_uid, parent_tag_id, name, slug, full_path)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                public_id("tag"),
                parent_tag_id,
                humanize_slug(segment),
                segment.as_str(),
                current_path
            ],
        )?;
        current_id = conn.last_insert_rowid();
        parent_tag_id = Some(current_id);
    }

    Ok(current_id)
}

pub fn assign_entry_to_tag(conn: &Connection, entry_id: i64, tag_id: i64) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO entry_tag_assignments (entry_id, tag_id)
         VALUES (?1, ?2)",
        params![entry_id, tag_id],
    )?;
    Ok(())
}

pub fn entry_count_for_tag_path(conn: &Connection, full_path: &str) -> Result<i64> {
    let count = conn.query_row(
        "WITH RECURSIVE descendants(id) AS (
            SELECT id FROM tags WHERE full_path = ?1
            UNION ALL
            SELECT child.id
            FROM tags child
            JOIN descendants parent ON child.parent_tag_id = parent.id
         )
         SELECT COUNT(DISTINCT eta.entry_id)
         FROM entry_tag_assignments eta
         JOIN descendants d ON eta.tag_id = d.id",
        [full_path],
        |row| row.get(0),
    )?;
    Ok(count)
}

pub fn rename_tag(
    conn: &Connection,
    tag_uid: &str,
    new_segment: &str,
) -> Result<Option<TagRecord>> {
    let new_slug = slugify_segment(new_segment)?;

    // Fetch existing tag.
    let tag = match get_tag_by_uid(conn, tag_uid)? {
        Some(t) => t,
        None => return Ok(None),
    };

    // Build new full_path by replacing the last segment.
    let old_prefix = tag.full_path.clone();
    let parent_prefix = match old_prefix.rfind('/') {
        Some(idx) => &old_prefix[..idx],
        None => "",
    };
    let new_full_path = format!("{}/{}", parent_prefix, new_slug);

    // Collision check: bail if another tag already owns this path.
    if let Some(existing) = get_tag_by_path(conn, &new_full_path)?
        && existing.tag_uid != tag_uid
    {
        bail!("tag path already exists: {new_full_path}");
    }

    let new_name = humanize_slug(&new_slug);

    // Transaction: update the tag row, then cascade path change to descendants.
    let result = (|| -> Result<()> {
        conn.execute_batch("BEGIN")?;
        conn.execute(
            "UPDATE tags SET name=?1, slug=?2, full_path=?3 WHERE tag_uid=?4",
            params![new_name, new_slug, new_full_path, tag_uid],
        )?;
        let old_prefix_slash = format!("{}/", old_prefix);
        let new_prefix_slash = format!("{}/", new_full_path);
        // Replace the leading old_prefix_slash with new_prefix_slash across all
        // descendants. REPLACE(full_path, old, new) would corrupt paths where the
        // old prefix string appears again deeper in the tree (e.g. /foo/other/foo/bar).
        // Use prefix-anchored substitution instead: keep everything after the prefix
        // and prepend the new prefix.
        conn.execute(
            "WITH RECURSIVE descendants(id) AS (\
                SELECT id FROM tags WHERE parent_tag_id = ?1 \
                UNION ALL \
                SELECT t.id FROM tags t JOIN descendants d ON t.parent_tag_id = d.id \
            ) \
            UPDATE tags SET full_path = ?3 || substr(full_path, length(?2) + 1) \
            WHERE id IN (SELECT id FROM descendants)",
            params![tag.id, old_prefix_slash, new_prefix_slash],
        )?;
        conn.execute_batch("COMMIT")?;
        Ok(())
    })();

    if let Err(e) = result {
        let _ = conn.execute_batch("ROLLBACK");
        return Err(e);
    }

    // Re-fetch the updated record.
    get_tag_by_uid(conn, tag_uid)
}

/// Deletes a tag and its entire descendant subtree.
///
/// `entry_tag_assignments` rows are removed automatically via `ON DELETE CASCADE`.
/// `parent_tag_id` has no cascade so a recursive CTE is used to collect the subtree
/// before issuing a single DELETE.
///
/// Returns `Ok(true)` if anything was deleted, `Ok(false)` if `tag_uid` was not found.
pub fn delete_tag(conn: &Connection, tag_uid: &str) -> Result<bool> {
    let deleted = conn.execute(
        "WITH RECURSIVE subtree(id) AS (
             SELECT id FROM tags WHERE tag_uid = ?1
             UNION ALL
             SELECT t.id FROM tags t JOIN subtree s ON t.parent_tag_id = s.id
         )
         DELETE FROM tags WHERE id IN (SELECT id FROM subtree)",
        [tag_uid],
    )?;
    Ok(deleted > 0)
}

/// Moves a tag and its entire subtree to a new parent.
///
/// `new_parent_uid = None` promotes the tag to root level.
/// Returns `Ok(None)` if `tag_uid` is not found.
/// Returns an error if:
/// - `new_parent_uid` refers to the tag itself or a descendant of it
/// - the resulting path would collide with an existing tag
/// - `new_parent_uid` is provided but not found
pub fn move_tag(
    conn: &Connection,
    tag_uid: &str,
    new_parent_uid: Option<&str>,
) -> Result<Option<TagRecord>> {
    let tag = match get_tag_by_uid(conn, tag_uid)? {
        Some(t) => t,
        None => return Ok(None),
    };

    let new_parent: Option<TagRecord> = match new_parent_uid {
        Some(uid) => {
            let parent = match get_tag_by_uid(conn, uid)? {
                Some(p) => p,
                None => bail!("parent tag not found"),
            };
            if parent.tag_uid == tag.tag_uid {
                bail!("cannot move a tag under itself");
            }
            // Reject if the proposed parent is a descendant of the tag being moved.
            if parent.full_path.starts_with(&format!("{}/", tag.full_path)) {
                bail!("cannot move a tag under one of its own descendants");
            }
            Some(parent)
        }
        None => None,
    };

    let new_full_path = match &new_parent {
        Some(p) => format!("{}/{}", p.full_path, tag.slug),
        None => format!("/{}", tag.slug),
    };

    // No-op when the path would not change.
    if new_full_path == tag.full_path {
        return Ok(Some(tag));
    }

    // Collision check.
    if let Some(existing) = get_tag_by_path(conn, &new_full_path)?
        && existing.tag_uid != tag_uid
    {
        bail!("a tag already exists at path: {new_full_path}");
    }

    let new_parent_id: Option<i64> = new_parent.as_ref().map(|p| p.id);
    let tag_id = tag.id;
    let old_prefix_slash = format!("{}/", tag.full_path);
    let new_prefix_slash = format!("{}/", new_full_path);

    let result = (|| -> Result<()> {
        conn.execute_batch("BEGIN")?;
        // Update the moved tag itself: new parent and new full_path.
        conn.execute(
            "UPDATE tags SET parent_tag_id = ?1, full_path = ?2 WHERE tag_uid = ?3",
            params![new_parent_id, new_full_path, tag_uid],
        )?;
        // Cascade the full_path prefix change to every descendant.
        // Use prefix-anchored substitution: ?3 || substr(full_path, length(?2) + 1)
        // rather than REPLACE, which would corrupt paths where the old prefix slug
        // appears again at a non-overlapping position deeper in the tree.
        conn.execute(
            "WITH RECURSIVE descendants(id) AS (\
                 SELECT id FROM tags WHERE parent_tag_id = ?1 \
                 UNION ALL \
                 SELECT t.id FROM tags t JOIN descendants d ON t.parent_tag_id = d.id \
             ) \
             UPDATE tags SET full_path = ?3 || substr(full_path, length(?2) + 1) \
             WHERE id IN (SELECT id FROM descendants)",
            params![tag_id, old_prefix_slash, new_prefix_slash],
        )?;
        conn.execute_batch("COMMIT")?;
        Ok(())
    })();

    if let Err(e) = result {
        let _ = conn.execute_batch("ROLLBACK");
        return Err(e);
    }

    get_tag_by_uid(conn, tag_uid)
}

pub(crate) fn refresh_run_counters(conn: &Connection, run_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE archive_runs
         SET discovered_count = (SELECT COUNT(*) FROM archive_run_items WHERE run_id = ?1),
             completed_count = (SELECT COUNT(*) FROM archive_run_items WHERE run_id = ?1 AND status = 'completed'),
             failed_count = (SELECT COUNT(*) FROM archive_run_items WHERE run_id = ?1 AND status = 'failed')
         WHERE id = ?1",
        [run_id],
    )?;
    Ok(())
}

/// Maps legacy visibility strings to collection_entries.visibility_bits.
/// 'public'→3 (guest|user), 'unlisted'→2 (user only), 'private'→0 (nobody).
pub fn visibility_to_bits(visibility: &str) -> u32 {
    match visibility {
        "public" => 3,
        "unlisted" => 2,
        _ => 0,
    }
}

/// Returns the id of the '_default_' collection, creating it if absent.
pub fn ensure_default_collection(conn: &Connection) -> Result<i64> {
    let now = now_timestamp();
    conn.execute(
        "INSERT OR IGNORE INTO collections (collection_uid, name, slug, default_visibility_bits, created_at) \
         VALUES ('coll_default', 'All Entries', '_default_', 2, ?1)",
        [&now],
    )?;
    let id: i64 = conn.query_row(
        "SELECT id FROM collections WHERE slug = '_default_'",
        [],
        |row| row.get(0),
    )?;
    Ok(id)
}

/// Creates a new collection. Returns the created record.
pub fn create_collection(
    conn: &Connection,
    name: &str,
    slug: &str,
    default_visibility_bits: u32,
    requires_auth: bool,
) -> Result<CollectionRecord> {
    if slug.is_empty() || slug.starts_with('_') {
        anyhow::bail!("collection slug must be non-empty and not start with underscore");
    }
    let collection_uid = public_id("coll");
    let now = now_timestamp();
    conn.execute(
        "INSERT INTO collections (collection_uid, name, slug, default_visibility_bits, requires_auth, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            collection_uid,
            name,
            slug,
            default_visibility_bits as i64,
            requires_auth as i64,
            now
        ],
    )?;
    let id = conn.last_insert_rowid();
    Ok(CollectionRecord {
        id,
        collection_uid,
        name: name.to_string(),
        slug: slug.to_string(),
        default_visibility_bits,
        requires_auth,
        created_at: now,
    })
}

/// Lists all collections ordered by creation date.
pub fn list_collections(conn: &Connection) -> Result<Vec<CollectionRecord>> {
    let mut stmt = conn.prepare(
        "SELECT id, collection_uid, name, slug, default_visibility_bits, created_at, requires_auth \
         FROM collections ORDER BY created_at ASC",
    )?;
    stmt.query_map([], |row| {
        Ok(CollectionRecord {
            id: row.get(0)?,
            collection_uid: row.get(1)?,
            name: row.get(2)?,
            slug: row.get(3)?,
            default_visibility_bits: row.get::<_, i64>(4)? as u32,
            created_at: row.get(5)?,
            requires_auth: row.get::<_, i64>(6)? != 0,
        })
    })?
    .collect::<Result<_, _>>()
    .map_err(Into::into)
}

/// Returns a collection by its uid, or None if not found.
pub fn get_collection_by_uid(conn: &Connection, uid: &str) -> Result<Option<CollectionRecord>> {
    conn.query_row(
        "SELECT id, collection_uid, name, slug, default_visibility_bits, created_at, requires_auth \
         FROM collections WHERE collection_uid = ?1",
        [uid],
        |row| {
            Ok(CollectionRecord {
                id: row.get(0)?,
                collection_uid: row.get(1)?,
                name: row.get(2)?,
                slug: row.get(3)?,
                default_visibility_bits: row.get::<_, i64>(4)? as u32,
                created_at: row.get(5)?,
                requires_auth: row.get::<_, i64>(6)? != 0,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

/// Returns a collection by its slug, or None if not found.
pub fn get_collection_by_slug(conn: &Connection, slug: &str) -> Result<Option<CollectionRecord>> {
    conn.query_row(
        "SELECT id, collection_uid, name, slug, default_visibility_bits, created_at, requires_auth \
         FROM collections WHERE slug = ?1",
        [slug],
        |row| {
            Ok(CollectionRecord {
                id: row.get(0)?,
                collection_uid: row.get(1)?,
                name: row.get(2)?,
                slug: row.get(3)?,
                default_visibility_bits: row.get::<_, i64>(4)? as u32,
                created_at: row.get(5)?,
                requires_auth: row.get::<_, i64>(6)? != 0,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

/// Adds an entry to a collection with given visibility_bits. Idempotent (INSERT OR IGNORE).
pub fn add_entry_to_collection(
    conn: &Connection,
    collection_id: i64,
    entry_id: i64,
    visibility_bits: u32,
) -> Result<()> {
    let now = now_timestamp();
    conn.execute(
        "INSERT OR IGNORE INTO collection_entries (collection_id, entry_id, visibility_bits, added_at) \
         VALUES (?1, ?2, ?3, ?4)",
        params![collection_id, entry_id, visibility_bits as i64, now],
    )?;
    Ok(())
}

/// Updates the visibility_bits of an entry in a collection. Returns true if updated.
pub fn update_collection_entry_visibility(
    conn: &Connection,
    collection_id: i64,
    entry_id: i64,
    visibility_bits: u32,
) -> Result<bool> {
    let n = conn.execute(
        "UPDATE collection_entries SET visibility_bits = ?1 \
         WHERE collection_id = ?2 AND entry_id = ?3",
        params![visibility_bits as i64, collection_id, entry_id],
    )?;
    Ok(n > 0)
}

/// Removes an entry from a collection. Returns true if removed.
pub fn remove_entry_from_collection(
    conn: &Connection,
    collection_id: i64,
    entry_id: i64,
) -> Result<bool> {
    let n = conn.execute(
        "DELETE FROM collection_entries WHERE collection_id = ?1 AND entry_id = ?2",
        params![collection_id, entry_id],
    )?;
    Ok(n > 0)
}

/// Returns (collection_id, collection_uid, name, visibility_bits) for all collections containing an entry.
pub fn get_entry_collection_memberships(
    conn: &Connection,
    entry_id: i64,
) -> Result<Vec<(i64, String, String, u32)>> {
    let mut stmt = conn.prepare(
        "SELECT ce.collection_id, c.collection_uid, c.name, ce.visibility_bits \
         FROM collection_entries ce \
         JOIN collections c ON c.id = ce.collection_id \
         WHERE ce.entry_id = ?1",
    )?;
    stmt.query_map([entry_id], |row| {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get::<_, i64>(3)? as u32,
        ))
    })?
    .collect::<Result<_, _>>()
    .map_err(Into::into)
}

/// Returns true if this entry (or its direct parent, for child entries) is in at least one
/// collection with `requires_auth = false` AND `collection_entries.visibility_bits & ROLE_GUEST (1) != 0`.
///
/// Child entries are not directly assigned to collections; they inherit visibility from their
/// parent's collection membership, matching the logic in `list_child_entries`.
pub fn is_entry_publicly_accessible(conn: &Connection, entry_uid: &str) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM archived_entries e \
         WHERE e.entry_uid = ?1 \
           AND (\
             EXISTS (\
               SELECT 1 FROM collection_entries ce \
               JOIN collections c ON c.id = ce.collection_id \
               WHERE ce.entry_id = e.id \
                 AND c.requires_auth = 0 \
                 AND (ce.visibility_bits & 1) != 0\
             ) \
             OR (e.parent_entry_id IS NOT NULL AND EXISTS (\
               SELECT 1 FROM collection_entries ce_p \
               JOIN collections c ON c.id = ce_p.collection_id \
               WHERE ce_p.entry_id = e.parent_entry_id \
                 AND c.requires_auth = 0 \
                 AND (ce_p.visibility_bits & 1) != 0\
             ))\
           )",
        [entry_uid],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// SQL predicate: the archived entry aliased `entry_alias` is visible to a logged-in caller
/// whose role bits are bound to the parameter `bits_param` (e.g. `"?2"`).
///
/// This is the rule `archive::list_entries_for_collection` and `archive::list_child_entries`
/// apply: ADMIN/OWNER (bits 12) see every entry, everyone else needs a `collection_entries`
/// row — for the entry itself or, for a child entry, for its parent — whose `visibility_bits`
/// overlap theirs. `requires_auth` is not consulted: it only gates guests.
pub(crate) fn entry_visible_to_caller_sql(entry_alias: &str, bits_param: &str) -> String {
    format!(
        "(CAST({bits} AS INTEGER) & 12 != 0 \
          OR EXISTS (SELECT 1 FROM collection_entries vce \
                     WHERE vce.entry_id = {e}.id \
                       AND vce.visibility_bits & CAST({bits} AS INTEGER) != 0) \
          OR EXISTS (SELECT 1 FROM collection_entries vcp \
                     WHERE vcp.entry_id = {e}.parent_entry_id \
                       AND vcp.visibility_bits & CAST({bits} AS INTEGER) != 0))",
        e = entry_alias,
        bits = bits_param,
    )
}

/// True when a logged-in caller with `caller_bits` may read the entry `entry_uid`. Use this
/// to gate every by-uid entry endpoint so an entry hidden from a role in the lists cannot be
/// fetched directly either. False for an unknown entry. Guests are gated separately by
/// [`is_entry_publicly_accessible`].
pub fn caller_can_access_entry(
    conn: &Connection,
    entry_uid: &str,
    caller_bits: u32,
) -> Result<bool> {
    let sql = format!(
        "SELECT EXISTS (SELECT 1 FROM archived_entries e WHERE e.entry_uid = ?1 AND {})",
        entry_visible_to_caller_sql("e", "?2")
    );
    Ok(
        conn.query_row(&sql, params![entry_uid, caller_bits as i64], |row| {
            row.get(0)
        })?,
    )
}

/// Whether an entry is the view-token scope or belongs directly to that scope.
pub fn entry_in_scope(conn: &Connection, entry_uid: &str, scope_entry_uid: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM archived_entries e \
         JOIN archived_entries scope ON scope.entry_uid = ?2 \
         WHERE e.entry_uid = ?1 \
         AND (e.id = scope.id OR e.parent_entry_id = scope.id OR e.root_entry_id = scope.id))",
        params![entry_uid, scope_entry_uid],
        |row| row.get(0),
    )?)
}

/// Whether a blob is referenced by an artifact of the view-token scope or a child.
pub fn blob_in_entry_scope(conn: &Connection, sha256: &str, scope_entry_uid: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM blobs b \
         JOIN entry_artifacts a ON a.blob_id = b.id \
         JOIN archived_entries e ON e.id = a.entry_id \
         JOIN archived_entries scope ON scope.entry_uid = ?2 \
         WHERE b.sha256 = ?1 \
         AND (e.id = scope.id OR e.parent_entry_id = scope.id OR e.root_entry_id = scope.id))",
        params![sha256, scope_entry_uid],
        |row| row.get(0),
    )?)
}

/// Anonymous view tokens may only read blobs belonging to a publicly readable
/// entry inside their scope; guest visibility bits alone do not waive login.
pub fn blob_in_public_entry_scope(
    conn: &Connection,
    sha256: &str,
    scope_entry_uid: &str,
) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM blobs b \
         JOIN entry_artifacts a ON a.blob_id = b.id \
         JOIN archived_entries e ON e.id = a.entry_id \
         JOIN archived_entries scope ON scope.entry_uid = ?2 \
         WHERE b.sha256 = ?1 \
         AND (e.id = scope.id OR e.parent_entry_id = scope.id OR e.root_entry_id = scope.id) \
         AND EXISTS (SELECT 1 FROM collection_entries ce \
                     JOIN collections c ON c.id = ce.collection_id \
                     WHERE (ce.entry_id = e.id OR ce.entry_id = e.parent_entry_id) \
                     AND c.requires_auth = 0 AND ce.visibility_bits & 1 != 0))",
        params![sha256, scope_entry_uid],
        |row| row.get(0),
    )?)
}

/// True when a logged-in caller with `caller_bits` may read the blob `sha256`: ADMIN/OWNER can
/// read any blob; everyone else needs at least one entry referencing the blob that they can
/// see (blobs are content-addressed, so one blob can back several entries). A blob no entry
/// references is admin-only. False for an unknown blob.
pub fn caller_can_access_blob(conn: &Connection, sha256: &str, caller_bits: u32) -> Result<bool> {
    let sql = format!(
        "SELECT EXISTS (SELECT 1 FROM blobs b WHERE b.sha256 = ?1 AND (\
             CAST(?2 AS INTEGER) & 12 != 0 \
             OR EXISTS (SELECT 1 FROM entry_artifacts a \
                        JOIN archived_entries e ON e.id = a.entry_id \
                        WHERE a.blob_id = b.id AND {})))",
        entry_visible_to_caller_sql("e", "?2")
    );
    Ok(conn.query_row(&sql, params![sha256, caller_bits as i64], |row| row.get(0))?)
}

/// Renames a collection and/or updates its default_visibility_bits.
/// Returns true if updated, false if not found.
/// Refuses to rename the '_default_' collection but allows changing its
/// default_visibility_bits so users can control the visibility of new captures.
pub fn update_collection(
    conn: &Connection,
    collection_uid: &str,
    new_name: Option<&str>,
    new_visibility_bits: Option<u32>,
    requires_auth: Option<bool>,
) -> Result<bool> {
    let coll = get_collection_by_uid(conn, collection_uid)?;
    let Some(coll) = coll else { return Ok(false) };
    if coll.slug == "_default_" && new_name.is_some() {
        anyhow::bail!("cannot rename the default collection");
    }
    let name = new_name.unwrap_or(&coll.name);
    let vbits = new_visibility_bits.unwrap_or(coll.default_visibility_bits);
    let auth = requires_auth.unwrap_or(coll.requires_auth);
    conn.execute(
        "UPDATE collections SET name = ?1, default_visibility_bits = ?2, requires_auth = ?3 WHERE id = ?4",
        params![name, vbits as i64, auth as i64, coll.id],
    )?;
    Ok(true)
}

/// Returns the entry_uid of every entry that is a member of the collection.
pub fn collection_entry_uids(conn: &Connection, collection_id: i64) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT e.entry_uid FROM collection_entries ce \
         JOIN archived_entries e ON e.id = ce.entry_id \
         WHERE ce.collection_id = ?1 \
         ORDER BY e.id",
    )?;
    let uids = stmt
        .query_map([collection_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(uids)
}

/// Deletes a collection and cascades to collection_entries.
/// Returns true if deleted, false if not found.
/// Refuses to delete the '_default_' collection.
pub fn delete_collection(conn: &Connection, collection_uid: &str) -> Result<bool> {
    let coll = get_collection_by_uid(conn, collection_uid)?;
    let Some(coll) = coll else { return Ok(false) };
    if coll.slug == "_default_" {
        anyhow::bail!("cannot delete the default collection");
    }
    conn.execute("DELETE FROM collections WHERE id = ?1", [coll.id])?;
    Ok(true)
}

fn run_id_for_item(conn: &Connection, item_id: i64) -> Result<i64> {
    let run_id = conn.query_row(
        "SELECT run_id FROM archive_run_items WHERE id = ?1",
        [item_id],
        |row| row.get(0),
    )?;
    Ok(run_id)
}

fn public_id(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::new_v4().simple())
}

pub fn now_timestamp() -> String {
    Utc::now().to_rfc3339()
}

fn identity_key(
    source_kind: &str,
    entity_kind: &str,
    external_id: Option<&str>,
    canonical_url: Option<&str>,
    normalized_locator: &str,
) -> String {
    let stable_locator = external_id.or(canonical_url).unwrap_or(normalized_locator);
    format!("{source_kind}:{entity_kind}:{stable_locator}")
}

pub(crate) fn validate_visibility(visibility: &str) -> Result<()> {
    match visibility {
        "private" | "unlisted" | "public" => Ok(()),
        _ => bail!("invalid archived entry visibility: {visibility}"),
    }
}

fn normalized_tag_segments(full_path: &str) -> Result<Vec<&str>> {
    let segments = full_path
        .trim()
        .trim_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();

    if segments.is_empty() {
        bail!("tag path must contain at least one segment");
    }

    Ok(segments)
}

fn humanize_slug(slug: &str) -> String {
    slug.split('-')
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Converts a raw input string into a valid tag slug:
/// spaces → hyphens, strip non-(alphanumeric|hyphen), collapse runs, trim edge hyphens.
/// Returns an error if the result is empty.
fn slugify_segment(input: &str) -> Result<String> {
    let hyphenated: String = input
        .trim()
        .chars()
        .map(|c| if c == ' ' { '-' } else { c })
        .collect();
    let filtered: String = hyphenated
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-')
        .collect();
    let mut slug = String::new();
    let mut prev_hyphen = false;
    for c in filtered.chars() {
        if c == '-' {
            if !prev_hyphen {
                slug.push(c);
            }
            prev_hyphen = true;
        } else {
            slug.push(c);
            prev_hyphen = false;
        }
    }
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        bail!("segment slugifies to empty string");
    }
    Ok(slug)
}

/// A minimal view of an archived entry needed for re-archiving.
pub struct EntryForRearchive {
    pub id: i64,
    pub entity_kind: String,
    pub source_metadata_json: String,
}

/// Looks up an entry by its public UID for re-archive purposes.
pub fn get_entry_for_rearchive(
    conn: &Connection,
    entry_uid: &str,
) -> Result<Option<EntryForRearchive>> {
    conn.query_row(
        "SELECT id, entity_kind, source_metadata_json \
         FROM archived_entries WHERE entry_uid = ?1",
        [entry_uid],
        |row| {
            Ok(EntryForRearchive {
                id: row.get(0)?,
                entity_kind: row.get(1)?,
                source_metadata_json: row.get(2)?,
            })
        },
    )
    .optional()
    .map_err(anyhow::Error::from)
}

/// Deletes all `entry_artifacts` rows for the given entry.
/// Call within a transaction for atomicity with re-insertion.
pub fn delete_entry_artifacts(conn: &Connection, entry_id: i64) -> Result<usize> {
    Ok(conn.execute(
        "DELETE FROM entry_artifacts WHERE entry_id = ?1",
        [entry_id],
    )?)
}

/// Replaces `source_metadata_json` on an existing archived entry.
pub fn update_entry_source_metadata(
    conn: &Connection,
    entry_id: i64,
    source_metadata_json: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE archived_entries SET source_metadata_json = ?1 WHERE id = ?2",
        params![source_metadata_json, entry_id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive;
    use std::{
        env, fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        conn
    }

    fn unique_db_path(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        env::temp_dir().join(format!("{prefix}-{nanos}-{}.sqlite", std::process::id()))
    }

    fn create_entry_fixture(
        conn: &Connection,
        visibility: &str,
        parent_entry_id: Option<i64>,
        root_entry_id: Option<i64>,
    ) -> ArchivedEntry {
        let user_id = ensure_default_user(conn).unwrap();
        let run = create_archive_run(conn, user_id, 1).unwrap();
        let source_id = upsert_source_identity(
            conn,
            "youtube",
            "video",
            Some("video-1"),
            Some("https://youtube.com/watch?v=video-1"),
            "https://youtube.com/watch?v=video-1",
        )
        .unwrap();

        create_archived_entry(
            conn,
            &NewEntry {
                source_identity_id: source_id,
                archive_run_id: run.id,
                parent_entry_id,
                root_entry_id,
                created_by_user_id: user_id,
                owned_by_user_id: user_id,
                source_kind: "youtube".to_string(),
                entity_kind: "video".to_string(),
                title: None,
                visibility: visibility.to_string(),
                representation_kind: "video".to_string(),
                source_metadata_json: "{}".to_string(),
                display_metadata_json: None,
            },
        )
        .unwrap()
    }

    #[test]
    fn storage_backfill_runs_once_and_keeps_archive_identity_stable() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE blobs(id INTEGER PRIMARY KEY,sha256 TEXT NOT NULL UNIQUE,
            byte_size INTEGER NOT NULL,mime_type TEXT,extension TEXT,raw_relpath TEXT NOT NULL,created_at TEXT NOT NULL);
            INSERT INTO blobs VALUES(1,'old',5,NULL,NULL,'raw/o/l/old','2000-01-01');").unwrap();
        initialize_schema(&conn).unwrap();
        let uid = archive_uid(&conn).unwrap();
        assert_eq!(Uuid::parse_str(&uid).unwrap().get_version_num(), 4);
        let location:(String,i64,String)=conn.query_row("SELECT object_key,stored_size,last_ingested_at FROM blob_locations JOIN blobs ON blobs.id=blob_id WHERE blob_id=1",[],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))).unwrap();
        assert_eq!(location, ("raw/o/l/old".into(), 5, "2000-01-01".into()));
        conn.execute("DELETE FROM blob_locations", []).unwrap();
        initialize_schema(&conn).unwrap();
        assert_eq!(archive_uid(&conn).unwrap(), uid);
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM blob_locations", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0,
            "opening must never resurrect evicted local locations"
        );
    }

    #[test]
    fn storage_secrets_replace_and_delete_without_affecting_other_keys() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_auth_schema(&conn).unwrap();
        assert!(!storage_secret_is_set(&conn, "a").unwrap());
        set_storage_secret(&conn, "a", "first", Some(42)).unwrap();
        set_storage_secret(&conn, "b", "other", None).unwrap();
        set_storage_secret(&conn, "a", "replacement", Some(43)).unwrap();
        assert!(storage_secret_is_set(&conn, "a").unwrap());
        assert_eq!(
            get_storage_secret(&conn, "a").unwrap().as_deref(),
            Some("replacement")
        );
        assert_eq!(
            conn.query_row(
                "SELECT updated_by FROM storage_secrets WHERE secret_id='a'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            43
        );
        delete_storage_secret(&conn, "a").unwrap();
        assert!(!storage_secret_is_set(&conn, "a").unwrap());
        assert_eq!(get_storage_secret(&conn, "a").unwrap(), None);
        assert_eq!(
            get_storage_secret(&conn, "b").unwrap().as_deref(),
            Some("other")
        );
    }

    #[test]
    fn replace_entry_title_if_unchanged_is_compare_and_set() {
        let conn = conn();
        let entry = create_entry_fixture(&conn, "private", None, None);
        update_entry_title(&conn, &entry.entry_uid, Some("a")).unwrap();
        let title = |conn: &Connection| -> String {
            conn.query_row(
                "SELECT title FROM archived_entries WHERE id = ?1",
                [entry.id],
                |row| row.get(0),
            )
            .unwrap()
        };

        assert!(!replace_entry_title_if_unchanged(&conn, entry.id, "b", "c").unwrap());
        assert_eq!(title(&conn), "a");
        assert!(replace_entry_title_if_unchanged(&conn, entry.id, "a", "c").unwrap());
        assert_eq!(title(&conn), "c");
    }

    #[test]
    fn schema_defaults_public_settings_to_private() {
        let conn = conn();
        let defaults: (i64, i64, i64) = conn
            .query_row(
                "SELECT public_index_enabled, public_entry_content_enabled, public_archive_submission_enabled
                 FROM instance_settings WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();

        assert_eq!(defaults, (0, 0, 0));
    }

    #[test]
    fn file_database_uses_wal_journal_mode() {
        let path = unique_db_path("archivr-wal-test");
        let conn = Connection::open(&path).unwrap();
        initialize_schema(&conn).unwrap();

        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();

        assert_eq!(journal_mode, "wal");

        drop(conn);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("sqlite-wal"));
        let _ = fs::remove_file(path.with_extension("sqlite-shm"));
    }

    #[test]
    fn root_entry_sets_root_id_after_insert() {
        let conn = conn();
        let entry = create_entry_fixture(&conn, "private", None, None);
        let root_entry_id: i64 = conn
            .query_row(
                "SELECT root_entry_id FROM archived_entries WHERE id = ?1",
                [entry.id],
                |row| row.get(0),
            )
            .unwrap();

        assert_eq!(root_entry_id, entry.id);
    }

    #[test]
    fn rearchiving_reuses_source_identity_and_blob_but_creates_entries() {
        let conn = conn();
        let user_id = ensure_default_user(&conn).unwrap();
        let blob = BlobRecord {
            sha256: "abc123".to_string(),
            byte_size: 123,
            mime_type: Some("video/mp4".to_string()),
            extension: Some("mp4".to_string()),
            raw_relpath: "raw/a/b/abc123.mp4".to_string(),
        };
        let blob_id = upsert_blob(&conn, &blob).unwrap();
        let duplicate_blob_id = upsert_blob(&conn, &blob).unwrap();
        assert_eq!(blob_id, duplicate_blob_id);

        let first_source_id = upsert_source_identity(
            &conn,
            "youtube",
            "video",
            Some("video-1"),
            Some("https://youtube.com/watch?v=video-1"),
            "https://youtube.com/watch?v=video-1",
        )
        .unwrap();
        let second_source_id = upsert_source_identity(
            &conn,
            "youtube",
            "video",
            Some("video-1"),
            Some("https://youtube.com/watch?v=video-1"),
            "https://youtube.com/watch?v=video-1",
        )
        .unwrap();
        assert_eq!(first_source_id, second_source_id);

        for _ in 0..2 {
            let run = create_archive_run(&conn, user_id, 1).unwrap();
            let entry = create_archived_entry(
                &conn,
                &NewEntry {
                    source_identity_id: first_source_id,
                    archive_run_id: run.id,
                    parent_entry_id: None,
                    root_entry_id: None,
                    created_by_user_id: user_id,
                    owned_by_user_id: user_id,
                    source_kind: "youtube".to_string(),
                    entity_kind: "video".to_string(),
                    title: None,
                    visibility: "private".to_string(),
                    representation_kind: "video".to_string(),
                    source_metadata_json: "{}".to_string(),
                    display_metadata_json: None,
                },
            )
            .unwrap();
            add_entry_artifact(
                &conn,
                &NewArtifact {
                    entry_id: entry.id,
                    artifact_role: "primary_media".to_string(),
                    storage_area: "raw".to_string(),
                    relpath: blob.raw_relpath.clone(),
                    blob_id: Some(blob_id),
                    logical_path: None,
                    metadata_json: None,
                },
            )
            .unwrap();
        }

        let entry_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM archived_entries", [], |row| {
                row.get(0)
            })
            .unwrap();
        let source_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM source_identities", [], |row| {
                row.get(0)
            })
            .unwrap();
        let blob_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM blobs", [], |row| row.get(0))
            .unwrap();

        assert_eq!(entry_count, 2);
        assert_eq!(source_count, 1);
        assert_eq!(blob_count, 1);
    }

    #[test]
    fn source_identity_key_prefers_external_id_over_shared_canonical_url() {
        let conn = conn();
        let first_source_id = upsert_source_identity(
            &conn,
            "x",
            "tweet",
            Some("tweet-1"),
            Some("https://x.com/some-profile"),
            "https://x.com/some-profile/status/tweet-1",
        )
        .unwrap();
        let second_source_id = upsert_source_identity(
            &conn,
            "x",
            "tweet",
            Some("tweet-2"),
            Some("https://x.com/some-profile"),
            "https://x.com/some-profile/status/tweet-2",
        )
        .unwrap();

        assert_ne!(first_source_id, second_source_id);
    }

    #[test]
    fn run_items_refresh_progress_counters() {
        let conn = conn();
        let user_id = ensure_default_user(&conn).unwrap();
        let run = create_archive_run(&conn, user_id, 2).unwrap();
        let source_id =
            upsert_source_identity(&conn, "local", "file", None, None, "file:///a").unwrap();
        let entry = create_archived_entry(
            &conn,
            &NewEntry {
                source_identity_id: source_id,
                archive_run_id: run.id,
                parent_entry_id: None,
                root_entry_id: None,
                created_by_user_id: user_id,
                owned_by_user_id: user_id,
                source_kind: "local".to_string(),
                entity_kind: "file".to_string(),
                title: None,
                visibility: "private".to_string(),
                representation_kind: "file".to_string(),
                source_metadata_json: "{}".to_string(),
                display_metadata_json: None,
            },
        )
        .unwrap();
        let first =
            create_archive_run_item(&conn, run.id, None, 0, "file:///a", None, "local", "file")
                .unwrap();
        let second =
            create_archive_run_item(&conn, run.id, None, 1, "file:///b", None, "local", "file")
                .unwrap();

        complete_archive_run_item(&conn, first.id, entry.id).unwrap();
        fail_archive_run_item(&conn, second.id, "copy failed").unwrap();
        finish_archive_run(&conn, run.id).unwrap();

        let counters: (i64, i64, i64, String) = conn
            .query_row(
                "SELECT discovered_count, completed_count, failed_count, status
                 FROM archive_runs WHERE id = ?1",
                [run.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();

        assert_eq!(counters, (2, 1, 1, "failed".to_string()));
    }

    #[test]
    fn main_archive_query_only_counts_roots() {
        let conn = conn();
        let parent = create_entry_fixture(&conn, "private", None, None);
        let _child = create_entry_fixture(&conn, "private", Some(parent.id), Some(parent.id));

        assert_eq!(main_archive_entry_count(&conn).unwrap(), 1);
    }

    #[test]
    fn public_entries_require_instance_flags_and_public_visibility() {
        let conn = conn();
        let _public = create_entry_fixture(&conn, "public", None, None);
        let _private = create_entry_fixture(&conn, "private", None, None);

        assert_eq!(public_index_entry_count(&conn).unwrap(), 0);

        set_public_settings(&conn, true, false, false).unwrap();
        assert_eq!(public_index_entry_count(&conn).unwrap(), 0);

        set_public_settings(&conn, true, true, false).unwrap();
        assert_eq!(public_index_entry_count(&conn).unwrap(), 1);
    }

    #[test]
    fn collection_entry_uids_lists_members_only() {
        let conn = conn();
        let a = create_entry_fixture(&conn, "private", None, None);
        let b = create_entry_fixture(&conn, "private", None, None);
        let outside = create_entry_fixture(&conn, "private", None, None);
        let coll = create_collection(&conn, "Mine", "mine", 2, false).unwrap();
        add_entry_to_collection(&conn, coll.id, a.id, 2).unwrap();
        add_entry_to_collection(&conn, coll.id, b.id, 4).unwrap();

        let mut uids = collection_entry_uids(&conn, coll.id).unwrap();
        uids.sort();
        let mut expected = vec![a.entry_uid.clone(), b.entry_uid.clone()];
        expected.sort();
        assert_eq!(uids, expected);
        assert!(!uids.contains(&outside.entry_uid));

        let empty = create_collection(&conn, "Empty", "empty", 2, false).unwrap();
        assert!(collection_entry_uids(&conn, empty.id).unwrap().is_empty());
    }

    #[test]
    fn default_collection_allows_visibility_change_but_not_rename() {
        let conn = conn();
        let coll_uid = {
            let id = ensure_default_collection(&conn).unwrap();
            conn.query_row(
                "SELECT collection_uid FROM collections WHERE id = ?1",
                [id],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
        };

        // Changing default_visibility_bits on _default_ must succeed.
        let updated = update_collection(&conn, &coll_uid, None, Some(3), None).unwrap();
        assert!(updated, "visibility change on _default_ should succeed");
        let bits: u32 = conn
            .query_row(
                "SELECT default_visibility_bits FROM collections WHERE collection_uid = ?1",
                [&coll_uid],
                |row| row.get::<_, i64>(0).map(|v| v as u32),
            )
            .unwrap();
        assert_eq!(bits, 3, "default_visibility_bits should be updated to 3");

        // Renaming _default_ must still be rejected.
        let err = update_collection(&conn, &coll_uid, Some("My Archive"), None, None);
        assert!(err.is_err(), "renaming _default_ must be rejected");
        assert!(
            err.unwrap_err().to_string().contains("cannot rename"),
            "error must mention rename"
        );
    }

    #[test]
    fn default_collection_visibility_governs_enrollment_not_entry_visibility() {
        // Regression: capture hardcodes entry.visibility = "private", but
        // collection_entries.visibility_bits must come from the collection's
        // default_visibility_bits so that non-admin users can see new entries.
        let conn = conn();

        // Confirm the default collection starts with default_visibility_bits = 2
        // (USER-only / "unlisted").
        let default_id = ensure_default_collection(&conn).unwrap();
        let default_bits: u32 = conn
            .query_row(
                "SELECT default_visibility_bits FROM collections WHERE id = ?1",
                [default_id],
                |row| row.get::<_, i64>(0).map(|v| v as u32),
            )
            .unwrap();
        assert_eq!(
            default_bits, 2,
            "default collection should start USER-visible"
        );

        // Create an entry with visibility = "private" (what capture always passes).
        let entry = create_entry_fixture(&conn, "private", None, None);

        // The archived_entries row must keep the caller's value ("private").
        let stored_vis: String = conn
            .query_row(
                "SELECT visibility FROM archived_entries WHERE id = ?1",
                [entry.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored_vis, "private");

        // But the collection_entries enrollment must use default_visibility_bits (2),
        // not visibility_to_bits("private") (0) — otherwise the entry is invisible.
        let enrolled_bits: u32 = conn
            .query_row(
                "SELECT visibility_bits FROM collection_entries WHERE entry_id = ?1",
                [entry.id],
                |row| row.get::<_, i64>(0).map(|v| v as u32),
            )
            .unwrap();
        assert_eq!(
            enrolled_bits, 2,
            "collection_entries.visibility_bits must come from the collection default, not entry.visibility"
        );

        // A USER caller (role_bits = 2) must now see the entry.
        let visible = archive::list_root_entries(&conn, 2).unwrap();
        assert_eq!(visible.len(), 1, "USER should see the entry after fix");

        // An explicit public entry must still enroll at bits = 3 when the
        // collection default is changed to public.
        conn.execute(
            "UPDATE collections SET default_visibility_bits = 3 WHERE id = ?1",
            [default_id],
        )
        .unwrap();
        let public_entry = create_entry_fixture(&conn, "public", None, None);
        let public_bits: u32 = conn
            .query_row(
                "SELECT visibility_bits FROM collection_entries WHERE entry_id = ?1",
                [public_entry.id],
                |row| row.get::<_, i64>(0).map(|v| v as u32),
            )
            .unwrap();
        assert_eq!(
            public_bits, 3,
            "collection default=public should produce bits=3"
        );

        // Child entries must NOT use the collection default — they keep
        // visibility_to_bits(entry.visibility) so parent-child visibility
        // inheritance is not broken (list_child_entries_inherits_parent_visibility).
        let child = create_entry_fixture(&conn, "private", Some(entry.id), Some(entry.id));
        let child_bits: u32 = conn
            .query_row(
                "SELECT visibility_bits FROM collection_entries WHERE entry_id = ?1",
                [child.id],
                |row| row.get::<_, i64>(0).map(|v| v as u32),
            )
            .unwrap();
        assert_eq!(
            child_bits, 0,
            "child entries must use visibility_to_bits, not collection default"
        );
    }

    #[test]
    fn hierarchical_tag_assignments_are_discoverable_through_ancestors() {
        let conn = conn();
        let entry = create_entry_fixture(&conn, "private", None, None);
        let tag_id = create_tag_path(&conn, "/sciences/computer-science/compilers").unwrap();
        assign_entry_to_tag(&conn, entry.id, tag_id).unwrap();

        assert_eq!(
            entry_count_for_tag_path(&conn, "/sciences/computer-science/compilers").unwrap(),
            1
        );
        assert_eq!(
            entry_count_for_tag_path(&conn, "/sciences/computer-science").unwrap(),
            1
        );
        assert_eq!(entry_count_for_tag_path(&conn, "/sciences").unwrap(), 1);
    }

    #[test]
    fn get_blob_by_sha256_round_trips() {
        let conn = conn();
        let blob = BlobRecord {
            sha256: "deadbeef01234567".repeat(4), // 64-char hex string
            byte_size: 1234,
            mime_type: Some("font/woff2".to_string()),
            extension: Some("woff2".to_string()),
            raw_relpath: "raw/d/e/deadbeef.woff2".to_string(),
        };
        upsert_blob(&conn, &blob).unwrap();

        let found = get_blob_by_sha256(&conn, &blob.sha256).unwrap();
        assert!(found.is_some(), "should find the blob we just upserted");
        let found = found.unwrap();
        assert_eq!(found.sha256, blob.sha256);
        assert_eq!(found.byte_size, 1234);
        assert_eq!(found.mime_type, Some("font/woff2".to_string()));
        assert_eq!(found.raw_relpath, blob.raw_relpath);
    }

    #[test]
    fn get_blob_by_sha256_returns_none_for_unknown() {
        let conn = conn();
        let result = get_blob_by_sha256(
            &conn,
            "0000000000000000000000000000000000000000000000000000000000000000",
        )
        .unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn auth_schema_seeds_builtin_roles() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_auth_schema(&conn).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM roles WHERE is_builtin = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count, 4);
        let owner_bits: i64 = conn
            .query_row(
                "SELECT bit_position FROM roles WHERE slug = 'owner'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(owner_bits, 3);
    }

    #[test]
    fn concurrent_legacy_opens_share_one_archive_identity() {
        let dir = tempfile::tempdir().unwrap();
        // An existing pre-versioning database starts in DELETE journal mode.
        Connection::open(database_path(dir.path())).unwrap();
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        let conn = open_or_initialize(dir.path()).unwrap();
                        archive_uid(&conn).unwrap()
                    })
                })
                .collect();
            let uids: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            assert!(uids.iter().all(|uid| uid == &uids[0]));
        });
    }

    #[test]
    fn current_databases_open_while_another_connection_is_writing() {
        let dir = tempfile::tempdir().unwrap();
        let archive = open_or_initialize(dir.path()).unwrap();
        archive.execute_batch("BEGIN IMMEDIATE").unwrap();
        let reader = open_or_initialize(dir.path()).unwrap();
        assert_eq!(
            archive_uid(&reader).unwrap(),
            archive_uid(&archive).unwrap()
        );
        archive.execute_batch("ROLLBACK").unwrap();

        let auth_path = dir.path().join("auth.sqlite");
        let auth = open_auth_db(&auth_path).unwrap();
        auth.execute_batch("BEGIN IMMEDIATE").unwrap();
        let reader = open_auth_db(&auth_path).unwrap();
        assert!(!ensure_owner_exists(&reader).unwrap());
        assert!(
            reader
                .pragma_query_value(None, "foreign_keys", |r| r.get::<_, bool>(0))
                .unwrap()
        );
        auth.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn failed_schema_migration_rolls_back_and_can_be_retried() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE archived_entries(id INTEGER PRIMARY KEY);")
            .unwrap();
        assert!(initialize_schema(&c).is_err());
        assert_eq!(
            c.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        // Tables preceding the failure must not survive the failed upgrade.
        let users_exist: bool = c
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='users')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!users_exist);
        c.execute_batch("DROP TABLE archived_entries;").unwrap();
        initialize_schema(&c).unwrap();
        ensure_default_user(&c).unwrap();
    }

    #[test]
    fn auth_schema_is_idempotent() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_auth_schema(&conn).unwrap();
        initialize_auth_schema(&conn).unwrap();
    }

    fn make_auth_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        initialize_auth_schema(&conn).unwrap();
        conn
    }

    #[test]
    fn ensure_owner_exists_returns_false_when_no_owner() {
        let conn = make_auth_conn();
        assert!(!ensure_owner_exists(&conn).unwrap());
    }

    #[test]
    fn create_owner_then_ensure_returns_true() {
        let conn = make_auth_conn();
        create_owner(&conn, "alice", "hashed_pw").unwrap();
        assert!(ensure_owner_exists(&conn).unwrap());
    }

    #[test]
    fn create_owner_assigns_cumulative_roles() {
        let conn = make_auth_conn();
        let user_id = create_owner(&conn, "alice", "hashed_pw").unwrap();
        let bits = compute_role_bits(&conn, user_id).unwrap();
        assert_eq!(bits, 15u32);
    }

    #[test]
    fn get_user_by_username_returns_none_for_unknown() {
        let conn = make_auth_conn();
        assert!(get_user_by_username(&conn, "nobody").unwrap().is_none());
    }

    #[test]
    fn create_and_get_session() {
        let conn = make_auth_conn();
        let user_id = create_owner(&conn, "alice", "pw").unwrap();
        let uid = create_session(&conn, user_id, 15, None).unwrap();
        let sess = get_session(&conn, &uid).unwrap().unwrap();
        assert_eq!(sess.user_id, user_id);
        assert_eq!(sess.role_bits, 15);
    }

    #[test]
    fn get_session_returns_none_for_unknown() {
        let conn = make_auth_conn();
        assert!(get_session(&conn, "nonexistent").unwrap().is_none());
    }

    #[test]
    fn delete_session_removes_it() {
        let conn = make_auth_conn();
        let user_id = create_owner(&conn, "alice", "pw").unwrap();
        let uid = create_session(&conn, user_id, 15, None).unwrap();
        delete_session(&conn, &uid).unwrap();
        assert!(get_session(&conn, &uid).unwrap().is_none());
    }

    #[test]
    fn token_hash_round_trips() {
        let conn = make_auth_conn();
        let user_id = create_owner(&conn, "alice", "pw").unwrap();
        let token_uid =
            create_api_token(&conn, user_id, "hash_abc", "My Token", None, "full").unwrap();
        let found = get_user_for_token(&conn, "hash_abc").unwrap();
        assert_eq!(found, Some((user_id, token_uid)));
    }

    #[test]
    fn token_expiry_and_scope_round_trip() {
        let conn = make_auth_conn();
        let user_id = create_owner(&conn, "alice", "pw").unwrap();
        let past = (chrono::Utc::now() - chrono::Duration::days(1)).to_rfc3339();
        let future = (chrono::Utc::now() + chrono::Duration::days(1)).to_rfc3339();
        create_api_token(&conn, user_id, "h_expired", "old", Some(&past), "full").unwrap();
        create_api_token(&conn, user_id, "h_live", "new", Some(&future), "read").unwrap();
        assert!(get_user_for_token(&conn, "h_expired").unwrap().is_none());
        assert!(get_user_for_token(&conn, "h_live").unwrap().is_some());
        let tokens = list_user_tokens(&conn, user_id).unwrap();
        let live = tokens.iter().find(|t| t.name == "new").unwrap();
        assert_eq!(live.scope, "read");
        assert_eq!(live.expires_at.as_deref(), Some(future.as_str()));
        let old = tokens.iter().find(|t| t.name == "old").unwrap();
        assert_eq!(old.scope, "full");
    }

    #[test]
    fn get_user_uid_round_trips_and_misses() {
        let conn = make_auth_conn();
        let user_id = create_owner(&conn, "alice", "pw").unwrap();
        let uid = get_user_uid(&conn, user_id).unwrap().unwrap();
        assert_eq!(get_user_id_by_uid(&conn, &uid).unwrap(), Some(user_id));
        assert!(get_user_uid(&conn, user_id + 1000).unwrap().is_none());
    }

    #[test]
    fn initialize_auth_schema_migrates_scope_for_existing_api_tokens() {
        let c = Connection::open_in_memory().unwrap();
        // Legacy tables: api_tokens without scope (users/roles arrive via the init).
        c.execute_batch(
            "CREATE TABLE api_tokens (
                id           INTEGER PRIMARY KEY,
                token_uid    TEXT NOT NULL UNIQUE,
                user_id      INTEGER NOT NULL,
                token_hash   TEXT NOT NULL UNIQUE,
                name         TEXT NOT NULL,
                created_at   TEXT NOT NULL,
                last_used_at TEXT,
                expires_at   TEXT
            );
            INSERT INTO api_tokens (token_uid, user_id, token_hash, name, created_at)
                VALUES ('tok-legacy', 1, 'h', 'legacy', 't');",
        )
        .unwrap();

        initialize_auth_schema(&c).unwrap();
        initialize_auth_schema(&c).unwrap();

        let has_column: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('api_tokens') WHERE name = 'scope'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_column, 1);
        let scope: String = c
            .query_row(
                "SELECT scope FROM api_tokens WHERE token_uid = 'tok-legacy'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(scope, "full", "legacy tokens keep full access");
    }

    #[test]
    fn get_user_for_token_returns_none_for_unknown() {
        let conn = make_auth_conn();
        assert!(get_user_for_token(&conn, "unknown").unwrap().is_none());
    }

    #[test]
    fn capture_job_create_and_get() {
        let conn = conn();
        let job_uid = create_capture_job(&conn, "personal").unwrap();
        let job = get_capture_job(&conn, &job_uid).unwrap().unwrap();
        assert_eq!(job.status, "pending");
        assert_eq!(job.archive_id, "personal");
        assert!(job.run_uid.is_none());
    }

    #[test]
    fn capture_job_status_transitions() {
        let conn = conn();
        let job_uid = create_capture_job(&conn, "test").unwrap();
        update_capture_job_status(&conn, &job_uid, "running", None, None, None).unwrap();
        update_capture_job_status(&conn, &job_uid, "completed", Some("run_abc"), None, None)
            .unwrap();
        let job = get_capture_job(&conn, &job_uid).unwrap().unwrap();
        assert_eq!(job.status, "completed");
        assert_eq!(job.run_uid.as_deref(), Some("run_abc"));
    }

    #[test]
    fn fail_stalled_jobs_on_restart() {
        let conn = conn();

        // Simulate an in-progress capture_job (run_uid still NULL — common crash case).
        let uid = create_capture_job(&conn, "test").unwrap();
        update_capture_job_status(&conn, &uid, "running", None, None, None).unwrap();

        // Simulate an in-progress archive_run and item with no associated capture_job
        // (covers the case where run_uid was never written back before the crash).
        let user_id = ensure_default_user(&conn).unwrap();
        let run = create_archive_run(&conn, user_id, 1).unwrap();
        create_archive_run_item(
            &conn,
            run.id,
            None,
            0,
            "https://example.com",
            None,
            "web",
            "file",
        )
        .unwrap();

        let n = fail_stalled_capture_jobs(&conn).unwrap();
        assert_eq!(n, 1); // one capture_job updated

        // capture_job is failed
        let job = get_capture_job(&conn, &uid).unwrap().unwrap();
        assert_eq!(job.status, "failed");
        assert!(job.error_text.as_deref().unwrap().contains("interrupted"));

        // archive_run is failed
        let updated_run: String = conn
            .query_row(
                "SELECT status FROM archive_runs WHERE id = ?1",
                [run.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(updated_run, "failed");

        // archive_run_item is failed
        let item_status: String = conn
            .query_row(
                "SELECT status FROM archive_run_items WHERE run_id = ?1",
                [run.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(item_status, "failed");
    }

    #[test]
    fn fail_capture_job_and_run_fails_only_the_linked_unfinished_run() {
        let conn = conn();
        let user_id = ensure_default_user(&conn).unwrap();
        let item = |run_id| {
            create_archive_run_item(&conn, run_id, None, 0, "x:1", None, "x", "tweet").unwrap()
        };
        let run_status = |run_id: i64| -> (String, Option<String>, i64) {
            conn.query_row(
                "SELECT status, error_summary, failed_count FROM archive_runs WHERE id = ?1",
                [run_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
        };

        // A worker that died mid-capture: job running, linked run and item in progress.
        let job = create_capture_job(&conn, "test").unwrap();
        update_capture_job_status(&conn, &job, "running", None, None, None).unwrap();
        let run = create_archive_run(&conn, user_id, 1).unwrap();
        link_capture_job_run(&conn, &job, &run.run_uid).unwrap();
        let stuck = item(run.id);
        // An unrelated capture still in progress must not be touched.
        let other = create_archive_run(&conn, user_id, 1).unwrap();
        let other_item = item(other.id);

        fail_capture_job_and_run(&conn, &job, "worker panicked").unwrap();

        let job_row = get_capture_job(&conn, &job).unwrap().unwrap();
        assert_eq!(job_row.status, "failed");
        assert_eq!(job_row.error_text.as_deref(), Some("worker panicked"));
        assert_eq!(job_row.run_uid.as_deref(), Some(run.run_uid.as_str()));
        assert_eq!(
            run_status(run.id),
            ("failed".to_string(), Some("worker panicked".to_string()), 1)
        );
        let item_status = |id: i64| -> String {
            conn.query_row(
                "SELECT status FROM archive_run_items WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(item_status(stuck.id), "failed");
        assert_eq!(item_status(other_item.id), "in_progress");
        assert_eq!(run_status(other.id).0, "in_progress");

        // A run the capture already finished keeps its own outcome and message.
        let done_job = create_capture_job(&conn, "test").unwrap();
        let done = create_archive_run(&conn, user_id, 1).unwrap();
        link_capture_job_run(&conn, &done_job, &done.run_uid).unwrap();
        let done_item = item(done.id);
        fail_archive_run_item(&conn, done_item.id, "invalid tweet ID").unwrap();
        fail_archive_run(&conn, done.id, "invalid tweet ID").unwrap();
        fail_capture_job_and_run(&conn, &done_job, "invalid tweet ID (job)").unwrap();
        assert_eq!(run_status(done.id).1.as_deref(), Some("invalid tweet ID"));

        // A job whose worker failed before creating a run only fails the job.
        let unlinked = create_capture_job(&conn, "test").unwrap();
        fail_capture_job_and_run(&conn, &unlinked, "db open failed").unwrap();
        assert_eq!(
            get_capture_job(&conn, &unlinked).unwrap().unwrap().status,
            "failed"
        );
    }

    fn make_auth_conn_for_mgmt() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        initialize_auth_schema(&conn).unwrap();
        conn
    }

    #[test]
    fn user_create_and_list() {
        let conn = make_auth_conn_for_mgmt();
        let owner_id = create_owner(&conn, "owner", "hash").unwrap();
        let uid =
            create_user(&conn, "alice", Some("alice@example.com"), "hash2", owner_id).unwrap();
        let users = list_users(&conn).unwrap();
        assert_eq!(users.len(), 2);
        let alice = users.iter().find(|u| u.username == "alice").unwrap();
        assert_eq!(alice.user_uid, uid);
        assert_eq!(alice.status, "active");
        assert!(alice.role_slugs.contains(&"user".to_string()));
    }

    #[test]
    fn user_is_active_reflects_status_and_existence() {
        let conn = make_auth_conn_for_mgmt();
        let owner_id = create_owner(&conn, "owner", "hash").unwrap();
        let uid = create_user(&conn, "dave", None, "hash", owner_id).unwrap();
        let dave_id = get_user_id_by_uid(&conn, &uid).unwrap().unwrap();
        assert!(user_is_active(&conn, dave_id).unwrap());
        set_user_status(&conn, &uid, "disabled").unwrap();
        assert!(!user_is_active(&conn, dave_id).unwrap());
        set_user_status(&conn, &uid, "active").unwrap();
        assert!(user_is_active(&conn, dave_id).unwrap());
        conn.execute("DELETE FROM users WHERE id = ?1", [dave_id])
            .unwrap();
        assert!(
            !user_is_active(&conn, dave_id).unwrap(),
            "a deleted user is not active"
        );
    }

    #[test]
    fn set_status_disables_user_and_kills_sessions() {
        let conn = make_auth_conn_for_mgmt();
        let owner_id = create_owner(&conn, "owner", "hash").unwrap();
        let uid = create_user(&conn, "bob", None, "hash", owner_id).unwrap();
        let bob_id: i64 = conn
            .query_row("SELECT id FROM users WHERE user_uid = ?1", [&uid], |r| {
                r.get(0)
            })
            .unwrap();
        create_session(&conn, bob_id, 3, None).unwrap();
        set_user_status(&conn, &uid, "disabled").unwrap();
        let sess_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE user_id = ?1",
                [bob_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sess_count, 0, "sessions should be cleared on disable");
        let u = get_user_by_uid(&conn, &uid).unwrap().unwrap();
        assert_eq!(u.status, "disabled");
    }

    #[test]
    fn assign_and_remove_role() {
        let conn = make_auth_conn_for_mgmt();
        let owner_id = create_owner(&conn, "owner", "hash").unwrap();
        let uid = create_user(&conn, "carol", None, "hash", owner_id).unwrap();
        let carol_id = get_user_id_by_uid(&conn, &uid).unwrap().unwrap();
        let bits_before = compute_role_bits(&conn, carol_id).unwrap();
        assign_role(&conn, carol_id, "admin", owner_id).unwrap();
        let bits_after = compute_role_bits(&conn, carol_id).unwrap();
        assert!(bits_after & 4 != 0, "admin bit should be set");
        assert!(bits_after > bits_before);
        remove_role(&conn, carol_id, "admin").unwrap();
        let bits_final = compute_role_bits(&conn, carol_id).unwrap();
        assert!(bits_final & 4 == 0, "admin bit should be cleared");
    }

    #[test]
    fn custom_role_gets_next_bit_position() {
        let conn = make_auth_conn_for_mgmt();
        let r1 = create_custom_role(&conn, "moderator", "Moderator").unwrap();
        assert_eq!(r1.bit_position, 4);
        let r2 = create_custom_role(&conn, "helper", "Helper").unwrap();
        assert_eq!(r2.bit_position, 5);
        assert_eq!(r2.level, 2);
    }

    #[test]
    fn deleted_custom_role_bit_is_never_reused() {
        let mut conn = make_auth_conn_for_mgmt();
        create_custom_role(&conn, "a", "A").unwrap();
        create_custom_role(&conn, "b", "B").unwrap();
        crate::auth_users::delete_custom_role(&mut conn, "b")
            .unwrap()
            .unwrap();
        // Bit 5 belonged to "b": the new role must not inherit it.
        let c = create_custom_role(&conn, "c", "C").unwrap();
        assert_eq!(c.bit_position, 6);

        // Deleting the highest role does not free its bit either.
        crate::auth_users::delete_custom_role(&mut conn, "c")
            .unwrap()
            .unwrap();
        let d = create_custom_role(&conn, "d", "D").unwrap();
        assert_eq!(d.bit_position, 7);
    }

    #[test]
    fn role_creation_skips_bits_still_present_in_archive_masks() {
        // Upgraded instance: bit 5 was used by a role deleted before allocations were
        // recorded, so auth knows only bit 4, but a stored archive mask still carries bit 5.
        let archive = conn();
        let collection_id = ensure_default_collection(&archive).unwrap();
        let entry = create_entry_fixture(&archive, "private", None, None);
        add_entry_to_collection(&archive, collection_id, entry.id, 2).unwrap();
        archive
            .execute(
                "UPDATE collection_entries SET visibility_bits = 32 WHERE entry_id = ?1",
                [entry.id],
            )
            .unwrap();
        let reserved = used_visibility_bits(&archive).unwrap();
        assert_eq!(reserved & (1 << 5), 1 << 5);

        let auth = make_auth_conn_for_mgmt();
        create_custom_role(&auth, "a", "A").unwrap();
        let b = create_custom_role_avoiding(&auth, "b", "B", reserved).unwrap();
        assert_eq!(b.bit_position, 6);
        // The skipped bit is recorded, so a plain create also moves past it.
        let c = create_custom_role(&auth, "c", "C").unwrap();
        assert_eq!(c.bit_position, 7);
    }

    #[test]
    fn used_visibility_bits_covers_entry_and_collection_masks() {
        let archive = conn();
        assert_eq!(used_visibility_bits(&archive).unwrap() & !2, 0);
        archive
            .execute(
                "UPDATE collections SET default_visibility_bits = 64 WHERE id = ?1",
                [ensure_default_collection(&archive).unwrap()],
            )
            .unwrap();
        assert_eq!(used_visibility_bits(&archive).unwrap() & 64, 64);
    }

    #[test]
    fn migration_backfills_allocations_for_existing_custom_roles() {
        let mut conn = make_auth_conn_for_mgmt();
        create_custom_role(&conn, "a", "A").unwrap();
        create_custom_role(&conn, "b", "B").unwrap();
        // Simulate a database created before role_bit_allocations existed.
        conn.execute("DELETE FROM role_bit_allocations", [])
            .unwrap();

        conn.pragma_update(None, "user_version", 0).unwrap();
        // Upgrading the legacy schema backfills the surviving roles, idempotently.
        initialize_auth_schema(&conn).unwrap();
        initialize_auth_schema(&conn).unwrap();
        let recorded: i64 = conn
            .query_row("SELECT COUNT(*) FROM role_bit_allocations", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(recorded, 2);

        // Bit 5 was allocated before the migration; deleting its role must not free it.
        crate::auth_users::delete_custom_role(&mut conn, "b")
            .unwrap()
            .unwrap();
        let c = create_custom_role(&conn, "c", "C").unwrap();
        assert_eq!(c.bit_position, 6);
    }

    #[test]
    fn custom_role_bits_are_capped_at_31_for_the_instance_lifetime() {
        let mut conn = make_auth_conn_for_mgmt();
        for bit in 4..32 {
            let role = create_custom_role(&conn, &format!("r{bit}"), "R").unwrap();
            assert_eq!(role.bit_position, bit);
        }
        let err = create_custom_role(&conn, "overflow", "O").unwrap_err();
        assert!(
            err.to_string()
                .contains("maximum number of custom roles reached"),
            "{err}"
        );

        // Deleting a role does not make room: its bit stays allocated.
        crate::auth_users::delete_custom_role(&mut conn, "r4")
            .unwrap()
            .unwrap();
        let err = create_custom_role(&conn, "overflow", "O").unwrap_err();
        assert!(
            err.to_string()
                .contains("maximum number of custom roles reached")
        );
    }

    #[test]
    fn instance_settings_reorder_mask_defaults_to_admin_owner() {
        let conn = make_auth_conn_for_mgmt();
        let s = get_instance_settings(&conn).unwrap();
        assert_eq!(s.reorder_children_role_bits, 12);
        assert_eq!(
            s.reorder_children_role_bits,
            DEFAULT_REORDER_CHILDREN_ROLE_BITS
        );
    }

    #[test]
    fn instance_settings_reorder_mask_round_trips() {
        let conn = make_auth_conn_for_mgmt();
        let mut s = get_instance_settings(&conn).unwrap();
        s.reorder_children_role_bits = 2 | 16;
        update_instance_settings(&conn, &s).unwrap();
        let s = get_instance_settings(&conn).unwrap();
        assert_eq!(s.reorder_children_role_bits, 18);
        assert!(s.ublock_enabled);
    }

    #[test]
    fn instance_settings_reorder_mask_migrates_legacy_table() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE instance_settings (id INTEGER PRIMARY KEY CHECK (id = 1), public_index_enabled INTEGER NOT NULL DEFAULT 0, public_entry_content_enabled INTEGER NOT NULL DEFAULT 0, public_archive_submission_enabled INTEGER NOT NULL DEFAULT 0, default_entry_visibility INTEGER NOT NULL DEFAULT 2);
             INSERT INTO instance_settings (id) VALUES (1);",
        )
        .unwrap();
        initialize_auth_schema(&conn).unwrap();
        initialize_auth_schema(&conn).unwrap();
        let s = get_instance_settings(&conn).unwrap();
        assert_eq!(s.reorder_children_role_bits, 12);
        assert!(s.modal_closer_enabled);
    }

    #[test]
    fn instance_settings_title_models_migrate_and_round_trip() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE instance_settings (id INTEGER PRIMARY KEY CHECK (id = 1), public_index_enabled INTEGER NOT NULL DEFAULT 0, public_entry_content_enabled INTEGER NOT NULL DEFAULT 0, public_archive_submission_enabled INTEGER NOT NULL DEFAULT 0, default_entry_visibility INTEGER NOT NULL DEFAULT 2);
             INSERT INTO instance_settings (id) VALUES (1);",
        )
        .unwrap();
        initialize_auth_schema(&conn).unwrap();
        initialize_auth_schema(&conn).unwrap();
        let mut s = get_instance_settings(&conn).unwrap();
        assert_eq!(s.title_model_claude_cli, None);
        assert_eq!(s.title_model_override("claude_cli"), None);
        *s.title_model_slot_mut("claude_cli").unwrap() = Some("sonnet".into());
        s.title_model_codex_cli = Some("   ".into());
        update_instance_settings(&conn, &s).unwrap();
        let s = get_instance_settings(&conn).unwrap();
        assert_eq!(s.title_model_override("claude_cli"), Some("sonnet"));
        assert_eq!(s.title_model_override("codex_cli"), None);
        assert_eq!(s.title_model_override("gemini"), None);
        assert_eq!(s.title_model_anthropic_http, None);
    }

    #[test]
    fn instance_settings_auto_thread_title_round_trips_in_priority_order() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_auth_schema(&conn).unwrap();
        let mut s = get_instance_settings(&conn).unwrap();
        assert!(!s.auto_thread_title_enabled);
        assert!(s.auto_thread_title_providers.is_empty());

        s.auto_thread_title_enabled = true;
        s.auto_thread_title_providers = vec![
            "codex_cli".into(),
            "anthropic_http".into(),
            "claude_cli".into(),
        ];
        update_instance_settings(&conn, &s).unwrap();
        initialize_auth_schema(&conn).unwrap(); // re-running migrations keeps the values

        let s = get_instance_settings(&conn).unwrap();
        assert!(s.auto_thread_title_enabled);
        assert_eq!(
            s.auto_thread_title_providers,
            ["codex_cli", "anthropic_http", "claude_cli"]
        );
    }

    #[test]
    fn instance_settings_openai_compatible_migrates_and_round_trips() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE instance_settings (id INTEGER PRIMARY KEY CHECK (id = 1), public_index_enabled INTEGER NOT NULL DEFAULT 0, public_entry_content_enabled INTEGER NOT NULL DEFAULT 0, public_archive_submission_enabled INTEGER NOT NULL DEFAULT 0, default_entry_visibility INTEGER NOT NULL DEFAULT 2);
             INSERT INTO instance_settings (id) VALUES (1);",
        )
        .unwrap();
        initialize_auth_schema(&conn).unwrap();
        initialize_auth_schema(&conn).unwrap();
        let mut s = get_instance_settings(&conn).unwrap();
        assert_eq!(s.openai_base_url, None);
        assert_eq!(s.openai_api_key, None);
        assert_eq!(s.openai_model, None);

        s.openai_base_url = Some("http://localhost:8318/v1".into());
        s.openai_api_key = Some("test-key".into());
        s.openai_model = Some("llama3.2".into());
        update_instance_settings(&conn, &s).unwrap();

        let s2 = get_instance_settings(&conn).unwrap();
        assert!(
            !s2.auto_thread_title_enabled,
            "auto thread titles default off"
        );
        assert!(s2.auto_thread_title_providers.is_empty());
        assert_eq!(
            s2.openai_base_url.as_deref(),
            Some("http://localhost:8318/v1")
        );
        assert_eq!(s2.openai_api_key.as_deref(), Some("test-key"));
        assert_eq!(s2.openai_model.as_deref(), Some("llama3.2"));

        let overrides = s2.openai_compatible_overrides();
        assert_eq!(
            overrides.base_url.as_deref(),
            Some("http://localhost:8318/v1")
        );
        assert_eq!(overrides.api_key.as_deref(), Some("test-key"));
        assert_eq!(overrides.model.as_deref(), Some("llama3.2"));
    }

    #[test]
    fn user_summary_provider_migrates_and_round_trips() {
        let conn = make_auth_conn_for_mgmt();
        let uid = create_user(&conn, "providertester", None, "hash", 1).unwrap();
        let user_id = get_user_id_by_uid(&conn, &uid).unwrap().unwrap();
        assert_eq!(get_user_summary_provider(&conn, user_id).unwrap(), None);

        update_user_summary_provider(&conn, user_id, Some("openai_compatible")).unwrap();
        assert_eq!(
            get_user_summary_provider(&conn, user_id)
                .unwrap()
                .as_deref(),
            Some("openai_compatible")
        );

        update_user_summary_provider(&conn, user_id, None).unwrap();
        assert_eq!(get_user_summary_provider(&conn, user_id).unwrap(), None);
    }

    #[test]
    fn can_reorder_children_intersects_mask() {
        let conn = make_auth_conn_for_mgmt();
        let mut s = get_instance_settings(&conn).unwrap();
        assert!(s.can_reorder_children(15));
        assert!(s.can_reorder_children(7));
        assert!(!s.can_reorder_children(3));
        assert!(!s.can_reorder_children(1));
        s.reorder_children_role_bits = 0;
        assert!(!s.can_reorder_children(15));
    }

    #[test]
    fn grantable_role_bits_excludes_guest_and_tracks_custom_roles() {
        let conn = make_auth_conn_for_mgmt();
        assert_eq!(grantable_role_bits(&conn).unwrap(), 0b1110);
        create_custom_role(&conn, "editor", "Editor").unwrap();
        assert_eq!(grantable_role_bits(&conn).unwrap(), 30);
    }
    // ── rename_tag / delete_tag ────────────────────────────────────────────

    #[test]
    fn rename_tag_unknown_uid_returns_none() {
        let conn = conn();
        let result = rename_tag(&conn, "tag_doesnotexist", "anything").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn rename_tag_updates_own_path_and_cascades_to_children() {
        let conn = conn();
        // Create /science → /science/cs → /science/cs/algorithms
        let _ = create_tag_path(&conn, "science/cs/algorithms").unwrap();

        let science = get_tag_by_path(&conn, "/science").unwrap().unwrap();
        let cs = get_tag_by_path(&conn, "/science/cs").unwrap().unwrap();
        let algo = get_tag_by_path(&conn, "/science/cs/algorithms")
            .unwrap()
            .unwrap();

        // Rename "science" → "natural-science"
        let updated = rename_tag(&conn, &science.tag_uid, "natural-science")
            .unwrap()
            .expect("should return updated tag");

        assert_eq!(updated.slug, "natural-science");
        assert_eq!(updated.name, "Natural Science");
        assert_eq!(updated.full_path, "/natural-science");

        // /science must no longer exist
        assert!(get_tag_by_path(&conn, "/science").unwrap().is_none());

        // /science/cs must have moved
        assert!(get_tag_by_path(&conn, "/science/cs").unwrap().is_none());
        let cs_new = get_tag_by_uid(&conn, &cs.tag_uid).unwrap().unwrap();
        assert_eq!(cs_new.full_path, "/natural-science/cs");

        // /science/cs/algorithms must have moved
        assert!(
            get_tag_by_path(&conn, "/science/cs/algorithms")
                .unwrap()
                .is_none()
        );
        let algo_new = get_tag_by_uid(&conn, &algo.tag_uid).unwrap().unwrap();
        assert_eq!(algo_new.full_path, "/natural-science/cs/algorithms");
    }

    #[test]
    fn rename_tag_sibling_collision_returns_err() {
        let conn = conn();
        // Create /science and /natural-science as siblings
        let _ = create_tag_path(&conn, "science").unwrap();
        let _ = create_tag_path(&conn, "natural-science").unwrap();

        let science = get_tag_by_path(&conn, "/science").unwrap().unwrap();

        // Renaming /science → natural-science should collide
        let result = rename_tag(&conn, &science.tag_uid, "natural-science");
        assert!(
            result.is_err(),
            "expected collision error, got {:?}",
            result
        );
    }

    #[test]
    fn rename_tag_to_same_name_is_noop() {
        let conn = conn();
        let _ = create_tag_path(&conn, "science").unwrap();
        let science = get_tag_by_path(&conn, "/science").unwrap().unwrap();

        // "Science" humanizes to the same slug; rename should succeed (no collision since same uid)
        let updated = rename_tag(&conn, &science.tag_uid, "science")
            .unwrap()
            .expect("should return tag");
        assert_eq!(updated.full_path, "/science");
    }

    #[test]
    fn delete_tag_unknown_uid_returns_false() {
        let conn = conn();
        assert!(!delete_tag(&conn, "tag_doesnotexist").unwrap());
    }

    #[test]
    fn delete_tag_removes_subtree_and_cascades_assignments() {
        let conn = conn();
        // Build /science/cs and /science/math
        let cs_id = create_tag_path(&conn, "science/cs").unwrap();
        let math_id = create_tag_path(&conn, "science/math").unwrap();
        let science = get_tag_by_path(&conn, "/science").unwrap().unwrap();

        // Create an entry and assign it to /science/cs
        let entry = create_entry_fixture(&conn, "private", None, None);
        assign_entry_to_tag(&conn, entry.id, cs_id).unwrap();

        // Verify assignment exists
        let assigned_before: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM entry_tag_assignments WHERE entry_id = ?1",
                [entry.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(assigned_before, 1);

        // Delete the /science subtree
        assert!(delete_tag(&conn, &science.tag_uid).unwrap());

        // All three tag rows must be gone
        let tag_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM tags", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tag_count, 0, "all tags in subtree should be deleted");

        // Assignment must have been cascade-deleted
        let assigned_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM entry_tag_assignments WHERE entry_id = ?1",
                [entry.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(assigned_after, 0, "assignment should be removed by cascade");

        // Verify by uid too (subtree ids: science, cs, math)
        assert!(get_tag_by_uid(&conn, &science.tag_uid).unwrap().is_none());
        let cs_tag = conn
            .query_row("SELECT tag_uid FROM tags WHERE id = ?1", [cs_id], |r| {
                r.get::<_, String>(0)
            })
            .optional()
            .unwrap();
        assert!(cs_tag.is_none(), "/science/cs should be deleted");
        let math_tag = conn
            .query_row("SELECT tag_uid FROM tags WHERE id = ?1", [math_id], |r| {
                r.get::<_, String>(0)
            })
            .optional()
            .unwrap();
        assert!(math_tag.is_none(), "/science/math should be deleted");
    }

    #[test]
    fn rename_tag_slug_with_special_chars_is_stripped() {
        let conn = conn();
        let _ = create_tag_path(&conn, "science").unwrap();
        let science = get_tag_by_path(&conn, "/science").unwrap().unwrap();

        // Input with spaces and underscores — underscores stripped, spaces become hyphens, case preserved
        let updated = rename_tag(&conn, &science.tag_uid, "Natural Science")
            .unwrap()
            .expect("should rename");
        assert_eq!(updated.slug, "Natural-Science");
        assert_eq!(updated.full_path, "/Natural-Science");
    }

    // ── move_tag tests ────────────────────────────────────────────────────────

    #[test]
    fn move_tag_unknown_uid_returns_none() {
        let conn = conn();
        let result = move_tag(&conn, "tag_doesnotexist", None).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn move_tag_to_root_clears_parent_and_updates_path() {
        let conn = conn();
        // Build /science/cs/algorithms
        let _ = create_tag_path(&conn, "science/cs/algorithms").unwrap();
        let cs = get_tag_by_path(&conn, "/science/cs").unwrap().unwrap();
        let algo = get_tag_by_path(&conn, "/science/cs/algorithms")
            .unwrap()
            .unwrap();

        // Move /science/cs to root — new path should be /cs
        let updated = move_tag(&conn, &cs.tag_uid, None)
            .unwrap()
            .expect("should return updated tag");

        assert_eq!(updated.full_path, "/cs");
        assert!(updated.parent_tag_id.is_none());

        // /science/cs must no longer exist at old path
        assert!(get_tag_by_path(&conn, "/science/cs").unwrap().is_none());

        // Descendant /science/cs/algorithms must have its path updated
        let algo_updated = get_tag_by_uid(&conn, &algo.tag_uid).unwrap().unwrap();
        assert_eq!(algo_updated.full_path, "/cs/algorithms");
    }

    #[test]
    fn move_tag_to_new_parent_updates_subtree_paths() {
        let conn = conn();
        // Build /science/cs/algorithms and /archive
        let _ = create_tag_path(&conn, "science/cs/algorithms").unwrap();
        let _ = create_tag_path(&conn, "archive").unwrap();

        let cs = get_tag_by_path(&conn, "/science/cs").unwrap().unwrap();
        let algo = get_tag_by_path(&conn, "/science/cs/algorithms")
            .unwrap()
            .unwrap();
        let archive = get_tag_by_path(&conn, "/archive").unwrap().unwrap();

        // Move /science/cs under /archive
        let updated = move_tag(&conn, &cs.tag_uid, Some(&archive.tag_uid))
            .unwrap()
            .expect("should return updated tag");

        assert_eq!(updated.full_path, "/archive/cs");
        assert_eq!(updated.parent_tag_id, Some(archive.id));

        // Old path must be gone
        assert!(get_tag_by_path(&conn, "/science/cs").unwrap().is_none());

        // Descendant must have cascaded path
        let algo_updated = get_tag_by_uid(&conn, &algo.tag_uid).unwrap().unwrap();
        assert_eq!(algo_updated.full_path, "/archive/cs/algorithms");
    }

    #[test]
    fn move_tag_noop_when_parent_unchanged() {
        let conn = conn();
        let _ = create_tag_path(&conn, "science/cs").unwrap();
        let science = get_tag_by_path(&conn, "/science").unwrap().unwrap();
        let cs = get_tag_by_path(&conn, "/science/cs").unwrap().unwrap();

        // Moving /science/cs under /science again is a no-op
        let updated = move_tag(&conn, &cs.tag_uid, Some(&science.tag_uid))
            .unwrap()
            .expect("should return tag");
        assert_eq!(updated.full_path, "/science/cs");
    }

    #[test]
    fn move_tag_rejects_self_move() {
        let conn = conn();
        let _ = create_tag_path(&conn, "science").unwrap();
        let science = get_tag_by_path(&conn, "/science").unwrap().unwrap();
        let result = move_tag(&conn, &science.tag_uid, Some(&science.tag_uid));
        assert!(
            result.is_err(),
            "expected error when moving tag under itself"
        );
    }

    #[test]
    fn move_tag_rejects_descendant_as_parent() {
        let conn = conn();
        let _ = create_tag_path(&conn, "science/cs/algorithms").unwrap();
        let science = get_tag_by_path(&conn, "/science").unwrap().unwrap();
        let algo = get_tag_by_path(&conn, "/science/cs/algorithms")
            .unwrap()
            .unwrap();

        // Moving /science under one of its own descendants must be rejected
        let result = move_tag(&conn, &science.tag_uid, Some(&algo.tag_uid));
        assert!(
            result.is_err(),
            "expected error when moving tag under a descendant"
        );
    }

    #[test]
    fn move_tag_rejects_path_collision() {
        let conn = conn();
        // /archive/cs and /science/cs both exist; moving /science/cs under /archive collides
        let _ = create_tag_path(&conn, "science/cs").unwrap();
        let _ = create_tag_path(&conn, "archive/cs").unwrap();
        let science_cs = get_tag_by_path(&conn, "/science/cs").unwrap().unwrap();
        let archive = get_tag_by_path(&conn, "/archive").unwrap().unwrap();

        let result = move_tag(&conn, &science_cs.tag_uid, Some(&archive.tag_uid));
        assert!(
            result.is_err(),
            "expected collision error; /archive/cs already exists"
        );
    }

    #[test]
    fn move_tag_rejects_unknown_parent_uid() {
        let conn = conn();
        let _ = create_tag_path(&conn, "science").unwrap();
        let science = get_tag_by_path(&conn, "/science").unwrap().unwrap();
        let result = move_tag(&conn, &science.tag_uid, Some("uid_does_not_exist"));
        assert!(result.is_err(), "expected error for unknown parent uid");
    }

    #[test]
    fn move_tag_cascade_only_replaces_leading_prefix() {
        // Regression: SQLite REPLACE(full_path, old_prefix, new_prefix) rewrites
        // every non-overlapping occurrence of the pattern in the string, not just
        // the leading one. /foo/foo/bar is NOT a triggering case (the overlapping
        // '/' hides the second match), but /foo/other/foo/bar has a second /foo/
        // at a non-overlapping position and does expose the bug.
        let conn = conn();
        let _ = create_tag_path(&conn, "foo/other/foo/bar").unwrap();
        let foo = get_tag_by_path(&conn, "/foo").unwrap().unwrap();
        let other = get_tag_by_path(&conn, "/foo/other").unwrap().unwrap();
        let other_foo = get_tag_by_path(&conn, "/foo/other/foo").unwrap().unwrap();
        let bar = get_tag_by_path(&conn, "/foo/other/foo/bar")
            .unwrap()
            .unwrap();

        let _ = create_tag_path(&conn, "dest").unwrap();
        let dest = get_tag_by_path(&conn, "/dest").unwrap().unwrap();

        let updated = move_tag(&conn, &foo.tag_uid, Some(&dest.tag_uid))
            .unwrap()
            .expect("should return updated tag");
        assert_eq!(updated.full_path, "/dest/foo");

        let other_new = get_tag_by_uid(&conn, &other.tag_uid).unwrap().unwrap();
        assert_eq!(other_new.full_path, "/dest/foo/other");

        // /foo/other/foo must become /dest/foo/other/foo — REPLACE gives /dest/foo/other/dest/foo.
        let other_foo_new = get_tag_by_uid(&conn, &other_foo.tag_uid).unwrap().unwrap();
        assert_eq!(
            other_foo_new.full_path, "/dest/foo/other/foo",
            "cascade must only replace the leading /foo/ prefix, not every occurrence"
        );

        let bar_new = get_tag_by_uid(&conn, &bar.tag_uid).unwrap().unwrap();
        assert_eq!(bar_new.full_path, "/dest/foo/other/foo/bar");
    }

    #[test]
    fn rename_tag_cascade_only_replaces_leading_prefix() {
        // Same REPLACE bug applies to rename_tag's cascade.
        let conn = conn();
        let _ = create_tag_path(&conn, "foo/other/foo/bar").unwrap();
        let foo = get_tag_by_path(&conn, "/foo").unwrap().unwrap();
        let other = get_tag_by_path(&conn, "/foo/other").unwrap().unwrap();
        let other_foo = get_tag_by_path(&conn, "/foo/other/foo").unwrap().unwrap();
        let bar = get_tag_by_path(&conn, "/foo/other/foo/bar")
            .unwrap()
            .unwrap();

        let updated = rename_tag(&conn, &foo.tag_uid, "renamed")
            .unwrap()
            .expect("should return updated tag");
        assert_eq!(updated.full_path, "/renamed");

        let other_new = get_tag_by_uid(&conn, &other.tag_uid).unwrap().unwrap();
        assert_eq!(other_new.full_path, "/renamed/other");

        // /foo/other/foo must become /renamed/other/foo — REPLACE gives /renamed/other/renamed.
        let other_foo_new = get_tag_by_uid(&conn, &other_foo.tag_uid).unwrap().unwrap();
        assert_eq!(
            other_foo_new.full_path, "/renamed/other/foo",
            "cascade must only replace the leading /foo/ prefix, not every occurrence"
        );

        let bar_new = get_tag_by_uid(&conn, &bar.tag_uid).unwrap().unwrap();
        assert_eq!(bar_new.full_path, "/renamed/other/foo/bar");
    }

    // ── delete_entry tests ────────────────────────────────────────────────────

    /// Helper: attach a shared blob to an entry and return the blob id.
    fn attach_blob(conn: &Connection, entry_id: i64, sha256: &str, byte_size: i64) -> i64 {
        let blob = BlobRecord {
            sha256: sha256.to_string(),
            byte_size,
            mime_type: None,
            extension: None,
            raw_relpath: format!("raw/{sha256}"),
        };
        let blob_id = upsert_blob(conn, &blob).unwrap();
        add_entry_artifact(
            conn,
            &NewArtifact {
                entry_id,
                artifact_role: "main".to_string(),
                storage_area: "raw".to_string(),
                relpath: format!("raw/{sha256}"),
                blob_id: Some(blob_id),
                logical_path: None,
                metadata_json: None,
            },
        )
        .unwrap();
        blob_id
    }

    #[test]
    fn delete_entry_returns_false_for_unknown_uid() {
        let conn = conn();
        assert!(!delete_entry(&conn, "entry_doesnotexist").unwrap());
    }

    #[test]
    fn delete_entry_removes_root_and_child_rows() {
        let conn = conn();
        let root = create_entry_fixture(&conn, "private", None, None);
        let child = create_entry_fixture(&conn, "private", Some(root.id), Some(root.id));

        delete_entry(&conn, &root.entry_uid).unwrap();

        let root_gone: Option<i64> = conn
            .query_row(
                "SELECT id FROM archived_entries WHERE id = ?1",
                [root.id],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        let child_gone: Option<i64> = conn
            .query_row(
                "SELECT id FROM archived_entries WHERE id = ?1",
                [child.id],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        assert!(root_gone.is_none(), "root should be gone");
        assert!(child_gone.is_none(), "child should be gone");
    }

    #[test]
    fn delete_entry_nulls_run_item_produced_entry_id() {
        let conn = conn();
        let user_id = ensure_default_user(&conn).unwrap();
        let root = create_entry_fixture(&conn, "private", None, None);
        let run = create_archive_run(&conn, user_id, 1).unwrap();
        let item = create_archive_run_item(
            &conn,
            run.id,
            None,
            0,
            "https://example.com",
            None,
            "web",
            "page",
        )
        .unwrap();
        complete_archive_run_item(&conn, item.id, root.id).unwrap();

        delete_entry(&conn, &root.entry_uid).unwrap();

        let produced: Option<i64> = conn
            .query_row(
                "SELECT produced_entry_id FROM archive_run_items WHERE id = ?1",
                [item.id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            produced.is_none(),
            "produced_entry_id should be NULL after delete"
        );
    }

    #[test]
    fn delete_entry_recalculates_cached_bytes_for_external_entries() {
        // Scenario: root (id=N) and child (id=N+1) both own blob X (100 bytes).
        // External (id=N+2, higher → newer by tiebreaker) also uses blob X.
        // Before delete: external.cached_bytes = 100 (blob owned by root).
        // After delete_entry(root): external.cached_bytes = 0 (no older entry remains).
        let conn = conn();

        let root = create_entry_fixture(&conn, "private", None, None);
        let child = create_entry_fixture(&conn, "private", Some(root.id), Some(root.id));
        let external = create_entry_fixture(&conn, "private", None, None);

        // Attach the same blob to all three.
        attach_blob(&conn, root.id, "blobx", 100);
        attach_blob(&conn, child.id, "blobx", 100);
        attach_blob(&conn, external.id, "blobx", 100);

        // Compute external.cached_bytes before delete — root and child are older by id.
        refresh_entry_cached_bytes(&conn, external.id).unwrap();
        let before: i64 = conn
            .query_row(
                "SELECT cached_bytes FROM archived_entries WHERE id = ?1",
                [external.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            before, 100,
            "external should see blob as cached before delete"
        );

        delete_entry(&conn, &root.entry_uid).unwrap();

        // external must still exist but with cached_bytes = 0.
        let after: i64 = conn
            .query_row(
                "SELECT cached_bytes FROM archived_entries WHERE id = ?1",
                [external.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            after, 0,
            "cached_bytes must be 0 after whole subtree is deleted"
        );
    }

    // ── Orphan blob cleanup ───────────────────────────────────────────────────────

    #[test]
    fn has_active_capture_work_false_when_none() {
        let conn = conn();
        assert!(!has_active_capture_work(&conn).unwrap());
    }

    #[test]
    fn has_active_capture_work_true_for_pending() {
        let conn = conn();
        create_capture_job(&conn, "test").unwrap();
        assert!(has_active_capture_work(&conn).unwrap());
    }

    #[test]
    fn has_active_capture_work_true_for_running() {
        let conn = conn();
        let uid = create_capture_job(&conn, "test").unwrap();
        update_capture_job_status(&conn, &uid, "running", None, None, None).unwrap();
        assert!(has_active_capture_work(&conn).unwrap());
    }

    #[test]
    fn has_active_capture_work_false_for_completed() {
        let conn = conn();
        let uid = create_capture_job(&conn, "test").unwrap();
        update_capture_job_status(&conn, &uid, "completed", Some("run_x"), None, None).unwrap();
        assert!(!has_active_capture_work(&conn).unwrap());
    }

    #[test]
    fn list_orphaned_blob_rows_empty_when_blob_is_referenced() {
        let conn = conn();
        let entry = create_entry_fixture(&conn, "private", None, None);
        let blob = BlobRecord {
            sha256: "aaa111".to_string(),
            byte_size: 100,
            mime_type: None,
            extension: Some("mp4".to_string()),
            raw_relpath: "raw/a/a/aaa111.mp4".to_string(),
        };
        let blob_id = upsert_blob(&conn, &blob).unwrap();
        add_entry_artifact(
            &conn,
            &NewArtifact {
                entry_id: entry.id,
                artifact_role: "main".to_string(),
                storage_area: "raw".to_string(),
                relpath: blob.raw_relpath.clone(),
                blob_id: Some(blob_id),
                logical_path: None,
                metadata_json: None,
            },
        )
        .unwrap();
        assert!(
            list_orphaned_blob_rows(&conn).unwrap().is_empty(),
            "referenced blob must not appear as orphan"
        );
    }

    #[test]
    fn list_orphaned_blob_rows_finds_unreferenced_blob() {
        let conn = conn();
        upsert_blob(
            &conn,
            &BlobRecord {
                sha256: "bbb222".to_string(),
                byte_size: 200,
                mime_type: None,
                extension: Some("jpg".to_string()),
                raw_relpath: "raw/b/b/bbb222.jpg".to_string(),
            },
        )
        .unwrap();
        let orphans = list_orphaned_blob_rows(&conn).unwrap();
        assert_eq!(orphans.len(), 1, "unreferenced blob must appear as orphan");
        assert_eq!(orphans[0].1, "raw/b/b/bbb222.jpg");
    }

    #[test]
    fn all_referenced_file_relpaths_covers_blob_and_direct_artifact_relpaths() {
        let conn = conn();
        let entry = create_entry_fixture(&conn, "private", None, None);
        // Live blob: linked via blob_id
        let blob = BlobRecord {
            sha256: "live1".to_string(),
            byte_size: 50,
            mime_type: None,
            extension: None,
            raw_relpath: "raw/l/i/live1".to_string(),
        };
        let blob_id = upsert_blob(&conn, &blob).unwrap();
        add_entry_artifact(
            &conn,
            &NewArtifact {
                entry_id: entry.id,
                artifact_role: "main".to_string(),
                storage_area: "raw".to_string(),
                relpath: blob.raw_relpath.clone(),
                blob_id: Some(blob_id),
                logical_path: None,
                metadata_json: None,
            },
        )
        .unwrap();
        // Artifact referencing a file directly (no blob_id)
        add_entry_artifact(
            &conn,
            &NewArtifact {
                entry_id: entry.id,
                artifact_role: "sidecar".to_string(),
                storage_area: "raw".to_string(),
                relpath: "raw/s/i/sidecar.vtt".to_string(),
                blob_id: None,
                logical_path: None,
                metadata_json: None,
            },
        )
        .unwrap();
        let refs = all_referenced_file_relpaths(&conn).unwrap();
        assert!(
            refs.contains("raw/l/i/live1"),
            "live blob relpath must be protected"
        );
        assert!(
            refs.contains("raw/s/i/sidecar.vtt"),
            "direct artifact relpath must be protected"
        );
    }

    #[test]
    fn delete_orphaned_blob_rows_removes_only_unreferenced() {
        let conn = conn();
        let entry = create_entry_fixture(&conn, "private", None, None);
        // Referenced blob
        let live = BlobRecord {
            sha256: "live9999".to_string(),
            byte_size: 10,
            mime_type: None,
            extension: None,
            raw_relpath: "raw/l/v/live9999".to_string(),
        };
        let live_id = upsert_blob(&conn, &live).unwrap();
        add_entry_artifact(
            &conn,
            &NewArtifact {
                entry_id: entry.id,
                artifact_role: "main".to_string(),
                storage_area: "raw".to_string(),
                relpath: live.raw_relpath.clone(),
                blob_id: Some(live_id),
                logical_path: None,
                metadata_json: None,
            },
        )
        .unwrap();
        // Orphaned blob
        upsert_blob(
            &conn,
            &BlobRecord {
                sha256: "dead0000".to_string(),
                byte_size: 20,
                mime_type: None,
                extension: None,
                raw_relpath: "raw/d/e/dead0000".to_string(),
            },
        )
        .unwrap();
        let deleted = delete_orphaned_blob_rows(&conn).unwrap();
        assert_eq!(
            deleted, 1,
            "only the unreferenced blob row should be deleted"
        );
        assert!(
            get_blob_by_sha256(&conn, "live9999").unwrap().is_some(),
            "referenced blob row must be preserved"
        );
    }

    #[test]
    fn orphan_blob_row_whose_relpath_is_artifact_relpath_stays_in_referenced_set() {
        // Blob row has no blob_id reference (would be deleted from DB),
        // but an artifact points to the same file via relpath — the file must
        // appear in all_referenced_file_relpaths so it won't be deleted from disk.
        let conn = conn();
        let entry = create_entry_fixture(&conn, "private", None, None);
        let blob = BlobRecord {
            sha256: "edgecase".to_string(),
            byte_size: 30,
            mime_type: None,
            extension: None,
            raw_relpath: "raw/e/d/edgecase".to_string(),
        };
        upsert_blob(&conn, &blob).unwrap();
        // artifact uses same relpath but no blob_id
        add_entry_artifact(
            &conn,
            &NewArtifact {
                entry_id: entry.id,
                artifact_role: "sidecar".to_string(),
                storage_area: "raw".to_string(),
                relpath: blob.raw_relpath.clone(),
                blob_id: None,
                logical_path: None,
                metadata_json: None,
            },
        )
        .unwrap();
        // blob row is orphaned (no blob_id reference)
        assert_eq!(list_orphaned_blob_rows(&conn).unwrap().len(), 1);
        // but the file relpath is still protected
        let refs = all_referenced_file_relpaths(&conn).unwrap();
        assert!(
            refs.contains(&blob.raw_relpath),
            "file must be protected because artifact.relpath references it directly"
        );
    }
    #[test]
    fn completed_child_count_excludes_container() {
        // Regression: get_run_completed_child_count must not count the root container
        // item. Scenario: complete both the container item and one child item; total
        // DB completed_count == 2, but completed_child_count must == 1.
        let c = conn();
        let user_id = ensure_default_user(&c).unwrap();
        let run = create_archive_run(&c, user_id, 2).unwrap();

        // Root item (parent_item_id IS NULL) — mirrors what record_container_entry does.
        let root_item = create_archive_run_item(
            &c,
            run.id,
            None,
            0,
            "https://example.com/pl",
            None,
            "youtube",
            "playlist",
        )
        .unwrap();
        // Child item (parent_item_id IS NOT NULL).
        let child_item = create_archive_run_item(
            &c,
            run.id,
            Some(root_item.id),
            1,
            "https://example.com/v1",
            None,
            "youtube",
            "video",
        )
        .unwrap();

        // Complete both — marks archive_runs.completed_count = 2.
        c.execute(
            "UPDATE archive_run_items SET status = 'completed' WHERE id IN (?1, ?2)",
            rusqlite::params![root_item.id, child_item.id],
        )
        .unwrap();
        refresh_run_counters(&c, run.id).unwrap();

        let total: i64 = c
            .query_row(
                "SELECT completed_count FROM archive_runs WHERE id = ?1",
                [run.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(total, 2, "both items completed: DB counter must be 2");

        let child_count = get_run_completed_child_count(&c, run.id).unwrap();
        assert_eq!(child_count, 1, "only the child item must be counted");
    }

    // ── entry_summaries ────────────────────────────────────────────────────

    #[test]
    fn initialize_schema_is_idempotent_for_entry_summaries() {
        // Opening an already-migrated, populated DB must be a no-op.
        let c = conn();
        let entry = create_entry_fixture(&c, "private", None, None);
        upsert_pending_entry_summary(&c, entry.id, "claude_cli", None, "v1", "abc").unwrap();

        initialize_schema(&c).unwrap();
        initialize_schema(&c).unwrap();

        let exists: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='entry_summaries'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1);
        assert!(latest_entry_summary(&c, entry.id).unwrap().is_some());
    }

    #[test]
    fn initialize_schema_migrates_resolved_model_for_existing_summary_table() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE entry_summaries (
                id INTEGER PRIMARY KEY,
                summary_uid TEXT NOT NULL UNIQUE,
                entry_id INTEGER NOT NULL,
                provider_kind TEXT NOT NULL,
                provider_model TEXT,
                prompt_version TEXT NOT NULL,
                input_sha256 TEXT NOT NULL,
                status TEXT NOT NULL,
                summary_text TEXT,
                error_text TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                completed_at TEXT,
                UNIQUE(entry_id, provider_kind, provider_model, prompt_version, input_sha256)
            );",
        )
        .unwrap();

        initialize_schema(&c).unwrap();

        let has_resolved_model: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('entry_summaries') WHERE name = 'resolved_model'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_resolved_model, 1);
    }

    #[test]
    fn initialize_schema_migrates_created_by_for_existing_capture_jobs() {
        let c = Connection::open_in_memory().unwrap();
        // Legacy table: no created_by, no notes_json.
        c.execute_batch(
            "CREATE TABLE capture_jobs (
                id          INTEGER PRIMARY KEY,
                job_uid     TEXT NOT NULL UNIQUE,
                archive_id  TEXT NOT NULL,
                run_uid     TEXT,
                status      TEXT NOT NULL CHECK (status IN ('pending','running','completed','failed')) DEFAULT 'pending',
                error_text  TEXT,
                created_at  TEXT NOT NULL,
                updated_at  TEXT NOT NULL
            );
            INSERT INTO capture_jobs (job_uid, archive_id, status, created_at, updated_at)
                VALUES ('job-legacy', 'a', 'completed', 't', 't');",
        )
        .unwrap();

        initialize_schema(&c).unwrap();
        initialize_schema(&c).unwrap();

        let has_column: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('capture_jobs') WHERE name = 'created_by'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_column, 1);
        let has_index: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_capture_jobs_created_by'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_index, 1);
        let legacy_owner: Option<String> = c
            .query_row(
                "SELECT created_by FROM capture_jobs WHERE job_uid = 'job-legacy'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(legacy_owner.is_none(), "pre-migration rows stay NULL-owned");
    }

    #[test]
    fn create_capture_job_as_records_submitter() {
        let c = conn();
        let owned = create_capture_job_as(&c, "a", Some("usr-1")).unwrap();
        let anon = create_capture_job(&c, "a").unwrap();
        let by = |uid: &str| -> Option<String> {
            c.query_row(
                "SELECT created_by FROM capture_jobs WHERE job_uid = ?1",
                [uid],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(by(&owned).as_deref(), Some("usr-1"));
        assert_eq!(by(&anon), None);
    }

    #[test]
    fn entry_summary_lifecycle_pending_running_completed() {
        let c = conn();
        let entry = create_entry_fixture(&c, "private", None, None);
        let uid =
            upsert_pending_entry_summary(&c, entry.id, "anthropic_http", Some("m1"), "v1", "sha1")
                .unwrap();
        assert!(uid.starts_with("sum_"), "got {uid}");
        assert_eq!(uid.len(), "sum_".len() + 10);

        let rec = get_entry_summary_by_uid(&c, &uid).unwrap().unwrap();
        assert_eq!(rec.status, "pending");
        assert_eq!(rec.entry_uid, entry.entry_uid);
        assert_eq!(rec.provider_model.as_deref(), Some("m1"));
        assert!(rec.completed_at.is_none());

        update_entry_summary_status(&c, &uid, "running", None, None).unwrap();
        assert_eq!(
            get_entry_summary_by_uid(&c, &uid).unwrap().unwrap().status,
            "running"
        );

        update_entry_summary_status(&c, &uid, "completed", Some("{\"summary\":\"s\"}"), None)
            .unwrap();
        let rec = get_entry_summary_by_uid(&c, &uid).unwrap().unwrap();
        assert_eq!(rec.status, "completed");
        assert_eq!(rec.summary_text.as_deref(), Some("{\"summary\":\"s\"}"));
        assert!(rec.completed_at.is_some(), "completed rows must be stamped");
    }

    #[test]
    fn entry_summary_keeps_requested_model_for_cache_and_resolved_model_for_display() {
        let c = conn();
        let entry = create_entry_fixture(&c, "private", None, None);
        let uid = upsert_pending_entry_summary(
            &c,
            entry.id,
            "anthropic_http",
            Some("claude-3-5-sonnet-latest"),
            "v1",
            "sha1",
        )
        .unwrap();

        update_entry_summary_completed(&c, &uid, "summary", Some("claude-3-5-sonnet-20241022"))
            .unwrap();
        let rec = get_entry_summary_by_uid(&c, &uid).unwrap().unwrap();

        assert_eq!(
            rec.provider_model.as_deref(),
            Some("claude-3-5-sonnet-latest")
        );
        assert_eq!(
            rec.resolved_model.as_deref(),
            Some("claude-3-5-sonnet-20241022")
        );
        assert_eq!(
            find_entry_summary(
                &c,
                entry.id,
                "anthropic_http",
                Some("claude-3-5-sonnet-latest"),
                "v1",
                "sha1",
            )
            .unwrap()
            .unwrap()
            .summary_uid,
            uid,
        );
    }

    #[test]
    fn entry_summary_failure_records_error_and_no_completed_at() {
        let c = conn();
        let entry = create_entry_fixture(&c, "private", None, None);
        let uid = upsert_pending_entry_summary(&c, entry.id, "codex_cli", None, "v1", "s").unwrap();
        update_entry_summary_status(&c, &uid, "failed", None, Some("boom")).unwrap();
        let rec = get_entry_summary_by_uid(&c, &uid).unwrap().unwrap();
        assert_eq!(rec.status, "failed");
        assert_eq!(rec.error_text.as_deref(), Some("boom"));
        assert!(rec.completed_at.is_none());
    }

    #[test]
    fn has_pending_subtitle_fetches_tracks_placeholder_rows() {
        let c = conn();
        let entry = create_entry_fixture(&c, "private", None, None);
        let placeholder = crate::summarizer::SUBTITLE_FETCH_PENDING_INPUT_SHA256;
        upsert_pending_entry_summary(&c, entry.id, "codex_cli", None, "v1", "real").unwrap();
        assert!(!has_pending_subtitle_fetches(&c).unwrap());
        let uid = upsert_pending_entry_summary(&c, entry.id, "codex_cli", None, "v1", placeholder)
            .unwrap();
        assert!(has_pending_subtitle_fetches(&c).unwrap());
        update_entry_summary_status(&c, &uid, "running", None, None).unwrap();
        assert!(has_pending_subtitle_fetches(&c).unwrap());
        update_entry_summary_status(&c, &uid, "failed", None, Some("x")).unwrap();
        assert!(!has_pending_subtitle_fetches(&c).unwrap());
    }

    #[test]
    fn regenerating_a_completed_summary_creates_a_new_attempt_and_preserves_completion() {
        let c = conn();
        let entry = create_entry_fixture(&c, "private", None, None);
        let first =
            upsert_pending_entry_summary(&c, entry.id, "claude_cli", None, "v1", "sha").unwrap();
        update_entry_summary_status(&c, &first, "completed", Some("old"), None).unwrap();

        // Regeneration must retain the finished result while a new attempt runs.
        let second =
            upsert_pending_entry_summary(&c, entry.id, "claude_cli", None, "v1", "sha").unwrap();
        assert_ne!(first, second, "regeneration needs a distinct attempt uid");

        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM entry_summaries", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2);

        let completed = get_entry_summary_by_uid(&c, &first).unwrap().unwrap();
        assert_eq!(completed.status, "completed");
        assert_eq!(completed.summary_text.as_deref(), Some("old"));
        let rec = get_entry_summary_by_uid(&c, &second).unwrap().unwrap();
        assert_eq!(rec.status, "pending");
        update_entry_summary_status(&c, &second, "failed", None, Some("boom")).unwrap();
        assert_eq!(
            latest_completed_entry_summary(&c, entry.id)
                .unwrap()
                .unwrap()
                .summary_uid,
            first,
            "a failed regeneration must not replace the previous completed result"
        );
    }

    #[test]
    fn latest_summary_attempt_is_separate_from_the_retained_completed_summary() {
        let c = conn();
        let entry = create_entry_fixture(&c, "private", None, None);
        let completed =
            upsert_pending_entry_summary(&c, entry.id, "claude_cli", None, "v1", "old").unwrap();
        update_entry_summary_status(&c, &completed, "completed", Some("previous"), None).unwrap();
        let pending =
            upsert_pending_entry_summary(&c, entry.id, "claude_cli", None, "v1", "new").unwrap();

        assert_eq!(
            latest_completed_entry_summary(&c, entry.id)
                .unwrap()
                .unwrap()
                .summary_uid,
            completed
        );
        assert_eq!(
            latest_entry_summary_attempt(&c, entry.id)
                .unwrap()
                .unwrap()
                .summary_uid,
            pending
        );

        update_entry_summary_status(&c, &pending, "failed", None, Some("boom")).unwrap();
        assert_eq!(
            latest_completed_entry_summary(&c, entry.id)
                .unwrap()
                .unwrap()
                .summary_text
                .as_deref(),
            Some("previous")
        );
        assert_eq!(
            latest_entry_summary_attempt(&c, entry.id)
                .unwrap()
                .unwrap()
                .status,
            "failed"
        );

        let successful_replacement =
            upsert_pending_entry_summary(&c, entry.id, "claude_cli", None, "v1", "newer").unwrap();
        update_entry_summary_status(
            &c,
            &successful_replacement,
            "completed",
            Some("replacement"),
            None,
        )
        .unwrap();
        assert_eq!(
            latest_completed_entry_summary(&c, entry.id)
                .unwrap()
                .unwrap()
                .summary_uid,
            successful_replacement
        );
        assert!(
            latest_entry_summary_attempt(&c, entry.id)
                .unwrap()
                .is_none(),
            "a failed attempt predating a successful replacement must not remain visible"
        );
    }

    #[test]
    fn fail_stalled_entry_summaries_marks_pending_and_running_with_restart_message() {
        let c = conn();
        let entry = create_entry_fixture(&c, "private", None, None);
        let pending =
            upsert_pending_entry_summary(&c, entry.id, "claude_cli", None, "v1", "a").unwrap();
        let running =
            upsert_pending_entry_summary(&c, entry.id, "codex_cli", None, "v1", "b").unwrap();
        let completed =
            upsert_pending_entry_summary(&c, entry.id, "anthropic_http", None, "v1", "c").unwrap();
        update_entry_summary_status(&c, &running, "running", None, None).unwrap();
        update_entry_summary_status(&c, &completed, "completed", Some("done"), None).unwrap();

        assert_eq!(fail_stalled_entry_summaries(&c).unwrap(), 2);
        for uid in [&pending, &running] {
            let row = get_entry_summary_by_uid(&c, uid).unwrap().unwrap();
            assert_eq!(row.status, "failed");
            assert_eq!(
                row.error_text.as_deref(),
                Some("Summary generation was interrupted by a server restart.")
            );
            assert!(!row.updated_at.is_empty());
        }
        assert_eq!(
            get_entry_summary_by_uid(&c, &completed)
                .unwrap()
                .unwrap()
                .status,
            "completed"
        );
    }

    #[test]
    fn entry_summaries_with_no_model_preserve_none_across_attempts() {
        // CLI providers have no explicit model, so the stored empty-string
        // sentinel must always map back to None even when attempts accumulate.
        let c = conn();
        let entry = create_entry_fixture(&c, "private", None, None);
        upsert_pending_entry_summary(&c, entry.id, "claude_cli", None, "v1", "sha").unwrap();
        upsert_pending_entry_summary(&c, entry.id, "claude_cli", None, "v1", "sha").unwrap();
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM entry_summaries", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2);
        // …and it reads back as None, not as an empty-string model.
        let rec = latest_entry_summary(&c, entry.id).unwrap().unwrap();
        assert_eq!(rec.provider_model, None);
    }

    #[test]
    fn different_cache_keys_produce_separate_summaries() {
        let c = conn();
        let entry = create_entry_fixture(&c, "private", None, None);
        upsert_pending_entry_summary(&c, entry.id, "claude_cli", None, "v1", "sha").unwrap();
        upsert_pending_entry_summary(&c, entry.id, "codex_cli", None, "v1", "sha").unwrap();
        upsert_pending_entry_summary(&c, entry.id, "claude_cli", None, "v2", "sha").unwrap();
        upsert_pending_entry_summary(&c, entry.id, "claude_cli", None, "v1", "other").unwrap();
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM entry_summaries", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 4);
    }

    #[test]
    fn find_entry_summary_matches_only_the_exact_cache_key() {
        let c = conn();
        let entry = create_entry_fixture(&c, "private", None, None);
        let uid =
            upsert_pending_entry_summary(&c, entry.id, "openai_compatible", Some("gpt"), "v1", "s")
                .unwrap();
        let hit = find_entry_summary(&c, entry.id, "openai_compatible", Some("gpt"), "v1", "s")
            .unwrap()
            .unwrap();
        assert_eq!(hit.summary_uid, uid);
        assert!(
            find_entry_summary(
                &c,
                entry.id,
                "openai_compatible",
                Some("gpt"),
                "v1",
                "changed"
            )
            .unwrap()
            .is_none(),
            "a changed input digest must miss the cache"
        );
    }

    #[test]
    fn latest_entry_summary_returns_the_most_recently_updated_row() {
        let c = conn();
        let entry = create_entry_fixture(&c, "private", None, None);
        let a = upsert_pending_entry_summary(&c, entry.id, "claude_cli", None, "v1", "a").unwrap();
        let b = upsert_pending_entry_summary(&c, entry.id, "codex_cli", None, "v1", "b").unwrap();
        update_entry_summary_status(&c, &a, "completed", Some("first"), None).unwrap();
        update_entry_summary_status(&c, &b, "completed", Some("second"), None).unwrap();
        // Same-timestamp ties break on id DESC, so the later insert wins either way.
        assert_eq!(
            latest_entry_summary(&c, entry.id)
                .unwrap()
                .unwrap()
                .summary_uid,
            b
        );
    }

    #[test]
    fn latest_entry_summary_is_none_for_an_unsummarized_entry() {
        let c = conn();
        let entry = create_entry_fixture(&c, "private", None, None);
        assert!(latest_entry_summary(&c, entry.id).unwrap().is_none());
    }

    #[test]
    fn deleting_an_entry_cascades_to_its_summaries() {
        let c = conn();
        c.pragma_update(None, "foreign_keys", "ON").unwrap();
        let entry = create_entry_fixture(&c, "private", None, None);
        upsert_pending_entry_summary(&c, entry.id, "claude_cli", None, "v1", "a").unwrap();
        assert!(delete_entry(&c, &entry.entry_uid).unwrap());
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM entry_summaries", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn entry_id_for_uid_resolves_and_misses() {
        let c = conn();
        let entry = create_entry_fixture(&c, "private", None, None);
        assert_eq!(
            entry_id_for_uid(&c, &entry.entry_uid).unwrap(),
            Some(entry.id)
        );
        assert_eq!(entry_id_for_uid(&c, "ent_nope").unwrap(), None);
    }

    fn position_of(c: &Connection, id: i64) -> Option<i64> {
        c.query_row(
            "SELECT position FROM archived_entries WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn child(c: &Connection, parent: &ArchivedEntry) -> ArchivedEntry {
        create_entry_fixture(c, "private", Some(parent.id), Some(parent.id))
    }

    #[test]
    fn create_archived_entry_assigns_child_positions_append_only() {
        let c = conn();
        let r = create_entry_fixture(&c, "private", None, None);
        assert_eq!(position_of(&c, r.id), None);
        let a = child(&c, &r);
        let b = child(&c, &r);
        let c3 = child(&c, &r);
        assert_eq!(position_of(&c, a.id), Some(0));
        assert_eq!(position_of(&c, b.id), Some(1));
        assert_eq!(position_of(&c, c3.id), Some(2));
        let r2 = create_entry_fixture(&c, "private", None, None);
        let x = child(&c, &r2);
        assert_eq!(position_of(&c, x.id), Some(0));
        assert!(delete_entry(&c, &b.entry_uid).unwrap());
        let d = child(&c, &r);
        assert_eq!(position_of(&c, d.id), Some(3));
    }

    #[test]
    fn reorder_child_entries_rewrites_positions() {
        let c = conn();
        let r = create_entry_fixture(&c, "private", None, None);
        let a = child(&c, &r);
        let b = child(&c, &r);
        let c3 = child(&c, &r);
        let order = vec![
            c3.entry_uid.clone(),
            a.entry_uid.clone(),
            b.entry_uid.clone(),
        ];
        assert_eq!(
            reorder_child_entries(&c, &r.entry_uid, &order).unwrap(),
            ReorderChildrenOutcome::Reordered
        );
        assert_eq!(position_of(&c, c3.id), Some(0));
        assert_eq!(position_of(&c, a.id), Some(1));
        assert_eq!(position_of(&c, b.id), Some(2));
        let d = child(&c, &r);
        assert_eq!(position_of(&c, d.id), Some(3));
    }

    #[test]
    fn reorder_child_entries_rejects_mismatched_sets() {
        let c = conn();
        let r = create_entry_fixture(&c, "private", None, None);
        let a = child(&c, &r);
        let b = child(&c, &r);
        let r2 = create_entry_fixture(&c, "private", None, None);
        let x = child(&c, &r2);
        let (a_u, b_u) = (a.entry_uid.clone(), b.entry_uid.clone());
        let cases: Vec<Vec<String>> = vec![
            vec![a_u.clone()],
            vec![a_u.clone(), b_u.clone(), x.entry_uid.clone()],
            vec![a_u.clone(), b_u.clone(), r2.entry_uid.clone()],
            vec![a_u.clone(), a_u.clone()],
            vec![a_u.clone(), b_u.clone(), a_u.clone()],
            vec![],
        ];
        for case in cases {
            assert_eq!(
                reorder_child_entries(&c, &r.entry_uid, &case).unwrap(),
                ReorderChildrenOutcome::ChildSetMismatch,
                "{case:?}"
            );
            assert_eq!(position_of(&c, a.id), Some(0));
            assert_eq!(position_of(&c, b.id), Some(1));
        }
    }

    #[test]
    fn reorder_child_entries_unknown_parent() {
        let c = conn();
        assert_eq!(
            reorder_child_entries(&c, "entry_nope", &[]).unwrap(),
            ReorderChildrenOutcome::ParentNotFound
        );
    }

    #[test]
    fn initialize_schema_backfills_child_positions_once() {
        let c = conn();
        let r = create_entry_fixture(&c, "private", None, None);
        let a = child(&c, &r);
        let b = child(&c, &r);
        let c3 = child(&c, &r);
        c.execute(
            "UPDATE archived_entries SET archived_at = '2026-01-01T00:00:00Z' WHERE id = ?1",
            [b.id],
        )
        .unwrap();
        c.execute(
            "UPDATE archived_entries SET archived_at = '2026-01-02T00:00:00Z' WHERE id IN (?1, ?2)",
            [a.id, c3.id],
        )
        .unwrap();
        c.execute_batch(
            "PRAGMA user_version = 0;
             DROP INDEX idx_archived_entries_parent_position;
             ALTER TABLE archived_entries DROP COLUMN position;",
        )
        .unwrap();
        initialize_schema(&c).unwrap();
        assert_eq!(position_of(&c, b.id), Some(0));
        assert_eq!(position_of(&c, a.id), Some(1));
        assert_eq!(position_of(&c, c3.id), Some(2));
        assert_eq!(position_of(&c, r.id), None);

        let order = vec![
            a.entry_uid.clone(),
            b.entry_uid.clone(),
            c3.entry_uid.clone(),
        ];
        reorder_child_entries(&c, &r.entry_uid, &order).unwrap();
        initialize_schema(&c).unwrap();
        assert_eq!(position_of(&c, a.id), Some(0));
        assert_eq!(position_of(&c, b.id), Some(1));
        assert_eq!(position_of(&c, c3.id), Some(2));
    }

    fn test_blob(conn: &Connection, sha: &str, mime: &str) -> i64 {
        upsert_blob(
            conn,
            &BlobRecord {
                sha256: sha.to_string(),
                byte_size: 10,
                mime_type: Some(mime.to_string()),
                extension: None,
                raw_relpath: format!("raw/{sha}"),
            },
        )
        .unwrap()
    }

    fn test_artifact(
        conn: &Connection,
        entry_id: i64,
        role: &str,
        blob_id: Option<i64>,
        relpath: &str,
    ) -> i64 {
        add_entry_artifact(
            conn,
            &NewArtifact {
                entry_id,
                artifact_role: role.to_string(),
                storage_area: "raw".to_string(),
                relpath: relpath.to_string(),
                blob_id,
                logical_path: None,
                metadata_json: Some(format!("{{\"r\":\"{relpath}\"}}")),
            },
        )
        .unwrap()
    }

    #[test]
    fn entry_source_info_joins_canonical_url() {
        let conn = conn();
        let entry = create_entry_fixture(&conn, "private", None, None);
        let info = entry_source_info(&conn, &entry.entry_uid).unwrap().unwrap();
        assert_eq!(
            info,
            EntrySourceInfo {
                entry_id: entry.id,
                source_kind: "youtube".to_string(),
                entity_kind: "video".to_string(),
                canonical_url: Some("https://youtube.com/watch?v=video-1".to_string()),
            }
        );
        assert!(entry_source_info(&conn, "entry_missing").unwrap().is_none());
    }

    #[test]
    fn list_entry_artifacts_by_role_orders_by_id() {
        let conn = conn();
        let entry = create_entry_fixture(&conn, "private", None, None);
        let vtt = test_blob(&conn, "aa11", "text/vtt");
        let first = test_artifact(&conn, entry.id, "subtitle", Some(vtt), "raw/a/a/aa11.vtt");
        let _media = test_artifact(&conn, entry.id, "primary_media", None, "raw/m.mp4");
        let second = test_artifact(&conn, entry.id, "subtitle", None, "raw/b.srt");

        let rows = list_entry_artifacts_by_role(&conn, entry.id, "subtitle").unwrap();
        assert_eq!(
            rows,
            vec![
                RoleArtifact {
                    id: first,
                    relpath: "raw/a/a/aa11.vtt".to_string(),
                    mime_type: Some("text/vtt".to_string()),
                    metadata_json: Some("{\"r\":\"raw/a/a/aa11.vtt\"}".to_string()),
                },
                RoleArtifact {
                    id: second,
                    relpath: "raw/b.srt".to_string(),
                    mime_type: None,
                    metadata_json: Some("{\"r\":\"raw/b.srt\"}".to_string()),
                },
            ]
        );
        assert!(
            list_entry_artifacts_by_role(&conn, entry.id, "favicon")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn entry_has_artifact_blob_matches_role_and_blob() {
        let conn = conn();
        let entry = create_entry_fixture(&conn, "private", None, None);
        let other = create_entry_fixture(&conn, "private", None, None);
        let blob = test_blob(&conn, "bb22", "text/vtt");
        let unrelated = test_blob(&conn, "cc33", "text/vtt");
        test_artifact(&conn, entry.id, "subtitle", Some(blob), "raw/bb22.vtt");

        assert!(entry_has_artifact_blob(&conn, entry.id, "subtitle", blob).unwrap());
        assert!(!entry_has_artifact_blob(&conn, entry.id, "primary_media", blob).unwrap());
        assert!(!entry_has_artifact_blob(&conn, entry.id, "subtitle", unrelated).unwrap());
        assert!(!entry_has_artifact_blob(&conn, other.id, "subtitle", blob).unwrap());
    }

    #[test]
    fn update_entry_summary_input_sha256_updates_row() {
        let conn = conn();
        let entry = create_entry_fixture(&conn, "private", None, None);
        let uid = upsert_pending_entry_summary(
            &conn,
            entry.id,
            "codex_cli",
            None,
            "v1",
            "pending-subtitle-fetch",
        )
        .unwrap();
        let before = get_entry_summary_by_uid(&conn, &uid).unwrap().unwrap();

        let digest = "ab".repeat(32);
        update_entry_summary_input_sha256(&conn, &uid, &digest).unwrap();
        let after = get_entry_summary_by_uid(&conn, &uid).unwrap().unwrap();
        assert_eq!(after.input_sha256, digest);
        assert_eq!(after.status, "pending");
        assert!(after.updated_at >= before.updated_at);
    }

    #[test]
    fn entry_transcription_lifecycle_and_single_active_guard() {
        let conn = conn();
        let entry = create_entry_fixture(&conn, "private", None, None);

        let uid = try_insert_pending_entry_transcription(
            &conn,
            entry.id,
            "whisper",
            Some("ggml-base.bin"),
            Some("en"),
        )
        .unwrap()
        .unwrap();
        assert!(uid.starts_with("trn_"));

        // Second active attempt for the same entry is rejected.
        assert_eq!(
            try_insert_pending_entry_transcription(&conn, entry.id, "whisper", None, None).unwrap(),
            None
        );

        update_entry_transcription_status(&conn, &uid, "running", None).unwrap();
        assert_eq!(
            try_insert_pending_entry_transcription(&conn, entry.id, "whisper", None, None).unwrap(),
            None
        );

        let attempt = latest_entry_transcription_attempt(&conn, entry.id)
            .unwrap()
            .unwrap();
        assert_eq!(attempt.status, "running");

        update_entry_transcription_status(&conn, &uid, "completed", None).unwrap();
        let completed = latest_completed_entry_transcription(&conn, entry.id)
            .unwrap()
            .unwrap();
        assert_eq!(completed.transcription_uid, uid);
        assert!(completed.completed_at.is_some());
        assert_eq!(
            latest_entry_transcription_attempt(&conn, entry.id).unwrap(),
            None
        );

        // Once terminal, a new transcription can start; if it fails, it surfaces as the attempt.
        let retry = try_insert_pending_entry_transcription(
            &conn,
            entry.id,
            "phonon2",
            Some("phonon-2"),
            None,
        )
        .unwrap()
        .unwrap();
        update_entry_transcription_status(&conn, &retry, "failed", Some("boom")).unwrap();
        let failed_attempt = latest_entry_transcription_attempt(&conn, entry.id)
            .unwrap()
            .unwrap();
        assert_eq!(failed_attempt.transcription_uid, retry);
        assert_eq!(failed_attempt.error_text.as_deref(), Some("boom"));
        assert_eq!(
            latest_completed_entry_transcription(&conn, entry.id)
                .unwrap()
                .unwrap()
                .transcription_uid,
            uid
        );
    }

    #[test]
    fn fail_stalled_entry_transcriptions_marks_pending_and_running_failed() {
        let conn = conn();
        let entry = create_entry_fixture(&conn, "private", None, None);
        let uid = try_insert_pending_entry_transcription(&conn, entry.id, "whisper", None, None)
            .unwrap()
            .unwrap();
        assert_eq!(fail_stalled_entry_transcriptions(&conn).unwrap(), 1);
        let row = get_entry_transcription_by_uid(&conn, &uid)
            .unwrap()
            .unwrap();
        assert_eq!(row.status, "failed");
        assert_eq!(
            row.error_text.as_deref(),
            Some("Transcription was interrupted by a server restart.")
        );
    }
}
