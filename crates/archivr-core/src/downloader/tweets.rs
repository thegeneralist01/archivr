use anyhow::{Context, Result, bail};
use regex::Regex;
use std::{
    collections::HashMap,
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::LazyLock,
};

use crate::twitter::parse_tweet_id;

/// Returns the part of an `http(s)://` URL after the host (no leading `/`, query and
/// fragment kept) when the host is an X/Twitter host; `None` for any other input.
pub(crate) fn x_url_path(path: &str) -> Option<&str> {
    let without_scheme = path
        .strip_prefix("https://")
        .or_else(|| path.strip_prefix("http://"))?;
    let (host, url_path) = without_scheme.split_once('/')?;
    matches!(
        host,
        "x.com"
            | "www.x.com"
            | "mobile.x.com"
            | "twitter.com"
            | "www.twitter.com"
            | "mobile.twitter.com"
    )
    .then_some(url_path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TweetMode {
    Single,
    Thread,
    Trace,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TraceSummary {
    pub posts: usize,
    pub authors: usize,
    pub truncated: bool,
    pub missing: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TweetCaptureOutput {
    pub relpaths: Vec<String>,
    pub trace: Option<TraceSummary>,
}

/// Extracts a tweet ID from a supported X/Twitter status URL or an archivr
/// shorthand like `"tweet:123"`, `"x:thread:123"`, `"x:trace:123"`, or `"x:tweet:123:trace"`.
pub(crate) fn tweet_id_from_path(path: &str) -> Option<String> {
    if path.starts_with("https://") || path.starts_with("http://") {
        let url_path = x_url_path(path)?;
        // Share links carry `?s=46`-style queries and fragments; drop them first.
        let mut segments = url_path.split(['?', '#']).next()?.split('/');
        let id = match (segments.next(), segments.next()) {
            (Some("i"), Some("web")) => (segments.next() == Some("status"))
                .then(|| segments.next())
                .flatten(),
            (Some(user), Some("status")) if !user.is_empty() => segments.next(),
            _ => None,
        }?;
        return parse_tweet_id(id);
    }

    let base = path.strip_suffix(":trace").unwrap_or(path);
    base.split(':').next_back().and_then(parse_tweet_id)
}

/// Resolves `path` relative to `cwd` if it is not already absolute.
fn absolutize_path_from_cwd(path: PathBuf, cwd: &Path) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    }
}

/// Builds the CLI argument list for the Python tweet scraper.
/// When `thread` is true, recursive flags are added to follow reply chains.
fn build_scraper_args(
    tweet_id: &str,
    thread: bool,
    output_dir: &Path,
    temp_dir: &Path,
    credentials_file: &Path,
) -> Vec<String> {
    let mut args = vec![
        "--tweet-ids".to_string(),
        tweet_id.to_string(),
        "--output-dir".to_string(),
        output_dir.display().to_string(),
        "--media-dir".to_string(),
        temp_dir.join("media").display().to_string(),
        "--download-media".to_string(),
        "--credentials-file".to_string(),
        credentials_file.display().to_string(),
    ];

    if thread {
        args.push("--recursive-replied-to-tweets".to_string());
        args.push("--recursive-replied-to-tweets-quotes-retweets".to_string());
        args.push("--download-replied-to-tweets-media".to_string());
    } else {
        args.push("--no-recursive".to_string());
    }

    args
}

/// Resolves credentials (cookie rule temp file or `ARCHIVR_TWITTER_CREDENTIALS_FILE`),
/// runs the scraper in the spool, ingests its assets and JSON into `raw/`,
/// and returns immutable canonical store-relative JSON paths + optional trace summary.
fn run_scraper_staged(
    conn: &rusqlite::Connection,
    tweet_id: &str,
    mode: TweetMode,
    store_path: &Path,
    timestamp: &str,
    cookies: &HashMap<String, String>,
) -> Result<TweetCaptureOutput> {
    let invocation_cwd = env::current_dir().context("Failed to read current working directory")?;
    let _cleanup = crate::spool::CleanupDir(crate::spool::spool_path(store_path).join(timestamp));

    // staging_dir = spool/{timestamp}/tweet_stage/
    // staging_tweets_dir = staging_dir/raw_tweets/  ← scraper writes JSONs here
    // Scraper media-dir = staging_dir/media/
    let staging_dir = crate::spool::spool_path(store_path)
        .join(timestamp)
        .join("tweet_stage");
    let staging_tweets_dir = staging_dir.join("raw_tweets");
    fs::create_dir_all(&staging_tweets_dir)?;

    let python = env::var_os("ARCHIVR_TWEET_PYTHON").unwrap_or_else(|| OsString::from("python3"));
    let scraper_path = env::var_os("ARCHIVR_TWEET_SCRAPER")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("vendor/twitter/scrape_user_tweet_contents.py"));
    let scraper_path = absolutize_path_from_cwd(scraper_path, &invocation_cwd);
    let temp_creds_path: Option<PathBuf>;
    let credentials_file: PathBuf;
    let has_twitter_cookies = cookies.contains_key("ct0") && cookies.contains_key("auth_token");
    if has_twitter_cookies {
        let cf = crate::spool::spool_path(store_path)
            .join(timestamp)
            .join("twitter-creds.txt");
        let creds_str = cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(";");
        {
            use std::io::Write;
            #[cfg(unix)]
            let mut f = {
                use std::os::unix::fs::OpenOptionsExt;
                std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&cf)
                    .context("failed to write twitter credentials file")?
            };
            #[cfg(not(unix))]
            let mut f =
                std::fs::File::create(&cf).context("failed to write twitter credentials file")?;
            f.write_all(creds_str.as_bytes())
                .context("failed to write twitter credentials file")?
        }
        temp_creds_path = Some(cf.clone());
        credentials_file = cf;
    } else if let Some(env_path) = env::var_os("ARCHIVR_TWITTER_CREDENTIALS_FILE") {
        credentials_file = absolutize_path_from_cwd(PathBuf::from(env_path), &invocation_cwd);
        temp_creds_path = None;
        if !credentials_file.is_file() {
            bail!(
                "Twitter credentials file not found: {}",
                credentials_file.display()
            );
        }
    } else {
        bail!(
            "Twitter scraping requires either cookie rules for x.com/twitter.com \
             or ARCHIVR_TWITTER_CREDENTIALS_FILE to be set."
        );
    }

    let (staged_jsons, trace_summary) = if mode == TweetMode::Trace {
        let mut worker = crate::twitter::TraceWorkerClient::spawn(
            &python,
            &scraper_path,
            &staging_dir,
            &staging_tweets_dir,
            &staging_dir.join("media"),
            &credentials_file,
        )?;
        let limits = crate::tweet_trace::TraceLimits::from_env();
        let expand_res = crate::tweet_trace::expand(tweet_id, &mut worker, limits);
        let finish_res = worker.finish();
        if let Some(cf) = &temp_creds_path {
            let _ = fs::remove_file(cf);
        }
        let graph = match expand_res {
            Ok(graph) => {
                finish_res?;
                graph
            }
            Err(err) => {
                let _ = fs::remove_dir_all(&staging_dir);
                return Err(err);
            }
        };

        // Ingest only JSON files belonging to included trace nodes (rejected linked posts,
        // e.g. wrong-author downward replies or hop-limited quotes/reposts, may have been
        // written to staging_tweets_dir during inspection).
        let mut jsons = Vec::with_capacity(graph.nodes.len());
        for node in &graph.nodes {
            let path = staging_tweets_dir.join(format!("tweet-{}.json", node.id));
            if !path.exists() {
                let _ = fs::remove_dir_all(&staging_dir);
                bail!(
                    "Tweet trace completed but expected JSON file is missing: {}",
                    path.display()
                );
            }
            jsons.push(path);
        }
        let summary = TraceSummary {
            posts: graph.nodes.len(),
            authors: graph.authors.len(),
            truncated: graph.truncated,
            missing: graph.missing,
        };
        (jsons, Some(summary))
    } else {
        let mut cmd = Command::new(&python);
        cmd.env("PYTHONDONTWRITEBYTECODE", "1");
        // Run the scraper from staging_dir so relative paths in JSON resolve correctly.
        cmd.current_dir(&staging_dir).arg(&scraper_path);
        for arg in build_scraper_args(
            tweet_id,
            mode == TweetMode::Thread,
            &staging_tweets_dir,
            &staging_dir,
            &credentials_file,
        ) {
            cmd.arg(arg);
        }

        let spawn_result = cmd.output().with_context(|| {
            format!(
                "Failed to spawn tweet scraper at {}",
                scraper_path.display()
            )
        });
        if let Some(cf) = &temp_creds_path {
            let _ = fs::remove_file(cf);
        }
        let output = spawn_result?;
        if !output.status.success() {
            let _ = fs::remove_dir_all(&staging_dir);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            bail!(
                "Tweet scraper failed.\nstdout:\n{}\nstderr:\n{}",
                stdout.trim(),
                stderr.trim()
            );
        }

        let root_json = staging_tweets_dir.join(format!("tweet-{tweet_id}.json"));
        if !root_json.exists() {
            let _ = fs::remove_dir_all(&staging_dir);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            bail!(
                "Tweet scraper completed but did not create expected JSON file: {}\nstdout:\n{}\nstderr:\n{}",
                root_json.display(),
                stdout.trim(),
                stderr.trim()
            );
        }

        // Remove the scraping_summary.json if the scraper left one.
        cleanup_summary(&staging_tweets_dir)?;

        // Collect all tweet-*.json files from staging (this is the exact touched set).
        let mut staged_jsons: Vec<PathBuf> = fs::read_dir(&staging_tweets_dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("tweet-") && n.ends_with(".json"))
            })
            .collect();
        staged_jsons.sort();
        (staged_jsons, None)
    };

    // Embed canonical asset paths before ingesting the immutable JSON blobs.
    let mut relpaths = Vec::with_capacity(staged_jsons.len());
    let mut archived_assets = HashMap::new();
    for staged_path in &staged_jsons {
        let contents = fs::read_to_string(staged_path)?;
        let rewritten = rewrite_json_asset_paths(
            conn,
            &contents,
            &staging_tweets_dir,
            &staging_dir,
            store_path,
            &mut archived_assets,
        )?;

        if rewritten != contents {
            fs::write(staged_path, rewritten)?;
        }
        let blob =
            crate::ingest::ingest_file(conn, store_path, staged_path, Some("application/json"))?;
        relpaths.push(blob.raw_relpath);
    }

    // Clean up the staging directory (media already moved to raw/ by rewrite_tweet_outputs).
    let _ = fs::remove_dir_all(&staging_dir);

    Ok(TweetCaptureOutput {
        relpaths,
        trace: trace_summary,
    })
}

