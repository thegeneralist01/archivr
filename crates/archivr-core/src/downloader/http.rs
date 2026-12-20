use anyhow::{Context, Result, bail};
use std::{collections::HashMap, io::Read, path::Path, time::Duration};

use crate::downloader::cookies::cookies_to_header;
use crate::hash::hash_file;
use crate::net_guard::{
    EgressPolicy, Fetched, HopAuthorizer, MAX_REDIRECTS, is_egress_blocked,
    redirect::{guarded_client, send_guarded},
};

/// User agent for archivr's plain HTTP fetches (probes, file downloads, robots.txt).
pub(crate) const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 archivr/0.1";

/// Whether a URL resolves to an HTML document or a downloadable file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlKind {
    Html,
    File,
}

/// A GET used to classify a file can also supply its body to the downloader.
/// Keeping that response matters for URLs that allow only one GET.
pub(crate) struct UrlProbe {
    pub kind: UrlKind,
    pub file_response: Option<reqwest::blocking::Response>,
}

/// Probes `url` with a HEAD request and inspects the `Content-Type` header.
/// Falls back to a GET request (body not read) if the server returns 405 or
/// omits the header on HEAD. Some sites provide a type only for GET.
///
/// Returns `Err` if the probe fails (network error, non-2xx/405 status).
/// Redirects (3xx) are followed automatically by reqwest; only the final
/// response status is checked.
pub fn probe_url_kind(url: &str, cookies: &HashMap<String, String>) -> Result<UrlKind> {
    Ok(probe_url(url, cookies)?.kind)
}

pub(crate) fn probe_url(url: &str, cookies: &HashMap<String, String>) -> Result<UrlProbe> {
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(10))
        .user_agent(USER_AGENT)
        .build()
        .context("failed to build HTTP client")?;

    let cookie_header = cookies_to_header(cookies);

    // Prefer HEAD: no body transfer.
    let head = {
        let mut req = client.head(url);
        if !cookie_header.is_empty() {
            req = req.header(reqwest::header::COOKIE, &cookie_header);
        }
        req.send()
            .with_context(|| format!("failed to probe {url}"))?
    };

    if head.status() != reqwest::StatusCode::METHOD_NOT_ALLOWED && !head.status().is_success() {
        bail!("HTTP {} probing {url}", head.status());
    }

    let head_content_type = head
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if head.status().is_success() && !head_content_type.trim().is_empty() {
        return Ok(UrlProbe {
            kind: if content_type_is_html(head_content_type) {
                UrlKind::Html
            } else {
                UrlKind::File
            },
            file_response: None,
        });
    }

    // HEAD without a Content-Type is ambiguous: LessWrong, for example,
    // returns no type for HEAD and text/html for GET. Inspect GET headers
    // before choosing the raw-file downloader.
    let get = {
        let mut req = client.get(url);
        if !cookie_header.is_empty() {
            req = req.header(reqwest::header::COOKIE, &cookie_header);
        }
        req.send()
            .with_context(|| format!("failed to probe {url}"))?
    };
    if !get.status().is_success() {
        bail!("HTTP {} probing {url}", get.status());
    }
    let get_content_type = get
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    Ok(if content_type_is_html(get_content_type) {
        UrlProbe {
            kind: UrlKind::Html,
            file_response: None,
        }
    } else {
        UrlProbe {
            kind: UrlKind::File,
            file_response: Some(get),
        }
    })
}

/// Status, final URL and type of a crawled URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PageProbe {
    pub status: u16,
    pub final_url: String,
    pub kind: UrlKind,
    pub content_type: String,
    pub content_length: Option<u64>,
}

