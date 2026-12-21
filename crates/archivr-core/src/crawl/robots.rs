//! robots.txt parsing and matching (RFC 9309).

use std::{collections::HashMap, io::Read, time::Duration};

use reqwest::Url;

use crate::downloader::{cookies::cookies_to_header, http::USER_AGENT};
use crate::net_guard::{
    EgressPolicy, Fetched, HopAuthorizer,
    redirect::{guarded_client, send_guarded},
};

/// RFC 9309 asks crawlers to follow at least five robots.txt redirects.
const ROBOTS_MAX_REDIRECTS: usize = 5;

const ROBOTS_MAX_BYTES: u64 = 500 * 1024;
const ROBOTS_TIMEOUT: Duration = Duration::from_secs(15);

/// Rules that apply to archivr on one origin.
#[derive(Debug, Clone, PartialEq)]
pub struct Robots {
    allow_all: bool,
    disallow_all: bool,
    rules: Vec<(bool, String)>,
    pub crawl_delay: Option<Duration>,
}

#[derive(Default)]
struct Group {
    agents: Vec<String>,
    rules: Vec<(bool, String)>,
    crawl_delay: Option<Duration>,
}

impl Robots {
    pub fn allow_all() -> Self {
        Self {
            allow_all: true,
            disallow_all: false,
            rules: Vec::new(),
            crawl_delay: None,
        }
    }

    /// Used when robots.txt is unreachable: nothing but robots.txt itself is allowed.
    pub fn disallow_all() -> Self {
        Self {
            allow_all: false,
            disallow_all: true,
            rules: Vec::new(),
            crawl_delay: None,
        }
    }

    /// Parses `body`, selecting the groups for `product_token`, else `*`, else allowing all.
    pub fn parse(body: &str, product_token: &str) -> Self {
        let mut groups: Vec<Group> = Vec::new();
        let mut collecting_agents = false;
        for line in body.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            match key.as_str() {
                "user-agent" => {
                    if !collecting_agents {
                        groups.push(Group::default());
                        collecting_agents = true;
                    }
                    if let Some(group) = groups.last_mut() {
                        group.agents.push(value.to_ascii_lowercase());
                    }
                }
                "allow" | "disallow" | "crawl-delay" => {
                    collecting_agents = false;
                    let Some(group) = groups.last_mut() else {
                        continue;
                    };
                    if key == "crawl-delay" {
                        if let Ok(secs) = value.parse::<f64>()
                            && secs.is_finite()
                            && secs >= 0.0
                        {
                            group.crawl_delay = Some(Duration::from_secs_f64(secs.min(86_400.0)));
                        }
                    } else if !value.is_empty() {
                        group.rules.push((key == "allow", value.to_string()));
                    }
                }
                _ => {}
            }
        }

        let token = product_token.to_ascii_lowercase();
        let mut selected: Vec<&Group> = groups
            .iter()
            .filter(|g| g.agents.contains(&token))
            .collect();
        if selected.is_empty() {
            selected = groups
                .iter()
                .filter(|g| g.agents.iter().any(|a| a == "*"))
                .collect();
        }
        let rules: Vec<(bool, String)> = selected
            .iter()
            .flat_map(|g| g.rules.iter().cloned())
            .collect();
        Self {
            allow_all: rules.is_empty(),
            disallow_all: false,
            rules,
            crawl_delay: selected.iter().find_map(|g| g.crawl_delay),
        }
    }

    /// Longest matching pattern wins; Allow wins ties. `/robots.txt` is always allowed.
    pub fn is_allowed(&self, url: &Url) -> bool {
        let path = url.path();
        if path == "/robots.txt" || self.allow_all {
            return true;
        }
        if self.disallow_all {
            return false;
        }
        let target = match url.query() {
            Some(q) => format!("{path}?{q}"),
            None => path.to_string(),
        };
        let mut best: Option<(usize, bool)> = None;
        for (allow, pattern) in &self.rules {
            if !pattern_matches(pattern, &target) {
                continue;
            }
            let len = pattern.len();
            best = match best {
                Some((best_len, best_allow))
                    if best_len > len || (best_len == len && (best_allow || !allow)) =>
                {
                    Some((best_len, best_allow))
                }
                _ => Some((len, *allow)),
            };
        }
        best.is_none_or(|(_, allow)| allow)
    }
}