/// Archives a tweet, thread, or trace identified by `path`.
pub fn archive_mode(
    conn: &rusqlite::Connection,
    reader: &dyn crate::blob_reader::BlobReader,
    path: &str,
    mode: TweetMode,
    store_path: &Path,
    timestamp: &str,
    cookies: &HashMap<String, String>,
) -> Result<TweetCaptureOutput> {
    let tweet_id = tweet_id_from_path(path).context("Invalid tweet ID")?;
    if mode == TweetMode::Single
        && let Some(relpath) = crate::database::existing_tweet_relpath(conn, &tweet_id)?
        && reader.materialize(&relpath).is_ok()
    {
        return Ok(TweetCaptureOutput {
            relpaths: vec![relpath],
            trace: None,
        });
    }
    run_scraper_staged(conn, &tweet_id, mode, store_path, timestamp, cookies)
}

/// Re-archives a tweet, thread, or trace as new immutable JSON blobs.
pub fn rearchive_mode(
    conn: &rusqlite::Connection,
    path: &str,
    mode: TweetMode,
    store_path: &Path,
    timestamp: &str,
    cookies: &HashMap<String, String>,
) -> Result<TweetCaptureOutput> {
    let tweet_id = tweet_id_from_path(path).context("Invalid tweet ID")?;
    run_scraper_staged(conn, &tweet_id, mode, store_path, timestamp, cookies)
}

