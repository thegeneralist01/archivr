//! Durable, approval-aware web crawling. The same engine drives local and server captures.

pub mod classify;
mod engine;
pub(crate) mod grants;
pub mod review;
pub mod rewrite;
pub mod robots;
pub mod url;

use std::{collections::HashMap, time::Duration};

use anyhow::Result;
use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::{
    archive::ArchivePaths,
    capture::{CaptureConfig, CaptureResult, StagedWebPage, WebPageFetch},
    downloader::http::PageProbe,
};

pub use engine::{
    CaptureRecipe, CrawlSubmission, MAX_WAITING_EXTERNAL_CRAWLS, RecoveryReport, SliceDeps,
    SliceOutcome, TooManyWaitingCrawls, has_active_capture_work, recover_after_restart,
    resume_with_session, run_slice, submit_crawl,
};
pub(crate) use engine::{check_publication_fence, mirror_notes};

pub const CRAWL_MAX_DEPTH_CAP: u32 = 10;
pub const CRAWL_MAX_PAGES_CAP: u32 = 1000;
pub const CRAWL_MAX_FILE_MIB_CAP: u32 = 1_048_576;
pub const DEFAULT_CRAWL_MAX_DEPTH: u32 = 3;
pub const DEFAULT_CRAWL_MAX_PAGES: u32 = 100;
pub const DEFAULT_MAX_PAGES_PER_EXTERNAL_HOST: u32 = 30;
pub const MAX_PAGES_PER_EXTERNAL_HOST_CAP: u32 = 1000;

const CRAWL_PAGE_TIMEOUT: Duration = Duration::from_secs(180);
const CRAWL_FILE_TIMEOUT: Duration = Duration::from_secs(1800);
const MAX_URL_LEN: usize = 2048;
const MIB: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CrawlScope {
    #[default]
    Prefix,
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

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prefix => "prefix",
            Self::Host => "host",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalMode {
    #[default]
    Off,
    Prompt,
    PreapproveAll,
}

impl ExternalMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Self::Off),
            "prompt" => Some(Self::Prompt),
            "preapprove_all" => Some(Self::PreapproveAll),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Prompt => "prompt",
            Self::PreapproveAll => "preapprove_all",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CrawlOptions {
    pub max_depth: u32,
    pub max_pages: u32,
    pub scope: CrawlScope,
    pub respect_robots: bool,
    pub include_files: bool,
    pub max_file_mib: u32,
    pub external_mode: ExternalMode,
    pub max_pages_per_external_host: u32,
    pub classify_external: bool,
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
            external_mode: ExternalMode::Off,
            max_pages_per_external_host: DEFAULT_MAX_PAGES_PER_EXTERNAL_HOST,
            classify_external: false,
        }
    }
}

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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub robots: Option<&'static str>,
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