/// Matches a robots.txt path pattern: `*` is any sequence, a trailing `$`
/// anchors the end, otherwise the pattern is a prefix.
fn pattern_matches(pattern: &str, target: &str) -> bool {
    let (pattern, anchored) = match pattern.strip_suffix('$') {
        Some(p) => (p, true),
        None => (pattern, false),
    };
    let pat = pattern.as_bytes();
    let text = target.as_bytes();
    let (mut p, mut t) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    loop {
        if p == pat.len() && (!anchored || t == text.len()) {
            return true;
        }
        if p < pat.len() && pat[p] == b'*' {
            star = Some((p, t));
            p += 1;
            continue;
        }
        if p < pat.len() && t < text.len() && pat[p] == text[t] {
            p += 1;
            t += 1;
            continue;
        }
        match star {
            Some((sp, st)) if st < text.len() => {
                star = Some((sp, st + 1));
                p = sp + 1;
                t = st + 1;
            }
            _ => return false,
        }
    }
}

/// Outcome of fetching `/robots.txt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RobotsFetch {
    Found(String),
    /// 4xx: no restrictions.
    NotFound,
    /// 5xx or network failure: treat the origin as fully disallowed.
    Unavailable,
}

/// Fetches `{origin}/robots.txt` (5 redirects, 15 s, 500 KiB body cap).
pub fn fetch(origin: &Url, cookies: &HashMap<String, String>) -> RobotsFetch {
    let Ok(robots_url) = origin.join("/robots.txt") else {
        return RobotsFetch::Unavailable;
    };
    let Ok(client) = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(5))
        .timeout(ROBOTS_TIMEOUT)
        .user_agent(USER_AGENT)
        .build()
    else {
        return RobotsFetch::Unavailable;
    };
    let mut request = client.get(robots_url.clone());
    let cookie_header = cookies_to_header(cookies);
    if !cookie_header.is_empty() {
        request = request.header(reqwest::header::COOKIE, cookie_header);
    }
    let response = match request.send() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("warn: crawl robots.txt fetch failed for {robots_url}: {e}");
            return RobotsFetch::Unavailable;
        }
    };
    robots_from_response(response, &robots_url)
}

/// [`fetch`] under the crawl's redirect and egress rules: hops are decided
/// by `auth` (cookies re-resolved per hop) and every address passes `egress`.
/// A redirect the crawl may not follow, or more than five, counts as
/// "unavailable" in RFC 9309's sense (no rules, [`RobotsFetch::NotFound`]);
/// the refused target is never requested.
pub fn fetch_guarded(origin: &Url, auth: &dyn HopAuthorizer, egress: &EgressPolicy) -> RobotsFetch {
    let Ok(robots_url) = origin.join("/robots.txt") else {
        return RobotsFetch::Unavailable;
    };
    let Ok(client) = guarded_client(egress, Some(ROBOTS_TIMEOUT)) else {
        return RobotsFetch::Unavailable;
    };
    match send_guarded(
        &client,
        reqwest::Method::GET,
        &robots_url,
        auth,
        egress,
        ROBOTS_MAX_REDIRECTS,
        ROBOTS_TIMEOUT,
    ) {
        Ok(Fetched::Done(response)) => robots_from_response(response, &robots_url),
        Ok(Fetched::RedirectBlocked { target, reason, .. }) => {
            eprintln!(
                "info: crawl robots.txt redirect from {robots_url} to {target} not followed ({}); no robots rules apply",
                reason.as_str()
            );
            RobotsFetch::NotFound
        }
        Err(e) => {
            eprintln!("warn: crawl robots.txt fetch failed for {robots_url}: {e:#}");
            RobotsFetch::Unavailable
        }
    }
}

