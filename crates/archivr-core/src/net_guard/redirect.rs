//! Manual redirect following for crawl fetches.
//!
//! The client never follows redirects itself. Each hop is decided here before
//! the target is requested: the same exact origin is always followed; any
//! other target needs the crawl's [`HopAuthorizer`], and even then never an
//! HTTPS→HTTP downgrade or a port change on the same host. A refused hop
//! returns [`Fetched::RedirectBlocked`] without contacting the target.
//!
//! Request headers are rebuilt for every hop: the only credential archivr
//! sends is `Cookie`, taken from [`HopAuthorizer::cookies_for`] for that hop's
//! URL, so nothing set for one origin leaks into a redirect to another.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use reqwest::{Method, Url, blocking::Response};

use super::egress::{EgressBlocked, EgressPolicy, GuardedResolver, find_egress_blocked};
use crate::downloader::{cookies::cookies_to_header, http::USER_AGENT};

/// Most redirects a crawl fetch follows.
pub const MAX_REDIRECTS: usize = 10;

/// Outcome of a guarded fetch.
#[derive(Debug)]
pub enum Fetched<T> {
    Done(T),
    /// A redirect from `from` to `target` was refused; `target` was not requested.
    RedirectBlocked {
        from: Url,
        target: Url,
        reason: BlockReason,
    },
}

impl<T> Fetched<T> {
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Fetched<U> {
        match self {
            Self::Done(value) => Fetched::Done(f(value)),
            Self::RedirectBlocked {
                from,
                target,
                reason,
            } => Fetched::RedirectBlocked {
                from,
                target,
                reason,
            },
        }
    }
}

/// Why a redirect was not followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockReason {
    /// Another host the crawl has not approved.
    CrossHost,
    /// HTTPS to HTTP.
    Downgrade,
    /// Same host, different port.
    PortChange,
    /// Same host but another origin (e.g. scheme) or a non-HTTP scheme, not approved.
    Unauthorized,
    /// The target is a private or local address.
    Egress,
    TooManyRedirects,
}

impl BlockReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CrossHost => "cross_host",
            Self::Downgrade => "downgrade",
            Self::PortChange => "port_change",
            Self::Unauthorized => "unauthorized",
            Self::Egress => "egress",
            Self::TooManyRedirects => "too_many_redirects",
        }
    }
}

/// The crawl's decision for redirect hops and per-destination credentials.
pub trait HopAuthorizer {
    /// Whether a redirect from `from` to the other-origin `to` may be followed.
    fn authorize(&self, from: &Url, to: &Url) -> bool;
    /// Cookies to send to `url` (outside hosts get only rules matching them).
    fn cookies_for(&self, url: &Url) -> HashMap<String, String>;
}

/// Decides one redirect hop.
pub fn decide_hop(
    from: &Url,
    to: &Url,
    auth: &dyn HopAuthorizer,
    egress: &EgressPolicy,
) -> std::result::Result<(), BlockReason> {
    if !matches!(to.scheme(), "http" | "https") {
        return Err(BlockReason::Unauthorized);
    }
    if from.origin() != to.origin() {
        if from.scheme() == "https" && to.scheme() == "http" {
            return Err(BlockReason::Downgrade);
        }
        let same_host = from.host_str() == to.host_str();
        if same_host && from.port_or_known_default() != to.port_or_known_default() {
            return Err(BlockReason::PortChange);
        }
        if !auth.authorize(from, to) {
            return Err(if same_host {
                BlockReason::Unauthorized
            } else {
                BlockReason::CrossHost
            });
        }
    }
    egress.check_literal(to).map_err(|_| BlockReason::Egress)
}

/// Blocking client for guarded fetches: no automatic redirects, no
/// environment proxy (the egress check must see the real destination; an
/// HTTP(S)_PROXY would resolve names itself), and a resolver that drops
/// addresses the policy refuses. The URL host is never rewritten, so TLS
/// still verifies the real hostname.
pub(crate) fn guarded_client(
    egress: &EgressPolicy,
    timeout: Option<Duration>,
) -> Result<reqwest::blocking::Client> {
    let mut builder = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .dns_resolver(Arc::new(GuardedResolver(egress.clone())))
        .user_agent(USER_AGENT);
    if let Some(timeout) = timeout {
        builder = builder.timeout(timeout);
    }
    builder.build().context("failed to build HTTP client")
}

