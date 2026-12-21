//! Loopback HTTP proxy that applies an [`EgressPolicy`] to a guarded browser.
//!
//! Chromium is started with `--proxy-server` pointing here for the length of
//! one capture, so every connection it makes (pages, subresources, SingleFile's
//! own fetches, WebSockets) arrives as either `CONNECT host:port` or an
//! absolute-form plain-HTTP request. For each one the proxy resolves the host
//! itself, checks every address against the policy and dials the validated
//! address directly (no second resolution, so DNS rebinding can't swap it).
//! Non-80/443 ports are refused unless they are the seed's or the captured
//! page's port, or the host/address is allowlisted.
//!
//! Trust model: the proxy has no authentication. It only ever *restricts*
//! connections compared with dialing directly, listens on 127.0.0.1 only, and
//! lives only while its capture runs, so a local process using it gains
//! nothing it could not do without it.

use std::{
    collections::HashMap,
    io::{self, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use reqwest::Url;

use super::egress::{EgressBlocked, EgressPolicy};

const MAX_HEAD_BYTES: usize = 64 * 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONNECTIONS: usize = 32;
const MAX_LIFETIME: Duration = Duration::from_secs(5 * 60);

struct State {
    policy: EgressPolicy,
    /// The captured page's own port, permitted besides 80/443 and the seed's.
    extra_port: Option<u16>,
    shutdown: AtomicBool,
    deadline: Instant,
    next_id: AtomicU64,
    /// Both sides of active connections; dropping the proxy interrupts reads
    /// and writes in either direction, including idle CONNECT tunnels.
    live: Mutex<HashMap<u64, Vec<TcpStream>>>,
}

/// A running loopback proxy; stops (and cuts every connection) on drop.
pub struct EgressProxy {
    addr: SocketAddr,
    state: Arc<State>,
    accept: Option<JoinHandle<()>>,
}

impl EgressProxy {
    /// Starts a proxy on `127.0.0.1:0` enforcing `policy`; `page` is the URL
    /// being captured (its port is permitted).
    pub fn start(policy: EgressPolicy, page: Option<&Url>) -> Result<Self> {
        let listener =
            TcpListener::bind("127.0.0.1:0").context("failed to bind the capture egress proxy")?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let state = Arc::new(State {
            policy,
            extra_port: page.and_then(Url::port_or_known_default),
            shutdown: AtomicBool::new(false),
            deadline: Instant::now() + MAX_LIFETIME,
            next_id: AtomicU64::new(0),
            live: Mutex::new(HashMap::new()),
        });
        let accept_state = Arc::clone(&state);
        let accept = std::thread::Builder::new()
            .name("archivr-egress-proxy".into())
            .spawn(move || accept_loop(listener, accept_state))
            .context("failed to start the capture egress proxy")?;
        Ok(Self {
            addr,
            state,
            accept: Some(accept),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Value for Chromium's `--proxy-server`.
    pub fn proxy_url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for EgressProxy {
    fn drop(&mut self) {
        self.state.shutdown.store(true, Ordering::SeqCst);
        // Wake the blocking accept.
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.accept.take() {
            let _ = handle.join();
        }
    }
}

fn accept_loop(listener: TcpListener, state: Arc<State>) {
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    while !state.shutdown.load(Ordering::SeqCst) && Instant::now() < state.deadline {
        let mut i = 0;
        while i < workers.len() {
            if workers[i].is_finished() {
                let _ = workers.swap_remove(i).join();
            } else {
                i += 1;
            }
        }
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::park_timeout(Duration::from_millis(10));
                continue;
            }
            Err(_) => break,
        };
        // Accepted sockets inherit O_NONBLOCK from the listener on BSD/macOS.
        if stream.set_nonblocking(false).is_err() {
            continue;
        }
        if workers.len() >= MAX_CONNECTIONS {
            // Do not allocate a worker for an overloaded proxy.
            let _ = stream.shutdown(Shutdown::Both);
            continue;
        }
        let Ok(clone) = stream.try_clone() else {
            continue;
        };
        let id = state.next_id.fetch_add(1, Ordering::Relaxed);
        state
            .live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, vec![clone]);
        let conn_state = Arc::clone(&state);
        let spawned = std::thread::Builder::new()
            .name("archivr-egress-conn".into())
            .spawn(move || {
                let _ = handle(stream, &conn_state, id);
                conn_state
                    .live
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
            });
        match spawned {
            Ok(worker) => workers.push(worker),
            Err(_) => {
                state
                    .live
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
            }
        }
    }
    state.shutdown.store(true, Ordering::SeqCst);
    let live = std::mem::take(&mut *state.live.lock().unwrap_or_else(|e| e.into_inner()));
    for sockets in live.values() {
        for socket in sockets {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
    // DNS and dialing are separately bounded. No connection thread outlives
    // the proxy, and the total thread count is bounded even under overload.
    for worker in workers {
        let _ = worker.join();
    }
}

fn track_upstream(state: &State, id: u64, stream: &TcpStream) -> io::Result<()> {
    let mut live = state.live.lock().unwrap_or_else(|e| e.into_inner());
    if state.shutdown.load(Ordering::SeqCst) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    live.get_mut(&id)
        .ok_or(io::ErrorKind::Interrupted)?
        .push(stream.try_clone()?);
    Ok(())
}

/// Reads up to the end of the request head; returns `(head, bytes after it)`.
fn read_head(stream: &mut TcpStream) -> io::Result<(String, Vec<u8>)> {
    let deadline = Instant::now() + HEAD_TIMEOUT;
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = buf.split_off(end + 4);
            let head = String::from_utf8(buf).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 request head")
            })?;
            return Ok((head, rest));
        }
        if buf.len() > MAX_HEAD_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request head too large",
            ));
        }
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or(io::ErrorKind::TimedOut)?;
        stream.set_read_timeout(Some(remaining))?;
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn respond(stream: &mut TcpStream, status: &str, message: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{message}",
        message.len()
    );
}