/// Like [`probe_url`], but reports non-2xx statuses instead of failing and
/// never keeps a response body. Only network failures are `Err`.
pub(crate) fn probe_page(url: &str, cookies: &HashMap<String, String>) -> Result<PageProbe> {
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(10))
        .user_agent(USER_AGENT)
        .timeout(Duration::from_secs(30))
        .build()
        .context("failed to build HTTP client")?;
    let cookie_header = cookies_to_header(cookies);
    let send = |method: reqwest::Method| {
        let mut req = client.request(method, url);
        if !cookie_header.is_empty() {
            req = req.header(reqwest::header::COOKIE, &cookie_header);
        }
        req.send().with_context(|| format!("failed to probe {url}"))
    };

    if let Ok(head) = send(reqwest::Method::HEAD) {
        let probe = describe_probe(&head);
        if head.status().is_success() && !probe.content_type.is_empty() {
            return Ok(probe);
        }
    }
    // Dropping the GET response closes the connection without reading the body.
    let get = send(reqwest::Method::GET)?;
    Ok(describe_probe(&get))
}

fn describe_probe(response: &reqwest::blocking::Response) -> PageProbe {
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_string();
    PageProbe {
        status: response.status().as_u16(),
        final_url: response.url().to_string(),
        kind: if content_type_is_html(&content_type) {
            UrlKind::Html
        } else {
            UrlKind::File
        },
        content_length: response.content_length(),
        content_type,
    }
}

/// [`probe_page`] for crawls: redirects are followed hop by hop under the
/// crawl's [`HopAuthorizer`] (cookies re-resolved per hop) and every
/// destination passes `egress`. A refused hop is `Ok(RedirectBlocked)` and its
/// target is never requested; a start URL refused by `egress` is an `Err`
/// wrapping [`crate::net_guard::EgressBlocked`].
pub(crate) fn probe_page_guarded(
    url: &reqwest::Url,
    auth: &dyn HopAuthorizer,
    egress: &EgressPolicy,
) -> Result<Fetched<PageProbe>> {
    let timeout = Duration::from_secs(30);
    let started = std::time::Instant::now();
    let client = guarded_client(egress, Some(timeout))?;
    let send = |method| {
        let remaining = timeout
            .checked_sub(started.elapsed())
            .context("probe deadline exceeded")?;
        send_guarded(&client, method, url, auth, egress, MAX_REDIRECTS, remaining)
    };
    match send(reqwest::Method::HEAD) {
        Ok(Fetched::Done(head)) => {
            let probe = describe_probe(&head);
            if head.status().is_success() && !probe.content_type.is_empty() {
                return Ok(Fetched::Done(probe));
            }
        }
        // GET would meet the same redirect.
        Ok(Fetched::RedirectBlocked {
            from,
            target,
            reason,
        }) => {
            return Ok(Fetched::RedirectBlocked {
                from,
                target,
                reason,
            });
        }
        Err(e) if is_egress_blocked(&e) => return Err(e),
        Err(_) => {}
    }
    Ok(send(reqwest::Method::GET)?.map(|get| describe_probe(&get)))
}

/// [`download_capped`] for crawls, with the redirect and egress rules of
/// [`probe_page_guarded`].
pub(crate) fn download_capped_guarded(
    url: &reqwest::Url,
    store_path: &Path,
    timestamp: &str,
    auth: &dyn HopAuthorizer,
    egress: &EgressPolicy,
    max_bytes: Option<u64>,
    timeout: Duration,
) -> Result<Fetched<(String, String, Option<String>)>> {
    let client = guarded_client(egress, Some(timeout))?;
    match send_guarded(
        &client,
        reqwest::Method::GET,
        url,
        auth,
        egress,
        MAX_REDIRECTS,
        timeout,
    )? {
        Fetched::Done(response) => {
            download_response_capped(response, url.as_str(), store_path, timestamp, max_bytes)
                .map(Fetched::Done)
        }
        Fetched::RedirectBlocked {
            from,
            target,
            reason,
        } => Ok(Fetched::RedirectBlocked {
            from,
            target,
            reason,
        }),
    }
}

/// Downloads a crawled file with a total deadline and an optional size cap.
pub(crate) fn download_capped(
    url: &str,
    store_path: &Path,
    timestamp: &str,
    cookies: &HashMap<String, String>,
    max_bytes: Option<u64>,
    timeout: Duration,
) -> Result<(String, String, Option<String>)> {
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(10))
        .user_agent(USER_AGENT)
        .timeout(timeout)
        .build()
        .context("failed to build HTTP client")?;
    let cookie_header = cookies_to_header(cookies);
    let mut req = client.get(url);
    if !cookie_header.is_empty() {
        req = req.header(reqwest::header::COOKIE, &cookie_header);
    }
    let response = req
        .send()
        .with_context(|| format!("failed to fetch {url}"))?;
    download_response_capped(response, url, store_path, timestamp, max_bytes)
}

