//! Which network addresses a crawl may reach.
//!
//! A crawl follows links chosen by third-party pages, so it must not become a
//! way to reach the server's own network: loopback, private, CGNAT, link-local
//! (cloud metadata), ULA and similar addresses are refused, both when a URL
//! names one literally and when DNS returns one. IPv4-mapped, IPv4-compatible
//! and NAT64 IPv6 addresses are judged by the IPv4 address they carry.
//!
//! Only the admin allowlist `ARCHIVR_CRAWL_ALLOW_PRIVATE` (comma-separated
//! CIDRs, IPs and exact hostnames) can exempt a destination. A client-chosen
//! seed is not trusted and cannot widen this policy.

use std::{
    fmt, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs},
    sync::{Arc, LazyLock, Mutex, mpsc},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use reqwest::Url;

/// Admin allowlist of private destinations crawls may reach.
pub const ALLOW_PRIVATE_ENV: &str = "ARCHIVR_CRAWL_ALLOW_PRIVATE";

/// Resolves a host name to addresses (the system resolver outside tests).
pub(crate) type Lookup = Arc<dyn Fn(&str, u16) -> io::Result<Vec<IpAddr>> + Send + Sync>;

/// A destination refused by [`EgressPolicy`]. Returned (wrapped in
/// `anyhow::Error`) when a fetch's own target is refused, so callers can
/// `downcast_ref::<EgressBlocked>()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressBlocked {
    pub host: String,
    /// The refused address; `None` when the host had no address at all.
    pub ip: Option<IpAddr>,
}

impl fmt::Display for EgressBlocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.ip {
            Some(ip) => write!(
                f,
                "{} resolves to {ip}, a private or local address crawls may not reach \
                 (allow it with {ALLOW_PRIVATE_ENV})",
                self.host
            ),
            None => write!(f, "{} has no address crawls may reach", self.host),
        }
    }
}

impl std::error::Error for EgressBlocked {}

/// Finds an [`EgressBlocked`] anywhere in an error's source chain (reqwest
/// wraps the resolver's error several layers deep).
pub fn find_egress_blocked<'a>(
    error: &'a (dyn std::error::Error + 'static),
) -> Option<&'a EgressBlocked> {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(e) = current {
        if let Some(blocked) = e.downcast_ref::<EgressBlocked>() {
            return Some(blocked);
        }
        current = e.source();
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cidr {
    network: IpAddr,
    prefix: u8,
}

impl Cidr {
    fn parse(text: &str) -> Option<Self> {
        let (addr, prefix) = match text.split_once('/') {
            Some((addr, prefix)) => (addr, Some(prefix)),
            None => (text, None),
        };
        let network = canonical(
            addr.trim_start_matches('[')
                .trim_end_matches(']')
                .parse()
                .ok()?,
        );
        let max = if network.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(p) => p.parse::<u8>().ok().filter(|p| *p <= max)?,
            None => max,
        };
        Some(Self { network, prefix })
    }

    fn contains(&self, ip: IpAddr) -> bool {
        match (self.network, canonical(ip)) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                prefix_eq(&net.octets(), &ip.octets(), self.prefix)
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                prefix_eq(&net.octets(), &ip.octets(), self.prefix)
            }
            _ => false,
        }
    }
}

fn prefix_eq(a: &[u8], b: &[u8], prefix: u8) -> bool {
    let full = usize::from(prefix / 8);
    if a[..full] != b[..full] {
        return false;
    }
    let rest = prefix % 8;
    rest == 0 || {
        let mask = 0xffu8 << (8 - rest);
        a[full] & mask == b[full] & mask
    }
}

/// IPv6 forms that carry an IPv4 address are judged as that IPv4 address:
/// IPv4-mapped (`::ffff:a.b.c.d`), IPv4-compatible (`::a.b.c.d`) and the NAT64
/// well-known prefix (`64:ff9b::/96`).
pub(crate) fn canonical(ip: IpAddr) -> IpAddr {
    let IpAddr::V6(v6) = ip else {
        return ip;
    };
    if let Some(v4) = v6.to_ipv4_mapped() {
        return IpAddr::V4(v4);
    }
    let s = v6.segments();
    let embedded = || Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8);
    // `::` and `::1` are IPv6's own unspecified and loopback addresses.
    if s[..6] == [0; 6] && !(s[6] == 0 && s[7] <= 1) {
        return IpAddr::V4(embedded());
    }
    if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        return IpAddr::V4(embedded());
    }
    ip
}

