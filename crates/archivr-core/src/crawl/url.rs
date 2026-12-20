//! URL normalisation, crawl scope and link candidate filtering.

use std::sync::LazyLock;

use regex::Regex;
use reqwest::Url;

use super::{CrawlScope, MAX_URL_LEN};

/// Query parameters that only carry tracking state and never change the page.
const TRACKING_PARAMS: &[&str] = &["fbclid", "gclid", "mc_cid", "mc_eid", "ref_src"];

/// Build and bundler outputs that are never worth archiving on their own.
const ASSET_EXTENSIONS: &[&str] = &[
    "css", "js", "mjs", "map", "woff", "woff2", "ttf", "otf", "eot",
];

/// Extensions of known non-HTML documents; skipped when files are excluded.
const FILE_EXTENSIONS: &[&str] = &[
    "pdf", "zip", "gz", "tgz", "bz2", "xz", "7z", "rar", "tar", "png", "jpg", "jpeg", "gif",
    "webp", "avif", "svg", "bmp", "ico", "mp3", "mp4", "m4a", "webm", "mov", "avi", "mkv", "ogg",
    "wav", "flac", "epub", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "csv", "txt", "md", "json",
    "xml",
];

/// Links that log the visitor out or reach admin/edit surfaces.
static EXCLUDED_URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(^|[/_.-])(log-?out|sign-?out|log-?off)([/_.?-]|$)|/wp-login\.php|/wp-admin/|/cdn-cgi/",
    )
    .expect("valid excluded-URL regex")
});
static EXCLUDED_QUERY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(^|&)action=(edit|history|raw|delete)(&|$)").expect("valid query regex")
});

pub fn host_key(url: &Url) -> String {
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    match host.strip_prefix("www.") {
        Some(stripped) => stripped.to_string(),
        None => host,
    }
}

/// Dedupe and link-map key: scheme-insensitive, `www.`-insensitive, without
/// fragment, default port, `index.html` and tracking parameters.
pub fn page_key(url: &Url) -> String {
    let mut key = String::from("https://");
    key.push_str(&host_key(url));
    if let Some(port) = url.port() {
        key.push(':');
        key.push_str(&port.to_string());
    }
    let path = url.path();
    let path = if path.is_empty() { "/" } else { path };
    let path = path
        .strip_suffix("/index.html")
        .or_else(|| path.strip_suffix("/index.htm"))
        .map_or(path, |prefix| &path[..prefix.len() + 1]);
    key.push_str(path);
    if let Some(query) = url.query() {
        let mut first = true;
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let name = pair.split('=').next().unwrap_or("").to_ascii_lowercase();
            if name.starts_with("utm_") || TRACKING_PARAMS.contains(&name.as_str()) {
                continue;
            }
            key.push(if first { '?' } else { '&' });
            key.push_str(pair);
            first = false;
        }
    }
    key
}

/// Request identity is intentionally stricter than the archival/link-rewrite alias.
pub fn request_key(url: &Url) -> String {
    let alias = page_key(url);
    let path_start = alias[8..].find('/').map_or(alias.len(), |i| i + 8);
    format!(
        "{}{}",
        url.origin().ascii_serialization(),
        &alias[path_start..]
    )
}

/// The set of URLs a crawl may follow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeRule {
    host_key: String,
    path_prefix: Option<String>,
}

impl ScopeRule {
    /// `Prefix` keeps the seed's directory (`/en/latest/index.html` → `/en/latest/`);
    /// `Host` keeps the whole host.
    pub fn new(seed_final: &Url, scope: CrawlScope) -> Self {
        let path_prefix = match scope {
            CrawlScope::Host => None,
            CrawlScope::Prefix => {
                let path = seed_final.path();
                Some(match path.rfind('/') {
                    Some(idx) => path[..=idx].to_string(),
                    None => "/".to_string(),
                })
            }
        };
        Self {
            host_key: host_key(seed_final),
            path_prefix,
        }
    }

    pub fn contains(&self, url: &Url) -> bool {
        matches!(url.scheme(), "http" | "https")
            && host_key(url) == self.host_key
            && self
                .path_prefix
                .as_deref()
                .is_none_or(|prefix| url.path().starts_with(prefix))
    }

    /// Root URL of the scope, e.g. `https://example.com/en/latest/`.
    pub fn scope_url(&self, seed: &Url) -> String {
        let host = seed.host_str().unwrap_or("");
        let port = seed.port().map(|p| format!(":{p}")).unwrap_or_default();
        let prefix = self.path_prefix.as_deref().unwrap_or("/");
        format!("{}://{host}{port}{prefix}", seed.scheme())
    }
}

/// Why a discovered link is not followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reject {
    NotHttp,
    TooLong,
    OutOfScope,
    Excluded,
    Asset,
    FileExcluded,
}

fn path_extension(url: &Url) -> Option<String> {
    let segment = url.path().rsplit('/').next()?;
    let (_, ext) = segment.rsplit_once('.')?;
    Some(ext.to_ascii_lowercase())
}