/// Returns `(sha256_hex, extension_with_leading_dot, title_hint)` on success.
/// `title_hint` is derived from the `Content-Disposition` filename header, or the
/// last path segment of the final URL after redirects.
///
/// Errors if:
/// - The request fails or returns a non-2xx status.
/// - The response Content-Type is `text/html` (caller should use a web-page archiver instead).
/// - The body cannot be written to disk.
pub fn download(
    url: &str,
    store_path: &Path,
    timestamp: &str,
    cookies: &HashMap<String, String>,
) -> Result<(String, String, Option<String>)> {
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(10))
        .user_agent(USER_AGENT)
        .build()
        .context("failed to build HTTP client")?;

    let cookie_header = cookies_to_header(cookies);
    let response = {
        let mut req = client.get(url);
        if !cookie_header.is_empty() {
            req = req.header(reqwest::header::COOKIE, &cookie_header);
        }
        req.send()
            .with_context(|| format!("failed to fetch {url}"))?
    };

    download_response(response, url, store_path, timestamp)
}

pub(crate) fn download_response(
    response: reqwest::blocking::Response,
    url: &str,
    store_path: &Path,
    timestamp: &str,
) -> Result<(String, String, Option<String>)> {
    download_response_capped(response, url, store_path, timestamp, None)
}

/// Streams the body to `temp/<timestamp>/`; fails (leaving no file) when it
/// exceeds `max_bytes`.
fn download_response_capped(
    mut response: reqwest::blocking::Response,
    url: &str,
    store_path: &Path,
    timestamp: &str,
    max_bytes: Option<u64>,
) -> Result<(String, String, Option<String>)> {
    if !response.status().is_success() {
        bail!("HTTP {} fetching {url}", response.status());
    }

    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    if content_type_is_html(&content_type) {
        bail!(
            "URL returned HTML (Content-Type: {content_type}); \
             use a web-page archiver for this URL"
        );
    }

    let extension = extension_from_url(url)
        .or_else(|| extension_from_content_type(&content_type))
        .unwrap_or_default();

    // Extract title before consuming the response body.
    let title_hint = title_from_content_disposition(
        response
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
    )
    .or_else(|| title_from_url(response.url().path()));

    let over_limit = |max: u64| anyhow::anyhow!("file exceeds the {} MiB crawl limit", max / MIB);
    if let (Some(max), Some(len)) = (max_bytes, response.content_length())
        && len > max
    {
        return Err(over_limit(max));
    }

    let temp_dir = crate::spool::spool_path(store_path).join(timestamp);
    std::fs::create_dir_all(&temp_dir).context("failed to create temp dir")?;

    let out_file = temp_dir.join(format!("{timestamp}{extension}"));

    let mut file = std::fs::File::create(&out_file)
        .with_context(|| format!("failed to create {}", out_file.display()))?;
    let copied = match max_bytes {
        Some(max) => std::io::copy(&mut (&mut response).take(max + 1), &mut file),
        None => std::io::copy(&mut response, &mut file),
    };
    drop(file);
    let written = match copied {
        Ok(n) => n,
        Err(e) => {
            let _ = std::fs::remove_file(&out_file);
            return Err(anyhow::Error::new(e).context(format!(
                "failed to download {url} to {}",
                out_file.display()
            )));
        }
    };
    if let Some(max) = max_bytes
        && written > max
    {
        let _ = std::fs::remove_file(&out_file);
        return Err(over_limit(max));
    }

    let hash = hash_file(&out_file)?;
    Ok((hash, extension, title_hint))
}

const MIB: u64 = 1024 * 1024;

fn content_type_is_html(content_type: &str) -> bool {
    let ct = content_type.split(';').next().unwrap_or("").trim();
    ct == "text/html" || ct == "application/xhtml+xml"
}