/// True for addresses no crawl may reach without an exemption.
pub(crate) fn is_restricted(ip: IpAddr) -> bool {
    match canonical(ip) {
        IpAddr::V4(v4) => restricted_v4(v4),
        IpAddr::V6(v6) => restricted_v6(v6),
    }
}

fn restricted_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    a == 0                                   // "this network", unspecified
        || a == 10                           // RFC 1918
        || (a == 100 && (64..128).contains(&b)) // CGNAT 100.64.0.0/10 (also Tailscale)
        || a == 127                          // loopback
        || (a == 169 && b == 254)            // link-local, cloud metadata
        || (a == 172 && (16..32).contains(&b)) // RFC 1918
        || (a == 192 && b == 0 && c == 0)    // IETF protocol assignments
        || (a == 192 && b == 0 && c == 2)    // TEST-NET-1
        || (a == 192 && b == 168)            // RFC 1918
        || (a == 198 && (18..20).contains(&b)) // benchmarking
        || (a == 198 && b == 51 && c == 100) // TEST-NET-2
        || (a == 203 && b == 0 && c == 113)  // TEST-NET-3
        || a >= 224 // multicast, reserved, broadcast
}

fn restricted_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    ip.is_unspecified()
        || ip.is_loopback()
        || (s[0] & 0xfe00) == 0xfc00 // unique local fc00::/7
        || (s[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
        || (s[0] & 0xffc0) == 0xfec0 // deprecated site-local fec0::/10
        || (s[0] & 0xff00) == 0xff00 // multicast
        || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
        || (s[0] == 0x0100 && s[1..4] == [0, 0, 0]) // discard 100::/64
        || (s[0] == 0x64 && s[1] == 0xff9b && s[2] == 1) // local-use NAT64 64:ff9b:1::/48
}

fn normalize_host(host: &str) -> String {
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// Egress rules for one crawl. Cheap to clone; `Send + Sync`.
#[derive(Clone)]
pub struct EgressPolicy {
    /// Ports of the seed origin(s); the browser proxy permits them besides 80/443.
    seed_ports: Vec<u16>,
    allow_cidrs: Vec<Cidr>,
    allow_hosts: Vec<String>,
    lookup: Lookup,
}

impl fmt::Debug for EgressPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EgressPolicy")
            .field("seed_ports", &self.seed_ports)
            .field("allow_cidrs", &self.allow_cidrs)
            .field("allow_hosts", &self.allow_hosts)
            .finish_non_exhaustive()
    }
}

// System resolvers can block independently of a socket deadline. Bound both
// waiting callers and the number of outstanding resolver threads, even when
// the OS resolver is unresponsive.
type LookupRequest = (String, u16, mpsc::SyncSender<io::Result<Vec<IpAddr>>>);
const DNS_TIMEOUT: Duration = Duration::from_secs(5);

static RESOLVER: LazyLock<mpsc::SyncSender<LookupRequest>> = LazyLock::new(|| {
    let (send, receive) = mpsc::sync_channel::<LookupRequest>(32);
    let receive = Arc::new(Mutex::new(receive));
    for _ in 0..4 {
        let receive = Arc::clone(&receive);
        std::thread::spawn(move || {
            loop {
                let request = receive.lock().unwrap_or_else(|e| e.into_inner()).recv();
                let Ok((host, port, result)) = request else {
                    break;
                };
                let addresses = (host.as_str(), port)
                    .to_socket_addrs()
                    .map(|addresses| addresses.map(|a| a.ip()).take(16).collect());
                let _ = result.send(addresses);
            }
        });
    }
    send
});

fn system_lookup() -> Lookup {
    Arc::new(move |host: &str, port: u16| {
        let (send, receive) = mpsc::sync_channel(1);
        RESOLVER
            .try_send((host.to_string(), port, send))
            .map_err(|_| io::Error::other("capture DNS resolver is busy"))?;
        receive
            .recv_timeout(DNS_TIMEOUT)
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "capture DNS lookup timed out"))?
    })
}

impl EgressPolicy {
    /// Policy for a crawl seeded at `seed`, with the admin allowlist from
    /// `ARCHIVR_CRAWL_ALLOW_PRIVATE`. Fails on a malformed allowlist entry, so
    /// a typo never silently opens or closes access.
    pub fn from_env_and_seed(seed: &Url) -> Result<Self> {
        let allow = std::env::var(ALLOW_PRIVATE_ENV).unwrap_or_default();
        Self::new(seed, &allow).with_context(|| format!("invalid {ALLOW_PRIVATE_ENV}"))
    }

