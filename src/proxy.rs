//! HTTP proxy: CONNECT tunnels (TLS is never intercepted) and absolute-form plain HTTP (one request
//! per connection). Each connection produces one [`Event`].

use crate::event::{now_ms, Event, Outcome, Sink};
use base64::Engine;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

const MAX_HEAD: usize = 32 * 1024;
const MAX_HOST: usize = 255;
const BUF: usize = 16 * 1024;
const MAX_METHOD: usize = 16;

/// Telemetry endpoints of coding agents and the tools they run, dropped by default
/// (`--no-default-deny` turns this list off; `--deny` adds to it).
pub const DEFAULT_DENY: &[&str] = &[
    // Antigravity CLI (agy): Clearcut telemetry; no working switch in API-key mode.
    "play.googleapis.com",
    // Codex: built-in Statsig OTLP metrics exporter (`[analytics] enabled = false` also stops it).
    "ab.chatgpt.com",
    // Claude Code: Datadog log intake (DISABLE_TELEMETRY=1 also stops it).
    "http-intake.logs.us5.datadoghq.com",
    // Homebrew analytics from `brew` run inside agent shells (HOMEBREW_NO_ANALYTICS=1).
    "analytics.brew.sh",
];

#[derive(Clone)]
pub struct Config {
    /// Normalised hosts answered with 403; a host matches itself and its subdomains.
    pub deny: Vec<String>,
    pub head_timeout: Duration,
    /// Overall budget for connecting upstream (all addresses).
    pub connect_timeout: Duration,
    /// Budget per resolved address, so a dead IPv6 route falls back to IPv4 quickly.
    pub per_addr_timeout: Duration,
    /// A tunnel with no traffic in either direction for this long is closed.
    pub idle_timeout: Duration,
    /// Connections served at once; further ones are closed right away. Keeps one misbehaving
    /// client from taking every file descriptor (each connection holds two).
    pub max_conns: usize,
    /// The proxy's own listening address, set by [`serve`]: tunnels to it are refused, so chained
    /// `CONNECT`s to itself cannot multiply connections.
    pub self_addr: Option<SocketAddr>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            deny: DEFAULT_DENY.iter().map(|d| d.to_string()).collect(),
            head_timeout: Duration::from_secs(10),
            connect_timeout: Duration::from_secs(20),
            per_addr_timeout: Duration::from_secs(3),
            idle_timeout: Duration::from_secs(3600),
            max_conns: 1024,
            self_addr: None,
        }
    }
}

/// Lowercase, without leading/trailing dots.
pub fn normalize_host(host: &str) -> String {
    host.trim_matches('.').to_ascii_lowercase()
}

pub fn is_denied(host: &str, deny: &[String]) -> bool {
    let host = normalize_host(host);
    deny.iter()
        .any(|d| !d.is_empty() && (host == *d || host.ends_with(&format!(".{d}"))))
}

/// Request head as parsed from the client.
#[derive(Debug, PartialEq)]
pub struct Head {
    pub method: String,
    pub host: String,
    pub port: u16,
    /// For plain HTTP: the head to send upstream (origin-form, `Host` from the request target, no
    /// hop-by-hop headers, `Connection: close` so the client opens a new proxy connection for its
    /// next request).
    pub forward: Option<Vec<u8>>,
    /// Client bytes allowed upstream after the head: `None` — unlimited (tunnels, chunked bodies);
    /// plain HTTP gets its `Content-Length` (0 without a body), so a second request pipelined on
    /// the same connection never reaches the upstream unchecked.
    pub body_limit: Option<u64>,
    pub provider: String,
}

fn sanitize_tag(s: &str) -> String {
    let t: String = s
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .take(64)
        .collect();
    if t.is_empty() {
        "-".into()
    } else {
        t
    }
}

fn provider_from_auth(value: &str) -> Option<String> {
    let (scheme, rest) = value.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let raw = base64::engine::general_purpose::STANDARD
        .decode(rest.trim())
        .ok()?;
    let text = String::from_utf8(raw).ok()?;
    // no "user:password" shape — maybe a bare token; never log it
    let (user, _) = text.split_once(':')?;
    Some(sanitize_tag(user))
}

