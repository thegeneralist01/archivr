//! Crawl capture: archives a start page and, breadth-first, the in-scope pages
//! and files it links to, as children of one `web`/`site` container entry.

pub mod rewrite;
pub mod robots;
pub mod url;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::Path,
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use reqwest::Url;
use serde_json::json;

use self::robots::{Robots, RobotsFetch};
use self::url::{Reject, ScopeRule, crawl_candidate, page_key};
use crate::{
    archive::ArchivePaths,
    browser_session::{BrowserSession, merge_cookies},
    capture::{
        self, CaptureConfig, CaptureResult, Source, StagedWebPage, WebPageFetch,
        resolve_cookies_for_url,
    },
    database,
    downloader::{
        http::{self, PageProbe, UrlKind},
        singlefile::LocalStorageSeed,
    },
};

pub const CRAWL_MAX_DEPTH_CAP: u32 = 10;
pub const CRAWL_MAX_PAGES_CAP: u32 = 1000;
pub const CRAWL_MAX_FILE_MIB_CAP: u32 = 1_048_576;
pub const DEFAULT_CRAWL_MAX_DEPTH: u32 = 3;
pub const DEFAULT_CRAWL_MAX_PAGES: u32 = 100;

const CRAWL_PAGE_TIMEOUT: Duration = Duration::from_secs(180);
const CRAWL_FILE_TIMEOUT: Duration = Duration::from_secs(1800);
const CRAWL_MIN_INTERVAL: Duration = Duration::from_secs(1);
const CRAWL_MAX_CRAWL_DELAY: Duration = Duration::from_secs(60);
const MAX_FRONTIER: usize = 10_000;
const MAX_URL_LEN: usize = 2048;
const MIB: u64 = 1024 * 1024;
/// robots.txt product token.
const ROBOTS_TOKEN: &str = "archivr";

/// Which links a crawl follows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CrawlScope {
    /// The start page's directory, e.g. `/en/latest/`.
    #[default]
    Prefix,
    /// The whole host.
    Host,
}

impl CrawlScope {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "prefix" => Some(Self::Prefix),
            "host" => Some(Self::Host),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrawlOptions {
    pub max_depth: u32,
    pub max_pages: u32,
    pub scope: CrawlScope,
    pub respect_robots: bool,
    pub include_files: bool,
    /// 0 = no limit.
    pub max_file_mib: u32,
}

impl Default for CrawlOptions {
    fn default() -> Self {
        Self {
            max_depth: DEFAULT_CRAWL_MAX_DEPTH,
            max_pages: DEFAULT_CRAWL_MAX_PAGES,
            scope: CrawlScope::Prefix,
            respect_robots: true,
            include_files: true,
            max_file_mib: 0,
        }
    }
}

/// Validates crawl limits. `Err` carries the user-facing message.
pub fn check_crawl_limits(max_depth: u32, max_pages: u32, max_file_mib: u32) -> Result<(), String> {
    if !(1..=CRAWL_MAX_DEPTH_CAP).contains(&max_depth) {
        return Err(format!(
            "crawl_max_depth must be between 1 and {CRAWL_MAX_DEPTH_CAP}"
        ));
    }
    if !(1..=CRAWL_MAX_PAGES_CAP).contains(&max_pages) {
        return Err(format!(
            "crawl_max_pages must be between 1 and {CRAWL_MAX_PAGES_CAP}"
        ));
    }
    if max_file_mib > CRAWL_MAX_FILE_MIB_CAP {
        return Err(format!(
            "crawl_max_file_mib must be between 0 and {CRAWL_MAX_FILE_MIB_CAP}"
        ));
    }
    Ok(())
}

/// Crawl progress, stored under `notes_json.crawl` of the capture job.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct CrawlProgress {
    pub max_depth: u32,
    pub max_pages: u32,
    pub scope: CrawlScope,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_url: Option<String>,
    pub respect_robots: bool,
    pub include_files: bool,
    pub max_file_mib: u32,
    pub pages_archived: u32,
    pub files_archived: u32,
    pub failed: u32,
    pub queued: u32,
    pub skipped_robots: u32,
    pub skipped_files: u32,
    pub skipped_too_large: u32,
    pub skipped_redirects: u32,
    /// `applied` | `not_found` | `unavailable` | `ignored`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub robots: Option<&'static str>,
    /// `cancelled` | `max_pages`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<&'static str>,
    pub finished: bool,
}

impl CrawlProgress {
    pub fn initial(o: &CrawlOptions) -> Self {
        Self {
            max_depth: o.max_depth,
            max_pages: o.max_pages,
            scope: o.scope,
            respect_robots: o.respect_robots,
            include_files: o.include_files,
            max_file_mib: o.max_file_mib,
            ..Self::default()
        }
    }
}

/// Network and browser access of a crawl; the test seam.
pub(crate) trait CrawlFetcher {
    fn probe(&mut self, url: &str, cookies: &HashMap<String, String>) -> Result<PageProbe>;
    fn robots(&mut self, origin: &Url, cookies: &HashMap<String, String>) -> RobotsFetch;
    fn stage_page(&mut self, timestamp: &str, fetch: WebPageFetch<'_>) -> Result<StagedWebPage>;
    fn stage_file(
        &mut self,
        url: &str,
        cookies: &HashMap<String, String>,
        timestamp: &str,
        max_bytes: Option<u64>,
    ) -> Result<(String, String, Option<String>)>;
    fn sleep(&mut self, d: Duration);
}

struct LiveFetcher<'a> {
    store_path: &'a Path,
    archive_id: Option<&'a str>,
    config: &'a CaptureConfig,
}

impl CrawlFetcher for LiveFetcher<'_> {
    fn probe(&mut self, url: &str, cookies: &HashMap<String, String>) -> Result<PageProbe> {
        http::probe_page(url, cookies)
    }

    fn robots(&mut self, origin: &Url, cookies: &HashMap<String, String>) -> RobotsFetch {
        robots::fetch(origin, cookies)
    }

    fn stage_page(&mut self, timestamp: &str, fetch: WebPageFetch<'_>) -> Result<StagedWebPage> {
        capture::stage_web_page(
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
        cookies: &HashMap<String, String>,
        timestamp: &str,
        max_bytes: Option<u64>,
    ) -> Result<(String, String, Option<String>)> {
        http::download_capped(
            url,
            self.store_path,
            timestamp,
            cookies,
            max_bytes,
            CRAWL_FILE_TIMEOUT,
        )
    }

    fn sleep(&mut self, d: Duration) {
        thread::sleep(d);
    }
}