    /// Like [`Self::from_env_and_seed`] with an explicit allowlist string.
    pub fn new(seed: &Url, allow_private: &str) -> Result<Self> {
        if !matches!(seed.scheme(), "http" | "https") || seed.host_str().is_none() {
            bail!("crawl seed must be an HTTP(S) URL with a host");
        }
        let mut allow_cidrs = Vec::new();
        let mut allow_hosts = Vec::new();
        for entry in allow_private
            .split(',')
            .map(str::trim)
            .filter(|e| !e.is_empty())
        {
            if let Some(cidr) = Cidr::parse(entry) {
                allow_cidrs.push(cidr);
            } else if entry.contains('/')
                || entry.contains(':')
                || entry.contains(char::is_whitespace)
            {
                bail!("{entry:?} is neither a CIDR, an IP address nor a hostname");
            } else {
                let host = normalize_host(entry);
                if host.is_empty()
                    || !host.split('.').all(|label| {
                        !label.is_empty()
                            && label.len() <= 63
                            && !label.starts_with('-')
                            && !label.ends_with('-')
                            && label
                                .bytes()
                                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
                    })
                {
                    bail!("{entry:?} is not an exact hostname");
                }
                allow_hosts.push(host);
            }
        }
        Ok(Self {
            seed_ports: seed.port_or_known_default().into_iter().collect(),
            allow_cidrs,
            allow_hosts,
            lookup: system_lookup(),
        })
    }

    /// Replaces the resolver (tests map names to fixture addresses).
    #[cfg(test)]
    pub(crate) fn with_lookup(mut self, lookup: Lookup) -> Self {
        self.lookup = lookup;
        self
    }

    fn host_exempt(&self, host: &str) -> bool {
        let host = normalize_host(host);
        self.allow_hosts.contains(&host)
    }

    /// Whether `host` may be reached at `ip`.
    pub fn permits(&self, host: &str, ip: IpAddr) -> bool {
        !is_restricted(ip)
            || self.host_exempt(host)
            || self.allow_cidrs.iter().any(|c| c.contains(ip))
    }

    /// Whether the browser proxy may open `host:port` (at `ip`): ports 80 and
    /// 443, the seed's port, `extra_port` (the captured page's own port), or
    /// any port of an allowlisted host or address.
    pub(crate) fn port_permitted(
        &self,
        host: &str,
        port: u16,
        ip: IpAddr,
        extra_port: Option<u16>,
    ) -> bool {
        matches!(port, 80 | 443)
            || self.seed_ports.contains(&port)
            || extra_port == Some(port)
            || self.allow_hosts.contains(&normalize_host(host))
            || self.allow_cidrs.iter().any(|c| c.contains(ip))
    }

    /// Refuses a URL whose host is a literal address the policy blocks.
    /// Host names pass here; their addresses are checked at resolution.
    pub fn check_literal(&self, url: &Url) -> std::result::Result<(), EgressBlocked> {
        let Some(host) = url.host_str() else {
            return Ok(());
        };
        match normalize_host(host).parse::<IpAddr>() {
            Ok(ip) if !self.permits(host, ip) => Err(EgressBlocked {
                host: host.to_string(),
                ip: Some(ip),
            }),
            _ => Ok(()),
        }
    }

    /// Resolves `host` and keeps only the addresses it may reach. Fails with
    /// [`EgressBlocked`] when none is left, and with the resolver's error when
    /// the name does not resolve.
    pub(crate) fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        let normalized = normalize_host(host);
        let ips = match normalized.parse::<IpAddr>() {
            Ok(ip) => vec![ip],
            Err(_) => (self.lookup)(&normalized, port)?,
        };
        let mut first_blocked = None;
        let permitted: Vec<SocketAddr> = ips
            .into_iter()
            .filter(|ip| {
                let ok = self.permits(&normalized, *ip);
                if !ok && first_blocked.is_none() {
                    first_blocked = Some(*ip);
                }
                ok
            })
            .map(|ip| SocketAddr::new(ip, port))
            .collect();
        if permitted.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                EgressBlocked {
                    host: host.to_string(),
                    ip: first_blocked,
                },
            ));
        }
        Ok(permitted)
    }
}

/// `reqwest` resolver that applies an [`EgressPolicy`] to every DNS answer.
/// Resolution is blocking inside the future: each guarded client serves one
/// request at a time on reqwest's private runtime thread, so nothing else waits.
pub(crate) struct GuardedResolver(pub EgressPolicy);