/// Archives a tweet (or full thread) identified by `path`.
///
/// Returns store-relative relpaths of all tweet JSON files registered for this capture.
/// For single tweets already archived, resolves the logical artifact without re-downloading.
/// New or thread captures stage in the spool before content-addressed ingestion.
pub fn archive(
    conn: &rusqlite::Connection,
    reader: &dyn crate::blob_reader::BlobReader,
    path: &str,
    thread: bool,
    store_path: &Path,
    timestamp: &str,
    cookies: &HashMap<String, String>,
) -> Result<Vec<String>> {
    let mode = if thread {
        TweetMode::Thread
    } else {
        TweetMode::Single
    };
    Ok(archive_mode(conn, reader, path, mode, store_path, timestamp, cookies)?.relpaths)
}

/// Re-archives a tweet or thread as new immutable JSON blobs.
/// Always runs the scraper; existing artifacts remain intact until the caller swaps them.
/// Returns store-relative relpaths of all produced tweet JSON files.
/// If the scraper fails (tweet deleted/private), returns an error; existing files are untouched.
pub fn rearchive(
    conn: &rusqlite::Connection,
    path: &str,
    thread: bool,
    store_path: &Path,
    timestamp: &str,
    cookies: &HashMap<String, String>,
) -> Result<Vec<String>> {
    let mode = if thread {
        TweetMode::Thread
    } else {
        TweetMode::Single
    };
    Ok(rearchive_mode(conn, path, mode, store_path, timestamp, cookies)?.relpaths)
}

