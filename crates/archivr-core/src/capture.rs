use crate::{
    archive::{self, ArchivePaths},
    database, downloader, subtitles,
    twitter::parse_tweet_id,
};
use anyhow::{Context, Result};
use chrono::Local;
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Source {
    YouTubeVideo,
    YouTubePlaylist,
    YouTubeChannel,
    YouTubeMusicTrack,
    YouTubeMusicPlaylist,
    SpotifyTrack,
    SpotifyAlbum,
    SpotifyPlaylist,
    X,
    Tweet,
    TweetThread,
    TweetTrace,
    Instagram,
    Facebook,
    TikTok,
    Reddit,
    Snapchat,
    Local,
    Url,
    WebPage,
    Other,
}

#[derive(Debug, serde::Serialize)]
pub struct CaptureResult {
    pub run_uid: String,
    pub status: String,
    /// Number of successfully completed child items (playlist/container captures only).
    /// Zero for single-item captures. Used by the server to distinguish a fully-failed
    /// playlist run from a partial success without needing a new DB status value.
    pub completed_child_count: i64,
    /// `true` when uBlock was requested but the extension path was not found.
    pub ublock_skipped: bool,
    /// `true` when cookie-consent extension was requested but the path was not found.
    pub cookie_ext_skipped: bool,
}

#[derive(Debug, Clone, Default)]
pub struct PlatformMetadata {
    /// Uploader / creator handle (without @)
    pub author: Option<String>,
    /// Video title, playlist name, post title, or filename
    pub title: Option<String>,
    /// Tweet text, Instagram caption, TikTok caption
    pub caption: Option<String>,
    /// Reddit subreddit name (without r/)
    pub subreddit: Option<String>,
    /// Reddit post author handle (without u/)
    pub post_author: Option<String>,
}

impl PlatformMetadata {
    /// Returns caption trimmed to 100 chars followed by "..." when longer.
    pub fn caption_excerpt(&self) -> Option<String> {
        self.caption.as_ref().and_then(|c| {
            let t = c.trim();
            if t.is_empty() {
                return None;
            }
            // Cut on a char boundary: a byte index can land inside a multi-byte character.
            Some(match t.char_indices().nth(100) {
                Some((cut, _)) => format!("{}...", &t[..cut]),
                None => t.to_string(),
            })
        })
    }
}

/// Configuration passed to `perform_capture` to supply per-instance settings
/// that live outside the archive (e.g. cookies stored in the auth DB).
#[derive(Debug, Clone)]
pub struct CaptureConfig {
    pub cookie_rules: Vec<database::CookieRule>,
    /// Override for uBlock Origin Lite during WebPage captures.
    pub ublock_enabled: Option<bool>,
    /// Override for cookie-consent extension during WebPage captures.
    pub cookie_ext_enabled: Option<bool>,
    /// Apply Mozilla Readability to distil the page to article content before archiving.
    pub reader_mode: bool,
    /// Override for modal-closer browser-script behavior during WebPage captures.
    pub modal_closer_enabled: Option<bool>,
    /// Route WebPage captures through the Freedium mirror to bypass paywalls.
    /// The original locator is still recorded in the DB; only the fetch URL changes.
    pub via_freedium: bool,
    /// Per-item quality overrides and include-set for playlist captures.
    /// Keys are yt-dlp video IDs (e.g. "dQw4w9WgXcQ"); values are quality strings
    /// accepted by `quality_format` ("best", "audio", "1080p", etc.).
    /// - Empty map: all playlist items are downloaded using the global `quality`.
    /// - Non-empty map: ONLY items whose ID appears as a key are downloaded;
    ///   items absent from the map are skipped entirely. This is how the UI's
    ///   per-video delete button excludes specific videos from a capture.
    pub per_item_quality: HashMap<String, String>,
    /// When true, skip playlist items whose URL is already archived as a child
    /// of any container entry with the same canonical playlist URL.
    pub sync: bool,
    /// Download subtitles for YouTube videos (manual preferred, auto fallback). Default true.
    pub download_subtitles: bool,
    /// `capture_jobs` row to link to the run as soon as the run exists, so the job's creator
    /// can see the in-progress run (the job otherwise learns its `run_uid` only when it ends).
    pub job_uid: Option<String>,
    /// Browser session forwarded from the extension's in-page capture dialog.
    /// Contains the user's cookies and localStorage for the captured page.
    /// Never persisted or logged.
    pub browser_session: Option<crate::browser_session::BrowserSession>,
    /// Optional user note explaining why the entry was captured or what matters.
    /// Applied to the top-level entry produced by the capture.
    pub note: Option<String>,
    /// Crawl options for synchronous callers; server workers submit durable crawls directly.
    pub crawl: Option<crate::crawl::CrawlOptions>,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            cookie_rules: Vec::new(),
            ublock_enabled: None,
            cookie_ext_enabled: None,
            reader_mode: false,
            modal_closer_enabled: None,
            via_freedium: false,
            per_item_quality: HashMap::new(),
            sync: false,
            download_subtitles: true,
            job_uid: None,
            browser_session: None,
            note: None,
            crawl: None,
        }
    }
}

/// True when `locator` is a generic web URL, the only kind a crawl can start from.
pub fn locator_supports_crawl(locator: &str) -> bool {
    determine_source(locator) == Source::Url
}

/// Staging directory name for one capture: unique even for parallel captures
/// started in the same millisecond.
pub(crate) fn new_capture_timestamp() -> String {
    format!(
        "{}-{}",
        Local::now().format("%Y-%m-%dT%H-%M-%S%.3f"),
        Uuid::new_v4().simple(),
    )
}

/// Plan a subtitle request from the yt-dlp metadata probe. Only YouTube videos
/// (not YouTube Music / audio) get subtitles, and only when enabled.
fn subtitle_request_for(
    source: Source,
    config: &CaptureConfig,
    metadata_json: Option<&str>,
) -> Option<downloader::ytdlp::SubtitleRequest> {
    if config.download_subtitles && source == Source::YouTubeVideo {
        downloader::ytdlp::plan_subtitle_request(metadata_json)
    } else {
        None
    }
}

/// Resolves which cookies apply to `url` by evaluating all rules in ordinal order.
///
/// Global rules (`url_pattern = None`) always apply.
/// URL-specific rules apply when their pattern matches:
/// - `wildcard`: `*` and `?` glob; matched against the URL hostname when the
///   pattern does not contain `://`, or the full URL when it does.
/// - `regex`: full regex matched against the full URL.
///
/// Later rules in ordinal order override earlier ones for the same cookie name.
pub fn resolve_cookies_for_url(
    rules: &[database::CookieRule],
    url: &str,
) -> HashMap<String, String> {
    let mut result = HashMap::new();
    for rule in rules {
        let applies = match rule.url_pattern.as_deref() {
            None => true,
            Some(pattern) => match rule.pattern_kind.as_str() {
                "wildcard" => wildcard_matches(pattern, url),
                "regex" => regex::Regex::new(pattern).is_ok_and(|re| re.is_match(url)),
                _ => false,
            },
        };
        if applies
            && let Ok(map) = serde_json::from_str::<HashMap<String, String>>(&rule.cookies_json)
        {
            result.extend(map);
        }
    }
    result
}

/// Converts a wildcard pattern (`*` = any substring, `?` = any character) to a
/// regex and tests it against the URL.
///
/// If the pattern contains `://` it is matched against the full URL; otherwise
/// only against the hostname (via `reqwest::Url::parse`) so that patterns like
/// `*.youtube.com` work naturally without matching URL path components.
fn wildcard_matches(pattern: &str, url: &str) -> bool {
    use reqwest::Url as ReqwestUrl;
    let target: String = if pattern.contains("://") {
        url.to_string()
    } else {
        ReqwestUrl::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_else(|| url.to_string())
    };
    let mut pat = String::with_capacity(pattern.len() * 2 + 2);
    pat.push('^');
    for ch in pattern.chars() {
        match ch {
            '*' => pat.push_str(".*"),
            '?' => pat.push('.'),
            c if "$.+[]{}()|^\\".contains(c) => {
                pat.push('\\');
                pat.push(c);
            }
            c => pat.push(c),
        }
    }
    pat.push('$');
    regex::Regex::new(&pat).is_ok_and(|re| re.is_match(&target))
}

/// The set of base domains that Freedium supports as of its "7 new sources" announcement.
/// A URL matches if its hostname is exactly `domain` or any subdomain (`*.domain`).
///
/// Source: https://freedium-mirror.cfd/ — "7 new sources supported! Medium, NYT, WaPo,
/// Bloomberg, Reuters, Economist, and Financial Times."
const FREEDIUM_SUPPORTED_HOSTS: &[&str] = &[
    "medium.com",
    "nytimes.com",
    "washingtonpost.com",
    "bloomberg.com",
    "reuters.com",
    "economist.com",
    "ft.com",
];

/// Returns true when `url`'s hostname is one of the domains Freedium explicitly supports,
/// either as the bare domain or a subdomain (e.g. `towardsdatascience.medium.com`).
/// Unparseable URLs return false so we never accidentally proxy an unknown host.
fn is_freedium_supported_url(url: &str) -> bool {
    use reqwest::Url as ReqwestUrl;
    let host = match ReqwestUrl::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
    {
        Some(h) => h,
        None => return false,
    };
    FREEDIUM_SUPPORTED_HOSTS
        .iter()
        .any(|&domain| host == domain || host.ends_with(&format!(".{domain}")))
}

fn generate_entry_title(source: Source, meta: &PlatformMetadata) -> String {
    match source {
        Source::YouTubeVideo => meta
            .title
            .clone()
            .unwrap_or_else(|| "YouTube Video".to_string()),
        Source::YouTubePlaylist => meta
            .title
            .clone()
            .unwrap_or_else(|| "YouTube Playlist".to_string()),
        Source::YouTubeChannel => format!(
            "Archival of {}",
            meta.author.as_deref().unwrap_or("Unknown Channel")
        ),
        Source::YouTubeMusicTrack => {
            let title = meta.title.as_deref().unwrap_or("Unknown Track");
            match meta.author.as_deref() {
                Some(a) => format!("{title} \u{2014} {a}"),
                None => title.to_string(),
            }
        }
        Source::YouTubeMusicPlaylist => meta
            .title
            .clone()
            .unwrap_or_else(|| "YouTube Music Playlist".to_string()),
        Source::SpotifyTrack | Source::SpotifyAlbum | Source::SpotifyPlaylist => meta
            .title
            .clone()
            .unwrap_or_else(|| "Spotify Content".to_string()),
        Source::X => format!("X Media by {}", meta.author.as_deref().unwrap_or("unknown")),
        Source::Tweet => {
            let headline = meta
                .title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string)
                .or_else(|| meta.caption_excerpt())
                .unwrap_or_else(|| "Tweet".to_string());
            format!(
                "{} \u{2014} @{}",
                headline,
                meta.author.as_deref().unwrap_or("unknown")
            )
        }
        Source::TweetThread => {
            format!("Thread by @{}", meta.author.as_deref().unwrap_or("unknown"))
        }
        Source::TweetTrace => {
            format!("Trace by @{}", meta.author.as_deref().unwrap_or("unknown"))
        }
        Source::Instagram => format!("Post by @{}", meta.author.as_deref().unwrap_or("unknown")),
        Source::Facebook => format!("Post by {}", meta.author.as_deref().unwrap_or("unknown")),
        Source::TikTok => format!("TikTok by @{}", meta.author.as_deref().unwrap_or("unknown")),
        Source::Reddit => format!(
            "{} \u{2014} r/{} (u/{})",
            meta.title.as_deref().unwrap_or("Reddit Post"),
            meta.subreddit.as_deref().unwrap_or("reddit"),
            meta.post_author.as_deref().unwrap_or("unknown")
        ),
        Source::Snapchat => format!("Snap by {}", meta.author.as_deref().unwrap_or("unknown")),
        Source::Local => meta
            .title
            .clone()
            .unwrap_or_else(|| "Local File".to_string()),
        Source::Url => meta
            .title
            .clone()
            .unwrap_or_else(|| "Downloaded File".to_string()),
        Source::WebPage => meta
            .title
            .clone()
            .unwrap_or_else(|| "Archived Web Page".to_string()),
        Source::Other => "Archived Content".to_string(),
    }
}
/// Returns true when `s` is a valid bare YouTube video ID:
/// exactly 11 characters from the set `[A-Za-z0-9_-]`.
fn is_youtube_video_id(s: &str) -> bool {
    s.len() == 11
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) fn expand_shorthand_to_url(path: &str, source: &Source) -> String {
    // YouTube shorthands: yt:video/ID, yt:playlist/ID, yt:@handle, yt:channel/ID, etc.
    if matches!(
        source,
        Source::YouTubeVideo | Source::YouTubePlaylist | Source::YouTubeChannel
    ) && let Some(after) = path
        .strip_prefix("yt:")
        .or_else(|| path.strip_prefix("youtube:"))
    {
        if let Some(id) = after
            .strip_prefix("video/")
            .or_else(|| after.strip_prefix("short/"))
            .or_else(|| after.strip_prefix("shorts/"))
        {
            return format!("https://www.youtube.com/watch?v={id}");
        }
        if let Some(id) = after.strip_prefix("playlist/") {
            return format!("https://www.youtube.com/playlist?list={id}");
        }
        if let Some(id) = after.strip_prefix("channel/") {
            return format!("https://www.youtube.com/channel/{id}");
        }
        if let Some(id) = after.strip_prefix("c/") {
            return format!("https://www.youtube.com/c/{id}");
        }
        if let Some(id) = after.strip_prefix("user/") {
            return format!("https://www.youtube.com/user/{id}");
        }
        if let Some(handle) = after.strip_prefix("@") {
            return format!("https://www.youtube.com/@{handle}");
        }
        // bare yt:ID — validated 11-char video ID
        if is_youtube_video_id(after) {
            return format!("https://www.youtube.com/watch?v={after}");
        }
    }

    // YouTube Music shorthands: ytm:ID (track) or ytm:playlist/ID
    if matches!(
        source,
        Source::YouTubeMusicTrack | Source::YouTubeMusicPlaylist
    ) && let Some(after) = path.strip_prefix("ytm:")
    {
        if let Some(id) = after.strip_prefix("playlist/") {
            return format!("https://music.youtube.com/playlist?list={id}");
        }
        // bare ytm:ID → track
        return format!("https://music.youtube.com/watch?v={after}");
    }

    // Spotify shorthands: spotify:track:ID, spotify:album:ID, spotify:playlist:ID
    if matches!(
        source,
        Source::SpotifyTrack | Source::SpotifyAlbum | Source::SpotifyPlaylist
    ) && let Some(after) = path.strip_prefix("spotify:")
    {
        if let Some(id) = after.strip_prefix("track:") {
            return format!("https://open.spotify.com/track/{id}");
        }
        if let Some(id) = after.strip_prefix("album:") {
            return format!("https://open.spotify.com/album/{id}");
        }
        if let Some(id) = after.strip_prefix("playlist:") {
            return format!("https://open.spotify.com/playlist/{id}");
        }
    }

    if *source == Source::X
        && (path.starts_with("tweet:media:") || path.starts_with("x:media:"))
        && let Some(tweet_id) = path.split(':').next_back().and_then(parse_tweet_id)
    {
        return format!("https://x.com/i/status/{tweet_id}");
    }

    if let Some(path) = path.strip_prefix("instagram:") {
        if let Some(id) = path.strip_prefix("reel:") {
            return format!("https://www.instagram.com/reel/{id}");
        }
        return format!("https://www.instagram.com/{path}");
    }
    if let Some(path) = path.strip_prefix("facebook:") {
        return format!("https://www.facebook.com/{path}");
    }
    if let Some(path) = path.strip_prefix("tiktok:") {
        return format!("https://www.tiktok.com/{path}");
    }
    if let Some(path) = path.strip_prefix("reddit:") {
        return format!("https://www.reddit.com/{path}");
    }
    if let Some(path) = path.strip_prefix("snapchat:") {
        return format!("https://www.snapchat.com/{path}");
    }

    path.to_string()
}

/// True when `locator` would be captured as a file on the local filesystem —
/// a `file://` URI or any bare path that exists. Callers that accept locators
/// from untrusted clients use this to refuse local reads.
pub fn locator_is_local_path(locator: &str) -> bool {
    determine_source(locator) == Source::Local
}

