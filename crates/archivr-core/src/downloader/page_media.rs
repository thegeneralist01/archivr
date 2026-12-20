//! Restores video/audio sources that SingleFile omits, using bounded local blobs.

use anyhow::{Context, Result, bail};
use lol_html::{RewriteStrSettings, element, rewrite_str};
use reqwest::Url;
use std::{collections::HashMap, fs, path::Path, time::Duration};

use super::{http, singlefile::html_attr_decode};
use crate::net_guard::{BrowserGuard, Fetched, ResourceAuthorizer};

const PAGE_MEDIA_MAX_BYTES: u64 = 512 * 1024 * 1024;
const PAGE_MEDIA_MAX_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const PAGE_MEDIA_TIMEOUT: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone)]
pub struct ArchivedMedia {
    pub sha256: String,
    /// Extension including the leading dot.
    pub ext: String,
    pub byte_size: i64,
    pub raw_relpath: String,
    pub mime_type: Option<String>,
}

/// Archives annotated media and rewrites its sources in place. Individual failures
/// retain the live absolute URL; a read, parse or write failure is returned to the caller.
pub fn archive_page_media(
    conn: &rusqlite::Connection,
    html_path: &Path,
    store_path: &Path,
    archive_id: &str,
    timestamp: &str,
    cookies: &HashMap<String, String>,
    guard: Option<BrowserGuard<'_>>,
) -> Result<Vec<ArchivedMedia>> {
    let mut media = Vec::<ArchivedMedia>::new();
    let mut sources = HashMap::<String, String>::new();
    let mut total_bytes = 0;
    rewrite_page_media(html_path, |original| {
        if let Some(target) = sources.get(original) {
            return target.clone();
        }
        // Each download has its own staging directory, so even a URL
        // ending in .html cannot overwrite the page being rewritten.
        let media_timestamp = format!("{timestamp}-media-{}", sources.len());
        let target = match archive_one(
            conn,
            original,
            store_path,
            &media_timestamp,
            cookies,
            PAGE_MEDIA_MAX_TOTAL_BYTES - total_bytes,
            guard,
        ) {
            Ok(archived) => {
                total_bytes += archived.byte_size as u64;
                let target = format!("/api/archives/{archive_id}/blobs/{}", archived.sha256);
                if !media.iter().any(|m| m.sha256 == archived.sha256) {
                    media.push(archived);
                }
                target
            }
            Err(e) => {
                eprintln!("warn: failed to archive page media {original}: {e:#}; keeping live URL");
                original.to_string()
            }
        };
        sources.insert(original.to_string(), target.clone());
        target
    })?;
    Ok(media)
}

/// CLI captures have no archive ID for blob URLs; retain playable live sources.
pub(crate) fn restore_live_page_media(html_path: &Path) -> Result<()> {
    rewrite_page_media(html_path, str::to_string)
}

fn rewrite_page_media(html_path: &Path, mut source: impl FnMut(&str) -> String) -> Result<()> {
    let html = fs::read_to_string(html_path)
        .with_context(|| format!("failed to read {}", html_path.display()))?;
    if !html.contains("data-archivr-media-src") && !html.contains("data-archivr-no-poster") {
        return Ok(());
    }
    let rewritten = rewrite_str(
        &html,
        RewriteStrSettings::new()
            .append_element_content_handler(element!("[data-archivr-media-src]", |el| {
                let original = html_attr_decode(
                    &el.get_attribute("data-archivr-media-src")
                        .unwrap_or_default(),
                );
                let target = source(original.trim());
                // lol_html escapes quotes but not ampersands.
                el.set_attribute("src", &target.replace('&', "&amp;"))?;
                if el.get_attribute("data-archivr-no-poster").is_some() {
                    el.remove_attribute("poster");
                }
                el.remove_attribute("data-archivr-media-src");
                Ok(())
            }))
            // Selectors match the input DOM, including the annotation removed
            // above. Leave source elements and their other attributes intact.
            .append_element_content_handler(element!(
                "[data-archivr-media-src] source[src]",
                |el| {
                    el.remove_attribute("src");
                    Ok(())
                }
            ))
            // Keep SingleFile's snapshot poster when no playable source was
            // restored, but never leave the capture-only marker in the archive.
            .append_element_content_handler(element!("[data-archivr-no-poster]", |el| {
                el.remove_attribute("data-archivr-no-poster");
                Ok(())
            })),
    )
    .context("failed to rewrite page media")?;
    fs::write(html_path, rewritten.as_bytes())
        .with_context(|| format!("failed to write {}", html_path.display()))?;
    Ok(())
}

