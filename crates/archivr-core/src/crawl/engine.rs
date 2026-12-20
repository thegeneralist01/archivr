//! Short leased slices: network and hashing outside transactions, fenced publication inside them.
use std::{
    cell::RefCell,
    collections::HashMap,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::Url;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    CRAWL_FILE_TIMEOUT, CRAWL_PAGE_TIMEOUT, CrawlFetcher, CrawlOptions, CrawlProgress, CrawlScope,
    ExternalMode, MAX_PAGES_PER_EXTERNAL_HOST_CAP, MIB, classify, grants,
    robots::{self, Robots, RobotsFetch},
    url::{self, ScopeRule},
};
use crate::{
    archive::ArchivePaths,
    blob_reader::BlobReader,
    browser_session::{BrowserSession, merge_cookies},
    capture::{self, CaptureConfig, CaptureResult, Source, WebPageFetch, resolve_cookies_for_url},
    database::{
        self, ArchiveRun, ArchiveRunItem,
        crawl_store::{self as store, GrantRow, NewNode, NodeRow, SessionRow},
    },
    downloader::{
        http::{self, PageProbe, UrlKind},
        singlefile::{CollectedLink, LocalStorageSeed},
    },
    net_guard::{BrowserGuard, EgressPolicy, Fetched, HopAuthorizer, NavigationBlocked},
};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureRecipe {
    pub ublock_enabled: Option<bool>,
    pub cookie_ext_enabled: Option<bool>,
    pub modal_closer_enabled: Option<bool>,
    pub reader_mode: bool,
    pub note: Option<String>,
}

impl From<&CaptureConfig> for CaptureRecipe {
    fn from(c: &CaptureConfig) -> Self {
        Self {
            ublock_enabled: c.ublock_enabled,
            cookie_ext_enabled: c.cookie_ext_enabled,
            modal_closer_enabled: c.modal_closer_enabled,
            reader_mode: c.reader_mode,
            note: c.note.clone(),
        }
    }
}

impl CaptureRecipe {
    fn config(&self, rules: &[database::CookieRule]) -> CaptureConfig {
        CaptureConfig {
            ublock_enabled: self.ublock_enabled,
            cookie_ext_enabled: self.cookie_ext_enabled,
            modal_closer_enabled: self.modal_closer_enabled,
            reader_mode: self.reader_mode,
            note: self.note.clone(),
            cookie_rules: rules.to_vec(),
            ..CaptureConfig::default()
        }
    }
}

pub struct CrawlSubmission<'a> {
    pub job_uid: &'a str,
    pub archive_id: Option<&'a str>,
    pub created_by: Option<&'a str>,
    pub locator: &'a str,
    pub options: &'a CrawlOptions,
    pub recipe: &'a CaptureRecipe,
    pub requires_browser_session: bool,
}

pub struct SliceDeps<'a> {
    pub cookie_rules: &'a [database::CookieRule],
    pub browser_session: Option<&'a BrowserSession>,
    pub egress: &'a EgressPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SliceOutcome {
    Continue,
    CoolingDown { wake_at_unix_ms: i64 },
    AwaitingReview,
    PausedRestart,
    Completed,
    Cancelled,
    Failed(String),
    LeaseLost,
    NotClaimed,
}

#[derive(Debug, Clone, Default)]
pub struct RecoveryReport {
    pub resumed: u32,
    pub awaiting_review: u32,
    pub paused_restart: u32,
}

/// The caller already has the maximum number of waiting external crawls (HTTP 409).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooManyWaitingCrawls;
impl std::fmt::Display for TooManyWaitingCrawls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("too_many_waiting_crawls")
    }
}
impl std::error::Error for TooManyWaitingCrawls {}

/// Waiting/active external crawls one user may have at once.
pub const MAX_WAITING_EXTERNAL_CRAWLS: i64 = 10;

fn immediate(conn: &Connection) -> Result<Transaction<'_>> {
    Ok(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    )?)
}

pub fn submit_crawl(conn: &Connection, s: &CrawlSubmission<'_>) -> Result<()> {
    submit_with_run(conn, s, None)
}

fn submit_with_run(
    conn: &Connection,
    s: &CrawlSubmission<'_>,
    existing: Option<&ArchiveRun>,
) -> Result<()> {
    super::check_crawl_limits(
        s.options.max_depth,
        s.options.max_pages,
        s.options.max_file_mib,
    )
    .map_err(|e| anyhow!(e))?;
    ensure!(
        s.options.max_pages_per_external_host <= MAX_PAGES_PER_EXTERNAL_HOST_CAP,
        "crawl_max_pages_per_external_host must be between 0 and {MAX_PAGES_PER_EXTERNAL_HOST_CAP}"
    );
    ensure!(
        capture::locator_supports_crawl(s.locator),
        "Crawling is only supported for web page URLs."
    );
    let seed = Url::parse(s.locator)?;
    ensure!(
        seed.username().is_empty() && seed.password().is_none(),
        "crawl URLs cannot contain credentials"
    );
    let scope = ScopeRule::new(&seed, s.options.scope);
    let scope_url = scope.scope_url(&seed);
    let mut recipe = s.recipe.clone();
    recipe.note = crate::entry_note::normalize(recipe.note.as_deref())?;
    let tx = immediate(conn)?;
    if s.options.external_mode != ExternalMode::Off {
        let count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM crawl_sessions s JOIN capture_jobs j ON j.job_uid=s.job_uid
             WHERE j.created_by IS ?1 AND s.external_mode!='off'
               AND j.crawl_state IN ('submitted','crawling','cooling_down','awaiting_review','paused_restart')",
            [s.created_by], |r| r.get(0))?;
        if count >= MAX_WAITING_EXTERNAL_CRAWLS {
            return Err(TooManyWaitingCrawls.into());
        }
    }
    let user = database::ensure_default_user(&tx)?;
    let run = match existing {
        Some(r) => r.clone(),
        None => database::create_archive_run(&tx, user, 1)?,
    };
    let now = database::now_timestamp();
    tx.execute(
        "INSERT OR IGNORE INTO capture_jobs(job_uid,archive_id,status,created_at,updated_at,created_by)
         VALUES(?1,?2,'pending',?3,?3,?4)", params![s.job_uid,s.archive_id.unwrap_or(""),now,s.created_by])?;
    ensure!(tx.execute(
        "UPDATE capture_jobs SET status='running',crawl_state='submitted',run_uid=?2,updated_at=?3
         WHERE job_uid=?1 AND status='pending' AND run_uid IS NULL",
        params![s.job_uid,run.run_uid,now])? == 1, "crawl job already submitted");
    let root_item =
        database::create_archive_run_item(&tx, run.id, None, 0, s.locator, None, "web", "site")?;
    let mut progress = CrawlProgress::initial(s.options);
    progress.scope_url = Some(scope_url.clone());
    tx.execute(
        "INSERT INTO crawl_sessions(run_uid,job_uid,locator,root_item_id,seed_url,seed_origin,seed_host,
         seed_prefix,scope_url,scope_mode,external_mode,max_depth,max_pages,max_pages_per_external_host,
         include_files,max_file_mib,respect_robots,capture_recipe_json,requires_browser_session,
         classifier_enabled,progress_json,created_at,updated_at)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?22)",
        params![run.run_uid,s.job_uid,s.locator,root_item.id,seed.as_str(),seed.origin().ascii_serialization(),
            url::host_key(&seed),Url::parse(&scope_url)?.path(),scope_url,s.options.scope.as_str(),
            s.options.external_mode.as_str(),s.options.max_depth,s.options.max_pages,
            s.options.max_pages_per_external_host,s.options.include_files,s.options.max_file_mib,
            s.options.respect_robots,serde_json::to_string(&recipe)?,s.requires_browser_session,
            s.options.classify_external,serde_json::to_string(&progress)?,now])?;
    let seed_id = store::insert_node(
        &tx,
        &run.run_uid,
        &NewNode {
            request_key: &url::request_key(&seed),
            page_key: &url::page_key(&seed),
            fetch_url: seed.as_str(),
            exact_origin: &seed.origin().ascii_serialization(),
            normalized_host: &url::host_key(&seed),
            scope_bucket: "in_scope",
            entity_hint: "page",
            primary_parent_node_id: None,
            depth: 0,
            acquisition_state: "unfetched",
            review_state: "auto",
            skip_reason: None,
        },
    )?;
    store::upsert_grant(
        &tx,
        &run.run_uid,
        &GrantRow {
            node_id: seed_id,
            mode: "in_scope_crawl".into(),
            scope_key: scope_url,
            branch_root: seed_id,
            min_depth: 0,
        },
        1,
        "root",
        None,
    )?;
    let session = store::session_by_job(&tx, s.job_uid)?.context("crawl session disappeared")?;
    grants::recompute(&tx, &session)?;
    mirror_notes(&tx, s.job_uid)?;
    tx.commit()?;
    Ok(())
}

#[derive(Debug, Clone)]
struct Lease {
    job_uid: String,
    id: String,
    epoch: i64,
    lost: Arc<AtomicBool>,
}

#[derive(Debug)]
struct LeaseLost;
impl std::fmt::Display for LeaseLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("crawl worker lease lost")
    }
}
impl std::error::Error for LeaseLost {}

impl Lease {
    fn check(&self, conn: &Connection) -> Result<()> {
        if self.lost.load(Ordering::Acquire) {
            return Err(LeaseLost.into());
        }
        let owns: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM capture_jobs WHERE job_uid=?1 AND worker_lease_id=?2
             AND worker_lease_epoch=?3 AND lease_expires_at>?4 AND status='running')",
            params![self.job_uid, self.id, self.epoch, store::now_ms()],
            |r| r.get(0),
        )?;
        if !owns {
            self.lost.store(true, Ordering::Release);
            return Err(LeaseLost.into());
        }
        Ok(())
    }
}

thread_local! {
    static PUBLICATION_FENCE: RefCell<Option<Lease>> = const { RefCell::new(None) };
}
struct PublicationScope(Option<Lease>);
impl PublicationScope {
    fn enter(lease: Lease) -> Self {
        Self(PUBLICATION_FENCE.with(|s| s.replace(Some(lease))))
    }
}
impl Drop for PublicationScope {
    fn drop(&mut self) {
        PUBLICATION_FENCE.with(|s| s.replace(self.0.take()));
    }
}