impl reqwest::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let policy = self.0.clone();
        let host = name.as_str().to_string();
        Box::pin(async move {
            match policy.resolve(&host, 0) {
                Ok(addrs) => Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs),
                // Surface the policy refusal itself (not the io::Error around
                // it, whose `source()` skips it) so callers can find it.
                Err(e) if e.get_ref().is_some_and(|inner| inner.is::<EgressBlocked>()) => {
                    Err(e.into_inner().expect("checked above"))
                }
                Err(e) => Err(Box::new(e) as Box<dyn std::error::Error + Send + Sync>),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(seed: &str, allow: &str) -> EgressPolicy {
        EgressPolicy::new(&Url::parse(seed).unwrap(), allow).unwrap()
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn net_guard_classifies_restricted_ranges() {
        for blocked in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "100.64.0.1",
            "100.127.255.255",
            "169.254.169.254",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "::1",
            "::",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::127.0.0.1",
            "64:ff9b::a00:1",
            "::ffff:10.0.0.1",
        ] {
            assert!(is_restricted(ip(blocked)), "{blocked} should be restricted");
        }
        for public in [
            "93.184.216.34",
            "1.1.1.1",
            "100.128.0.1",
            "172.32.0.1",
            "2606:4700::1111",
            "::ffff:93.184.216.34",
            "64:ff9b::808:808",
        ] {
            assert!(!is_restricted(ip(public)), "{public} should be public");
        }
    }

    #[test]
    fn net_guard_only_admin_allowlist_exempts_private_destinations() {
        let p = policy(
            "http://wiki.lan:8080/docs/",
            "10.0.0.0/8, nas.local, 192.168.1.7",
        );
        assert!(!p.permits("wiki.lan", ip("192.168.1.20")));
        assert!(!p.permits("WIKI.LAN.", ip("127.0.0.1")));
        assert!(!p.permits("evil.example", ip("192.168.1.20")));
        assert!(p.permits("evil.example", ip("10.9.9.9")));
        assert!(p.permits("evil.example", ip("::ffff:10.9.9.9")));
        assert!(p.permits("nas.local", ip("172.16.0.5")));
        assert!(p.permits("x", ip("192.168.1.7")));
        assert!(!p.permits("x", ip("192.168.1.8")));
        assert!(EgressPolicy::new(&Url::parse("http://a/").unwrap(), "10.0.0.0/40").is_err());
        assert!(EgressPolicy::new(&Url::parse("http://a/").unwrap(), "not a host").is_err());
    }

    #[test]
    fn net_guard_ip_literals_require_admin_allowlist_even_for_seed() {
        let p = policy("https://example.com/", "");
        for url in [
            "http://127.0.0.1/",
            "http://[::ffff:127.0.0.1]/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]:8080/",
        ] {
            let err = p.check_literal(&Url::parse(url).unwrap()).unwrap_err();
            assert!(err.ip.is_some(), "{url}");
        }
        assert!(
            p.check_literal(&Url::parse("http://93.184.216.34/").unwrap())
                .is_ok()
        );
        assert!(
            p.check_literal(&Url::parse("http://localhost/").unwrap())
                .is_ok()
        );
        let seeded = policy("http://127.0.0.1:9000/", "");
        assert!(
            seeded
                .check_literal(&Url::parse("http://127.0.0.1:9000/x").unwrap())
                .is_err()
        );
        assert!(
            seeded
                .check_literal(&Url::parse("http://169.254.169.254/").unwrap())
                .is_err()
        );
        let allowed = policy("https://example.com/", "169.254.169.254");
        assert!(
            allowed
                .check_literal(&Url::parse("http://169.254.169.254/").unwrap())
                .is_ok()
        );
    }

    #[test]
    fn net_guard_resolver_filters_answers() {
        let p = policy("https://example.com/", "").with_lookup(Arc::new(|host: &str, _| {
            Ok(match host {
                "mixed.test" => vec![
                    "10.0.0.1".parse().unwrap(),
                    "93.184.216.34".parse().unwrap(),
                ],
                "internal.test" => vec!["192.168.0.1".parse().unwrap()],
                _ => vec![],
            })
        }));
        assert_eq!(
            p.resolve("mixed.test", 443).unwrap(),
            vec!["93.184.216.34:443".parse::<SocketAddr>().unwrap()]
        );
        let err = p.resolve("internal.test", 80).unwrap_err();
        let blocked = err
            .get_ref()
            .and_then(|e| e.downcast_ref::<EgressBlocked>())
            .unwrap();
        assert_eq!(blocked.ip, Some(ip("192.168.0.1")));
    }
}