fn robots_from_response(response: reqwest::blocking::Response, robots_url: &Url) -> RobotsFetch {
    let status = response.status();
    if status.is_client_error() {
        return RobotsFetch::NotFound;
    }
    if !status.is_success() {
        eprintln!("warn: crawl robots.txt returned HTTP {status} for {robots_url}");
        return RobotsFetch::Unavailable;
    }
    let mut body = Vec::new();
    if let Err(e) = response.take(ROBOTS_MAX_BYTES).read_to_end(&mut body) {
        eprintln!("warn: crawl robots.txt read failed for {robots_url}: {e}");
        return RobotsFetch::Unavailable;
    }
    RobotsFetch::Found(String::from_utf8_lossy(&body).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed(robots: &Robots, url: &str) -> bool {
        robots.is_allowed(&Url::parse(url).unwrap())
    }

    #[test]
    fn crawl_robots_group_selection() {
        let body =
            "User-agent: *\nDisallow: /private/\n\nUser-agent: Archivr\nDisallow: /archivr-only/\n";
        let robots = Robots::parse(body, "archivr");
        assert!(allowed(&robots, "https://e.com/private/x"));
        assert!(!allowed(&robots, "https://e.com/archivr-only/x"));

        let star_only = Robots::parse("User-agent: *\nDisallow: /private/\n", "archivr");
        assert!(!allowed(&star_only, "https://e.com/private/x"));
        assert!(allowed(&star_only, "https://e.com/public"));

        let other_only = Robots::parse("User-agent: googlebot\nDisallow: /\n", "archivr");
        assert!(allowed(&other_only, "https://e.com/anything"));

        let shared = Robots::parse(
            "User-agent: googlebot\nUser-agent: archivr\nDisallow: /shared/ # comment\n",
            "archivr",
        );
        assert!(!allowed(&shared, "https://e.com/shared/a"));
    }

    #[test]
    fn crawl_robots_longest_match_and_ties() {
        let robots = Robots::parse(
            "User-agent: *\nDisallow: /docs/\nAllow: /docs/public/\nDisallow: /same\nAllow: /same\n",
            "archivr",
        );
        assert!(!allowed(&robots, "https://e.com/docs/secret"));
        assert!(allowed(&robots, "https://e.com/docs/public/page"));
        assert!(allowed(&robots, "https://e.com/same"));
    }

    #[test]
    fn crawl_robots_wildcards_and_anchor() {
        let robots = Robots::parse(
            "User-agent: *\nDisallow: /*.pdf$\nDisallow: /search*q=\nDisallow:\n",
            "archivr",
        );
        assert!(!allowed(&robots, "https://e.com/files/a.pdf"));
        assert!(allowed(&robots, "https://e.com/files/a.pdf.html"));
        assert!(!allowed(&robots, "https://e.com/search?x=1&q=2"));
        assert!(allowed(&robots, "https://e.com/search"));
    }

    #[test]
    fn crawl_robots_empty_disallow_and_delay() {
        let robots = Robots::parse("User-agent: *\nDisallow:\nCrawl-delay: 2.5\n", "archivr");
        assert!(allowed(&robots, "https://e.com/anything"));
        assert_eq!(robots.crawl_delay, Some(Duration::from_millis(2500)));
        let all = Robots::parse("User-agent: *\nDisallow: /\n", "archivr");
        assert!(!allowed(&all, "https://e.com/x"));
        assert!(allowed(&all, "https://e.com/robots.txt"));
    }

    #[test]
    fn crawl_robots_fetch_guarded_respects_redirect_rules() {
        use crate::net_guard::redirect::tests::{fixture, no_auth, ok, redirect_to, test_policy};
        let target = fixture(|_| ok("text/plain", "User-agent: *\nDisallow: /\n"));
        let target_url = format!("http://other.test:{}/robots.txt", target.addr.port());
        let source = fixture(move |line| {
            if line.contains("/robots.txt") {
                redirect_to("/moved-robots.txt")
            } else {
                redirect_to(&target_url)
            }
        });
        let origin = Url::parse(&format!("http://seed.test:{}/", source.addr.port())).unwrap();
        // Same-origin hop followed, then the cross-host hop refused: no rules.
        assert_eq!(
            fetch_guarded(&origin, &no_auth(), &test_policy("other.test")),
            RobotsFetch::NotFound
        );
        assert_eq!(source.seen.lock().unwrap().len(), 2);
        assert!(target.seen.lock().unwrap().is_empty());

        let found = fixture(|_| ok("text/plain", "User-agent: *\nDisallow: /private/\n"));
        let origin = Url::parse(&format!("http://seed.test:{}/", found.addr.port())).unwrap();
        assert_eq!(
            fetch_guarded(&origin, &no_auth(), &test_policy("")),
            RobotsFetch::Found("User-agent: *\nDisallow: /private/\n".to_string())
        );
        // A private address that is not the seed is refused before any request.
        let origin = Url::parse(&format!("http://127.0.0.1:{}/", found.addr.port())).unwrap();
        assert_eq!(
            fetch_guarded(&origin, &no_auth(), &test_policy("")),
            RobotsFetch::Unavailable
        );
        assert_eq!(found.seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn crawl_robots_disallow_all_keeps_robots_txt() {
        let robots = Robots::disallow_all();
        assert!(!allowed(&robots, "https://e.com/"));
        assert!(allowed(&robots, "https://e.com/robots.txt"));
        assert!(allowed(&Robots::allow_all(), "https://e.com/x"));
    }
}