pub(crate) fn perform_crawl(
    conn: &rusqlite::Connection,
    archive_paths: &ArchivePaths,
    archive_id: Option<&str>,
    user_id: i64,
    run: &database::ArchiveRun,
    locator: &str,
    source: Source,
    base_cookies: &HashMap<String, String>,
    session: Option<&BrowserSession>,
    config: &CaptureConfig,
    options: &CrawlOptions,
) -> Result<CaptureResult> {
    let mut fetcher = LiveFetcher {
        store_path: &archive_paths.store_path,
        archive_id,
        config,
    };
    crawl_with(
        conn,
        &archive_paths.store_path,
        user_id,
        run,
        locator,
        source,
        base_cookies,
        session,
        config,
        options,
        &mut fetcher,
    )
}

fn container_title(title: Option<String>, seed: &Url) -> String {
    title
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| format!("{}{}", seed.host_str().unwrap_or(""), seed.path()))
}

fn page_metadata(requested: &str, final_url: &str, depth: u32, from: Option<&str>) -> String {
    json!({
        "requested_locator": requested,
        "canonical_locator": final_url,
        "final_url": final_url,
        "crawl_depth": depth,
        "discovered_from": from,
    })
    .to_string()
}

/// Mutable state of one crawl after the container exists.
struct Crawl<'a> {
    conn: &'a rusqlite::Connection,
    store_path: &'a Path,
    user_id: i64,
    run: &'a database::ArchiveRun,
    config: &'a CaptureConfig,
    options: &'a CrawlOptions,
    session: Option<&'a BrowserSession>,
    fetcher: &'a mut dyn CrawlFetcher,
    container_id: i64,
    container_item_id: i64,
    scope: ScopeRule,
    progress: CrawlProgress,
    queue: VecDeque<(Url, u32, String)>,
    seen: HashSet<String>,
    robots: HashMap<String, Robots>,
    interval: Duration,
    last_fetch: Instant,
    next_ordinal: i64,
    attempted: u32,
}

