//! Durable crawl state: the `crawl_*` tables, the crawl columns of `capture_jobs`, and the
//! row-level helpers the crawl engine (`crate::crawl`) builds its transactions from.
//!
//! Every table cascades from `crawl_sessions` (one row per crawl run, keyed by `run_uid`).
//! Times the engine compares (`lease_expires_at`, `next_ready_at`, `next_wakeup_at`) are
//! Unix milliseconds; `created_at`/`updated_at` are the usual RFC 3339 text timestamps.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use super::now_timestamp;

/// Creates the crawl tables and the additive `capture_jobs` columns. Idempotent.
pub(crate) fn initialize_crawl_schema(conn: &Connection) -> Result<()> {
    for column in [
        "crawl_state TEXT",
        "worker_lease_id TEXT",
        "worker_lease_epoch INTEGER NOT NULL DEFAULT 0",
        "lease_expires_at INTEGER",
    ] {
        // Fails only when the column already exists.
        let _ = conn.execute(&format!("ALTER TABLE capture_jobs ADD COLUMN {column}"), []);
    }
    conn.execute_batch(
        r#"
        CREATE INDEX IF NOT EXISTS idx_capture_jobs_crawl_state ON capture_jobs(crawl_state);

        CREATE TABLE IF NOT EXISTS crawl_sessions (
          run_uid TEXT PRIMARY KEY REFERENCES archive_runs(run_uid) ON DELETE CASCADE,
          job_uid TEXT NOT NULL UNIQUE,
          locator TEXT NOT NULL,
          root_entry_id INTEGER REFERENCES archived_entries(id) ON DELETE SET NULL,
          root_entry_uid TEXT,
          root_item_id INTEGER,
          preview_ready INTEGER NOT NULL DEFAULT 0,
          seed_url TEXT NOT NULL,
          seed_origin TEXT NOT NULL,
          seed_host TEXT NOT NULL,
          seed_prefix TEXT NOT NULL,
          scope_url TEXT,
          scope_mode TEXT NOT NULL CHECK (scope_mode IN ('prefix', 'host')),
          external_mode TEXT NOT NULL CHECK (external_mode IN ('off', 'prompt', 'preapprove_all')),
          max_depth INTEGER NOT NULL,
          max_pages INTEGER NOT NULL,
          max_pages_per_external_host INTEGER NOT NULL DEFAULT 30,
          global_slots_committed INTEGER NOT NULL DEFAULT 0,
          global_slots_queued INTEGER NOT NULL DEFAULT 0,
          include_files INTEGER NOT NULL DEFAULT 1,
          max_file_mib INTEGER NOT NULL DEFAULT 0,
          respect_robots INTEGER NOT NULL DEFAULT 1,
          capture_recipe_json TEXT NOT NULL,
          requires_browser_session INTEGER NOT NULL DEFAULT 0,
          needs_session_resupply INTEGER NOT NULL DEFAULT 0,
          finish_requested INTEGER NOT NULL DEFAULT 0,
          stop_reason TEXT,
          progress_json TEXT NOT NULL DEFAULT '{}',
          policy_version INTEGER NOT NULL DEFAULT 1,
          data_revision INTEGER NOT NULL DEFAULT 1,
          classifier_revision INTEGER NOT NULL DEFAULT 1,
          next_discovery_ordinal INTEGER NOT NULL DEFAULT 1,
          next_item_ordinal INTEGER NOT NULL DEFAULT 1,
          node_count INTEGER NOT NULL DEFAULT 0,
          edge_count INTEGER NOT NULL DEFAULT 0,
          context_bytes_used INTEGER NOT NULL DEFAULT 0,
          context_capped INTEGER NOT NULL DEFAULT 0,
          discovery_nodes_capped INTEGER NOT NULL DEFAULT 0,
          dropped_nodes_count INTEGER NOT NULL DEFAULT 0,
          discovery_edges_capped INTEGER NOT NULL DEFAULT 0,
          dropped_edges_count INTEGER NOT NULL DEFAULT 0,
          classifier_enabled INTEGER NOT NULL DEFAULT 0,
          classifier_provider TEXT,
          classifier_model TEXT,
          classifier_calls_used INTEGER NOT NULL DEFAULT 0,
          classifier_auto_candidates_used INTEGER NOT NULL DEFAULT 0,
          next_wakeup_at INTEGER,
          created_at TEXT NOT NULL,
          updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS crawl_nodes (
          id INTEGER PRIMARY KEY,
          run_uid TEXT NOT NULL REFERENCES crawl_sessions(run_uid) ON DELETE CASCADE,
          request_key TEXT NOT NULL,
          page_key TEXT NOT NULL,
          fetch_url TEXT NOT NULL,
          final_url TEXT,
          exact_origin TEXT NOT NULL,
          normalized_host TEXT NOT NULL,
          scope_bucket TEXT NOT NULL CHECK (scope_bucket IN ('in_scope','same_host_out_of_prefix','external_host')),
          entity_hint TEXT NOT NULL DEFAULT 'page' CHECK (entity_hint IN ('page','file')),
          primary_parent_node_id INTEGER REFERENCES crawl_nodes(id),
          discovery_ordinal INTEGER NOT NULL,
          first_discovered_depth INTEGER NOT NULL,
          crawled_depth INTEGER,
          acquisition_state TEXT NOT NULL CHECK (acquisition_state IN (
            'unfetched','queued','in_progress','saved','deduped_saved','failed','redirected')),
          review_state TEXT NOT NULL CHECK (review_state IN (
            'auto','pending_review','approved','denied','finished_skipped','cancelled_skipped')),
          skip_reason TEXT,
          expansion_denied_version INTEGER,
          denied_by_command TEXT,
          budget_reserved INTEGER NOT NULL DEFAULT 0,
          network_attempts INTEGER NOT NULL DEFAULT 0,
          omitted_links_count INTEGER NOT NULL DEFAULT 0,
          depth_capped_children INTEGER NOT NULL DEFAULT 0,
          produced_entry_id INTEGER REFERENCES archived_entries(id) ON DELETE SET NULL,
          -- Run item of the acquisition in progress (settled on restart/lease takeover).
          active_item_id INTEGER,
          alias_of_node_id INTEGER REFERENCES crawl_nodes(id),
          redirect_target_node_id INTEGER REFERENCES crawl_nodes(id),
          error_text TEXT,
          classifier_verdict TEXT NOT NULL DEFAULT 'unclassified' CHECK (
            classifier_verdict IN ('unclassified','recommended','maybe','skip','error')),
          classifier_source TEXT CHECK (classifier_source IN ('heuristic','llm')),
          classifier_reason TEXT,
          classifier_model TEXT,
          created_at TEXT NOT NULL,
          updated_at TEXT NOT NULL,
          UNIQUE(run_uid, request_key)
        );
        CREATE INDEX IF NOT EXISTS idx_crawl_nodes_page_key ON crawl_nodes(run_uid, page_key);
        CREATE INDEX IF NOT EXISTS idx_crawl_nodes_acquisition
          ON crawl_nodes(run_uid, acquisition_state, normalized_host, discovery_ordinal);
        CREATE INDEX IF NOT EXISTS idx_crawl_nodes_parent
          ON crawl_nodes(run_uid, primary_parent_node_id, scope_bucket, normalized_host, discovery_ordinal);
        CREATE INDEX IF NOT EXISTS idx_crawl_nodes_review
          ON crawl_nodes(run_uid, review_state, classifier_verdict, normalized_host);
        CREATE INDEX IF NOT EXISTS idx_crawl_nodes_entry ON crawl_nodes(produced_entry_id);

        CREATE TABLE IF NOT EXISTS crawl_node_grants (
          run_uid TEXT NOT NULL REFERENCES crawl_sessions(run_uid) ON DELETE CASCADE,
          node_id INTEGER NOT NULL REFERENCES crawl_nodes(id) ON DELETE CASCADE,
          grant_mode TEXT NOT NULL CHECK (grant_mode IN (
            'fetch_only','in_scope_crawl','same_host_branch','prefix_branch','branch_all_external')),
          scope_key TEXT NOT NULL DEFAULT '',
          branch_root_node_id INTEGER NOT NULL DEFAULT 0,
          min_depth INTEGER NOT NULL,
          policy_version INTEGER NOT NULL,
          -- 'root' (seed, approval or policy; survives recomputation) or 'derived' (propagated).
          origin TEXT NOT NULL DEFAULT 'derived',
          command_id TEXT,
          PRIMARY KEY (run_uid, node_id, grant_mode, scope_key, branch_root_node_id)
        );
        CREATE INDEX IF NOT EXISTS idx_crawl_node_grants_node
          ON crawl_node_grants(run_uid, node_id, min_depth);

        CREATE TABLE IF NOT EXISTS crawl_edges (
          id INTEGER PRIMARY KEY,
          run_uid TEXT NOT NULL REFERENCES crawl_sessions(run_uid) ON DELETE CASCADE,
          from_node_id INTEGER NOT NULL REFERENCES crawl_nodes(id) ON DELETE CASCADE,
          to_node_id INTEGER NOT NULL REFERENCES crawl_nodes(id) ON DELETE CASCADE,
          edge_kind TEXT NOT NULL CHECK (edge_kind IN ('link','redirect')),
          raw_href TEXT NOT NULL,
          target_origin TEXT NOT NULL,
          anchor_text TEXT,
          context_snippet TEXT,
          dom_zone TEXT NOT NULL DEFAULT 'unknown' CHECK (dom_zone IN ('main','article','nav','footer','aside','unknown')),
          created_at TEXT NOT NULL,
          UNIQUE(run_uid, from_node_id, to_node_id, edge_kind)
        );
        CREATE INDEX IF NOT EXISTS idx_crawl_edges_to ON crawl_edges(run_uid, to_node_id);
        CREATE INDEX IF NOT EXISTS idx_crawl_edges_from ON crawl_edges(run_uid, from_node_id);

        CREATE TABLE IF NOT EXISTS crawl_policies (
          id INTEGER PRIMARY KEY,
          run_uid TEXT NOT NULL REFERENCES crawl_sessions(run_uid) ON DELETE CASCADE,
          policy_version INTEGER NOT NULL,
          source_scope_kind TEXT NOT NULL CHECK (source_scope_kind IN ('job_wide','branch_subtree','node_direct')),
          source_node_id INTEGER REFERENCES crawl_nodes(id),
          target_scope_kind TEXT NOT NULL CHECK (target_scope_kind IN ('node','host','prefix','scope_bucket','all_external')),
          target_value TEXT,
          action TEXT NOT NULL CHECK (action IN ('approve_page','approve_site_branch','approve_prefix_branch','approve_all_external','deny')),
          applies_to TEXT NOT NULL CHECK (applies_to IN ('existing_pending','future_and_pending','explicit_override')),
          reverted_by_version INTEGER,
          command_id TEXT,
          created_by TEXT,
          created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_crawl_policies_run ON crawl_policies(run_uid, action);

        CREATE TABLE IF NOT EXISTS crawl_origin_state (
          run_uid TEXT NOT NULL REFERENCES crawl_sessions(run_uid) ON DELETE CASCADE,
          exact_origin TEXT NOT NULL,
          robots_status TEXT,
          robots_body TEXT,
          robots_fetched_at TEXT,
          crawl_delay_ms INTEGER NOT NULL DEFAULT 1000,
          next_ready_at INTEGER,
          PRIMARY KEY (run_uid, exact_origin)
        );

        CREATE TABLE IF NOT EXISTS crawl_host_budget (
          run_uid TEXT NOT NULL REFERENCES crawl_sessions(run_uid) ON DELETE CASCADE,
          normalized_host TEXT NOT NULL,
          slots_committed INTEGER NOT NULL DEFAULT 0,
          slots_queued INTEGER NOT NULL DEFAULT 0,
          PRIMARY KEY (run_uid, normalized_host)
        );

        CREATE TABLE IF NOT EXISTS crawl_commands (
          run_uid TEXT NOT NULL REFERENCES crawl_sessions(run_uid) ON DELETE CASCADE,
          client_command_id TEXT NOT NULL,
          actor_uid TEXT NOT NULL,
          action TEXT NOT NULL,
          request_hash TEXT NOT NULL,
          policy_version_result INTEGER NOT NULL,
          undo_payload_json TEXT,
          undone_by TEXT,
          response_json TEXT NOT NULL,
          created_at TEXT NOT NULL,
          PRIMARY KEY (run_uid, client_command_id)
        );

        CREATE TABLE IF NOT EXISTS crawl_classifier_cache (
          cache_key TEXT PRIMARY KEY,
          verdict TEXT NOT NULL,
          reason TEXT,
          model TEXT,
          created_at TEXT NOT NULL
        );
        "#,
    )?;
    // Additive columns of tables created by earlier builds. Fails only when present.
    let _ = conn.execute(
        "ALTER TABLE crawl_nodes ADD COLUMN active_item_id INTEGER",
        [],
    );
    Ok(())
}

/// Current time in Unix milliseconds.
pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// One `crawl_sessions` row plus the id of its run.
#[derive(Debug, Clone)]
pub(crate) struct SessionRow {
    pub run_uid: String,
    pub run_id: i64,
    pub job_uid: String,
    pub locator: String,
    pub root_entry_id: Option<i64>,
    pub root_entry_uid: Option<String>,
    pub root_item_id: Option<i64>,
    pub preview_ready: bool,
    pub seed_url: String,
    pub seed_origin: String,
    pub seed_host: String,
    pub seed_prefix: String,
    pub scope_url: Option<String>,
    pub scope_mode: String,
    pub external_mode: String,
    pub max_depth: i64,
    pub max_pages: i64,
    pub max_pages_per_external_host: i64,
    pub global_slots_committed: i64,
    pub include_files: bool,
    pub max_file_mib: i64,
    pub respect_robots: bool,
    pub capture_recipe_json: String,
    pub requires_browser_session: bool,
    pub needs_session_resupply: bool,
    pub finish_requested: bool,
    pub progress_json: String,
    pub policy_version: i64,
    pub data_revision: i64,
    pub classifier_revision: i64,
    pub context_capped: bool,
    pub discovery_nodes_capped: bool,
    pub discovery_edges_capped: bool,
    pub classifier_enabled: bool,
    pub classifier_calls_used: i64,
    pub classifier_auto_candidates_used: i64,
}

const SESSION_COLUMNS: &str = "s.run_uid, r.id, s.job_uid, s.locator, s.root_entry_id, s.root_entry_uid, \
     s.root_item_id, s.preview_ready, s.seed_url, s.seed_origin, s.seed_host, s.seed_prefix, s.scope_url, \
     s.scope_mode, s.external_mode, s.max_depth, s.max_pages, s.max_pages_per_external_host, \
     s.global_slots_committed, s.include_files, s.max_file_mib, s.respect_robots, s.capture_recipe_json, \
     s.requires_browser_session, s.needs_session_resupply, s.finish_requested, \
     s.progress_json, s.policy_version, s.data_revision, s.classifier_revision, \
     s.context_capped, s.discovery_nodes_capped, \
     s.discovery_edges_capped, s.classifier_enabled, s.classifier_calls_used, \
     s.classifier_auto_candidates_used";

fn session_from_row(r: &rusqlite::Row) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        run_uid: r.get(0)?,
        run_id: r.get(1)?,
        job_uid: r.get(2)?,
        locator: r.get(3)?,
        root_entry_id: r.get(4)?,
        root_entry_uid: r.get(5)?,
        root_item_id: r.get(6)?,
        preview_ready: r.get(7)?,
        seed_url: r.get(8)?,
        seed_origin: r.get(9)?,
        seed_host: r.get(10)?,
        seed_prefix: r.get(11)?,
        scope_url: r.get(12)?,
        scope_mode: r.get(13)?,
        external_mode: r.get(14)?,
        max_depth: r.get(15)?,
        max_pages: r.get(16)?,
        max_pages_per_external_host: r.get(17)?,
        global_slots_committed: r.get(18)?,
        include_files: r.get(19)?,
        max_file_mib: r.get(20)?,
        respect_robots: r.get(21)?,
        capture_recipe_json: r.get(22)?,
        requires_browser_session: r.get(23)?,
        needs_session_resupply: r.get(24)?,
        finish_requested: r.get(25)?,
        progress_json: r.get(26)?,
        policy_version: r.get(27)?,
        data_revision: r.get(28)?,
        classifier_revision: r.get(29)?,
        context_capped: r.get(30)?,
        discovery_nodes_capped: r.get(31)?,
        discovery_edges_capped: r.get(32)?,
        classifier_enabled: r.get(33)?,
        classifier_calls_used: r.get(34)?,
        classifier_auto_candidates_used: r.get(35)?,
    })
}