/// Invoked by commit_ingested_blob AFTER BEGIN IMMEDIATE and before any rename or SQL write.
/// A lease remains held across all blob publications and the final entry transaction, so GC
/// cannot collect an unreferenced blob in the gap between those transactions.
pub(crate) fn check_publication_fence(conn: &Connection) -> Result<()> {
    PUBLICATION_FENCE.with(|s| match s.borrow().as_ref() {
        Some(lease) => lease.check(conn),
        None => Ok(()),
    })
}

struct Heartbeat {
    stop: mpsc::Sender<()>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Heartbeat {
    fn start(conn: &Connection, lease: &Lease) -> Result<Self> {
        let path = conn
            .path()
            .filter(|p| !p.is_empty())
            .context("crawl heartbeat requires a file database")?
            .to_string();
        let lease = lease.clone();
        let (stop, rx) = mpsc::channel();
        let thread = thread::spawn(move || {
            let mut last_success = Instant::now();
            let db = Connection::open(path).and_then(|db| {
                db.busy_timeout(Duration::from_secs(3))?;
                Ok(db)
            });
            let Ok(db) = db else {
                lease.lost.store(true, Ordering::Release);
                return;
            };
            loop {
                match rx.recv_timeout(Duration::from_secs(20)) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                match db.execute(
                    "UPDATE capture_jobs SET lease_expires_at=?4 WHERE job_uid=?1
                     AND worker_lease_id=?2 AND worker_lease_epoch=?3 AND status='running'",
                    params![
                        lease.job_uid,
                        lease.id,
                        lease.epoch,
                        store::now_ms() + 90_000
                    ],
                ) {
                    Ok(1) => last_success = Instant::now(),
                    Ok(_) => {
                        lease.lost.store(true, Ordering::Release);
                        break;
                    }
                    Err(_) if last_success.elapsed() >= Duration::from_secs(60) => {
                        lease.lost.store(true, Ordering::Release);
                        break;
                    }
                    Err(_) => {}
                }
            }
        });
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}
impl Drop for Heartbeat {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn claim(conn: &Connection, job_uid: &str) -> Result<Option<Lease>> {
    let tx = immediate(conn)?;
    let id = Uuid::new_v4().simple().to_string();
    let now = store::now_ms();
    let won = tx.execute(
        "UPDATE capture_jobs SET worker_lease_id=?2,worker_lease_epoch=worker_lease_epoch+1,
         lease_expires_at=?3,crawl_state='crawling' WHERE job_uid=?1 AND status='running'
         AND crawl_state IS NOT NULL AND crawl_state NOT IN ('completed','cancelled')
         AND (worker_lease_id IS NULL OR lease_expires_at<=?4)",
        params![job_uid, id, now + 90_000, now],
    )?;
    if won == 0 {
        return Ok(None);
    }
    let epoch = tx.query_row(
        "SELECT worker_lease_epoch FROM capture_jobs WHERE job_uid=?1",
        [job_uid],
        |r| r.get(0),
    )?;
    let s = store::session_by_job(&tx, job_uid)?.context("missing crawl session")?;
    settle_interrupted_nodes(&tx, &s)?;
    tx.commit()?;
    Ok(Some(Lease {
        job_uid: job_uid.into(),
        id,
        epoch,
        lost: Arc::new(AtomicBool::new(false)),
    }))
}

fn release(conn: &Connection, lease: &Lease) -> Result<()> {
    conn.execute(
        "UPDATE capture_jobs SET worker_lease_id=NULL,lease_expires_at=NULL
        WHERE job_uid=?1 AND worker_lease_id=?2 AND worker_lease_epoch=?3",
        params![lease.job_uid, lease.id, lease.epoch],
    )?;
    Ok(())
}

struct Authorizer<'a> {
    conn: &'a Connection,
    session: &'a SessionRow,
    node: &'a NodeRow,
    deps: &'a SliceDeps<'a>,
}
impl HopAuthorizer for Authorizer<'_> {
    fn authorize(&self, _from: &Url, to: &Url) -> bool {
        let s = self.session;
        // Sticky deny always wins over inherited scope; explicit overrides are represented in node grants.
        if let Ok(Some(node)) =
            store::node_by_request_key(self.conn, &s.run_uid, &url::request_key(to))
        {
            return node.review_state != "denied"
                && store::grants_of(self.conn, &s.run_uid, node.id)
                    .is_ok_and(|gs| gs.iter().any(|g| g.min_depth <= s.max_depth));
        }
        let denied:bool=self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM crawl_policies WHERE run_uid=?1 AND reverted_by_version IS NULL
             AND action='deny' AND source_scope_kind!='branch_subtree' AND target_scope_kind='host' AND target_value=?2)",
            params![s.run_uid,url::host_key(to)],|r|r.get(0)).unwrap_or(true);
        if denied {
            return false;
        }
        let scope = ScopeRule::new(
            &Url::parse(&s.seed_url).expect("validated seed"),
            CrawlScope::parse(&s.scope_mode).expect("validated scope"),
        );
        // In-scope targets are automatic in every mode; outside targets need a grant or policy.
        if scope.contains(to) {
            return true;
        }
        if s.external_mode == "off" {
            return false;
        }
        store::grants_of(self.conn,&s.run_uid,self.node.id).is_ok_and(|gs|gs.iter().any(|g|g.min_depth<=s.max_depth && match g.mode.as_str(){
            "in_scope_crawl"=>scope.contains(to),
            "same_host_branch"=>g.scope_key==url::host_key(to),
            "branch_all_external"=>true,
            "prefix_branch"=>to.as_str().starts_with(&g.scope_key),
            _=>false,
        })) || s.external_mode=="preapprove_all" || self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM crawl_policies WHERE run_uid=?1 AND reverted_by_version IS NULL
             AND action='approve_site_branch' AND target_scope_kind='host' AND target_value=?2
             AND applies_to='future_and_pending')",params![s.run_uid,url::host_key(to)],|r|r.get(0)).unwrap_or(false)
    }
    fn cookies_for(&self, url: &Url) -> HashMap<String, String> {
        destination_cookies(
            self.deps.cookie_rules,
            self.deps.browser_session,
            self.session,
            url,
        )
    }
}

fn destination_cookies(
    rules: &[database::CookieRule],
    session: Option<&BrowserSession>,
    s: &SessionRow,
    url: &Url,
) -> HashMap<String, String> {
    let seed = Url::parse(&s.seed_url).expect("validated seed");
    let is_seed_origin = url.origin() == seed.origin();
    // Never let global cookie rules or browser data cross scheme/host/port boundaries.
    let cookies = if is_seed_origin {
        resolve_cookies_for_url(rules, url.as_str())
    } else {
        let explicit: Vec<_> = rules
            .iter()
            .filter(|r| r.url_pattern.is_some())
            .cloned()
            .collect();
        resolve_cookies_for_url(&explicit, url.as_str())
    };
    merge_cookies(
        cookies,
        session.filter(|b| is_seed_origin && b.applies_to(url.as_str())),
    )
}

struct LiveFetcher<'a> {
    conn: &'a Connection,
    store_path: &'a Path,
    archive_id: Option<&'a str>,
    config: &'a CaptureConfig,
    auth: Authorizer<'a>,
    egress: &'a EgressPolicy,
}
fn fetched<T>(result: Fetched<T>) -> Result<T> {
    match result {
        Fetched::Done(v) => Ok(v),
        Fetched::RedirectBlocked {
            from: _,
            target,
            reason: _,
        } => Err(NavigationBlocked {
            target: target.to_string(),
        }
        .into()),
    }
}
impl CrawlFetcher for LiveFetcher<'_> {
    fn probe(&mut self, url: &str, _cookies: &HashMap<String, String>) -> Result<PageProbe> {
        fetched(http::probe_page_guarded(
            &Url::parse(url)?,
            &self.auth,
            self.egress,
        )?)
    }
    fn robots(&mut self, origin: &Url, _cookies: &HashMap<String, String>) -> RobotsFetch {
        robots::fetch_guarded(origin, &self.auth, self.egress)
    }
    fn stage_page(
        &mut self,
        timestamp: &str,
        fetch: WebPageFetch<'_>,
    ) -> Result<capture::StagedWebPage> {
        capture::stage_web_page(
            self.conn,
            self.store_path,
            self.archive_id,
            timestamp,
            fetch,
            self.config,
        )
    }
    fn stage_file(
        &mut self,
        url: &str,
        _cookies: &HashMap<String, String>,
        timestamp: &str,
        max_bytes: Option<u64>,
    ) -> Result<(String, String, Option<String>)> {
        fetched(http::download_capped_guarded(
            &Url::parse(url)?,
            self.store_path,
            timestamp,
            &self.auth,
            self.egress,
            max_bytes,
            CRAWL_FILE_TIMEOUT,
        )?)
    }
}

pub fn run_slice(
    paths: &ArchivePaths,
    _reader: &dyn BlobReader,
    job_uid: &str,
    deps: &SliceDeps<'_>,
) -> Result<SliceOutcome> {
    let conn = database::open_or_initialize(&paths.archive_path)?;
    let Some(lease) = claim(&conn, job_uid)? else {
        return Ok(SliceOutcome::NotClaimed);
    };
    let heartbeat = Heartbeat::start(&conn, &lease)?;
    let publication = PublicationScope::enter(lease.clone());
    let cancellation = crate::process::CancellationScope::enter(lease.lost.clone());
    let result = (|| {
        let s = store::session_by_job(&conn, job_uid)?.context("missing crawl session")?;
        let recipe: CaptureRecipe = serde_json::from_str(&s.capture_recipe_json)?;
        let config = recipe.config(deps.cookie_rules);
        let Some((node, item, depth)) = pick(&conn, &lease, &s, deps.browser_session.is_some())?
        else {
            return park(&conn, &lease);
        };
        let archive_id: Option<String> = conn.query_row(
            "SELECT NULLIF(archive_id,'') FROM capture_jobs WHERE job_uid=?1",
            [job_uid],
            |r| r.get(0),
        )?;
        let mut fetcher = LiveFetcher {
            conn: &conn,
            store_path: &paths.store_path,
            archive_id: archive_id.as_deref(),
            config: &config,
            auth: Authorizer {
                conn: &conn,
                session: &s,
                node: &node,
                deps,
            },
            egress: deps.egress,
        };
        visit(
            &conn,
            &paths.store_path,
            &lease,
            &s,
            &node,
            &item,
            depth,
            deps,
            &mut fetcher,
        )?;
        park(&conn, &lease)
    })();
    drop(cancellation);
    drop(publication);
    drop(heartbeat);
    let released = release(&conn, &lease);
    match result {
        Err(e) if lease.lost.load(Ordering::Acquire) || e.downcast_ref::<LeaseLost>().is_some() => {
            Ok(SliceOutcome::LeaseLost)
        }
        Err(e) => {
            released?;
            Err(e)
        }
        Ok(out) => {
            released?;
            Ok(out)
        }
    }
}