/// Derives a file extension (e.g. `".pdf"`) from the URL path component.
/// Strips query strings first. Returns `None` if no recognizable extension found.
fn extension_from_url(url: &str) -> Option<String> {
    let path = url.split('?').next().unwrap_or(url);
    let last_segment = path.rsplit('/').next().unwrap_or("");
    if let Some(dot_pos) = last_segment.rfind('.') {
        let ext = &last_segment[dot_pos..];
        // Accept only short, alphanumeric extensions (1–5 chars after the dot)
        if ext.len() >= 2 && ext.len() <= 6 && ext[1..].chars().all(|c| c.is_ascii_alphanumeric()) {
            return Some(ext.to_ascii_lowercase());
        }
    }
    None
}

/// Maps a MIME type to a file extension. Returns `None` for unrecognized types.
fn extension_from_content_type(content_type: &str) -> Option<String> {
    let ct = content_type.split(';').next().unwrap_or("").trim();
    match ct {
        "application/pdf" => Some(".pdf".to_string()),
        "image/jpeg" | "image/jpg" => Some(".jpg".to_string()),
        "image/png" => Some(".png".to_string()),
        "image/gif" => Some(".gif".to_string()),
        "image/webp" => Some(".webp".to_string()),
        "image/svg+xml" => Some(".svg".to_string()),
        "video/mp4" => Some(".mp4".to_string()),
        "video/webm" => Some(".webm".to_string()),
        "video/ogg" => Some(".ogv".to_string()),
        "audio/mpeg" | "audio/mp3" => Some(".mp3".to_string()),
        "audio/ogg" => Some(".ogg".to_string()),
        "audio/wav" => Some(".wav".to_string()),
        "application/zip" => Some(".zip".to_string()),
        "application/gzip" => Some(".gz".to_string()),
        "application/json" => Some(".json".to_string()),
        "text/plain" => Some(".txt".to_string()),
        "text/csv" => Some(".csv".to_string()),
        "text/xml" | "application/xml" => Some(".xml".to_string()),
        "application/epub+zip" => Some(".epub".to_string()),
        _ => None,
    }
}