/// Returns the link without its fragment when the crawl may follow it.
pub fn crawl_candidate(raw: &str, scope: &ScopeRule, include_files: bool) -> Result<Url, Reject> {
    let mut url = Url::parse(raw).map_err(|_| Reject::NotHttp)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Reject::NotHttp);
    }
    if raw.len() > MAX_URL_LEN {
        return Err(Reject::TooLong);
    }
    if !scope.contains(&url) {
        return Err(Reject::OutOfScope);
    }
    let path_and_query = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_string(),
    };
    if EXCLUDED_URL_RE.is_match(&path_and_query)
        || url.query().is_some_and(|q| EXCLUDED_QUERY_RE.is_match(q))
    {
        return Err(Reject::Excluded);
    }
    if let Some(ext) = path_extension(&url) {
        if ASSET_EXTENSIONS.contains(&ext.as_str()) {
            return Err(Reject::Asset);
        }
        if !include_files && FILE_EXTENSIONS.contains(&ext.as_str()) {
            return Err(Reject::FileExcluded);
        }
    }
    url.set_fragment(None);
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn crawl_page_key_equivalences() {
        let base = page_key(&u("https://example.com/docs/"));
        for variant in [
            "http://example.com/docs/",
            "https://www.example.com/docs/",
            "https://EXAMPLE.com/docs/index.html",
            "https://example.com/docs/index.htm",
            "https://example.com/docs/#intro",
            "https://example.com:443/docs/",
            "https://example.com/docs/?utm_source=x&fbclid=1",
            "https://example.com/docs/?",
        ] {
            assert_eq!(page_key(&u(variant)), base, "{variant}");
        }
        assert_eq!(page_key(&u("https://example.com")), "https://example.com/");
        assert_eq!(
            page_key(&u("https://example.com/a?b=1&utm_medium=x&c=2&gclid=z")),
            "https://example.com/a?b=1&c=2"
        );
        assert_ne!(
            page_key(&u("https://example.com/a?b=1")),
            page_key(&u("https://example.com/a?b=2"))
        );
        assert_eq!(
            page_key(&u("https://example.com:8080/x")),
            "https://example.com:8080/x"
        );
    }

    #[test]
    fn crawl_scope_rule_prefix_and_host() {
        let seed = u("https://spinningup.openai.com/en/latest/index.html");
        let prefix = ScopeRule::new(&seed, CrawlScope::Prefix);
        assert!(prefix.contains(&u("https://spinningup.openai.com/en/latest/algos/vpg.html")));
        assert!(prefix.contains(&u("http://www.spinningup.openai.com/en/latest/")));
        assert!(!prefix.contains(&u("https://spinningup.openai.com/en/stable/")));
        assert!(!prefix.contains(&u("https://other.com/en/latest/")));
        assert!(!prefix.contains(&u("ftp://spinningup.openai.com/en/latest/")));
        assert_eq!(
            prefix.scope_url(&seed),
            "https://spinningup.openai.com/en/latest/"
        );

        let blog = ScopeRule::new(&u("https://example.com/blog/post"), CrawlScope::Prefix);
        assert!(blog.contains(&u("https://example.com/blog/other")));
        assert!(!blog.contains(&u("https://example.com/about")));

        let root = u("https://example.com/");
        let root_rule = ScopeRule::new(&root, CrawlScope::Prefix);
        assert!(root_rule.contains(&u("https://example.com/anything/deep")));
        assert_eq!(root_rule.scope_url(&root), "https://example.com/");

        let host = ScopeRule::new(&seed, CrawlScope::Host);
        assert!(host.contains(&u("https://spinningup.openai.com/en/stable/")));
        assert_eq!(host.scope_url(&seed), "https://spinningup.openai.com/");
    }

    #[test]
    fn crawl_candidate_rejections() {
        let scope = ScopeRule::new(&u("https://example.com/docs/"), CrawlScope::Prefix);
        let ok = crawl_candidate("https://example.com/docs/a.html#frag", &scope, true).unwrap();
        assert_eq!(ok.as_str(), "https://example.com/docs/a.html");
        assert_eq!(
            crawl_candidate("mailto:a@example.com", &scope, true),
            Err(Reject::NotHttp)
        );
        assert_eq!(
            crawl_candidate("not a url", &scope, true),
            Err(Reject::NotHttp)
        );
        let long = format!("https://example.com/docs/{}", "a".repeat(MAX_URL_LEN));
        assert_eq!(crawl_candidate(&long, &scope, true), Err(Reject::TooLong));
        assert_eq!(
            crawl_candidate("https://example.com/blog/", &scope, true),
            Err(Reject::OutOfScope)
        );
        for excluded in [
            "https://example.com/docs/logout",
            "https://example.com/docs/user/sign-out?next=/",
            "https://example.com/docs/logoff.php",
            "https://example.com/docs/wp-login.php",
            "https://example.com/docs/wp-admin/edit",
            "https://example.com/docs/cdn-cgi/l/email-protection",
            "https://example.com/docs/page?action=edit",
            "https://example.com/docs/page?x=1&action=history",
        ] {
            assert_eq!(
                crawl_candidate(excluded, &scope, true),
                Err(Reject::Excluded),
                "{excluded}"
            );
        }
        assert!(crawl_candidate("https://example.com/docs/catalogue", &scope, true).is_ok());
        assert!(crawl_candidate("https://example.com/docs/page?action=view", &scope, true).is_ok());
        assert_eq!(
            crawl_candidate("https://example.com/docs/main.CSS", &scope, true),
            Err(Reject::Asset)
        );
        assert_eq!(
            crawl_candidate("https://example.com/docs/font.woff2", &scope, false),
            Err(Reject::Asset)
        );
        assert!(crawl_candidate("https://example.com/docs/paper.pdf", &scope, true).is_ok());
        assert_eq!(
            crawl_candidate("https://example.com/docs/paper.pdf", &scope, false),
            Err(Reject::FileExcluded)
        );
    }
}