fn archive_one(
    conn: &rusqlite::Connection,
    url: &str,
    store_path: &Path,
    timestamp: &str,
    cookies: &HashMap<String, String>,
    remaining_bytes: u64,
    guard: Option<BrowserGuard<'_>>,
) -> Result<ArchivedMedia> {
    let parsed = Url::parse(url).context("invalid media URL")?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("media URL is not HTTP(S)");
    }
    if remaining_bytes == 0 {
        bail!("page media exceeds the 2 GiB page limit");
    }
    let max_bytes = PAGE_MEDIA_MAX_BYTES.min(remaining_bytes);
    // download_capped returns a hash, extension and title, not Content-Type.
    // The lightweight probe supplies the MIME for extensionless media endpoints.
    // A failed probe must not prevent a successful GET.
    let probe = if let Some(guard) = guard {
        let auth = ResourceAuthorizer {
            origin: guard.allowed_origin,
            cookies,
        };
        match http::probe_page_guarded(&parsed, &auth, guard.egress) {
            Ok(Fetched::Done(probe)) => Some(probe),
            Ok(Fetched::RedirectBlocked { target, reason, .. }) => {
                bail!("media redirect to {target} blocked ({})", reason.as_str());
            }
            Err(error) if crate::net_guard::is_egress_blocked(&error) => return Err(error),
            Err(_) => None,
        }
    } else {
        http::probe_page(url, cookies).ok()
    }
    .filter(|probe| (200..300).contains(&probe.status));
    let mime_type = probe
        .as_ref()
        .map(|p| {
            p.content_type
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|mime| !mime.is_empty());
    let path_ext = Path::new(parsed.path())
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| !ext.is_empty() && ext.chars().all(|c| c.is_ascii_alphanumeric()))
        .map(|ext| format!(".{}", ext.to_ascii_lowercase()));
    let temp_dir = crate::spool::spool_path(store_path).join(timestamp);
    let result = (|| {
        let (_, downloaded_ext, _) = if let Some(guard) = guard {
            let auth = ResourceAuthorizer {
                origin: guard.allowed_origin,
                cookies,
            };
            match http::download_capped_guarded(
                &parsed,
                store_path,
                timestamp,
                &auth,
                guard.egress,
                Some(max_bytes),
                PAGE_MEDIA_TIMEOUT,
            )? {
                Fetched::Done(downloaded) => downloaded,
                Fetched::RedirectBlocked { target, reason, .. } => {
                    bail!("media redirect to {target} blocked ({})", reason.as_str());
                }
            }
        } else {
            http::download_capped(
                url,
                store_path,
                timestamp,
                cookies,
                Some(max_bytes),
                PAGE_MEDIA_TIMEOUT,
            )?
        };
        let ext = path_ext
            .or_else(|| {
                mime_type
                    .as_deref()
                    .and_then(ext_for_mime)
                    .map(str::to_string)
            })
            // A successful GET may have supplied a media type even if its
            // metadata probe failed. Reuse that inferred extension when known.
            .or_else(|| mime_for_ext(&downloaded_ext).map(|_| downloaded_ext.clone()))
            .unwrap_or_else(|| ".bin".to_string());
        let temp_file = temp_dir.join(format!("{timestamp}{downloaded_ext}"));
        let mime = mime_type.or_else(|| mime_for_ext(&ext).map(str::to_string));
        let renamed = temp_dir.join(format!("ingest{ext}"));
        fs::rename(&temp_file, &renamed)?;
        let blob = crate::ingest::ingest_file(conn, store_path, &renamed, mime.as_deref())?;
        Ok(ArchivedMedia {
            sha256: blob.sha256,
            mime_type: blob.mime,
            ext,
            byte_size: blob.byte_size,
            raw_relpath: blob.raw_relpath,
        })
    })();
    let _ = fs::remove_dir_all(&temp_dir);
    result
}

fn ext_for_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "video/mp4" => Some(".mp4"),
        "video/webm" => Some(".webm"),
        "audio/mpeg" => Some(".mp3"),
        "audio/ogg" => Some(".ogg"),
        "audio/mp4" => Some(".m4a"),
        "video/quicktime" => Some(".mov"),
        _ => None,
    }
}