impl Crawl<'_> {
    fn cookies_for(&self, url: &str) -> HashMap<String, String> {
        merge_cookies(
            resolve_cookies_for_url(&self.config.cookie_rules, url),
            self.session.filter(|s| s.applies_to(url)),
        )
    }

    fn enqueue(&mut self, links: &[String], depth: u32, from: &str) {
        for link in links {
            match crawl_candidate(link, &self.scope, self.options.include_files) {
                Ok(url) => {
                    if self.queue.len() >= MAX_FRONTIER {
                        continue;
                    }
                    if self.seen.insert(page_key(&url)) {
                        self.queue.push_back((url, depth, from.to_string()));
                    }
                }
                Err(Reject::FileExcluded) => {
                    if let Ok(url) = Url::parse(link)
                        && self.seen.insert(page_key(&url))
                    {
                        self.progress.skipped_files += 1;
                    }
                }
                Err(_) => {}
            }
        }
    }

    /// Fetches (once per origin) and returns the robots rules for `url`.
    fn robots_for(&mut self, url: &Url) -> &Robots {
        let origin = url.origin().ascii_serialization();
        if !self.robots.contains_key(&origin) {
            let cookies = self.cookies_for(url.as_str());
            let robots = match self.fetcher.robots(url, &cookies) {
                RobotsFetch::Found(body) => Robots::parse(&body, ROBOTS_TOKEN),
                RobotsFetch::NotFound => Robots::allow_all(),
                RobotsFetch::Unavailable => Robots::disallow_all(),
            };
            self.robots.insert(origin.clone(), robots);
        }
        &self.robots[&origin]
    }

    fn save_progress(&self) {
        if let Some(job_uid) = self.config.job_uid.as_deref()
            && let Err(e) = database::merge_capture_job_notes(
                self.conn,
                job_uid,
                &json!({ "crawl": &self.progress }),
            )
        {
            eprintln!("warn: crawl progress update failed for job {job_uid}: {e:#}");
        }
    }

    fn cancel_requested(&self) -> bool {
        self.config.job_uid.as_deref().is_some_and(|job_uid| {
            database::capture_job_cancel_requested(self.conn, job_uid).unwrap_or_else(|e| {
                eprintln!("warn: crawl cancel check failed for job {job_uid}: {e:#}");
                false
            })
        })
    }

    fn new_item(
        &mut self,
        requested: &str,
        canonical: &str,
        entity_kind: &str,
    ) -> Option<database::ArchiveRunItem> {
        let ordinal = self.next_ordinal;
        self.next_ordinal += 1;
        match database::create_archive_run_item(
            self.conn,
            self.run.id,
            Some(self.container_item_id),
            ordinal,
            requested,
            Some(canonical),
            "web",
            entity_kind,
        ) {
            Ok(item) => Some(item),
            Err(e) => {
                eprintln!("warn: crawl could not record item for {requested}: {e:#}");
                None
            }
        }
    }

    fn fail_item(&mut self, item: Option<&database::ArchiveRunItem>, url: &str, message: &str) {
        eprintln!("warn: crawl {url}: {message}");
        if let Some(item) = item
            && let Err(e) = database::fail_archive_run_item(self.conn, item.id, message)
        {
            eprintln!("warn: crawl could not mark item failed for {url}: {e:#}");
        }
        self.progress.failed += 1;
    }

    /// Archives one dequeued URL (or skips it), updating the counters.
    fn visit(&mut self, url: Url, depth: u32, from: &str) {
        if self.options.respect_robots && !self.robots_for(&url).is_allowed(&url) {
            self.progress.skipped_robots += 1;
            return;
        }
        let elapsed = self.last_fetch.elapsed();
        if elapsed < self.interval {
            self.fetcher.sleep(self.interval - elapsed);
        }
        self.last_fetch = Instant::now();

        let cookies = self.cookies_for(url.as_str());
        let probe = match self.fetcher.probe(url.as_str(), &cookies) {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("warn: crawl probe failed for {url}, trying the browser: {e:#}");
                None
            }
        };
        let final_url = probe
            .as_ref()
            .and_then(|p| Url::parse(&p.final_url).ok())
            .unwrap_or_else(|| url.clone());
        let final_key = page_key(&final_url);
        if final_key != page_key(&url) {
            if self.seen.contains(&final_key) || !self.scope.contains(&final_url) {
                self.progress.skipped_redirects += 1;
                return;
            }
            self.seen.insert(final_key);
        }

        if let Some(p) = &probe {
            if p.status == 404 || p.status == 410 {
                let item = self.new_item(url.as_str(), final_url.as_str(), "page");
                self.fail_item(item.as_ref(), url.as_str(), &format!("HTTP {}", p.status));
                self.attempted += 1;
                return;
            }
            if p.kind == UrlKind::File && (200..300).contains(&p.status) {
                self.visit_file(&url, &final_url, p.content_length, &cookies, depth, from);
                return;
            }
        }
        self.visit_page(&url, &final_url, &cookies, depth, from);
    }

    fn visit_file(
        &mut self,
        url: &Url,
        final_url: &Url,
        content_length: Option<u64>,
        cookies: &HashMap<String, String>,
        depth: u32,
        from: &str,
    ) {
        if !self.options.include_files {
            self.progress.skipped_files += 1;
            return;
        }
        let max_bytes =
            (self.options.max_file_mib > 0).then(|| u64::from(self.options.max_file_mib) * MIB);
        if let (Some(max), Some(len)) = (max_bytes, content_length)
            && len > max
        {
            self.progress.skipped_too_large += 1;
            return;
        }
        self.attempted += 1;
        let item = self.new_item(url.as_str(), final_url.as_str(), "file");
        let timestamp = capture::new_capture_timestamp();
        let temp_dir = self.store_path.join("temp").join(&timestamp);
        let staged = self
            .fetcher
            .stage_file(final_url.as_str(), cookies, &timestamp, max_bytes);
        let recorded = staged.and_then(|(hash, ext, title_hint)| {
            let item = item
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("no run item"))?;
            let temp_file = temp_dir.join(format!("{timestamp}{ext}"));
            let byte_size = std::fs::metadata(&temp_file)?.len() as i64;
            if !capture::hash_exists(&hash, &ext, self.store_path)? {
                capture::move_temp_to_raw(&temp_file, &hash, self.store_path)?;
            }
            let _ = std::fs::remove_dir_all(&temp_dir);
            let entry = capture::record_media_entry_with_metadata(
                self.conn,
                self.store_path,
                self.user_id,
                self.run,
                item,
                final_url.as_str(),
                Source::Url,
                &hash,
                &ext,
                byte_size,
                title_hint,
                Some(self.container_id),
                Some(self.container_id),
                page_metadata(url.as_str(), final_url.as_str(), depth, Some(from)),
            )?;
            database::refresh_entry_cached_bytes(self.conn, entry.id)?;
            Ok(())
        });
        match recorded {
            Ok(()) => self.progress.files_archived += 1,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&temp_dir);
                self.fail_item(
                    item.as_ref(),
                    url.as_str(),
                    &format!("Failed to download file: {e}"),
                );
            }
        }
    }

    fn visit_page(
        &mut self,
        url: &Url,
        final_url: &Url,
        cookies: &HashMap<String, String>,
        depth: u32,
        from: &str,
    ) {
        self.attempted += 1;
        let item = self.new_item(url.as_str(), final_url.as_str(), "page");
        let Some(item) = item else {
            self.progress.failed += 1;
            return;
        };
        let timestamp = capture::new_capture_timestamp();
        let session = self
            .session
            .filter(|s| s.storage_applies_to(final_url.as_str()));
        let storage_origin = session.and_then(|s| s.storage_origin());
        let storage_seed =
            storage_origin
                .as_deref()
                .zip(session)
                .map(|(origin, s)| LocalStorageSeed {
                    origin,
                    items: &s.local_storage,
                });
        let staged = self.fetcher.stage_page(
            &timestamp,
            WebPageFetch {
                url: final_url.as_str(),
                cookies,
                freedium: false,
                storage_seed,
                collect_links: depth < self.options.max_depth,
                timeout: Some(CRAWL_PAGE_TIMEOUT),
            },
        );
        let mut staged = match staged {
            Ok(staged) => staged,
            Err(e) => {
                self.fail_item(
                    Some(&item),
                    url.as_str(),
                    &format!("Failed to archive web page: {e}"),
                );
                return;
            }
        };
        let links = staged.links.take();
        let page_url = links
            .as_ref()
            .map_or(final_url.as_str(), |l| l.page_url.as_str())
            .to_string();
        match capture::record_web_page(
            self.conn,
            self.store_path,
            self.user_id,
            self.run,
            &item,
            url.as_str(),
            final_url.as_str(),
            staged,
            Some(self.container_id),
            page_metadata(url.as_str(), &page_url, depth, Some(from)),
        ) {
            Ok(_) => self.progress.pages_archived += 1,
            Err(e) => {
                self.fail_item(
                    Some(&item),
                    url.as_str(),
                    &format!("Failed to record web page: {e:#}"),
                );
                return;
            }
        }
        if let Some(links) = links
            && Url::parse(&links.page_url).is_ok_and(|u| self.scope.contains(&u))
        {
            self.enqueue(&links.links, depth + 1, &page_url);
        }
    }
}