// INFO: yt-dlp supports a lot of sites; so, when archiving (for example) a website, the user
// -> should be asked whether they want to archive the whole website or just the video(s) on it.
pub(crate) fn determine_source(path: &str) -> Source {
    // INFO: Extractor URLs can be found here:
    // -> https://github.com/yt-dlp/yt-dlp/tree/dfc0a84c192a7357dd1768cc345d590253a14fe5/yt_dlp/extractor
    // TEST: X posts can have multiple videos.

    // Shorthand schemes: yt: or youtube:
    if let Some(after_scheme) = path
        .strip_prefix("yt:")
        .or_else(|| path.strip_prefix("youtube:"))
    {
        // video/ID, short/ID, shorts/ID
        if after_scheme.starts_with("video/")
            || after_scheme.starts_with("short/")
            || after_scheme.starts_with("shorts/")
        {
            return Source::YouTubeVideo;
        }

        // playlist/ID
        if after_scheme.starts_with("playlist/") {
            return Source::YouTubePlaylist;
        }

        // channel/ID, c/ID, user/ID, @handle
        if after_scheme.starts_with("channel/")
            || after_scheme.starts_with("c/")
            || after_scheme.starts_with("user/")
            || after_scheme.starts_with("@")
        {
            return Source::YouTubeChannel;
        }

        // bare yt:ID — exactly 11 chars [A-Za-z0-9_-], no slash/@ prefixes
        if is_youtube_video_id(after_scheme) {
            return Source::YouTubeVideo;
        }
    }

    // Shorthand scheme: ytm:
    if let Some(after_scheme) = path.strip_prefix("ytm:") {
        if after_scheme.starts_with("playlist/") {
            return Source::YouTubeMusicPlaylist;
        }
        // Any other suffix is treated as a track ID
        return Source::YouTubeMusicTrack;
    }

    // Shorthand scheme: spotify:
    if let Some(after_scheme) = path.strip_prefix("spotify:") {
        if after_scheme.starts_with("album:") {
            return Source::SpotifyAlbum;
        }
        if after_scheme.starts_with("playlist:") {
            return Source::SpotifyPlaylist;
        }
        // track: or anything else maps to a track
        return Source::SpotifyTrack;
    }

    // Shorthand schemes: tweet:, x:, or twitter:
    if let Some(after_scheme) = path
        .strip_prefix("x:")
        .or_else(|| path.strip_prefix("twitter:"))
        .or_else(|| path.strip_prefix("tweet:"))
    {
        // For this scope, in comments, N is an alias for a string of type ('twitter' | 'x' | 'tweet').

        // N:media:id
        if after_scheme.starts_with("media:")
            && after_scheme
                .strip_prefix("media:")
                .and_then(parse_tweet_id)
                .is_some()
        {
            return Source::X;
        }

        // N:tweet:id or N:x:id
        if after_scheme
            .strip_prefix("tweet:")
            .or_else(|| after_scheme.strip_prefix("x:"))
            .and_then(parse_tweet_id)
            .is_some()
        {
            return Source::Tweet;
        }

        // N:trace:id, N:tweet:id:trace, N:thread:id:trace, N:x:id:trace, N:id:trace
        if let Some(rest) = after_scheme.strip_suffix(":trace") {
            let id_candidate = rest
                .strip_prefix("tweet:")
                .or_else(|| rest.strip_prefix("x:"))
                .or_else(|| rest.strip_prefix("thread:"));
            let valid = match id_candidate {
                Some(id) => parse_tweet_id(id).is_some(),
                None => !rest.starts_with("media:") && parse_tweet_id(rest).is_some(),
            };
            return if valid {
                Source::TweetTrace
            } else {
                Source::Other
            };
        }
        if after_scheme
            .strip_prefix("trace:")
            .and_then(parse_tweet_id)
            .is_some()
        {
            return Source::TweetTrace;
        }

        // N:thread:id
        if after_scheme
            .strip_prefix("thread:")
            .and_then(parse_tweet_id)
            .is_some()
        {
            return Source::TweetThread;
        }

        // N:id
        if parse_tweet_id(after_scheme).is_some() {
            return Source::Tweet;
        }

        // N:non-id
        return Source::Other;
    }

    // Shorthand schemes for other yt-dlp extractors
    if path.starts_with("instagram:") {
        return Source::Instagram;
    }
    if path.starts_with("facebook:") {
        return Source::Facebook;
    }
    if path.starts_with("tiktok:") {
        return Source::TikTok;
    }
    if path.starts_with("reddit:") {
        return Source::Reddit;
    }
    if path.starts_with("snapchat:") {
        return Source::Snapchat;
    }

    if path.starts_with("file://") {
        return Source::Local;
    } else if path.starts_with("http://") || path.starts_with("https://") {
        // Video URLs (watch, youtu.be, shorts)
        let video_re = regex::Regex::new(r"^https?://(?:www\.)?(?:youtu\.be/[0-9A-Za-z_-]+|youtube\.com/watch\?v=[0-9A-Za-z_-]+|youtube\.com/shorts/[0-9A-Za-z_-]+)")
            .expect("YouTube video URL regex literal must be valid");
        if video_re.is_match(path) {
            return Source::YouTubeVideo;
        }

        // Playlist URLs
        let playlist_re =
            regex::Regex::new(r"^https?://(?:www\.)?youtube\.com/playlist\?list=[0-9A-Za-z_-]+")
                .expect("YouTube playlist URL regex literal must be valid");
        if playlist_re.is_match(path) {
            return Source::YouTubePlaylist;
        }

        // Channel or user URLs (channel IDs, /c/, /user/, or @handles)
        let channel_re = regex::Regex::new(r"^https?://(?:www\.)?youtube\.com/(?:channel/[0-9A-Za-z_-]+|c/[0-9A-Za-z_-]+|user/[0-9A-Za-z_-]+|@[0-9A-Za-z_-]+)")
            .expect("YouTube channel URL regex literal must be valid");
        if channel_re.is_match(path) {
            return Source::YouTubeChannel;
        }

        // YouTube Music track URLs: music.youtube.com/watch?v=ID
        if path.starts_with("https://music.youtube.com/watch")
            || path.starts_with("http://music.youtube.com/watch")
        {
            return Source::YouTubeMusicTrack;
        }

        // YouTube Music playlist URLs: music.youtube.com/playlist?list=ID
        if path.starts_with("https://music.youtube.com/playlist")
            || path.starts_with("http://music.youtube.com/playlist")
        {
            return Source::YouTubeMusicPlaylist;
        }

        // Spotify URLs: open.spotify.com/{track,album,playlist}/ID
        if path.starts_with("https://open.spotify.com/track/")
            || path.starts_with("http://open.spotify.com/track/")
        {
            return Source::SpotifyTrack;
        }
        if path.starts_with("https://open.spotify.com/album/")
            || path.starts_with("http://open.spotify.com/album/")
        {
            return Source::SpotifyAlbum;
        }
        if path.starts_with("https://open.spotify.com/playlist/")
            || path.starts_with("http://open.spotify.com/playlist/")
        {
            return Source::SpotifyPlaylist;
        }

        if let Some(url_path) = downloader::tweets::x_url_path(path) {
            // Status URLs ({user}/status/{id}, i/web/status/{id}) on any X/Twitter host
            // are tweets; other x.com pages (home, search, profiles, etc.) go through
            // yt-dlp as Source::X.
            if url_path.contains("/status/") {
                return Source::Tweet;
            }
            if path.starts_with("https://x.com/") {
                return Source::X;
            }
        }

        if path.starts_with("https://instagram.com/")
            || path.starts_with("https://www.instagram.com/")
            || path.starts_with("http://instagram.com/")
            || path.starts_with("http://www.instagram.com/")
        {
            return Source::Instagram;
        }

        if path.starts_with("https://facebook.com/")
            || path.starts_with("https://www.facebook.com/")
            || path.starts_with("http://facebook.com/")
            || path.starts_with("http://www.facebook.com/")
            || path.starts_with("https://fb.watch/")
            || path.starts_with("http://fb.watch/")
        {
            return Source::Facebook;
        }

        if path.starts_with("https://tiktok.com/")
            || path.starts_with("https://www.tiktok.com/")
            || path.starts_with("http://tiktok.com/")
            || path.starts_with("http://www.tiktok.com/")
        {
            return Source::TikTok;
        }

        if path.starts_with("https://reddit.com/")
            || path.starts_with("https://www.reddit.com/")
            || path.starts_with("http://reddit.com/")
            || path.starts_with("http://www.reddit.com/")
            || path.starts_with("https://redd.it/")
            || path.starts_with("http://redd.it/")
        {
            return Source::Reddit;
        }

        if path.starts_with("https://snapchat.com/")
            || path.starts_with("https://www.snapchat.com/")
            || path.starts_with("http://snapchat.com/")
            || path.starts_with("http://www.snapchat.com/")
        {
            return Source::Snapchat;
        }
        // No platform matched — treat as a generic file URL
        return Source::Url;
    }
    if Path::new(path).exists() {
        return Source::Local;
    }
    Source::Other
}

/// Resolves `locator` to the canonical URL that yt-dlp should receive, or
/// returns `None` if the locator does not map to a yt-dlp-downloadable source
/// (e.g. tweet/thread shorthands, web pages, local files, playlists/channels).
///
/// Use this to gate the probe endpoint: only call `fetch_metadata` when this
/// returns `Some`.
pub fn locator_to_ytdlp_url(locator: &str) -> Option<String> {
    let source = determine_source(locator);
    match source {
        Source::YouTubeVideo
        | Source::YouTubeMusicTrack
        | Source::X
        | Source::Instagram
        | Source::Facebook
        | Source::TikTok
        | Source::Reddit
        | Source::Snapchat => Some(expand_shorthand_to_url(locator, &source)),
        _ => None,
    }
}

/// Returns the canonical URL for playlist/channel locators that yt-dlp can
/// expand with `--flat-playlist`, or `None` for non-playlist sources.
/// Intentionally separate from `locator_to_ytdlp_url`, which excludes playlists.
pub fn locator_to_playlist_url(locator: &str) -> Option<String> {
    let source = determine_source(locator);
    match source {
        Source::YouTubePlaylist
        | Source::YouTubeChannel
        | Source::YouTubeMusicPlaylist
        | Source::SpotifyAlbum
        | Source::SpotifyPlaylist => Some(expand_shorthand_to_url(locator, &source)),
        _ => None,
    }
}

/// Playlist sources whose items are always captured audio-only.
fn is_audio_playlist_source(source: &Source) -> bool {
    matches!(
        source,
        Source::YouTubeMusicPlaylist | Source::SpotifyAlbum | Source::SpotifyPlaylist
    )
}

/// Pre-capture probe of a URL from [`locator_to_playlist_url`]: per-item video
/// qualities for video playlists and channels; the fast flat listing for
/// audio-only playlists, whose items are always captured as audio.
pub fn probe_playlist(
    url: &str,
    cookies: &HashMap<String, String>,
) -> Result<downloader::ytdlp::PlaylistProbeResult> {
    if is_audio_playlist_source(&determine_source(url)) {
        downloader::ytdlp::probe_audio_playlist(url, cookies)
    } else {
        downloader::ytdlp::probe_playlist_qualities(url, cookies)
    }
}

pub(crate) fn move_temp_to_raw(
    conn: &rusqlite::Connection,
    file: &Path,
    _hash: &str,
    store_path: &Path,
) -> Result<()> {
    crate::ingest::ingest_file(conn, store_path, file, None)?;
    Ok(())
}

fn source_metadata(source: Source) -> (&'static str, &'static str, &'static str) {
    match source {
        Source::YouTubeVideo => ("youtube", "video", "video"),
        Source::YouTubePlaylist => ("youtube", "playlist", "container"),
        Source::YouTubeChannel => ("youtube", "channel", "container"),
        Source::YouTubeMusicTrack => ("youtube_music", "music", "audio"),
        Source::YouTubeMusicPlaylist => ("youtube_music", "playlist", "container"),
        Source::SpotifyTrack => ("spotify", "music", "audio"),
        Source::SpotifyAlbum => ("spotify", "album", "container"),
        Source::SpotifyPlaylist => ("spotify", "playlist", "container"),
        Source::X => ("x", "post", "video"),
        Source::Tweet => ("x", "tweet", "tweet_json"),
        Source::TweetThread => ("x", "tweet_thread", "tweet_json"),
        Source::TweetTrace => ("x", "tweet_trace", "tweet_json"),
        Source::Instagram => ("instagram", "post", "video"),
        Source::Facebook => ("facebook", "post", "video"),
        Source::TikTok => ("tiktok", "video", "video"),
        Source::Reddit => ("reddit", "post", "video"),
        Source::Snapchat => ("snapchat", "story", "video"),
        Source::Local => ("local", "file", "file"),
        Source::Url => ("web", "file", "file"),
        Source::WebPage => ("web", "page", "webpage"),
        Source::Other => ("other", "unknown", "unknown"),
    }
}

fn local_file_extension(path: &str) -> String {
    Path::new(path.trim_start_matches("file://"))
        .extension()
        .map_or(String::new(), |ext| format!(".{}", ext.to_string_lossy()))
}

/// Default `source_metadata_json` of a media entry.
fn locator_source_metadata(requested_locator: &str, canonical_locator: &str) -> String {
    json!({
        "requested_locator": requested_locator,
        "canonical_locator": canonical_locator
    })
    .to_string()
}

fn record_media_entry(
    conn: &rusqlite::Connection,
    store_path: &Path,
    user_id: i64,
    run: &database::ArchiveRun,
    item: &database::ArchiveRunItem,
    requested_locator: &str,
    canonical_locator: &str,
    source: Source,
    hash: &str,
    file_extension: &str,
    byte_size: i64,
    title: Option<String>,
    parent_entry_id: Option<i64>,
    root_entry_id: Option<i64>,
) -> Result<database::ArchivedEntry> {
    record_media_entry_with_metadata(
        conn,
        store_path,
        user_id,
        run,
        item,
        canonical_locator,
        source,
        hash,
        file_extension,
        byte_size,
        title,
        parent_entry_id,
        root_entry_id,
        locator_source_metadata(requested_locator, canonical_locator),
    )
}

pub(crate) fn record_media_entry_with_metadata(
    conn: &rusqlite::Connection,
    _store_path: &Path,
    user_id: i64,
    run: &database::ArchiveRun,
    item: &database::ArchiveRunItem,
    canonical_locator: &str,
    source: Source,
    hash: &str,
    _file_extension: &str,
    _byte_size: i64,
    title: Option<String>,
    parent_entry_id: Option<i64>,
    root_entry_id: Option<i64>,
    source_metadata_json: String,
) -> Result<database::ArchivedEntry> {
    debug_assert!(run.run_uid.starts_with("run_"));
    debug_assert!(item.item_uid.starts_with("item_"));
    let (source_kind, entity_kind, representation_kind) = source_metadata(source);
    let blob = database::get_blob_by_sha256(conn, hash)?.context("media was not ingested")?;
    let blob_id = database::blob_id_by_sha256(conn, hash)?.context("media was not ingested")?;
    let source_identity_id = database::upsert_source_identity(
        conn,
        source_kind,
        entity_kind,
        None,
        Some(canonical_locator),
        canonical_locator,
    )?;
    let entry = database::create_archived_entry(
        conn,
        &database::NewEntry {
            source_identity_id,
            archive_run_id: run.id,
            parent_entry_id,
            root_entry_id,
            created_by_user_id: user_id,
            owned_by_user_id: user_id,
            source_kind: source_kind.to_string(),
            entity_kind: entity_kind.to_string(),
            title,
            visibility: "private".to_string(),
            representation_kind: representation_kind.to_string(),
            source_metadata_json,
            display_metadata_json: None,
        },
    )?;
    database::add_entry_artifact(
        conn,
        &database::NewArtifact {
            entry_id: entry.id,
            artifact_role: "primary_media".to_string(),
            storage_area: "raw".to_string(),
            relpath: blob.raw_relpath,
            blob_id: Some(blob_id),
            logical_path: None,
            metadata_json: None,
        },
    )?;
    database::complete_archive_run_item(conn, item.id, entry.id)?;
    Ok(entry)
}

/// What to fetch for one SingleFile page capture.
pub(crate) struct WebPageFetch<'a> {
    /// URL handed to the browser (the mirror URL for a Freedium fetch).
    pub url: &'a str,
    pub cookies: &'a HashMap<String, String>,
    /// The fetch goes through the Freedium mirror: clean up its chrome and title suffix.
    pub freedium: bool,
    pub storage_seed: Option<downloader::singlefile::LocalStorageSeed<'a>>,
    pub collect_links: bool,
    pub timeout: Option<Duration>,
    pub guard: Option<crate::net_guard::BrowserGuard<'a>>,
}

/// A SingleFile snapshot staged under `temp/<timestamp>/`, ready for [`publish_web_page`].
pub(crate) struct StagedWebPage {
    pub timestamp: String,
    pub temp_html: PathBuf,
    pub html_hash: String,
    pub byte_size: i64,
    /// Page title, with the Freedium suffix already stripped.
    pub title: Option<String>,
    pub fonts: Vec<downloader::font_extractor::ExtractedFont>,
    pub media: Vec<downloader::page_media::ArchivedMedia>,
    /// `(hash, extension)` of the favicon staged next to the HTML.
    pub favicon: Option<(String, String)>,
    pub ublock_skipped: bool,
    pub cookie_ext_skipped: bool,
    pub links: Option<downloader::singlefile::CollectedLinks>,
}

/// Runs SingleFile and the post-processing every web-page capture shares
/// (font/media archiving when `archive_id` is known, title extraction). Removes
/// `temp/<timestamp>` on failure.
pub(crate) fn stage_web_page(
    conn: &rusqlite::Connection,
    store_path: &Path,
    archive_id: Option<&str>,
    timestamp: &str,
    fetch: WebPageFetch<'_>,
    config: &CaptureConfig,
) -> Result<StagedWebPage> {
    let staged = stage_web_page_inner(conn, store_path, archive_id, timestamp, fetch, config);
    if staged.is_err() {
        let _ = fs::remove_dir_all(crate::spool::spool_path(store_path).join(timestamp));
    }
    staged
}

fn stage_web_page_inner(
    conn: &rusqlite::Connection,
    store_path: &Path,
    archive_id: Option<&str>,
    timestamp: &str,
    fetch: WebPageFetch<'_>,
    config: &CaptureConfig,
) -> Result<StagedWebPage> {
    let result = downloader::singlefile::save(
        fetch.url,
        store_path,
        timestamp,
        fetch.cookies,
        config.ublock_enabled,
        config.cookie_ext_enabled,
        config.reader_mode,
        config.modal_closer_enabled,
        fetch.freedium,
        fetch.storage_seed,
        fetch.collect_links,
        fetch.timeout,
        fetch.guard,
    )?;
    let temp_html = crate::spool::spool_path(store_path)
        .join(timestamp)
        .join(format!("{timestamp}.html"));

    // Font extraction: rewrite the HTML in-place before hashing.
    // Only runs when archive_id is known (server context). CLI passes
    // None and keeps fonts embedded — no behaviour change for CLI.
    let (fonts, html_title) = if let Some(aid) = archive_id {
        let content = fs::read_to_string(&temp_html)
            .with_context(|| format!("failed to read {}", temp_html.display()))?;
        let (rewritten, fonts) = match downloader::font_extractor::extract_and_rewrite(
            conn, &content, store_path, aid,
        ) {
            Ok(extracted) => extracted,
            Err(e) => {
                eprintln!(
                    "warn: failed to extract page fonts for {}: {e:#}",
                    fetch.url
                );
                (content, vec![])
            }
        };
        // Extract from the rewritten snapshot that will be stored.
        let title = downloader::singlefile::extract_html_title_str(&rewritten);
        fs::write(&temp_html, rewritten.as_bytes())
            .with_context(|| "failed to write rewritten HTML")?;
        (fonts, title)
    } else {
        (vec![], result.title)
    };
    let media_result = if let Some(aid) = archive_id {
        downloader::page_media::archive_page_media(
            conn,
            &temp_html,
            store_path,
            aid,
            timestamp,
            fetch.cookies,
            fetch.guard,
        )
    } else {
        downloader::page_media::restore_live_page_media(&temp_html).map(|()| vec![])
    };
    let media = match media_result {
        Ok(media) => media,
        Err(e) => {
            eprintln!(
                "warn: failed to archive page media for {}: {e:#}",
                fetch.url
            );
            vec![]
        }
    };
    // Media rewriting must finish before measuring the primary HTML blob.
    let html_hash = crate::hash::hash_file(&temp_html)?;
    let byte_size = fs::metadata(&temp_html)
        .with_context(|| format!("failed to stat {}", temp_html.display()))?
        .len() as i64;

    // Strip mirror branding from the title when fetched via Freedium.
    let title = if fetch.freedium {
        html_title.as_deref().map(|t| {
            t.trim_end_matches(" - Freedium")
                .trim_end_matches(" \u{2014} Freedium")
                .trim()
                .to_string()
        })
    } else {
        html_title
    };

    Ok(StagedWebPage {
        timestamp: timestamp.to_string(),
        temp_html,
        html_hash,
        byte_size,
        title,
        fonts,
        media,
        favicon: result.favicon_hash.zip(result.favicon_ext),
        ublock_skipped: result.ublock_skipped,
        cookie_ext_skipped: result.cookie_ext_skipped,
        links: result.links,
    })
}

/// Moves a staged page into `raw/` and records its entry with the favicon
/// and font/media artifacts. Always removes the staging directory. Returns the
/// entry and the favicon's `(relpath, blob_id)` when one was stored.
pub(crate) fn record_web_page(
    conn: &rusqlite::Connection,
    store_path: &Path,
    user_id: i64,
    run: &database::ArchiveRun,
    item: &database::ArchiveRunItem,
    requested_locator: &str,
    canonical_locator: &str,
    staged: StagedWebPage,
    parent_entry_id: Option<i64>,
    source_metadata_json: String,
) -> Result<(database::ArchivedEntry, Option<(String, i64)>)> {
    let page = publish_web_page(conn, store_path, staged, &mut || Ok(()))?;
    let favicon = page.favicon.clone();
    let entry = commit_web_page_db(
        conn,
        user_id,
        run,
        item,
        requested_locator,
        canonical_locator,
        page,
        parent_entry_id,
        source_metadata_json,
    )?;
    Ok((entry, favicon))
}

/// A staged page whose HTML and favicon blobs are published in `raw/`, ready for
/// [`commit_web_page_db`].
pub(crate) struct PublishedWebPage {
    pub html_hash: String,
    pub byte_size: i64,
    pub title: Option<String>,
    pub fonts: Vec<downloader::font_extractor::ExtractedFont>,
    pub media: Vec<downloader::page_media::ArchivedMedia>,
    /// `(relpath, blob_id)` of the favicon, when one was stored.
    pub favicon: Option<(String, i64)>,
}