/// Removes the `scraping_summary.json` file left by the scraper, if present.
fn cleanup_summary(output_dir: &Path) -> Result<()> {
    let summary_path = output_dir.join("scraping_summary.json");
    if summary_path.exists() {
        fs::remove_file(summary_path)?;
    }
    Ok(())
}

/// Returns a lazily-compiled regex matching `"avatar_local_path": "..."` in JSON.
fn avatar_regex() -> &'static Regex {
    static REGEX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#""avatar_local_path"\s*:\s*"([^"\n]+)""#).unwrap());
    &REGEX
}

/// Returns a lazily-compiled regex matching `"local_path": "..."` in JSON.
fn media_regex() -> &'static Regex {
    static REGEX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#""local_path"\s*:\s*"([^"\n]+)""#).unwrap());
    &REGEX
}

/// Rewrites all `avatar_local_path` and `local_path` references in `contents`,
/// archiving each referenced file into the raw store and returning the updated
/// JSON string. `archived_assets` is a cache to avoid re-archiving the same
/// file when it is referenced by multiple tweets.
fn rewrite_json_asset_paths(
    conn: &rusqlite::Connection,
    contents: &str,
    output_dir: &Path,
    temp_dir: &Path,
    store_path: &Path,
    archived_assets: &mut HashMap<String, String>,
) -> Result<String> {
    let has_avatar = contents.contains("\"avatar_local_path\"");
    let has_media = contents.contains("\"local_path\"");
    if !has_avatar && !has_media {
        return Ok(contents.to_string());
    }

    let mut rewritten = contents.to_string();

    if has_avatar {
        for captures in avatar_regex().captures_iter(contents) {
            let old_path = &captures[1];
            let new_path = archive_asset_reference(
                conn,
                old_path,
                output_dir,
                store_path,
                "avatar",
                archived_assets,
            )?;
            if old_path != new_path {
                rewritten = rewritten.replace(
                    &captures[0],
                    &format!(r#""avatar_local_path": "{new_path}""#),
                );
            }
        }
    }

    if has_media {
        for captures in media_regex().captures_iter(contents) {
            let old_path = &captures[1];
            let new_path = archive_asset_reference(
                conn,
                old_path,
                temp_dir,
                store_path,
                "media",
                archived_assets,
            )?;
            if old_path != new_path {
                rewritten =
                    rewritten.replace(&captures[0], &format!(r#""local_path": "{new_path}""#));
            }
        }
    }
    Ok(rewritten)
}

/// Archives the asset at `old_path` (relative to `base_dir`) into the raw store
/// and returns its new store-relative path. Already-archived paths (starting
/// with `"raw/"`) are returned unchanged. Results are cached in `archived_assets`
/// by `"<kind>:<old_path>"` key to deduplicate work across TOML files.
fn archive_asset_reference(
    conn: &rusqlite::Connection,
    old_path: &str,
    base_dir: &Path,
    store_path: &Path,
    kind: &str,
    archived_assets: &mut HashMap<String, String>,
) -> Result<String> {
    if old_path.starts_with("raw/") {
        return Ok(old_path.to_string());
    }

    let key = format!("{kind}:{old_path}");
    if let Some(existing) = archived_assets.get(&key) {
        return Ok(existing.clone());
    }

    let absolute_path = base_dir.join(old_path);
    if !absolute_path.exists() {
        bail!(
            "Referenced tweet asset not found: {}",
            absolute_path.display()
        );
    }

    let mime = absolute_path
        .extension()
        .and_then(|ext| ext.to_str())
        .and_then(|ext| match ext.to_ascii_lowercase().as_str() {
            "jpg" | "jpeg" => Some("image/jpeg"),
            "png" => Some("image/png"),
            "webp" => Some("image/webp"),
            "gif" => Some("image/gif"),
            "avif" => Some("image/avif"),
            _ => None,
        });
    let relative_path = PathBuf::from(
        crate::ingest::ingest_file(conn, store_path, &absolute_path, mime)?.raw_relpath,
    );
    let relative_path = relative_path.to_string_lossy().replace('\\', "/");
    archived_assets.insert(key, relative_path.clone());

    Ok(relative_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{Mutex, MutexGuard},
        time::{SystemTime, UNIX_EPOCH},
    };

    fn env_lock() -> MutexGuard<'static, ()> {
        static LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
        LOCK.lock().unwrap()
    }

    fn unique_path(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        env::temp_dir().join(format!("{prefix}-{nanos}-{}", std::process::id()))
    }

    fn set_test_env(key: &str, value: impl AsRef<std::ffi::OsStr>) {
        unsafe {
            env::set_var(key, value);
        }
    }

    fn remove_test_env(key: &str) {
        unsafe {
            env::remove_var(key);
        }
    }

    #[test]
    fn test_build_scraper_args_for_single_tweet() {
        let args = build_scraper_args(
            "1234567890",
            false,
            Path::new("/tmp/raw_tweets"),
            Path::new("/tmp/temp/tweets"),
            Path::new("/tmp/twitter-creds.txt"),
        );

        assert!(args.contains(&"--tweet-ids".to_string()));
        assert!(args.contains(&"1234567890".to_string()));
        assert!(args.contains(&"--output-dir".to_string()));
        assert!(args.contains(&"--download-media".to_string()));
        assert!(args.contains(&"--credentials-file".to_string()));
        assert!(args.contains(&"--no-recursive".to_string()));
        assert!(!args.contains(&"--recursive-replied-to-tweets".to_string()));
        assert!(!args.contains(&"--recursive-replied-to-tweets-quotes-retweets".to_string()));
        assert!(!args.contains(&"--download-replied-to-tweets-media".to_string()));
    }

    #[test]
    fn test_build_scraper_args_for_thread() {
        let args = build_scraper_args(
            "1234567890",
            true,
            Path::new("/tmp/raw_tweets"),
            Path::new("/tmp/temp/tweets"),
            Path::new("/tmp/twitter-creds.txt"),
        );

        assert!(args.contains(&"--recursive-replied-to-tweets".to_string()));
        assert!(args.contains(&"--recursive-replied-to-tweets-quotes-retweets".to_string()));
        assert!(args.contains(&"--download-replied-to-tweets-media".to_string()));
        assert!(!args.contains(&"--no-recursive".to_string()));
    }

    #[test]
    fn test_cleanup_summary_removes_summary_only() {
        let output_dir = unique_path("archivr-tweet-summary");
        fs::create_dir_all(&output_dir).unwrap();
        fs::write(output_dir.join("scraping_summary.json"), "summary").unwrap();
        fs::write(output_dir.join("tweet-1.json"), "tweet").unwrap();

        cleanup_summary(&output_dir).unwrap();

        assert!(!output_dir.join("scraping_summary.json").exists());
        assert!(output_dir.join("tweet-1.json").exists());

        let _ = fs::remove_dir_all(output_dir);
    }

    #[test]
    fn test_rewrite_json_asset_paths_rearchives_assets() {
        let store_path = unique_path("archivr-tweet-store");
        let output_dir = store_path.join("raw_tweets");
        let temp_dir = crate::spool::spool_path(&store_path)
            .join("ts")
            .join("tweets");
        fs::create_dir_all(&output_dir).unwrap();
        fs::create_dir_all(temp_dir.join("media").join("avatars")).unwrap();
        fs::create_dir_all(temp_dir.join("media").join("123")).unwrap();

        fs::write(
            temp_dir.join("media").join("avatars").join("avatar.jpg"),
            b"avatar",
        )
        .unwrap();
        fs::write(
            temp_dir.join("media").join("123").join("media_1.jpg"),
            b"media",
        )
        .unwrap();

        let contents = r#"{
  "entities": { "media": [{ "local_path": "media/123/media_1.jpg" }] },
  "author": { "avatar_local_path": "../temp/ts/tweets/media/avatars/avatar.jpg" }
}"#;

        let rewritten = rewrite_json_asset_paths(
            &crate::database::test_connection(),
            contents,
            &output_dir,
            &temp_dir,
            &store_path,
            &mut HashMap::new(),
        )
        .unwrap();

        assert!(rewritten.contains(r#""avatar_local_path": "raw/"#));
        assert!(rewritten.contains(r#""local_path": "raw/"#));
        assert!(
            !temp_dir
                .join("media")
                .join("avatars")
                .join("avatar.jpg")
                .exists()
        );
        assert!(
            !temp_dir
                .join("media")
                .join("123")
                .join("media_1.jpg")
                .exists()
        );

        let _ = fs::remove_dir_all(store_path);
    }

    #[test]
    fn test_resolve_from_cwd_keeps_absolute_paths() {
        let path = absolutize_path_from_cwd(PathBuf::from("/tmp/creds.txt"), Path::new("/work"));
        assert_eq!(path, PathBuf::from("/tmp/creds.txt"));
    }

    #[test]
    fn test_resolve_from_cwd_expands_relative_paths() {
        let path = absolutize_path_from_cwd(PathBuf::from("creds.txt"), Path::new("/work"));
        assert_eq!(path, PathBuf::from("/work/creds.txt"));
    }

    #[test]
    fn test_tweet_id_from_path_accepts_status_urls_and_legacy_inputs() {
        let id = "2107253221244715130";
        let cases = [
            "https://x.com/eriknewsha/status/2107253221244715130",
            "https://www.x.com/eriknewsha/status/2107253221244715130?utm_source=test",
            "http://mobile.twitter.com/i/web/status/2107253221244715130/media/1#fragment",
            "https://x.com/eriknewsha/status/2107253221244715130?s=46",
            "https://x.com/eriknewsha/status/2107253221244715130#m",
            "https://x.com/i/status/2107253221244715130",
            "https://twitter.com/eriknewsha/status/2107253221244715130/photo/1?s=20",
            "tweet:2107253221244715130",
            "x:tweet:2107253221244715130",
            "x:thread:2107253221244715130",
            "x:trace:2107253221244715130",
            "x:tweet:2107253221244715130:trace",
            "x:thread:2107253221244715130:trace",
            "2107253221244715130",
        ];

        for path in cases {
            assert_eq!(tweet_id_from_path(path).as_deref(), Some(id), "{path}");
        }
    }

    #[test]
    fn test_tweet_id_from_path_rejects_non_status_and_foreign_urls() {
        let cases = [
            "https://x.com/eriknewsha/likes/2107253221244715130",
            "https://x.com/eriknewsha/status/not-a-number",
            "https://x.com/eriknewsha?q=/status/2107253221244715130",
            "https://x.com//status/2107253221244715130",
            "https://example.com/eriknewsha/status/2107253221244715130",
            "https://example.com:2107253221244715130",
        ];

        for path in cases {
            assert_eq!(tweet_id_from_path(path), None, "{path}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_archive_reuses_readable_tweet_and_recaptures_missing_cached_json() {
        let _guard = env_lock();
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::archive::initialize_archive(
            temp.path(),
            &temp.path().join("store"),
            "tweet",
            false,
        )
        .unwrap();
        let conn = crate::database::open_or_initialize(&paths.archive_path).unwrap();
        let blob = crate::ingest::ingest_bytes(
            &conn,
            &paths.store_path,
            br#"{"id":"123"}"#,
            Some("json"),
            Some("application/json"),
        )
        .unwrap();
        let user = crate::database::ensure_default_user(&conn).unwrap();
        let run = crate::database::create_archive_run(&conn, user, 1).unwrap();
        let si = crate::database::upsert_source_identity(
            &conn,
            "x",
            "tweet",
            Some("123"),
            None,
            "tweet:123",
        )
        .unwrap();
        let entry = crate::database::create_archived_entry(
            &conn,
            &crate::database::NewEntry {
                source_identity_id: si,
                archive_run_id: run.id,
                parent_entry_id: None,
                root_entry_id: None,
                created_by_user_id: user,
                owned_by_user_id: user,
                source_kind: "x".into(),
                entity_kind: "tweet".into(),
                title: None,
                visibility: "private".into(),
                representation_kind: "tweet_json".into(),
                source_metadata_json: r#"{"tweet_id":"123"}"#.into(),
                display_metadata_json: None,
            },
        )
        .unwrap();
        crate::database::add_entry_artifact(
            &conn,
            &crate::database::NewArtifact {
                entry_id: entry.id,
                artifact_role: "raw_tweet_json".into(),
                storage_area: "raw".into(),
                relpath: blob.raw_relpath.clone(),
                blob_id: Some(blob.blob_id),
                logical_path: Some("tweet-123.json".into()),
                metadata_json: None,
            },
        )
        .unwrap();
        let relpaths = archive(
            &conn,
            &crate::blob_reader::LocalBlobReader::new(&paths.store_path),
            "https://x.com/author/status/123",
            false,
            &paths.store_path,
            "ts",
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(relpaths, vec![blob.raw_relpath.clone()]);
        assert!(!paths.store_path.join("raw_tweets").exists());

        fs::remove_file(paths.store_path.join(&blob.raw_relpath)).unwrap();
        let script = temp.path().join("fresh-tweet.sh");
        fs::write(
            &script,
            r#"#!/bin/sh
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--output-dir" ]; then out="$2"; shift; fi
  shift
done
printf '{"id":"123","full_text":"fresh capture"}' > "$out/tweet-123.json"
"#,
        )
        .unwrap();
        set_test_env("ARCHIVR_TWEET_PYTHON", "/bin/sh");
        set_test_env("ARCHIVR_TWEET_SCRAPER", &script);
        let cookies = HashMap::from([
            ("ct0".into(), "test".into()),
            ("auth_token".into(), "test".into()),
        ]);
        let fresh = archive(
            &conn,
            &crate::blob_reader::LocalBlobReader::new(&paths.store_path),
            "tweet:123",
            false,
            &paths.store_path,
            "fresh",
            &cookies,
        )
        .unwrap();
        let contents = fs::read_to_string(paths.store_path.join(&fresh[0])).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&contents).unwrap()["full_text"],
            "fresh capture"
        );
        remove_test_env("ARCHIVR_TWEET_PYTHON");
        remove_test_env("ARCHIVR_TWEET_SCRAPER");
    }

    #[test]
    fn test_archive_flattens_tweets_and_rewrites_assets_with_stub_scraper() {
        let _guard = env_lock();
        let store_path = unique_path("archivr-tweet-integration");
        fs::create_dir_all(&store_path).unwrap();
        let conn = crate::database::test_connection();
        fs::create_dir_all(crate::spool::spool_path(&store_path)).unwrap();

        let credentials = store_path.join("creds.txt");
        fs::write(&credentials, "ct0=test;auth_token=test").unwrap();

        let script = store_path.join("stub_scraper.sh");
        fs::write(
            &script,
            r#"#!/bin/sh
set -eu

tweet_id=""
output_dir=""
media_dir=""

while [ "$#" -gt 0 ]; do
  case "$1" in
    --tweet-ids)
      tweet_id="$2"
      shift 2
      ;;
    --output-dir)
      output_dir="$2"
      shift 2
      ;;
    --media-dir)
      media_dir="$2"
      shift 2
      ;;
    *)
      shift
      ;;
  esac
done

mkdir -p "$output_dir" "$media_dir/avatars" "$media_dir/$tweet_id"
printf 'avatar' > "$media_dir/avatars/author.jpg"
printf 'media' > "$media_dir/$tweet_id/media_1.jpg"
printf '{"summary":true}\n' > "$output_dir/scraping_summary.json"
cat > "$output_dir/tweet-$tweet_id.json" <<EOF
{
  "id": "$tweet_id",
  "entities": { "media": [{ "local_path": "media/$tweet_id/media_1.jpg" }] },
  "author": { "avatar_local_path": "$media_dir/avatars/author.jpg" }
}
EOF
"#,
        )
        .unwrap();
        Command::new("chmod")
            .arg("+x")
            .arg(&script)
            .status()
            .unwrap();

        set_test_env("ARCHIVR_TWITTER_CREDENTIALS_FILE", &credentials);
        set_test_env("ARCHIVR_TWEET_SCRAPER", &script);
        set_test_env("ARCHIVR_TWEET_PYTHON", "/bin/sh");

        let relpaths = archive(
            &conn,
            &crate::blob_reader::LocalBlobReader::new(&store_path),
            "tweet:123",
            false,
            &store_path,
            "ts",
            &HashMap::new(),
        )
        .unwrap();
        let tweet_file = store_path.join(&relpaths[0]);
        let contents = fs::read_to_string(&tweet_file).unwrap();

        assert!(!relpaths.is_empty());
        assert!(tweet_file.exists());
        assert!(!store_path.join("raw_tweets").exists());
        assert!(!store_path.join("structured").exists());
        assert!(!crate::spool::spool_path(&store_path).join("ts").exists());
        assert!(contents.contains(r#""avatar_local_path": "raw/"#));
        assert!(contents.contains(r#""local_path": "raw/"#));
        assert!(
            !store_path
                .join("temp")
                .join("ts")
                .join("tweet_stage")
                .exists()
        );

        remove_test_env("ARCHIVR_TWITTER_CREDENTIALS_FILE");
        remove_test_env("ARCHIVR_TWEET_SCRAPER");
        remove_test_env("ARCHIVR_TWEET_PYTHON");
        let _ = fs::remove_dir_all(store_path);
    }

    #[cfg(unix)]
    #[test]
    fn test_archive_trace_worker_ingests_only_included_nodes() {
        let _guard = env_lock();
        let store_path = unique_path("archivr-tweet-trace-worker");
        fs::create_dir_all(&store_path).unwrap();
        let conn = crate::database::test_connection();
        fs::create_dir_all(crate::spool::spool_path(&store_path)).unwrap();

        let credentials = store_path.join("creds.txt");
        fs::write(&credentials, "ct0=test;auth_token=test").unwrap();

        let script = store_path.join("stub_trace_worker.sh");
        fs::write(
            &script,
            r#"#!/bin/sh
set -eu
out=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --output-dir) out="$2"; shift 2 ;;
    *) shift ;;
  esac
done
mkdir -p "$out"
while IFS= read -r line; do
  op=$(printf '%s\n' "$line" | sed -n 's/.*"op":"\([^"]*\)".*/\1/p')
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  if [ "$op" = "node" ]; then
    case "$id" in
      10)
        printf '{"id":"10","author":{"id":"a1"},"in_reply_to_status_id":"900","quoted_status_id":"20"}' > "$out/tweet-10.json"
        printf '{"node":{"id":"10","author_id":"a1","reply_to":"900","quoted_id":"20","retweeted_id":null}}\n'
        ;;
      900)
        printf '{"id":"900","author":{"id":"other"}}' > "$out/tweet-900.json"
        printf '{"node":{"id":"900","author_id":"other","reply_to":null,"quoted_id":null,"retweeted_id":null}}\n'
        ;;
      30)
        # Wrong-author downward reply: worker writes its JSON, Rust must NOT ingest it.
        printf '{"id":"30","author":{"id":"other"}}' > "$out/tweet-30.json"
        printf '{"node":{"id":"30","author_id":"other","reply_to":null,"quoted_id":null,"retweeted_id":null}}\n'
        ;;
      20)
        printf '{"id":"20","author":{"id":"a2"},"in_reply_to_status_id":null,"quoted_status_id":null}' > "$out/tweet-20.json"
        printf '{"node":{"id":"20","author_id":"a2","reply_to":null,"quoted_id":null,"retweeted_id":null}}\n'
        ;;
      *)
        printf '{"missing":true}\n'
        ;;
    esac
  elif [ "$op" = "replies" ]; then
    if [ "$id" = "10" ]; then
      printf '{"ids":["30"]}\n'
    else
      printf '{"ids":[]}\n'
    fi
  fi
done
"#,
        )
        .unwrap();
        Command::new("chmod")
            .arg("+x")
            .arg(&script)
            .status()
            .unwrap();

        set_test_env("ARCHIVR_TWITTER_CREDENTIALS_FILE", &credentials);
        set_test_env("ARCHIVR_TWEET_SCRAPER", &script);
        set_test_env("ARCHIVR_TWEET_PYTHON", "/bin/sh");

        let out = archive_mode(
            &conn,
            &crate::blob_reader::LocalBlobReader::new(&store_path),
            "x:trace:10",
            TweetMode::Trace,
            &store_path,
            "trace-ts",
            &HashMap::new(),
        )
        .unwrap();

        let summary = out.trace.expect("trace summary present");
        assert_eq!(summary.posts, 3);
        assert_eq!(summary.authors, 3);
        assert!(!summary.truncated);
        assert!(summary.missing.is_empty());
        assert_eq!(out.relpaths.len(), 3);

        let all_contents: Vec<String> = out
            .relpaths
            .iter()
            .map(|r| fs::read_to_string(store_path.join(r)).unwrap())
            .collect();
        assert!(all_contents.iter().any(|c| c.contains(r#""id":"10""#)));
        assert!(all_contents.iter().any(|c| c.contains(r#""id":"20""#)));
        assert!(all_contents.iter().any(|c| c.contains(r#""id":"900""#)));
        assert!(!all_contents.iter().any(|c| c.contains(r#""id":"30""#)));

        remove_test_env("ARCHIVR_TWITTER_CREDENTIALS_FILE");
        remove_test_env("ARCHIVR_TWEET_SCRAPER");
        remove_test_env("ARCHIVR_TWEET_PYTHON");
        let _ = fs::remove_dir_all(store_path);
    }
}
