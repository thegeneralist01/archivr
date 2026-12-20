//! Grant propagation and page-slot reservation for durable crawls.
//!
//! [`recompute`] rebuilds every derived grant from the engine's seed root and the active
//! `crawl_policies` rows as a least fixed point over the crawl graph, so the result never
//! depends on discovery or decision order. A grant is an authority `(mode, scope, branch root)`
//! with its own minimum depth. Authorities never combine: the depth one authority reaches a
//! node at never lends hops to another authority on the same node, and a page-only grant never
//! expands. Explicit approvals are anchored at a node but take effect at the depth an expanding
//! authority actually reaches it, so a branch barrier also cuts approvals behind it.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, VecDeque};

use anyhow::{Context, Result};
use rusqlite::{Connection, params};

use crate::database::{
    self,
    crawl_store::{self as store, NodeRow, SessionRow},
};

/// Skip reasons [`recompute`] derives itself. Any other reason is a terminal engine skip
/// (robots, files excluded, too large, blocked redirect …) and is never re-queued.
pub(crate) const SOFT_SKIP_REASONS: &[&str] = &[
    "denied",
    "branch_denied",
    "depth_capped",
    "unreachable",
    "host_budget",
    "global_budget",
];

pub(crate) fn is_hard_skip(reason: Option<&str>) -> bool {
    reason.is_some_and(|r| !SOFT_SKIP_REASONS.contains(&r))
}

/// One active (not reverted) `crawl_policies` row.
#[derive(Debug, Clone)]
pub(crate) struct Policy {
    pub version: i64,
    pub source: String,
    pub source_node: Option<i64>,
    pub target: String,
    pub value: Option<String>,
    pub action: String,
    pub applies: String,
}

impl Policy {
    fn matches(&self, n: &NodeRow) -> bool {
        let value = self.value.as_deref();
        match self.target.as_str() {
            "node" => value.and_then(|v| v.parse::<i64>().ok()) == Some(n.id),
            "host" => value == Some(n.normalized_host.as_str()),
            "scope_bucket" => value == Some(n.scope_bucket.as_str()),
            "all_external" => n.scope_bucket != "in_scope",
            _ => false,
        }
    }

    /// The node an explicit approval is anchored at; `None` for job-wide rules and denials.
    fn anchor(&self) -> Option<i64> {
        if self.action == "deny" || self.source == "job_wide" {
            return None;
        }
        self.source_node.or_else(|| {
            (self.target == "node")
                .then(|| self.value.as_deref()?.parse().ok())
                .flatten()
        })
    }
}