pub(crate) fn session_by_job(conn: &Connection, job_uid: &str) -> Result<Option<SessionRow>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {SESSION_COLUMNS} FROM crawl_sessions s \
                 JOIN archive_runs r ON r.run_uid = s.run_uid WHERE s.job_uid = ?1"
            ),
            [job_uid],
            session_from_row,
        )
        .optional()?)
}

/// `status` and `crawl_state` of a crawl job.
#[derive(Debug, Clone)]
pub(crate) struct JobCrawlState {
    pub status: String,
    pub crawl_state: Option<String>,
}

pub(crate) fn job_crawl_state(conn: &Connection, job_uid: &str) -> Result<Option<JobCrawlState>> {
    Ok(conn
        .query_row(
            "SELECT status, crawl_state FROM capture_jobs WHERE job_uid = ?1",
            [job_uid],
            |r| {
                Ok(JobCrawlState {
                    status: r.get(0)?,
                    crawl_state: r.get(1)?,
                })
            },
        )
        .optional()?)
}

/// One `crawl_nodes` row (the columns the engine and read models use).
#[derive(Debug, Clone)]
pub(crate) struct NodeRow {
    pub id: i64,
    pub request_key: String,
    pub fetch_url: String,
    pub final_url: Option<String>,
    pub exact_origin: String,
    pub normalized_host: String,
    pub scope_bucket: String,
    pub entity_hint: String,
    pub primary_parent_node_id: Option<i64>,
    pub discovery_ordinal: i64,
    pub first_discovered_depth: i64,
    pub acquisition_state: String,
    pub review_state: String,
    pub skip_reason: Option<String>,
    pub expansion_denied_version: Option<i64>,
    pub budget_reserved: bool,
    pub network_attempts: i64,
    pub omitted_links_count: i64,
    pub depth_capped_children: i64,
    pub produced_entry_id: Option<i64>,
    pub error_text: Option<String>,
    pub classifier_verdict: String,
    pub classifier_source: Option<String>,
    pub classifier_reason: Option<String>,
}

