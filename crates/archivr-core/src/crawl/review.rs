//! Crawl review: read models (tree, review queue, node detail, job view) and the single
//! idempotent decision command. The HTTP layer authorizes the caller and passes these through.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;

use anyhow::{Context, Result, bail};
use reqwest::Url;
use rusqlite::{
    Connection, OptionalExtension, TransactionBehavior, params, params_from_iter,
    types::Value as SqlValue,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha3::{Digest, Sha3_256};

use super::{classify, grants, url};
use crate::database::{
    self,
    crawl_store::{self as store, NodeRow, SessionRow},
};

const MAX_NODES_PAGE: u32 = 200;
const MAX_HOSTS_PAGE: u32 = 100;
const DEFAULT_PAGE: u32 = 50;
const MAX_COMMAND_NODES: usize = 200;
const MAX_SOURCES: i64 = 5;
const REVIEW_STATES: &[&str] = &[
    "auto",
    "pending_review",
    "approved",
    "denied",
    "finished_skipped",
    "cancelled_skipped",
];
const SCOPE_BUCKETS: &[&str] = &["in_scope", "same_host_out_of_prefix", "external_host"];
const VERDICTS: &[&str] = &["unclassified", "recommended", "maybe", "skip", "error"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revisions {
    pub data: i64,
    pub policy: i64,
    pub classifier: i64,
}

impl From<&SessionRow> for Revisions {
    fn from(s: &SessionRow) -> Self {
        Self {
            data: s.data_revision,
            policy: s.policy_version,
            classifier: s.classifier_revision,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct NodeSummary {
    pub id: i64,
    /// Immutable primary parent (`None` only for the seed).
    pub parent_id: Option<i64>,
    pub url: String,
    pub label: String,
    pub host: String,
    pub scope_bucket: String,
    pub entity_hint: String,
    pub depth: i64,
    pub hops_left: i64,
    pub acquisition_state: String,
    pub review_state: String,
    pub skip_reason: Option<String>,
    pub child_count: i64,
    pub verdict: String,
    pub verdict_source: Option<String>,
    pub entry_uid: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TreeQuery {
    pub parent: Option<i64>,
    pub node_limit: Option<u32>,
    pub host_limit: Option<u32>,
    pub node_cursor: Option<String>,
    pub host_cursor: Option<String>,
    pub host_q: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NodesQuery {
    pub parent: Option<i64>,
    pub host: Option<String>,
    pub review_state: Option<String>,
    pub scope_bucket: Option<String>,
    pub verdict: Option<String>,
    pub q: Option<String>,
    pub sort: Option<String>,
    pub limit: Option<u32>,
    pub cursor: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct NodesPage {
    pub total: i64,
    pub nodes: Vec<NodeSummary>,
    pub next_cursor: Option<String>,
    pub revisions: Revisions,
}

#[derive(Debug, Serialize)]
pub struct NodeBucket {
    pub total: i64,
    pub nodes: Vec<NodeSummary>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct HostCluster {
    pub host: String,
    pub count: i64,
    pub recommended: i64,
    pub pending: i64,
    pub queued: i64,
    pub saved: i64,
    pub denied: i64,
}

#[derive(Debug, Serialize)]
pub struct ExternalBucket {
    pub total_hosts: i64,
    pub total_urls: i64,
    pub hosts: Vec<HostCluster>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct DepthCapped {
    pub count: i64,
}

#[derive(Debug, Serialize)]
pub struct TreeView {
    pub parent: NodeSummary,
    pub lineage: Vec<NodeSummary>,
    pub in_scope: NodeBucket,
    pub outside_prefix: NodeBucket,
    pub external: ExternalBucket,
    pub depth_capped: DepthCapped,
    pub revisions: Revisions,
}

#[derive(Debug, Serialize)]
pub struct NodeSource {
    pub from: NodeSummary,
    pub edge_kind: String,
    pub anchor_text: Option<String>,
    pub context_snippet: Option<String>,
    pub dom_zone: String,
}

#[derive(Debug, Serialize)]
pub struct GrantView {
    pub mode: String,
    pub scope_key: String,
    pub branch_root_id: i64,
    pub min_depth: i64,
}

#[derive(Debug, Serialize)]
pub struct Preview {
    pub entry_uid: String,
}

#[derive(Debug, Serialize)]
pub struct NodeDetail {
    #[serde(flatten)]
    pub summary: NodeSummary,
    pub fetch_url: String,
    pub exact_origin: String,
    pub primary_parent: Option<NodeSummary>,
    pub sources: Vec<NodeSource>,
    pub also_linked_from: i64,
    pub grants: Vec<GrantView>,
    pub policy_note: String,
    pub classifier_reason: Option<String>,
    pub error_text: Option<String>,
    pub omitted_links_count: i64,
    pub depth_capped_children: i64,
    pub preview: Option<Preview>,
}

#[derive(Debug, Serialize)]
pub struct ClassifierView {
    pub enabled: bool,
    pub calls_used: i64,
    pub calls_cap: i64,
    pub auto_candidates_used: i64,
}

#[derive(Debug, Serialize)]
pub struct CrawlJobView {
    pub state: String,
    pub external_mode: String,
    pub seed_url: String,
    pub scope: String,
    pub scope_url: Option<String>,
    pub max_depth: i64,
    pub max_pages: i64,
    pub max_pages_per_external_host: i64,
    pub respect_robots: bool,
    pub counts: store::CrawlCounts,
    pub global_slots_used: i64,
    pub root_entry_uid: Option<String>,
    pub preview_ready: bool,
    pub needs_session_resupply: bool,
    pub discovery_capped: bool,
    pub context_capped: bool,
    pub classifier: ClassifierView,
    pub revisions: Revisions,
}

fn session(conn: &Connection, job_uid: &str) -> Result<SessionRow> {
    store::session_by_job(conn, job_uid)?.context("Crawl not found")
}

fn page_limit(value: Option<u32>, max: u32) -> Result<usize> {
    let n = value.unwrap_or(DEFAULT_PAGE.min(max));
    if n == 0 || n > max {
        bail!("Page limit must be between 1 and {max}");
    }
    Ok(n as usize)
}

/// In scope: path relative to the scope prefix; same host: path; external: `host/path`.
fn label(n: &NodeRow, s: &SessionRow) -> String {
    let Ok(parsed) = Url::parse(&n.fetch_url) else {
        return n.fetch_url.clone();
    };
    let path = match parsed.query() {
        Some(q) => format!("{}?{q}", parsed.path()),
        None => parsed.path().to_string(),
    };
    match n.scope_bucket.as_str() {
        "in_scope" => {
            let relative = path
                .strip_prefix(&s.seed_prefix)
                .unwrap_or(&path)
                .trim_start_matches('/');
            // The scope's own directory (usually the start page) has no relative path.
            if relative.is_empty() {
                path
            } else {
                relative.to_string()
            }
        }
        "same_host_out_of_prefix" => path,
        _ => format!("{}{path}", n.normalized_host),
    }
}

fn summary(conn: &Connection, s: &SessionRow, n: &NodeRow) -> Result<NodeSummary> {
    let (depth, child_count, entry_uid): (i64, i64, Option<String>) = conn
        .prepare_cached(
            "SELECT COALESCE((SELECT MIN(min_depth) FROM crawl_node_grants \
               WHERE run_uid = ?1 AND node_id = ?2), ?3), \
             (SELECT COUNT(*) FROM crawl_nodes WHERE run_uid = ?1 AND primary_parent_node_id = ?2), \
             (SELECT entry_uid FROM archived_entries WHERE id = ?4)",
        )?
        .query_row(
            params![s.run_uid, n.id, n.first_discovered_depth, n.produced_entry_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
    Ok(NodeSummary {
        id: n.id,
        parent_id: n.primary_parent_node_id,
        url: n.fetch_url.clone(),
        label: label(n, s),
        host: n.normalized_host.clone(),
        scope_bucket: n.scope_bucket.clone(),
        entity_hint: n.entity_hint.clone(),
        depth,
        hops_left: (s.max_depth - depth).max(0),
        acquisition_state: n.acquisition_state.clone(),
        review_state: n.review_state.clone(),
        skip_reason: n.skip_reason.clone(),
        child_count,
        verdict: n.classifier_verdict.clone(),
        verdict_source: n.classifier_source.clone(),
        entry_uid,
    })
}

fn summary_by_id(conn: &Connection, s: &SessionRow, id: i64) -> Result<Option<NodeSummary>> {
    store::node_by_id(conn, &s.run_uid, id)?
        .map(|n| summary(conn, s, &n))
        .transpose()
}

fn summaries(conn: &Connection, s: &SessionRow, rows: &[NodeRow]) -> Result<Vec<NodeSummary>> {
    rows.iter().map(|n| summary(conn, s, n)).collect()
}

/// A keyset position in one ordered list.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Position {
    ordinal: i64,
    id: i64,
    depth: i64,
    host: String,
    count: i64,
}

/// Opaque cursor. `cutoff` freezes the page set at the first page's newest discovery ordinal,
/// so later discoveries never shift or duplicate rows; `signature` binds it to one run and query.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Cursor {
    signature: String,
    cutoff: i64,
    first: Option<Position>,
    second: Option<Position>,
}

fn fingerprint(v: &impl Serialize) -> Result<String> {
    Ok(hex::encode(Sha3_256::digest(serde_json::to_vec(v)?)))
}

fn decode_cursor(
    conn: &Connection,
    s: &SessionRow,
    raw: Option<&str>,
    signature: String,
) -> Result<Cursor> {
    let Some(raw) = raw.filter(|r| !r.is_empty()) else {
        let cutoff = conn.query_row(
            "SELECT COALESCE(MAX(discovery_ordinal), 0) FROM crawl_nodes WHERE run_uid = ?1",
            [&s.run_uid],
            |r| r.get(0),
        )?;
        return Ok(Cursor {
            signature,
            cutoff,
            first: None,
            second: None,
        });
    };
    let cursor: Cursor = (raw.len() <= 4096)
        .then(|| hex::decode(raw).ok())
        .flatten()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .context("Invalid cursor")?;
    if cursor.signature != signature {
        bail!("Cursor does not match this query");
    }
    Ok(cursor)
}

fn encode_cursor(c: &Cursor) -> Result<String> {
    Ok(hex::encode(serde_json::to_vec(c)?))
}

fn position_of(n: &NodeRow) -> Position {
    Position {
        ordinal: n.discovery_ordinal,
        id: n.id,
        depth: n.first_discovered_depth,
        host: n.normalized_host.clone(),
        count: 0,
    }
}

fn check_enum(value: &Option<String>, allowed: &[&str], name: &str) -> Result<()> {
    if value.as_deref().is_some_and(|v| !allowed.contains(&v)) {
        bail!("Invalid {name} filter");
    }
    Ok(())
}

fn check_node(conn: &Connection, s: &SessionRow, id: Option<i64>) -> Result<()> {
    if let Some(id) = id
        && store::node_by_id(conn, &s.run_uid, id)?.is_none()
    {
        bail!("Node not found");
    }
    Ok(())
}

/// The review queue: filtered, keyset-paged nodes of one crawl.
pub fn nodes(conn: &Connection, job_uid: &str, q: &NodesQuery) -> Result<NodesPage> {
    let s = session(conn, job_uid)?;
    check_node(conn, &s, q.parent)?;
    let limit = page_limit(q.limit, MAX_NODES_PAGE)?;
    let sort = q.sort.as_deref().unwrap_or("discovery");
    if !["discovery", "depth", "host"].contains(&sort) {
        bail!("Invalid sort");
    }
    check_enum(&q.review_state, REVIEW_STATES, "review_state")?;
    check_enum(&q.scope_bucket, SCOPE_BUCKETS, "scope_bucket")?;
    check_enum(&q.verdict, VERDICTS, "verdict")?;
    if q.q.as_ref().is_some_and(|v| v.len() > 2048)
        || q.host.as_ref().is_some_and(|v| v.len() > 253)
    {
        bail!("Search is too long");
    }
    let mut signed = q.clone();
    signed.cursor = None;
    signed.limit = None;
    let cursor = decode_cursor(
        conn,
        &s,
        q.cursor.as_deref(),
        fingerprint(&("nodes", &s.run_uid, &signed))?,
    )?;

    let mut filter = String::from("n.run_uid = ? AND n.discovery_ordinal <= ?");
    let mut args = vec![
        SqlValue::Text(s.run_uid.clone()),
        SqlValue::Integer(cursor.cutoff),
    ];
    let host = q.host.as_deref().map(|h| h.to_ascii_lowercase());
    for (column, value) in [
        ("primary_parent_node_id", q.parent.map(SqlValue::Integer)),
        ("normalized_host", host.map(SqlValue::Text)),
        ("review_state", q.review_state.clone().map(SqlValue::Text)),
        ("scope_bucket", q.scope_bucket.clone().map(SqlValue::Text)),
        ("classifier_verdict", q.verdict.clone().map(SqlValue::Text)),
    ] {
        if let Some(value) = value {
            filter.push_str(&format!(" AND n.{column} = ?"));
            args.push(value);
        }
    }
    // A label is made only of URL parts, so matching the URL also matches the label.
    if let Some(search) = q.q.as_deref().filter(|v| !v.is_empty()) {
        filter.push_str(" AND instr(lower(n.fetch_url), lower(?)) > 0");
        args.push(SqlValue::Text(search.to_string()));
    }
    let total = conn.query_row(
        &format!("SELECT COUNT(*) FROM crawl_nodes n WHERE {filter}"),
        params_from_iter(&args),
        |r| r.get(0),
    )?;
    let order = match sort {
        "depth" => "n.first_discovered_depth, n.discovery_ordinal, n.id",
        "host" => "n.normalized_host, n.discovery_ordinal, n.id",
        _ => "n.discovery_ordinal, n.id",
    };
    if let Some(p) = &cursor.first {
        match sort {
            "depth" => {
                filter.push_str(
                    " AND (n.first_discovered_depth, n.discovery_ordinal, n.id) > (?, ?, ?)",
                );
                args.push(SqlValue::Integer(p.depth));
            }
            "host" => {
                filter.push_str(" AND (n.normalized_host, n.discovery_ordinal, n.id) > (?, ?, ?)");
                args.push(SqlValue::Text(p.host.clone()));
            }
            _ => filter.push_str(" AND (n.discovery_ordinal, n.id) > (?, ?)"),
        }
        args.push(SqlValue::Integer(p.ordinal));
        args.push(SqlValue::Integer(p.id));
    }
    args.push(SqlValue::Integer(limit as i64 + 1));
    let mut stmt = conn.prepare(&format!(
        "SELECT {} FROM crawl_nodes n WHERE {filter} ORDER BY {order} LIMIT ?",
        store::NODE_COLUMNS
    ))?;
    let mut rows = stmt
        .query_map(params_from_iter(&args), store::node_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = rows.len() > limit;
    rows.truncate(limit);
    let next_cursor = match rows.last() {
        Some(last) if more => Some(encode_cursor(&Cursor {
            first: Some(position_of(last)),
            ..cursor
        })?),
        _ => None,
    };
    Ok(NodesPage {
        total,
        nodes: summaries(conn, &s, &rows)?,
        next_cursor,
        revisions: (&s).into(),
    })
}

/// Children of one tree column, paged per scope bucket.
struct Children<'a> {
    conn: &'a Connection,
    s: &'a SessionRow,
    parent: i64,
    cursor: &'a Cursor,
    limit: usize,
}

impl Children<'_> {
    fn bucket(
        &self,
        bucket: &str,
        position: Option<&Position>,
        advance: impl Fn(Position) -> Cursor,
    ) -> Result<NodeBucket> {
        let Self {
            conn,
            s,
            parent,
            cursor,
            limit,
        } = *self;
        let cutoff = cursor.cutoff;
        let total = conn.query_row(
            "SELECT COUNT(*) FROM crawl_nodes WHERE run_uid = ?1 AND primary_parent_node_id = ?2 \
         AND scope_bucket = ?3 AND discovery_ordinal <= ?4",
            params![s.run_uid, parent, bucket, cutoff],
            |r| r.get(0),
        )?;
        let after = position.cloned().unwrap_or_default();
        let mut stmt = conn.prepare_cached(&format!(
        "SELECT {} FROM crawl_nodes n WHERE n.run_uid = ?1 AND n.primary_parent_node_id = ?2 \
         AND n.scope_bucket = ?3 AND n.discovery_ordinal <= ?4 AND (n.discovery_ordinal, n.id) > (?5, ?6) \
         ORDER BY n.discovery_ordinal, n.id LIMIT ?7",
        store::NODE_COLUMNS
    ))?;
        let mut rows = stmt
            .query_map(
                params![
                    s.run_uid,
                    parent,
                    bucket,
                    cutoff,
                    after.ordinal,
                    after.id,
                    limit as i64 + 1
                ],
                store::node_from_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let more = rows.len() > limit;
        rows.truncate(limit);
        let next_cursor = match rows.last() {
            Some(last) if more => Some(encode_cursor(&advance(position_of(last)))?),
            _ => None,
        };
        Ok(NodeBucket {
            total,
            nodes: summaries(conn, s, &rows)?,
            next_cursor,
        })
    }
}

/// One column of the depth view: a node, its lineage and its children by bucket, with
/// external children clustered by host.
pub fn tree(conn: &Connection, job_uid: &str, q: &TreeQuery) -> Result<TreeView> {
    let s = session(conn, job_uid)?;
    let parent_id = match q.parent {
        Some(id) => id,
        None => conn
            .query_row(
                "SELECT id FROM crawl_nodes WHERE run_uid = ?1 AND primary_parent_node_id IS NULL \
                 ORDER BY discovery_ordinal LIMIT 1",
                [&s.run_uid],
                |r| r.get(0),
            )
            .optional()?
            .context("Node not found")?,
    };
    let parent = summary_by_id(conn, &s, parent_id)?.context("Node not found")?;
    let node_limit = page_limit(q.node_limit, MAX_NODES_PAGE)?;
    let host_limit = page_limit(q.host_limit, MAX_HOSTS_PAGE)?;
    if q.host_q.as_ref().is_some_and(|v| v.len() > 253) {
        bail!("Host search is too long");
    }

    let mut lineage = vec![parent.clone()];
    let mut seen = HashSet::from([parent_id]);
    let mut current = parent.parent_id;
    while let Some(id) = current {
        if !seen.insert(id) {
            bail!("Invalid crawl lineage");
        }
        let node = summary_by_id(conn, &s, id)?.context("Node not found")?;
        current = node.parent_id;
        lineage.push(node);
    }
    lineage.reverse();

    // `first` pages the in-scope bucket and `second` the outside-prefix one. Each bucket's
    // next cursor advances only that bucket and keeps the other's position.
    let cursor = decode_cursor(
        conn,
        &s,
        q.node_cursor.as_deref(),
        fingerprint(&("tree_nodes", &s.run_uid, parent_id))?,
    )?;
    let children = Children {
        conn,
        s: &s,
        parent: parent_id,
        cursor: &cursor,
        limit: node_limit,
    };
    let in_scope = children.bucket("in_scope", cursor.first.as_ref(), |p| Cursor {
        first: Some(p),
        ..cursor.clone()
    })?;
    let outside_prefix =
        children.bucket("same_host_out_of_prefix", cursor.second.as_ref(), |p| {
            Cursor {
                second: Some(p),
                ..cursor.clone()
            }
        })?;

    let host_q = q.host_q.as_deref().unwrap_or("").to_ascii_lowercase();
    let host_cursor = decode_cursor(
        conn,
        &s,
        q.host_cursor.as_deref(),
        fingerprint(&("tree_hosts", &s.run_uid, parent_id, &host_q))?,
    )?;
    let base = "FROM crawl_nodes WHERE run_uid = ?1 AND primary_parent_node_id = ?2 \
                AND scope_bucket = 'external_host' AND discovery_ordinal <= ?3 \
                AND instr(normalized_host, ?4) > 0";
    let (total_hosts, total_urls): (i64, i64) = conn.query_row(
        &format!("SELECT COUNT(DISTINCT normalized_host), COUNT(*) {base}"),
        params![s.run_uid, parent_id, host_cursor.cutoff, host_q],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let after = host_cursor.first.clone().unwrap_or(Position {
        count: i64::MAX,
        ..Position::default()
    });
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT normalized_host, COUNT(*) AS cnt, SUM(classifier_verdict = 'recommended'), \
         SUM(review_state = 'pending_review' AND acquisition_state = 'unfetched'), \
         SUM(acquisition_state = 'queued'), SUM(acquisition_state IN ('saved', 'deduped_saved')), \
         SUM(review_state = 'denied') {base} GROUP BY normalized_host \
         HAVING cnt < ?5 OR (cnt = ?5 AND normalized_host > ?6) \
         ORDER BY cnt DESC, normalized_host LIMIT ?7"
    ))?;
    let mut hosts = stmt
        .query_map(
            params![
                s.run_uid,
                parent_id,
                host_cursor.cutoff,
                host_q,
                after.count,
                after.host,
                host_limit as i64 + 1
            ],
            |r| {
                Ok(HostCluster {
                    host: r.get(0)?,
                    count: r.get(1)?,
                    recommended: r.get(2)?,
                    pending: r.get(3)?,
                    queued: r.get(4)?,
                    saved: r.get(5)?,
                    denied: r.get(6)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = hosts.len() > host_limit;
    hosts.truncate(host_limit);
    let next_cursor = match hosts.last() {
        Some(last) if more => Some(encode_cursor(&Cursor {
            first: Some(Position {
                host: last.host.clone(),
                count: last.count,
                ..Position::default()
            }),
            ..host_cursor
        })?),
        _ => None,
    };
    let depth_capped = conn.query_row(
        "SELECT COUNT(*) FROM crawl_nodes WHERE run_uid = ?1 AND primary_parent_node_id = ?2 \
         AND skip_reason = 'depth_capped'",
        params![s.run_uid, parent_id],
        |r| r.get(0),
    )?;
    Ok(TreeView {
        parent,
        lineage,
        in_scope,
        outside_prefix,
        external: ExternalBucket {
            total_hosts,
            total_urls,
            hosts,
            next_cursor,
        },
        depth_capped: DepthCapped {
            count: depth_capped,
        },
        revisions: (&s).into(),
    })
}

fn policy_note(conn: &Connection, s: &SessionRow, n: &NodeRow) -> Result<String> {
    let ps = grants::policies(conn, &s.run_uid)?;
    let host_denied = ps.iter().any(|p| {
        p.action == "deny"
            && p.target == "host"
            && p.value.as_deref() == Some(n.normalized_host.as_str())
    });
    let note = match (n.review_state.as_str(), n.skip_reason.as_deref()) {
        ("denied", Some("branch_denied")) => {
            "Below a denied branch · no other approved path reaches it"
        }
        ("denied", _) if host_denied => "Host denied · only an explicit override fetches it",
        ("denied", _) => "Denied · only an explicit override fetches it",
        (_, Some("host_budget")) => "Waiting for this host's page budget",
        (_, Some("global_budget")) => "The crawl's page limit is reached",
        (_, Some("depth_capped")) => "Beyond the crawl's depth limit",
        (_, Some("unreachable")) => "No approved page continues to it",
        ("finished_skipped", _) => "Skipped when the crawl finished",
        ("cancelled_skipped", _) => "Skipped when the crawl was stopped",
        _ if n.expansion_denied_version.is_some() => {
            "Branch denied · its links are not followed through this page"
        }
        ("approved", _) => "Approved",
        ("pending_review", _) if s.external_mode == "prompt" => {
            "External links wait for approval · crawl default"
        }
        ("pending_review", _) => "Waiting for approval",
        _ if n.scope_bucket == "in_scope" => "In scope · followed automatically",
        _ if s.external_mode == "preapprove_all" => {
            "External links are approved automatically · crawl setting"
        }
        _ => "Followed automatically",
    };
    Ok(note.to_string())
}

/// Details of one node: sources with context, grants and policy provenance.
pub fn node_detail(conn: &Connection, job_uid: &str, node_id: i64) -> Result<Option<NodeDetail>> {
    let Some(s) = store::session_by_job(conn, job_uid)? else {
        return Ok(None);
    };
    let Some(n) = store::node_by_id(conn, &s.run_uid, node_id)? else {
        return Ok(None);
    };
    let summary = summary(conn, &s, &n)?;
    let mut sources = Vec::new();
    {
        let mut stmt = conn.prepare_cached(
            "SELECT from_node_id, edge_kind, anchor_text, context_snippet, dom_zone FROM crawl_edges \
             WHERE run_uid = ?1 AND to_node_id = ?2 ORDER BY id LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![s.run_uid, node_id, MAX_SOURCES], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        for row in rows {
            let (from, edge_kind, anchor_text, context_snippet, dom_zone) = row?;
            if let Some(from) = summary_by_id(conn, &s, from)? {
                sources.push(NodeSource {
                    from,
                    edge_kind,
                    anchor_text,
                    context_snippet,
                    dom_zone,
                });
            }
        }
    }
    let source_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM crawl_edges WHERE run_uid = ?1 AND to_node_id = ?2",
        params![s.run_uid, node_id],
        |r| r.get(0),
    )?;
    let grants = store::grants_of(conn, &s.run_uid, node_id)?
        .into_iter()
        .map(|g| GrantView {
            mode: g.mode,
            scope_key: g.scope_key,
            branch_root_id: g.branch_root,
            min_depth: g.min_depth,
        })
        .collect();
    let primary_parent = match n.primary_parent_node_id {
        Some(id) => summary_by_id(conn, &s, id)?,
        None => None,
    };
    Ok(Some(NodeDetail {
        fetch_url: n.fetch_url.clone(),
        exact_origin: n.exact_origin.clone(),
        primary_parent,
        sources,
        also_linked_from: (source_count - MAX_SOURCES).max(0),
        grants,
        policy_note: policy_note(conn, &s, &n)?,
        classifier_reason: n.classifier_reason.clone(),
        error_text: n.error_text.clone(),
        omitted_links_count: n.omitted_links_count,
        depth_capped_children: n.depth_capped_children,
        preview: summary
            .entry_uid
            .clone()
            .map(|entry_uid| Preview { entry_uid }),
        summary,
    }))
}

/// The `crawl` object of the job detail; `None` for jobs that are not durable crawls.
pub fn crawl_job_view(conn: &Connection, job_uid: &str) -> Result<Option<CrawlJobView>> {
    let Some(s) = store::session_by_job(conn, job_uid)? else {
        return Ok(None);
    };
    let Some(job) = store::job_crawl_state(conn, job_uid)? else {
        return Ok(None);
    };
    let queued: i64 = conn.query_row(
        "SELECT global_slots_queued FROM crawl_sessions WHERE run_uid = ?1",
        [&s.run_uid],
        |r| r.get(0),
    )?;
    Ok(Some(CrawlJobView {
        state: job.crawl_state.unwrap_or_else(|| "submitted".into()),
        external_mode: s.external_mode.clone(),
        seed_url: s.seed_url.clone(),
        scope: s.scope_mode.clone(),
        scope_url: s.scope_url.clone(),
        max_depth: s.max_depth,
        max_pages: s.max_pages,
        max_pages_per_external_host: s.max_pages_per_external_host,
        respect_robots: s.respect_robots,
        counts: store::counts(conn, &s.run_uid)?,
        global_slots_used: s.global_slots_committed + queued,
        root_entry_uid: s.root_entry_uid.clone(),
        preview_ready: s.preview_ready,
        needs_session_resupply: s.needs_session_resupply,
        discovery_capped: s.discovery_nodes_capped || s.discovery_edges_capped,
        context_capped: s.context_capped,
        classifier: ClassifierView {
            enabled: s.classifier_enabled,
            calls_used: s.classifier_calls_used,
            calls_cap: i64::from(classify::MAX_CALLS_PER_CRAWL),
            auto_candidates_used: s.classifier_auto_candidates_used,
        },
        revisions: (&s).into(),
    }))
}

/// `POST …/crawl/decisions` body. Action parameters stay flattened beside the envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrawlCommand {
    pub client_command_id: String,
    pub expected_policy_version: i64,
    #[serde(default)]
    pub expected_classifier_revision: Option<i64>,
    pub action: String,
    #[serde(flatten)]
    pub params: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandResponse {
    pub command_id: String,
    pub policy_version: i64,
    pub data_revision: i64,
    pub queued_count: i64,
    pub deferred_by_host_cap_count: i64,
    pub deferred_node_ids: Vec<i64>,
    pub denied_count: i64,
    pub reverted_count: i64,
    pub already_started_count: i64,
    pub undo_available: bool,
    /// The stored response of an earlier identical command; nothing was applied again.
    #[serde(skip)]
    pub replayed: bool,
}

#[derive(Debug)]
pub struct CommandError {
    pub code: &'static str,
    pub message: String,
    pub status: u16,
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CommandError {}

impl From<anyhow::Error> for CommandError {
    fn from(e: anyhow::Error) -> Self {
        Self {
            code: "internal_error",
            message: format!("{e:#}"),
            status: 500,
        }
    }
}

impl From<rusqlite::Error> for CommandError {
    fn from(e: rusqlite::Error) -> Self {
        anyhow::Error::from(e).into()
    }
}

impl From<serde_json::Error> for CommandError {
    fn from(e: serde_json::Error) -> Self {
        anyhow::Error::from(e).into()
    }
}

type CommandResult<T> = std::result::Result<T, CommandError>;

fn command_error(status: u16, code: &'static str, message: impl Into<String>) -> CommandError {
    CommandError {
        code,
        message: message.into(),
        status,
    }
}

fn invalid(message: impl Into<String>) -> CommandError {
    command_error(400, "invalid_command", message)
}

fn not_found(message: &str) -> CommandError {
    command_error(404, "not_found", message)
}

/// The idempotency hash covers the actor and the whole command, so the same ID replayed by
/// another user or with another payload is a conflict, never someone else's response.
fn command_hash(actor_uid: &str, cmd: &CrawlCommand) -> Result<String> {
    fingerprint(&(actor_uid, cmd))
}

fn replay_in_run(
    conn: &Connection,
    s: &SessionRow,
    actor_uid: &str,
    cmd: &CrawlCommand,
) -> CommandResult<Option<CommandResponse>> {
    let stored: Option<(String, String)> = conn
        .query_row(
            "SELECT request_hash, response_json FROM crawl_commands \
             WHERE run_uid = ?1 AND client_command_id = ?2",
            params![s.run_uid, cmd.client_command_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((hash, response)) = stored else {
        return Ok(None);
    };
    if hash != command_hash(actor_uid, cmd)? {
        return Err(command_error(
            409,
            "command_conflict",
            "This command ID was already used for a different decision",
        ));
    }
    let mut response: CommandResponse = serde_json::from_str(&response)?;
    response.replayed = true;
    Ok(Some(response))
}

/// The stored response when `cmd` replays an earlier command, else `None`. Lets the adapter
/// replay before checking transient configuration (such as a configured classifier).
/// The caller must already have authorized `actor_uid` for the job.
pub fn command_replay(
    conn: &Connection,
    job_uid: &str,
    actor_uid: &str,
    cmd: &CrawlCommand,
) -> CommandResult<Option<CommandResponse>> {
    let s = store::session_by_job(conn, job_uid)?.ok_or_else(|| not_found("Crawl not found"))?;
    replay_in_run(conn, &s, actor_uid, cmd)
}

fn param_keys(action: &str) -> CommandResult<&'static [&'static str]> {
    Ok(match action {
        "approve" | "override_denied" => &["node_ids", "mode"],
        "deny" => &["node_ids"],
        "approve_host" => &["host", "parent", "recommended_only", "mode"],
        "deny_host" | "preapprove_host" => &["host"],
        "approve_branch" => &["node_id", "mode"],
        "deny_branch" => &["node_id"],
        "undo" => &["command_id"],
        "classify" => &["limit"],
        "approve_all_pending" | "preapprove_external" | "finish" | "resume_without_session" => &[],
        _ => return Err(invalid("Unknown crawl action")),
    })
}

fn node_ids_param(cmd: &CrawlCommand) -> CommandResult<Vec<i64>> {
    let ids = cmd
        .params
        .get("node_ids")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("node_ids must be an array"))?;
    if ids.is_empty() || ids.len() > MAX_COMMAND_NODES {
        return Err(invalid(format!(
            "Select between 1 and {MAX_COMMAND_NODES} links"
        )));
    }
    let mut seen = HashSet::new();
    ids.iter()
        .map(|v| {
            let id = v
                .as_i64()
                .filter(|id| *id > 0)
                .ok_or_else(|| invalid("node_ids must be positive integers"))?;
            if !seen.insert(id) {
                return Err(invalid("node_ids contains a duplicate"));
            }
            Ok(id)
        })
        .collect()
}

fn id_param(cmd: &CrawlCommand, key: &str) -> CommandResult<Option<i64>> {
    match cmd.params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .filter(|id| *id > 0)
            .map(Some)
            .ok_or_else(|| invalid(format!("{key} must be a positive integer"))),
    }
}

/// `site` (default: page plus same-host continuation) or `page` (fetch only).
fn site_mode(cmd: &CrawlCommand) -> CommandResult<bool> {
    match cmd.params.get("mode") {
        None | Some(Value::Null) => Ok(true),
        Some(Value::String(m)) if m == "site" => Ok(true),
        Some(Value::String(m)) if m == "page" => Ok(false),
        _ => Err(invalid("mode must be \"site\" or \"page\"")),
    }
}

/// Normalizes a host parameter exactly like node hosts (`url::host_key`).
fn host_param(cmd: &CrawlCommand) -> CommandResult<String> {
    let host = cmd
        .params
        .get("host")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("host is required"))?;
    if host.is_empty() || host.len() > 253 || host.contains(['/', '?', '#', '@', ':', ' ']) {
        return Err(invalid("host must be a bare host name"));
    }
    let parsed = Url::parse(&format!("https://{host}/")).map_err(|_| invalid("Invalid host"))?;
    Ok(url::host_key(&parsed))
}

fn validate(cmd: &CrawlCommand) -> CommandResult<()> {
    if uuid::Uuid::parse_str(&cmd.client_command_id).is_err() {
        return Err(invalid("client_command_id must be a UUID"));
    }
    let keys = param_keys(&cmd.action)?;
    if let Some(key) = cmd.params.keys().find(|k| !keys.contains(&k.as_str())) {
        return Err(invalid(format!(
            "Unknown parameter {key} for {}",
            cmd.action
        )));
    }
    if cmd
        .params
        .get("recommended_only")
        .is_some_and(|v| !v.is_boolean() && !v.is_null())
    {
        return Err(invalid("recommended_only must be a boolean"));
    }
    if keys.contains(&"mode") {
        site_mode(cmd)?;
    }
    Ok(())
}

fn load_nodes(conn: &Connection, s: &SessionRow, ids: &[i64]) -> CommandResult<Vec<NodeRow>> {
    ids.iter()
        .map(|id| {
            store::node_by_id(conn, &s.run_uid, *id)?.ok_or_else(|| not_found("Link not found"))
        })
        .collect()
}

/// Nodes reachable from `root` along recorded edges (including `root`).
fn subtree(conn: &Connection, s: &SessionRow, root: i64) -> Result<HashSet<i64>> {
    let mut adjacency: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut stmt =
        conn.prepare_cached("SELECT from_node_id, to_node_id FROM crawl_edges WHERE run_uid = ?1")?;
    for row in stmt.query_map([&s.run_uid], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
    })? {
        let (from, to) = row?;
        adjacency.entry(from).or_default().push(to);
    }
    let mut seen = HashSet::new();
    let mut queue = VecDeque::from([root]);
    while let Some(id) = queue.pop_front() {
        if seen.insert(id)
            && let Some(next) = adjacency.get(&id)
        {
            queue.extend(next);
        }
    }
    Ok(seen)
}

fn waiting(n: &NodeRow) -> bool {
    n.review_state == "pending_review" && n.acquisition_state == "unfetched"
}

struct PolicyWriter<'a> {
    conn: &'a Connection,
    run_uid: &'a str,
    version: i64,
    command_id: &'a str,
    actor_uid: &'a str,
    now: String,
}

impl PolicyWriter<'_> {
    fn add(
        &self,
        source: &str,
        source_node: Option<i64>,
        target: &str,
        value: Option<&str>,
        action: &str,
        applies: &str,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO crawl_policies (run_uid, policy_version, source_scope_kind, source_node_id, \
             target_scope_kind, target_value, action, applies_to, command_id, created_by, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                self.run_uid,
                self.version,
                source,
                source_node,
                target,
                value,
                action,
                applies,
                self.command_id,
                self.actor_uid,
                self.now
            ],
        )?;
        Ok(())
    }

    fn node(&self, n: &NodeRow, action: &str, applies: &str) -> Result<()> {
        self.add(
            "node_direct",
            Some(n.id),
            "node",
            Some(&n.id.to_string()),
            action,
            applies,
        )
    }
}

/// Splits bulk targets that need a new slot on a capped external host: the most useful ones
/// (recommended first, then shallowest, then discovery order) up to the free slots; the rest
/// stay pending with `skip_reason = 'host_budget'` and get no approval.
fn split_by_host_cap(
    conn: &Connection,
    s: &SessionRow,
    targets: Vec<NodeRow>,
) -> Result<(Vec<NodeRow>, Vec<i64>)> {
    if s.max_pages_per_external_host <= 0 {
        return Ok((targets, Vec::new()));
    }
    let (mut capped, mut admitted): (Vec<NodeRow>, Vec<NodeRow>) = targets
        .into_iter()
        .partition(|n| n.scope_bucket == "external_host" && waiting(n));
    capped.sort_by_key(|n| {
        (
            grants::verdict_rank(&n.classifier_verdict),
            n.first_discovered_depth,
            n.discovery_ordinal,
            n.id,
        )
    });
    let mut free: HashMap<String, i64> = HashMap::new();
    let mut deferred = Vec::new();
    for n in capped {
        let slots = match free.get_mut(&n.normalized_host) {
            Some(slots) => slots,
            None => {
                let (committed, queued) = store::host_slots(conn, &s.run_uid, &n.normalized_host)?;
                free.entry(n.normalized_host.clone())
                    .or_insert(s.max_pages_per_external_host - committed - queued)
            }
        };
        if *slots > 0 {
            *slots -= 1;
            admitted.push(n);
        } else {
            conn.execute(
                "UPDATE crawl_nodes SET skip_reason = 'host_budget' WHERE id = ?1",
                [n.id],
            )?;
            deferred.push(n.id);
        }
    }
    Ok((admitted, deferred))
}

/// Applies one review decision atomically. Order: replay by command ID (so a retried request
/// returns its original response even after later changes), then validation, expected
/// versions, crawl state, and the action. The caller authorizes the actor for the job first.
pub fn apply_command(
    conn: &Connection,
    job_uid: &str,
    actor_uid: &str,
    cmd: &CrawlCommand,
) -> CommandResult<CommandResponse> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let s = store::session_by_job(&tx, job_uid)?.ok_or_else(|| not_found("Crawl not found"))?;
    if let Some(response) = replay_in_run(&tx, &s, actor_uid, cmd)? {
        return Ok(response);
    }
    if actor_uid.is_empty() {
        return Err(invalid("An authenticated actor is required"));
    }
    validate(cmd)?;
    if cmd.expected_policy_version != s.policy_version {
        return Err(command_error(
            409,
            "stale_policy_version",
            "Crawl decisions changed since this view loaded; refresh and try again",
        ));
    }
    if cmd
        .expected_classifier_revision
        .is_some_and(|v| v != s.classifier_revision)
    {
        return Err(command_error(
            409,
            "stale_classifier_revision",
            "Link suggestions changed since this view loaded; refresh and try again",
        ));
    }
    let recommended_only =
        cmd.params.get("recommended_only").and_then(Value::as_bool) == Some(true);
    if (cmd.action == "approve_all_pending" || recommended_only)
        && cmd.expected_classifier_revision.is_none()
    {
        return Err(invalid(
            "This bulk action requires expected_classifier_revision",
        ));
    }
    let job = store::job_crawl_state(&tx, job_uid)?.ok_or_else(|| not_found("Crawl not found"))?;
    if s.finish_requested
        || job.status != "running"
        || matches!(
            job.crawl_state.as_deref(),
            Some("completed" | "cancelled" | "finalizing")
        )
    {
        return Err(command_error(
            409,
            "crawl_finished",
            "This crawl has finished",
        ));
    }

    let before = store::nodes_where(&tx, &s.run_uid, "1")?;
    let denials = grants::Denials::new(&grants::policies(&tx, &s.run_uid)?);
    let policies = PolicyWriter {
        conn: &tx,
        run_uid: &s.run_uid,
        version: s.policy_version + 1,
        command_id: &cmd.client_command_id,
        actor_uid,
        now: database::now_timestamp(),
    };
    let mut approve: Vec<NodeRow> = Vec::new();
    let mut override_denied = false;
    let mut cap_split = true;
    let mut undo_nodes: Vec<i64> = Vec::new();
    let mut undo_available = false;
    let mut previous_mode: Option<String> = None;
    let mut deferred: Vec<i64> = Vec::new();
    let mut already_started = 0;
    let mut reverted_policy = false;
    let mut policy_changed = true;
    let mut data_changed = true;

    match cmd.action.as_str() {
        "approve" | "override_denied" => {
            approve = load_nodes(&tx, &s, &node_ids_param(cmd)?)?;
            override_denied = cmd.action == "override_denied";
            // A single approval at the host cap is refused rather than silently deferred.
            if let [n] = approve.as_slice()
                && n.scope_bucket == "external_host"
                && n.acquisition_state == "unfetched"
                && n.review_state != "approved"
                && s.max_pages_per_external_host > 0
            {
                let (committed, queued) = store::host_slots(&tx, &s.run_uid, &n.normalized_host)?;
                if committed + queued >= s.max_pages_per_external_host {
                    return Err(command_error(
                        409,
                        "host_budget_reached",
                        format!(
                            "{} has reached its page limit for this crawl",
                            n.normalized_host
                        ),
                    ));
                }
                cap_split = false;
            }
        }
        "deny" => {
            for n in load_nodes(&tx, &s, &node_ids_param(cmd)?)? {
                policies.node(&n, "deny", "future_and_pending")?;
                undo_nodes.push(n.id);
            }
            undo_available = true;
        }
        "approve_host" => {
            let host = host_param(cmd)?;
            let parent = id_param(cmd, "parent")?;
            if let Some(id) = parent {
                load_nodes(&tx, &s, &[id])?;
            }
            approve = before
                .iter()
                .filter(|n| {
                    n.normalized_host == host
                        && waiting(n)
                        && parent.is_none_or(|p| n.primary_parent_node_id == Some(p))
                        && (!recommended_only || n.classifier_verdict == "recommended")
                })
                .cloned()
                .collect();
        }
        "deny_host" | "preapprove_host" => {
            let host = host_param(cmd)?;
            let action = if cmd.action == "deny_host" {
                "deny"
            } else {
                "approve_site_branch"
            };
            policies.add(
                "job_wide",
                None,
                "host",
                Some(&host),
                action,
                "future_and_pending",
            )?;
            undo_nodes = before
                .iter()
                .filter(|n| n.normalized_host == host)
                .map(|n| n.id)
                .collect();
            undo_available = true;
        }
        "approve_branch" => {
            let id = id_param(cmd, "node_id")?.ok_or_else(|| invalid("node_id is required"))?;
            let root = load_nodes(&tx, &s, &[id])?.remove(0);
            if site_mode(cmd)? {
                // Page plus continuation to every host below it, within the remaining depth.
                policies.add(
                    "branch_subtree",
                    Some(id),
                    "node",
                    Some(&id.to_string()),
                    "approve_all_external",
                    "future_and_pending",
                )?;
                undo_nodes.push(id);
                undo_available = true;
            } else {
                let below = subtree(&tx, &s, id)?;
                approve = before
                    .iter()
                    .filter(|n| below.contains(&n.id) && (n.id == root.id || waiting(n)))
                    .cloned()
                    .collect();
            }
        }
        "deny_branch" => {
            let id = id_param(cmd, "node_id")?.ok_or_else(|| invalid("node_id is required"))?;
            load_nodes(&tx, &s, &[id])?;
            policies.add(
                "branch_subtree",
                Some(id),
                "node",
                Some(&id.to_string()),
                "deny",
                "future_and_pending",
            )?;
            undo_nodes.push(id);
            undo_available = true;
        }
        "approve_all_pending" => {
            approve = before.iter().filter(|n| waiting(n)).cloned().collect();
        }
        "preapprove_external" => {
            previous_mode = Some(s.external_mode.clone());
            tx.execute(
                "UPDATE crawl_sessions SET external_mode = 'preapprove_all' WHERE run_uid = ?1",
                [&s.run_uid],
            )?;
            policies.add(
                "job_wide",
                None,
                "all_external",
                None,
                "approve_site_branch",
                "future_and_pending",
            )?;
            undo_available = true;
        }
        "undo" => {
            let target = cmd
                .params
                .get("command_id")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("command_id is required"))?;
            let original: Option<(Option<String>, Option<String>, String)> = tx
                .query_row(
                    "SELECT undo_payload_json, undone_by, action FROM crawl_commands \
                     WHERE run_uid = ?1 AND client_command_id = ?2",
                    params![s.run_uid, target],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let (payload, undone_by, action) =
                original.ok_or_else(|| not_found("Decision not found"))?;
            if undone_by.is_some() {
                return Err(command_error(
                    409,
                    "command_conflict",
                    "This decision was already undone",
                ));
            }
            let payload: Value = serde_json::from_str(
                payload
                    .as_deref()
                    .ok_or_else(|| invalid("This decision cannot be undone"))?,
            )?;
            let ids: Vec<i64> =
                serde_json::from_value(payload.get("node_ids").cloned().unwrap_or(json!([])))?;
            let ids: HashSet<i64> = ids.into_iter().collect();
            already_started = before
                .iter()
                .filter(|n| {
                    ids.contains(&n.id)
                        && !matches!(n.acquisition_state.as_str(), "unfetched" | "queued")
                })
                .count() as i64;
            tx.execute(
                "UPDATE crawl_policies SET reverted_by_version = ?3 \
                 WHERE run_uid = ?1 AND command_id = ?2 AND reverted_by_version IS NULL",
                params![s.run_uid, target, s.policy_version + 1],
            )?;
            tx.execute(
                "UPDATE crawl_commands SET undone_by = ?3 WHERE run_uid = ?1 AND client_command_id = ?2",
                params![s.run_uid, target, cmd.client_command_id],
            )?;
            // Clear bulk deferral markers so those links read as ordinary pending ones again.
            tx.execute(
                "UPDATE crawl_nodes SET skip_reason = NULL WHERE run_uid = ?1 AND skip_reason = 'host_budget' \
                 AND review_state = 'pending_review' AND id IN (SELECT value FROM json_each(?2))",
                params![s.run_uid, payload.get("deferred").map(Value::to_string)],
            )?;
            if action == "preapprove_external"
                && let Some(mode) = payload.get("previous_mode").and_then(Value::as_str)
            {
                let others: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM crawl_policies WHERE run_uid = ?1 AND reverted_by_version IS NULL \
                     AND source_scope_kind = 'job_wide' AND target_scope_kind = 'all_external' AND action != 'deny'",
                    [&s.run_uid],
                    |r| r.get(0),
                )?;
                if others == 0 {
                    tx.execute(
                        "UPDATE crawl_sessions SET external_mode = ?2 WHERE run_uid = ?1",
                        params![s.run_uid, mode],
                    )?;
                }
            }
            reverted_policy = true;
        }
        "classify" => {
            if !s.classifier_enabled {
                return Err(invalid("Link suggestions are not enabled for this crawl"));
            }
            // The server passes the validated limit to the classifier run.
            if let Some(v) = cmd.params.get("limit").filter(|v| !v.is_null())
                && !v.as_u64().is_some_and(|l| (1..=200).contains(&l))
            {
                return Err(invalid("limit must be an integer between 1 and 200"));
            }
            if s.classifier_calls_used >= i64::from(classify::MAX_CALLS_PER_CRAWL) {
                return Err(command_error(
                    409,
                    "classifier_budget_reached",
                    "This crawl has used all of its suggestion requests",
                ));
            }
            // Recorded only; the server runs the classifier outside any crawl lease.
            policy_changed = false;
            data_changed = false;
        }
        "finish" => {
            // The engine finalizes the run; this only stops new work and settles the queue.
            tx.execute(
                "UPDATE crawl_sessions SET finish_requested = 1 WHERE run_uid = ?1",
                [&s.run_uid],
            )?;
            for n in before.iter().filter(|n| n.acquisition_state == "queued") {
                grants::release_reservation(&tx, &s, n)?;
            }
            tx.execute(
                "UPDATE crawl_nodes SET acquisition_state = 'unfetched', review_state = 'finished_skipped' \
                 WHERE run_uid = ?1 AND review_state != 'denied' AND (acquisition_state = 'queued' \
                   OR (acquisition_state = 'unfetched' AND review_state = 'pending_review'))",
                [&s.run_uid],
            )?;
            policy_changed = false;
        }
        "resume_without_session" => {
            if !s.needs_session_resupply && job.crawl_state.as_deref() != Some("paused_restart") {
                return Err(invalid("This crawl is not waiting for a browser session"));
            }
            tx.execute(
                "UPDATE crawl_sessions SET needs_session_resupply = 0, requires_browser_session = 0 \
                 WHERE run_uid = ?1",
                [&s.run_uid],
            )?;
            tx.execute(
                "UPDATE capture_jobs SET crawl_state = 'submitted' WHERE job_uid = ?1 \
                 AND crawl_state = 'paused_restart'",
                [job_uid],
            )?;
            policy_changed = false;
        }
        _ => return Err(invalid("Unknown crawl action")),
    }

    if !approve.is_empty() {
        let site = site_mode(cmd)?;
        approve.retain(|n| {
            !grants::is_hard_skip(n.skip_reason.as_deref())
                && (override_denied || !denials.denied(n))
        });
        if cap_split {
            let (admitted, held) = split_by_host_cap(&tx, &s, approve)?;
            approve = admitted;
            deferred = held;
        }
        for n in &approve {
            let action = if site && n.entity_hint != "file" {
                "approve_site_branch"
            } else {
                "approve_page"
            };
            let applies = if override_denied {
                "explicit_override"
            } else {
                "existing_pending"
            };
            policies.node(n, action, applies)?;
            undo_nodes.push(n.id);
        }
        undo_available = !undo_nodes.is_empty();
    }

    if data_changed {
        store::bump_revisions(&tx, &s.run_uid, policy_changed)?;
    }
    if policy_changed || reverted_policy {
        let current = session(&tx, job_uid)?;
        grants::recompute(&tx, &current)?;
    }
    let after = session(&tx, job_uid)?;
    let queued_now = store::counts(&tx, &s.run_uid)?.queued;
    // New queued work wakes a parked crawl; a session pause waits for resupply or resume.
    if queued_now > 0 && !after.needs_session_resupply {
        tx.execute(
            "UPDATE capture_jobs SET crawl_state = 'submitted' WHERE job_uid = ?1 AND worker_lease_id IS NULL \
             AND crawl_state IN ('awaiting_review', 'cooling_down')",
            [job_uid],
        )?;
    }

    let previous: HashMap<i64, &NodeRow> = before.iter().map(|n| (n.id, n)).collect();
    let nodes_after = store::nodes_where(&tx, &s.run_uid, "1")?;
    let mut queued_count = 0;
    let mut denied_count = 0;
    let mut reverted_count = 0;
    let mut deferred_ids: HashSet<i64> = deferred.iter().copied().collect();
    for n in &nodes_after {
        let old = previous.get(&n.id);
        let was = |f: fn(&NodeRow) -> bool| old.is_some_and(|o| f(o));
        if n.acquisition_state == "queued" && !was(|o| o.acquisition_state == "queued") {
            queued_count += 1;
        }
        if n.review_state == "denied" && !was(|o| o.review_state == "denied") {
            denied_count += 1;
        }
        if n.acquisition_state == "unfetched" && was(|o| o.acquisition_state == "queued") {
            reverted_count += 1;
        }
        if n.skip_reason.as_deref() == Some("host_budget")
            && !was(|o| o.skip_reason.as_deref() == Some("host_budget"))
        {
            deferred_ids.insert(n.id);
        }
    }
    let mut deferred_node_ids: Vec<i64> = deferred_ids.into_iter().collect();
    deferred_node_ids.sort_unstable();
    if !reverted_policy {
        reverted_count = 0;
    }
    let response = CommandResponse {
        command_id: cmd.client_command_id.clone(),
        policy_version: after.policy_version,
        data_revision: after.data_revision,
        queued_count,
        deferred_by_host_cap_count: deferred_node_ids.len() as i64,
        deferred_node_ids,
        denied_count,
        reverted_count,
        already_started_count: already_started,
        undo_available,
        replayed: false,
    };
    let undo_payload = undo_available
        .then(|| {
            serde_json::to_string(&json!({
                "node_ids": undo_nodes,
                "deferred": deferred,
                "previous_mode": previous_mode,
            }))
        })
        .transpose()?;
    tx.execute(
        "INSERT INTO crawl_commands (run_uid, client_command_id, actor_uid, action, request_hash, \
         policy_version_result, undo_payload_json, response_json, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            s.run_uid,
            cmd.client_command_id,
            actor_uid,
            cmd.action,
            command_hash(actor_uid, cmd)?,
            response.policy_version,
            undo_payload,
            serde_json::to_string(&response)?,
            database::now_timestamp()
        ],
    )?;
    super::mirror_notes(&tx, job_uid)?;
    tx.commit()?;
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::crawl_store::{GrantRow, NewNode};

    const ACTOR: &str = "user_alice";

    struct Crawl {
        job: String,
        run: String,
        seed: i64,
    }

    fn crawl(conn: &Connection, mode: &str, max_depth: i64, host_cap: i64) -> Crawl {
        let user = database::ensure_default_user(conn).unwrap();
        let run = database::create_archive_run(conn, user, 1).unwrap().run_uid;
        let job = database::create_capture_job_as(conn, "arch", Some(ACTOR)).unwrap();
        let now = database::now_timestamp();
        conn.execute(
            "UPDATE capture_jobs SET status = 'running', crawl_state = 'awaiting_review', run_uid = ?2 \
             WHERE job_uid = ?1",
            params![job, run],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO crawl_sessions (run_uid, job_uid, locator, seed_url, seed_origin, seed_host, \
             seed_prefix, scope_url, scope_mode, external_mode, max_depth, max_pages, \
             max_pages_per_external_host, capture_recipe_json, created_at, updated_at) \
             VALUES (?1, ?2, 'https://docs.x/guide/', 'https://docs.x/guide/', 'https://docs.x', 'docs.x', \
             '/guide/', 'https://docs.x/guide/', 'prefix', ?3, ?4, 1000, ?5, '{}', ?6, ?6)",
            params![run, job, mode, max_depth, host_cap, now],
        )
        .unwrap();
        let seed = store::insert_node(
            conn,
            &run,
            &NewNode {
                request_key: "https://docs.x/guide/",
                page_key: "https://docs.x/guide/",
                fetch_url: "https://docs.x/guide/",
                exact_origin: "https://docs.x",
                normalized_host: "docs.x",
                scope_bucket: "in_scope",
                entity_hint: "page",
                primary_parent_node_id: None,
                depth: 0,
                acquisition_state: "saved",
                review_state: "auto",
                skip_reason: None,
            },
        )
        .unwrap();
        store::upsert_grant(
            conn,
            &run,
            &GrantRow {
                node_id: seed,
                mode: "in_scope_crawl".into(),
                scope_key: "https://docs.x/guide/".into(),
                branch_root: seed,
                min_depth: 0,
            },
            1,
            "root",
            None,
        )
        .unwrap();
        Crawl { job, run, seed }
    }

    impl Crawl {
        fn session(&self, conn: &Connection) -> SessionRow {
            session(conn, &self.job).unwrap()
        }

        /// Discovers `url` from `parent` (a link edge) and returns the node id.
        fn link(&self, conn: &Connection, parent: i64, url: &str) -> i64 {
            let parsed = Url::parse(url).unwrap();
            let host = url::host_key(&parsed);
            let bucket = if url.starts_with("https://docs.x/guide/") {
                "in_scope"
            } else if host == "docs.x" {
                "same_host_out_of_prefix"
            } else {
                "external_host"
            };
            let id = match store::node_by_request_key(conn, &self.run, url).unwrap() {
                Some(n) => n.id,
                None => {
                    let depth: i64 = conn
                        .query_row(
                            "SELECT first_discovered_depth + 1 FROM crawl_nodes WHERE id = ?1",
                            [parent],
                            |r| r.get(0),
                        )
                        .unwrap();
                    store::insert_node(
                        conn,
                        &self.run,
                        &NewNode {
                            request_key: url,
                            page_key: url,
                            fetch_url: url,
                            exact_origin: &parsed.origin().ascii_serialization(),
                            normalized_host: &host,
                            scope_bucket: bucket,
                            entity_hint: if url.ends_with(".pdf") {
                                "file"
                            } else {
                                "page"
                            },
                            primary_parent_node_id: Some(parent),
                            depth,
                            acquisition_state: "unfetched",
                            review_state: if bucket == "in_scope" {
                                "auto"
                            } else {
                                "pending_review"
                            },
                            skip_reason: None,
                        },
                    )
                    .unwrap()
                }
            };
            conn.execute(
                "INSERT OR IGNORE INTO crawl_edges (run_uid, from_node_id, to_node_id, edge_kind, raw_href, \
                 target_origin, created_at) VALUES (?1, ?2, ?3, 'link', ?4, '', '')",
                params![self.run, parent, id, url],
            )
            .unwrap();
            id
        }

        fn recompute(&self, conn: &Connection) {
            grants::recompute(conn, &self.session(conn)).unwrap();
        }

        fn node(&self, conn: &Connection, id: i64) -> NodeRow {
            store::node_by_id(conn, &self.run, id).unwrap().unwrap()
        }

        /// Marks a node saved, as the engine does after committing it.
        fn save(&self, conn: &Connection, id: i64) {
            let n = self.node(conn, id);
            grants::commit_reservation(conn, &self.session(conn), &n).unwrap();
            conn.execute(
                "UPDATE crawl_nodes SET acquisition_state = 'saved' WHERE id = ?1",
                [id],
            )
            .unwrap();
        }

        /// `(mode, min_depth)` grants of a node.
        fn grants(&self, conn: &Connection, id: i64) -> Vec<(String, i64)> {
            let mut gs: Vec<_> = store::grants_of(conn, &self.run, id)
                .unwrap()
                .into_iter()
                .map(|g| (g.mode, g.min_depth))
                .collect();
            gs.sort();
            gs
        }

        fn min_depth(&self, conn: &Connection, id: i64) -> Option<i64> {
            self.grants(conn, id).iter().map(|g| g.1).min()
        }

        fn command(&self, conn: &Connection, action: &str, params: Value) -> CrawlCommand {
            let s = self.session(conn);
            CrawlCommand {
                client_command_id: uuid::Uuid::new_v4().to_string(),
                expected_policy_version: s.policy_version,
                expected_classifier_revision: Some(s.classifier_revision),
                action: action.into(),
                params: params.as_object().cloned().unwrap_or_default(),
            }
        }

        fn run(&self, conn: &Connection, action: &str, params: Value) -> CommandResponse {
            let cmd = self.command(conn, action, params);
            apply_command(conn, &self.job, ACTOR, &cmd).unwrap()
        }

        fn fail(&self, conn: &Connection, action: &str, params: Value) -> CommandError {
            let cmd = self.command(conn, action, params);
            apply_command(conn, &self.job, ACTOR, &cmd).unwrap_err()
        }
    }

    #[test]
    fn page_grant_depth_is_not_borrowed_by_a_deeper_branch_grant() {
        let conn = database::test_connection();
        let c = crawl(&conn, "prompt", 5, 30);
        let a = c.link(&conn, c.seed, "https://docs.x/guide/a");
        let x = c.link(&conn, a, "https://shared.org/x");
        let mut chain = c.seed;
        for step in 1..=4 {
            chain = c.link(&conn, chain, &format!("https://docs.x/guide/b{step}"));
        }
        c.link(&conn, chain, "https://shared.org/x");
        let y = c.link(&conn, x, "https://shared.org/y");
        let z = c.link(&conn, x, "https://other.org/z");
        c.recompute(&conn);
        assert_eq!(c.node(&conn, x).review_state, "pending_review");
        assert_eq!(c.node(&conn, y).skip_reason.as_deref(), Some("unreachable"));

        c.run(&conn, "approve", json!({"node_ids": [x], "mode": "page"}));
        c.run(
            &conn,
            "approve_branch",
            json!({"node_id": chain, "mode": "site"}),
        );
        assert_eq!(
            c.grants(&conn, x),
            vec![
                ("branch_all_external".to_string(), 5),
                ("fetch_only".to_string(), 2)
            ]
        );
        // Continuation from x comes only from the depth-5 branch grant: its links would be
        // depth 6 > 5. The depth-2 page grant must not lend hops (which would give depth 3).
        for child in [y, z] {
            assert!(c.grants(&conn, child).is_empty());
            assert_eq!(
                c.node(&conn, child).skip_reason.as_deref(),
                Some("depth_capped")
            );
            assert_eq!(c.node(&conn, child).review_state, "auto");
        }
        let detail = node_detail(&conn, &c.job, x).unwrap().unwrap();
        assert_eq!((detail.summary.depth, detail.summary.hops_left), (2, 3));
        assert_eq!(detail.summary.acquisition_state, "queued");
    }

    #[test]
    fn site_approval_continues_on_its_host_and_prompts_for_new_hosts() {
        let conn = database::test_connection();
        let c = crawl(&conn, "prompt", 5, 30);
        let x = c.link(&conn, c.seed, "https://other.org/x");
        let same = c.link(&conn, x, "https://www.other.org/more");
        let file = c.link(&conn, x, "https://other.org/paper.pdf");
        let new_host = c.link(&conn, x, "https://third.net/p");
        let behind_file = c.link(&conn, file, "https://other.org/never");
        c.recompute(&conn);
        c.run(&conn, "approve", json!({"node_ids": [x]}));
        assert_eq!(
            c.grants(&conn, same),
            vec![("same_host_branch".to_string(), 2)]
        );
        assert_eq!(c.grants(&conn, file), vec![("fetch_only".to_string(), 2)]);
        assert_eq!(c.node(&conn, new_host).review_state, "pending_review");
        assert!(
            c.grants(&conn, behind_file).is_empty(),
            "files never continue"
        );

        // Approving a file in site mode still only fetches it.
        c.run(
            &conn,
            "approve",
            json!({"node_ids": [new_host], "mode": "page"}),
        );
        assert_eq!(
            c.grants(&conn, new_host),
            vec![("fetch_only".to_string(), 2)]
        );
    }

    #[test]
    fn denied_branch_keeps_independent_paths_and_undo_restores_it() {
        let conn = database::test_connection();
        let c = crawl(&conn, "prompt", 6, 30);
        let b = c.link(&conn, c.seed, "https://docs.x/guide/b");
        let only_b = c.link(&conn, b, "https://docs.x/guide/only-b");
        let shared = c.link(&conn, b, "https://docs.x/guide/shared");
        let c1 = c.link(&conn, c.seed, "https://docs.x/guide/c1");
        let c2 = c.link(&conn, c1, "https://docs.x/guide/c2");
        c.link(&conn, c2, "https://docs.x/guide/shared");
        let below = c.link(&conn, shared, "https://docs.x/guide/below");
        c.recompute(&conn);
        assert_eq!(c.min_depth(&conn, shared), Some(2));
        assert_eq!(c.min_depth(&conn, below), Some(3));
        assert_eq!(c.node(&conn, only_b).acquisition_state, "queued");

        let deny = c.run(&conn, "deny_branch", json!({"node_id": b}));
        assert_eq!(deny.denied_count, 1);
        // The independent path keeps its own (deeper) grant; nothing flows out of b.
        assert_eq!(c.min_depth(&conn, shared), Some(3));
        assert_eq!(c.min_depth(&conn, below), Some(4));
        assert_eq!(c.node(&conn, shared).acquisition_state, "queued");
        let cut = c.node(&conn, only_b);
        assert_eq!(
            (
                cut.acquisition_state.as_str(),
                cut.review_state.as_str(),
                cut.skip_reason.as_deref()
            ),
            ("unfetched", "denied", Some("branch_denied"))
        );
        // The barrier node itself stays fetched/approved; only its expansion is cut.
        assert_eq!(c.node(&conn, b).review_state, "auto");
        assert!(c.node(&conn, b).expansion_denied_version.is_some());

        let undo = c.run(&conn, "undo", json!({"command_id": deny.command_id}));
        assert_eq!(undo.queued_count, 1);
        assert_eq!(c.min_depth(&conn, shared), Some(2));
        assert_eq!(c.node(&conn, only_b).acquisition_state, "queued");
        assert!(c.node(&conn, b).expansion_denied_version.is_none());
    }

    #[test]
    fn grants_reach_a_fixed_point_with_cycles_and_late_shallower_paths() {
        let conn = database::test_connection();
        let c = crawl(&conn, "prompt", 5, 30);
        let mut chain = c.seed;
        for step in 1..=3 {
            chain = c.link(&conn, chain, &format!("https://docs.x/guide/c{step}"));
        }
        let x = c.link(&conn, chain, "https://docs.x/guide/x");
        let y = c.link(&conn, x, "https://docs.x/guide/y");
        c.link(&conn, y, "https://docs.x/guide/x");
        let z = c.link(&conn, y, "https://docs.x/guide/z");
        c.recompute(&conn);
        assert_eq!(
            (
                c.min_depth(&conn, x),
                c.min_depth(&conn, y),
                c.min_depth(&conn, z)
            ),
            (Some(4), Some(5), None)
        );
        assert_eq!(
            c.node(&conn, z).skip_reason.as_deref(),
            Some("depth_capped")
        );

        // A shallower path found later lowers every depth downstream, through the cycle.
        c.link(&conn, c.seed, "https://docs.x/guide/x");
        c.recompute(&conn);
        assert_eq!(
            (
                c.min_depth(&conn, x),
                c.min_depth(&conn, y),
                c.min_depth(&conn, z)
            ),
            (Some(1), Some(2), Some(3))
        );
        assert_eq!(c.node(&conn, z).acquisition_state, "queued");

        // The same graph discovered in the opposite order gives the same grants.
        let d = crawl(&conn, "prompt", 5, 30);
        let x2 = d.link(&conn, d.seed, "https://docs.x/guide/x");
        let y2 = d.link(&conn, x2, "https://docs.x/guide/y");
        let z2 = d.link(&conn, y2, "https://docs.x/guide/z");
        d.link(&conn, y2, "https://docs.x/guide/x");
        let mut chain = d.seed;
        for step in 1..=3 {
            chain = d.link(&conn, chain, &format!("https://docs.x/guide/c{step}"));
        }
        d.link(&conn, chain, "https://docs.x/guide/x");
        d.recompute(&conn);
        for (a, b) in [(x, x2), (y, y2), (z, z2)] {
            assert_eq!(c.grants(&conn, a), d.grants(&conn, b));
        }
    }

    #[test]
    fn host_denial_is_sticky_for_future_links_and_only_an_override_lifts_it() {
        let conn = database::test_connection();
        let c = crawl(&conn, "prompt", 5, 30);
        let first = c.link(&conn, c.seed, "https://spam.io/a");
        c.recompute(&conn);
        let deny = c.run(&conn, "deny_host", json!({"host": "WWW.Spam.io"}));
        assert_eq!(deny.denied_count, 1);
        let later = c.link(&conn, c.seed, "https://spam.io/b");
        c.recompute(&conn);
        assert_eq!(c.node(&conn, later).review_state, "denied");

        // Bulk and future approvals don't override a host denial.
        let bulk = c.run(&conn, "approve_all_pending", json!({}));
        assert_eq!(bulk.queued_count, 0);
        c.run(&conn, "preapprove_external", json!({}));
        assert_eq!(c.node(&conn, later).review_state, "denied");
        c.run(&conn, "approve", json!({"node_ids": [later]}));
        assert_eq!(c.node(&conn, later).review_state, "denied");

        let over = c.run(
            &conn,
            "override_denied",
            json!({"node_ids": [later], "mode": "page"}),
        );
        assert_eq!(over.queued_count, 1);
        assert_eq!(c.node(&conn, later).review_state, "approved");
        assert_eq!(c.node(&conn, first).review_state, "denied");
        let newest = c.link(&conn, c.seed, "https://spam.io/c");
        c.recompute(&conn);
        assert_eq!(c.node(&conn, newest).review_state, "denied");

        // Preapproving external links continues to other hosts.
        let fine = c.link(&conn, c.seed, "https://fine.org/a");
        c.recompute(&conn);
        assert_eq!(c.node(&conn, fine).acquisition_state, "queued");
    }

    #[test]
    fn host_cap_defers_bulk_overflow_and_supports_undo_replay_and_staleness() {
        let conn = database::test_connection();
        let c = crawl(&conn, "prompt", 5, 30);
        let ids: Vec<i64> = (0..35)
            .map(|i| c.link(&conn, c.seed, &format!("https://big.org/p{i}")))
            .collect();
        // The last five are recommended, so they must be among the queued ones.
        for id in &ids[30..] {
            conn.execute(
                "UPDATE crawl_nodes SET classifier_verdict = 'recommended' WHERE id = ?1",
                [id],
            )
            .unwrap();
        }
        c.recompute(&conn);

        let cmd = c.command(
            &conn,
            "approve_host",
            json!({"host": "big.org", "mode": "page"}),
        );
        let bulk = apply_command(&conn, &c.job, ACTOR, &cmd).unwrap();
        assert_eq!(
            (bulk.queued_count, bulk.deferred_by_host_cap_count),
            (30, 5)
        );
        assert_eq!(bulk.deferred_node_ids, ids[25..30].to_vec());
        for id in &ids[30..] {
            assert_eq!(c.node(&conn, *id).acquisition_state, "queued");
        }
        let held = c.node(&conn, ids[25]);
        assert_eq!(
            (held.review_state.as_str(), held.skip_reason.as_deref()),
            ("pending_review", Some("host_budget"))
        );
        assert_eq!(
            store::host_slots(&conn, &c.run, "big.org").unwrap(),
            (0, 30)
        );

        // Replay returns the stored response without applying anything again.
        let again = apply_command(&conn, &c.job, ACTOR, &cmd).unwrap();
        assert!(again.replayed);
        assert_eq!(
            again,
            CommandResponse {
                replayed: true,
                ..bulk.clone()
            }
        );
        assert_eq!(
            store::host_slots(&conn, &c.run, "big.org").unwrap(),
            (0, 30)
        );
        // … even though its expected version is stale now; another actor or payload conflicts.
        assert_eq!(
            apply_command(&conn, &c.job, "user_bob", &cmd)
                .unwrap_err()
                .code,
            "command_conflict"
        );
        let mut changed = cmd.clone();
        changed.params.insert("mode".into(), json!("site"));
        assert_eq!(
            apply_command(&conn, &c.job, ACTOR, &changed)
                .unwrap_err()
                .code,
            "command_conflict"
        );
        let mut stale = c.command(&conn, "approve", json!({"node_ids": [ids[25]]}));
        stale.expected_policy_version -= 1;
        assert_eq!(
            apply_command(&conn, &c.job, ACTOR, &stale)
                .unwrap_err()
                .code,
            "stale_policy_version"
        );
        let mut stale = c.command(&conn, "approve_all_pending", json!({}));
        stale.expected_classifier_revision = Some(-1);
        assert_eq!(
            apply_command(&conn, &c.job, ACTOR, &stale)
                .unwrap_err()
                .code,
            "stale_classifier_revision"
        );

        // A single approval at the cap is refused.
        let full = c.fail(&conn, "approve", json!({"node_ids": [ids[25]]}));
        assert_eq!((full.status, full.code), (409, "host_budget_reached"));

        // Undo reverts what hasn't started; a started one is reported.
        conn.execute(
            "UPDATE crawl_nodes SET acquisition_state = 'in_progress' WHERE id = ?1",
            [ids[0]],
        )
        .unwrap();
        let undo = c.run(&conn, "undo", json!({"command_id": bulk.command_id}));
        assert_eq!((undo.reverted_count, undo.already_started_count), (29, 1));
        assert_eq!(store::host_slots(&conn, &c.run, "big.org").unwrap(), (0, 1));
        assert_eq!(c.node(&conn, ids[25]).skip_reason, None);
        assert_eq!(c.node(&conn, ids[1]).review_state, "pending_review");
        let twice = c.fail(&conn, "undo", json!({"command_id": bulk.command_id}));
        assert_eq!(twice.code, "command_conflict");
    }

    #[test]
    fn undo_keeps_an_independent_approval_of_the_same_link() {
        let conn = database::test_connection();
        let c = crawl(&conn, "prompt", 5, 30);
        let n = c.link(&conn, c.seed, "https://one.org/a");
        let m = c.link(&conn, c.seed, "https://two.org/b");
        c.recompute(&conn);
        c.run(&conn, "approve", json!({"node_ids": [n]}));
        let both = c.run(&conn, "approve", json!({"node_ids": [n, m]}));
        let undo = c.run(&conn, "undo", json!({"command_id": both.command_id}));
        assert_eq!(undo.reverted_count, 1);
        assert_eq!(c.node(&conn, n).acquisition_state, "queued");
        assert_eq!(c.node(&conn, m).review_state, "pending_review");
        assert_eq!(
            c.grants(&conn, n),
            vec![("same_host_branch".to_string(), 1)]
        );
    }

    #[test]
    fn saved_pages_survive_lost_authority_and_finish_settles_the_queue() {
        let conn = database::test_connection();
        let c = crawl(&conn, "prompt", 5, 30);
        let x = c.link(&conn, c.seed, "https://ext.org/a");
        c.recompute(&conn);
        let approval = c.run(&conn, "approve", json!({"node_ids": [x]}));
        c.save(&conn, x);
        let child = c.link(&conn, x, "https://ext.org/b");
        let pending = c.link(&conn, c.seed, "https://else.org/a");
        c.recompute(&conn);
        assert_eq!(c.node(&conn, child).acquisition_state, "queued");
        assert_eq!(store::host_slots(&conn, &c.run, "ext.org").unwrap(), (1, 1));

        c.run(&conn, "deny_host", json!({"host": "ext.org"}));
        assert_eq!(c.node(&conn, x).acquisition_state, "saved");
        assert_eq!(c.node(&conn, child).acquisition_state, "unfetched");
        assert_eq!(store::host_slots(&conn, &c.run, "ext.org").unwrap(), (1, 0));
        let undo = c.run(&conn, "undo", json!({"command_id": approval.command_id}));
        assert_eq!(undo.already_started_count, 1);
        assert_eq!(c.node(&conn, x).acquisition_state, "saved");

        let finish = c.run(&conn, "finish", json!({}));
        assert!(!finish.undo_available);
        assert_eq!(c.node(&conn, pending).review_state, "finished_skipped");
        assert_eq!(
            c.fail(&conn, "approve", json!({"node_ids": [pending]}))
                .code,
            "crawl_finished"
        );
    }

    #[test]
    fn crawls_are_isolated_and_reads_page_stably() {
        let conn = database::test_connection();
        let c = crawl(&conn, "prompt", 5, 30);
        let other = crawl(&conn, "prompt", 5, 30);
        let foreign = other.link(&conn, other.seed, "https://other.org/x");
        for i in 0..120 {
            let host = format!("h{}.org", i % 7);
            c.link(&conn, c.seed, &format!("https://{host}/p{i}"));
        }
        c.recompute(&conn);
        other.recompute(&conn);

        let err = c.fail(&conn, "approve", json!({"node_ids": [foreign]}));
        assert_eq!((err.status, err.code), (404, "not_found"));
        assert!(node_detail(&conn, &c.job, foreign).unwrap().is_none());
        assert!(
            tree(
                &conn,
                &c.job,
                &TreeQuery {
                    parent: Some(foreign),
                    ..TreeQuery::default()
                }
            )
            .is_err()
        );
        // The same client command ID in another crawl is an independent command.
        let shared = c.command(&conn, "deny", json!({"node_ids": [foreign]}));
        let mut theirs = other.command(&conn, "deny", json!({"node_ids": [foreign]}));
        theirs.client_command_id = shared.client_command_id.clone();
        assert!(
            !apply_command(&conn, &other.job, ACTOR, &theirs)
                .unwrap()
                .replayed
        );

        let query = NodesQuery {
            review_state: Some("pending_review".into()),
            limit: Some(50),
            ..NodesQuery::default()
        };
        let mut seen = Vec::new();
        let mut page = nodes(&conn, &c.job, &query).unwrap();
        assert_eq!(page.total, 120);
        let first_cursor = page.next_cursor.clone();
        // Links discovered while paging don't shift pages.
        c.link(&conn, c.seed, "https://late.org/a");
        c.recompute(&conn);
        loop {
            assert_eq!(page.total, 120);
            seen.extend(page.nodes.iter().map(|n| n.id));
            let Some(cursor) = page.next_cursor.clone() else {
                break;
            };
            page = nodes(
                &conn,
                &c.job,
                &NodesQuery {
                    cursor: Some(cursor),
                    ..query.clone()
                },
            )
            .unwrap();
        }
        let unique: HashSet<_> = seen.iter().collect();
        assert_eq!((seen.len(), unique.len()), (120, 120));
        assert!(seen.windows(2).all(|w| w[0] < w[1]));
        assert!(page.nodes.iter().all(|n| n.parent_id == Some(c.seed)));
        // A cursor belongs to its crawl and query.
        let wrong = NodesQuery {
            cursor: first_cursor.clone(),
            ..NodesQuery::default()
        };
        assert!(nodes(&conn, &other.job, &wrong).is_err());
        assert!(nodes(&conn, &c.job, &wrong).is_err());

        let view = tree(
            &conn,
            &c.job,
            &TreeQuery {
                host_limit: Some(3),
                ..TreeQuery::default()
            },
        )
        .unwrap();
        assert_eq!(view.lineage.len(), 1);
        assert_eq!(
            (view.external.total_hosts, view.external.total_urls),
            (8, 121)
        );
        let counts: Vec<i64> = view.external.hosts.iter().map(|h| h.count).collect();
        // 120 links over 7 hosts: h0 has 18, the rest 17 (ties by name), plus late.org.
        assert_eq!(counts, vec![18, 17, 17]);
        let next = tree(
            &conn,
            &c.job,
            &TreeQuery {
                host_limit: Some(3),
                host_cursor: view.external.next_cursor.clone(),
                ..TreeQuery::default()
            },
        )
        .unwrap();
        assert_eq!(next.external.hosts[0].host, "h3.org");
        assert_eq!(view.external.hosts[0].host, "h0.org");
        assert_eq!(next.external.hosts[0].pending, 17);
    }

    #[test]
    fn commands_are_validated_and_classifier_gated_after_replay() {
        let conn = database::test_connection();
        let c = crawl(&conn, "prompt", 5, 30);
        let x = c.link(&conn, c.seed, "https://ext.org/a");
        c.recompute(&conn);
        for (action, params) in [
            ("approve", json!({"node_ids": []})),
            ("approve", json!({"node_ids": [x, x]})),
            ("approve", json!({"node_ids": [x], "mode": "everything"})),
            ("approve", json!({"node_ids": [x], "extra": 1})),
            ("deny_host", json!({"host": "https://ext.org/path"})),
            ("explode", json!({})),
            ("classify", json!({})),
        ] {
            assert_eq!(
                c.fail(&conn, action, params).code,
                "invalid_command",
                "{action}"
            );
        }
        let mut bad_id = c.command(&conn, "finish", json!({}));
        bad_id.client_command_id = "not-a-uuid".into();
        assert_eq!(
            apply_command(&conn, &c.job, ACTOR, &bad_id)
                .unwrap_err()
                .code,
            "invalid_command"
        );

        conn.execute("UPDATE crawl_sessions SET classifier_enabled = 1", [])
            .unwrap();
        let cmd = c.command(&conn, "classify", json!({"limit": 25}));
        let first = apply_command(&conn, &c.job, ACTOR, &cmd).unwrap();
        conn.execute("UPDATE crawl_sessions SET classifier_enabled = 0", [])
            .unwrap();
        assert!(
            command_replay(&conn, &c.job, ACTOR, &cmd)
                .unwrap()
                .unwrap()
                .replayed
        );
        assert_eq!(
            apply_command(&conn, &c.job, ACTOR, &cmd)
                .unwrap()
                .command_id,
            first.command_id
        );
    }
}