/// Publishes the staged HTML and favicon into `raw/`, each in its own short ingest
/// transaction preceded by `before_publish` (a crawl's lease check). Always removes
/// the staging directory.
pub(crate) fn publish_web_page(
    conn: &rusqlite::Connection,
    store_path: &Path,
    staged: StagedWebPage,
    before_publish: &mut dyn FnMut() -> Result<()>,
) -> Result<PublishedWebPage> {
    let temp_dir = crate::spool::spool_path(store_path).join(&staged.timestamp);
    let moved = (|| -> Result<Option<(String, i64)>> {
        before_publish()?;
        crate::ingest::ingest_file(conn, store_path, &staged.temp_html, Some("text/html"))?;
        // The favicon is supplementary: only a failed lease check is an error.
        let Some((_, fav_ext)) = staged.favicon.as_ref() else {
            return Ok(None);
        };
        let fav_temp = temp_dir.join(format!("{}.favicon{fav_ext}", staged.timestamp));
        if !fav_temp.exists() {
            return Ok(None);
        }
        before_publish()?;
        Ok(
            crate::ingest::ingest_file(conn, store_path, &fav_temp, None)
                .ok()
                .map(|blob| (blob.raw_relpath, blob.blob_id)),
        )
    })();
    let _ = fs::remove_dir_all(&temp_dir);
    Ok(PublishedWebPage {
        favicon: moved?,
        html_hash: staged.html_hash,
        byte_size: staged.byte_size,
        title: staged.title,
        fonts: staged.fonts,
        media: staged.media,
    })
}

/// Runs `insert` inside a savepoint and swallows its error, so an optional artifact
/// row can never leave a failed statement inside the caller's transaction.
fn optional_artifact(conn: &rusqlite::Connection, insert: impl FnOnce() -> Result<()>) {
    if conn.execute_batch("SAVEPOINT optional_artifact").is_err() {
        return;
    }
    let ok = insert().is_ok();
    let _ = conn.execute_batch(if ok {
        "RELEASE optional_artifact"
    } else {
        "ROLLBACK TO optional_artifact; RELEASE optional_artifact"
    });
}

/// Records a published page's entry, artifacts and run item. Pure SQL: safe inside a
/// caller's transaction (blobs must already be published).
pub(crate) fn commit_web_page_db(
    conn: &rusqlite::Connection,
    user_id: i64,
    run: &database::ArchiveRun,
    item: &database::ArchiveRunItem,
    requested_locator: &str,
    canonical_locator: &str,
    page: PublishedWebPage,
    parent_entry_id: Option<i64>,
    source_metadata_json: String,
) -> Result<database::ArchivedEntry> {
    let entry = record_media_entry_with_metadata(
        conn,
        Path::new(""),
        user_id,
        run,
        item,
        canonical_locator,
        Source::WebPage,
        &page.html_hash,
        ".html",
        page.byte_size,
        page.title,
        parent_entry_id,
        parent_entry_id,
        source_metadata_json,
    )
    .with_context(|| format!("failed to record web page {requested_locator}"))?;

    if let Some((fav_relpath, fav_blob_id)) = &page.favicon {
        optional_artifact(conn, || {
            database::add_entry_artifact(
                conn,
                &database::NewArtifact {
                    entry_id: entry.id,
                    artifact_role: "favicon".to_string(),
                    storage_area: "raw".to_string(),
                    relpath: fav_relpath.clone(),
                    blob_id: Some(*fav_blob_id),
                    logical_path: None,
                    metadata_json: None,
                },
            )
            .map(drop)
        });
    }

    // Register each extracted font as a deduplicated blob + artifact.
    for font in page.fonts {
        if let Some((blob_id, blob)) = database::blob_by_relpath(conn, &font.raw_relpath)? {
            optional_artifact(conn, || {
                database::add_entry_artifact(
                    conn,
                    &database::NewArtifact {
                        entry_id: entry.id,
                        artifact_role: "font".to_string(),
                        storage_area: "raw".to_string(),
                        relpath: blob.raw_relpath,
                        blob_id: Some(blob_id),
                        logical_path: None,
                        metadata_json: None,
                    },
                )
                .map(drop)
            });
        }
    }

    // Register archived page media so blob access follows entry visibility.
    for media in page.media {
        let (blob_id, blob) = database::blob_by_relpath(conn, &media.raw_relpath)?
            .context("page media was not ingested")?;
        database::add_entry_artifact(
            conn,
            &database::NewArtifact {
                entry_id: entry.id,
                artifact_role: "page_media".to_string(),
                storage_area: "raw".to_string(),
                relpath: blob.raw_relpath,
                blob_id: Some(blob_id),
                logical_path: None,
                metadata_json: None,
            },
        )?;
    }

    // Store how many bytes this entry gets "for free" from earlier entries.
    database::refresh_entry_cached_bytes(conn, entry.id)?;
    Ok(entry)
}

/// Creates a playlist/channel container entry with no blob and no primary-media artifact.
/// Calls `complete_archive_run_item` on the provided item.
fn record_container_entry(
    conn: &rusqlite::Connection,
    _store_path: &Path,
    user_id: i64,
    run: &database::ArchiveRun,
    item: &database::ArchiveRunItem,
    requested_locator: &str,
    canonical_locator: &str,
    source: Source,
    title: Option<String>,
    playlist_id: &str,
    uploader: Option<&str>,
) -> Result<database::ArchivedEntry> {
    let (source_kind, entity_kind, representation_kind) = source_metadata(source);
    let source_identity_id = database::upsert_source_identity(
        conn,
        source_kind,
        entity_kind,
        Some(playlist_id),
        Some(canonical_locator),
        canonical_locator,
    )?;
    let entry = database::create_archived_entry(
        conn,
        &database::NewEntry {
            source_identity_id,
            archive_run_id: run.id,
            parent_entry_id: None,
            root_entry_id: None,
            created_by_user_id: user_id,
            owned_by_user_id: user_id,
            source_kind: source_kind.to_string(),
            entity_kind: entity_kind.to_string(),
            title,
            visibility: "private".to_string(),
            representation_kind: representation_kind.to_string(),
            source_metadata_json: json!({
                "requested_locator": requested_locator,
                "canonical_locator": canonical_locator,
                "playlist_id": playlist_id,
                "uploader": uploader,
            })
            .to_string(),
            display_metadata_json: None,
        },
    )?;
    database::complete_archive_run_item(conn, item.id, entry.id)?;
    Ok(entry)
}

/// Extracts PlatformMetadata from a tweet JSON string.
/// `title` is the X Article title when the status is an Article.
/// Returns Default on any parse failure.
#[derive(serde::Deserialize)]
struct TweetJsonMetadata<'a> {
    #[serde(borrow)]
    author: Option<TweetAuthorMetadata<'a>>,
    #[serde(borrow)]
    full_text: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    article: Option<TweetArticleMetadata<'a>>,
}

#[derive(serde::Deserialize)]
struct TweetAuthorMetadata<'a> {
    #[serde(borrow)]
    screen_name: Option<std::borrow::Cow<'a, str>>,
}

#[derive(serde::Deserialize)]
struct TweetArticleMetadata<'a> {
    #[serde(borrow)]
    title: Option<std::borrow::Cow<'a, str>>,
}

fn tweet_metadata_from_json(json_str: &str) -> PlatformMetadata {
    let Ok(v) = serde_json::from_str::<TweetJsonMetadata>(json_str) else {
        return PlatformMetadata::default();
    };

    let screen_name = v
        .author
        .and_then(|a| a.screen_name)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let full_text = v
        .full_text
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let article_title = v
        .article
        .and_then(|a| a.title)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    PlatformMetadata {
        author: screen_name,
        title: article_title,
        caption: full_text,
        ..Default::default()
    }
}

/// Registers all tweet JSON files and their media blobs as entry_artifacts.
/// Called by both record_tweet_entry (new captures) and perform_rearchive (re-captures).
/// `tweet_json_relpaths` contains the canonical `raw/` paths returned by ingest.
fn register_tweet_artifacts(
    conn: &rusqlite::Connection,
    reader: &dyn crate::blob_reader::BlobReader,
    entry_id: i64,
    tweet_json_relpaths: &[String],
    primary_json: Option<(&str, &str)>,
) -> Result<()> {
    let mut blob_cache: HashMap<String, i64> = HashMap::new();
    for relpath in tweet_json_relpaths {
        let json_str = if let Some((p_rel, p_str)) = primary_json {
            if p_rel == relpath {
                std::borrow::Cow::Borrowed(p_str)
            } else {
                let json_blob = reader.materialize(relpath)?;
                let json_path = json_blob.path();
                std::borrow::Cow::Owned(fs::read_to_string(json_path).with_context(|| {
                    format!(
                        "failed to read tweet JSON for artifact registration: {}",
                        json_path.display()
                    )
                })?)
            }
        } else {
            let json_blob = reader.materialize(relpath)?;
            let json_path = json_blob.path();
            std::borrow::Cow::Owned(fs::read_to_string(json_path).with_context(|| {
                format!(
                    "failed to read tweet JSON for artifact registration: {}",
                    json_path.display()
                )
            })?)
        };
        let (json_blob_id, json_blob) =
            database::blob_by_relpath(conn, relpath)?.context("tweet JSON was not ingested")?;
        database::touch_ingested_blob(conn, json_blob_id)?;
        let value: serde_json::Value = serde_json::from_str(&json_str)?;
        let tweet_id = value["id"]
            .as_str()
            .or_else(|| value["id_str"].as_str())
            .map(str::to_string)
            .or_else(|| value["id"].as_u64().map(|id| id.to_string()))
            .context("tweet JSON has no status id")?;
        database::add_entry_artifact(
            conn,
            &database::NewArtifact {
                entry_id,
                artifact_role: "raw_tweet_json".to_string(),
                storage_area: "raw".to_string(),
                relpath: json_blob.raw_relpath,
                blob_id: Some(json_blob_id),
                logical_path: Some(format!("tweet-{tweet_id}.json")),
                metadata_json: None,
            },
        )?;
        for (role, raw_relpath) in tweet_raw_artifacts(&json_str)? {
            let blob_id = if let Some(&id) = blob_cache.get(&raw_relpath) {
                id
            } else {
                let id = match database::blob_by_relpath(conn, &raw_relpath)? {
                    Some((id, _)) => id,
                    None => {
                        database::placement::blob_row_for_artifact_relpath(conn, &raw_relpath)?
                            .context("tweet asset was not ingested")?
                            .id
                    }
                };
                blob_cache.insert(raw_relpath.clone(), id);
                id
            };
            database::touch_ingested_blob(conn, blob_id)?;
            database::add_entry_artifact(
                conn,
                &database::NewArtifact {
                    entry_id,
                    artifact_role: role,
                    storage_area: "raw".to_string(),
                    relpath: raw_relpath,
                    blob_id: Some(blob_id),
                    logical_path: None,
                    metadata_json: None,
                },
            )?;
        }
    }
    Ok(())
}

fn record_tweet_entry(
    conn: &rusqlite::Connection,
    reader: &dyn crate::blob_reader::BlobReader,
    user_id: i64,
    run: &database::ArchiveRun,
    item: &database::ArchiveRunItem,
    requested_locator: &str,
    source: Source,
    tweet_id: &str,
    tweet_json_relpaths: &[String],
    trace: Option<&downloader::tweets::TraceSummary>,
) -> Result<database::ArchivedEntry> {
    debug_assert!(run.run_uid.starts_with("run_"));
    debug_assert!(item.item_uid.starts_with("item_"));
    let (source_kind, entity_kind, representation_kind) = source_metadata(source);
    let canonical_locator = format!("https://x.com/i/status/{tweet_id}");
    let source_identity_id = database::upsert_source_identity(
        conn,
        source_kind,
        entity_kind,
        Some(tweet_id),
        Some(&canonical_locator),
        &canonical_locator,
    )?;
    // Read the primary tweet JSON to extract title before entry creation.
    let (tweet_json_relpath, tweet_json) = tweet_json_relpaths
        .iter()
        .find_map(|relpath| {
            let blob = reader.materialize(relpath).ok()?;
            let text = fs::read_to_string(blob.path()).ok()?;
            let json = serde_json::from_str::<serde_json::Value>(&text).ok()?;
            let is_root = json["id"].as_str().or_else(|| json["id_str"].as_str()) == Some(tweet_id)
                || json["id"]
                    .as_u64()
                    .is_some_and(|id| id.to_string() == tweet_id);
            is_root.then_some((relpath, text))
        })
        .context("root tweet JSON was not captured")?;
    let tweet_meta = tweet_metadata_from_json(&tweet_json);
    let tweet_title = generate_entry_title(source, &tweet_meta);

    let entry = database::create_archived_entry(
        conn,
        &database::NewEntry {
            source_identity_id,
            archive_run_id: run.id,
            parent_entry_id: None,
            root_entry_id: None,
            created_by_user_id: user_id,
            owned_by_user_id: user_id,
            source_kind: source_kind.to_string(),
            entity_kind: entity_kind.to_string(),
            title: Some(tweet_title),
            visibility: "private".to_string(),
            representation_kind: representation_kind.to_string(),
            source_metadata_json: {
                let mut source_meta = json!({
                    "tweet_id": tweet_id,
                    "requested_locator": requested_locator
                });
                if let Some(trace) = trace {
                    source_meta["trace"] = serde_json::to_value(trace)?;
                }
                source_meta.to_string()
            },
            display_metadata_json: None,
        },
    )?;

    // Register all tweet JSONs and their blobs.
    register_tweet_artifacts(
        conn,
        reader,
        entry.id,
        tweet_json_relpaths,
        Some((tweet_json_relpath, &tweet_json)),
    )?;

    database::complete_archive_run_item(conn, item.id, entry.id)?;
    Ok(entry)
}

/// Rewrites legacy bare-link titles of X Article tweet entries to
/// "<article title> — @handle". Idempotent and safe to run on every start:
/// a row is only rewritten while its title still byte-equals the legacy title
/// recomputed from its raw JSON (so user renames are never touched), and the
/// write is compare-and-set. Rows with missing/unreadable raw JSON are skipped
/// with a `warn:` line and retried next run. Returns the number of rows changed.
pub fn backfill_x_article_titles(
    paths: &archive::ArchivePaths,
    reader: &dyn crate::blob_reader::BlobReader,
) -> Result<usize> {
    let conn = database::open_or_initialize(&paths.archive_path)?;
    let mut count = 0;
    for c in database::list_bare_link_tweet_titles(&conn)? {
        let Ok(source_meta) = serde_json::from_str::<serde_json::Value>(&c.source_metadata_json)
        else {
            continue;
        };
        let Some(tweet_id) = source_meta.get("tweet_id").and_then(|v| v.as_str()) else {
            continue;
        };
        if tweet_id.is_empty() || !tweet_id.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Some(relpath) = database::tweet_artifact_relpath(&conn, c.id, tweet_id)? else {
            continue;
        };
        let json = match reader
            .materialize(&relpath)
            .and_then(|blob| fs::read_to_string(blob.path()).map_err(Into::into))
        {
            Ok(json) => json,
            Err(e) => {
                eprintln!(
                    "warn: X Article title backfill: skipping entry {}: {e}",
                    c.id
                );
                continue;
            }
        };
        let meta = tweet_metadata_from_json(&json);
        if meta.title.is_none() {
            continue;
        }
        let bare_link = meta.caption.as_deref().map(str::trim).is_some_and(|t| {
            !t.chars().any(char::is_whitespace)
                && (t.starts_with("https://") || t.starts_with("http://"))
        });
        if !bare_link {
            continue;
        }
        let legacy = generate_entry_title(
            Source::Tweet,
            &PlatformMetadata {
                title: None,
                ..meta.clone()
            },
        );
        if c.title != legacy {
            continue;
        }
        let new_title = generate_entry_title(Source::Tweet, &meta);
        if new_title == legacy {
            continue;
        }
        if database::replace_entry_title_if_unchanged(&conn, c.id, &legacy, &new_title)? {
            count += 1;
        }
    }
    Ok(count)
}

fn tweet_raw_artifacts(tweet_json: &str) -> Result<Vec<(String, String)>> {
    if !tweet_json.contains("\"raw/") {
        return Ok(Vec::new());
    }
    static REGEX: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#""(avatar_local_path|local_path)"\s*:\s*"([^"\n]+)""#).unwrap()
    });
    let mut seen = HashSet::new();
    let mut artifacts = Vec::new();

    for captures in REGEX.captures_iter(tweet_json) {
        let relpath = captures[2].to_string();
        if !relpath.starts_with("raw/") || !seen.insert(relpath.clone()) {
            continue;
        }

        let role = if &captures[1] == "avatar_local_path" {
            "avatar"
        } else {
            "media"
        };
        artifacts.push((role.to_string(), relpath));
    }

    Ok(artifacts)
}

/// Marks the run and item as failed in the database, returns the error.
/// Call sites: `return Err(fail_run(&conn, &run, &item, "message"));`
pub(crate) fn fail_run(
    conn: &rusqlite::Connection,
    run: &database::ArchiveRun,
    item: &database::ArchiveRunItem,
    message: &str,
) -> anyhow::Error {
    let _ = database::fail_archive_run_item(conn, item.id, message);
    let _ = database::fail_archive_run(conn, run.id, message);
    anyhow::anyhow!("{}", message)
}

/// Records `run_uid` on the capture job (if any) the moment the run exists. Best effort: a
/// failure must never fail the capture itself, it only delays the link until the job ends.
fn link_job_to_run(conn: &rusqlite::Connection, job_uid: Option<&str>, run_uid: &str) {
    if let Some(job_uid) = job_uid
        && let Err(e) = database::link_capture_job_run(conn, job_uid, run_uid)
    {
        eprintln!("warn: could not link capture job {job_uid} to run {run_uid}: {e:#}");
    }
}

pub fn perform_capture(
    archive_paths: &ArchivePaths,
    reader: &dyn crate::blob_reader::BlobReader,
    locator: &str,
    archive_id: Option<&str>,
    quality: Option<&str>,
    config: &CaptureConfig,
) -> Result<CaptureResult> {
    let note = crate::entry_note::normalize(config.note.as_deref())?;
    let result =
        perform_capture_inner(archive_paths, reader, locator, archive_id, quality, config)?;
    if let Some(note_text) = note.as_deref()
        && let Err(e) = database::open_or_initialize(&archive_paths.archive_path)
            .and_then(|conn| database::set_run_root_entry_notes(&conn, &result.run_uid, note_text))
    {
        eprintln!(
            "warn: failed to set capture note for run {}: {e:#}",
            result.run_uid
        );
    }
    Ok(result)
}