pub(crate) const NODE_COLUMNS: &str = "n.id, n.request_key, n.fetch_url, n.final_url, \
     n.exact_origin, n.normalized_host, n.scope_bucket, n.entity_hint, n.primary_parent_node_id, \
     n.discovery_ordinal, n.first_discovered_depth, n.acquisition_state, n.review_state, \
     n.skip_reason, n.expansion_denied_version, n.budget_reserved, n.network_attempts, \
     n.omitted_links_count, n.depth_capped_children, n.produced_entry_id, \
     n.error_text, n.classifier_verdict, n.classifier_source, \
     n.classifier_reason";

pub(crate) fn node_from_row(r: &rusqlite::Row) -> rusqlite::Result<NodeRow> {
    Ok(NodeRow {
        id: r.get(0)?,
        request_key: r.get(1)?,
        fetch_url: r.get(2)?,
        final_url: r.get(3)?,
        exact_origin: r.get(4)?,
        normalized_host: r.get(5)?,
        scope_bucket: r.get(6)?,
        entity_hint: r.get(7)?,
        primary_parent_node_id: r.get(8)?,
        discovery_ordinal: r.get(9)?,
        first_discovered_depth: r.get(10)?,
        acquisition_state: r.get(11)?,
        review_state: r.get(12)?,
        skip_reason: r.get(13)?,
        expansion_denied_version: r.get(14)?,
        budget_reserved: r.get(15)?,
        network_attempts: r.get(16)?,
        omitted_links_count: r.get(17)?,
        depth_capped_children: r.get(18)?,
        produced_entry_id: r.get(19)?,
        error_text: r.get(20)?,
        classifier_verdict: r.get(21)?,
        classifier_source: r.get(22)?,
        classifier_reason: r.get(23)?,
    })
}