fn pick(
    conn: &Connection,
    lease: &Lease,
    s: &SessionRow,
    has_session: bool,
) -> Result<Option<(NodeRow, ArchiveRunItem, i64)>> {
    let tx = immediate(conn)?;
    lease.check(&tx)?;
    if database::capture_job_cancel_requested(&tx, &s.job_uid)? || s.finish_requested {
        tx.commit()?;
        return Ok(None);
    }
    // Grants and reservations are kept current by every discovery and review command.
    let next:Option<(i64,i64)>=tx.query_row(
        "SELECT n.id,MIN(g.min_depth) FROM crawl_nodes n JOIN crawl_node_grants g ON g.node_id=n.id AND g.run_uid=n.run_uid
         LEFT JOIN crawl_origin_state o ON o.run_uid=n.run_uid AND o.exact_origin=n.exact_origin
         WHERE n.run_uid=?1 AND n.acquisition_state='queued' AND (o.next_ready_at IS NULL OR o.next_ready_at<=?2)
         GROUP BY n.id ORDER BY MIN(g.min_depth),n.discovery_ordinal LIMIT 1",
        params![s.run_uid,store::now_ms()],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let Some((id, depth)) = next else {
        tx.commit()?;
        return Ok(None);
    };
    let node = store::node_by_id(&tx, &s.run_uid, id)?.context("missing queued node")?;
    if s.requires_browser_session && !has_session && node.exact_origin == s.seed_origin {
        tx.execute(
            "UPDATE crawl_sessions SET needs_session_resupply=1 WHERE run_uid=?1",
            [&s.run_uid],
        )?;
        tx.execute(
            "UPDATE capture_jobs SET crawl_state='paused_restart' WHERE job_uid=?1",
            [&s.job_uid],
        )?;
        tx.commit()?;
        return Ok(None);
    }
    tx.execute("UPDATE crawl_nodes SET acquisition_state='in_progress',network_attempts=network_attempts+1 WHERE id=?1",[id])?;
    let ordinal: i64 = tx.query_row(
        "SELECT next_item_ordinal FROM crawl_sessions WHERE run_uid=?1",
        [&s.run_uid],
        |r| r.get(0),
    )?;
    tx.execute(
        "UPDATE crawl_sessions SET next_item_ordinal=next_item_ordinal+1 WHERE run_uid=?1",
        [&s.run_uid],
    )?;
    let item = database::create_archive_run_item(
        &tx,
        s.run_id,
        s.root_item_id,
        ordinal,
        &node.fetch_url,
        None,
        "web",
        &node.entity_hint,
    )?;
    tx.execute(
        "UPDATE crawl_nodes SET active_item_id=?2 WHERE id=?1",
        params![id, item.id],
    )?;
    store::bump_revisions(&tx, &s.run_uid, false)?;
    tx.commit()?;
    Ok(Some((node, item, depth)))
}

fn counter(conn: &Connection, s: &SessionRow, key: &str, delta: i64) -> Result<()> {
    let path = format!("$.{key}");
    conn.execute("UPDATE crawl_sessions SET progress_json=json_set(progress_json,?2,COALESCE(json_extract(progress_json,?2),0)+?3) WHERE run_uid=?1",
        params![s.run_uid,path,delta])?;
    Ok(())
}

fn skip(
    conn: &Connection,
    lease: &Lease,
    s: &SessionRow,
    node: &NodeRow,
    item: &ArchiveRunItem,
    reason: &str,
    counter_key: &str,
) -> Result<()> {
    let tx = immediate(conn)?;
    lease.check(&tx)?;
    grants::release_reservation(&tx, s, node)?;
    tx.execute(
        "UPDATE crawl_nodes SET acquisition_state='unfetched',skip_reason=?2 WHERE id=?1",
        params![node.id, reason],
    )?;
    tx.execute("DELETE FROM archive_run_items WHERE id=?1", [item.id])?;
    counter(&tx, s, counter_key, 1)?;
    store::bump_revisions(&tx, &s.run_uid, false)?;
    tx.commit()?;
    Ok(())
}

fn fail_node(
    conn: &Connection,
    lease: &Lease,
    s: &SessionRow,
    node: &NodeRow,
    item: &ArchiveRunItem,
    message: &str,
) -> Result<()> {
    let tx = immediate(conn)?;
    lease.check(&tx)?;
    // An attempted page consumes its slot even when it fails, as the page limit always has.
    grants::commit_reservation(&tx, s, node)?;
    tx.execute(
        "UPDATE crawl_nodes SET acquisition_state='failed',error_text=?2 WHERE id=?1",
        params![node.id, message],
    )?;
    database::fail_archive_run_item(&tx, item.id, message)?;
    counter(&tx, s, "failed", 1)?;
    if node.primary_parent_node_id.is_none() {
        // No container exists until the seed page is saved; the crawl ends here.
        database::fail_archive_run_item(
            &tx,
            s.root_item_id.context("missing root item")?,
            message,
        )?;
        database::fail_archive_run(&tx, s.run_id, message)?;
        for other in store::nodes_where(
            &tx,
            &s.run_uid,
            "acquisition_state IN ('unfetched','queued')",
        )? {
            grants::release_reservation(&tx, s, &other)?;
        }
        tx.execute("UPDATE crawl_nodes SET acquisition_state='unfetched',review_state='finished_skipped' WHERE run_uid=?1 AND acquisition_state IN ('unfetched','queued')",[&s.run_uid])?;
        tx.execute("UPDATE crawl_sessions SET progress_json=json_set(progress_json,'$.finished',json('true')) WHERE run_uid=?1",[&s.run_uid])?;
        tx.execute("UPDATE capture_jobs SET status='failed',crawl_state='completed',error_text=?2,updated_at=?3 WHERE job_uid=?1",params![s.job_uid,message,database::now_timestamp()])?;
    }
    store::bump_revisions(&tx, &s.run_uid, false)?;
    tx.commit()?;
    Ok(())
}

fn origin_rules(
    conn: &Connection,
    lease: &Lease,
    s: &SessionRow,
    node: &NodeRow,
    url: &Url,
    cookies: &HashMap<String, String>,
    fetcher: &mut dyn CrawlFetcher,
) -> Result<Robots> {
    if !s.respect_robots {
        return Ok(Robots::allow_all());
    }
    let cached:Option<(String,Option<String>)>=conn.query_row(
        "SELECT robots_status,robots_body FROM crawl_origin_state WHERE run_uid=?1 AND exact_origin=?2 AND robots_status IS NOT NULL",
        params![s.run_uid,node.exact_origin],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let (status, body) = if let Some(cache) = cached {
        cache
    } else {
        lease.check(conn)?;
        let fetched = fetcher.robots(url, cookies);
        let (status, body) = match fetched {
            RobotsFetch::Found(body) => ("applied".to_string(), Some(body)),
            RobotsFetch::NotFound => ("not_found".to_string(), None),
            RobotsFetch::Unavailable => ("unavailable".to_string(), None),
        };
        let rules = match status.as_str() {
            "applied" => Robots::parse(body.as_deref().unwrap_or(""), "archivr"),
            "not_found" => Robots::allow_all(),
            _ => Robots::disallow_all(),
        };
        let delay = rules
            .crawl_delay
            .map_or(1000, |d| d.as_millis().clamp(1000, 60_000) as i64);
        let tx = immediate(conn)?;
        lease.check(&tx)?;
        tx.execute("INSERT INTO crawl_origin_state(run_uid,exact_origin,robots_status,robots_body,robots_fetched_at,crawl_delay_ms)
            VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(run_uid,exact_origin) DO UPDATE SET
            robots_status=excluded.robots_status,robots_body=excluded.robots_body,robots_fetched_at=excluded.robots_fetched_at,crawl_delay_ms=excluded.crawl_delay_ms",
            params![s.run_uid,node.exact_origin,status,body,database::now_timestamp(),delay])?;
        if node.exact_origin == s.seed_origin {
            tx.execute("UPDATE crawl_sessions SET progress_json=json_set(progress_json,'$.robots',?2) WHERE run_uid=?1",params![s.run_uid,status])?;
        }
        tx.commit()?;
        (status, body)
    };
    Ok(match status.as_str() {
        "applied" => Robots::parse(body.as_deref().unwrap_or(""), "archivr"),
        "not_found" => Robots::allow_all(),
        _ => Robots::disallow_all(),
    })
}

fn visit(
    conn: &Connection,
    store_path: &Path,
    lease: &Lease,
    s: &SessionRow,
    node: &NodeRow,
    item: &ArchiveRunItem,
    depth: i64,
    deps: &SliceDeps<'_>,
    fetcher: &mut dyn CrawlFetcher,
) -> Result<()> {
    let requested = Url::parse(&node.fetch_url)?;
    let seed = node.primary_parent_node_id.is_none();
    let cookies = destination_cookies(deps.cookie_rules, deps.browser_session, s, &requested);
    // Preserve the established seed behavior: a user-selected start page is saved even if robots disallows it.
    if !seed {
        let rules = origin_rules(conn, lease, s, node, &requested, &cookies, fetcher)?;
        if !rules.is_allowed(&requested) {
            return skip(conn, lease, s, node, item, "robots", "skipped_robots");
        }
    }
    lease.check(conn)?;
    let probe = match fetcher.probe(requested.as_str(), &cookies) {
        Ok(probe) => Some(probe),
        Err(e) if e.downcast_ref::<NavigationBlocked>().is_some() => {
            let target = &e
                .downcast_ref::<NavigationBlocked>()
                .expect("checked")
                .target;
            return redirect_blocked(conn, lease, s, node, item, target, depth);
        }
        Err(e) if crate::net_guard::is_egress_blocked(&e) => {
            return fail_node(
                conn,
                lease,
                s,
                node,
                item,
                &format!("Crawl destination blocked: {e}"),
            );
        }
        Err(e) => {
            lease.check(conn)?;
            eprintln!("warn: crawl probe failed for {requested}, trying browser: {e:#}");
            None
        }
    };
    let final_url = probe
        .as_ref()
        .and_then(|p| Url::parse(&p.final_url).ok())
        .unwrap_or_else(|| requested.clone());
    if url::request_key(&final_url) != url::request_key(&requested) {
        let auth = Authorizer {
            conn,
            session: s,
            node,
            deps,
        };
        let unsafe_hop = (requested.scheme() == "https" && final_url.scheme() == "http")
            || (requested.host_str() == final_url.host_str()
                && requested.port_or_known_default() != final_url.port_or_known_default()
                && requested.scheme() == final_url.scheme());
        if unsafe_hop || !auth.authorize(&requested, &final_url) {
            return redirect_blocked(conn, lease, s, node, item, final_url.as_str(), depth);
        }
        // The target is its own node that is still waiting: fetch it once, under its own grants.
        let pending_target =
            store::node_by_request_key(conn, &s.run_uid, &url::request_key(&final_url))?.filter(
                |t| {
                    t.id != node.id
                        && !matches!(t.acquisition_state.as_str(), "saved" | "deduped_saved")
                },
            );
        if pending_target.is_some() {
            return redirected(
                conn,
                lease,
                s,
                node,
                item,
                &final_url,
                depth,
                "redirect_duplicate",
            );
        }
        if let Some(alias) = saved_alias(conn, s, &final_url)? {
            let tx = immediate(conn)?;
            lease.check(&tx)?;
            record_edge_target(
                &tx, s, node, &final_url, depth, "redirect", None, None, "unknown", None,
            )?;
            grants::release_reservation(&tx, s, node)?;
            tx.execute("UPDATE crawl_nodes SET acquisition_state='deduped_saved',produced_entry_id=?2,alias_of_node_id=?3,final_url=?4 WHERE id=?1",
                params![node.id,alias.produced_entry_id,alias.id,final_url.as_str()])?;
            tx.execute("DELETE FROM archive_run_items WHERE id=?1", [item.id])?;
            counter(&tx, s, "skipped_redirects", 1)?;
            store::bump_revisions(&tx, &s.run_uid, false)?;
            tx.commit()?;
            return Ok(());
        }
    }
    if let Some(p) = &probe {
        if p.status == 404 || p.status == 410 {
            let message = if seed {
                format!("Crawl start page returned HTTP {}.", p.status)
            } else {
                format!("HTTP {}", p.status)
            };
            return fail_node(conn, lease, s, node, item, &message);
        }
        if p.kind == UrlKind::File && (200..300).contains(&p.status) {
            if seed {
                return fail_node(
                    conn,
                    lease,
                    s,
                    node,
                    item,
                    "Crawling needs an HTML page to start from; this URL is a file. Capture it without crawling.",
                );
            }
            if !s.include_files {
                return skip(
                    conn,
                    lease,
                    s,
                    node,
                    item,
                    "files_excluded",
                    "skipped_files",
                );
            }
            let max_bytes = (s.max_file_mib > 0).then_some(s.max_file_mib as u64 * MIB);
            if max_bytes
                .zip(p.content_length)
                .is_some_and(|(max, len)| len > max)
            {
                return skip(conn, lease, s, node, item, "too_large", "skipped_too_large");
            }
            return visit_file(
                conn, store_path, lease, s, node, item, &final_url, depth, deps, fetcher, max_bytes,
            );
        }
    }
    let timestamp = capture::new_capture_timestamp();
    let cleanup = crate::spool::CleanupDir(crate::spool::spool_path(store_path).join(&timestamp));
    let exact_origin = final_url.origin().ascii_serialization();
    let browser_session = deps
        .browser_session
        .filter(|b| exact_origin == s.seed_origin && b.storage_applies_to(final_url.as_str()));
    let storage_origin = browser_session.and_then(|b| b.storage_origin());
    let storage_seed = storage_origin
        .as_deref()
        .zip(browser_session)
        .map(|(origin, b)| LocalStorageSeed {
            origin,
            items: &b.local_storage,
        });
    let final_cookies = destination_cookies(deps.cookie_rules, deps.browser_session, s, &final_url);
    let mut staged = match fetcher.stage_page(
        &timestamp,
        WebPageFetch {
            url: final_url.as_str(),
            cookies: &final_cookies,
            freedium: false,
            storage_seed,
            collect_links: true,
            timeout: Some(CRAWL_PAGE_TIMEOUT),
            guard: Some(BrowserGuard {
                allowed_origin: &exact_origin,
                egress: deps.egress,
            }),
        },
    ) {
        Ok(staged) => staged,
        Err(e) if e.downcast_ref::<NavigationBlocked>().is_some() => {
            let target = &e
                .downcast_ref::<NavigationBlocked>()
                .expect("checked")
                .target;
            return redirect_blocked(conn, lease, s, node, item, target, depth);
        }
        Err(e) => {
            lease.check(conn)?;
            return fail_node(
                conn,
                lease,
                s,
                node,
                item,
                &format!("Failed to archive web page: {e}"),
            );
        }
    };
    lease.check(conn)?;
    let links = staged.links.take();
    let page_url = links
        .as_ref()
        .and_then(|l| Url::parse(&l.page_url).ok())
        .unwrap_or_else(|| final_url.clone());
    if page_url.origin() != final_url.origin() {
        return redirect_blocked(conn, lease, s, node, item, page_url.as_str(), depth);
    }
    let title = staged.title.clone();
    let page = capture::publish_web_page(conn, store_path, staged, &mut || lease.check(conn))?;
    let favicon = page.favicon.clone();
    let tx = immediate(conn)?;
    lease.check(&tx)?;
    let current = store::session_by_job(&tx, &s.job_uid)?.context("missing crawl session")?;
    let run = ArchiveRun {
        id: s.run_id,
        run_uid: s.run_uid.clone(),
    };
    let user = database::ensure_default_user(&tx)?;
    let container = match current.root_entry_id {
        Some(id) => id,
        None => create_container(&tx, &current, user, &run, &page_url, title)?,
    };
    let entry = capture::commit_web_page_db(
        &tx,
        user,
        &run,
        item,
        &node.fetch_url,
        page_url.as_str(),
        page,
        Some(container),
        page_metadata(
            &node.fetch_url,
            page_url.as_str(),
            depth,
            node.primary_parent_node_id,
        ),
    )?;
    if seed && let Some((relpath, blob_id)) = favicon {
        database::add_entry_artifact(
            &tx,
            &database::NewArtifact {
                entry_id: container,
                artifact_role: "favicon".into(),
                storage_area: "raw".into(),
                relpath,
                blob_id: Some(blob_id),
                logical_path: None,
                metadata_json: None,
            },
        )?;
    }
    grants::commit_reservation(&tx, &current, node)?;
    tx.execute("UPDATE crawl_nodes SET acquisition_state='saved',produced_entry_id=?2,final_url=?3,crawled_depth=?4 WHERE id=?1",
        params![node.id,entry.id,page_url.as_str(),depth])?;
    if url::request_key(&page_url) != node.request_key {
        let target = record_edge_target(
            &tx, &current, node, &page_url, depth, "redirect", None, None, "unknown", None,
        )?;
        if let Some((id, _)) = target {
            tx.execute("UPDATE crawl_nodes SET acquisition_state='deduped_saved',produced_entry_id=?2,alias_of_node_id=?3 WHERE id=?1 AND acquisition_state IN ('unfetched','queued')",
                params![id,entry.id,node.id])?;
        }
    }
    counter(&tx, &current, "pages_archived", 1)?;
    tx.execute(
        "UPDATE crawl_sessions SET preview_ready=1 WHERE run_uid=?1",
        [&s.run_uid],
    )?;
    let current = store::session_by_job(&tx, &s.job_uid)?.context("missing crawl session")?;
    if let Some(links) = links {
        discover(&tx, &current, node, depth, &links.links)?;
    }
    grants::recompute(&tx, &current)?;
    database::refresh_entry_cached_bytes(&tx, container)?;
    store::bump_revisions(&tx, &s.run_uid, false)?;
    tx.commit()?;
    drop(cleanup);
    // robots is origin-local and fetched only after saving the user-selected seed.
    if seed {
        if s.respect_robots {
            origin_rules(conn, lease, s, node, &page_url, &final_cookies, fetcher)?;
        } else {
            let tx = immediate(conn)?;
            lease.check(&tx)?;
            tx.execute("UPDATE crawl_sessions SET progress_json=json_set(progress_json,'$.robots','ignored') WHERE run_uid=?1",[&s.run_uid])?;
            tx.commit()?;
        }
    }
    pace_origin(conn, lease, s, &exact_origin)?;
    Ok(())
}

fn page_metadata(requested: &str, final_url: &str, depth: i64, parent: Option<i64>) -> String {
    json!({"requested_locator":requested,"canonical_locator":final_url,"final_url":final_url,
        "crawl_depth":depth,"discovered_from":parent})
    .to_string()
}

fn create_container(
    conn: &Connection,
    s: &SessionRow,
    user: i64,
    run: &ArchiveRun,
    seed: &Url,
    title: Option<String>,
) -> Result<i64> {
    let identity = database::upsert_source_identity(
        conn,
        "web",
        "site",
        None,
        Some(seed.as_str()),
        seed.as_str(),
    )?;
    let entry=database::create_archived_entry(conn,&database::NewEntry{
        source_identity_id:identity,archive_run_id:run.id,parent_entry_id:None,root_entry_id:None,
        created_by_user_id:user,owned_by_user_id:user,source_kind:"web".into(),entity_kind:"site".into(),
        title:Some(title.filter(|t|!t.trim().is_empty()).unwrap_or_else(||format!("{}{}",seed.host_str().unwrap_or(""),seed.path()))),
        visibility:"private".into(),representation_kind:"container".into(),
        source_metadata_json:json!({"requested_locator":s.locator,"canonical_locator":seed.as_str(),"crawl":{
            "scope":s.scope_mode,"scope_url":s.scope_url,"max_depth":s.max_depth,"max_pages":s.max_pages,
            "respect_robots":s.respect_robots,"include_files":s.include_files,"max_file_mib":s.max_file_mib,
            "external_mode":s.external_mode,"max_pages_per_external_host":s.max_pages_per_external_host}}).to_string(),
        display_metadata_json:None,
    })?;
    database::complete_archive_run_item(
        conn,
        s.root_item_id.context("missing crawl root item")?,
        entry.id,
    )?;
    conn.execute(
        "UPDATE crawl_sessions SET root_entry_id=?2,root_entry_uid=?3 WHERE run_uid=?1",
        params![s.run_uid, entry.id, entry.entry_uid],
    )?;
    let recipe: CaptureRecipe = serde_json::from_str(&s.capture_recipe_json)?;
    if let Some(note) = recipe.note {
        database::set_run_root_entry_notes(conn, &s.run_uid, &note)?;
    }
    Ok(entry.id)
}

/// A saved page may stand in for `target` only on the same exact origin, or HTTPS for
/// HTTP on default ports (never the reverse, never across ports).
fn saved_alias(conn: &Connection, s: &SessionRow, target: &Url) -> Result<Option<NodeRow>> {
    let mut stmt=conn.prepare_cached(&format!("SELECT {} FROM crawl_nodes n WHERE n.run_uid=?1 AND n.page_key=?2 \
        AND n.acquisition_state='saved' AND n.produced_entry_id IS NOT NULL ORDER BY n.discovery_ordinal",store::NODE_COLUMNS))?;
    let aliases = stmt
        .query_map(
            params![s.run_uid, url::page_key(target)],
            store::node_from_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(aliases.into_iter().find(|n| {
        Url::parse(n.final_url.as_deref().unwrap_or(&n.fetch_url)).is_ok_and(|saved| {
            saved.origin() == target.origin()
                || (saved.scheme() == "https"
                    && target.scheme() == "http"
                    && saved.host_str() == target.host_str()
                    && saved.port().is_none()
                    && target.port().is_none())
        })
    }))
}

fn visit_file(
    conn: &Connection,
    store_path: &Path,
    lease: &Lease,
    s: &SessionRow,
    node: &NodeRow,
    item: &ArchiveRunItem,
    target: &Url,
    depth: i64,
    deps: &SliceDeps<'_>,
    fetcher: &mut dyn CrawlFetcher,
    max_bytes: Option<u64>,
) -> Result<()> {
    let timestamp = capture::new_capture_timestamp();
    let dir = crate::spool::spool_path(store_path).join(&timestamp);
    let _cleanup = crate::spool::CleanupDir(dir.clone());
    let cookies = destination_cookies(deps.cookie_rules, deps.browser_session, s, target);
    let staged = fetcher.stage_file(target.as_str(), &cookies, &timestamp, max_bytes);
    let (hash, ext, title) = match staged {
        Ok(v) => v,
        Err(e) if e.downcast_ref::<NavigationBlocked>().is_some() => {
            return redirect_blocked(
                conn,
                lease,
                s,
                node,
                item,
                &e.downcast_ref::<NavigationBlocked>()
                    .expect("checked")
                    .target,
                depth,
            );
        }
        Err(e) => {
            lease.check(conn)?;
            return fail_node(
                conn,
                lease,
                s,
                node,
                item,
                &format!("Failed to download file: {e}"),
            );
        }
    };
    lease.check(conn)?;
    let file = dir.join(format!("{timestamp}{ext}"));
    let blob = crate::ingest::ingest_file(conn, store_path, &file, None)?;
    let tx = immediate(conn)?;
    lease.check(&tx)?;
    let user = database::ensure_default_user(&tx)?;
    let run = ArchiveRun {
        id: s.run_id,
        run_uid: s.run_uid.clone(),
    };
    let container = s.root_entry_id.context("file before crawl seed saved")?;
    let entry = capture::record_media_entry_with_metadata(
        &tx,
        store_path,
        user,
        &run,
        item,
        target.as_str(),
        Source::Url,
        &hash,
        &ext,
        blob.byte_size,
        title,
        Some(container),
        Some(container),
        page_metadata(
            &node.fetch_url,
            target.as_str(),
            depth,
            node.primary_parent_node_id,
        ),
    )?;
    grants::commit_reservation(&tx, s, node)?;
    tx.execute("UPDATE crawl_nodes SET acquisition_state='saved',entity_hint='file',produced_entry_id=?2,final_url=?3,crawled_depth=?4 WHERE id=?1",params![node.id,entry.id,target.as_str(),depth])?;
    counter(&tx, s, "files_archived", 1)?;
    database::refresh_entry_cached_bytes(&tx, entry.id)?;
    database::refresh_entry_cached_bytes(&tx, container)?;
    store::bump_revisions(&tx, &s.run_uid, false)?;
    tx.commit()?;
    pace_origin(conn, lease, s, &target.origin().ascii_serialization())?;
    Ok(())
}

fn pace_origin(conn: &Connection, lease: &Lease, s: &SessionRow, origin: &str) -> Result<()> {
    let tx = immediate(conn)?;
    lease.check(&tx)?;
    tx.execute(
        "INSERT INTO crawl_origin_state(run_uid,exact_origin,next_ready_at) VALUES(?1,?2,?3+1000)
        ON CONFLICT(run_uid,exact_origin) DO UPDATE SET next_ready_at=?3+crawl_delay_ms",
        params![s.run_uid, origin, store::now_ms()],
    )?;
    tx.commit()?;
    Ok(())
}

fn truncate_utf8(value: &str, max: usize) -> &str {
    let mut end = value.len().min(max);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

fn discover(
    conn: &Connection,
    s: &SessionRow,
    parent: &NodeRow,
    depth: i64,
    links: &[CollectedLink],
) -> Result<()> {
    let seed = Url::parse(&s.seed_url)?;
    let scope = ScopeRule::new(
        &seed,
        CrawlScope::parse(&s.scope_mode).context("invalid crawl scope")?,
    );
    let mut candidates = Vec::new();
    for link in links.iter().take(5000) {
        let Ok(parsed) = Url::parse(&link.url) else {
            continue;
        };
        let local_scope = ScopeRule::new(&parsed, CrawlScope::Host);
        // URL/asset exclusions run before a link can enter review.
        let (target, excluded) =
            match url::crawl_candidate(&link.url, &local_scope, s.include_files) {
                Ok(target) => (target, false),
                Err(url::Reject::FileExcluded) => {
                    let mut t = parsed;
                    t.set_fragment(None);
                    (t, true)
                }
                Err(_) => continue,
            };
        if !target.username().is_empty()
            || target.password().is_some()
            || (s.external_mode == "off" && !scope.contains(&target))
        {
            continue;
        }
        candidates.push((link, target, excluded));
    }
    candidates.sort_by_key(|(link, u, _)| {
        (
            !scope.contains(u),
            !matches!(link.zone.as_str(), "main" | "article"),
        )
    });
    let omitted = links.len().saturating_sub(candidates.len().min(2000));
    conn.execute(
        "UPDATE crawl_nodes SET omitted_links_count=omitted_links_count+?2 WHERE id=?1",
        params![parent.id, omitted as i64],
    )?;
    for (link, target, excluded) in candidates.into_iter().take(2000) {
        let recorded = record_edge_target(
            conn,
            s,
            parent,
            &target,
            depth + 1,
            "link",
            link.text.as_deref(),
            link.context.as_deref(),
            &link.zone,
            excluded.then_some("files_excluded"),
        )?;
        if excluded && recorded.is_some_and(|(_, inserted)| inserted) {
            counter(conn, s, "skipped_files", 1)?;
        }
    }
    Ok(())
}

/// Records one edge, inserting the target node when new. Returns `(node id, inserted)`,
/// or `None` when the target is not tracked (off mode outside scope, or the graph cap).
#[allow(clippy::too_many_arguments)]
fn record_edge_target(
    conn: &Connection,
    s: &SessionRow,
    parent: &NodeRow,
    target: &Url,
    depth: i64,
    kind: &str,
    text: Option<&str>,
    context: Option<&str>,
    zone: &str,
    hard_skip: Option<&str>,
) -> Result<Option<(i64, bool)>> {
    let seed = Url::parse(&s.seed_url)?;
    let scope = ScopeRule::new(
        &seed,
        CrawlScope::parse(&s.scope_mode).context("invalid crawl scope")?,
    );
    if s.external_mode == "off" && !scope.contains(target) {
        return Ok(None);
    }
    let bucket = if scope.contains(target) {
        "in_scope"
    } else if url::host_key(target) == s.seed_host {
        "same_host_out_of_prefix"
    } else {
        "external_host"
    };
    let key = url::request_key(target);
    let (id, inserted) = match store::node_by_request_key(conn, &s.run_uid, &key)? {
        Some(n) => (n.id, false),
        None => {
            let count: i64 = conn.query_row(
                "SELECT node_count FROM crawl_sessions WHERE run_uid=?1",
                [&s.run_uid],
                |r| r.get(0),
            )?;
            if count >= 10_000 {
                conn.execute("UPDATE crawl_sessions SET discovery_nodes_capped=1,dropped_nodes_count=dropped_nodes_count+1 WHERE run_uid=?1",[&s.run_uid])?;
                return Ok(None);
            }
            let file = matches!(
                target.path().rsplit('.').next().unwrap_or(""),
                "pdf" | "zip" | "epub" | "png" | "jpg" | "mp3" | "mp4"
            );
            let id = store::insert_node(
                conn,
                &s.run_uid,
                &NewNode {
                    request_key: &key,
                    page_key: &url::page_key(target),
                    fetch_url: target.as_str(),
                    exact_origin: &target.origin().ascii_serialization(),
                    normalized_host: &url::host_key(target),
                    scope_bucket: bucket,
                    entity_hint: if file { "file" } else { "page" },
                    primary_parent_node_id: Some(parent.id),
                    depth,
                    acquisition_state: "unfetched",
                    review_state: if bucket == "in_scope" || hard_skip.is_some() {
                        "auto"
                    } else {
                        "pending_review"
                    },
                    skip_reason: hard_skip.or(if depth > s.max_depth {
                        Some("depth_capped")
                    } else {
                        None
                    }),
                },
            )?;
            if let Some(verdict) = classify::heuristic_verdict(target, text, zone) {
                conn.execute("UPDATE crawl_nodes SET classifier_verdict=?2,classifier_source='heuristic' WHERE id=?1",params![id,verdict.as_str()])?;
            }
            (id, true)
        }
    };
    let (edges, bytes): (i64, i64) = conn.query_row(
        "SELECT edge_count,context_bytes_used FROM crawl_sessions WHERE run_uid=?1",
        [&s.run_uid],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if edges >= 30_000 {
        conn.execute("UPDATE crawl_sessions SET discovery_edges_capped=1,dropped_edges_count=dropped_edges_count+1 WHERE run_uid=?1",[&s.run_uid])?;
        return Ok(Some((id, inserted)));
    }
    let text = text.map(|v| truncate_utf8(v, 160));
    let existing_contexts:i64=conn.query_row("SELECT COUNT(*) FROM crawl_edges WHERE run_uid=?1 AND to_node_id=?2 AND context_snippet IS NOT NULL",params![s.run_uid,id],|r|r.get(0))?;
    let mut context = context
        .filter(|_| existing_contexts < 2)
        .map(|v| truncate_utf8(v, 240));
    let wanted = text.map_or(0, str::len) + context.map_or(0, str::len);
    let text = if bytes + wanted as i64 > 2 * 1024 * 1024 {
        conn.execute(
            "UPDATE crawl_sessions SET context_capped=1 WHERE run_uid=?1",
            [&s.run_uid],
        )?;
        context = None;
        None
    } else {
        text
    };
    let zone = if matches!(zone, "main" | "article" | "nav" | "footer" | "aside") {
        zone
    } else {
        "unknown"
    };
    let edge_inserted=conn.execute("INSERT OR IGNORE INTO crawl_edges(run_uid,from_node_id,to_node_id,edge_kind,raw_href,target_origin,anchor_text,context_snippet,dom_zone,created_at)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",params![s.run_uid,parent.id,id,kind,target.as_str(),target.origin().ascii_serialization(),text,context,zone,database::now_timestamp()])?;
    if edge_inserted > 0 {
        conn.execute("UPDATE crawl_sessions SET edge_count=edge_count+1,context_bytes_used=context_bytes_used+?2 WHERE run_uid=?1",params![s.run_uid,(text.map_or(0,str::len)+context.map_or(0,str::len)) as i64])?;
        if depth > s.max_depth {
            conn.execute(
                "UPDATE crawl_nodes SET depth_capped_children=depth_capped_children+1 WHERE id=?1",
                [parent.id],
            )?;
        }
    }
    Ok(Some((id, inserted)))
}

fn redirect_blocked(
    conn: &Connection,
    lease: &Lease,
    s: &SessionRow,
    node: &NodeRow,
    item: &ArchiveRunItem,
    target: &str,
    depth: i64,
) -> Result<()> {
    let target = Url::parse(target)?;
    redirected(
        conn,
        lease,
        s,
        node,
        item,
        &target,
        depth,
        "redirect_blocked",
    )
}

/// Settles a node whose request ended in a redirect it did not follow: the target was not
/// requested and becomes its own node (reviewable when outside the scope), at the same depth.
#[allow(clippy::too_many_arguments)]
fn redirected(
    conn: &Connection,
    lease: &Lease,
    s: &SessionRow,
    node: &NodeRow,
    item: &ArchiveRunItem,
    target: &Url,
    depth: i64,
    reason: &str,
) -> Result<()> {
    let tx = immediate(conn)?;
    lease.check(&tx)?;
    let hops:i64=tx.query_row("WITH RECURSIVE ancestors(id,hops) AS (SELECT ?1,0 UNION ALL
        SELECT e.from_node_id,a.hops+1 FROM crawl_edges e JOIN ancestors a ON e.to_node_id=a.id
        WHERE e.run_uid=?2 AND e.edge_kind='redirect' AND a.hops<11) SELECT MAX(hops) FROM ancestors",params![node.id,s.run_uid],|r|r.get(0))?;
    let target_id = if hops < 10 {
        record_edge_target(
            &tx, s, node, target, depth, "redirect", None, None, "unknown", None,
        )?
        .map(|(id, _)| id)
    } else {
        None
    };
    grants::release_reservation(&tx, s, node)?;
    tx.execute("UPDATE crawl_nodes SET acquisition_state='redirected',redirect_target_node_id=?2,skip_reason=?3,final_url=?4 WHERE id=?1",
        params![node.id,target_id,if hops>=10{"redirect_limit"}else{reason},target.as_str()])?;
    tx.execute("DELETE FROM archive_run_items WHERE id=?1", [item.id])?;
    counter(&tx, s, "skipped_redirects", 1)?;
    grants::recompute(&tx, s)?;
    store::bump_revisions(&tx, &s.run_uid, false)?;
    tx.commit()?;
    Ok(())
}

fn park(conn: &Connection, lease: &Lease) -> Result<SliceOutcome> {
    let tx = immediate(conn)?;
    // Seed failures deliberately finalized the job before this transaction.
    let state = store::job_crawl_state(&tx, &lease.job_uid)?.context("missing crawl job")?;
    let s = store::session_by_job(&tx, &lease.job_uid)?.context("missing crawl session")?;
    if state.status != "running" {
        mirror_notes(&tx, &lease.job_uid)?;
        tx.commit()?;
        return Ok(if state.status == "failed" {
            SliceOutcome::Failed(
                database::get_capture_job(conn, &lease.job_uid)?
                    .and_then(|j| j.error_text)
                    .unwrap_or_default(),
            )
        } else {
            SliceOutcome::Completed
        });
    }
    lease.check(&tx)?;
    let cancel = database::capture_job_cancel_requested(&tx, &lease.job_uid)?;
    if cancel || s.finish_requested {
        return finish(tx, &s, cancel);
    }
    let counts = store::counts(&tx, &s.run_uid)?;
    // Only links a person can still approve keep the crawl waiting; budget- and depth-capped
    // ones cannot be fetched by this crawl any more.
    let reviewable:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM crawl_nodes WHERE run_uid=?1
        AND review_state='pending_review' AND acquisition_state='unfetched' AND skip_reason IS NULL)",[&s.run_uid],|r|r.get(0))?;
    let outcome = if s.needs_session_resupply {
        tx.execute(
            "UPDATE capture_jobs SET crawl_state='paused_restart' WHERE job_uid=?1",
            [&s.job_uid],
        )?;
        SliceOutcome::PausedRestart
    } else if counts.queued > 0 {
        let ready:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM crawl_nodes n LEFT JOIN crawl_origin_state o
            ON o.run_uid=n.run_uid AND o.exact_origin=n.exact_origin WHERE n.run_uid=?1 AND n.acquisition_state='queued'
            AND (o.next_ready_at IS NULL OR o.next_ready_at<=?2))",params![s.run_uid,store::now_ms()],|r|r.get(0))?;
        if ready {
            tx.execute(
                "UPDATE capture_jobs SET crawl_state='crawling' WHERE job_uid=?1",
                [&s.job_uid],
            )?;
            SliceOutcome::Continue
        } else {
            let wake:i64=tx.query_row("SELECT MIN(o.next_ready_at) FROM crawl_nodes n JOIN crawl_origin_state o
                ON o.run_uid=n.run_uid AND o.exact_origin=n.exact_origin WHERE n.run_uid=?1 AND n.acquisition_state='queued'",[&s.run_uid],|r|r.get(0))?;
            tx.execute(
                "UPDATE capture_jobs SET crawl_state='cooling_down' WHERE job_uid=?1",
                [&s.job_uid],
            )?;
            tx.execute(
                "UPDATE crawl_sessions SET next_wakeup_at=?2 WHERE run_uid=?1",
                params![s.run_uid, wake],
            )?;
            SliceOutcome::CoolingDown {
                wake_at_unix_ms: wake,
            }
        }
    } else if reviewable {
        tx.execute(
            "UPDATE capture_jobs SET crawl_state='awaiting_review' WHERE job_uid=?1",
            [&s.job_uid],
        )?;
        SliceOutcome::AwaitingReview
    } else {
        return finish(tx, &s, false);
    };
    mirror_notes(&tx, &s.job_uid)?;
    tx.commit()?;
    Ok(outcome)
}

fn finish(tx: Transaction<'_>, s: &SessionRow, cancel: bool) -> Result<SliceOutcome> {
    let nodes = store::nodes_where(
        &tx,
        &s.run_uid,
        "acquisition_state IN ('unfetched','queued')",
    )?;
    // `max_pages` is a stop reason only when the page limit actually left work undone.
    let maxed:bool=tx.query_row("SELECT s.global_slots_committed>=s.max_pages AND EXISTS(SELECT 1 FROM crawl_nodes n
        WHERE n.run_uid=s.run_uid AND n.skip_reason='global_budget' AND n.acquisition_state='unfetched')
        FROM crawl_sessions s WHERE s.run_uid=?1",[&s.run_uid],|r|r.get(0))?;
    for node in nodes {
        grants::release_reservation(&tx, s, &node)?;
        tx.execute(
            "UPDATE crawl_nodes SET review_state=?2,acquisition_state='unfetched' WHERE id=?1
            AND review_state NOT IN ('denied','finished_skipped','cancelled_skipped')",
            params![
                node.id,
                if cancel {
                    "cancelled_skipped"
                } else {
                    "finished_skipped"
                }
            ],
        )?;
        tx.execute(
            "UPDATE crawl_nodes SET acquisition_state='unfetched' WHERE id=?1",
            [node.id],
        )?;
    }
    database::finish_archive_run(&tx, s.run_id)?;
    if let Some(root) = s.root_entry_id {
        database::refresh_entry_cached_bytes(&tx, root)?;
    }
    let reason = if cancel {
        Some("cancelled")
    } else if maxed {
        Some("max_pages")
    } else {
        None
    };
    tx.execute("UPDATE crawl_sessions SET stop_reason=?2,progress_json=json_set(progress_json,'$.finished',json('true')) WHERE run_uid=?1",params![s.run_uid,reason])?;
    if let Some(reason) = reason {
        tx.execute("UPDATE crawl_sessions SET progress_json=json_set(progress_json,'$.stop_reason',?2) WHERE run_uid=?1",params![s.run_uid,reason])?;
    }
    let run_status: String = tx.query_row(
        "SELECT status FROM archive_runs WHERE id=?1",
        [s.run_id],
        |r| r.get(0),
    )?;
    // As before: the job fails only when the run failed without saving anything; a stopped
    // or partially failed crawl that saved pages is a completed partial result.
    let saved = store::counts(&tx, &s.run_uid)?.saved;
    let (status, error) = if run_status == "failed" && saved == 0 {
        ("failed", Some("Crawl saved no pages."))
    } else {
        ("completed", None)
    };
    tx.execute("UPDATE capture_jobs SET status=?2,crawl_state=?3,error_text=?4,worker_lease_id=NULL,lease_expires_at=NULL,updated_at=?5 WHERE job_uid=?1",
        params![s.job_uid,status,if cancel{"cancelled"}else{"completed"},error,database::now_timestamp()])?;
    store::bump_revisions(&tx, &s.run_uid, false)?;
    mirror_notes(&tx, &s.job_uid)?;
    tx.commit()?;
    Ok(if cancel {
        SliceOutcome::Cancelled
    } else {
        SliceOutcome::Completed
    })
}

pub(crate) fn mirror_notes(conn: &Connection, job_uid: &str) -> Result<()> {
    let Some(s) = store::session_by_job(conn, job_uid)? else {
        return Ok(());
    };
    let state = store::job_crawl_state(conn, job_uid)?.context("missing crawl job")?;
    let counts = store::counts(conn, &s.run_uid)?;
    let mut progress: Value = serde_json::from_str(&s.progress_json)?;
    let obj = progress.as_object_mut().context("invalid crawl progress")?;
    for (key, value) in [
        ("state", json!(state.crawl_state)),
        ("external_mode", json!(s.external_mode)),
        ("pending_review", json!(counts.pending_review)),
        ("queued", json!(counts.queued)),
        ("saved", json!(counts.saved)),
        ("denied", json!(counts.denied)),
        ("root_entry_uid", json!(s.root_entry_uid)),
        ("preview_ready", json!(s.preview_ready)),
        ("needs_session_resupply", json!(s.needs_session_resupply)),
    ] {
        obj.insert(key.into(), value);
    }
    database::merge_capture_job_notes(conn, job_uid, &json!({"crawl":progress}))
}

pub fn has_active_capture_work(conn: &Connection) -> Result<bool> {
    database::has_active_capture_work(conn)
}

fn settle_interrupted_nodes(conn: &Connection, s: &SessionRow) -> Result<()> {
    let nodes = store::nodes_where(conn, &s.run_uid, "acquisition_state='in_progress'")?;
    for node in nodes {
        let item: Option<i64> = conn.query_row(
            "SELECT active_item_id FROM crawl_nodes WHERE id=?1",
            [node.id],
            |r| r.get(0),
        )?;
        if let Some(entry) = node.produced_entry_id {
            conn.execute(
                "UPDATE crawl_nodes SET acquisition_state='saved' WHERE id=?1",
                [node.id],
            )?;
            if let Some(item) = item {
                database::complete_archive_run_item(conn, item, entry)?;
            }
        } else if node.network_attempts < 2 {
            conn.execute(
                "UPDATE crawl_nodes SET acquisition_state='queued' WHERE id=?1",
                [node.id],
            )?;
            if let Some(item) = item {
                conn.execute("DELETE FROM archive_run_items WHERE id=?1", [item])?;
            }
        } else {
            grants::release_reservation(conn, s, &node)?;
            conn.execute("UPDATE crawl_nodes SET acquisition_state='failed',error_text='interrupted after two attempts' WHERE id=?1",[node.id])?;
            if let Some(item) = item {
                database::fail_archive_run_item(conn, item, "interrupted after two attempts")?;
            }
            counter(conn, s, "failed", 1)?;
        }
    }
    Ok(())
}

/// Restart recovery, per archive, before any worker or GC runs: leases are cleared,
/// interrupted nodes settled, and each crawl resumes, keeps waiting, or pauses for a
/// browser-session resupply when its queued work needs the seed origin's session.
pub fn recover_after_restart(conn: &Connection) -> Result<RecoveryReport> {
    let tx = immediate(conn)?;
    let jobs: Vec<String> = tx
        .prepare(
            "SELECT j.job_uid FROM capture_jobs j JOIN crawl_sessions s ON s.job_uid=j.job_uid
        WHERE j.status='running' AND j.crawl_state NOT IN ('completed','cancelled')",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut report = RecoveryReport::default();
    for job in jobs {
        tx.execute("UPDATE capture_jobs SET worker_lease_id=NULL,lease_expires_at=NULL,worker_lease_epoch=worker_lease_epoch+1 WHERE job_uid=?1",[&job])?;
        let s = store::session_by_job(&tx, &job)?.context("missing crawl session")?;
        settle_interrupted_nodes(&tx, &s)?;
        grants::recompute(&tx, &s)?;
        let needs:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM crawl_nodes WHERE run_uid=?1 AND acquisition_state='queued' AND exact_origin=?2)",params![s.run_uid,s.seed_origin],|r|r.get(0))?;
        let counts = store::counts(&tx, &s.run_uid)?;
        let state = if s.requires_browser_session && needs {
            report.paused_restart += 1;
            "paused_restart"
        } else if counts.queued == 0 && counts.pending_review > 0 {
            report.awaiting_review += 1;
            "awaiting_review"
        } else {
            report.resumed += 1;
            "submitted"
        };
        tx.execute(
            "UPDATE crawl_sessions SET needs_session_resupply=?2 WHERE run_uid=?1",
            params![s.run_uid, state == "paused_restart"],
        )?;
        tx.execute(
            "UPDATE capture_jobs SET crawl_state=?2 WHERE job_uid=?1",
            params![job, state],
        )?;
        store::bump_revisions(&tx, &s.run_uid, false)?;
        mirror_notes(&tx, &job)?;
    }
    tx.commit()?;
    Ok(report)
}

pub fn resume_with_session(conn: &Connection, job_uid: &str) -> Result<()> {
    let tx = immediate(conn)?;
    ensure!(
        tx.execute(
            "UPDATE crawl_sessions SET needs_session_resupply=0 WHERE job_uid=?1 AND job_uid IN
        (SELECT job_uid FROM capture_jobs WHERE status='running')",
            [job_uid]
        )? == 1,
        "crawl_finished"
    );
    tx.execute(
        "UPDATE capture_jobs SET crawl_state='submitted' WHERE job_uid=?1",
        [job_uid],
    )?;
    let s = store::session_by_job(&tx, job_uid)?.context("missing crawl session")?;
    store::bump_revisions(&tx, &s.run_uid, false)?;
    mirror_notes(&tx, job_uid)?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn perform_local(
    paths: &ArchivePaths,
    reader: &dyn BlobReader,
    locator: &str,
    archive_id: Option<&str>,
    config: &CaptureConfig,
    options: &CrawlOptions,
) -> Result<CaptureResult> {
    ensure!(
        options.external_mode != ExternalMode::Prompt,
        "Prompt crawls require the web UI or MCP."
    );
    let conn = database::open_or_initialize(&paths.archive_path)?;
    let job = config
        .job_uid
        .clone()
        .unwrap_or_else(|| format!("job_{}", Uuid::new_v4().simple()));
    let recipe = CaptureRecipe::from(config);
    submit_crawl(
        &conn,
        &CrawlSubmission {
            job_uid: &job,
            archive_id,
            created_by: None,
            locator,
            options,
            recipe: &recipe,
            requires_browser_session: config.browser_session.is_some(),
        },
    )?;
    let egress = EgressPolicy::from_env_and_seed(&Url::parse(locator)?)?;
    let deps = SliceDeps {
        cookie_rules: &config.cookie_rules,
        browser_session: config.browser_session.as_ref(),
        egress: &egress,
    };
    loop {
        match run_slice(paths, reader, &job, &deps)? {
            SliceOutcome::Continue => {}
            SliceOutcome::CoolingDown { wake_at_unix_ms } => thread::sleep(Duration::from_millis(
                wake_at_unix_ms.saturating_sub(store::now_ms()).max(0) as u64,
            )),
            SliceOutcome::Completed | SliceOutcome::Cancelled => break,
            SliceOutcome::Failed(message) => bail!("{message}"),
            other => bail!("crawl stopped: {other:?}"),
        }
    }
    capture_result(&conn, &job)
}

fn capture_result(conn: &Connection, job_uid: &str) -> Result<CaptureResult> {
    let s = store::session_by_job(conn, job_uid)?.context("missing crawl session")?;
    let status = conn.query_row(
        "SELECT status FROM archive_runs WHERE id=?1",
        [s.run_id],
        |r| r.get(0),
    )?;
    Ok(CaptureResult {
        run_uid: s.run_uid,
        status,
        completed_child_count: database::get_run_completed_child_count(conn, s.run_id)?,
        ublock_skipped: false,
        cookie_ext_skipped: false,
    })
}

#[cfg(test)]
pub(crate) fn run_fixture(
    conn: &Connection,
    store_path: &Path,
    run: &ArchiveRun,
    locator: &str,
    session: Option<&BrowserSession>,
    config: &CaptureConfig,
    options: &CrawlOptions,
    fetcher: &mut dyn CrawlFetcher,
) -> Result<CaptureResult> {
    let job = config.job_uid.as_deref().context("fixture job missing")?;
    let recipe = CaptureRecipe::from(config);
    submit_with_run(
        conn,
        &CrawlSubmission {
            job_uid: job,
            archive_id: Some("test"),
            created_by: None,
            locator,
            options,
            recipe: &recipe,
            requires_browser_session: session.is_some(),
        },
        Some(run),
    )?;
    let egress = EgressPolicy::from_env_and_seed(&Url::parse(locator)?)?;
    let deps = SliceDeps {
        cookie_rules: &config.cookie_rules,
        browser_session: session,
        egress: &egress,
    };
    loop {
        let lease = claim(conn, job)?.context("fixture could not claim")?;
        let publication = PublicationScope::enter(lease.clone());
        let s = store::session_by_job(conn, job)?.context("missing fixture session")?;
        if let Some((node, item, depth)) = pick(conn, &lease, &s, true)? {
            visit(
                conn, store_path, &lease, &s, &node, &item, depth, &deps, fetcher,
            )?;
        }
        let out = park(conn, &lease)?;
        drop(publication);
        release(conn, &lease)?;
        match out {
            SliceOutcome::Continue => {}
            SliceOutcome::CoolingDown { .. } => {
                // Fixtures skip pacing waits by making every origin ready at once.
                conn.execute(
                    "UPDATE crawl_origin_state SET next_ready_at=0 WHERE run_uid=?1",
                    [&s.run_uid],
                )?;
            }
            SliceOutcome::Completed | SliceOutcome::Cancelled | SliceOutcome::AwaitingReview => {
                break;
            }
            SliceOutcome::Failed(message) => bail!("{message}"),
            other => bail!("unexpected fixture outcome {other:?}"),
        }
    }
    capture_result(conn, job)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEED: &str = "https://example.com/docs/";

    fn archive() -> (tempfile::TempDir, ArchivePaths, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::archive::initialize_archive(
            dir.path(),
            &dir.path().join("store"),
            "crawl",
            false,
        )
        .unwrap();
        let conn = database::open_or_initialize(&paths.archive_path).unwrap();
        (dir, paths, conn)
    }

    fn submit(conn: &Connection, created_by: Option<&str>, mode: ExternalMode) -> Result<String> {
        let job = format!("job_{}", Uuid::new_v4().simple());
        let options = CrawlOptions {
            external_mode: mode,
            ..CrawlOptions::default()
        };
        submit_crawl(
            conn,
            &CrawlSubmission {
                job_uid: &job,
                archive_id: Some("test"),
                created_by,
                locator: SEED,
                options: &options,
                recipe: &CaptureRecipe::default(),
                requires_browser_session: false,
            },
        )?;
        Ok(job)
    }

    fn blob_count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM blobs", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn crawl_publication_is_fenced_inside_the_ingest_transaction() {
        let (_dir, paths, conn) = archive();
        let job = submit(&conn, None, ExternalMode::Off).unwrap();
        let lease = claim(&conn, &job).unwrap().unwrap();
        let _scope = PublicationScope::enter(lease.clone());
        crate::ingest::ingest_bytes(&conn, &paths.store_path, b"first", Some("html"), None)
            .unwrap();
        assert_eq!(blob_count(&conn), 1);
        // Another worker took the lease over (new epoch): nothing more may be published.
        conn.execute("UPDATE capture_jobs SET worker_lease_epoch = worker_lease_epoch + 1 WHERE job_uid = ?1", [&job]).unwrap();
        let err =
            crate::ingest::ingest_bytes(&conn, &paths.store_path, b"second", Some("html"), None)
                .unwrap_err();
        assert!(
            err.chain().any(|c| c.downcast_ref::<LeaseLost>().is_some()),
            "{err:#}"
        );
        assert_eq!(blob_count(&conn), 1);
        let second = crate::hash::hash_bytes(b"second");
        assert!(
            !paths
                .store_path
                .join(format!(
                    "raw/{}/{}/{second}.html",
                    &second[..1],
                    &second[1..2]
                ))
                .exists()
        );
        assert!(lease.lost.load(Ordering::Acquire));
    }

    #[test]
    fn crawl_gc_guard_blocks_only_active_work() {
        let (_dir, _paths, conn) = archive();
        let job = submit(&conn, None, ExternalMode::Prompt).unwrap();
        // Submitted crawls block GC until a worker has run.
        assert!(has_active_capture_work(&conn).unwrap());
        let lease = claim(&conn, &job).unwrap().unwrap();
        assert!(has_active_capture_work(&conn).unwrap());
        release(&conn, &lease).unwrap();
        conn.execute(
            "UPDATE capture_jobs SET crawl_state = 'awaiting_review' WHERE job_uid = ?1",
            [&job],
        )
        .unwrap();
        assert!(!has_active_capture_work(&conn).unwrap());
        conn.execute(
            "UPDATE capture_jobs SET crawl_state = 'cooling_down' WHERE job_uid = ?1",
            [&job],
        )
        .unwrap();
        assert!(!has_active_capture_work(&conn).unwrap());
        // An ordinary capture still blocks it.
        database::create_capture_job(&conn, "test").unwrap();
        assert!(has_active_capture_work(&conn).unwrap());
    }

    #[test]
    fn crawl_second_worker_cannot_claim_a_live_lease() {
        let (_dir, _paths, conn) = archive();
        let job = submit(&conn, None, ExternalMode::Off).unwrap();
        let first = claim(&conn, &job).unwrap().unwrap();
        assert!(claim(&conn, &job).unwrap().is_none());
        conn.execute(
            "UPDATE capture_jobs SET lease_expires_at = 0 WHERE job_uid = ?1",
            [&job],
        )
        .unwrap();
        let second = claim(&conn, &job).unwrap().unwrap();
        assert!(second.epoch > first.epoch);
        assert!(first.check(&conn).is_err());
        second.check(&conn).unwrap();
    }

    #[test]
    fn crawl_restart_recovery_keeps_the_crawl_and_retries_interrupted_nodes() {
        let (_dir, _paths, conn) = archive();
        let job = submit(&conn, None, ExternalMode::Off).unwrap();
        let lease = claim(&conn, &job).unwrap().unwrap();
        let s = store::session_by_job(&conn, &job).unwrap().unwrap();
        let (node, item, _) = pick(&conn, &lease, &s, true).unwrap().unwrap();
        // Crash: the server restarts with the node in progress and the lease held.
        assert_eq!(database::fail_stalled_capture_jobs(&conn).unwrap(), 0);
        let report = recover_after_restart(&conn).unwrap();
        assert_eq!(report.resumed, 1);
        let state = store::job_crawl_state(&conn, &job).unwrap().unwrap();
        assert_eq!(
            (state.status.as_str(), state.crawl_state.as_deref()),
            ("running", Some("submitted"))
        );
        let node = store::node_by_id(&conn, &s.run_uid, node.id)
            .unwrap()
            .unwrap();
        assert_eq!(node.acquisition_state, "queued");
        assert!(node.budget_reserved);
        let items: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM archive_run_items WHERE id = ?1",
                [item.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(items, 0);
        assert!(lease.check(&conn).is_err());

        // A second interruption exhausts the attempts: the node fails instead of looping.
        let lease = claim(&conn, &job).unwrap().unwrap();
        let s = store::session_by_job(&conn, &job).unwrap().unwrap();
        pick(&conn, &lease, &s, true).unwrap().unwrap();
        recover_after_restart(&conn).unwrap();
        let node = store::node_by_id(&conn, &s.run_uid, node.id)
            .unwrap()
            .unwrap();
        assert_eq!(node.acquisition_state, "failed");
        assert!(!node.budget_reserved);
    }

    #[test]
    fn crawl_restart_pauses_for_a_missing_browser_session() {
        let (_dir, _paths, conn) = archive();
        let job = format!("job_{}", Uuid::new_v4().simple());
        submit_crawl(
            &conn,
            &CrawlSubmission {
                job_uid: &job,
                archive_id: Some("test"),
                created_by: None,
                locator: SEED,
                options: &CrawlOptions::default(),
                recipe: &CaptureRecipe::default(),
                requires_browser_session: true,
            },
        )
        .unwrap();
        let report = recover_after_restart(&conn).unwrap();
        assert_eq!(report.paused_restart, 1);
        let s = store::session_by_job(&conn, &job).unwrap().unwrap();
        assert!(s.needs_session_resupply);
        resume_with_session(&conn, &job).unwrap();
        let s = store::session_by_job(&conn, &job).unwrap().unwrap();
        assert!(!s.needs_session_resupply);
        assert_eq!(
            store::job_crawl_state(&conn, &job)
                .unwrap()
                .unwrap()
                .crawl_state
                .as_deref(),
            Some("submitted")
        );
    }

    #[test]
    fn crawl_waiting_external_crawls_are_limited_per_user() {
        let (_dir, _paths, conn) = archive();
        for _ in 0..MAX_WAITING_EXTERNAL_CRAWLS {
            submit(&conn, Some("usr_a"), ExternalMode::Prompt).unwrap();
        }
        let err = submit(&conn, Some("usr_a"), ExternalMode::Prompt).unwrap_err();
        assert!(err.downcast_ref::<TooManyWaitingCrawls>().is_some());
        // Other users and same-site crawls are not counted.
        submit(&conn, Some("usr_b"), ExternalMode::Prompt).unwrap();
        submit(&conn, Some("usr_a"), ExternalMode::Off).unwrap();
    }

    #[test]
    fn crawl_outside_hosts_never_get_seed_credentials() {
        let (_dir, _paths, conn) = archive();
        let job = submit(&conn, None, ExternalMode::Prompt).unwrap();
        let s = store::session_by_job(&conn, &job).unwrap().unwrap();
        let rule = |pattern: Option<&str>, name: &str| database::CookieRule {
            rule_uid: format!("rule_{name}"),
            url_pattern: pattern.map(str::to_string),
            pattern_kind: "wildcard".to_string(),
            cookies_json: json!({ name: "v" }).to_string(),
            ordinal: 0,
            created_at: String::new(),
        };
        let rules = vec![rule(None, "global"), rule(Some("other.org"), "other")];
        let seed = destination_cookies(
            &rules,
            None,
            &s,
            &Url::parse("https://example.com/x").unwrap(),
        );
        assert!(seed.contains_key("global"));
        let other = destination_cookies(
            &rules,
            None,
            &s,
            &Url::parse("https://other.org/x").unwrap(),
        );
        assert_eq!(other.keys().collect::<Vec<_>>(), vec!["other"]);
        // Same host, other scheme or port, is another origin too.
        let port = destination_cookies(
            &rules,
            None,
            &s,
            &Url::parse("https://example.com:8443/x").unwrap(),
        );
        assert!(!port.contains_key("global"));
    }
}