fn split_host_port(s: &str, default_port: u16) -> Option<(String, u16)> {
    // userinfo never reaches the log or DNS
    let s = s.rsplit_once('@').map(|(_, h)| h).unwrap_or(s);
    let (host, port) = if let Some(rest) = s.strip_prefix('[') {
        let (h, tail) = rest.split_once(']')?;
        let port = if tail.is_empty() {
            default_port
        } else {
            tail.strip_prefix(':')?.parse().ok()?
        };
        (h.to_string(), port)
    } else {
        match s.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => (h.to_string(), p.parse().ok()?),
            _ => (s.to_string(), default_port),
        }
    };
    // DNS names, IPv4, IPv6 (with a zone id): nothing else reaches DNS, the log or a terminal
    let valid = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '%');
    if host.is_empty() || host.len() > MAX_HOST || !host.chars().all(valid) {
        return None;
    }
    Some((host, port))
}

/// Header names that describe one hop, never forwarded.
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "upgrade",
    "te",
    "trailer",
    "host",
];

fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

pub fn parse_head(head: &[u8]) -> Option<Head> {
    let text = std::str::from_utf8(head).ok()?;
    let mut lines = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l));
    let request = lines.next()?;
    let mut parts = request.split(' ');
    let method = parts.next()?;
    let target = parts.next()?;
    let version = parts.next()?;
    if parts.next().is_some()
        || method.len() > MAX_METHOD
        || !method.bytes().all(|b| b.is_ascii_alphabetic())
        || !version.starts_with("HTTP/1.")
        || target.is_empty()
    {
        return None;
    }
    let method = method.to_ascii_uppercase();
    let mut headers: Vec<(&str, &str)> = Vec::new();
    for line in lines.take_while(|l| !l.is_empty()) {
        // a bare CR or a line without a name is how requests get smuggled past a proxy
        if line.contains('\r') {
            return None;
        }
        let (name, value) = line.split_once(':')?;
        if !is_token(name) {
            return None;
        }
        headers.push((name, value.trim()));
    }
    let header = |n: &'static str| {
        headers
            .iter()
            .filter(move |(k, _)| k.eq_ignore_ascii_case(n))
            .map(|(_, v)| *v)
    };
    let provider = header("proxy-authorization")
        .find_map(provider_from_auth)
        .unwrap_or_else(|| "-".into());

    if method == "CONNECT" {
        let (host, port) = split_host_port(target, 443)?;
        return Some(Head {
            method,
            host,
            port,
            forward: None,
            body_limit: None,
            provider,
        });
    }
    let rest = target.strip_prefix("http://")?;
    let (authority, path) = match rest.find(['/', '?', '#']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let path = path.split('#').next().unwrap_or("");
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    let (host, port) = split_host_port(authority, 80)?;
    let authority = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);

    // body framing: Content-Length (all equal) or chunked, never both
    let mut lengths = header("content-length").map(|v| v.parse::<u64>().ok());
    let first = lengths.next();
    if first == Some(None) || lengths.any(|l| l != first.flatten()) {
        return None;
    }
    let chunked = header("transfer-encoding").next().is_some();
    if chunked && first.is_some() {
        return None;
    }
    let body_limit = if chunked {
        None
    } else {
        Some(first.flatten().unwrap_or(0))
    };

    // hop-by-hop headers, plus any the client names in Connection, stay here
    let named: Vec<String> = header("connection")
        .flat_map(|v| v.split(','))
        .map(|n| n.trim().to_ascii_lowercase())
        .collect();
    // RFC 9112 §3.2.2: a proxy replaces Host with the request target's authority
    let mut forward = format!("{method} {path} {version}\r\nHost: {authority}\r\n");
    for (name, value) in &headers {
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("proxy-")
            || HOP_BY_HOP.contains(&lower.as_str())
            || named.contains(&lower)
        {
            continue;
        }
        forward.push_str(&format!("{name}: {value}\r\n"));
    }
    forward.push_str("Connection: close\r\n\r\n");
    Some(Head {
        method,
        host,
        port,
        forward: Some(forward.into_bytes()),
        body_limit,
        provider,
    })
}