pub(crate) fn node_by_id(conn: &Connection, run_uid: &str, id: i64) -> Result<Option<NodeRow>> {
    Ok(conn
        .query_row(
            &format!("SELECT {NODE_COLUMNS} FROM crawl_nodes n WHERE n.run_uid = ?1 AND n.id = ?2"),
            params![run_uid, id],
            node_from_row,
        )
        .optional()?)
}

pub(crate) fn node_by_request_key(
    conn: &Connection,
    run_uid: &str,
    request_key: &str,
) -> Result<Option<NodeRow>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {NODE_COLUMNS} FROM crawl_nodes n WHERE n.run_uid = ?1 AND n.request_key = ?2"
            ),
            params![run_uid, request_key],
            node_from_row,
        )
        .optional()?)
}

/// Nodes matching `where_sql` (which may reference `n.` and `?1` = run_uid).
pub(crate) fn nodes_where(
    conn: &Connection,
    run_uid: &str,
    where_sql: &str,
) -> Result<Vec<NodeRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {NODE_COLUMNS} FROM crawl_nodes n WHERE n.run_uid = ?1 AND ({where_sql}) \
         ORDER BY n.discovery_ordinal"
    ))?;
    let rows = stmt
        .query_map([run_uid], node_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Fields of a node being inserted.
pub(crate) struct NewNode<'a> {
    pub request_key: &'a str,
    pub page_key: &'a str,
    pub fetch_url: &'a str,
    pub exact_origin: &'a str,
    pub normalized_host: &'a str,
    pub scope_bucket: &'a str,
    pub entity_hint: &'a str,
    pub primary_parent_node_id: Option<i64>,
    pub depth: i64,
    pub acquisition_state: &'a str,
    pub review_state: &'a str,
    pub skip_reason: Option<&'a str>,
}