fn mime_for_ext(ext: &str) -> Option<&'static str> {
    match ext {
        ".mp4" => Some("video/mp4"),
        ".webm" => Some("video/webm"),
        ".mp3" => Some("audio/mpeg"),
        ".ogg" => Some("audio/ogg"),
        ".m4a" => Some("audio/mp4"),
        ".mov" => Some("video/quicktime"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };

    fn serve(responses: Vec<String>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                requests.push(line.trim().to_string());
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                stream.write_all(response.as_bytes()).unwrap();
            }
            requests
        });
        (format!("http://{addr}"), handle)
    }

    fn head(mime: &str, len: u64) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
        )
    }

    #[test]
    fn page_media_archives_sources_and_deduplicates_repeated_urls() {
        let body = "media bytes";
        let (origin, server) = serve(vec![
            head("audio/mp4", body.len() as u64),
            format!("{}{body}", head("audio/mp4", body.len() as u64)),
        ]);
        let tmp = tempfile::tempdir().unwrap();
        let html_path = tmp.path().join("page.html");
        let url = format!("{origin}/stream?x=1&amp;y=2");
        fs::write(&html_path, format!("<audio data-archivr-media-src=\"{url}\"><source src=\"old.mp3\" type=\"audio/mpeg\"></audio><video data-archivr-media-src=\"{url}\" data-archivr-no-poster poster=\"generated-frame.jpg\"></video><audio><source src=\"untouched.mp3\"></audio>")).unwrap();
        let media = archive_page_media(
            &crate::database::test_connection(),
            &html_path,
            tmp.path(),
            "archive",
            "ts",
            &HashMap::new(),
            None,
        )
        .unwrap();
        assert_eq!(media.len(), 1);
        assert_eq!(media[0].ext, ".m4a");
        assert_eq!(media[0].mime_type.as_deref(), Some("audio/mp4"));
        assert_eq!(media[0].byte_size, body.len() as i64);
        assert_eq!(media[0].sha256, crate::hash::hash_bytes(body.as_bytes()));
        assert_eq!(
            fs::read(tmp.path().join(&media[0].raw_relpath)).unwrap(),
            body.as_bytes()
        );
        let html = fs::read_to_string(&html_path).unwrap();
        assert_eq!(
            html.matches(&format!(
                "src=\"/api/archives/archive/blobs/{}\"",
                media[0].sha256
            ))
            .count(),
            2
        );
        assert!(!html.contains("data-archivr-media-src"));
        assert!(!html.contains("old.mp3"));
        assert!(!html.contains("poster="));
        assert!(!html.contains("data-archivr-no-poster"));
        assert!(html.contains("type=\"audio/mpeg\""));
        assert!(html.contains("src=\"untouched.mp3\""));
        assert!(!tmp.path().join("temp/ts-media-0").exists());
        let requests = server.join().unwrap();
        assert_eq!(
            requests,
            [
                "HEAD /stream?x=1&y=2 HTTP/1.1",
                "GET /stream?x=1&y=2 HTTP/1.1"
            ]
        );
    }

    #[test]
    fn guarded_page_media_blocks_private_seed_and_rescopes_redirect_cookies() {
        use crate::net_guard::redirect::tests::{fixture, ok, redirect_to, test_policy};
        let destination = fixture(|_| ok("video/mp4", "media"));
        let target = format!("http://outside.test:{}/movie.mp4", destination.addr.port());
        let target_copy = target.clone();
        let source = fixture(move |_| redirect_to(&target_copy));
        let source_url = format!("http://seed.test:{}/movie.mp4", source.addr.port());
        let origin = format!("http://seed.test:{}", source.addr.port());
        let cookies = HashMap::from([("session".into(), "seed-secret".into())]);
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("page.html");
        fs::write(
            &path,
            format!("<video data-archivr-media-src=\"{source_url}\"></video>"),
        )
        .unwrap();
        let policy = test_policy("outside.test");
        let media = archive_page_media(
            &crate::database::test_connection(),
            &path,
            tmp.path(),
            "archive",
            "guarded",
            &cookies,
            Some(BrowserGuard {
                allowed_origin: &origin,
                egress: &policy,
            }),
        )
        .unwrap();
        assert_eq!(media[0].byte_size, 5);
        assert!(
            source
                .seen
                .lock()
                .unwrap()
                .iter()
                .all(|(_, headers)| headers.iter().any(|h| h.contains("seed-secret")))
        );
        let seen = destination.seen.lock().unwrap();
        assert!(seen.iter().any(|(line, _)| line.starts_with("GET ")));
        assert!(seen.iter().all(|(_, headers)| {
            !headers
                .iter()
                .any(|h| h.to_ascii_lowercase().starts_with("cookie:"))
        }));
        drop(seen);

        let private = fixture(|_| ok("video/mp4", "secret"));
        let url = format!("http://{}/movie.mp4", private.addr);
        let policy = crate::net_guard::EgressPolicy::new(&Url::parse(&url).unwrap(), "").unwrap();
        fs::write(
            &path,
            format!("<video data-archivr-media-src=\"{url}\"></video>"),
        )
        .unwrap();
        let media = archive_page_media(
            &crate::database::test_connection(),
            &path,
            tmp.path(),
            "archive",
            "private",
            &cookies,
            Some(BrowserGuard {
                allowed_origin: &origin,
                egress: &policy,
            }),
        )
        .unwrap();
        assert!(media.is_empty());
        assert!(private.seen.lock().unwrap().is_empty());
        assert!(
            fs::read_to_string(path)
                .unwrap()
                .contains(&format!("src=\"{url}\""))
        );
    }

    #[test]
    fn page_media_download_failure_keeps_absolute_url() {
        let (origin, server) = serve(vec![
            head("video/mp4", 3),
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
        ]);
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("page.html");
        let url = format!("{origin}/movie.mp4?a=1&amp;b=2");
        fs::write(
            &path,
            format!("<video data-archivr-media-src=\"{url}\" data-archivr-no-poster poster=\"generated-frame.jpg\"><source src=\"old\"></video>"),
        )
        .unwrap();
        let media = archive_page_media(
            &crate::database::test_connection(),
            &path,
            tmp.path(),
            "archive",
            "ts",
            &HashMap::new(),
            None,
        )
        .unwrap();
        assert!(media.is_empty());
        let html = fs::read_to_string(path).unwrap();
        assert!(html.contains(&format!("src=\"{url}\"")));
        assert!(!html.contains("data-archivr-media-src"));
        assert!(!html.contains("src=\"old\""));
        assert!(!html.contains("poster="));
        assert!(!html.contains("data-archivr-no-poster"));
        server.join().unwrap();
    }

    #[test]
    fn page_media_enforces_file_and_remaining_page_limits() {
        for limit in [PAGE_MEDIA_MAX_BYTES, 8] {
            let (origin, server) = serve(vec![
                "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nConnection: close\r\n\r\n"
                    .to_string(),
                head("video/mp4", limit + 1),
            ]);
            let tmp = tempfile::tempdir().unwrap();
            let err = archive_one(
                &crate::database::test_connection(),
                &format!("{origin}/movie.mp4"),
                tmp.path(),
                "ts",
                &HashMap::new(),
                limit,
                None,
            )
            .unwrap_err();
            assert!(err.to_string().contains("exceeds"));
            assert!(!tmp.path().join("raw").exists());
            server.join().unwrap();
        }
    }

    #[test]
    fn page_media_streaming_limit_cleans_up_partial_downloads() {
        let headers = "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
        let (origin, server) = serve(vec![
            headers.to_string(),
            format!("{headers}c\r\nabcdefghijkl\r\n0\r\n\r\n"),
        ]);
        let tmp = tempfile::tempdir().unwrap();
        let err = archive_one(
            &crate::database::test_connection(),
            &format!("{origin}/movie.mp4"),
            tmp.path(),
            "ts",
            &HashMap::new(),
            8,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("exceeds"));
        assert!(!tmp.path().join("temp/ts").exists());
        assert!(!tmp.path().join("raw").exists());
        server.join().unwrap();
    }

    #[test]
    fn page_media_without_archive_id_restores_live_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("page.html");
        fs::write(&path, "<video data-archivr-media-src='https://example.com/movie.mp4?a=1&amp;b=2'><source src='old.mp4'></video>").unwrap();
        restore_live_page_media(&path).unwrap();
        let html = fs::read_to_string(path).unwrap();
        assert!(html.contains("src=\"https://example.com/movie.mp4?a=1&amp;b=2\""));
        assert!(!html.contains("old.mp4"));
        assert!(!html.contains("data-archivr-media-src"));
    }

    #[test]
    fn page_media_without_restored_src_keeps_generated_poster() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("page.html");
        fs::write(
            &path,
            "<video data-archivr-no-poster poster=\"generated-frame.jpg\"></video>",
        )
        .unwrap();
        let media = archive_page_media(
            &crate::database::test_connection(),
            &path,
            tmp.path(),
            "archive",
            "ts",
            &HashMap::new(),
            None,
        )
        .unwrap();
        assert!(media.is_empty());
        let html = fs::read_to_string(path).unwrap();
        assert!(html.contains("poster=\"generated-frame.jpg\""));
        assert!(!html.contains("src="));
        assert!(!html.contains("data-archivr-no-poster"));
    }

    #[test]
    fn page_media_restored_src_keeps_authored_poster() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("page.html");
        fs::write(&path, "<video data-archivr-media-src=\"https://example.com/movie.mp4\" poster=\"authored-poster.jpg\"></video>").unwrap();
        restore_live_page_media(&path).unwrap();
        let html = fs::read_to_string(path).unwrap();
        assert!(html.contains("src=\"https://example.com/movie.mp4\""));
        assert!(html.contains("poster=\"authored-poster.jpg\""));
        assert!(!html.contains("data-archivr-no-poster"));
    }

    #[test]
    fn page_media_unannotated_html_is_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("page.html");
        let html = "<video src='original.mp4'><source src='other.mp4'></video>";
        fs::write(&path, html).unwrap();
        let media = archive_page_media(
            &crate::database::test_connection(),
            &path,
            tmp.path(),
            "archive",
            "ts",
            &HashMap::new(),
            None,
        )
        .unwrap();
        assert!(media.is_empty());
        assert_eq!(fs::read_to_string(path).unwrap(), html);
    }
}