/// Sends `method url`, following redirects hop by hop under [`decide_hop`].
///
/// - The start URL refused by the egress policy → `Err` wrapping [`EgressBlocked`].
/// - A refused hop (including a hop whose host resolves only to refused
///   addresses) → `Ok(RedirectBlocked)`.
/// - More than `max_hops` redirects → `Ok(RedirectBlocked { TooManyRedirects })`.
pub(crate) fn send_guarded(
    client: &reqwest::blocking::Client,
    method: Method,
    url: &Url,
    auth: &dyn HopAuthorizer,
    egress: &EgressPolicy,
    max_hops: usize,
    timeout: Duration,
) -> Result<Fetched<Response>> {
    if !matches!(url.scheme(), "http" | "https") {
        bail!("guarded requests require HTTP(S)");
    }
    let started = Instant::now();
    egress.check_literal(url).map_err(anyhow::Error::new)?;
    let mut current = url.clone();
    let mut previous: Option<Url> = None;
    let mut hops = 0usize;
    loop {
        let remaining = timeout
            .checked_sub(started.elapsed())
            .filter(|remaining| !remaining.is_zero())
            .context("guarded request deadline exceeded")?;
        let mut request = client
            .request(method.clone(), current.clone())
            .timeout(remaining);
        let cookie_header = cookies_to_header(&auth.cookies_for(&current));
        if !cookie_header.is_empty() {
            request = request.header(reqwest::header::COOKIE, cookie_header);
        }
        let response = match request.send() {
            Ok(response) => response,
            Err(e) => {
                if let Some(blocked) = find_egress_blocked(&e).cloned() {
                    return match previous {
                        Some(from) => Ok(Fetched::RedirectBlocked {
                            from,
                            target: current,
                            reason: BlockReason::Egress,
                        }),
                        None => Err(anyhow::Error::new(blocked)),
                    };
                }
                return Err(anyhow::Error::new(e).context(format!("failed to fetch {current}")));
            }
        };
        let location = response
            .status()
            .is_redirection()
            .then(|| response.headers().get(reqwest::header::LOCATION))
            .flatten()
            .and_then(|v| v.to_str().ok())
            .and_then(|v| current.join(v).ok());
        let Some(target) = location else {
            return Ok(Fetched::Done(response));
        };
        drop(response);
        if hops >= max_hops {
            return Ok(Fetched::RedirectBlocked {
                from: current,
                target,
                reason: BlockReason::TooManyRedirects,
            });
        }
        if let Err(reason) = decide_hop(&current, &target, auth, egress) {
            return Ok(Fetched::RedirectBlocked {
                from: current,
                target,
                reason,
            });
        }
        hops += 1;
        previous = Some(std::mem::replace(&mut current, target));
    }
}