enum HeadRead {
    /// Head (through the blank line) and the bytes read past it.
    Head(Vec<u8>, Vec<u8>),
    /// Closed before sending anything: a port probe, not agent traffic.
    Empty,
    /// Closed or timed out mid-head.
    Partial,
    TooLarge,
}

fn head_end(buf: &[u8]) -> Option<usize> {
    let crlf = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4);
    let lf = buf.windows(2).position(|w| w == b"\n\n").map(|p| p + 2);
    match (crlf, lf) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

async fn read_head(stream: &mut TcpStream, timeout: Duration) -> HeadRead {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let n = match tokio::time::timeout_at(deadline, stream.read(&mut chunk)).await {
            Ok(Ok(n)) => n,
            _ => 0,
        };
        if n == 0 {
            return if buf.is_empty() {
                HeadRead::Empty
            } else {
                HeadRead::Partial
            };
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = head_end(&buf) {
            let rest = buf.split_off(end);
            return HeadRead::Head(buf, rest);
        }
        if buf.len() > MAX_HEAD {
            return HeadRead::TooLarge;
        }
    }
}

/// True when `addr` is the proxy's own listener (any loopback or unspecified address on its port,
/// IPv4-mapped IPv6 included).
fn targets_self(addr: &SocketAddr, own: Option<SocketAddr>) -> bool {
    let Some(own) = own else { return false };
    if addr.port() != own.port() {
        return false;
    }
    let ip = match addr.ip() {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        ip => ip,
    };
    ip == own.ip() || ip.is_loopback() || ip.is_unspecified()
}

/// Resolves `host` and tries the addresses with IPv6/IPv4 interleaved (first family first), each
/// with its own timeout, within the overall budget. `Denied` when every address is the proxy itself.
async fn connect_upstream(host: &str, port: u16, cfg: &Config) -> Result<TcpStream, Outcome> {
    let deadline = tokio::time::Instant::now() + cfg.connect_timeout;
    let mut addrs: Vec<SocketAddr> =
        match tokio::time::timeout_at(deadline, tokio::net::lookup_host((host, port))).await {
            Ok(Ok(a)) => a.collect(),
            Ok(Err(_)) => return Err(Outcome::ConnectError),
            Err(_) => return Err(Outcome::ConnectTimeout),
        };
    if addrs.is_empty() {
        return Err(Outcome::ConnectError);
    }
    addrs.retain(|a| !targets_self(a, cfg.self_addr));
    if addrs.is_empty() {
        return Err(Outcome::Denied);
    }
    let first_v6 = addrs[0].is_ipv6();
    let (mut a, mut b): (Vec<_>, Vec<_>) = addrs.into_iter().partition(|x| x.is_ipv6() == first_v6);
    let mut ordered = Vec::with_capacity(a.len() + b.len());
    a.reverse();
    b.reverse();
    while !a.is_empty() || !b.is_empty() {
        if let Some(x) = a.pop() {
            ordered.push(x);
        }
        if let Some(x) = b.pop() {
            ordered.push(x);
        }
    }
    let mut last = Outcome::ConnectError;
    for addr in ordered {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(Outcome::ConnectTimeout);
        }
        let budget = cfg.per_addr_timeout.min(deadline - now);
        match tokio::time::timeout(budget, TcpStream::connect(addr)).await {
            Ok(Ok(s)) => return Ok(s),
            Ok(Err(_)) => last = Outcome::ConnectError,
            Err(_) => last = Outcome::ConnectTimeout,
        }
    }
    Err(last)
}

/// Milliseconds since `base`, never 0 (0 means "not yet").
fn stamp(base: Instant) -> u64 {
    base.elapsed().as_millis() as u64 + 1
}