enum Refusal {
    Blocked(String),
    Unreachable(String),
}

/// Resolves `host`, applies the policy and port rule to every address, and
/// dials the first permitted one.
fn connect_upstream(
    state: &State,
    host: &str,
    port: u16,
) -> std::result::Result<TcpStream, Refusal> {
    let addrs = state.policy.resolve(host, port).map_err(|e| {
        match e
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<EgressBlocked>())
        {
            Some(blocked) => Refusal::Blocked(blocked.to_string()),
            None => Refusal::Unreachable(format!("cannot resolve {host}: {e}")),
        }
    })?;
    let permitted: Vec<SocketAddr> = addrs
        .into_iter()
        .filter(|a| {
            state
                .policy
                .port_permitted(host, port, a.ip(), state.extra_port)
        })
        .collect();
    if permitted.is_empty() {
        return Err(Refusal::Blocked(format!(
            "port {port} of {host} is not allowed for captures"
        )));
    }
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let mut last = None;
    for addr in permitted {
        if state.shutdown.load(Ordering::SeqCst) {
            break;
        }
        let Some(remaining) = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
        else {
            break;
        };
        match TcpStream::connect_timeout(&addr, remaining) {
            Ok(stream) => return Ok(stream),
            Err(e) => last = Some(e),
        }
    }
    Err(Refusal::Unreachable(format!(
        "cannot connect to {host}:{port}: {}",
        last.map_or_else(|| "no address".to_string(), |e| e.to_string())
    )))
}

fn refuse(client: &mut TcpStream, refusal: Refusal) {
    match refusal {
        Refusal::Blocked(message) => {
            eprintln!("info: capture egress proxy refused a connection: {message}");
            respond(client, "403 Forbidden", &message);
        }
        Refusal::Unreachable(message) => respond(client, "502 Bad Gateway", &message),
    }
}

/// Splits `host:port` / `[v6]:port`.
fn split_authority(authority: &str) -> Option<(String, u16)> {
    let (host, port) = authority.rsplit_once(':')?;
    let port = port.parse().ok()?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    (!host.is_empty()).then(|| (host.to_string(), port))
}