/// True when `error` (or anything it wraps) is an egress refusal.
pub fn is_egress_blocked(error: &anyhow::Error) -> bool {
    error.chain().any(|e| e.is::<EgressBlocked>())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{IpAddr, TcpListener};
    use std::sync::Mutex;

    /// Test authorizer: approves listed target hosts; cookies per host.
    pub(crate) struct TestAuth {
        pub approved_hosts: Vec<String>,
        pub cookies: HashMap<String, HashMap<String, String>>,
    }

    impl HopAuthorizer for TestAuth {
        fn authorize(&self, _from: &Url, to: &Url) -> bool {
            to.host_str()
                .is_some_and(|h| self.approved_hosts.iter().any(|a| a == h))
        }
        fn cookies_for(&self, url: &Url) -> HashMap<String, String> {
            url.host_str()
                .and_then(|h| self.cookies.get(h).cloned())
                .unwrap_or_default()
        }
    }

    pub(crate) fn no_auth() -> TestAuth {
        TestAuth {
            approved_hosts: vec![],
            cookies: HashMap::new(),
        }
    }

    /// Request lines with their headers, in arrival order.
    pub(crate) type RequestLog = Arc<Mutex<Vec<(String, Vec<String>)>>>;

    /// Fixture HTTP server: answers every connection with `respond(request line,
    /// headers)` and records what it saw. `{addr}` in responses becomes its address.
    pub(crate) struct Fixture {
        pub addr: std::net::SocketAddr,
        pub seen: RequestLog,
    }

    pub(crate) fn fixture(respond: impl Fn(&str) -> String + Send + 'static) -> Fixture {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: RequestLog = Arc::default();
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.is_empty() {
                    continue;
                }
                let mut headers = Vec::new();
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).is_err()
                        || header == "\r\n"
                        || header.is_empty()
                    {
                        break;
                    }
                    headers.push(header.trim().to_string());
                }
                let line = line.trim().to_string();
                let response = respond(&line).replace("{addr}", &addr.to_string());
                log.lock().unwrap().push((line, headers));
                let _ = stream.write_all(response.as_bytes());
            }
        });
        Fixture { addr, seen }
    }

    pub(crate) fn redirect_to(location: &str) -> String {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    }

    pub(crate) fn ok(content_type: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// The fixture seed is explicitly admin-allowlisted. Other `*.test` names
    /// also resolve to loopback, but remain blocked unless separately allowed.
    pub(crate) fn test_policy(allow: &str) -> EgressPolicy {
        EgressPolicy::new(
            &Url::parse("http://seed.test/").unwrap(),
            &format!("seed.test,{allow}"),
        )
        .unwrap()
        .with_lookup(Arc::new(|host: &str, _| {
            if host.ends_with(".test") {
                Ok(vec![IpAddr::from([127, 0, 0, 1])])
            } else {
                Err(std::io::Error::other("unknown test host"))
            }
        }))
    }

    fn get(
        url: &str,
        auth: &dyn HopAuthorizer,
        egress: &EgressPolicy,
    ) -> Result<Fetched<Response>> {
        let client = guarded_client(egress, Some(Duration::from_secs(10))).unwrap();
        send_guarded(
            &client,
            Method::GET,
            &Url::parse(url).unwrap(),
            auth,
            egress,
            MAX_REDIRECTS,
            Duration::from_secs(10),
        )
    }

    #[test]
    fn net_guard_cross_host_redirect_blocked_without_request() {
        let target = fixture(|_| ok("text/html", "secret"));
        let target_url = format!("http://outside.test:{}/x", target.addr.port());
        let source = fixture(move |_| redirect_to(&target_url));
        let policy = test_policy("outside.test");
        let fetched = get(
            &format!("http://seed.test:{}/start", source.addr.port()),
            &no_auth(),
            &policy,
        )
        .unwrap();
        match fetched {
            Fetched::RedirectBlocked {
                target: t, reason, ..
            } => {
                assert_eq!(reason, BlockReason::CrossHost);
                assert_eq!(t.host_str(), Some("outside.test"));
            }
            Fetched::Done(_) => panic!("cross-host redirect followed"),
        }
        assert!(
            target.seen.lock().unwrap().is_empty(),
            "target was contacted"
        );
    }

    #[test]
    fn net_guard_downgrade_and_port_change_blocked() {
        let auth = TestAuth {
            approved_hosts: vec!["seed.test".into(), "127.0.0.1".into()],
            cookies: HashMap::new(),
        };
        let policy = test_policy("");
        let from = Url::parse("https://seed.test/a").unwrap();
        assert_eq!(
            decide_hop(
                &from,
                &Url::parse("http://seed.test/a").unwrap(),
                &auth,
                &policy
            ),
            Err(BlockReason::Downgrade)
        );
        assert_eq!(
            decide_hop(
                &from,
                &Url::parse("https://seed.test:8443/a").unwrap(),
                &auth,
                &policy
            ),
            Err(BlockReason::PortChange)
        );
        assert_eq!(
            decide_hop(
                &from,
                &Url::parse("https://seed.test:443/b").unwrap(),
                &no_auth(),
                &policy
            ),
            Ok(())
        );
        assert_eq!(
            decide_hop(
                &from,
                &Url::parse("ftp://seed.test/").unwrap(),
                &auth,
                &policy
            ),
            Err(BlockReason::Unauthorized)
        );
        // Live: a port-changing redirect never reaches the other port.
        let other = fixture(|_| ok("text/html", "x"));
        let other_url = format!("http://seed.test:{}/x", other.addr.port());
        let source = fixture(move |_| redirect_to(&other_url));
        let fetched = get(
            &format!("http://seed.test:{}/", source.addr.port()),
            &auth,
            &policy,
        )
        .unwrap();
        assert!(matches!(
            fetched,
            Fetched::RedirectBlocked {
                reason: BlockReason::PortChange,
                ..
            }
        ));
        assert!(other.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn net_guard_authorized_hop_rescopes_cookies() {
        let target = fixture(|_| ok("text/html", "outside page"));
        let target_url = format!("http://outside.test:{}/landing", target.addr.port());
        let source = fixture(move |line| {
            if line.contains("/start") {
                redirect_to(&target_url)
            } else {
                ok("text/html", "x")
            }
        });
        let mut cookies = HashMap::new();
        cookies.insert(
            "seed.test".to_string(),
            HashMap::from([("session".to_string(), "seed-secret".to_string())]),
        );
        cookies.insert(
            "outside.test".to_string(),
            HashMap::from([("pref".to_string(), "outside-only".to_string())]),
        );
        let auth = TestAuth {
            approved_hosts: vec!["outside.test".into()],
            cookies,
        };
        let policy = test_policy("outside.test");
        let fetched = get(
            &format!("http://seed.test:{}/start", source.addr.port()),
            &auth,
            &policy,
        )
        .unwrap();
        let Fetched::Done(response) = fetched else {
            panic!("authorized redirect blocked");
        };
        assert_eq!(response.url().host_str(), Some("outside.test"));
        assert_eq!(response.text().unwrap(), "outside page");
        let source_seen = source.seen.lock().unwrap();
        assert!(
            source_seen[0]
                .1
                .iter()
                .any(|h| h == "cookie: session=seed-secret"),
            "{source_seen:?}"
        );
        let target_seen = target.seen.lock().unwrap();
        assert_eq!(target_seen.len(), 1);
        let headers = &target_seen[0].1;
        assert!(
            headers.iter().any(|h| h == "cookie: pref=outside-only"),
            "{headers:?}"
        );
        assert!(
            !headers.iter().any(|h| h.contains("seed-secret")),
            "{headers:?}"
        );
    }

    #[test]
    fn net_guard_private_ip_literal_and_dns_blocked() {
        let server = fixture(|_| ok("text/html", "internal"));
        let port = server.addr.port();
        let policy = test_policy("");
        for url in [
            format!("http://127.0.0.1:{port}/"),
            format!("http://[::ffff:127.0.0.1]:{port}/"),
            "http://169.254.169.254/latest/meta-data/".to_string(),
            // Resolves (via the test resolver) to loopback; not the seed.
            format!("http://internal.test:{port}/"),
        ] {
            let err = get(&url, &no_auth(), &policy).unwrap_err();
            assert!(is_egress_blocked(&err), "{url}: {err:#}");
        }
        assert!(server.seen.lock().unwrap().is_empty());

        // A redirect from the seed to a private literal is a blocked hop.
        let source = fixture(move |_| redirect_to(&format!("http://127.0.0.1:{port}/")));
        let auth = TestAuth {
            approved_hosts: vec!["127.0.0.1".into(), "internal.test".into()],
            cookies: HashMap::new(),
        };
        let fetched = get(
            &format!("http://seed.test:{}/", source.addr.port()),
            &auth,
            &policy,
        )
        .unwrap();
        assert!(matches!(
            fetched,
            Fetched::RedirectBlocked {
                reason: BlockReason::Egress,
                ..
            }
        ));
        // …and so is one to a name that resolves to a private address.
        let source = fixture(move |_| redirect_to(&format!("http://internal.test:{port}/")));
        let fetched = get(
            &format!("http://seed.test:{}/", source.addr.port()),
            &auth,
            &policy,
        )
        .unwrap();
        assert!(matches!(
            fetched,
            Fetched::RedirectBlocked {
                reason: BlockReason::Egress,
                ..
            }
        ));
        assert!(server.seen.lock().unwrap().is_empty());

        // A request-selected seed is not an SSRF exemption.
        let seeded = EgressPolicy::new(
            &Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap(),
            "",
        )
        .unwrap();
        assert!(is_egress_blocked(
            &get(&format!("http://127.0.0.1:{port}/"), &no_auth(), &seeded).unwrap_err()
        ));
        let allowed = test_policy("127.0.0.0/8");
        assert!(matches!(
            get(&format!("http://127.0.0.1:{port}/"), &no_auth(), &allowed).unwrap(),
            Fetched::Done(_)
        ));
    }

    #[test]
    fn net_guard_too_many_redirects() {
        let source = fixture(|line| {
            let n: u32 = line
                .split_whitespace()
                .nth(1)
                .and_then(|p| p.trim_start_matches('/').parse().ok())
                .unwrap_or(0);
            redirect_to(&format!("/{}", n + 1))
        });
        let fetched = get(
            &format!("http://seed.test:{}/0", source.addr.port()),
            &no_auth(),
            &test_policy(""),
        )
        .unwrap();
        assert!(matches!(
            fetched,
            Fetched::RedirectBlocked {
                reason: BlockReason::TooManyRedirects,
                ..
            }
        ));
        assert_eq!(source.seen.lock().unwrap().len(), MAX_REDIRECTS + 1);
    }
}