/// Inserts a node with the session's next discovery ordinal. Returns its id.
pub(crate) fn insert_node(conn: &Connection, run_uid: &str, node: &NewNode) -> Result<i64> {
    let now = now_timestamp();
    conn.execute(
        "INSERT INTO crawl_nodes (run_uid, request_key, page_key, fetch_url, exact_origin, normalized_host, \
           scope_bucket, entity_hint, primary_parent_node_id, discovery_ordinal, first_discovered_depth, \
           acquisition_state, review_state, skip_reason, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, \
           (SELECT next_discovery_ordinal FROM crawl_sessions WHERE run_uid = ?1), ?10, ?11, ?12, ?13, ?14, ?14)",
        params![
            run_uid,
            node.request_key,
            node.page_key,
            node.fetch_url,
            node.exact_origin,
            node.normalized_host,
            node.scope_bucket,
            node.entity_hint,
            node.primary_parent_node_id,
            node.depth,
            node.acquisition_state,
            node.review_state,
            node.skip_reason,
            now,
        ],
    )?;
    let id = conn.last_insert_rowid();
    conn.execute(
        "UPDATE crawl_sessions SET next_discovery_ordinal = next_discovery_ordinal + 1, \
         node_count = node_count + 1 WHERE run_uid = ?1",
        [run_uid],
    )?;
    Ok(id)
}