pub(crate) fn crawl_with(
    conn: &rusqlite::Connection,
    store_path: &Path,
    user_id: i64,
    run: &database::ArchiveRun,
    locator: &str,
    source: Source,
    base_cookies: &HashMap<String, String>,
    session: Option<&BrowserSession>,
    config: &CaptureConfig,
    options: &CrawlOptions,
    fetcher: &mut dyn CrawlFetcher,
) -> Result<CaptureResult> {
    let container_item =
        database::create_archive_run_item(conn, run.id, None, 0, locator, None, "web", "site")?;
    let fail = |message: &str| Err(capture::fail_run(conn, run, &container_item, message));

    // 1. Seed checks.
    if source != Source::Url {
        return fail("Crawling is only supported for web page URLs.");
    }
    let Ok(locator_url) = Url::parse(locator) else {
        return fail("Crawling is only supported for web page URLs.");
    };
    let seed_started = Instant::now();
    let seed_probe = match fetcher.probe(locator, base_cookies) {
        Ok(p) => Some(p),
        Err(e) => {
            eprintln!("warn: probe failed for {locator}, assuming HTML: {e:#}");
            None
        }
    };
    if let Some(p) = &seed_probe {
        if p.status == 404 || p.status == 410 {
            return fail(&format!("Crawl start page returned HTTP {}.", p.status));
        }
        if p.kind == UrlKind::File && (200..300).contains(&p.status) {
            return fail(
                "Crawling needs an HTML page to start from; this URL is a file. \
                 Capture it without crawling.",
            );
        }
    }

    // 2. Stage the seed page; no container exists until it succeeds.
    let timestamp = capture::new_capture_timestamp();
    let seed_session = session.filter(|s| s.storage_applies_to(locator));
    let storage_origin = seed_session.and_then(|s| s.storage_origin());
    let storage_seed = storage_origin
        .as_deref()
        .zip(seed_session)
        .map(|(origin, s)| LocalStorageSeed {
            origin,
            items: &s.local_storage,
        });
    let mut staged = match fetcher.stage_page(
        &timestamp,
        WebPageFetch {
            url: locator,
            cookies: base_cookies,
            freedium: false,
            storage_seed,
            collect_links: options.max_depth > 0,
            timeout: Some(CRAWL_PAGE_TIMEOUT),
        },
    ) {
        Ok(staged) => staged,
        Err(e) => return fail(&format!("Failed to archive web page: {e}")),
    };
    let (ublock_skipped, cookie_ext_skipped) = (staged.ublock_skipped, staged.cookie_ext_skipped);
    let seed_links = staged.links.take();
    let probe_final = seed_probe
        .as_ref()
        .and_then(|p| Url::parse(&p.final_url).ok());
    let seed_url = seed_links
        .as_ref()
        .and_then(|l| Url::parse(&l.page_url).ok())
        .or_else(|| probe_final.clone())
        .unwrap_or_else(|| locator_url.clone());
    let seed_page_url = seed_url.to_string();
    let scope = ScopeRule::new(&seed_url, options.scope);
    let mut progress = CrawlProgress::initial(options);
    progress.scope_url = Some(scope.scope_url(&seed_url));

    // 3. Container entry.
    let container = (|| -> Result<database::ArchivedEntry> {
        let identity = database::upsert_source_identity(
            conn,
            "web",
            "site",
            None,
            Some(&seed_page_url),
            &seed_page_url,
        )?;
        let container = database::create_archived_entry(
            conn,
            &database::NewEntry {
                source_identity_id: identity,
                archive_run_id: run.id,
                parent_entry_id: None,
                root_entry_id: None,
                created_by_user_id: user_id,
                owned_by_user_id: user_id,
                source_kind: "web".to_string(),
                entity_kind: "site".to_string(),
                title: Some(container_title(staged.title.clone(), &seed_url)),
                visibility: "private".to_string(),
                representation_kind: "container".to_string(),
                source_metadata_json: json!({
                    "requested_locator": locator,
                    "canonical_locator": seed_page_url,
                    "crawl": {
                        "scope": options.scope,
                        "scope_url": progress.scope_url,
                        "max_depth": options.max_depth,
                        "max_pages": options.max_pages,
                        "respect_robots": options.respect_robots,
                        "include_files": options.include_files,
                        "max_file_mib": options.max_file_mib,
                    },
                })
                .to_string(),
                display_metadata_json: None,
            },
        )?;
        capture::create_structured_root(store_path, &container)?;
        database::complete_archive_run_item(conn, container_item.id, container.id)?;
        Ok(container)
    })();
    let container = match container {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_dir_all(store_path.join("temp").join(&timestamp));
            return fail(&format!("Failed to record crawl: {e:#}"));
        }
    };

    // 4. Seed page as the first child; its favicon also marks the container.
    let mut crawl = Crawl {
        conn,
        store_path,
        user_id,
        run,
        config,
        options,
        session,
        fetcher,
        container_id: container.id,
        container_item_id: container_item.id,
        scope,
        progress,
        queue: VecDeque::new(),
        seen: HashSet::new(),
        robots: HashMap::new(),
        interval: CRAWL_MIN_INTERVAL,
        last_fetch: seed_started,
        next_ordinal: 1,
        attempted: 1,
    };
    let seed_item = crawl.new_item(locator, &seed_page_url, "page");
    let seed_recorded = seed_item.as_ref().map(|item| {
        capture::record_web_page(
            conn,
            store_path,
            user_id,
            run,
            item,
            locator,
            &seed_page_url,
            staged,
            Some(container.id),
            page_metadata(locator, &seed_page_url, 0, None),
        )
    });
    match seed_recorded {
        Some(Ok((_, favicon))) => {
            crawl.progress.pages_archived += 1;
            if let Some((relpath, blob_id)) = favicon {
                let _ = database::add_entry_artifact(
                    conn,
                    &database::NewArtifact {
                        entry_id: container.id,
                        artifact_role: "favicon".to_string(),
                        storage_area: "raw".to_string(),
                        relpath,
                        blob_id: Some(blob_id),
                        logical_path: None,
                        metadata_json: None,
                    },
                );
            }
        }
        Some(Err(e)) => crawl.fail_item(
            seed_item.as_ref(),
            locator,
            &format!("Failed to record web page: {e:#}"),
        ),
        None => {
            let _ = std::fs::remove_dir_all(store_path.join("temp").join(&timestamp));
            crawl.progress.failed += 1;
        }
    }

    // 5. robots.txt of the scope origin decides the pace.
    if options.respect_robots {
        let scope_origin = seed_url.clone();
        let cookies = crawl.cookies_for(scope_origin.as_str());
        let fetched = crawl.fetcher.robots(&scope_origin, &cookies);
        crawl.progress.robots = Some(match &fetched {
            RobotsFetch::Found(_) => "applied",
            RobotsFetch::NotFound => "not_found",
            RobotsFetch::Unavailable => "unavailable",
        });
        let robots = match fetched {
            RobotsFetch::Found(body) => Robots::parse(&body, ROBOTS_TOKEN),
            RobotsFetch::NotFound => Robots::allow_all(),
            RobotsFetch::Unavailable => Robots::disallow_all(),
        };
        if let Some(delay) = robots.crawl_delay {
            crawl.interval = CRAWL_MIN_INTERVAL.max(delay.min(CRAWL_MAX_CRAWL_DELAY));
        }
        crawl
            .robots
            .insert(scope_origin.origin().ascii_serialization(), robots);
    } else {
        crawl.progress.robots = Some("ignored");
    }

    // 6. Frontier.
    for url in [Some(&locator_url), probe_final.as_ref(), Some(&seed_url)]
        .into_iter()
        .flatten()
    {
        crawl.seen.insert(page_key(url));
    }
    if options.max_depth >= 1
        && let Some(links) = &seed_links
        && crawl.scope.contains(&seed_url)
    {
        crawl.enqueue(&links.links, 1, &seed_page_url);
    }
    crawl.progress.queued = crawl.queue.len() as u32;
    crawl.save_progress();
    eprintln!(
        "info: crawl [{}/{}] {seed_page_url}",
        crawl.attempted, options.max_pages
    );

    // 7. Breadth-first crawl.
    while let Some((url, depth, from)) = crawl.queue.pop_front() {
        if crawl.attempted >= options.max_pages {
            crawl.progress.stop_reason = Some("max_pages");
            break;
        }
        if crawl.cancel_requested() {
            crawl.progress.stop_reason = Some("cancelled");
            break;
        }
        let shown = url.to_string();
        crawl.visit(url, depth, &from);
        crawl.progress.queued = crawl.queue.len() as u32;
        crawl.save_progress();
        eprintln!(
            "info: crawl [{}/{}] {shown}",
            crawl.attempted, options.max_pages
        );
    }

    // 8. Finish.
    if let Err(e) = database::refresh_entry_cached_bytes(conn, container.id) {
        eprintln!("warn: crawl could not refresh cached bytes: {e:#}");
    }
    database::finish_archive_run(conn, run.id)?;
    crawl.progress.queued = crawl.queue.len() as u32;
    crawl.progress.finished = true;
    crawl.save_progress();

    let status: String = conn
        .query_row(
            "SELECT status FROM archive_runs WHERE id = ?1",
            [run.id],
            |row| row.get(0),
        )
        .unwrap_or_else(|_| "completed".to_string());
    Ok(CaptureResult {
        run_uid: run.run_uid.clone(),
        status,
        completed_child_count: database::get_run_completed_child_count(conn, run.id).unwrap_or(0),
        ublock_skipped,
        cookie_ext_skipped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{archive, downloader::singlefile::CollectedLinks};
    use anyhow::bail;
    use std::path::PathBuf;

    const SEED: &str = "https://example.com/docs/";

    #[derive(Clone)]
    enum Res {
        Page(Vec<&'static str>),
        PageFails,
        File { bytes: usize, advertise: bool },
        Status(u16),
        Redirect(&'static str),
    }

    struct FakeFetcher {
        store_path: PathBuf,
        site: HashMap<String, Res>,
        robots: RobotsFetch,
        calls: Vec<String>,
        /// Stop is requested while this URL is being staged.
        cancel_on: Option<(String, PathBuf, String)>,
    }

    impl FakeFetcher {
        fn resolve(&self, url: &str) -> (String, Option<Res>) {
            match self.site.get(url) {
                Some(Res::Redirect(target)) => {
                    (target.to_string(), self.site.get(*target).cloned())
                }
                other => (url.to_string(), other.cloned()),
            }
        }
    }

    impl CrawlFetcher for FakeFetcher {
        fn probe(&mut self, url: &str, _: &HashMap<String, String>) -> Result<PageProbe> {
            self.calls.push(format!("probe {url}"));
            let (final_url, res) = self.resolve(url);
            let (status, kind, content_length) = match res {
                Some(Res::File { bytes, advertise }) => {
                    (200, UrlKind::File, advertise.then_some(bytes as u64))
                }
                Some(Res::Status(s)) => (s, UrlKind::Html, None),
                Some(_) => (200, UrlKind::Html, None),
                None => (404, UrlKind::Html, None),
            };
            Ok(PageProbe {
                status,
                final_url,
                kind,
                content_type: String::new(),
                content_length,
            })
        }

        fn robots(&mut self, origin: &Url, _: &HashMap<String, String>) -> RobotsFetch {
            self.calls
                .push(format!("robots {}", origin.origin().ascii_serialization()));
            self.robots.clone()
        }

        fn stage_page(
            &mut self,
            timestamp: &str,
            fetch: WebPageFetch<'_>,
        ) -> Result<StagedWebPage> {
            self.calls.push(format!("page {}", fetch.url));
            if let Some((url, archive_path, job_uid)) = &self.cancel_on
                && url == fetch.url
            {
                let other = database::open_or_initialize(archive_path)?;
                database::merge_capture_job_notes(
                    &other,
                    job_uid,
                    &json!({"crawl": {"cancel_requested": true}}),
                )?;
            }
            let (final_url, res) = self.resolve(fetch.url);
            let Some(Res::Page(links)) = res else {
                bail!("browser failed");
            };
            let dir = self.store_path.join("temp").join(timestamp);
            std::fs::create_dir_all(&dir)?;
            let html = format!("<title>{final_url}</title>");
            let temp_html = dir.join(format!("{timestamp}.html"));
            std::fs::write(&temp_html, &html)?;
            std::fs::write(dir.join(format!("{timestamp}.favicon.ico")), b"icon")?;
            Ok(StagedWebPage {
                timestamp: timestamp.to_string(),
                temp_html,
                html_hash: crate::hash::hash_bytes(html.as_bytes()),
                byte_size: html.len() as i64,
                title: Some(final_url.clone()),
                fonts: Vec::new(),
                media: vec![],
                favicon: Some((crate::hash::hash_bytes(b"icon"), ".ico".to_string())),
                ublock_skipped: false,
                cookie_ext_skipped: false,
                links: fetch.collect_links.then(|| CollectedLinks {
                    page_url: final_url,
                    links: links.iter().map(|l| l.to_string()).collect(),
                }),
            })
        }

        fn stage_file(
            &mut self,
            url: &str,
            _: &HashMap<String, String>,
            timestamp: &str,
            max_bytes: Option<u64>,
        ) -> Result<(String, String, Option<String>)> {
            self.calls.push(format!("file {url}"));
            let Some(Res::File { bytes, .. }) = self.resolve(url).1 else {
                bail!("not a file");
            };
            if max_bytes.is_some_and(|max| bytes as u64 > max) {
                bail!("file exceeds the crawl limit");
            }
            let dir = self.store_path.join("temp").join(timestamp);
            std::fs::create_dir_all(&dir)?;
            let body = format!("{url}{}", "x".repeat(bytes));
            std::fs::write(dir.join(format!("{timestamp}.pdf")), &body)?;
            Ok((
                crate::hash::hash_bytes(body.as_bytes()),
                ".pdf".to_string(),
                Some("file.pdf".to_string()),
            ))
        }

        fn sleep(&mut self, _: Duration) {}
    }

    struct Outcome {
        _dir: tempfile::TempDir,
        conn: rusqlite::Connection,
        result: Result<CaptureResult>,
        calls: Vec<String>,
        job_uid: String,
        store_path: PathBuf,
    }

    impl Outcome {
        fn notes(&self) -> serde_json::Value {
            let job = database::get_capture_job(&self.conn, &self.job_uid)
                .unwrap()
                .unwrap();
            serde_json::from_str::<serde_json::Value>(&job.notes_json.unwrap()).unwrap()["crawl"]
                .clone()
        }

        fn container_id(&self) -> Option<i64> {
            self.conn
                .query_row(
                    "SELECT id FROM archived_entries WHERE entity_kind = 'site'",
                    [],
                    |r| r.get(0),
                )
                .ok()
        }

        /// `(final_url, entity_kind, position, parent, depth)` of each child in order.
        fn children(&self) -> Vec<(String, String, i64, i64, i64)> {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT source_metadata_json, entity_kind, position, parent_entry_id, root_entry_id \
                     FROM archived_entries WHERE parent_entry_id IS NOT NULL ORDER BY position",
                )
                .unwrap();
            stmt.query_map([], |r| {
                let meta: String = r.get(0)?;
                let meta: serde_json::Value = serde_json::from_str(&meta).unwrap();
                let parent: i64 = r.get(3)?;
                assert_eq!(parent, r.get::<_, i64>(4)?);
                Ok((
                    meta["final_url"].as_str().unwrap().to_string(),
                    r.get(1)?,
                    r.get(2)?,
                    parent,
                    meta["crawl_depth"].as_i64().unwrap(),
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
        }

        fn child_urls(&self) -> Vec<String> {
            self.children().into_iter().map(|c| c.0).collect()
        }
    }

    fn u(path: &str) -> String {
        format!("https://example.com{path}")
    }

    fn run(
        site: Vec<(String, Res)>,
        robots: RobotsFetch,
        options: CrawlOptions,
        cancel_on: Option<&str>,
    ) -> Outcome {
        let dir = tempfile::tempdir().unwrap();
        let paths =
            archive::initialize_archive(dir.path(), &dir.path().join("store"), "crawl", false)
                .unwrap();
        let conn = database::open_or_initialize(&paths.archive_path).unwrap();
        let user_id = database::ensure_default_user(&conn).unwrap();
        let job_uid = database::create_capture_job_as(&conn, "test", None).unwrap();
        let archive_run = database::create_archive_run(&conn, user_id, 1).unwrap();
        let config = CaptureConfig {
            job_uid: Some(job_uid.clone()),
            crawl: Some(options.clone()),
            ..CaptureConfig::default()
        };
        let mut fetcher = FakeFetcher {
            store_path: paths.store_path.clone(),
            site: site.into_iter().collect(),
            robots,
            calls: Vec::new(),
            cancel_on: cancel_on
                .map(|url| (url.to_string(), paths.archive_path.clone(), job_uid.clone())),
        };
        let result = crawl_with(
            &conn,
            &paths.store_path,
            user_id,
            &archive_run,
            SEED,
            Source::Url,
            &HashMap::new(),
            None,
            &config,
            &options,
            &mut fetcher,
        );
        Outcome {
            _dir: dir,
            conn,
            result,
            calls: fetcher.calls,
            job_uid,
            store_path: paths.store_path,
        }
    }

    fn docs_site() -> Vec<(String, Res)> {
        vec![
            (
                SEED.to_string(),
                Res::Page(vec![
                    "https://example.com/docs/a.html",
                    "https://example.com/docs/b.html#top",
                    "https://example.com/blog/",
                    "mailto:x@example.com",
                ]),
            ),
            (
                u("/docs/a.html"),
                Res::Page(vec!["https://example.com/docs/c.html"]),
            ),
            (
                u("/docs/b.html"),
                Res::Page(vec![
                    "https://example.com/docs/a.html",
                    "https://example.com/docs/d.html",
                ]),
            ),
            (
                u("/docs/c.html"),
                Res::Page(vec!["https://example.com/docs/e.html"]),
            ),
            (u("/docs/d.html"), Res::Page(vec![])),
            (u("/docs/e.html"), Res::Page(vec![])),
        ]
    }

    fn options(max_depth: u32, max_pages: u32) -> CrawlOptions {
        CrawlOptions {
            max_depth,
            max_pages,
            ..CrawlOptions::default()
        }
    }

    #[test]
    fn crawl_limits_are_checked() {
        assert!(check_crawl_limits(1, 1, 0).is_ok());
        assert!(check_crawl_limits(10, 1000, CRAWL_MAX_FILE_MIB_CAP).is_ok());
        assert_eq!(
            check_crawl_limits(0, 1, 0).unwrap_err(),
            "crawl_max_depth must be between 1 and 10"
        );
        assert_eq!(
            check_crawl_limits(11, 1, 0).unwrap_err(),
            "crawl_max_depth must be between 1 and 10"
        );
        assert_eq!(
            check_crawl_limits(3, 0, 0).unwrap_err(),
            "crawl_max_pages must be between 1 and 1000"
        );
        assert_eq!(
            check_crawl_limits(3, 1001, 0).unwrap_err(),
            "crawl_max_pages must be between 1 and 1000"
        );
        assert_eq!(
            check_crawl_limits(3, 100, CRAWL_MAX_FILE_MIB_CAP + 1).unwrap_err(),
            "crawl_max_file_mib must be between 0 and 1048576"
        );
        assert_eq!(CrawlScope::parse("host"), Some(CrawlScope::Host));
        assert_eq!(CrawlScope::parse("site"), None);
    }

    #[test]
    fn crawl_bfs_order_depth_limit_and_container() {
        let out = run(docs_site(), RobotsFetch::NotFound, options(2, 100), None);
        let result = out.result.as_ref().unwrap();
        assert_eq!(result.status, "completed");
        assert_eq!(result.completed_child_count, 5);
        let container = out.container_id().unwrap();
        let children = out.children();
        assert_eq!(
            out.child_urls(),
            vec![
                SEED.to_string(),
                u("/docs/a.html"),
                u("/docs/b.html"),
                u("/docs/c.html"),
                u("/docs/d.html")
            ]
        );
        for (index, (_, kind, position, parent, _)) in children.iter().enumerate() {
            assert_eq!(kind, "page");
            assert_eq!(*position, index as i64);
            assert_eq!(*parent, container);
        }
        assert_eq!(
            children.iter().map(|c| c.4).collect::<Vec<_>>(),
            vec![0, 1, 1, 2, 2]
        );
        // Depth-2 pages are archived without collecting their links.
        assert!(!out.calls.iter().any(|c| c.contains("e.html")));

        let (kind, repr, title, meta): (String, String, String, String) = out
            .conn
            .query_row(
                "SELECT entity_kind, representation_kind, title, source_metadata_json FROM archived_entries WHERE id = ?1",
                [container],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!((kind.as_str(), repr.as_str()), ("site", "container"));
        assert_eq!(title, SEED);
        let meta: serde_json::Value = serde_json::from_str(&meta).unwrap();
        assert_eq!(meta["crawl"]["scope"], "prefix");
        assert_eq!(meta["crawl"]["scope_url"], SEED);
        assert_eq!(meta["crawl"]["max_depth"], 2);

        let notes = out.notes();
        assert_eq!(notes["pages_archived"], 5);
        assert_eq!(notes["failed"], 0);
        assert_eq!(notes["robots"], "not_found");
        assert_eq!(notes["finished"], true);
        assert!(notes.get("stop_reason").is_none());

        // The container shows the seed's favicon, sharing its blob.
        let (relpath, blobs): (String, i64) = out
            .conn
            .query_row(
                "SELECT relpath, (SELECT COUNT(DISTINCT blob_id) FROM entry_artifacts WHERE artifact_role = 'favicon') \
                 FROM entry_artifacts WHERE entry_id = ?1 AND artifact_role = 'favicon'",
                [container],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(out.store_path.join(relpath).exists());
        assert_eq!(blobs, 1);
        assert!(
            !out.store_path
                .join("temp")
                .read_dir()
                .unwrap()
                .any(|_| true)
        );
    }

    #[test]
    fn crawl_stops_at_max_pages() {
        let out = run(docs_site(), RobotsFetch::NotFound, options(3, 2), None);
        assert_eq!(out.child_urls(), vec![SEED.to_string(), u("/docs/a.html")]);
        let notes = out.notes();
        assert_eq!(notes["stop_reason"], "max_pages");
        assert_eq!(notes["pages_archived"], 2);
        assert_eq!(notes["finished"], true);
    }

    #[test]
    fn crawl_dedupes_and_scopes_redirects() {
        let site = vec![
            (
                SEED.to_string(),
                Res::Page(vec![
                    "https://example.com/docs/a.html",
                    "https://example.com/docs/alias.html",
                    "https://example.com/docs/away.html",
                    "https://example.com/docs/moved.html",
                ]),
            ),
            (u("/docs/a.html"), Res::Page(vec![])),
            (
                u("/docs/alias.html"),
                Res::Redirect("https://example.com/docs/a.html"),
            ),
            (u("/docs/away.html"), Res::Redirect("https://other.com/")),
            (
                u("/docs/moved.html"),
                Res::Redirect("https://example.com/docs/new.html"),
            ),
            (u("/docs/new.html"), Res::Page(vec![])),
        ];
        let out = run(site, RobotsFetch::NotFound, options(3, 100), None);
        assert_eq!(
            out.child_urls(),
            vec![SEED.to_string(), u("/docs/a.html"), u("/docs/new.html")]
        );
        assert_eq!(out.notes()["skipped_redirects"], 2);
        let (requested, final_url): (String, String) = out
            .conn
            .query_row(
                "SELECT json_extract(source_metadata_json, '$.requested_locator'), json_extract(source_metadata_json, '$.final_url') \
                 FROM archived_entries WHERE position = 2 AND parent_entry_id IS NOT NULL",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(requested, u("/docs/moved.html"));
        assert_eq!(final_url, u("/docs/new.html"));
    }

    #[test]
    fn crawl_applies_robots_rules() {
        let site = vec![
            (
                SEED.to_string(),
                Res::Page(vec![
                    "https://example.com/docs/a.html",
                    "https://example.com/docs/private/x.html",
                ]),
            ),
            (u("/docs/a.html"), Res::Page(vec![])),
            (u("/docs/private/x.html"), Res::Page(vec![])),
        ];
        let found = run(
            site.clone(),
            RobotsFetch::Found("User-agent: *\nDisallow: /docs/private/\n".to_string()),
            options(3, 100),
            None,
        );
        assert_eq!(
            found.child_urls(),
            vec![SEED.to_string(), u("/docs/a.html")]
        );
        assert_eq!(found.notes()["robots"], "applied");
        assert_eq!(found.notes()["skipped_robots"], 1);
        assert_eq!(
            found
                .calls
                .iter()
                .filter(|c| c.starts_with("robots"))
                .count(),
            1
        );

        let unavailable = run(
            site.clone(),
            RobotsFetch::Unavailable,
            options(3, 100),
            None,
        );
        assert_eq!(unavailable.child_urls(), vec![SEED.to_string()]);
        assert_eq!(unavailable.notes()["robots"], "unavailable");
        assert_eq!(unavailable.notes()["skipped_robots"], 2);

        let ignored = run(
            site,
            RobotsFetch::Unavailable,
            CrawlOptions {
                respect_robots: false,
                ..options(3, 100)
            },
            None,
        );
        assert_eq!(ignored.child_urls().len(), 3);
        assert_eq!(ignored.notes()["robots"], "ignored");
        assert!(!ignored.calls.iter().any(|c| c.starts_with("robots")));
    }

    fn file_site() -> Vec<(String, Res)> {
        vec![
            (
                SEED.to_string(),
                Res::Page(vec![
                    "https://example.com/docs/paper.pdf",
                    "https://example.com/docs/download",
                    "https://example.com/docs/huge.pdf",
                ]),
            ),
            (
                u("/docs/paper.pdf"),
                Res::File {
                    bytes: 10,
                    advertise: true,
                },
            ),
            (
                u("/docs/download"),
                Res::File {
                    bytes: 10,
                    advertise: false,
                },
            ),
            (
                u("/docs/huge.pdf"),
                Res::File {
                    bytes: 3 * MIB as usize,
                    advertise: true,
                },
            ),
        ]
    }

    #[test]
    fn crawl_archives_files_within_limits() {
        let out = run(
            file_site(),
            RobotsFetch::NotFound,
            CrawlOptions {
                max_file_mib: 1,
                ..options(3, 100)
            },
            None,
        );
        let children = out.children();
        assert_eq!(
            children
                .iter()
                .map(|c| (c.0.clone(), c.1.clone()))
                .collect::<Vec<_>>(),
            vec![
                (SEED.to_string(), "page".to_string()),
                (u("/docs/paper.pdf"), "file".to_string()),
                (u("/docs/download"), "file".to_string()),
            ]
        );
        let notes = out.notes();
        assert_eq!(notes["files_archived"], 2);
        assert_eq!(notes["skipped_too_large"], 1);
        assert!(
            !out.calls
                .iter()
                .any(|c| c == &format!("file {}", u("/docs/huge.pdf")))
        );

        let unlimited = run(file_site(), RobotsFetch::NotFound, options(3, 100), None);
        assert_eq!(unlimited.notes()["files_archived"], 3);
    }

    #[test]
    fn crawl_skips_files_when_excluded() {
        let out = run(
            file_site(),
            RobotsFetch::NotFound,
            CrawlOptions {
                include_files: false,
                ..options(3, 100)
            },
            None,
        );
        assert_eq!(out.child_urls(), vec![SEED.to_string()]);
        // Two by extension, one by its probed Content-Type.
        assert_eq!(out.notes()["skipped_files"], 3);
        assert!(!out.calls.iter().any(|c| c.starts_with("file ")));
    }

    #[test]
    fn crawl_records_failed_children() {
        let site = vec![
            (
                SEED.to_string(),
                Res::Page(vec![
                    "https://example.com/docs/gone.html",
                    "https://example.com/docs/broken.html",
                    "https://example.com/docs/ok.html",
                ]),
            ),
            (u("/docs/gone.html"), Res::Status(410)),
            (u("/docs/broken.html"), Res::PageFails),
            (u("/docs/ok.html"), Res::Page(vec![])),
        ];
        let out = run(site, RobotsFetch::NotFound, options(3, 100), None);
        let result = out.result.as_ref().unwrap();
        assert_eq!(result.status, "failed");
        assert_eq!(result.completed_child_count, 2);
        assert_eq!(out.child_urls(), vec![SEED.to_string(), u("/docs/ok.html")]);
        let errors: Vec<String> = out
            .conn
            .prepare(
                "SELECT error_text FROM archive_run_items WHERE status = 'failed' ORDER BY ordinal",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(errors[0], "HTTP 410");
        assert!(
            errors[1].starts_with("Failed to archive web page"),
            "{errors:?}"
        );
        assert_eq!(out.notes()["failed"], 2);
    }

    #[test]
    fn crawl_seed_failures_create_no_container() {
        let failing = run(
            vec![(SEED.to_string(), Res::PageFails)],
            RobotsFetch::NotFound,
            options(3, 100),
            None,
        );
        let err = failing.result.as_ref().unwrap_err().to_string();
        assert!(err.starts_with("Failed to archive web page"), "{err}");
        assert_eq!(failing.container_id(), None);

        let file = run(
            vec![(
                SEED.to_string(),
                Res::File {
                    bytes: 1,
                    advertise: true,
                },
            )],
            RobotsFetch::NotFound,
            options(3, 100),
            None,
        );
        assert!(
            file.result
                .as_ref()
                .unwrap_err()
                .to_string()
                .starts_with("Crawling needs an HTML page")
        );
        assert_eq!(file.container_id(), None);

        let missing = run(vec![], RobotsFetch::NotFound, options(3, 100), None);
        assert_eq!(
            missing.result.as_ref().unwrap_err().to_string(),
            "Crawl start page returned HTTP 404."
        );
        assert!(!missing.calls.iter().any(|c| c.starts_with("page ")));
    }

    #[test]
    fn crawl_stops_when_cancelled() {
        let out = run(
            docs_site(),
            RobotsFetch::NotFound,
            options(3, 100),
            Some("https://example.com/docs/a.html"),
        );
        assert_eq!(out.child_urls(), vec![SEED.to_string(), u("/docs/a.html")]);
        let notes = out.notes();
        assert_eq!(notes["stop_reason"], "cancelled");
        assert_eq!(notes["cancel_requested"], true);
        assert_eq!(notes["finished"], true);
        assert_eq!(out.result.as_ref().unwrap().status, "completed");
    }
}