/// Extracts a filename from a `Content-Disposition` header value.
///
/// Prefers `filename*=` (RFC 5987 percent-encoded, e.g. `filename*=UTF-8''Report%20Final.pdf`)
/// over plain `filename=`. Returns `None` if neither is present or the value is empty.
fn title_from_content_disposition(cd: &str) -> Option<String> {
    // RFC 5987: filename*=charset'language'encoded
    for part in cd.split(';') {
        let part = part.trim();
        if let Some(val) = part.strip_prefix("filename*=") {
            let val = val.trim().trim_matches('"');
            // encoded portion is after the second apostrophe
            if let Some(encoded) = val.splitn(3, '\'').nth(2) {
                let name = percent_decode(encoded);
                if !name.is_empty() {
                    return Some(name);
                }
            }
        }
    }
    // Plain filename=
    for part in cd.split(';') {
        let part = part.trim();
        if let Some(val) = part.strip_prefix("filename=") {
            let val = val.trim().trim_matches('"');
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

/// Derives a title from the last non-empty path segment of a URL path string.
///
/// Input is the raw percent-encoded path from the final URL after redirects
/// (e.g. `/papers/Facharbeit.pdf`). Returns `None` if the path has no meaningful segment.
fn title_from_url(path: &str) -> Option<String> {
    let segment = path
        .split('?')
        .next()
        .unwrap_or(path)
        .rsplit('/')
        .find(|s| !s.is_empty())?;
    let decoded = percent_decode(segment);
    if decoded.is_empty() {
        None
    } else {
        Some(decoded)
    }
}

/// Percent-decodes a string. Handles ASCII percent-encoded sequences; multi-byte
/// UTF-8 sequences are decoded correctly when each byte is encoded as `%XX`.
fn percent_decode(s: &str) -> String {
    let mut bytes: Vec<u8> = Vec::with_capacity(s.len());
    let src = s.as_bytes();
    let mut i = 0;
    while i < src.len() {
        if src[i] == b'%' && i + 2 < src.len() {
            let hi = src[i + 1];
            let lo = src[i + 2];
            let nibble = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(h), Some(l)) = (nibble(hi), nibble(lo)) {
                bytes.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        if src[i] == b'+' {
            bytes.push(b' ');
        } else {
            bytes.push(src[i]);
        }
        i += 1;
    }
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_from_url_pdf() {
        assert_eq!(
            extension_from_url("https://example.com/paper.pdf"),
            Some(".pdf".to_string())
        );
    }

    #[test]
    fn extension_from_url_strips_query() {
        assert_eq!(
            extension_from_url("https://example.com/file.zip?token=abc"),
            Some(".zip".to_string())
        );
    }

    #[test]
    fn extension_from_url_no_extension() {
        assert_eq!(extension_from_url("https://example.com/page"), None);
    }

    #[test]
    fn extension_from_url_rejects_long_ext() {
        assert_eq!(
            extension_from_url("https://example.com/file.toolongext"),
            None
        );
    }

    #[test]
    fn extension_from_content_type_pdf() {
        assert_eq!(
            extension_from_content_type("application/pdf"),
            Some(".pdf".to_string())
        );
    }

    #[test]
    fn extension_from_content_type_with_params() {
        assert_eq!(
            extension_from_content_type("application/pdf; charset=utf-8"),
            Some(".pdf".to_string())
        );
    }

    #[test]
    fn content_type_is_html_plain() {
        assert!(content_type_is_html("text/html"));
    }

    #[test]
    fn content_type_is_html_with_charset() {
        assert!(content_type_is_html("text/html; charset=utf-8"));
    }

    #[test]
    fn content_type_is_html_xhtml() {
        assert!(content_type_is_html("application/xhtml+xml"));
    }

    #[test]
    fn content_type_is_html_pdf_is_not_html() {
        assert!(!content_type_is_html("application/pdf"));
    }

    #[test]
    fn title_from_url_plain_filename() {
        assert_eq!(
            title_from_url("/papers/Facharbeit.pdf"),
            Some("Facharbeit.pdf".to_string())
        );
    }

    #[test]
    fn title_from_url_encoded() {
        assert_eq!(
            title_from_url("/files/My%20Report%202026.pdf"),
            Some("My Report 2026.pdf".to_string())
        );
    }

    #[test]
    fn title_from_url_root_is_none() {
        assert_eq!(title_from_url("/"), None);
    }

    #[test]
    fn title_from_url_no_slash() {
        assert_eq!(title_from_url("data.csv"), Some("data.csv".to_string()));
    }

    #[test]
    fn title_from_content_disposition_plain() {
        assert_eq!(
            title_from_content_disposition("attachment; filename=\"Facharbeit.pdf\""),
            Some("Facharbeit.pdf".to_string())
        );
    }

    #[test]
    fn title_from_content_disposition_rfc5987() {
        assert_eq!(
            title_from_content_disposition("attachment; filename*=UTF-8''Facharbeit%20Final.pdf"),
            Some("Facharbeit Final.pdf".to_string())
        );
    }

    #[test]
    fn title_from_content_disposition_empty() {
        assert_eq!(title_from_content_disposition(""), None);
    }

    #[test]
    fn title_from_content_disposition_prefers_rfc5987() {
        assert_eq!(
            title_from_content_disposition(
                "attachment; filename=\"old.pdf\"; filename*=UTF-8''new.pdf"
            ),
            Some("new.pdf".to_string())
        );
    }

    #[test]
    fn percent_decode_utf8() {
        // ä = 0xC3 0xA4
        assert_eq!(percent_decode("%C3%A4"), "ä");
    }

    #[test]
    fn percent_decode_plus_is_space() {
        assert_eq!(percent_decode("hello+world"), "hello world");
    }

    #[test]
    fn url_kind_html_variants() {
        // content_type_is_html is already tested; verify UrlKind is wired correctly
        // by checking the enum values exist and are distinct.
        assert_ne!(UrlKind::Html, UrlKind::File);
    }

    #[test]
    fn probe_url_kind_fails_on_unreachable_host() {
        // 127.0.0.1:1 is guaranteed to refuse connections.
        let err = probe_url_kind("http://127.0.0.1:1/", &HashMap::new()).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("probe") || msg.contains("connect") || msg.contains("refused"),
            "unexpected error message: {msg}"
        );
    }

    #[test]
    fn probe_uses_get_type_when_head_omits_it() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::time::{Duration, Instant};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            for (method, content_type) in [
                ("HEAD", ""),
                ("GET", "Content-Type: text/html; charset=utf-8\r\n"),
            ] {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(e) => panic!("expected {method} request: {e}"),
                    }
                };
                let mut request_line = String::new();
                BufReader::new(&stream)
                    .read_line(&mut request_line)
                    .unwrap();
                assert!(
                    request_line.starts_with(method),
                    "unexpected request: {request_line}"
                );
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\n{content_type}Content-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            }
        });

        let kind = probe_url_kind(
            &format!("http://{addr}/w/the-map-is-not-the-territory"),
            &HashMap::new(),
        );
        server.join().unwrap();
        assert_eq!(kind.unwrap(), UrlKind::Html);
    }

    #[test]
    fn capture_reuses_probe_get_for_single_use_file() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        use std::time::{Duration, Instant};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let get_count = Arc::new(AtomicUsize::new(0));
        let server_stop = Arc::clone(&stop);
        let server_get_count = Arc::clone(&get_count);
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !server_stop.load(Ordering::SeqCst) && Instant::now() < deadline {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(e) => panic!("accept failed: {e}"),
                };
                let mut request_line = String::new();
                BufReader::new(&stream)
                    .read_line(&mut request_line)
                    .unwrap();
                if request_line.starts_with("HEAD ") {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap();
                } else if request_line.starts_with("GET ") {
                    if server_get_count.fetch_add(1, Ordering::SeqCst) == 0 {
                        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: 9\r\nConnection: close\r\n\r\n%PDF-1.7\n").unwrap();
                    } else {
                        write!(
                            stream,
                            "HTTP/1.1 410 Gone\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                        .unwrap();
                    }
                } else {
                    panic!("unexpected request: {request_line}");
                }
            }
        });

        let temp = tempfile::tempdir().unwrap();
        let paths = crate::archive::initialize_archive(
            temp.path(),
            &temp.path().join("store"),
            "single-use-file",
            false,
        )
        .unwrap();
        let result = crate::capture::perform_capture(
            &paths,
            &crate::blob_reader::LocalBlobReader::new(&paths.store_path),
            &format!("http://{addr}/one-time.pdf"),
            None,
            None,
            &crate::capture::CaptureConfig::default(),
        );
        stop.store(true, Ordering::SeqCst);
        server.join().unwrap();
        assert_eq!(result.unwrap().status, "completed");
        assert_eq!(get_count.load(Ordering::SeqCst), 1);
    }

    /// Answers one connection per canned response, in order, and returns the
    /// request lines it saw.
    fn serve_sequence(
        responses: Vec<String>,
    ) -> (std::net::SocketAddr, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                seen.push(line.trim().to_string());
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header == "\r\n" || header.is_empty() {
                        break;
                    }
                }
                let _ = stream.write_all(response.replace("{addr}", &addr.to_string()).as_bytes());
            }
            seen
        });
        (addr, handle)
    }

    #[test]
    fn crawl_probe_page_reports_404_as_status() {
        let not_found = "HTTP/1.1 404 Not Found\r\nContent-Type: text/html\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string();
        let (addr, server) = serve_sequence(vec![not_found.clone(), not_found]);
        let probe = probe_page(&format!("http://{addr}/missing"), &HashMap::new()).unwrap();
        let seen = server.join().unwrap();
        assert_eq!(probe.status, 404);
        assert_eq!(probe.kind, UrlKind::Html);
        assert!(
            seen[0].starts_with("HEAD") && seen[1].starts_with("GET"),
            "{seen:?}"
        );
    }

    #[test]
    fn crawl_probe_page_reports_final_url_after_redirect() {
        let (addr, server) = serve_sequence(vec![
            "HTTP/1.1 301 Moved Permanently\r\nLocation: http://{addr}/new/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
            "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
        ]);
        let probe = probe_page(&format!("http://{addr}/old"), &HashMap::new()).unwrap();
        server.join().unwrap();
        assert_eq!(probe.status, 200);
        assert_eq!(probe.final_url, format!("http://{addr}/new/"));
        assert_eq!(probe.kind, UrlKind::File);
        assert_eq!(probe.content_type, "application/pdf");
    }

    #[test]
    fn crawl_download_capped_rejects_oversized_bodies() {
        let body = "x".repeat(100);
        let tmp = tempfile::tempdir().unwrap();
        for response in [
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{body}"
            ),
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n64\r\n{body}\r\n0\r\n\r\n"
            ),
        ] {
            let (addr, server) = serve_sequence(vec![response]);
            let err = download_capped(
                &format!("http://{addr}/big.pdf"),
                tmp.path(),
                "ts",
                &HashMap::new(),
                Some(10),
                Duration::from_secs(10),
            )
            .unwrap_err();
            server.join().unwrap();
            assert!(err.to_string().contains("crawl limit"), "{err:#}");
            assert!(!tmp.path().join("temp/ts/ts.pdf").exists());
        }

        let (addr, server) = serve_sequence(vec![format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{body}"
        )]);
        let (_, ext, _) = download_capped(
            &format!("http://{addr}/ok.pdf"),
            tmp.path(),
            "ok",
            &HashMap::new(),
            Some(100),
            Duration::from_secs(10),
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(ext, ".pdf");
        assert_eq!(
            std::fs::metadata(tmp.path().join("temp/ok/ok.pdf"))
                .unwrap()
                .len(),
            100
        );
    }

    #[test]
    fn crawl_guarded_probe_blocks_cross_host_redirect() {
        use crate::net_guard::{
            BlockReason,
            redirect::tests::{fixture, no_auth, ok, redirect_to, test_policy},
        };
        let target = fixture(|_| ok("text/html", "x"));
        let target_url = format!("http://other.test:{}/page", target.addr.port());
        let source = fixture(move |_| redirect_to(&target_url));
        let url =
            reqwest::Url::parse(&format!("http://seed.test:{}/a", source.addr.port())).unwrap();
        let fetched = probe_page_guarded(&url, &no_auth(), &test_policy("other.test")).unwrap();
        assert!(matches!(
            fetched,
            Fetched::RedirectBlocked {
                reason: BlockReason::CrossHost,
                ..
            }
        ));
        // HEAD met the redirect; GET was not retried and the target saw nothing.
        assert_eq!(source.seen.lock().unwrap().len(), 1);
        assert!(target.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn crawl_guarded_probe_and_download_follow_same_origin() {
        use crate::net_guard::redirect::tests::{fixture, no_auth, ok, redirect_to, test_policy};
        let source = fixture(|line| {
            if line.contains("/old") {
                redirect_to("/new.pdf")
            } else {
                ok("application/pdf", "%PDF-1.7")
            }
        });
        let url =
            reqwest::Url::parse(&format!("http://seed.test:{}/old", source.addr.port())).unwrap();
        let policy = test_policy("");
        let Fetched::Done(probe) = probe_page_guarded(&url, &no_auth(), &policy).unwrap() else {
            panic!("same-origin redirect blocked");
        };
        assert_eq!(
            probe.final_url,
            format!("http://seed.test:{}/new.pdf", source.addr.port())
        );
        assert_eq!(probe.kind, UrlKind::File);
        let tmp = tempfile::tempdir().unwrap();
        let Fetched::Done((_, ext, title)) = download_capped_guarded(
            &url,
            tmp.path(),
            "g",
            &no_auth(),
            &policy,
            Some(100),
            Duration::from_secs(10),
        )
        .unwrap() else {
            panic!("same-origin redirect blocked");
        };
        assert_eq!(ext, ".pdf");
        assert_eq!(title.as_deref(), Some("new.pdf"));
    }
}