/// One grant row.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct GrantRow {
    pub node_id: i64,
    pub mode: String,
    pub scope_key: String,
    pub branch_root: i64,
    pub min_depth: i64,
}

pub(crate) fn grants_of(conn: &Connection, run_uid: &str, node_id: i64) -> Result<Vec<GrantRow>> {
    let mut stmt = conn.prepare_cached(
        "SELECT node_id, grant_mode, scope_key, branch_root_node_id, min_depth \
         FROM crawl_node_grants WHERE run_uid = ?1 AND node_id = ?2 ORDER BY min_depth, grant_mode",
    )?;
    let rows = stmt
        .query_map(params![run_uid, node_id], |r| {
            Ok(GrantRow {
                node_id: r.get(0)?,
                mode: r.get(1)?,
                scope_key: r.get(2)?,
                branch_root: r.get(3)?,
                min_depth: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Inserts or deepens-to-shallower a grant. Returns `true` when the row is new or its
/// depth decreased (the grant gives more authority than before).
pub(crate) fn upsert_grant(
    conn: &Connection,
    run_uid: &str,
    grant: &GrantRow,
    policy_version: i64,
    origin: &str,
    command_id: Option<&str>,
) -> Result<bool> {
    let existing: Option<i64> = conn
        .query_row(
            "SELECT min_depth FROM crawl_node_grants WHERE run_uid = ?1 AND node_id = ?2 \
             AND grant_mode = ?3 AND scope_key = ?4 AND branch_root_node_id = ?5",
            params![
                run_uid,
                grant.node_id,
                grant.mode,
                grant.scope_key,
                grant.branch_root
            ],
            |r| r.get(0),
        )
        .optional()?;
    match existing {
        Some(depth) if depth <= grant.min_depth => {
            if origin == "root" {
                // A root grant survives recomputation even when a derived copy existed.
                conn.execute(
                    "UPDATE crawl_node_grants SET origin = 'root', \
                     command_id = COALESCE(command_id, ?6) WHERE run_uid = ?1 AND node_id = ?2 \
                     AND grant_mode = ?3 AND scope_key = ?4 AND branch_root_node_id = ?5",
                    params![
                        run_uid,
                        grant.node_id,
                        grant.mode,
                        grant.scope_key,
                        grant.branch_root,
                        command_id
                    ],
                )?;
            }
            Ok(false)
        }
        Some(_) => {
            conn.execute(
                "UPDATE crawl_node_grants SET min_depth = ?6, policy_version = ?7, \
                 origin = CASE WHEN ?8 = 'root' THEN 'root' ELSE origin END, \
                 command_id = COALESCE(?9, command_id) \
                 WHERE run_uid = ?1 AND node_id = ?2 AND grant_mode = ?3 AND scope_key = ?4 \
                 AND branch_root_node_id = ?5",
                params![
                    run_uid,
                    grant.node_id,
                    grant.mode,
                    grant.scope_key,
                    grant.branch_root,
                    grant.min_depth,
                    policy_version,
                    origin,
                    command_id
                ],
            )?;
            Ok(true)
        }
        None => {
            conn.execute(
                "INSERT INTO crawl_node_grants (run_uid, node_id, grant_mode, scope_key, \
                 branch_root_node_id, min_depth, policy_version, origin, command_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    run_uid,
                    grant.node_id,
                    grant.mode,
                    grant.scope_key,
                    grant.branch_root,
                    grant.min_depth,
                    policy_version,
                    origin,
                    command_id
                ],
            )?;
            Ok(true)
        }
    }
}

/// Changes a host's queued-slot count by `delta`.
pub(crate) fn adjust_host_queued(
    conn: &Connection,
    run_uid: &str,
    host: &str,
    delta: i64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO crawl_host_budget (run_uid, normalized_host, slots_queued) VALUES (?1, ?2, MAX(?3, 0)) \
         ON CONFLICT(run_uid, normalized_host) DO UPDATE SET slots_queued = MAX(slots_queued + ?3, 0)",
        params![run_uid, host, delta],
    )?;
    Ok(())
}

/// Moves one slot of `host` from queued to committed.
pub(crate) fn commit_host_slot(conn: &Connection, run_uid: &str, host: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO crawl_host_budget (run_uid, normalized_host, slots_committed) VALUES (?1, ?2, 1) \
         ON CONFLICT(run_uid, normalized_host) DO UPDATE SET \
         slots_committed = slots_committed + 1, slots_queued = MAX(slots_queued - 1, 0)",
        params![run_uid, host],
    )?;
    Ok(())
}

/// `(committed, queued)` slots of `host`.
pub(crate) fn host_slots(conn: &Connection, run_uid: &str, host: &str) -> Result<(i64, i64)> {
    Ok(conn
        .query_row(
            "SELECT slots_committed, slots_queued FROM crawl_host_budget \
             WHERE run_uid = ?1 AND normalized_host = ?2",
            params![run_uid, host],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .unwrap_or((0, 0)))
}

/// Bumps the data revision (and optionally the policy version) of a session.
pub(crate) fn bump_revisions(conn: &Connection, run_uid: &str, policy: bool) -> Result<()> {
    conn.execute(
        "UPDATE crawl_sessions SET data_revision = data_revision + 1, \
         policy_version = policy_version + ?2, updated_at = ?3 WHERE run_uid = ?1",
        params![run_uid, i64::from(policy), now_timestamp()],
    )?;
    Ok(())
}

/// Per-state node counts of a run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct CrawlCounts {
    pub saved: i64,
    pub pending_review: i64,
    pub queued: i64,
    pub in_progress: i64,
    pub denied: i64,
    pub depth_capped: i64,
    pub failed: i64,
    pub skipped: i64,
    pub discovered: i64,
}

pub(crate) fn counts(conn: &Connection, run_uid: &str) -> Result<CrawlCounts> {
    Ok(conn.query_row(
        "SELECT \
           COALESCE(SUM(acquisition_state IN ('saved','deduped_saved') AND alias_of_node_id IS NULL), 0), \
           COALESCE(SUM(review_state = 'pending_review' AND acquisition_state = 'unfetched'), 0), \
           COALESCE(SUM(acquisition_state = 'queued'), 0), \
           COALESCE(SUM(acquisition_state = 'in_progress'), 0), \
           COALESCE(SUM(review_state = 'denied'), 0), \
           COALESCE(SUM(skip_reason = 'depth_capped'), 0), \
           COALESCE(SUM(acquisition_state = 'failed'), 0), \
           COALESCE(SUM(review_state IN ('finished_skipped','cancelled_skipped') \
             OR (acquisition_state IN ('unfetched','redirected') AND skip_reason IS NOT NULL \
                 AND skip_reason NOT IN ('depth_capped','host_budget','branch_denied','denied'))), 0), \
           COUNT(*) \
         FROM crawl_nodes WHERE run_uid = ?1",
        [run_uid],
        |r| {
            Ok(CrawlCounts {
                saved: r.get(0)?,
                pending_review: r.get(1)?,
                queued: r.get(2)?,
                in_progress: r.get(3)?,
                denied: r.get(4)?,
                depth_capped: r.get(5)?,
                failed: r.get(6)?,
                skipped: r.get(7)?,
                discovered: r.get(8)?,
            })
        },
    )?)
}