/// Network/browser seam used by the durable engine's deterministic fixtures.
pub(crate) trait CrawlFetcher {
    fn probe(&mut self, url: &str, cookies: &HashMap<String, String>) -> Result<PageProbe>;
    fn robots(&mut self, origin: &Url, cookies: &HashMap<String, String>) -> robots::RobotsFetch;
    fn stage_page(&mut self, timestamp: &str, fetch: WebPageFetch<'_>) -> Result<StagedWebPage>;
    fn stage_file(
        &mut self,
        url: &str,
        cookies: &HashMap<String, String>,
        timestamp: &str,
        max_bytes: Option<u64>,
    ) -> Result<(String, String, Option<String>)>;
}

pub(crate) fn perform_crawl(
    paths: &ArchivePaths,
    reader: &dyn crate::blob_reader::BlobReader,
    locator: &str,
    archive_id: Option<&str>,
    config: &CaptureConfig,
    options: &CrawlOptions,
) -> Result<CaptureResult> {
    engine::perform_local(paths, reader, locator, archive_id, config, options)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn crawl_with(
    conn: &rusqlite::Connection,
    store_path: &std::path::Path,
    _user_id: i64,
    run: &crate::database::ArchiveRun,
    locator: &str,
    source: crate::capture::Source,
    _base_cookies: &HashMap<String, String>,
    session: Option<&crate::browser_session::BrowserSession>,
    config: &CaptureConfig,
    options: &CrawlOptions,
    fetcher: &mut dyn CrawlFetcher,
) -> Result<CaptureResult> {
    anyhow::ensure!(
        source == crate::capture::Source::Url,
        "Crawling is only supported for web page URLs."
    );
    engine::run_fixture(
        conn, store_path, run, locator, session, config, options, fetcher,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        archive,
        capture::Source,
        database,
        downloader::{http::UrlKind, singlefile::CollectedLinks},
    };
    use anyhow::bail;
    use robots::RobotsFetch;
    use serde_json::json;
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
            let dir = crate::spool::spool_path(&self.store_path).join(timestamp);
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
                    links: links
                        .iter()
                        .map(|l| crate::downloader::singlefile::CollectedLink {
                            url: l.to_string(),
                            text: None,
                            context: None,
                            zone: "unknown".to_string(),
                        })
                        .collect(),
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
            let dir = crate::spool::spool_path(&self.store_path).join(timestamp);
            std::fs::create_dir_all(&dir)?;
            let body = format!("{url}{}", "x".repeat(bytes));
            std::fs::write(dir.join(format!("{timestamp}.pdf")), &body)?;
            Ok((
                crate::hash::hash_bytes(body.as_bytes()),
                ".pdf".to_string(),
                Some("file.pdf".to_string()),
            ))
        }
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

    fn crawl_state(out: &Outcome) -> String {
        out.conn
            .query_row(
                "SELECT crawl_state FROM capture_jobs WHERE job_uid = ?1",
                [&out.job_uid],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn node_count(out: &Outcome, host: &str) -> i64 {
        out.conn
            .query_row(
                "SELECT COUNT(*) FROM crawl_nodes WHERE normalized_host = ?1",
                [host],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn outside_site() -> Vec<(String, Res)> {
        vec![
            (
                SEED.to_string(),
                Res::Page(vec![
                    "https://other.org/1",
                    "https://other.org/2",
                    "https://example.com/docs/a.html",
                    "https://example.com/blog/post",
                ]),
            ),
            (u("/docs/a.html"), Res::Page(vec![])),
            (u("/blog/post"), Res::Page(vec![])),
            (
                "https://other.org/1".to_string(),
                Res::Page(vec!["https://other.org/3", "https://third.net/z"]),
            ),
            ("https://other.org/2".to_string(), Res::Page(vec![])),
            ("https://other.org/3".to_string(), Res::Page(vec![])),
            ("https://third.net/z".to_string(), Res::Page(vec![])),
        ]
    }

    #[test]
    fn crawl_off_mode_never_records_outside_links() {
        let out = run(outside_site(), RobotsFetch::NotFound, options(3, 100), None);
        assert_eq!(out.child_urls(), vec![SEED.to_string(), u("/docs/a.html")]);
        assert_eq!(node_count(&out, "other.org"), 0);
        let outside: i64 = out
            .conn
            .query_row(
                "SELECT COUNT(*) FROM crawl_nodes WHERE scope_bucket != 'in_scope'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(outside, 0);
        assert_eq!(crawl_state(&out), "completed");
        assert_eq!(out.notes()["external_mode"], "off");
        assert_eq!(out.notes()["pending_review"], 0);
    }

    #[test]
    fn crawl_prompt_mode_waits_without_contacting_outside_links() {
        let out = run(
            outside_site(),
            RobotsFetch::NotFound,
            CrawlOptions {
                external_mode: ExternalMode::Prompt,
                ..options(3, 100)
            },
            None,
        );
        assert_eq!(out.child_urls(), vec![SEED.to_string(), u("/docs/a.html")]);
        // No probe, robots request or browser capture reached an unapproved URL.
        assert!(
            !out.calls
                .iter()
                .any(|c| c.contains("other.org") || c.contains("/blog/")),
            "{:?}",
            out.calls
        );
        assert_eq!(crawl_state(&out), "awaiting_review");
        let notes = out.notes();
        assert_eq!(notes["state"], "awaiting_review");
        assert_eq!(notes["pending_review"], 3);
        assert_eq!(notes["preview_ready"], true);
        assert!(notes["root_entry_uid"].as_str().is_some());
        let job = database::get_capture_job(&out.conn, &out.job_uid)
            .unwrap()
            .unwrap();
        assert_eq!(job.status, "running");
        let buckets: Vec<(String, String)> = out
            .conn
            .prepare(
                "SELECT fetch_url, scope_bucket FROM crawl_nodes \
                 WHERE review_state = 'pending_review' ORDER BY discovery_ordinal",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            buckets,
            vec![
                (
                    "https://other.org/1".to_string(),
                    "external_host".to_string()
                ),
                (
                    "https://other.org/2".to_string(),
                    "external_host".to_string()
                ),
                (u("/blog/post"), "same_host_out_of_prefix".to_string()),
            ]
        );
    }

    #[test]
    fn crawl_preapprove_all_respects_the_external_host_cap_and_depth() {
        let out = run(
            outside_site(),
            RobotsFetch::NotFound,
            CrawlOptions {
                external_mode: ExternalMode::PreapproveAll,
                max_pages_per_external_host: 1,
                ..options(2, 100)
            },
            None,
        );
        let children = out.child_urls();
        assert!(
            children.contains(&"https://other.org/1".to_string()),
            "{children:?}"
        );
        // Depth never resets at a host boundary: third.net is two links from the seed.
        assert!(
            children.contains(&"https://third.net/z".to_string()),
            "{children:?}"
        );
        assert!(!children.contains(&"https://other.org/2".to_string()));
        assert!(!children.contains(&"https://other.org/3".to_string()));
        assert!(
            !out.calls
                .iter()
                .any(|c| c.ends_with("other.org/2") || c.ends_with("other.org/3"))
        );
        let deferred: i64 = out
            .conn
            .query_row(
                "SELECT COUNT(*) FROM crawl_nodes WHERE skip_reason = 'host_budget'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(deferred, 2);
        // Budget-capped links cannot be fetched by this crawl, so it finishes.
        assert_eq!(crawl_state(&out), "completed");
        assert_eq!(out.result.as_ref().unwrap().status, "completed");
    }

    #[test]
    fn crawl_request_identity_is_stricter_than_the_archival_alias() {
        let https = Url::parse("https://www.example.com/a/index.html?utm_source=x").unwrap();
        let http = Url::parse("http://www.example.com/a/").unwrap();
        let port = Url::parse("https://www.example.com:8443/a/").unwrap();
        assert_eq!(url::page_key(&https), url::page_key(&http));
        assert_ne!(url::request_key(&https), url::request_key(&http));
        assert_ne!(url::request_key(&https), url::request_key(&port));
        assert_eq!(url::request_key(&https), "https://www.example.com/a/");
    }
}