/// Copies `from` → `to`, counting bytes, noting activity and (optionally) the first byte time.
/// Past `limit` bytes the rest is read and dropped, so the connection stays open until the client
/// closes it but nothing more reaches `to`.
async fn pump<R, W>(
    mut from: R,
    mut to: W,
    base: Instant,
    last_activity: Arc<AtomicU64>,
    first_byte: Option<Arc<AtomicU64>>,
    mut limit: Option<u64>,
) -> u64
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; BUF];
    let mut total = 0u64;
    loop {
        let n = match from.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let now = stamp(base);
        if let Some(fb) = &first_byte {
            let _ = fb.compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed);
        }
        last_activity.store(now, Ordering::Relaxed);
        let send = match limit.as_mut() {
            Some(left) => {
                let s = (n as u64).min(*left);
                *left -= s;
                s as usize
            }
            None => n,
        };
        if send > 0 && to.write_all(&buf[..send]).await.is_err() {
            break;
        }
        total += send as u64;
    }
    let _ = to.shutdown().await;
    total
}

async fn reply(stream: &mut TcpStream, status: &str) {
    let msg = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let _ = stream.write_all(msg.as_bytes()).await;
    let _ = stream.shutdown().await;
}

pub async fn handle(mut client: TcpStream, cfg: Arc<Config>, sink: Sink) {
    let start = Instant::now();
    let mut event = Event {
        ts: now_ms(),
        provider: "-".into(),
        host: String::new(),
        port: 0,
        method: String::new(),
        outcome: Outcome::BadRequest,
        error: None,
        dur_ms: 0,
        ttfb_ms: None,
        up: 0,
        down: 0,
    };
    let finish = |mut event: Event, sink: &Sink| {
        event.dur_ms = start.elapsed().as_millis() as u64;
        sink.send(event);
    };

    let (raw, leftover) = match read_head(&mut client, cfg.head_timeout).await {
        HeadRead::Head(h, rest) => (h, rest),
        HeadRead::Empty => return,
        HeadRead::Partial => {
            reply(&mut client, "400 Bad Request").await;
            event.error = Some("incomplete request head".into());
            return finish(event, &sink);
        }
        HeadRead::TooLarge => {
            reply(&mut client, "431 Request Header Fields Too Large").await;
            event.error = Some("request head too large".into());
            return finish(event, &sink);
        }
    };
    let Some(parsed) = parse_head(&raw) else {
        reply(&mut client, "400 Bad Request").await;
        event.error = Some("not a proxy request".into());
        return finish(event, &sink);
    };
    event.provider = parsed.provider.clone();
    event.host = parsed.host.clone();
    event.port = parsed.port;
    event.method = parsed.method.clone();

    if is_denied(&parsed.host, &cfg.deny) {
        reply(&mut client, "403 Forbidden").await;
        event.outcome = Outcome::Denied;
        return finish(event, &sink);
    }

    let upstream = match connect_upstream(&parsed.host, parsed.port, &cfg).await {
        Ok(s) => s,
        Err(outcome) => {
            let (status, error) = match outcome {
                Outcome::ConnectTimeout => ("504 Gateway Timeout", "connect timed out"),
                Outcome::Denied => ("403 Forbidden", "target is the proxy itself"),
                _ => ("502 Bad Gateway", "connect failed"),
            };
            reply(&mut client, status).await;
            event.outcome = outcome;
            event.error = Some(error.into());
            return finish(event, &sink);
        }
    };
    let _ = upstream.set_nodelay(true);
    let _ = client.set_nodelay(true);
    let (ur, mut uw) = upstream.into_split();

    let base = Instant::now();
    event.outcome = Outcome::Ok;
    if let Some(forward) = &parsed.forward {
        if uw.write_all(forward).await.is_err() {
            event.outcome = Outcome::ConnectError;
            event.error = Some("upstream write failed".into());
            return finish(event, &sink);
        }
    } else if client
        .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
        .await
        .is_err()
    {
        return finish(event, &sink);
    }
    let mut limit = parsed.body_limit;
    let first = match limit.as_mut() {
        Some(left) => {
            let n = (leftover.len() as u64).min(*left);
            *left -= n;
            &leftover[..n as usize]
        }
        None => &leftover[..],
    };
    if !first.is_empty() && uw.write_all(first).await.is_err() {
        return finish(event, &sink);
    }
    let sent_early = first.len() as u64;

    let (cr, cw) = client.into_split();
    let last_activity = Arc::new(AtomicU64::new(stamp(base)));
    let first_byte = Arc::new(AtomicU64::new(0));
    let mut up_task = tokio::spawn(pump(cr, uw, base, last_activity.clone(), None, limit));
    let mut down_task = tokio::spawn(pump(
        ur,
        cw,
        base,
        last_activity.clone(),
        Some(first_byte.clone()),
        None,
    ));

    let mut idle = false;
    let (mut up, mut down) = (None, None);
    let idle_ms = cfg.idle_timeout.as_millis() as u64;
    let mut tick = tokio::time::interval(Duration::from_secs(5).min(cfg.idle_timeout));
    while up.is_none() || down.is_none() {
        tokio::select! {
            r = &mut up_task, if up.is_none() => up = Some(r.unwrap_or(0)),
            r = &mut down_task, if down.is_none() => down = Some(r.unwrap_or(0)),
            _ = tick.tick() => {
                if stamp(base).saturating_sub(last_activity.load(Ordering::Relaxed)) >= idle_ms {
                    idle = true;
                    if up.is_none() { up_task.abort(); }
                    if down.is_none() { down_task.abort(); }
                    up = Some(up.unwrap_or(0));
                    down = Some(down.unwrap_or(0));
                }
            }
        }
    }
    event.up = up.unwrap_or(0) + sent_early;
    event.down = down.unwrap_or(0);
    event.ttfb_ms = match first_byte.load(Ordering::Relaxed) {
        0 => None,
        t => Some(t - 1),
    };
    if idle {
        event.outcome = Outcome::Idle;
    }
    finish(event, &sink);
}

