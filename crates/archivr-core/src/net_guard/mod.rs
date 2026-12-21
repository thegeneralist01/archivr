//! Network guards for crawl fetches (design gates G2–G4).
//!
//! - [`egress`]: which addresses a crawl may reach ([`EgressPolicy`]), applied
//!   to URL literals and to every DNS answer.
//! - [`redirect`]: manual, per-hop redirect decisions ([`HopAuthorizer`],
//!   [`Fetched`]) with per-destination cookies.
//! - [`proxy`]: the loopback HTTP/CONNECT proxy a guarded browser capture
//!   goes through ([`EgressProxy`]).
//!
//! Environment proxies (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`) are ignored
//! for guarded fetches and proxy flags in `ARCHIVR_CHROME_ARGS` are rejected
//! for guarded captures: a forwarding proxy would resolve names itself and
//! the egress check could not see where a request really goes.

pub mod egress;
pub mod proxy;
pub mod redirect;

use std::fmt;

pub use egress::{EgressBlocked, EgressPolicy, find_egress_blocked};
pub use proxy::EgressProxy;
pub use redirect::{
    BlockReason, Fetched, HopAuthorizer, MAX_REDIRECTS, decide_hop, is_egress_blocked,
};

/// Guard for one browser capture: only `allowed_origin` may load in the main
/// frame, and all browser traffic passes the egress policy.
#[derive(Debug, Clone, Copy)]
pub struct BrowserGuard<'a> {
    /// Exact origin (`scheme://host[:port]`) of the URL being captured.
    pub allowed_origin: &'a str,
    pub egress: &'a EgressPolicy,
}

/// The page tried to navigate its main frame to another origin; the capture
/// was aborted before that origin was contacted and nothing was saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavigationBlocked {
    pub target: String,
}

impl fmt::Display for NavigationBlocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "page navigated to unapproved {}", self.target)
    }
}

impl std::error::Error for NavigationBlocked {}

/// Embedded resources belong to the approved document, not the crawl frontier.
/// They may use another host under egress/hop rules, but the document's cookies
/// are credentials for its exact origin only (including scheme and port).
pub(crate) struct ResourceAuthorizer<'a> {
    pub origin: &'a str,
    pub cookies: &'a std::collections::HashMap<String, String>,
}

impl HopAuthorizer for ResourceAuthorizer<'_> {
    fn authorize(&self, _from: &reqwest::Url, _to: &reqwest::Url) -> bool {
        true
    }

    fn cookies_for(&self, url: &reqwest::Url) -> std::collections::HashMap<String, String> {
        if url.origin().ascii_serialization() == self.origin {
            self.cookies.clone()
        } else {
            std::collections::HashMap::new()
        }
    }
}