pub(crate) fn policies(conn: &Connection, run_uid: &str) -> Result<Vec<Policy>> {
    let mut stmt = conn.prepare_cached(
        "SELECT policy_version, source_scope_kind, source_node_id, target_scope_kind, target_value, \
         action, applies_to FROM crawl_policies \
         WHERE run_uid = ?1 AND reverted_by_version IS NULL ORDER BY policy_version, id",
    )?;
    let rows = stmt
        .query_map([run_uid], |r| {
            Ok(Policy {
                version: r.get(0)?,
                source: r.get(1)?,
                source_node: r.get(2)?,
                target: r.get(3)?,
                value: r.get(4)?,
                action: r.get(5)?,
                applies: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// Sticky URL and host denials, and the explicit overrides that lift them. The newest of a
/// deny and an override wins, so a later host denial covers an earlier override too.
pub(crate) struct Denials {
    node: HashMap<i64, i64>,
    host: HashMap<String, i64>,
    overrides: HashMap<i64, i64>,
}

fn raise<K: std::hash::Hash + Eq>(map: &mut HashMap<K, i64>, key: K, version: i64) {
    let slot = map.entry(key).or_insert(version);
    *slot = (*slot).max(version);
}

impl Denials {
    pub(crate) fn new(policies: &[Policy]) -> Self {
        let mut d = Self {
            node: HashMap::new(),
            host: HashMap::new(),
            overrides: HashMap::new(),
        };
        for p in policies {
            if p.action == "deny" && p.source != "branch_subtree" {
                match (p.target.as_str(), p.value.as_deref()) {
                    ("node", Some(v)) => {
                        if let Ok(id) = v.parse() {
                            raise(&mut d.node, id, p.version);
                        }
                    }
                    ("host", Some(v)) => raise(&mut d.host, v.to_string(), p.version),
                    _ => {}
                }
            } else if p.applies == "explicit_override"
                && let Some(id) = p.anchor()
            {
                raise(&mut d.overrides, id, p.version);
            }
        }
        d
    }

    pub(crate) fn denied(&self, n: &NodeRow) -> bool {
        let deny = self
            .node
            .get(&n.id)
            .copied()
            .max(self.host.get(&n.normalized_host).copied());
        deny.is_some_and(|d| self.overrides.get(&n.id).is_none_or(|o| *o <= d))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Authority {
    mode: &'static str,
    scope: String,
    root: i64,
}

fn static_mode(mode: &str) -> Option<&'static str> {
    [
        "fetch_only",
        "in_scope_crawl",
        "same_host_branch",
        "prefix_branch",
        "branch_all_external",
    ]
    .into_iter()
    .find(|m| *m == mode)
}

impl Authority {
    fn fetch_only(root: i64) -> Self {
        Self {
            mode: "fetch_only",
            scope: String::new(),
            root,
        }
    }

    /// Whether this authority continues to `n` on its own.
    fn allows(&self, n: &NodeRow) -> bool {
        match self.mode {
            "in_scope_crawl" => n.scope_bucket == "in_scope",
            "same_host_branch" => n.normalized_host == self.scope,
            "prefix_branch" => n.fetch_url.starts_with(&self.scope),
            "branch_all_external" => true,
            _ => false,
        }
    }

    /// The authority carried onto `n`; files never continue.
    fn onto(&self, n: &NodeRow) -> Self {
        if n.entity_hint == "file" {
            Self::fetch_only(self.root)
        } else {
            self.clone()
        }
    }
}

/// The authority an approval action gives `n`. Approving a page is `fetch_only`; approving a
/// site continues along `n`'s host; approving a branch continues to every host below it.
fn approval(action: &str, n: &NodeRow, root: i64) -> Authority {
    if n.entity_hint == "file" || action == "approve_page" {
        return Authority::fetch_only(root);
    }
    if action == "approve_all_external" {
        Authority {
            mode: "branch_all_external",
            scope: String::new(),
            root,
        }
    } else {
        Authority {
            mode: "same_host_branch",
            scope: n.normalized_host.clone(),
            root,
        }
    }
}

/// Dijkstra over `(node, authority)` states; edge cost is 1 for links and 0 for redirects.
struct Search {
    max_depth: i64,
    auths: Vec<Authority>,
    ids: HashMap<Authority, usize>,
    best: HashMap<(usize, usize), i64>,
    heap: BinaryHeap<Reverse<(i64, usize, usize)>>,
}

impl Search {
    fn offer(&mut self, node: usize, a: Authority, depth: i64) {
        if depth > self.max_depth {
            return;
        }
        let id = match self.ids.get(&a) {
            Some(&id) => id,
            None => {
                let id = self.auths.len();
                self.ids.insert(a.clone(), id);
                self.auths.push(a);
                id
            }
        };
        let slot = self.best.entry((node, id)).or_insert(i64::MAX);
        if depth < *slot {
            *slot = depth;
            self.heap.push(Reverse((depth, node, id)));
        }
    }
}

type GrantKey = (i64, String, String, i64);

/// Recomputes grants, review states and queue reservations of a run to a fixed point. Runs
/// inside the caller's transaction. Saved, in-progress and failed acquisitions are never
/// rolled back; queued nodes that lost every grant are unqueued and release their slot.
pub(crate) fn recompute(conn: &Connection, s: &SessionRow) -> Result<()> {
    // Decisions may have changed the mode or the finish flag since the caller read `s`.
    let s = &store::session_by_job(conn, &s.job_uid)?.context("missing crawl session")?;
    let nodes = store::nodes_where(conn, &s.run_uid, "1")?;
    let count = nodes.len();
    let index: HashMap<i64, usize> = nodes.iter().enumerate().map(|(i, n)| (n.id, i)).collect();
    let ps = policies(conn, &s.run_uid)?;
    let denials = Denials::new(&ps);
    let denied: Vec<bool> = nodes.iter().map(|n| denials.denied(n)).collect();
    let mut barrier: Vec<Option<i64>> = vec![None; count];
    let mut anchored: HashMap<usize, Vec<&Policy>> = HashMap::new();
    let mut job_wide: Vec<&Policy> = Vec::new();
    for p in &ps {
        if p.action == "deny" {
            if p.source == "branch_subtree"
                && let Some(&i) = p.source_node.and_then(|id| index.get(&id))
            {
                barrier[i] = Some(barrier[i].map_or(p.version, |v| v.max(p.version)));
            }
        } else if let Some(id) = p.anchor() {
            if let Some(&i) = index.get(&id) {
                anchored.entry(i).or_default().push(p);
            }
        } else if p.applies == "future_and_pending" {
            job_wide.push(p);
        }
    }

    let mut edges: Vec<Vec<(usize, i64)>> = vec![Vec::new(); count];
    {
        let mut stmt = conn.prepare_cached(
            "SELECT from_node_id, to_node_id, edge_kind FROM crawl_edges WHERE run_uid = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map([&s.run_uid], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (from, to, kind) = row?;
            if let (Some(&f), Some(&t)) = (index.get(&from), index.get(&to)) {
                edges[f].push((t, i64::from(kind != "redirect")));
            }
        }
    }

    // Command-free root rows are the engine's own (the seed); they survive every rebuild.
    let mut existing: HashMap<GrantKey, (i64, bool)> = HashMap::new();
    let mut roots: Vec<(usize, Authority, i64)> = Vec::new();
    {
        let mut stmt = conn.prepare_cached(
            "SELECT node_id, grant_mode, scope_key, branch_root_node_id, min_depth, \
             origin = 'root' AND command_id IS NULL FROM crawl_node_grants WHERE run_uid = ?1",
        )?;
        let rows = stmt.query_map([&s.run_uid], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, bool>(5)?,
            ))
        })?;
        for row in rows {
            let (node, mode, scope, root, depth, engine_root) = row?;
            if engine_root && let (Some(&i), Some(mode)) = (index.get(&node), static_mode(&mode)) {
                roots.push((
                    i,
                    Authority {
                        mode,
                        scope: scope.clone(),
                        root,
                    },
                    depth,
                ));
            }
            existing.insert((node, mode, scope, root), (depth, engine_root));
        }
    }
    let (in_scope_key, in_scope_root) = roots
        .iter()
        .find(|(_, a, _)| a.mode == "in_scope_crawl")
        .map(|(_, a, _)| (a.scope.clone(), a.root))
        .unwrap_or_else(|| (s.scope_url.clone().unwrap_or_default(), 0));

    let mut search = Search {
        max_depth: s.max_depth,
        auths: Vec::new(),
        ids: HashMap::new(),
        best: HashMap::new(),
        heap: BinaryHeap::new(),
    };
    for (i, a, depth) in roots {
        if !denied[i] {
            search.offer(i, a, depth);
        }
    }
    // Shortest depth any expanding authority reaches a node at, even past the depth limit.
    let mut reach: Vec<Option<i64>> = vec![None; count];
    while let Some(Reverse((depth, i, a))) = search.heap.pop() {
        if search.best.get(&(i, a)) != Some(&depth) {
            continue;
        }
        let auth = search.auths[a].clone();
        if auth.mode == "fetch_only" || barrier[i].is_some() || nodes[i].entity_hint == "file" {
            continue;
        }
        for &(t, cost) in &edges[i] {
            if denied[t] {
                continue;
            }
            let next = depth + cost;
            reach[t] = Some(reach[t].map_or(next, |r| r.min(next)));
            if next > s.max_depth {
                continue;
            }
            let n = &nodes[t];
            if auth.allows(n) {
                search.offer(t, auth.onto(n), next);
            }
            // Automatic and policy grants start at this authority's depth on this edge,
            // never at the target's unrelated shortest grant.
            if n.scope_bucket == "in_scope" {
                let a = Authority {
                    mode: "in_scope_crawl",
                    scope: in_scope_key.clone(),
                    root: in_scope_root,
                };
                search.offer(t, a.onto(n), next);
            } else if s.external_mode == "preapprove_all" {
                search.offer(t, approval("approve_site_branch", n, 0), next);
            }
            for p in job_wide.iter().filter(|p| p.matches(n)) {
                search.offer(t, approval(&p.action, n, 0), next);
            }
            if let Some(list) = anchored.get(&t) {
                for p in list {
                    search.offer(t, approval(&p.action, n, n.id), next);
                }
            }
        }
    }

    let mut grant_depth: Vec<Option<i64>> = vec![None; count];
    let mut desired: HashMap<GrantKey, i64> = HashMap::with_capacity(search.best.len());
    for (&(i, a), &depth) in &search.best {
        grant_depth[i] = Some(grant_depth[i].map_or(depth, |d| d.min(depth)));
        let auth = &search.auths[a];
        desired.insert(
            (
                nodes[i].id,
                auth.mode.to_string(),
                auth.scope.clone(),
                auth.root,
            ),
            depth,
        );
    }
    write_grants(conn, s, &existing, &desired)?;

    // Nodes only reachable through a branch barrier.
    let mut branch_denied = vec![false; count];
    let mut queue: VecDeque<usize> = (0..count).filter(|&i| barrier[i].is_some()).collect();
    while let Some(i) = queue.pop_front() {
        for &(t, _) in &edges[i] {
            if !branch_denied[t] && grant_depth[t].is_none() && reach[t].is_none() && !denied[t] {
                branch_denied[t] = true;
                queue.push_back(t);
            }
        }
    }

    struct Plan<'a> {
        acquisition: &'a str,
        review: &'a str,
        skip: Option<&'a str>,
        reserve: bool,
    }
    let mut plans: Vec<Option<Plan>> = Vec::with_capacity(count);
    for (i, n) in nodes.iter().enumerate() {
        let mutable = matches!(n.acquisition_state.as_str(), "unfetched" | "queued")
            && !matches!(
                n.review_state.as_str(),
                "finished_skipped" | "cancelled_skipped"
            );
        if !mutable {
            plans.push(None);
            continue;
        }
        let hard = is_hard_skip(n.skip_reason.as_deref());
        let (review, skip, granted) = if denied[i] {
            let skip = if hard {
                n.skip_reason.as_deref()
            } else {
                Some("denied")
            };
            ("denied", skip, false)
        } else if hard {
            (n.review_state.as_str(), n.skip_reason.as_deref(), false)
        } else if grant_depth[i].is_some() {
            let review = if n.scope_bucket == "in_scope" {
                "auto"
            } else {
                "approved"
            };
            (review, None, true)
        } else if branch_denied[i] {
            ("denied", Some("branch_denied"), false)
        } else if reach[i].is_some_and(|r| r <= s.max_depth) {
            // A bulk approval deferred by the host cap keeps its marker until reviewed again.
            let skip = (n.skip_reason.as_deref() == Some("host_budget")).then_some("host_budget");
            ("pending_review", skip, false)
        } else if reach[i].is_some() || n.first_discovered_depth > s.max_depth {
            ("auto", Some("depth_capped"), false)
        } else {
            ("auto", Some("unreachable"), false)
        };
        let keep_queue = granted && n.acquisition_state == "queued";
        if !keep_queue && n.budget_reserved {
            release_reservation(conn, s, n)?;
        }
        plans.push(Some(Plan {
            acquisition: if keep_queue { "queued" } else { "unfetched" },
            review,
            skip,
            reserve: false,
        }));
    }

    if !s.finish_requested {
        let (committed, queued): (i64, i64) = conn.query_row(
            "SELECT global_slots_committed, global_slots_queued FROM crawl_sessions WHERE run_uid = ?1",
            [&s.run_uid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut remaining = (s.max_pages - committed - queued).max(0);
        let mut host_used: HashMap<String, i64> = HashMap::new();
        {
            let mut stmt = conn.prepare_cached(
                "SELECT normalized_host, slots_committed + slots_queued FROM crawl_host_budget \
                 WHERE run_uid = ?1",
            )?;
            for row in stmt.query_map([&s.run_uid], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })? {
                let (host, used) = row?;
                host_used.insert(host, used);
            }
        }
        let mut candidates: Vec<usize> = (0..count)
            .filter(|&i| {
                plans[i]
                    .as_ref()
                    .is_some_and(|p| p.acquisition == "unfetched" && p.review != "denied")
                    && grant_depth[i].is_some()
                    && !is_hard_skip(nodes[i].skip_reason.as_deref())
                    && !denied[i]
            })
            .collect();
        candidates.sort_by_key(|&i| {
            let n = &nodes[i];
            (
                verdict_rank(&n.classifier_verdict),
                grant_depth[i],
                n.discovery_ordinal,
                n.id,
            )
        });
        for i in candidates {
            let n = &nodes[i];
            let plan = plans[i].as_mut().expect("candidate has a plan");
            let external = n.scope_bucket == "external_host";
            let used = host_used.entry(n.normalized_host.clone()).or_insert(0);
            if external
                && s.max_pages_per_external_host > 0
                && *used >= s.max_pages_per_external_host
            {
                plan.skip = Some("host_budget");
            } else if remaining == 0 {
                plan.skip = Some("global_budget");
            } else {
                plan.acquisition = "queued";
                plan.reserve = true;
                remaining -= 1;
                if external {
                    *used += 1;
                }
            }
        }
    }

    let now = database::now_timestamp();
    let mut reserved_total = 0;
    let mut reserved_hosts: HashMap<&str, i64> = HashMap::new();
    for (i, n) in nodes.iter().enumerate() {
        let barrier = barrier[i];
        let Some(plan) = &plans[i] else {
            if n.expansion_denied_version != barrier {
                conn.execute(
                    "UPDATE crawl_nodes SET expansion_denied_version = ?2 WHERE id = ?1",
                    params![n.id, barrier],
                )?;
            }
            continue;
        };
        if plan.reserve {
            reserved_total += 1;
            if n.scope_bucket == "external_host" {
                *reserved_hosts
                    .entry(n.normalized_host.as_str())
                    .or_insert(0) += 1;
            }
        }
        let unchanged = n.acquisition_state == plan.acquisition
            && n.review_state == plan.review
            && n.skip_reason.as_deref() == plan.skip
            && n.expansion_denied_version == barrier
            && !plan.reserve;
        if unchanged {
            continue;
        }
        conn.execute(
            "UPDATE crawl_nodes SET acquisition_state = ?2, review_state = ?3, skip_reason = ?4, \
             expansion_denied_version = ?5, budget_reserved = budget_reserved OR ?6, updated_at = ?7 \
             WHERE id = ?1",
            params![
                n.id,
                plan.acquisition,
                plan.review,
                plan.skip,
                barrier,
                plan.reserve,
                now
            ],
        )?;
    }
    if reserved_total > 0 {
        conn.execute(
            "UPDATE crawl_sessions SET global_slots_queued = global_slots_queued + ?2 WHERE run_uid = ?1",
            params![s.run_uid, reserved_total],
        )?;
    }
    for (host, delta) in reserved_hosts {
        store::adjust_host_queued(conn, &s.run_uid, host, delta)?;
    }
    Ok(())
}

/// Bulk and automatic queue order: recommended, then maybe/unclassified, then skip.
pub(crate) fn verdict_rank(verdict: &str) -> u8 {
    match verdict {
        "recommended" => 0,
        "skip" => 2,
        _ => 1,
    }
}

fn write_grants(
    conn: &Connection,
    s: &SessionRow,
    existing: &HashMap<GrantKey, (i64, bool)>,
    desired: &HashMap<GrantKey, i64>,
) -> Result<()> {
    let mut delete = conn.prepare_cached(
        "DELETE FROM crawl_node_grants WHERE run_uid = ?1 AND node_id = ?2 AND grant_mode = ?3 \
         AND scope_key = ?4 AND branch_root_node_id = ?5",
    )?;
    for (key, (_, engine_root)) in existing {
        if !engine_root && !desired.contains_key(key) {
            delete.execute(params![s.run_uid, key.0, key.1, key.2, key.3])?;
        }
    }
    let mut upsert = conn.prepare_cached(
        "INSERT INTO crawl_node_grants (run_uid, node_id, grant_mode, scope_key, branch_root_node_id, \
         min_depth, policy_version, origin) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'derived') \
         ON CONFLICT(run_uid, node_id, grant_mode, scope_key, branch_root_node_id) \
         DO UPDATE SET min_depth = excluded.min_depth, policy_version = excluded.policy_version",
    )?;
    for (key, depth) in desired {
        if existing.get(key).map(|(d, _)| *d) != Some(*depth) {
            upsert.execute(params![
                s.run_uid,
                key.0,
                key.1,
                key.2,
                key.3,
                depth,
                s.policy_version
            ])?;
        }
    }
    Ok(())
}

/// Returns a node's reserved slot (queued work that was skipped, failed or unqueued).
pub(crate) fn release_reservation(conn: &Connection, s: &SessionRow, n: &NodeRow) -> Result<()> {
    let changed = conn.execute(
        "UPDATE crawl_nodes SET budget_reserved = 0 WHERE run_uid = ?1 AND id = ?2 AND budget_reserved = 1",
        params![s.run_uid, n.id],
    )?;
    if changed > 0 {
        conn.execute(
            "UPDATE crawl_sessions SET global_slots_queued = MAX(global_slots_queued - 1, 0) WHERE run_uid = ?1",
            [&s.run_uid],
        )?;
        if n.scope_bucket == "external_host" {
            store::adjust_host_queued(conn, &s.run_uid, &n.normalized_host, -1)?;
        }
    }
    Ok(())
}

/// Counts a saved node against the global and host caps, moving its reservation (if any)
/// from queued to committed.
pub(crate) fn commit_reservation(conn: &Connection, s: &SessionRow, n: &NodeRow) -> Result<()> {
    let reserved = conn.execute(
        "UPDATE crawl_nodes SET budget_reserved = 0 WHERE run_uid = ?1 AND id = ?2 AND budget_reserved = 1",
        params![s.run_uid, n.id],
    )? > 0;
    conn.execute(
        "UPDATE crawl_sessions SET global_slots_committed = global_slots_committed + 1, \
         global_slots_queued = MAX(global_slots_queued - ?2, 0) WHERE run_uid = ?1",
        params![s.run_uid, i64::from(reserved)],
    )?;
    if n.scope_bucket == "external_host" {
        if reserved {
            store::commit_host_slot(conn, &s.run_uid, &n.normalized_host)?;
        } else {
            conn.execute(
                "INSERT INTO crawl_host_budget (run_uid, normalized_host, slots_committed) VALUES (?1, ?2, 1) \
                 ON CONFLICT(run_uid, normalized_host) DO UPDATE SET slots_committed = slots_committed + 1",
                params![s.run_uid, n.normalized_host],
            )?;
        }
    }
    Ok(())
}