fn handle(mut client: TcpStream, state: &State, id: u64) -> io::Result<()> {
    client.set_read_timeout(Some(HEAD_TIMEOUT))?;
    client.set_write_timeout(Some(CONNECT_TIMEOUT))?;
    let (head, rest) = read_head(&mut client)?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        respond(&mut client, "400 Bad Request", "malformed request line");
        return Ok(());
    };

    if method.eq_ignore_ascii_case("CONNECT") {
        let Some((host, port)) = split_authority(target) else {
            respond(
                &mut client,
                "400 Bad Request",
                "malformed CONNECT authority",
            );
            return Ok(());
        };
        let upstream = match connect_upstream(state, &host, port) {
            Ok(upstream) => upstream,
            Err(refusal) => {
                refuse(&mut client, refusal);
                return Ok(());
            }
        };
        track_upstream(state, id, &upstream)?;
        upstream.set_write_timeout(Some(CONNECT_TIMEOUT))?;
        client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")?;
        client.set_read_timeout(None)?;
        return tunnel(client, upstream, &rest);
    }

    // Absolute-form plain HTTP (including WebSocket upgrades over ws://).
    let Ok(url) = Url::parse(target) else {
        respond(
            &mut client,
            "400 Bad Request",
            "expected an absolute-form request",
        );
        return Ok(());
    };
    if !matches!(url.scheme(), "http" | "ws") {
        respond(
            &mut client,
            "400 Bad Request",
            "only http:// requests are proxied",
        );
        return Ok(());
    }
    let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
        respond(&mut client, "400 Bad Request", "request URL has no host");
        return Ok(());
    };
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let upstream = match connect_upstream(state, &host, port) {
        Ok(upstream) => upstream,
        Err(refusal) => {
            refuse(&mut client, refusal);
            return Ok(());
        }
    };

    track_upstream(state, id, &upstream)?;
    upstream.set_write_timeout(Some(CONNECT_TIMEOUT))?;
    let mut path = url.path().to_string();
    if let Some(query) = url.query() {
        path.push('?');
        path.push_str(query);
    }
    let mut upgrade = false;
    let mut out = format!("{method} {path} {version}\r\n");
    for line in lines.filter(|l| !l.is_empty()) {
        let name = line.split(':').next().unwrap_or_default().trim();
        if name.eq_ignore_ascii_case("upgrade") {
            upgrade = true;
        }
        if [
            "proxy-connection",
            "proxy-authorization",
            "connection",
            "keep-alive",
        ]
        .iter()
        .any(|h| name.eq_ignore_ascii_case(h))
        {
            continue;
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    // One request per proxied connection; an upgrade keeps it open both ways.
    out.push_str(if upgrade {
        "Connection: Upgrade\r\n\r\n"
    } else {
        "Connection: close\r\n\r\n"
    });
    let mut upstream = upstream;
    upstream.write_all(out.as_bytes())?;
    client.set_read_timeout(None)?;
    tunnel(client, upstream, &rest)
}

/// Copies bytes both ways until either side closes.
fn tunnel(client: TcpStream, mut upstream: TcpStream, already_read: &[u8]) -> io::Result<()> {
    if !already_read.is_empty() {
        upstream.write_all(already_read)?;
    }
    let mut client_read = client.try_clone()?;
    let mut upstream_write = upstream.try_clone()?;
    let up = std::thread::Builder::new()
        .name("archivr-egress-up".into())
        .spawn(move || {
            let _ = io::copy(&mut client_read, &mut upstream_write);
            let _ = upstream_write.shutdown(Shutdown::Write);
        })?;
    let mut client_write = client;
    let _ = io::copy(&mut upstream, &mut client_write);
    let _ = client_write.shutdown(Shutdown::Both);
    let _ = upstream.shutdown(Shutdown::Both);
    let _ = up.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net_guard::redirect::tests::{fixture, ok, test_policy};

    /// Sends `request` and reads exactly the response head (byte by byte, so
    /// tunneled bytes stay unread); returns the stream and the status line.
    fn send(proxy: &EgressProxy, request: &str) -> (TcpStream, String) {
        let mut stream = TcpStream::connect(proxy.addr()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap() == 1 {
            head.push(byte[0]);
        }
        let head = String::from_utf8(head).unwrap();
        let status = head.lines().next().unwrap_or_default().to_string();
        (stream, status)
    }

    #[test]
    fn net_guard_proxy_refuses_connect_to_blocked_ip() {
        let server = fixture(|_| ok("text/plain", "internal"));
        let port = server.addr.port();
        let proxy = EgressProxy::start(test_policy(""), None).unwrap();
        for authority in [
            format!("127.0.0.1:{port}"),
            format!("[::ffff:127.0.0.1]:{port}"),
            format!("internal.test:{port}"),
            "169.254.169.254:80".to_string(),
        ] {
            let (_, status) = send(
                &proxy,
                &format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n"),
            );
            assert!(status.starts_with("HTTP/1.1 403"), "{authority}: {status}");
        }
        let (_, status) = send(
            &proxy,
            &format!("GET http://127.0.0.1:{port}/ HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"),
        );
        assert!(status.starts_with("HTTP/1.1 403"), "{status}");
        assert!(server.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn net_guard_proxy_forwards_plain_http_in_origin_form() {
        let server = fixture(|_| ok("text/plain", "hello"));
        let port = server.addr.port();
        let proxy = EgressProxy::start(test_policy("seed.test"), None).unwrap();
        // The fixture port is neither 80/443 nor the seed's, so allowlist the host:
        // allowlisted hosts may use any port.
        let mut stream = TcpStream::connect(proxy.addr()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        write!(
            stream,
            "GET http://seed.test:{port}/a/b?q=1 HTTP/1.1\r\nHost: seed.test:{port}\r\nProxy-Connection: keep-alive\r\n\r\n"
        )
        .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.ends_with("hello"), "{response}");
        let seen = server.seen.lock().unwrap();
        assert_eq!(seen[0].0, "GET /a/b?q=1 HTTP/1.1");
        assert!(
            seen[0].1.iter().any(|h| h == "Connection: close"),
            "{seen:?}"
        );
        assert!(
            !seen[0].1.iter().any(|h| h.starts_with("Proxy-")),
            "{seen:?}"
        );
    }

    #[test]
    fn net_guard_proxy_port_rule() {
        let policy = EgressPolicy::new(&Url::parse("https://example.com/").unwrap(), "").unwrap();
        let ip = "93.184.216.34".parse().unwrap();
        assert!(!policy.port_permitted("example.com", 8123, ip, None));
        assert!(policy.port_permitted("example.com", 8123, ip, Some(8123)));
        assert!(policy.port_permitted("example.com", 443, ip, None));
    }

    #[test]
    fn net_guard_proxy_connect_tunnels_bytes() {
        // Echo server standing in for a TLS origin.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 5];
            stream.read_exact(&mut buf).unwrap();
            stream
                .write_all(&buf.map(|b| b.to_ascii_uppercase()))
                .unwrap();
        });
        let proxy = EgressProxy::start(test_policy("allowed.test"), None).unwrap();
        let (mut stream, status) = send(
            &proxy,
            &format!("CONNECT allowed.test:{port} HTTP/1.1\r\nHost: allowed.test:{port}\r\n\r\n"),
        );
        assert!(status.starts_with("HTTP/1.1 200"), "{status}");
        stream.write_all(b"hello").unwrap();
        let mut echoed = [0u8; 5];
        stream.read_exact(&mut echoed).unwrap();
        assert_eq!(&echoed, b"HELLO");
    }

    #[test]
    fn net_guard_proxy_drop_interrupts_idle_connect_and_bounds_workers() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let proxy = EgressProxy::start(test_policy("allowed.test"), None).unwrap();
        let (mut client, status) = send(
            &proxy,
            &format!("CONNECT allowed.test:{port} HTTP/1.1\r\n\r\n"),
        );
        assert!(status.starts_with("HTTP/1.1 200"));
        let (mut upstream, _) = listener.accept().unwrap();
        let extra: Vec<_> = (0..MAX_CONNECTIONS + 8)
            .map(|_| TcpStream::connect(proxy.addr()).unwrap())
            .collect();
        let started = Instant::now();
        drop(proxy);
        assert!(started.elapsed() < Duration::from_secs(2));
        let mut byte = [0];
        assert_eq!(client.read(&mut byte).unwrap(), 0);
        upstream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        assert_eq!(upstream.read(&mut byte).unwrap(), 0);
        drop(extra);
    }

    #[test]
    fn net_guard_proxy_stops_on_drop() {
        let proxy = EgressProxy::start(test_policy(""), None).unwrap();
        let addr = proxy.addr();
        drop(proxy);
        assert!(TcpStream::connect_timeout(&addr, Duration::from_secs(1)).is_err());
    }
}