fn perform_capture_inner(
    archive_paths: &ArchivePaths,
    reader: &dyn crate::blob_reader::BlobReader,
    locator: &str,
    archive_id: Option<&str>,
    quality: Option<&str>,
    config: &CaptureConfig,
) -> Result<CaptureResult> {
    if let Some(options) = &config.crawl {
        return crate::crawl::perform_crawl(
            archive_paths,
            reader,
            locator,
            archive_id,
            config,
            options,
        );
    }
    let timestamp = new_capture_timestamp();
    let store_path = &archive_paths.store_path;
    let _cleanup = crate::spool::CleanupDir(crate::spool::spool_path(store_path).join(&timestamp));

    let mut conn = database::open_or_initialize(&archive_paths.archive_path)?;
    let user_id = database::ensure_default_user(&conn)?;

    let mut source = determine_source(locator);

    // Expand shorthands to the canonical URL for cookie matching.
    let canonical_url = expand_shorthand_to_url(locator, &source);
    // Filter the browser session to this locator (defensive re-check even though
    // the server validates applicability before creating the job).
    let session = config
        .browser_session
        .as_ref()
        .filter(|s| s.applies_to(locator));
    let cookies = crate::browser_session::merge_cookies(
        resolve_cookies_for_url(&config.cookie_rules, &canonical_url),
        session,
    );

    // Create the run record before probing so every attempt — including
    // probe failures — is visible in /runs with a proper status and error.
    let run = database::create_archive_run(&conn, user_id, 1)?;
    link_job_to_run(&conn, config.job_uid.as_deref(), &run.run_uid);

    // For generic http/https URLs, probe Content-Type to decide whether to
    // treat the URL as a raw file download or an HTML page for SingleFile.
    let mut probed_file_response = None;
    if source == Source::Url {
        match downloader::http::probe_url(locator, &cookies) {
            Ok(probe) if probe.kind == downloader::http::UrlKind::Html => source = Source::WebPage,
            Ok(probe) => probed_file_response = probe.file_response,
            Err(e) => {
                // Probe failed (e.g. Cloudflare JS challenge, 403, network
                // issue). Fall back to treating the URL as an HTML page so
                // that the SingleFile/Chromium path can try — a real browser
                // can pass bot challenges that a plain HTTP client cannot.
                eprintln!("warn: probe failed for {locator}, assuming HTML: {e}");
                source = Source::WebPage;
            }
        }
    }

    let (source_kind, entity_kind, _) = source_metadata(source);

    let item = database::create_archive_run_item(
        &conn,
        run.id,
        None,
        0,
        locator,
        None,
        source_kind,
        entity_kind,
    )?;

    // Sources: Other (not yet implemented)
    if source == Source::Other {
        return Err(fail_run(
            &conn,
            &run,
            &item,
            "Archiving from this source is not yet implemented.",
        ));
    }

    // Sources: YouTube playlists, YouTube channels, YouTube Music playlists,
    // Spotify albums, Spotify playlists — probe via yt-dlp flat-playlist,
    // create a root container entry, then download each track as a child entry.
    // `run` and `item` are already created above; `item` acts as the container item.
    if matches!(
        source,
        Source::YouTubePlaylist
            | Source::YouTubeChannel
            | Source::YouTubeMusicPlaylist
            | Source::SpotifyAlbum
            | Source::SpotifyPlaylist
    ) {
        // `canonical_url` already holds the expanded URL (same value as `path` later).
        let playlist_info = match downloader::ytdlp::fetch_playlist_info(&canonical_url, &cookies) {
            Ok(info) => info,
            Err(e) => {
                return Err(fail_run(
                    &conn,
                    &run,
                    &item,
                    &format!("Failed to fetch playlist info: {e:#}"),
                ));
            }
        };

        let container_title = playlist_info.title.clone().or_else(|| {
            playlist_info
                .uploader
                .clone()
                .map(|u| format!("{u} (channel)"))
        });

        // Sync mode: reuse an existing container so we don't create a duplicate
        // root entry on every sync run. Non-sync always creates a fresh container.
        let (container_id, already_archived) = if config.sync {
            match archive::find_container_entry_id_by_canonical_url(&conn, &canonical_url) {
                Err(e) => {
                    return Err(fail_run(
                        &conn,
                        &run,
                        &item,
                        &format!("Failed to query existing container: {e:#}"),
                    ));
                }
                Ok(Some(existing_id)) => {
                    // Container already exists — mark the run item done pointing at it;
                    // don't call record_container_entry (that would create a duplicate).
                    if let Err(e) = database::complete_archive_run_item(&conn, item.id, existing_id)
                    {
                        return Err(fail_run(
                            &conn,
                            &run,
                            &item,
                            &format!("Failed to complete run item for existing container: {e:#}"),
                        ));
                    }
                    let archived =
                        match archive::get_archived_playlist_child_urls(&conn, &canonical_url) {
                            Ok(set) => set,
                            Err(e) => {
                                return Err(fail_run(
                                    &conn,
                                    &run,
                                    &item,
                                    &format!("Failed to query archived playlist children: {e:#}"),
                                ));
                            }
                        };
                    (existing_id, archived)
                }
                Ok(None) => {
                    // First sync run for this playlist — create the container normally.
                    let e = match record_container_entry(
                        &conn,
                        store_path,
                        user_id,
                        &run,
                        &item,
                        locator,
                        &canonical_url,
                        source,
                        container_title,
                        &playlist_info.playlist_id,
                        playlist_info.uploader.as_deref(),
                    ) {
                        Ok(e) => e,
                        Err(e) => {
                            return Err(fail_run(
                                &conn,
                                &run,
                                &item,
                                &format!("Failed to create container entry: {e:#}"),
                            ));
                        }
                    };
                    (e.id, std::collections::HashSet::new())
                }
            }
        } else {
            let e = match record_container_entry(
                &conn,
                store_path,
                user_id,
                &run,
                &item,
                locator,
                &canonical_url,
                source,
                container_title,
                &playlist_info.playlist_id,
                playlist_info.uploader.as_deref(),
            ) {
                Ok(e) => e,
                Err(e) => {
                    return Err(fail_run(
                        &conn,
                        &run,
                        &item,
                        &format!("Failed to create container entry: {e:#}"),
                    ));
                }
            };
            (e.id, std::collections::HashSet::new())
        };

        let is_audio = is_audio_playlist_source(&source);
        let child_quality: Option<&str> = if is_audio { Some("audio") } else { quality };
        let child_entity_kind = if is_audio { "music" } else { "video" };

        for (ordinal, playlist_item) in playlist_info.items.iter().enumerate() {
            // Sync: skip items already archived — no run item created, so
            // refresh_run_counters sees only newly-attempted items.
            if config.sync && already_archived.contains(&playlist_item.url) {
                continue;
            }
            // Per-item exclusion: when per_item_quality is non-empty (frontend
            // probe ran and the user confirmed the item list), only download
            // items whose ID appears in the map. IDs absent from a non-empty
            // map were removed by the user via the delete button before submit.
            if !config.per_item_quality.is_empty()
                && !config.per_item_quality.contains_key(&playlist_item.id)
            {
                continue;
            }

            let child_timestamp = format!(
                "{}-{}",
                Local::now().format("%Y-%m-%dT%H-%M-%S%.3f"),
                Uuid::new_v4().simple(),
            );
            let _child_cleanup = crate::spool::CleanupDir(
                crate::spool::spool_path(store_path).join(&child_timestamp),
            );

            let child_item = match database::create_archive_run_item(
                &conn,
                run.id,
                Some(item.id),
                ordinal as i64,
                &playlist_item.url,
                Some(&playlist_item.url),
                source_kind,
                child_entity_kind,
            ) {
                Ok(i) => i,
                Err(e) => {
                    eprintln!(
                        "warn: playlist item {} create_run_item failed: {e:#}",
                        playlist_item.url
                    );
                    continue;
                }
            };

            // Fetch metadata for the child title (best-effort).
            let child_meta_json = downloader::ytdlp::fetch_metadata(&playlist_item.url, &cookies);
            let child_title: Option<String> = match &child_meta_json {
                Some(json) => {
                    let meta = downloader::metadata::extract_from_ytdlp_json(json);
                    Some(generate_entry_title(
                        match source {
                            Source::SpotifyAlbum | Source::SpotifyPlaylist => Source::SpotifyTrack,
                            _ if is_audio => Source::YouTubeMusicTrack,
                            _ => Source::YouTubeVideo,
                        },
                        &meta,
                    ))
                }
                None => playlist_item.title.clone(),
            };

            // Per-item quality override keyed by yt-dlp video ID; fall back to
            // playlist-level quality. YTM playlists are always audio-only —
            // per_item_quality overrides are ignored so the audio-only guarantee
            // cannot be bypassed by a caller sending e.g. "best".
            let effective_child_quality: Option<&str> = if is_audio {
                Some("audio")
            } else {
                config
                    .per_item_quality
                    .get(&playlist_item.id)
                    .map(String::as_str)
                    .or(child_quality)
            };

            let child_source = match source {
                Source::SpotifyAlbum | Source::SpotifyPlaylist => Source::SpotifyTrack,
                _ if is_audio => Source::YouTubeMusicTrack,
                _ => Source::YouTubeVideo,
            };
            let child_subtitle_request =
                subtitle_request_for(child_source, config, child_meta_json.as_deref());

            // Download the media.
            match downloader::ytdlp::download(
                playlist_item.url.clone(),
                store_path,
                &child_timestamp,
                effective_child_quality,
                child_subtitle_request.as_ref(),
                &cookies,
            ) {
                Ok(dl) => {
                    let hash = dl.hash;
                    let file_extension = dl.extension;
                    let temp_file = crate::spool::spool_path(store_path)
                        .join(&child_timestamp)
                        .join(format!("{child_timestamp}{file_extension}"));
                    let byte_size = match fs::metadata(&temp_file) {
                        Ok(m) => m.len() as i64,
                        Err(e) => {
                            eprintln!("warn: stat child temp file: {e:#}");
                            let _ = database::fail_archive_run_item(
                                &conn,
                                child_item.id,
                                &format!("failed to stat downloaded file: {e:#}"),
                            );
                            continue;
                        }
                    };
                    if let Err(e) = move_temp_to_raw(&conn, &temp_file, &hash, store_path) {
                        eprintln!("warn: move_temp_to_raw child: {e:#}");
                        let _ = database::fail_archive_run_item(
                            &conn,
                            child_item.id,
                            &format!("failed to move downloaded file: {e:#}"),
                        );
                        continue;
                    }
                    let archived_subtitles =
                        subtitles::archive_staged_subtitles(&conn, store_path, dl.subtitles);
                    let _ = fs::remove_dir_all(
                        crate::spool::spool_path(store_path).join(&child_timestamp),
                    );

                    match record_media_entry(
                        &conn,
                        store_path,
                        user_id,
                        &run,
                        &child_item,
                        &playlist_item.url,
                        &playlist_item.url,
                        child_source,
                        &hash,
                        &file_extension,
                        byte_size,
                        child_title,
                        Some(container_id),
                        Some(container_id),
                    ) {
                        Ok(child_entry) => {
                            if let Err(e) = subtitles::register_subtitle_artifacts(
                                &conn,
                                store_path,
                                child_entry.id,
                                &archived_subtitles,
                                subtitles::SUBTITLE_ORIGIN_CAPTURE,
                            ) {
                                eprintln!(
                                    "warn: register subtitles for {}: {e:#}",
                                    playlist_item.url
                                );
                            }
                            let _ = database::refresh_entry_cached_bytes(&conn, child_entry.id);
                        }
                        Err(e) => {
                            eprintln!("warn: record child entry: {e:#}");
                            let _ = database::fail_archive_run_item(
                                &conn,
                                child_item.id,
                                &format!("failed to record entry: {e:#}"),
                            );
                        }
                    }
                }
                Err(e) => {
                    let _ = fs::remove_dir_all(
                        crate::spool::spool_path(store_path).join(&child_timestamp),
                    );
                    eprintln!(
                        "warn: yt-dlp child download failed for {}: {e:#}",
                        playlist_item.url
                    );
                    let _ = database::fail_archive_run_item(
                        &conn,
                        child_item.id,
                        &format!("yt-dlp download failed: {e:#}"),
                    );
                }
            }
        }

        database::refresh_entry_cached_bytes(&conn, container_id)?;
        database::finish_archive_run(&conn, run.id)?;

        let run_status: String = conn
            .query_row(
                "SELECT status FROM archive_runs WHERE id = ?1",
                [run.id],
                |row| row.get(0),
            )
            .unwrap_or_else(|_| "completed".to_string());
        let completed_child_count: i64 =
            database::get_run_completed_child_count(&conn, run.id).unwrap_or(0);

        return Ok(CaptureResult {
            run_uid: run.run_uid.clone(),
            status: run_status,
            completed_child_count,
            ublock_skipped: false,
            cookie_ext_skipped: false,
        });
    }

    // Source: generic HTTP/S file URL
    if source == Source::Url {
        let download = if let Some(response) = probed_file_response {
            downloader::http::download_response(response, locator, store_path, &timestamp)
        } else {
            downloader::http::download(locator, store_path, &timestamp, &cookies)
        };
        match download {
            Ok((hash, file_extension, title_hint)) => {
                let temp_file = crate::spool::spool_path(store_path)
                    .join(&timestamp)
                    .join(format!("{timestamp}{file_extension}"));
                let byte_size = fs::metadata(&temp_file)
                    .with_context(|| format!("failed to stat staged file {}", temp_file.display()))?
                    .len() as i64;

                move_temp_to_raw(&conn, &temp_file, &hash, store_path)?;
                let _ = fs::remove_dir_all(crate::spool::spool_path(store_path).join(&timestamp));

                let entry = record_media_entry(
                    &conn,
                    store_path,
                    user_id,
                    &run,
                    &item,
                    locator,
                    locator,
                    source,
                    &hash,
                    &file_extension,
                    byte_size,
                    title_hint,
                    None,
                    None,
                )?;
                database::refresh_entry_cached_bytes(&conn, entry.id)?;
                database::finish_archive_run(&conn, run.id)?;
                return Ok(CaptureResult {
                    run_uid: run.run_uid.clone(),
                    status: "completed".to_string(),
                    completed_child_count: 0,
                    ublock_skipped: false,
                    cookie_ext_skipped: false,
                });
            }
            Err(e) => {
                return Err(fail_run(
                    &conn,
                    &run,
                    &item,
                    &format!("Failed to download URL: {e}"),
                ));
            }
        }
    }

    // Source: web page — archive as a self-contained HTML snapshot via single-file-cli
    if source == Source::WebPage {
        // When via_freedium is enabled, the URL is on a Freedium-supported host, and it is
        // not already a freedium mirror URL, fetch through the mirror to bypass paywalls.
        // Store the original locator in the DB; only the fetch URL changes.
        // Use an empty cookie jar for the mirror URL: cookies resolved for the original
        // domain (e.g. NYT, Medium) must not be sent to freedium-mirror.cfd.
        let (fetch_url, fetch_cookies): (String, HashMap<String, String>) = if config.via_freedium
            && is_freedium_supported_url(locator)
            && !locator.starts_with("https://freedium-mirror.cfd/")
        {
            (
                format!("https://freedium-mirror.cfd/{}", locator),
                HashMap::new(),
            )
        } else {
            (locator.to_string(), cookies.clone())
        };
        // Key cleanup/title-stripping off the actual fetch host so that
        // user-supplied freedium-mirror.cfd URLs are also handled correctly.
        let is_freedium_fetch = fetch_url.starts_with("https://freedium-mirror.cfd/");
        // Build localStorage seed when we have a session with storage items and
        // this is NOT a Freedium fetch (Freedium gets an empty cookie jar and no seed).
        let storage_seed_origin = if !is_freedium_fetch {
            session.and_then(|s| s.storage_origin())
        } else {
            None
        };
        let storage_seed = storage_seed_origin.as_deref().and_then(|origin| {
            session.map(|s| downloader::singlefile::LocalStorageSeed {
                origin,
                items: &s.local_storage,
            })
        });
        let staged = match stage_web_page(
            &conn,
            store_path,
            archive_id,
            &timestamp,
            WebPageFetch {
                url: &fetch_url,
                cookies: &fetch_cookies,
                freedium: is_freedium_fetch,
                storage_seed,
                collect_links: false,
                timeout: None,
                guard: None,
            },
            config,
        ) {
            Ok(staged) => staged,
            Err(e) => {
                return Err(fail_run(
                    &conn,
                    &run,
                    &item,
                    &format!("Failed to archive web page: {e}"),
                ));
            }
        };
        let (ublock_skipped, cookie_ext_skipped) =
            (staged.ublock_skipped, staged.cookie_ext_skipped);
        record_web_page(
            &conn,
            store_path,
            user_id,
            &run,
            &item,
            locator,
            locator,
            staged,
            None,
            locator_source_metadata(locator, locator),
        )?;
        database::finish_archive_run(&conn, run.id)?;
        return Ok(CaptureResult {
            run_uid: run.run_uid.clone(),
            status: "completed".to_string(),
            completed_child_count: 0,
            ublock_skipped,
            cookie_ext_skipped,
        });
    }

    // Sources: Tweets, Twitter Threads, or Tweet Traces
    if matches!(
        source,
        Source::Tweet | Source::TweetThread | Source::TweetTrace
    ) {
        let tweet_id = match downloader::tweets::tweet_id_from_path(locator) {
            Some(tweet_id) => tweet_id,
            None => {
                return Err(fail_run(
                    &conn,
                    &run,
                    &item,
                    "Failed to archive tweet: invalid tweet ID",
                ));
            }
        };

        let tweet_mode = match source {
            Source::TweetThread => downloader::tweets::TweetMode::Thread,
            Source::TweetTrace => downloader::tweets::TweetMode::Trace,
            _ => downloader::tweets::TweetMode::Single,
        };

        // Tweet shorthands (tweet:ID) don't expand to a URL, so `canonical_url`
        // won't match x.com patterns. Always resolve cookies against x.com so
        // that wildcard/global rules containing `ct0`+`auth_token` are picked up.
        let tweet_cookies = crate::browser_session::merge_cookies(
            resolve_cookies_for_url(&config.cookie_rules, "https://x.com/"),
            session,
        );
        match downloader::tweets::archive_mode(
            &conn,
            reader,
            locator,
            tweet_mode,
            store_path,
            &timestamp,
            &tweet_cookies,
        ) {
            Ok(output) => {
                let tx = conn.transaction()?;
                let tweet_entry = record_tweet_entry(
                    &tx,
                    reader,
                    user_id,
                    &run,
                    &item,
                    locator,
                    source,
                    &tweet_id,
                    &output.relpaths,
                    output.trace.as_ref(),
                )?;
                database::refresh_entry_cached_bytes(&tx, tweet_entry.id)?;
                database::finish_archive_run(&tx, run.id)?;
                tx.commit()?;
                return Ok(CaptureResult {
                    run_uid: run.run_uid.clone(),
                    status: "completed".to_string(),
                    completed_child_count: 0,
                    ublock_skipped: false,
                    cookie_ext_skipped: false,
                });
            }
            Err(e) => {
                return Err(fail_run(
                    &conn,
                    &run,
                    &item,
                    &format!("Failed to archive tweet: {e}"),
                ));
            }
        }
    }

    // Sources, for which yt-dlp is needed
    let requested_locator = locator.to_string();
    let path = expand_shorthand_to_url(locator, &source);
    // Fetch yt-dlp metadata before downloading — separate invocation
    // because --dump-json is a simulate flag that suppresses the download.
    let ytdlp_metadata_json: Option<String> = match source {
        Source::YouTubeVideo
        | Source::YouTubeMusicTrack
        | Source::SpotifyTrack
        | Source::X
        | Source::Instagram
        | Source::Facebook
        | Source::TikTok
        | Source::Reddit
        | Source::Snapchat => downloader::ytdlp::fetch_metadata(&path, &cookies),
        _ => None,
    };

    let local_filename_title: Option<String> = match source {
        Source::Local => {
            // path is a file:// URI; strip the scheme and take the last component.
            let file_path = path.trim_start_matches("file://");
            std::path::Path::new(file_path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        }
        _ => None,
    };

    let subtitle_request = subtitle_request_for(source, config, ytdlp_metadata_json.as_deref());

    let (hash, file_extension, staged_subtitles) = match source {
        Source::YouTubeVideo
        | Source::X
        | Source::Instagram
        | Source::Facebook
        | Source::TikTok
        | Source::Reddit
        | Source::Snapchat => {
            match downloader::ytdlp::download(
                path.clone(),
                store_path,
                &timestamp,
                quality,
                subtitle_request.as_ref(),
                &cookies,
            ) {
                Ok(d) => (d.hash, d.extension, d.subtitles),
                Err(e) => {
                    let _ =
                        fs::remove_dir_all(crate::spool::spool_path(store_path).join(&timestamp));
                    return Err(fail_run(
                        &conn,
                        &run,
                        &item,
                        &format!("Failed to download media: {e}"),
                    ));
                }
            }
        }
        Source::YouTubeMusicTrack | Source::SpotifyTrack => {
            // Music tracks are always audio-only regardless of the caller's quality hint.
            match downloader::ytdlp::download(
                path.clone(),
                store_path,
                &timestamp,
                Some("audio"),
                None,
                &cookies,
            ) {
                Ok(d) => (d.hash, d.extension, d.subtitles),
                Err(e) => {
                    let _ =
                        fs::remove_dir_all(crate::spool::spool_path(store_path).join(&timestamp));
                    return Err(fail_run(
                        &conn,
                        &run,
                        &item,
                        &format!("Failed to download audio: {e}"),
                    ));
                }
            }
        }
        Source::Local => match downloader::local::save(path.clone(), store_path, &timestamp) {
            Ok(h) => (h, local_file_extension(&path), Vec::new()),
            Err(e) => {
                let _ = fs::remove_dir_all(crate::spool::spool_path(store_path).join(&timestamp));
                return Err(fail_run(
                    &conn,
                    &run,
                    &item,
                    &format!("Failed to archive local file: {e}"),
                ));
            }
        },
        Source::YouTubePlaylist | Source::YouTubeChannel => unreachable!(),
        _ => unreachable!(),
    };
    let temp_file = crate::spool::spool_path(store_path)
        .join(&timestamp)
        .join(format!("{timestamp}{file_extension}"));
    let byte_size = match fs::metadata(&temp_file) {
        Ok(meta) => meta.len() as i64,
        Err(e) => {
            let _ = fs::remove_dir_all(crate::spool::spool_path(store_path).join(&timestamp));
            return Err(anyhow::Error::new(e).context(format!(
                "failed to stat staged file {}",
                temp_file.display()
            )));
        }
    };

    // Archive subtitle sidecars before the temp dir is removed below.
    let archived_subtitles =
        subtitles::archive_staged_subtitles(&conn, store_path, staged_subtitles);
    move_temp_to_raw(&conn, &temp_file, &hash, store_path)?;
    let _ = fs::remove_dir_all(crate::spool::spool_path(store_path).join(&timestamp));

    let entry_title: Option<String> = if let Some(json) = &ytdlp_metadata_json {
        let metadata = downloader::metadata::extract_from_ytdlp_json(json);
        Some(generate_entry_title(source, &metadata))
    } else if let Some(filename) = local_filename_title {
        let metadata = PlatformMetadata {
            title: Some(filename),
            ..Default::default()
        };
        Some(generate_entry_title(source, &metadata))
    } else {
        None
    };

    let media_entry = record_media_entry(
        &conn,
        store_path,
        user_id,
        &run,
        &item,
        &requested_locator,
        &path,
        source,
        &hash,
        &file_extension,
        byte_size,
        entry_title,
        None,
        None,
    )?;
    if let Err(e) = subtitles::register_subtitle_artifacts(
        &conn,
        store_path,
        media_entry.id,
        &archived_subtitles,
        subtitles::SUBTITLE_ORIGIN_CAPTURE,
    ) {
        eprintln!("warn: register subtitles for {path}: {e:#}");
    }
    database::refresh_entry_cached_bytes(&conn, media_entry.id)?;
    database::finish_archive_run(&conn, run.id)?;

    Ok(CaptureResult {
        run_uid: run.run_uid.clone(),
        status: "completed".to_string(),
        completed_child_count: 0,
        ublock_skipped: false,
        cookie_ext_skipped: false,
    })
}

/// Archives user-supplied plain text or Markdown content.
///
/// # Arguments
/// * `archive_paths` - Path configuration for the archive
/// * `title` - User-supplied title (non-empty, trimmed, capped at 500 chars)
/// * `body` - Text content (non-empty, capped at 2 MiB)
/// * `mime` - MIME type: "text/plain" or "text/markdown"
/// * `archive_id` - Optional archive ID (used for job tracking if provided)
///
/// # Returns
/// * `CaptureResult` with the run UID and status
///
/// # Errors
/// * Empty or oversized title/body
/// * Unsupported MIME type
/// * Database or file system errors
pub fn perform_text_capture(
    archive_paths: &ArchivePaths,
    title: &str,
    body: &str,
    mime: &str,
    archive_id: Option<&str>,
) -> Result<CaptureResult> {
    perform_text_capture_for_job(archive_paths, title, body, mime, archive_id, None, None)
}

/// [`perform_text_capture`] for a capture job: links `job_uid` to the run as soon as it exists.
pub fn perform_text_capture_for_job(
    archive_paths: &ArchivePaths,
    title: &str,
    body: &str,
    mime: &str,
    _archive_id: Option<&str>,
    job_uid: Option<&str>,
    note: Option<&str>,
) -> Result<CaptureResult> {
    let note = crate::entry_note::normalize(note)?;
    // Validate title
    let title = title.trim();
    if title.is_empty() {
        anyhow::bail!("title must not be empty");
    }
    if title.chars().count() > 500 {
        anyhow::bail!("title must not exceed 500 characters");
    }

    // Validate body
    if body.trim().is_empty() {
        anyhow::bail!("body must not be empty");
    }
    if body.len() > 2 * 1024 * 1024 {
        anyhow::bail!("body must not exceed 2 MiB");
    }

    // Validate MIME type
    if mime != "text/plain" && mime != "text/markdown" {
        anyhow::bail!("unsupported MIME type: {mime}. Must be 'text/plain' or 'text/markdown'");
    }

    // Generate timestamp
    let timestamp = format!(
        "{}-{}",
        Local::now().format("%Y-%m-%dT%H-%M-%S%.3f"),
        Uuid::new_v4().simple(),
    );
    let store_path = &archive_paths.store_path;

    // Initialize database
    let conn = database::open_or_initialize(&archive_paths.archive_path)?;
    let user_id = database::ensure_default_user(&conn)?;

    // Create run and item
    let run = database::create_archive_run(&conn, user_id, 1)?;
    link_job_to_run(&conn, job_uid, &run.run_uid);
    let source_kind = "text";
    let entity_kind = "document";
    let item = database::create_archive_run_item(
        &conn,
        run.id,
        None,
        0,
        &format!("text:{}", title),
        None,
        source_kind,
        entity_kind,
    )?;

    // Stage the text content
    let _cleanup = crate::spool::CleanupDir(crate::spool::spool_path(store_path).join(&timestamp));
    let staged_text = downloader::text::save(body.as_bytes(), mime, store_path, &timestamp)?;

    let blob = crate::ingest::ingest_file(&conn, store_path, &staged_text.staged_path, Some(mime))?;
    let blob_id = blob.blob_id;
    let _ = fs::remove_dir_all(crate::spool::spool_path(store_path).join(&timestamp));

    // Create source identity
    let canonical_locator = format!("text:{}", staged_text.hash);
    let source_identity_id = database::upsert_source_identity(
        &conn,
        source_kind,
        entity_kind,
        None,
        None,
        &canonical_locator,
    )?;

    // Create entry
    let entry = database::create_archived_entry(
        &conn,
        &database::NewEntry {
            source_identity_id,
            archive_run_id: run.id,
            parent_entry_id: None,
            root_entry_id: None,
            created_by_user_id: user_id,
            owned_by_user_id: user_id,
            source_kind: source_kind.to_string(),
            entity_kind: entity_kind.to_string(),
            title: Some(title.to_string()),
            visibility: "private".to_string(),
            representation_kind: "text".to_string(),
            source_metadata_json: json!({
                "requested_locator": format!("text:{}", title),
                "canonical_locator": canonical_locator,
                "mime_type": mime
            })
            .to_string(),
            display_metadata_json: None,
        },
    )?;

    // Create primary_media artifact
    database::add_entry_artifact(
        &conn,
        &database::NewArtifact {
            entry_id: entry.id,
            artifact_role: "primary_media".to_string(),
            storage_area: "raw".to_string(),
            relpath: blob.raw_relpath,
            blob_id: Some(blob_id),
            logical_path: None,
            metadata_json: None,
        },
    )?;

    // Complete the run item
    database::complete_archive_run_item(&conn, item.id, entry.id)?;
    database::refresh_entry_cached_bytes(&conn, entry.id)?;
    database::finish_archive_run(&conn, run.id)?;
    if let Some(note_text) = note.as_deref()
        && let Err(e) = database::set_run_root_entry_notes(&conn, &run.run_uid, note_text)
    {
        eprintln!(
            "warn: failed to set capture note for run {}: {e:#}",
            run.run_uid
        );
    }

    Ok(CaptureResult {
        run_uid: run.run_uid.clone(),
        status: "completed".to_string(),
        completed_child_count: 0,
        ublock_skipped: false,
        cookie_ext_skipped: false,
    })
}

/// Result of a tweet re-archive operation.
#[derive(Debug, serde::Serialize)]
pub struct RearchiveResult {
    /// One of: "completed", "not_a_tweet", "scraper_failed".
    pub status: String,
    /// Human-readable detail (empty string for "completed").
    pub message: String,
}

/// Re-archives an existing tweet or tweet_thread entry in-place.
///
/// - Looks up the entry by `entry_uid`; returns `not_a_tweet` if not found or wrong kind.
/// - Runs the scraper against the original `requested_locator`; if it fails (tweet deleted/private),
///   returns `scraper_failed` WITHOUT touching the existing data.
/// - On success: atomically deletes old entry_artifacts and re-registers all produced tweet JSONs
///   and their media blobs. Does not change archived_at, title, tags, or collections.
pub fn perform_rearchive(
    archive_paths: &ArchivePaths,
    reader: &dyn crate::blob_reader::BlobReader,
    entry_uid: &str,
    config: &CaptureConfig,
) -> Result<RearchiveResult> {
    let store_path = &archive_paths.store_path;
    let mut conn = database::open_or_initialize(&archive_paths.archive_path)?;

    // Look up the entry.
    let entry = match database::get_entry_for_rearchive(&conn, entry_uid)? {
        None => {
            return Ok(RearchiveResult {
                status: "not_a_tweet".to_string(),
                message: "entry not found".to_string(),
            });
        }
        Some(e) => e,
    };

    // Only tweet / tweet_thread / tweet_trace entries can be re-archived this way.
    if entry.entity_kind != "tweet"
        && entry.entity_kind != "tweet_thread"
        && entry.entity_kind != "tweet_trace"
    {
        return Ok(RearchiveResult {
            status: "not_a_tweet".to_string(),
            message: format!("entry is '{}', not a tweet", entry.entity_kind),
        });
    }

    // Parse source_metadata_json for tweet_id and requested_locator.
    let meta: serde_json::Value = serde_json::from_str(&entry.source_metadata_json)
        .unwrap_or(serde_json::Value::Object(Default::default()));
    let requested_locator = meta["requested_locator"].as_str().unwrap_or("").to_string();
    let tweet_id = meta["tweet_id"].as_str().unwrap_or("").to_string();
    if requested_locator.is_empty() || tweet_id.is_empty() {
        return Ok(RearchiveResult {
            status: "not_a_tweet".to_string(),
            message: "entry source_metadata_json missing tweet_id or requested_locator".to_string(),
        });
    }

    let tweet_mode = match entry.entity_kind.as_str() {
        "tweet_thread" => downloader::tweets::TweetMode::Thread,
        "tweet_trace" => downloader::tweets::TweetMode::Trace,
        _ => downloader::tweets::TweetMode::Single,
    };
    let timestamp = format!(
        "{}-{}",
        chrono::Local::now().format("%Y-%m-%dT%H-%M-%S%.3f"),
        uuid::Uuid::new_v4().simple(),
    );
    let tweet_cookies = resolve_cookies_for_url(&config.cookie_rules, "https://x.com/");

    // Run the scraper (staged). If this fails, existing data is untouched.
    let output = match downloader::tweets::rearchive_mode(
        &conn,
        &requested_locator,
        tweet_mode,
        store_path,
        &timestamp,
        &tweet_cookies,
    ) {
        Ok(output) => output,
        Err(e) => {
            return Ok(RearchiveResult {
                status: "scraper_failed".to_string(),
                message: format!("{e:#}"),
            });
        }
    };

    // Atomically swap artifact rows: delete old, insert new.
    {
        let tx = conn.transaction()?;
        database::delete_entry_artifacts(&tx, entry.id)?;
        register_tweet_artifacts(&tx, reader, entry.id, &output.relpaths, None)?;
        if let Some(trace) = &output.trace {
            let mut updated_meta = meta.clone();
            updated_meta["trace"] = serde_json::to_value(trace)?;
            database::update_entry_source_metadata(&tx, entry.id, &updated_meta.to_string())?;
        }
        tx.commit()?;
    }

    database::refresh_entry_cached_bytes(&conn, entry.id)?;

    eprintln!(
        "info: rearchived entry {entry_uid}: {} tweet JSONs",
        output.relpaths.len()
    );

    Ok(RearchiveResult {
        status: "completed".to_string(),
        message: String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{archive, database};
    use chrono::Local;
    use std::{env, fs};

    struct TestCase<'a> {
        url: &'a str,
        expected: Source,
    }

    #[test]
    fn test_tweet_trace_entry_title() {
        let meta = PlatformMetadata {
            author: Some("alice".to_string()),
            ..Default::default()
        };
        assert_eq!(
            generate_entry_title(Source::TweetTrace, &meta),
            "Trace by @alice"
        );
    }

    #[test]
    fn test_tweet_sources() {
        let cases = [
            TestCase {
                url: "tweet:1234567890",
                expected: Source::Tweet,
            },
            TestCase {
                url: "x:tweet:1234567890",
                expected: Source::Tweet,
            },
            TestCase {
                url: "x:x:1234567890",
                expected: Source::Tweet,
            },
            TestCase {
                url: "twitter:x:1234567890",
                expected: Source::Tweet,
            },
            TestCase {
                url: "twitter:tweet:1234567890",
                expected: Source::Tweet,
            },
            TestCase {
                url: "tweet:media:1234567890",
                expected: Source::X,
            },
            TestCase {
                url: "x:media:1234567890",
                expected: Source::X,
            },
            TestCase {
                url: "x:thread:1234567890",
                expected: Source::TweetThread,
            },
            TestCase {
                url: "twitter:thread:1234567890",
                expected: Source::TweetThread,
            },
            TestCase {
                url: "tweet:thread:1234567890",
                expected: Source::TweetThread,
            },
            TestCase {
                url: "x:trace:1234567890",
                expected: Source::TweetTrace,
            },
            TestCase {
                url: "twitter:trace:1234567890",
                expected: Source::TweetTrace,
            },
            TestCase {
                url: "tweet:trace:1234567890",
                expected: Source::TweetTrace,
            },
            TestCase {
                url: "x:tweet:1234567890:trace",
                expected: Source::TweetTrace,
            },
            TestCase {
                url: "x:thread:1234567890:trace",
                expected: Source::TweetTrace,
            },
            TestCase {
                url: "twitter:tweet:1234567890:trace",
                expected: Source::TweetTrace,
            },
            TestCase {
                url: "x:media:1234567890:trace",
                expected: Source::Other,
            },
            TestCase {
                url: "tweet:not-a-number",
                expected: Source::Other,
            },
            TestCase {
                url: "tweet:media:not-a-number",
                expected: Source::Other,
            },
            TestCase {
                url: "x:media:not-a-number",
                expected: Source::Other,
            },
        ];

        for case in &cases {
            assert_eq!(
                determine_source(case.url),
                case.expected,
                "Failed for URL: {}",
                case.url
            );
        }
    }

    #[test]
    fn test_resolve_source_path() {
        assert_eq!(
            expand_shorthand_to_url("tweet:media:1234567890", &Source::X),
            "https://x.com/i/status/1234567890"
        );
        assert_eq!(
            expand_shorthand_to_url("instagram:reel/ABC123", &Source::Instagram),
            "https://www.instagram.com/reel/ABC123"
        );
        assert_eq!(
            expand_shorthand_to_url("facebook:watch?v=123456", &Source::Facebook),
            "https://www.facebook.com/watch?v=123456"
        );
        assert_eq!(
            expand_shorthand_to_url("tiktok:@someone/video/123456789", &Source::TikTok),
            "https://www.tiktok.com/@someone/video/123456789"
        );
        assert_eq!(
            expand_shorthand_to_url("reddit:r/videos/comments/abc123/example", &Source::Reddit),
            "https://www.reddit.com/r/videos/comments/abc123/example"
        );
        assert_eq!(
            expand_shorthand_to_url("snapchat:discover/some-story/1234567890", &Source::Snapchat),
            "https://www.snapchat.com/discover/some-story/1234567890"
        );
        assert_eq!(
            expand_shorthand_to_url("tweet:1234567890", &Source::Tweet),
            "tweet:1234567890"
        );
        // YouTube shorthands must expand to full URLs before yt-dlp sees them
        assert_eq!(
            expand_shorthand_to_url("yt:video/MntbN1DdEP0", &Source::YouTubeVideo),
            "https://www.youtube.com/watch?v=MntbN1DdEP0"
        );
        assert_eq!(
            expand_shorthand_to_url("yt:shorts/EtC99eWiwRI", &Source::YouTubeVideo),
            "https://www.youtube.com/watch?v=EtC99eWiwRI"
        );
        assert_eq!(
            expand_shorthand_to_url("youtube:video/UHxw-L2WyyY", &Source::YouTubeVideo),
            "https://www.youtube.com/watch?v=UHxw-L2WyyY"
        );
        assert_eq!(
            expand_shorthand_to_url("yt:playlist/PL9vTTBa7QaQO", &Source::YouTubePlaylist),
            "https://www.youtube.com/playlist?list=PL9vTTBa7QaQO"
        );
        assert_eq!(
            expand_shorthand_to_url("yt:@CoreDumpped", &Source::YouTubeChannel),
            "https://www.youtube.com/@CoreDumpped"
        );
        assert_eq!(
            expand_shorthand_to_url("yt:channel/UCxyz123", &Source::YouTubeChannel),
            "https://www.youtube.com/channel/UCxyz123"
        );
        // Full YouTube URLs pass through unchanged
        assert_eq!(
            expand_shorthand_to_url(
                "https://www.youtube.com/watch?v=UHxw-L2WyyY",
                &Source::YouTubeVideo
            ),
            "https://www.youtube.com/watch?v=UHxw-L2WyyY"
        );
    }

    #[test]
    fn test_youtube_sources() {
        // --- YouTube Video URLs ---
        let video_cases = [
            TestCase {
                url: "https://www.youtube.com/watch?v=UHxw-L2WyyY",
                expected: Source::YouTubeVideo,
            },
            TestCase {
                url: "https://youtu.be/UHxw-L2WyyY",
                expected: Source::YouTubeVideo,
            },
            TestCase {
                url: "https://www.youtube.com/shorts/EtC99eWiwRI",
                expected: Source::YouTubeVideo,
            },
        ];

        for case in &video_cases {
            assert_eq!(
                determine_source(case.url),
                case.expected,
                "Failed for URL: {}",
                case.url
            );
        }

        // --- YouTube Playlist URLs ---
        let playlist_cases = [TestCase {
            url: "https://www.youtube.com/playlist?list=PL9vTTBa7QaQOoMfpP3ztvgyQkPWDPfJez",
            expected: Source::YouTubePlaylist,
        }];

        for case in &playlist_cases {
            assert_eq!(
                determine_source(case.url),
                case.expected,
                "Failed for URL: {}",
                case.url
            );
        }

        // --- YouTube Channel URLs ---
        let channel_cases = [
            TestCase {
                url: "https://www.youtube.com/channel/CoreDumpped",
                expected: Source::YouTubeChannel,
            },
            TestCase {
                url: "https://www.youtube.com/@CoreDumpped",
                expected: Source::YouTubeChannel,
            },
            TestCase {
                url: "https://www.youtube.com/c/YouTubeCreators",
                expected: Source::YouTubeChannel,
            },
            TestCase {
                url: "https://www.youtube.com/user/pewdiepie",
                expected: Source::YouTubeChannel,
            },
            TestCase {
                url: "https://youtube.com/@pewdiepie?si=KOcLN_KPYNpe5f_8",
                expected: Source::YouTubeChannel,
            },
        ];

        for case in &channel_cases {
            assert_eq!(
                determine_source(case.url),
                case.expected,
                "Failed for URL: {}",
                case.url
            );
        }

        // --- Shorthand scheme URLs ---
        let shorthand_cases = [
            // Videos
            TestCase {
                url: "yt:video/UHxw-L2WyyY",
                expected: Source::YouTubeVideo,
            },
            TestCase {
                url: "youtube:video/UHxw-L2WyyY",
                expected: Source::YouTubeVideo,
            },
            TestCase {
                url: "yt:short/EtC99eWiwRI",
                expected: Source::YouTubeVideo,
            },
            TestCase {
                url: "yt:shorts/EtC99eWiwRI",
                expected: Source::YouTubeVideo,
            },
            TestCase {
                url: "youtube:shorts/EtC99eWiwRI",
                expected: Source::YouTubeVideo,
            },
            // Playlists
            TestCase {
                url: "yt:playlist/PL9vTTBa7QaQOoMfpP3ztvgyQkPWDPfJez",
                expected: Source::YouTubePlaylist,
            },
            TestCase {
                url: "youtube:playlist/PL9vTTBa7QaQOoMfpP3ztvgyQkPWDPfJez",
                expected: Source::YouTubePlaylist,
            },
            // Channels
            TestCase {
                url: "yt:channel/UCxyz123",
                expected: Source::YouTubeChannel,
            },
            TestCase {
                url: "yt:c/YouTubeCreators",
                expected: Source::YouTubeChannel,
            },
            TestCase {
                url: "yt:user/pewdiepie",
                expected: Source::YouTubeChannel,
            },
            TestCase {
                url: "youtube:@CoreDumpped",
                expected: Source::YouTubeChannel,
            },
            // Bare video ID — exactly 11 chars [A-Za-z0-9_-]
            TestCase {
                url: "yt:dQw4w9WgXcQ",
                expected: Source::YouTubeVideo,
            },
            TestCase {
                url: "youtube:dQw4w9WgXcQ",
                expected: Source::YouTubeVideo,
            },
            TestCase {
                url: "yt:a_b-c_d-e_4",
                expected: Source::YouTubeVideo,
            },
            // Non-ID: wrong length (9 chars) → Other
            TestCase {
                url: "yt:not-video",
                expected: Source::Other,
            },
            // Reserved prefixes still route correctly when segment looks like an ID
            TestCase {
                url: "yt:playlist/dQw4w9WgXcQ",
                expected: Source::YouTubePlaylist,
            },
            TestCase {
                url: "yt:@dQw4w9WgXcQ",
                expected: Source::YouTubeChannel,
            },
        ];

        for case in &shorthand_cases {
            assert_eq!(
                determine_source(case.url),
                case.expected,
                "Failed for URL: {}",
                case.url
            );
        }
    }

    #[test]
    fn test_is_youtube_video_id() {
        assert!(is_youtube_video_id("dQw4w9WgXcQ"), "canonical ID");
        assert!(
            is_youtube_video_id("a_b-c_d-e_4"),
            "11-char ID with _ and -"
        );
        assert!(!is_youtube_video_id(""), "empty");
        assert!(!is_youtube_video_id("short"), "too short");
        assert!(!is_youtube_video_id("toolong12345"), "too long (12 chars)");
        assert!(
            !is_youtube_video_id("dQw4w9WgXc!"),
            "invalid char (! at pos 11)"
        );
        assert!(!is_youtube_video_id("not-video"), "9 chars — too short");
        assert!(!is_youtube_video_id("dQw4w9WgXC!!"), "12 chars + bad char");
    }

    #[test]
    fn test_youtube_music_sources() {
        // --- determine_source ---
        let cases = [
            TestCase {
                url: "https://music.youtube.com/watch?v=MntbN1DdEP0",
                expected: Source::YouTubeMusicTrack,
            },
            TestCase {
                url: "http://music.youtube.com/watch?v=MntbN1DdEP0",
                expected: Source::YouTubeMusicTrack,
            },
            TestCase {
                url: "https://music.youtube.com/playlist?list=PLtest123",
                expected: Source::YouTubeMusicPlaylist,
            },
            TestCase {
                url: "ytm:MntbN1DdEP0",
                expected: Source::YouTubeMusicTrack,
            },
            TestCase {
                url: "ytm:playlist/PLtest123",
                expected: Source::YouTubeMusicPlaylist,
            },
        ];
        for case in &cases {
            assert_eq!(
                determine_source(case.url),
                case.expected,
                "Failed for URL: {}",
                case.url
            );
        }

        // --- expand_shorthand_to_url ---
        assert_eq!(
            expand_shorthand_to_url("ytm:MntbN1DdEP0", &Source::YouTubeMusicTrack),
            "https://music.youtube.com/watch?v=MntbN1DdEP0"
        );
        assert_eq!(
            expand_shorthand_to_url("ytm:playlist/PLtest123", &Source::YouTubeMusicPlaylist),
            "https://music.youtube.com/playlist?list=PLtest123"
        );
        // Full URL passes through unchanged
        assert_eq!(
            expand_shorthand_to_url(
                "https://music.youtube.com/watch?v=MntbN1DdEP0",
                &Source::YouTubeMusicTrack
            ),
            "https://music.youtube.com/watch?v=MntbN1DdEP0"
        );

        // --- locator_to_ytdlp_url ---
        assert_eq!(
            locator_to_ytdlp_url("ytm:MntbN1DdEP0"),
            Some("https://music.youtube.com/watch?v=MntbN1DdEP0".to_string())
        );
        assert_eq!(
            locator_to_ytdlp_url("https://music.youtube.com/watch?v=MntbN1DdEP0"),
            Some("https://music.youtube.com/watch?v=MntbN1DdEP0".to_string())
        );
        // Playlist is not exposed to the probe endpoint
        assert_eq!(locator_to_ytdlp_url("ytm:playlist/PLtest123"), None);

        // --- source_metadata ---
        assert_eq!(
            source_metadata(Source::YouTubeMusicTrack),
            ("youtube_music", "music", "audio")
        );
        assert_eq!(
            source_metadata(Source::YouTubeMusicPlaylist),
            ("youtube_music", "playlist", "container")
        );
    }

    #[test]
    fn test_spotify_sources() {
        // --- determine_source ---
        let cases = [
            TestCase {
                url: "https://open.spotify.com/track/4iV5W9uYEdYUVa79Axb7Rh",
                expected: Source::SpotifyTrack,
            },
            TestCase {
                url: "https://open.spotify.com/album/1DFixLWuPkv3KT3TnV35m3",
                expected: Source::SpotifyAlbum,
            },
            TestCase {
                url: "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M",
                expected: Source::SpotifyPlaylist,
            },
            TestCase {
                url: "spotify:track:4iV5W9uYEdYUVa79Axb7Rh",
                expected: Source::SpotifyTrack,
            },
            TestCase {
                url: "spotify:album:1DFixLWuPkv3KT3TnV35m3",
                expected: Source::SpotifyAlbum,
            },
            TestCase {
                url: "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M",
                expected: Source::SpotifyPlaylist,
            },
        ];
        for case in &cases {
            assert_eq!(
                determine_source(case.url),
                case.expected,
                "Failed for URL: {}",
                case.url
            );
        }

        // --- expand_shorthand_to_url ---
        assert_eq!(
            expand_shorthand_to_url(
                "spotify:track:4iV5W9uYEdYUVa79Axb7Rh",
                &Source::SpotifyTrack
            ),
            "https://open.spotify.com/track/4iV5W9uYEdYUVa79Axb7Rh"
        );
        assert_eq!(
            expand_shorthand_to_url(
                "spotify:album:1DFixLWuPkv3KT3TnV35m3",
                &Source::SpotifyAlbum
            ),
            "https://open.spotify.com/album/1DFixLWuPkv3KT3TnV35m3"
        );
        assert_eq!(
            expand_shorthand_to_url(
                "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M",
                &Source::SpotifyPlaylist
            ),
            "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M"
        );

        // --- source_metadata ---
        assert_eq!(
            source_metadata(Source::SpotifyTrack),
            ("spotify", "music", "audio")
        );
        assert_eq!(
            source_metadata(Source::SpotifyAlbum),
            ("spotify", "album", "container")
        );
        assert_eq!(
            source_metadata(Source::SpotifyPlaylist),
            ("spotify", "playlist", "container")
        );
    }

    #[test]
    fn test_x_sources() {
        let x_cases = [
            // Non-status x.com URLs still go through yt-dlp
            TestCase {
                url: "https://x.com/some_post",
                expected: Source::X,
            },
            // Status URLs are tweets
            TestCase {
                url: "https://x.com/navyabijoy/status/2106754057834840266",
                expected: Source::Tweet,
            },
            TestCase {
                url: "https://x.com/i/status/1234567890",
                expected: Source::Tweet,
            },
            // Share links with query/fragment and other X/Twitter hosts are tweets too
            TestCase {
                url: "https://x.com/user/status/2130397702253081084?s=46",
                expected: Source::Tweet,
            },
            TestCase {
                url: "https://www.x.com/user/status/2130397702253081084",
                expected: Source::Tweet,
            },
            TestCase {
                url: "https://twitter.com/user/status/2130397702253081084?s=20",
                expected: Source::Tweet,
            },
            TestCase {
                url: "https://mobile.twitter.com/i/web/status/2130397702253081084",
                expected: Source::Tweet,
            },
            TestCase {
                url: "x:1234567890",
                expected: Source::Tweet,
            },
            TestCase {
                url: "twitter:1234567890",
                expected: Source::Tweet,
            },
        ];

        for case in &x_cases {
            assert_eq!(
                determine_source(case.url),
                case.expected,
                "Failed for URL: {}",
                case.url
            );
        }
    }

    #[test]
    fn test_other_social_sources() {
        let social_cases = [
            TestCase {
                url: "https://www.instagram.com/reel/ABC123/",
                expected: Source::Instagram,
            },
            TestCase {
                url: "instagram:reel/ABC123",
                expected: Source::Instagram,
            },
            TestCase {
                url: "https://www.facebook.com/watch/?v=123456",
                expected: Source::Facebook,
            },
            TestCase {
                url: "facebook:watch?v=123456",
                expected: Source::Facebook,
            },
            TestCase {
                url: "https://www.tiktok.com/@someone/video/123456789",
                expected: Source::TikTok,
            },
            TestCase {
                url: "tiktok:@someone/video/123456789",
                expected: Source::TikTok,
            },
            TestCase {
                url: "https://www.reddit.com/r/videos/comments/abc123/example/",
                expected: Source::Reddit,
            },
            TestCase {
                url: "reddit:r/videos/comments/abc123/example",
                expected: Source::Reddit,
            },
            TestCase {
                url: "https://www.snapchat.com/discover/some-story/1234567890",
                expected: Source::Snapchat,
            },
            TestCase {
                url: "snapchat:discover/some-story/1234567890",
                expected: Source::Snapchat,
            },
        ];

        for case in &social_cases {
            assert_eq!(
                determine_source(case.url),
                case.expected,
                "Failed for URL: {}",
                case.url
            );
        }
    }

    #[test]
    fn test_non_youtube_sources() {
        let other_cases = [
            TestCase {
                url: "file:///local/path/file.mp4",
                expected: Source::Local,
            },
            TestCase {
                url: "https://example.com/",
                expected: Source::Url,
            },
            TestCase {
                url: "https://example.com/?redirect=instagram.com/reel/ABC123",
                expected: Source::Url,
            },
            TestCase {
                url: "https://notfacebook.com/watch?v=123456",
                expected: Source::Url,
            },
        ];

        for case in &other_cases {
            assert_eq!(
                determine_source(case.url),
                case.expected,
                "Failed for URL: {}",
                case.url
            );
        }
    }

    #[test]
    fn test_existing_local_path_source() {
        let path = env::current_dir().unwrap().join("Cargo.toml");
        assert_eq!(
            determine_source(path.to_str().unwrap()),
            Source::Local,
            "existing filesystem paths should be archived as local files"
        );
    }

    #[test]
    fn test_text_capture_markdown() {
        let base_path = env::temp_dir().join(format!(
            "archivr-text-test-{}",
            Local::now().format("%Y%m%d%H%M%S%3f")
        ));
        let _ = fs::remove_dir_all(&base_path);
        fs::create_dir_all(&base_path).unwrap();

        let store_path = base_path.join("store");
        let archive_path = base_path.join(".archivr");

        // Initialize archive structure
        archive::initialize_store_directories(&store_path).unwrap();
        fs::create_dir_all(&archive_path).unwrap();
        fs::write(archive_path.join("name"), "test-archive").unwrap();
        fs::write(
            archive_path.join("store_path"),
            store_path.to_str().unwrap(),
        )
        .unwrap();

        let archive_paths = ArchivePaths {
            archive_path: archive_path.clone(),
            store_path: store_path.clone(),
            spool_path: crate::spool::spool_path(&store_path),
            cache_path: crate::spool::cache_path(&store_path),
            name: "test-archive".to_string(),
        };

        let title = "My Markdown Note";
        let body = "# Heading\n\nSome **bold** text.";
        let mime = "text/markdown";

        let result = perform_text_capture(&archive_paths, title, body, mime, None).unwrap();

        assert_eq!(result.status, "completed");
        assert_eq!(result.completed_child_count, 0);
        assert!(!result.ublock_skipped);
        assert!(!result.cookie_ext_skipped);

        // Verify entry was created
        let conn = database::open_or_initialize(&archive_path).unwrap();
        let default_coll_id = database::ensure_default_collection(&conn).unwrap();
        let entries =
            archive::list_entries_for_collection(&conn, default_coll_id, 0xFFFFFFFF).unwrap();
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.title, Some(title.to_string()));
        assert_eq!(entry.source_kind, "text");
        assert_eq!(entry.entity_kind, "document");

        // Clean up
        let _ = fs::remove_dir_all(&base_path);
    }

    #[test]
    fn capture_links_its_job_to_the_run_as_soon_as_the_run_exists() {
        let base_path = env::temp_dir().join(format!(
            "archivr-job-link-test-{}",
            Local::now().format("%Y%m%d%H%M%S%3f")
        ));
        let _ = fs::remove_dir_all(&base_path);
        let store_path = base_path.join("store");
        let archive_path = base_path.join(".archivr");
        archive::initialize_store_directories(&store_path).unwrap();
        fs::create_dir_all(&archive_path).unwrap();
        fs::write(archive_path.join("name"), "test-archive").unwrap();
        fs::write(
            archive_path.join("store_path"),
            store_path.to_str().unwrap(),
        )
        .unwrap();
        let archive_paths = ArchivePaths {
            archive_path: archive_path.clone(),
            spool_path: crate::spool::spool_path(&store_path),
            cache_path: crate::spool::cache_path(&store_path),
            store_path,
            name: "test-archive".to_string(),
        };

        let conn = database::open_or_initialize(&archive_path).unwrap();
        let linked = database::create_capture_job_as(&conn, "test", Some("user_x")).unwrap();
        let unlinked = database::create_capture_job_as(&conn, "test", Some("user_x")).unwrap();

        let result = perform_text_capture_for_job(
            &archive_paths,
            "Linked",
            "body",
            "text/plain",
            None,
            Some(&linked),
            None,
        )
        .unwrap();
        // The job row was never moved out of `pending` (that is the server's job at the end of
        // the capture), yet it already points at the run, so its creator can see the run.
        let job = database::get_capture_job(&conn, &linked).unwrap().unwrap();
        assert_eq!(job.status, "pending");
        assert_eq!(job.run_uid.as_deref(), Some(result.run_uid.as_str()));

        // The plain entry point and an unrelated job are untouched.
        perform_text_capture(&archive_paths, "Plain", "body", "text/plain", None).unwrap();
        assert_eq!(
            database::get_capture_job(&conn, &unlinked)
                .unwrap()
                .unwrap()
                .run_uid,
            None
        );

        // Linking is once-only: a later run never overwrites the first one.
        database::link_capture_job_run(&conn, &linked, "run_other").unwrap();
        let job = database::get_capture_job(&conn, &linked).unwrap().unwrap();
        assert_eq!(job.run_uid.as_deref(), Some(result.run_uid.as_str()));

        let _ = fs::remove_dir_all(&base_path);
    }

    #[test]
    fn text_capture_with_note_stores_normalized_note_on_entry() {
        let dir = tempfile::tempdir().unwrap();
        let archive_paths =
            archive::initialize_archive(dir.path(), &dir.path().join("store"), "note-test", false)
                .unwrap();

        let with_note = perform_text_capture_for_job(
            &archive_paths,
            "With Note",
            "body one",
            "text/plain",
            None,
            None,
            Some("  key benchmark\non page 3  "),
        )
        .unwrap();
        let blank_note = perform_text_capture_for_job(
            &archive_paths,
            "Blank Note",
            "body two",
            "text/plain",
            None,
            None,
            Some("  \n\t "),
        )
        .unwrap();

        let conn = database::open_or_initialize(&archive_paths.archive_path).unwrap();
        let uid_for_run = |run_uid: &str| -> String {
            conn.query_row(
                "SELECT e.entry_uid FROM archived_entries e
                 JOIN archive_runs r ON r.id = e.archive_run_id
                 WHERE r.run_uid = ?1",
                [run_uid],
                |row| row.get(0),
            )
            .unwrap()
        };

        let detail_with = archive::get_entry_detail(&conn, &uid_for_run(&with_note.run_uid))
            .unwrap()
            .unwrap();
        assert_eq!(
            detail_with.note.as_deref(),
            Some("key benchmark\non page 3")
        );

        let detail_blank = archive::get_entry_detail(&conn, &uid_for_run(&blank_note.run_uid))
            .unwrap()
            .unwrap();
        assert_eq!(detail_blank.note, None);
    }

    #[test]
    fn perform_capture_local_file_with_note_stores_note() {
        let dir = tempfile::tempdir().unwrap();
        let archive_paths = archive::initialize_archive(
            dir.path(),
            &dir.path().join("store"),
            "local-note-test",
            false,
        )
        .unwrap();
        let sample = dir.path().join("sample.txt");
        fs::write(&sample, "hello local archive").unwrap();
        let config = CaptureConfig {
            note: Some("  why this file matters  ".to_string()),
            ..CaptureConfig::default()
        };
        let result = perform_capture(
            &archive_paths,
            &crate::blob_reader::LocalBlobReader::new(&archive_paths.store_path),
            sample.to_str().unwrap(),
            None,
            None,
            &config,
        )
        .unwrap();
        let conn = database::open_or_initialize(&archive_paths.archive_path).unwrap();
        let entry_uid: String = conn
            .query_row(
                "SELECT e.entry_uid FROM archived_entries e
                 JOIN archive_runs r ON r.id = e.archive_run_id
                 WHERE r.run_uid = ?1",
                [&result.run_uid],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            database::get_entry_note(&conn, &entry_uid)
                .unwrap()
                .as_deref(),
            Some("why this file matters")
        );
    }

    #[test]
    fn test_text_capture_plain() {
        let base_path = env::temp_dir().join(format!(
            "archivr-text-plain-test-{}",
            Local::now().format("%Y%m%d%H%M%S%3f")
        ));
        let _ = fs::remove_dir_all(&base_path);
        fs::create_dir_all(&base_path).unwrap();

        let store_path = base_path.join("store");
        let archive_path = base_path.join(".archivr");

        // Initialize archive structure
        archive::initialize_store_directories(&store_path).unwrap();
        fs::create_dir_all(&archive_path).unwrap();
        fs::write(archive_path.join("name"), "test-archive").unwrap();
        fs::write(
            archive_path.join("store_path"),
            store_path.to_str().unwrap(),
        )
        .unwrap();

        let archive_paths = ArchivePaths {
            archive_path: archive_path.clone(),
            store_path: store_path.clone(),
            spool_path: crate::spool::spool_path(&store_path),
            cache_path: crate::spool::cache_path(&store_path),
            name: "test-archive".to_string(),
        };

        let title = "Plain Text Note";
        let body = "Just plain text content.";
        let mime = "text/plain";

        let result = perform_text_capture(&archive_paths, title, body, mime, None).unwrap();

        assert_eq!(result.status, "completed");

        // Verify entry was created
        let conn = database::open_or_initialize(&archive_path).unwrap();
        let default_coll_id = database::ensure_default_collection(&conn).unwrap();
        let entries =
            archive::list_entries_for_collection(&conn, default_coll_id, 0xFFFFFFFF).unwrap();
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.title, Some(title.to_string()));

        // Clean up
        let _ = fs::remove_dir_all(&base_path);
    }

    #[test]
    fn test_text_capture_preserves_intentional_whitespace_in_stored_artifact() {
        let base_path = env::temp_dir().join(format!(
            "archivr-text-whitespace-test-{}",
            Local::now().format("%Y%m%d%H%M%S%3f")
        ));
        let _ = fs::remove_dir_all(&base_path);
        fs::create_dir_all(&base_path).unwrap();

        let store_path = base_path.join("store");
        let archive_path = base_path.join(".archivr");
        archive::initialize_store_directories(&store_path).unwrap();
        fs::create_dir_all(&archive_path).unwrap();
        fs::write(archive_path.join("name"), "test-archive").unwrap();
        fs::write(
            archive_path.join("store_path"),
            store_path.to_str().unwrap(),
        )
        .unwrap();

        let archive_paths = ArchivePaths {
            archive_path: archive_path.clone(),
            store_path: store_path.clone(),
            spool_path: crate::spool::spool_path(&store_path),
            cache_path: crate::spool::cache_path(&store_path),
            name: "test-archive".to_string(),
        };
        let body = "  \n# Heading\n\nContent with a final newline\n\t \n";

        perform_text_capture(
            &archive_paths,
            "Whitespace Note",
            body,
            "text/markdown",
            None,
        )
        .unwrap();

        let conn = database::open_or_initialize(&archive_path).unwrap();
        let raw_relpath: String = conn
            .query_row(
                "SELECT b.raw_relpath
                 FROM entry_artifacts ea
                 JOIN blobs b ON b.id = ea.blob_id
                 WHERE ea.artifact_role = 'primary_media'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            fs::read(store_path.join(raw_relpath)).unwrap(),
            body.as_bytes()
        );

        let _ = fs::remove_dir_all(&base_path);
    }

    #[test]
    fn test_text_capture_hides_synthetic_url_but_reuses_source_identity() {
        let base_path = env::temp_dir().join(format!(
            "archivr-text-identity-test-{}",
            Local::now().format("%Y%m%d%H%M%S%3f")
        ));
        let _ = fs::remove_dir_all(&base_path);
        fs::create_dir_all(&base_path).unwrap();

        let store_path = base_path.join("store");
        let archive_path = base_path.join(".archivr");
        archive::initialize_store_directories(&store_path).unwrap();
        fs::create_dir_all(&archive_path).unwrap();
        fs::write(archive_path.join("name"), "test-archive").unwrap();
        fs::write(
            archive_path.join("store_path"),
            store_path.to_str().unwrap(),
        )
        .unwrap();

        let archive_paths = ArchivePaths {
            archive_path: archive_path.clone(),
            spool_path: crate::spool::spool_path(&store_path),
            cache_path: crate::spool::cache_path(&store_path),
            store_path,
            name: "test-archive".to_string(),
        };
        let body = "Same body, same text identity.";

        perform_text_capture(&archive_paths, "First title", body, "text/plain", None).unwrap();
        perform_text_capture(&archive_paths, "Second title", body, "text/plain", None).unwrap();

        let conn = database::open_or_initialize(&archive_path).unwrap();
        let default_coll_id = database::ensure_default_collection(&conn).unwrap();
        let entries =
            archive::list_entries_for_collection(&conn, default_coll_id, 0xFFFFFFFF).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|entry| entry.original_url.is_none()));

        let expected_locator = format!("text:{}", crate::hash::hash_bytes(body.as_bytes()));
        let (canonical_url, normalized_locator): (Option<String>, String) = conn
            .query_row(
                "SELECT canonical_url, normalized_locator
                 FROM source_identities
                 WHERE source_kind = 'text' AND normalized_locator = ?1",
                [&expected_locator],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(canonical_url, None);
        assert_eq!(normalized_locator, expected_locator);

        let source_identity_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM source_identities WHERE source_kind = 'text'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(source_identity_count, 1);

        let _ = fs::remove_dir_all(&base_path);
    }

    #[test]
    fn test_text_capture_rejects_empty_title() {
        let base_path = env::temp_dir().join(format!(
            "archivr-text-empty-title-test-{}",
            Local::now().format("%Y%m%d%H%M%S%3f")
        ));
        let _ = fs::remove_dir_all(&base_path);
        fs::create_dir_all(&base_path).unwrap();

        let store_path = base_path.join("store");
        let archive_path = base_path.join(".archivr");
        archive::initialize_store_directories(&store_path).unwrap();
        fs::create_dir_all(&archive_path).unwrap();
        fs::write(archive_path.join("name"), "test-archive").unwrap();
        fs::write(
            archive_path.join("store_path"),
            store_path.to_str().unwrap(),
        )
        .unwrap();

        let archive_paths = ArchivePaths {
            archive_path,
            spool_path: crate::spool::spool_path(&store_path),
            cache_path: crate::spool::cache_path(&store_path),
            store_path,
            name: "test-archive".to_string(),
        };

        let result = perform_text_capture(&archive_paths, "", "Some body", "text/plain", None);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("title must not be empty")
        );

        // Clean up
        let _ = fs::remove_dir_all(&base_path);
    }

    #[test]
    fn test_text_capture_title_limit_counts_chars_not_bytes() {
        let base_path = env::temp_dir().join(format!(
            "archivr-text-title-chars-test-{}",
            Uuid::new_v4().simple()
        ));
        let store_path = base_path.join("store");
        let archive_path = base_path.join(".archivr");
        archive::initialize_store_directories(&store_path).unwrap();
        fs::create_dir_all(&archive_path).unwrap();
        fs::write(archive_path.join("name"), "test-archive").unwrap();
        fs::write(
            archive_path.join("store_path"),
            store_path.to_str().unwrap(),
        )
        .unwrap();
        let archive_paths = ArchivePaths {
            archive_path,
            spool_path: crate::spool::spool_path(&store_path),
            cache_path: crate::spool::cache_path(&store_path),
            store_path,
            name: "test-archive".to_string(),
        };

        // 500 CJK characters are 1500 bytes and must be accepted.
        let title = "眼".repeat(500);
        perform_text_capture(&archive_paths, &title, "body", "text/plain", None).unwrap();

        let err = perform_text_capture(
            &archive_paths,
            &"眼".repeat(501),
            "body",
            "text/plain",
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("title must not exceed 500 characters")
        );

        let _ = fs::remove_dir_all(&base_path);
    }

    #[test]
    fn test_text_capture_rejects_empty_body() {
        let base_path = env::temp_dir().join(format!(
            "archivr-text-empty-body-test-{}",
            Local::now().format("%Y%m%d%H%M%S%3f")
        ));
        let _ = fs::remove_dir_all(&base_path);
        fs::create_dir_all(&base_path).unwrap();

        let store_path = base_path.join("store");
        let archive_path = base_path.join(".archivr");
        archive::initialize_store_directories(&store_path).unwrap();
        fs::create_dir_all(&archive_path).unwrap();
        fs::write(archive_path.join("name"), "test-archive").unwrap();
        fs::write(
            archive_path.join("store_path"),
            store_path.to_str().unwrap(),
        )
        .unwrap();

        let archive_paths = ArchivePaths {
            archive_path,
            spool_path: crate::spool::spool_path(&store_path),
            cache_path: crate::spool::cache_path(&store_path),
            store_path,
            name: "test-archive".to_string(),
        };

        let result = perform_text_capture(&archive_paths, "Some Title", "", "text/plain", None);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("body must not be empty")
        );

        // Clean up
        let _ = fs::remove_dir_all(&base_path);
    }

    #[test]
    fn test_text_capture_rejects_bad_mime() {
        let base_path = env::temp_dir().join(format!(
            "archivr-text-bad-mime-test-{}",
            Local::now().format("%Y%m%d%H%M%S%3f")
        ));
        let _ = fs::remove_dir_all(&base_path);
        fs::create_dir_all(&base_path).unwrap();

        let store_path = base_path.join("store");
        let archive_path = base_path.join(".archivr");
        archive::initialize_store_directories(&store_path).unwrap();
        fs::create_dir_all(&archive_path).unwrap();
        fs::write(archive_path.join("name"), "test-archive").unwrap();
        fs::write(
            archive_path.join("store_path"),
            store_path.to_str().unwrap(),
        )
        .unwrap();

        let archive_paths = ArchivePaths {
            archive_path,
            spool_path: crate::spool::spool_path(&store_path),
            cache_path: crate::spool::cache_path(&store_path),
            store_path,
            name: "test-archive".to_string(),
        };

        let result = perform_text_capture(&archive_paths, "Title", "Body", "text/html", None);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("unsupported MIME type")
        );

        // Clean up
        let _ = fs::remove_dir_all(&base_path);
    }

    #[test]
    fn test_initialize_store_directories() {
        let store_path = env::temp_dir().join(format!(
            "archivr-test-{}",
            Local::now().format("%Y%m%d%H%M%S%3f")
        ));

        archive::initialize_store_directories(&store_path).unwrap();

        assert!(store_path.join("raw").is_dir());
        assert!(!store_path.join("raw_tweets").exists());
        assert!(!store_path.join("structured").exists());
        assert!(store_path.join("temp").is_dir());
        assert!(!store_path.join("tmp").exists());

        fs::remove_dir_all(store_path).unwrap();
    }

    #[test]
    fn test_record_tweet_entry_links_json_and_raw_artifacts() {
        let temp = tempfile::tempdir().unwrap();
        let archive_paths = archive::initialize_archive(
            temp.path(),
            &temp.path().join("store"),
            "Tweet summary test",
            false,
        )
        .unwrap();
        let store_path = &archive_paths.store_path;
        let conn = database::open_or_initialize(&archive_paths.archive_path).unwrap();
        let avatar = crate::ingest::ingest_bytes(
            &conn,
            store_path,
            b"avatar",
            Some("jpg"),
            Some("image/jpeg"),
        )
        .unwrap();
        let media = crate::ingest::ingest_bytes(
            &conn,
            store_path,
            b"media",
            Some("jpeg"),
            Some("image/jpeg"),
        )
        .unwrap();
        // Identical bytes under another extension must embed the exact canonical path.
        let duplicate = crate::ingest::ingest_bytes(
            &conn,
            store_path,
            b"media",
            Some("jpg"),
            Some("image/jpeg"),
        )
        .unwrap();
        assert_eq!(duplicate.raw_relpath, media.raw_relpath);
        let json = serde_json::json!({
            "id":"123","full_text":"Tweet body for summary selection.",
            "author":{"avatar_local_path":avatar.raw_relpath},
            "entities":{"media":[{"local_path":duplicate.raw_relpath}]}
        })
        .to_string();
        let tweet = crate::ingest::ingest_bytes(
            &conn,
            store_path,
            json.as_bytes(),
            Some("json"),
            Some("application/json"),
        )
        .unwrap();
        let user_id = database::ensure_default_user(&conn).unwrap();
        let run = database::create_archive_run(&conn, user_id, 1).unwrap();
        let item = database::create_archive_run_item(
            &conn,
            run.id,
            None,
            0,
            "tweet:123",
            None,
            "x",
            "tweet",
        )
        .unwrap();

        let entry = record_tweet_entry(
            &conn,
            &crate::blob_reader::LocalBlobReader::new(store_path),
            user_id,
            &run,
            &item,
            "tweet:123",
            Source::Tweet,
            "123",
            std::slice::from_ref(&tweet.raw_relpath),
            None,
        )
        .unwrap();
        database::finish_archive_run(&conn, run.id).unwrap();

        let artifact_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM entry_artifacts WHERE entry_id = ?1",
                [entry.id],
                |row| row.get(0),
            )
            .unwrap();
        let blob_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM blobs", [], |row| row.get(0))
            .unwrap();
        let run_status: String = conn
            .query_row(
                "SELECT status FROM archive_runs WHERE id = ?1",
                [run.id],
                |row| row.get(0),
            )
            .unwrap();

        assert_eq!(artifact_count, 3);
        assert_eq!(blob_count, 3);
        let media_mime: Option<String> = conn
            .query_row(
                "SELECT b.mime_type FROM entry_artifacts ea JOIN blobs b ON b.id = ea.blob_id WHERE ea.entry_id = ?1 AND ea.artifact_role = 'media'",
                [entry.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(media_mime.as_deref(), Some("image/jpeg"));
        let summary_input = crate::summarizer::build_summary_input(
            &archive_paths,
            &crate::blob_reader::LocalBlobReader::new(&archive_paths.store_path),
            &entry.entry_uid,
            crate::summarizer::SummaryBuildOptions {
                include_images: true,
            },
        )
        .unwrap();
        assert_eq!(summary_input.request.images.len(), 1);
        assert_eq!(summary_input.request.images[0].mime_type, "image/jpeg");
        assert_eq!(run_status, "completed");
        assert!(entry.structured_root_relpath.is_empty());
        assert!(!store_path.join("raw_tweets").exists());
        assert!(!store_path.join("structured").exists());
        let relpath: String = conn
            .query_row(
                "SELECT relpath FROM entry_artifacts WHERE entry_id=?1 AND artifact_role='media'",
                [entry.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(relpath, media.raw_relpath);

        // A legacy artifact can retain a different extension from the canonical blob.
        let alias = media.raw_relpath.replace(".jpeg", ".jpg");
        conn.execute(
            "UPDATE entry_artifacts SET relpath=?1 WHERE entry_id=?2 AND artifact_role='media'",
            rusqlite::params![alias, entry.id],
        )
        .unwrap();
        let legacy_json = json.replace(&media.raw_relpath, &alias);
        let legacy_tweet = crate::ingest::ingest_bytes(
            &conn,
            store_path,
            legacy_json.as_bytes(),
            Some("json"),
            Some("application/json"),
        )
        .unwrap();
        register_tweet_artifacts(
            &conn,
            &crate::blob_reader::LocalBlobReader::new(store_path),
            entry.id,
            std::slice::from_ref(&legacy_tweet.raw_relpath),
            None,
        )
        .unwrap();
        let linked: i64 = conn.query_row(
            "SELECT blob_id FROM entry_artifacts WHERE entry_id=?1 AND artifact_role='media' AND relpath=?2 ORDER BY id DESC LIMIT 1",
            rusqlite::params![entry.id, alias],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(linked, media.blob_id);
        let blob = crate::blob_reader::BlobReader::materialize(
            &crate::blob_reader::LocalBlobReader::new(store_path),
            &legacy_tweet.raw_relpath,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(blob.path()).unwrap(), legacy_json);
    }

    mod title_tests {
        use super::*;

        fn meta(
            author: Option<&str>,
            title: Option<&str>,
            caption: Option<&str>,
            subreddit: Option<&str>,
            post_author: Option<&str>,
        ) -> PlatformMetadata {
            PlatformMetadata {
                author: author.map(str::to_string),
                title: title.map(str::to_string),
                caption: caption.map(str::to_string),
                subreddit: subreddit.map(str::to_string),
                post_author: post_author.map(str::to_string),
            }
        }

        #[test]
        fn youtube_video_uses_title() {
            let m = meta(None, Some("How to Rust"), None, None, None);
            assert_eq!(
                generate_entry_title(Source::YouTubeVideo, &m),
                "How to Rust"
            );
        }

        #[test]
        fn youtube_video_fallback() {
            let m = meta(None, None, None, None, None);
            assert_eq!(
                generate_entry_title(Source::YouTubeVideo, &m),
                "YouTube Video"
            );
        }

        #[test]
        fn youtube_playlist_uses_title() {
            let m = meta(None, Some("Rust Tutorial Series"), None, None, None);
            assert_eq!(
                generate_entry_title(Source::YouTubePlaylist, &m),
                "Rust Tutorial Series"
            );
        }

        #[test]
        fn youtube_channel_uses_author() {
            let m = meta(Some("Rust By Example"), None, None, None, None);
            assert_eq!(
                generate_entry_title(Source::YouTubeChannel, &m),
                "Archival of Rust By Example"
            );
        }

        #[test]
        fn x_media_uses_author() {
            let m = meta(Some("alice"), None, None, None, None);
            assert_eq!(generate_entry_title(Source::X, &m), "X Media by alice");
        }

        #[test]
        fn tweet_uses_excerpt_and_author() {
            let m = meta(Some("alice"), None, Some("Hello world"), None, None);
            assert_eq!(
                generate_entry_title(Source::Tweet, &m),
                "Hello world \u{2014} @alice"
            );
        }

        #[test]
        fn tweet_truncates_long_caption() {
            let long = "a".repeat(150);
            let m = meta(Some("bob"), None, Some(&long), None, None);
            let title = generate_entry_title(Source::Tweet, &m);
            assert!(title.starts_with(&"a".repeat(100)));
            assert!(title.contains("..."));
            assert!(title.ends_with("\u{2014} @bob"));
        }

        #[test]
        fn tweet_caption_cuts_on_char_boundary() {
            // 98 ASCII bytes + 3-byte '眼' straddles byte 100 (the reported panic).
            let cjk = format!("{}{}", "a".repeat(98), "眼".repeat(10));
            let m = meta(Some("bob"), None, Some(&cjk), None, None);
            assert_eq!(
                m.caption_excerpt().as_deref(),
                Some(format!("{}{}...", "a".repeat(98), "眼".repeat(2))).as_deref()
            );

            // Emoji (4 bytes each): 101 chars are cut to 100 chars, not 100 bytes.
            let emoji = "😀".repeat(101);
            let m = meta(Some("bob"), None, Some(&emoji), None, None);
            assert_eq!(
                m.caption_excerpt(),
                Some(format!("{}...", "😀".repeat(100)))
            );

            // Exactly 100 multi-byte chars (>100 bytes) is not truncated.
            let exact = "眼".repeat(100);
            let m = meta(Some("bob"), None, Some(&exact), None, None);
            assert_eq!(m.caption_excerpt(), Some(exact));
        }

        #[test]
        fn tweet_thread_uses_author() {
            let m = meta(Some("bob"), None, None, None, None);
            assert_eq!(
                generate_entry_title(Source::TweetThread, &m),
                "Thread by @bob"
            );
        }

        #[test]
        fn instagram_uses_author() {
            let m = meta(Some("photographer"), None, None, None, None);
            assert_eq!(
                generate_entry_title(Source::Instagram, &m),
                "Post by @photographer"
            );
        }

        #[test]
        fn facebook_uses_author_no_at() {
            let m = meta(Some("John Doe"), None, None, None, None);
            assert_eq!(
                generate_entry_title(Source::Facebook, &m),
                "Post by John Doe"
            );
        }

        #[test]
        fn tiktok_uses_author() {
            let m = meta(Some("dancemaster"), None, None, None, None);
            assert_eq!(
                generate_entry_title(Source::TikTok, &m),
                "TikTok by @dancemaster"
            );
        }

        #[test]
        fn reddit_full_fields() {
            let m = meta(
                None,
                Some("My first Rust project"),
                None,
                Some("rust"),
                Some("newbie"),
            );
            assert_eq!(
                generate_entry_title(Source::Reddit, &m),
                "My first Rust project \u{2014} r/rust (u/newbie)"
            );
        }

        #[test]
        fn snapchat_uses_author() {
            let m = meta(Some("snapuser"), None, None, None, None);
            assert_eq!(
                generate_entry_title(Source::Snapchat, &m),
                "Snap by snapuser"
            );
        }

        #[test]
        fn local_uses_title_field() {
            let m = meta(None, Some("document.pdf"), None, None, None);
            assert_eq!(generate_entry_title(Source::Local, &m), "document.pdf");
        }

        #[test]
        fn all_none_falls_back() {
            let m = meta(None, None, None, None, None);
            assert!(!generate_entry_title(Source::Instagram, &m).is_empty());
        }

        #[test]
        fn tweet_title_extracted_from_json() {
            let json = r#"{
                "full_text": "Hello Rust world, this is a test tweet",
                "author": { "screen_name": "rustacean", "name": "The Rustacean" }
            }"#;
            let meta = tweet_metadata_from_json(json);
            assert_eq!(meta.author, Some("rustacean".to_string()));
            assert_eq!(
                meta.caption,
                Some("Hello Rust world, this is a test tweet".to_string())
            );
            assert_eq!(meta.title, None);
        }
        #[test]
        fn tweet_title_extracted_from_json_with_escapes() {
            let json = r#"{
                "full_text": "First line\n\nSecond line with \"quotes\"",
                "author": { "screen_name": "rustacean", "name": "The Rustacean" }
            }"#;
            let meta = tweet_metadata_from_json(json);
            assert_eq!(meta.author, Some("rustacean".to_string()));
            assert_eq!(
                meta.caption,
                Some("First line\n\nSecond line with \"quotes\"".to_string())
            );
            assert_eq!(meta.title, None);
        }

        #[test]
        fn tweet_prefers_article_title() {
            let m = meta(
                Some("undefinedKi"),
                Some("Why Boring Wins"),
                Some("https://t.co/sDrzjUhCzy"),
                None,
                None,
            );
            assert_eq!(
                generate_entry_title(Source::Tweet, &m),
                "Why Boring Wins \u{2014} @undefinedKi"
            );
        }

        #[test]
        fn tweet_blank_article_title_falls_back_to_caption() {
            let m = meta(Some("alice"), Some("   "), Some("Hello"), None, None);
            assert_eq!(
                generate_entry_title(Source::Tweet, &m),
                "Hello \u{2014} @alice"
            );
        }

        #[test]
        fn tweet_title_extracted_from_x_article_json() {
            let json = r#"{"full_text":"https://t.co/sDrzjUhCzy","author":{"screen_name":"undefinedKi"},"is_article":true,"article":{"title":"  Why Boring Wins ","plain_text":"body"}}"#;
            let meta = tweet_metadata_from_json(json);
            assert_eq!(meta.title.as_deref(), Some("Why Boring Wins"));
            assert_eq!(meta.caption.as_deref(), Some("https://t.co/sDrzjUhCzy"));
            assert_eq!(
                generate_entry_title(Source::Tweet, &meta),
                "Why Boring Wins \u{2014} @undefinedKi"
            );
        }
    }

    mod x_article_backfill_tests {
        use super::*;

        const ARTICLE_JSON: &str = r#"{"full_text":"https://t.co/sDrzjUhCzy","author":{"screen_name":"undefinedKi"},"is_article":true,"article":{"title":"Why Boring Wins","plain_text":"body"}}"#;
        const PLAIN_LINK_JSON: &str =
            r#"{"full_text":"https://t.co/sDrzjUhCzy","author":{"screen_name":"undefinedKi"}}"#;
        const LEGACY: &str = "https://t.co/sDrzjUhCzy \u{2014} @undefinedKi";

        struct Fixture {
            _temp: tempfile::TempDir,
            paths: archive::ArchivePaths,
            conn: rusqlite::Connection,
            entry: database::ArchivedEntry,
        }

        fn fixture(tweet_json: &str) -> Fixture {
            let temp = tempfile::tempdir().unwrap();
            let paths = archive::initialize_archive(
                temp.path(),
                &temp.path().join("store"),
                "X Article backfill test",
                false,
            )
            .unwrap();
            let conn = database::open_or_initialize(&paths.archive_path).unwrap();
            let mut json: serde_json::Value = serde_json::from_str(tweet_json).unwrap();
            json["id"] = serde_json::Value::String("555".into());
            let blob = crate::ingest::ingest_bytes(
                &conn,
                &paths.store_path,
                json.to_string().as_bytes(),
                Some("json"),
                Some("application/json"),
            )
            .unwrap();
            let user_id = database::ensure_default_user(&conn).unwrap();
            let run = database::create_archive_run(&conn, user_id, 1).unwrap();
            let item = database::create_archive_run_item(
                &conn,
                run.id,
                None,
                0,
                "tweet:555",
                None,
                "x",
                "tweet",
            )
            .unwrap();
            let entry = record_tweet_entry(
                &conn,
                &crate::blob_reader::LocalBlobReader::new(&paths.store_path),
                user_id,
                &run,
                &item,
                "tweet:555",
                Source::Tweet,
                "555",
                &[blob.raw_relpath],
                None,
            )
            .unwrap();
            Fixture {
                _temp: temp,
                paths,
                conn,
                entry,
            }
        }

        impl Fixture {
            fn set_title(&self, title: &str) {
                database::update_entry_title(&self.conn, &self.entry.entry_uid, Some(title))
                    .unwrap();
            }

            fn title(&self) -> String {
                self.conn
                    .query_row(
                        "SELECT title FROM archived_entries WHERE id = ?1",
                        [self.entry.id],
                        |row| row.get(0),
                    )
                    .unwrap()
            }
        }

        #[test]
        fn new_capture_of_article_uses_article_title() {
            let f = fixture(ARTICLE_JSON);
            assert_eq!(f.title(), "Why Boring Wins \u{2014} @undefinedKi");
        }

        #[test]
        fn backfill_retitles_legacy_bare_link_article_and_is_idempotent() {
            let f = fixture(ARTICLE_JSON);
            f.set_title(LEGACY);
            assert_eq!(
                backfill_x_article_titles(
                    &f.paths,
                    &crate::blob_reader::LocalBlobReader::new(&f.paths.store_path)
                )
                .unwrap(),
                1
            );
            assert_eq!(f.title(), "Why Boring Wins \u{2014} @undefinedKi");
            assert_eq!(
                backfill_x_article_titles(
                    &f.paths,
                    &crate::blob_reader::LocalBlobReader::new(&f.paths.store_path)
                )
                .unwrap(),
                0
            );
            assert_eq!(f.title(), "Why Boring Wins \u{2014} @undefinedKi");
        }

        #[test]
        fn backfill_preserves_user_edited_title() {
            let f = fixture(ARTICLE_JSON);
            f.set_title("My notes");
            assert_eq!(
                backfill_x_article_titles(
                    &f.paths,
                    &crate::blob_reader::LocalBlobReader::new(&f.paths.store_path)
                )
                .unwrap(),
                0
            );
            assert_eq!(f.title(), "My notes");

            f.set_title("https://t.co/sDrzjUhCzy \u{2014} my pick");
            assert_eq!(
                backfill_x_article_titles(
                    &f.paths,
                    &crate::blob_reader::LocalBlobReader::new(&f.paths.store_path)
                )
                .unwrap(),
                0
            );
            assert_eq!(f.title(), "https://t.co/sDrzjUhCzy \u{2014} my pick");
        }

        #[test]
        fn backfill_ignores_bare_link_tweet_without_article() {
            let f = fixture(PLAIN_LINK_JSON);
            assert_eq!(f.title(), LEGACY);
            assert_eq!(
                backfill_x_article_titles(
                    &f.paths,
                    &crate::blob_reader::LocalBlobReader::new(&f.paths.store_path)
                )
                .unwrap(),
                0
            );
            assert_eq!(f.title(), LEGACY);
        }

        #[test]
        fn backfill_skips_missing_raw_json() {
            let f = fixture(ARTICLE_JSON);
            let relpath = database::tweet_artifact_relpath(&f.conn, f.entry.id, "555")
                .unwrap()
                .unwrap();
            fs::remove_file(f.paths.store_path.join(relpath)).unwrap();
            f.set_title(LEGACY);
            assert_eq!(
                backfill_x_article_titles(
                    &f.paths,
                    &crate::blob_reader::LocalBlobReader::new(&f.paths.store_path)
                )
                .unwrap(),
                0
            );
            assert_eq!(f.title(), LEGACY);
        }
    }

    #[test]
    fn source_metadata_webpage() {
        let (kind, entity, _) = source_metadata(Source::WebPage);
        assert_eq!(kind, "web");
        assert_eq!(entity, "page");
    }

    #[test]
    fn generate_entry_title_webpage_with_title() {
        let meta = PlatformMetadata {
            title: Some("Paul Graham \u{2014} Great Work".to_string()),
            ..Default::default()
        };
        assert_eq!(
            generate_entry_title(Source::WebPage, &meta),
            "Paul Graham \u{2014} Great Work"
        );
    }

    #[test]
    fn generate_entry_title_webpage_fallback() {
        let meta = PlatformMetadata::default();
        assert_eq!(
            generate_entry_title(Source::WebPage, &meta),
            "Archived Web Page"
        );
    }

    #[test]
    fn locator_to_playlist_url_accepts_playlist_shorthands() {
        // yt: playlist shorthand
        assert_eq!(
            locator_to_playlist_url("yt:playlist/PLtest123"),
            Some("https://www.youtube.com/playlist?list=PLtest123".to_string()),
        );
        // YouTube Music playlist shorthand
        assert_eq!(
            locator_to_playlist_url("ytm:playlist/PLmus456"),
            Some("https://music.youtube.com/playlist?list=PLmus456".to_string()),
        );
        // Full YT playlist URL passes through (expand_shorthand_to_url is identity for full URLs)
        let full = "https://www.youtube.com/playlist?list=PLabc";
        assert_eq!(locator_to_playlist_url(full), Some(full.to_string()));
    }

    #[test]
    fn locator_to_playlist_url_accepts_channel_shorthands() {
        let url = locator_to_playlist_url("yt:@MyChan");
        assert!(url.is_some(), "channel @ shorthand should return Some");
        let u = url.unwrap();
        assert!(u.contains("youtube.com"), "should be a youtube URL: {u}");
    }

    #[test]
    fn locator_to_playlist_url_rejects_non_playlist_sources() {
        // Single video
        assert_eq!(locator_to_playlist_url("yt:dQw4w9WgXcQ"), None);
        // Tweet
        assert_eq!(locator_to_playlist_url("tweet:1234567890"), None);
        // YTM track
        assert_eq!(locator_to_playlist_url("ytm:MntbN1DdEP0"), None);
        // Plain web URL
        assert_eq!(locator_to_playlist_url("https://example.com/page"), None);
    }

    mod freedium_supported_url_tests {
        use super::is_freedium_supported_url;

        #[test]
        fn medium_bare_domain() {
            assert!(is_freedium_supported_url("https://medium.com/some/article"));
        }

        #[test]
        fn medium_subdomain() {
            // Custom Medium publication domains use *.medium.com
            assert!(is_freedium_supported_url(
                "https://towardsdatascience.medium.com/article-slug-abc123"
            ));
        }

        #[test]
        fn nytimes() {
            assert!(is_freedium_supported_url(
                "https://www.nytimes.com/2024/01/01/tech/ai.html"
            ));
        }

        #[test]
        fn washingtonpost() {
            assert!(is_freedium_supported_url(
                "https://www.washingtonpost.com/technology/article"
            ));
        }

        #[test]
        fn bloomberg() {
            assert!(is_freedium_supported_url(
                "https://bloomberg.com/news/articles/2024-01-01/story"
            ));
        }

        #[test]
        fn reuters() {
            assert!(is_freedium_supported_url(
                "https://www.reuters.com/technology/story-2024"
            ));
        }

        #[test]
        fn economist() {
            assert!(is_freedium_supported_url(
                "https://www.economist.com/science-and-technology/2024/01/01/article"
            ));
        }

        #[test]
        fn financial_times() {
            assert!(is_freedium_supported_url(
                "https://www.ft.com/content/some-uuid"
            ));
        }

        #[test]
        fn non_paywall_site_rejected() {
            // The original bug: borretti.me was incorrectly routed through Freedium
            assert!(!is_freedium_supported_url(
                "https://borretti.me/article/notes-on-managing-adhd"
            ));
        }

        #[test]
        fn generic_url_rejected() {
            assert!(!is_freedium_supported_url("https://example.com/page"));
        }

        #[test]
        fn freedium_mirror_itself_rejected() {
            // Existing check already blocks mirror re-wrapping, but belt-and-suspenders
            assert!(!is_freedium_supported_url(
                "https://freedium-mirror.cfd/https://medium.com/article"
            ));
        }

        #[test]
        fn unparseable_url_rejected() {
            assert!(!is_freedium_supported_url("not a url at all"));
        }

        #[test]
        fn lookalike_subdomain_rejected() {
            // "notmedium.com" should not match due to the dot-prefix check
            assert!(!is_freedium_supported_url("https://notmedium.com/article"));
        }
    }

    #[test]
    fn capture_config_default_downloads_subtitles() {
        let config = CaptureConfig::default();
        assert!(config.download_subtitles);
        assert!(config.cookie_rules.is_empty());
        assert!(!config.reader_mode);
        assert!(!config.via_freedium);
        assert!(!config.sync);
        assert!(config.per_item_quality.is_empty());
        assert_eq!(config.ublock_enabled, None);
        assert_eq!(config.cookie_ext_enabled, None);
        assert_eq!(config.modal_closer_enabled, None);
    }

    #[test]
    fn webpage_records_media_and_eot_font_as_entry_blobs() {
        use base64::Engine as _;

        let dir = tempfile::tempdir().unwrap();
        let paths =
            archive::initialize_archive(dir.path(), &dir.path().join("store"), "page", false)
                .unwrap();
        let conn = database::open_or_initialize(&paths.archive_path).unwrap();
        let user_id = database::ensure_default_user(&conn).unwrap();
        let run = database::create_archive_run(&conn, user_id, 1).unwrap();
        let locator = "https://example.com/page";
        let item =
            database::create_archive_run_item(&conn, run.id, None, 0, locator, None, "web", "page")
                .unwrap();
        let timestamp = "page-media-record";
        let temp_dir = crate::spool::spool_path(&paths.store_path).join(timestamp);
        fs::create_dir_all(&temp_dir).unwrap();

        let media_bytes = b"archived audio";
        let sha256 = crate::hash::hash_bytes(media_bytes);
        let raw_relpath = format!("raw/{}/{}/{sha256}.mp3", &sha256[..1], &sha256[1..2]);
        let raw_file = paths.store_path.join(&raw_relpath);
        fs::create_dir_all(raw_file.parent().unwrap()).unwrap();
        fs::write(&raw_file, media_bytes).unwrap();
        crate::ingest::ingest_file(&conn, &paths.store_path, &raw_file, Some("audio/mpeg"))
            .unwrap();
        let font_data = base64::engine::general_purpose::STANDARD.encode(b"EOT font");
        let html = format!(
            "<title>Media page</title><style>@font-face{{src:url(data:application/vnd.ms-fontobject;base64,{font_data})}}</style><audio src=\"/api/archives/archive/blobs/{sha256}\"></audio>"
        );
        let (html, fonts) = downloader::font_extractor::extract_and_rewrite(
            &conn,
            &html,
            &paths.store_path,
            "archive",
        )
        .unwrap();
        let temp_html = temp_dir.join(format!("{timestamp}.html"));
        fs::write(&temp_html, &html).unwrap();
        let staged = StagedWebPage {
            timestamp: timestamp.to_string(),
            temp_html,
            html_hash: crate::hash::hash_bytes(html.as_bytes()),
            byte_size: html.len() as i64,
            title: Some("Media page".to_string()),
            fonts,
            media: vec![downloader::page_media::ArchivedMedia {
                sha256: sha256.clone(),
                ext: ".mp3".to_string(),
                byte_size: media_bytes.len() as i64,
                raw_relpath: raw_relpath.clone(),
                mime_type: Some("audio/mpeg".to_string()),
            }],
            favicon: None,
            ublock_skipped: false,
            cookie_ext_skipped: false,
            links: None,
        };
        let (entry, _) = record_web_page(
            &conn,
            &paths.store_path,
            user_id,
            &run,
            &item,
            locator,
            locator,
            staged,
            None,
            locator_source_metadata(locator, locator),
        )
        .unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT ea.artifact_role, b.mime_type, b.sha256, b.raw_relpath \
             FROM entry_artifacts ea JOIN blobs b ON b.id = ea.blob_id \
             WHERE ea.entry_id = ?1 ORDER BY ea.id",
            )
            .unwrap();
        let artifacts = stmt
            .query_map([entry.id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(artifacts.len(), 3);
        assert_eq!(artifacts[1].0, "font");
        assert_eq!(
            artifacts[1].1.as_deref(),
            Some("application/vnd.ms-fontobject")
        );
        assert_eq!(
            artifacts[2],
            (
                "page_media".to_string(),
                Some("audio/mpeg".to_string()),
                sha256,
                raw_relpath,
            )
        );
        assert_eq!(
            fs::read_to_string(paths.store_path.join(&artifacts[0].3)).unwrap(),
            html,
        );
        assert!(!temp_dir.exists());
    }

    #[test]
    fn subtitle_request_only_for_youtube_video_when_enabled() {
        let meta =
            r#"{"language":"en","subtitles":{"en":[{"ext":"vtt"}]},"automatic_captions":{}}"#;
        let enabled = CaptureConfig::default();
        let disabled = CaptureConfig {
            download_subtitles: false,
            ..CaptureConfig::default()
        };
        assert!(subtitle_request_for(Source::YouTubeVideo, &enabled, Some(meta)).is_some());
        assert!(subtitle_request_for(Source::YouTubeVideo, &disabled, Some(meta)).is_none());
        for source in [Source::TikTok, Source::YouTubeMusicTrack, Source::X] {
            assert!(
                subtitle_request_for(source, &enabled, Some(meta)).is_none(),
                "{source:?} must not request subtitles"
            );
        }
    }
}