/// Accepts forever. An accept error (out of file descriptors, aborted handshake) is logged and
/// retried after a short pause instead of ending the service.
pub async fn serve(listener: TcpListener, mut cfg: Config, sink: Sink) {
    cfg.self_addr = listener.local_addr().ok();
    let permits = Arc::new(Semaphore::new(cfg.max_conns.max(1)));
    let cfg = Arc::new(cfg);
    let (mut errors, mut refused) = (0u64, 0u64);
    loop {
        match listener.accept().await {
            Ok((stream, _)) => match permits.clone().try_acquire_owned() {
                Ok(permit) => {
                    let (cfg, sink) = (cfg.clone(), sink.clone());
                    tokio::spawn(async move {
                        handle(stream, cfg, sink).await;
                        drop(permit);
                    });
                }
                Err(_) => {
                    refused += 1;
                    if refused.is_power_of_two() {
                        eprintln!(
                            "agent-netproxy: {} connections open, refused one ({refused} so far)",
                            cfg.max_conns
                        );
                    }
                    drop(stream);
                }
            },
            Err(e) => {
                errors += 1;
                if errors.is_power_of_two() {
                    eprintln!("agent-netproxy: accept failed ({errors} so far): {e}");
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deny_matches_subdomains_only() {
        let deny = vec!["play.googleapis.com".to_string()];
        assert!(is_denied("play.googleapis.com", &deny));
        assert!(is_denied("PLAY.googleapis.com.", &deny));
        assert!(is_denied("x.play.googleapis.com", &deny));
        assert!(!is_denied("googleapis.com", &deny));
        assert!(!is_denied("display.googleapis.com", &deny));
        assert!(!is_denied("anything", &["".to_string()]));
        assert_eq!(normalize_host(".Example.COM."), "example.com");
    }

    #[test]
    fn parses_connect_with_provider() {
        // "claudeAgent:x"
        let h = parse_head(b"CONNECT api.example.com:443 HTTP/1.1\r\nHost: api.example.com:443\r\nProxy-Authorization: Basic Y2xhdWRlQWdlbnQ6eA==\r\n\r\n").unwrap();
        assert_eq!(h.method, "CONNECT");
        assert_eq!((h.host.as_str(), h.port), ("api.example.com", 443));
        assert_eq!(h.provider, "claudeAgent");
        assert!(h.forward.is_none());
    }

    #[test]
    fn plain_http_is_one_request_per_connection() {
        let h = parse_head(b"GET http://example.com:8080/a?b=1 HTTP/1.1\r\nHost: example.com:8080\r\nProxy-Connection: keep-alive\r\nConnection: keep-alive\r\nKeep-Alive: timeout=5\r\nProxy-Authorization: Basic Y29kZXg6eA==\r\nAccept: */*\r\n\r\n").unwrap();
        assert_eq!((h.host.as_str(), h.port), ("example.com", 8080));
        assert_eq!(h.provider, "codex");
        let fwd = String::from_utf8(h.forward.unwrap()).unwrap();
        assert_eq!(
            fwd,
            "GET /a?b=1 HTTP/1.1\r\nHost: example.com:8080\r\nAccept: */*\r\nConnection: close\r\n\r\n"
        );
    }

    #[test]
    fn userinfo_and_long_hosts_never_logged() {
        let h = parse_head(b"GET http://user:secret@example.com/x HTTP/1.1\r\n\r\n").unwrap();
        assert_eq!((h.host.as_str(), h.port), ("example.com", 80));
        let long = format!("CONNECT {}:443 HTTP/1.1\r\n\r\n", "a".repeat(300));
        assert!(parse_head(long.as_bytes()).is_none());
    }

    #[test]
    fn ipv6_bare_lf_and_missing_provider() {
        let h = parse_head(b"CONNECT [::1]:8443 HTTP/1.1\r\n\r\n").unwrap();
        assert_eq!(
            (h.host.as_str(), h.port, h.provider.as_str()),
            ("::1", 8443, "-")
        );
        let lf = parse_head(
            b"CONNECT a.example:443 HTTP/1.1\nProxy-Authorization: Basic Y29kZXg6eA==\n\n",
        )
        .unwrap();
        assert_eq!(
            (lf.host.as_str(), lf.provider.as_str()),
            ("a.example", "codex")
        );
        assert!(parse_head(b"GET /relative HTTP/1.1\r\n\r\n").is_none());
        assert_eq!(head_end(b"A\n\nrest"), Some(3));
        assert_eq!(head_end(b"A\r\n\r\nrest"), Some(5));
    }

    #[test]
    fn provider_tag_is_sanitized() {
        // "a b/c<script>:pw"
        let tag = provider_from_auth("Basic YSBiL2M8c2NyaXB0Pjpwdw==").unwrap();
        assert_eq!(tag, "abcscript");
    }

    #[tokio::test]
    async fn end_to_end_tunnel_deny_and_log() {
        use crate::event::spawn_writer;
        let dir = tempfile::tempdir().unwrap();
        let sink = spawn_writer(dir.path().to_path_buf(), Duration::from_secs(86_400)).unwrap();

        // upstream echo server
        let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_port = echo.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = echo.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    while let Ok(n) = s.read(&mut buf).await {
                        if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy.local_addr().unwrap();
        let mut cfg = Config::default();
        cfg.deny.push("denied.test".into());
        tokio::spawn(serve(proxy, cfg, sink));

        // tunnel tagged "codex" (codex:x)
        let mut c = TcpStream::connect(proxy_addr).await.unwrap();
        let req = format!(
            "CONNECT 127.0.0.1:{echo_port} HTTP/1.1\r\nProxy-Authorization: Basic Y29kZXg6eA==\r\n\r\nhello"
        );
        c.write_all(req.as_bytes()).await.unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 256];
        while !got.ends_with(b"hello") {
            let n = c.read(&mut buf).await.unwrap();
            assert!(n > 0);
            got.extend_from_slice(&buf[..n]);
        }
        assert!(got.starts_with(b"HTTP/1.1 200 Connection established\r\n\r\n"));
        drop(c);

        // denied host
        let mut d = TcpStream::connect(proxy_addr).await.unwrap();
        d.write_all(b"CONNECT play.googleapis.com:443 HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut resp = String::new();
        d.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 403"));

        // connect failure (nothing listens on port 9 of 127.0.0.1 in tests)
        let mut f = TcpStream::connect(proxy_addr).await.unwrap();
        f.write_all(b"CONNECT 127.0.0.1:9 HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut resp = String::new();
        f.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 502"), "{resp}");

        // garbage gets 400 and a bad_request event
        let mut g = TcpStream::connect(proxy_addr).await.unwrap();
        g.write_all(b"HELLO\r\n\r\n").await.unwrap();
        let mut resp = String::new();
        g.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 400"), "{resp}");

        // a probe that sends nothing leaves no event
        drop(TcpStream::connect(proxy_addr).await.unwrap());

        let mut events = Vec::new();
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            events = crate::report::load(dir.path(), 0);
            if events.len() >= 4 {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let events = if events.len() >= 4 {
            crate::report::load(dir.path(), 0)
        } else {
            events
        };
        assert_eq!(events.len(), 4, "{events:?}");
        let ok = events.iter().find(|e| e.port == echo_port).unwrap();
        assert_eq!((ok.provider.as_str(), ok.outcome), ("codex", Outcome::Ok));
        assert_eq!((ok.up, ok.down), (5, 5));
        assert!(ok.ttfb_ms.is_some());
        assert!(events
            .iter()
            .any(|e| e.host == "play.googleapis.com" && e.outcome == Outcome::Denied));
        assert!(events
            .iter()
            .any(|e| e.port == 9 && e.outcome == Outcome::ConnectError));
        assert!(events.iter().any(|e| e.outcome == Outcome::BadRequest));
    }

    #[tokio::test]
    async fn interleaves_address_families() {
        // localhost resolves to ::1 and/or 127.0.0.1; a listener on 127.0.0.1 must be reached
        // even when ::1 comes first and refuses.
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = l.accept().await;
        });
        let cfg = Config::default();
        assert!(connect_upstream("localhost", port, &cfg).await.is_ok());
        assert_eq!(
            connect_upstream("no-such-host.invalid", 443, &cfg)
                .await
                .err(),
            Some(Outcome::ConnectError)
        );
    }

    #[test]
    fn rejects_smuggling_shapes_and_odd_hosts() {
        let bad: &[&[u8]] = &[
            b"GET http://a.example/ HTTP/1.1\r\nX-A: 1\rX-B: 2\r\n\r\n",
            b"GET http://a.example/ HTTP/1.1\r\nno-colon-line\r\n\r\n",
            b"GET http://a.example/ HTTP/1.1\r\nBad Name: 1\r\n\r\n",
            b"GET http://a.example/ HTTP/1.1 extra\r\n\r\n",
            b"GET http://a.example/ FTP/1.0\r\n\r\n",
            b"GET http://a.example/ HTTP/1.1\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n",
            b"GET http://a.example/ HTTP/1.1\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\n",
            b"CONNECT [::1]junk HTTP/1.1\r\n\r\n",
            b"CONNECT \x1b[31mx:443 HTTP/1.1\r\n\r\n",
            b"CONNECT a/b:443 HTTP/1.1\r\n\r\n",
        ];
        for b in bad {
            assert!(parse_head(b).is_none(), "{}", String::from_utf8_lossy(b));
        }
        let long_method = format!("{} http://a.example/ HTTP/1.1\r\n\r\n", "A".repeat(17));
        assert!(parse_head(long_method.as_bytes()).is_none());
    }

    #[test]
    fn bare_token_auth_is_not_logged() {
        // base64("secret_token_without_colon")
        let h = parse_head(b"CONNECT a.example:443 HTTP/1.1\r\nProxy-Authorization: Basic c2VjcmV0X3Rva2VuX3dpdGhvdXRfY29sb24=\r\n\r\n").unwrap();
        assert_eq!(h.provider, "-");
    }

    #[test]
    fn plain_http_rewrites_host_and_strips_hop_headers() {
        let h = parse_head(b"POST http://a.example/x?q#frag HTTP/1.1\r\nHost: play.googleapis.com\r\nConnection: X-Secret, keep-alive\r\nX-Secret: 1\r\nUpgrade: h2c\r\nTE: trailers\r\nContent-Length: 3\r\n\r\n").unwrap();
        assert_eq!(h.body_limit, Some(3));
        let fwd = String::from_utf8(h.forward.unwrap()).unwrap();
        assert_eq!(
            fwd,
            "POST /x?q HTTP/1.1\r\nHost: a.example\r\nContent-Length: 3\r\nConnection: close\r\n\r\n"
        );
        let g = parse_head(b"GET http://a.example?x HTTP/1.1\r\n\r\n").unwrap();
        assert_eq!((g.host.as_str(), g.body_limit), ("a.example", Some(0)));
        assert!(String::from_utf8(g.forward.unwrap())
            .unwrap()
            .starts_with("GET /?x HTTP/1.1\r\n"));
        let c =
            parse_head(b"POST http://a.example/ HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n")
                .unwrap();
        assert_eq!(c.body_limit, None);
    }

    #[test]
    fn self_targets() {
        let own: SocketAddr = "127.0.0.1:18899".parse().unwrap();
        for a in [
            "127.0.0.1:18899",
            "127.0.0.2:18899",
            "[::1]:18899",
            "[::ffff:127.0.0.1]:18899",
            "0.0.0.0:18899",
        ] {
            assert!(targets_self(&a.parse().unwrap(), Some(own)), "{a}");
        }
        for a in ["127.0.0.1:18898", "198.51.100.7:18899"] {
            assert!(!targets_self(&a.parse().unwrap(), Some(own)), "{a}");
        }
        assert!(!targets_self(&own, None));
    }

    #[tokio::test]
    async fn refuses_loops_and_pipelined_requests() {
        use crate::event::spawn_writer;
        let dir = tempfile::tempdir().unwrap();
        let sink = spawn_writer(dir.path().to_path_buf(), Duration::from_secs(86_400)).unwrap();

        // upstream that records everything it receives, then answers and closes after 300 ms
        let up = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = up.local_addr().unwrap().port();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        tokio::spawn(async move {
            let (mut s, _) = up.accept().await.unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 1024];
            let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
            while let Ok(Ok(n)) = tokio::time::timeout_at(deadline, s.read(&mut buf)).await {
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n]);
            }
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await;
            tx.send(got).unwrap();
        });

        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = proxy.local_addr().unwrap();
        tokio::spawn(serve(proxy, Config::default(), sink));

        // CONNECT to the proxy itself (as 127.1 would resolve) is refused
        let mut c = TcpStream::connect(addr).await.unwrap();
        c.write_all(format!("CONNECT 127.0.0.1:{} HTTP/1.1\r\n\r\n", addr.port()).as_bytes())
            .await
            .unwrap();
        let mut resp = String::new();
        c.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 403"), "{resp}");

        // a second request pipelined after a body-less GET never reaches the upstream
        let mut p = TcpStream::connect(addr).await.unwrap();
        p.write_all(format!("GET http://127.0.0.1:{up_port}/first HTTP/1.1\r\n\r\nGET /second HTTP/1.1\r\nHost: play.googleapis.com\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let got = String::from_utf8(rx.recv().await.unwrap()).unwrap();
        assert_eq!(
            got,
            format!(
                "GET /first HTTP/1.1\r\nHost: 127.0.0.1:{up_port}\r\nConnection: close\r\n\r\n"
            )
        );
    }
}
