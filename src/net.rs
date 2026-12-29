//! Network endpoints and a minimal blocking HTTP/1.0 client for Icecast audio streams.
//!
//! Audio uses raw `TcpStream`s on a dedicated thread: Icecast answers HTTP/1.0 with a
//! plain (non-chunked) body, so the socket *is* the audio byte stream – zero copies,
//! no async bridging, and the decoder reads straight from the kernel buffer.

use crate::sync::{LockExt, RwLockExt};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

/// Where streams come from, in order: livemasjid's relay (what its own player uses since
/// Dec 2026; it relays any live mount on demand), then the origin. A relay host learnt from
/// the website ([`set_learned_host`]) goes first, so a server move is picked up by itself.
pub const STREAM_HOSTS: &[(&str, u16)] = &[("relay.livemasjid.com", 8000), ("livemasjid.com", 8000)];
/// Icecast's plain-HTTP port (the site's own player uses TLS on 8443).
const ICECAST_PORT: u16 = 8000;

static LEARNED_HOST: RwLock<Option<String>> = RwLock::new(None);

/// Use `host` (from livemasjid's masjid page) as the first stream server. Only livemasjid's own
/// host names are accepted, so a changed page can never point the Pi anywhere else.
pub fn set_learned_host(host: Option<&str>) {
    *LEARNED_HOST.write_lock() = host.filter(|h| is_livemasjid_host(h)).map(str::to_owned);
}

pub fn learned_host() -> Option<String> {
    LEARNED_HOST.read_lock().clone()
}

pub fn is_livemasjid_host(h: &str) -> bool {
    let ok_chars =
        !h.is_empty() && h.len() < 64 && h.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-');
    ok_chars && !h.contains("..") && (h == "livemasjid.com" || h.ends_with(".livemasjid.com")) && !h.starts_with("www.")
}

/// The stream servers to try, in order (learnt host first, no duplicates).
pub fn stream_hosts() -> Vec<(String, u16)> {
    let mut hosts: Vec<(String, u16)> = LEARNED_HOST.read_lock().iter().map(|h| (h.clone(), ICECAST_PORT)).collect();
    for (h, p) in STREAM_HOSTS {
        if !hosts.iter().any(|(x, _)| x == h) {
            hosts.push(((*h).to_string(), *p));
        }
    }
    hosts
}

pub fn www_bases() -> &'static [&'static str] {
    if cfg!(feature = "tls") { &["https://www.livemasjid.com", "http://www.livemasjid.com"] } else { &["http://www.livemasjid.com"] }
}

/// A place to learn which masjids are live.
#[derive(Clone, Debug, PartialEq)]
pub struct StatusSource {
    pub url: String,
    /// The website: a 403/429 trips the shared [`crate::site::SiteGuard`].
    pub website: bool,
    /// Lists every live mount. The relay only lists mounts somebody is listening to, so a
    /// mount missing from it may still be live.
    pub complete: bool,
}

/// Status sources, tried in order within one check. First the website's copy of the origin's
/// status (exactly what livemasjid's own page polls), then the relay's own (partial) list.
pub fn status_sources() -> Vec<StatusSource> {
    let mut v = vec![StatusSource { url: format!("{}/api/status-json.xsl", www_bases()[0]), website: true, complete: true }];
    if let Some((host, port)) = stream_hosts().into_iter().next() {
        v.push(StatusSource { url: format!("http://{host}:{port}/status-json.xsl"), website: false, complete: false });
    }
    v
}

/// Server addresses that keep refusing connections. A server that refuses us (while it answers
/// everyone else) is blocking this network, and knocking every few seconds is exactly what keeps
/// an automatic block alive. After [`REFUSALS_BEFORE_PAUSE`] refusals in a row an address is left
/// alone for 5 min, doubling up to an hour (so a server restart costs minutes, a block ~1 try/h).
static REFUSED: Mutex<Option<HashMap<SocketAddr, Refusals>>> = Mutex::new(None);
const REFUSALS_BEFORE_PAUSE: u32 = 3;

#[derive(Clone, Copy)]
struct Refusals {
    count: u32,
    until: Option<Instant>,
}

/// How long to leave an address alone after `count` refusals in a row.
fn refused_pause(count: u32) -> Option<Duration> {
    let over = count.checked_sub(REFUSALS_BEFORE_PAUSE)?;
    Some(Duration::from_secs((300u64 << over.min(4)).min(3600)))
}

fn refused_recently(a: &SocketAddr) -> bool {
    REFUSED.locked().as_ref().and_then(|m| m.get(a)).and_then(|r| r.until).is_some_and(|t| Instant::now() < t)
}

/// While refusing servers are being left alone: when the first of them may be tried again.
pub fn refused_retry_at() -> Option<Instant> {
    REFUSED.locked().as_ref()?.values().filter_map(|r| r.until).min()
}

fn note_refused(a: SocketAddr, refused: bool) {
    if a.ip().is_loopback() {
        return; // local test servers come and go
    }
    let mut g = REFUSED.locked();
    let m = g.get_or_insert_with(HashMap::new);
    if refused {
        let r = m.entry(a).or_insert(Refusals { count: 0, until: None });
        r.count += 1;
        r.until = refused_pause(r.count).map(|d| Instant::now() + d);
    } else {
        m.remove(&a);
    }
}

pub const USER_AGENT: &str = concat!("livemasjid-pi/", env!("CARGO_PKG_VERSION"));

pub struct StreamConn {
    pub reader: BufReader<TcpStream>,
    pub content_type: String,
    pub url: String,
}

#[derive(Debug)]
pub enum OpenError {
    /// 404: the mount is not live.
    NotFound,
    /// The server is down or turning us away. `now`: an address refused just now, which also proves
    /// our own network works; otherwise every address refused earlier and is being left alone.
    Refused {
        why: String,
        now: bool,
    },
    Other(String),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::NotFound => write!(f, "not live (404)"),
            OpenError::Refused { why: s, .. } | OpenError::Other(s) => f.write_str(s),
        }
    }
}

pub fn open_stream(host: &str, port: u16, path: &str) -> Result<StreamConn, OpenError> {
    let mut target = (host.to_string(), port, path.to_string());
    for _hop in 0..3 {
        let (h, p, path) = &target;
        let addrs: Vec<_> = (h.as_str(), *p).to_socket_addrs().map_err(|e| OpenError::Other(format!("dns {h}: {e}")))?.collect();
        let mut last = OpenError::Other(format!("no address for {h}"));
        let mut sock = None;
        let mut refused_now = false;
        let mut all_paused = !addrs.is_empty();
        for a in addrs {
            if refused_recently(&a) {
                last = OpenError::Other(format!("connect {a}: refused earlier; leaving it alone for a while"));
                continue;
            }
            all_paused = false;
            match TcpStream::connect_timeout(&a, Duration::from_secs(4)) {
                Ok(s) => {
                    note_refused(a, false);
                    sock = Some(s);
                    break;
                }
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::ConnectionRefused {
                        note_refused(a, true);
                        refused_now = true;
                    }
                    last = OpenError::Other(format!("connect {a}: {e}"));
                }
            }
        }
        let sock = sock.ok_or(match last {
            OpenError::Other(why) if refused_now || all_paused => OpenError::Refused { why, now: refused_now },
            e => e,
        })?;
        let io = |e: std::io::Error| OpenError::Other(format!("{h}: {e}"));
        sock.set_nodelay(true).map_err(io)?;
        // Pages arrive about once a second; 6 s of silence means the connection stalled.
        sock.set_read_timeout(Some(Duration::from_secs(6))).map_err(io)?;
        sock.set_write_timeout(Some(Duration::from_secs(4))).map_err(io)?;
        // One write: Icecast resets connections whose request line arrives fragmented.
        let req = format!("GET {path} HTTP/1.0\r\nHost: {h}\r\nUser-Agent: {USER_AGENT}\r\nAccept: */*\r\nConnection: close\r\n\r\n");
        (&sock).write_all(req.as_bytes()).map_err(io)?;
        let mut r = BufReader::with_capacity(32 * 1024, sock);
        let mut line = String::new();
        r.read_line(&mut line).map_err(io)?;
        let code: u16 = line.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
        let mut ctype = String::new();
        let mut location = None;
        let mut total = 0;
        loop {
            let mut hl = String::new();
            let n = r.read_line(&mut hl).map_err(io)?;
            total += n;
            if n == 0 || hl.trim().is_empty() || total > 16 * 1024 {
                break;
            }
            if let Some((k, v)) = hl.split_once(':') {
                match k.trim().to_ascii_lowercase().as_str() {
                    "content-type" => ctype = v.trim().to_ascii_lowercase(),
                    "location" => location = Some(v.trim().to_string()),
                    _ => {}
                }
            }
        }
        match code {
            200 => {
                return Ok(StreamConn { reader: r, content_type: ctype, url: format!("http://{h}:{p}{path}") });
            }
            301 | 302 | 303 | 307 | 308 => {
                let loc = location.ok_or_else(|| OpenError::Other("redirect without location".into()))?;
                target = parse_http_url(&loc).ok_or_else(|| OpenError::Other(format!("unsupported redirect {loc}")))?;
            }
            404 => return Err(OpenError::NotFound),
            0 => return Err(OpenError::Other(format!("{h}: bad response"))),
            c => return Err(OpenError::Other(format!("{h}: HTTP {c}"))),
        }
    }
    Err(OpenError::Other("too many redirects".into()))
}

fn parse_http_url(u: &str) -> Option<(String, u16, String)> {
    let rest = u.strip_prefix("http://")?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().ok()?),
        None => (hostport, 80),
    };
    Some((host.to_string(), port, path.to_string()))
}

/// Why a request failed, in the terms the UI needs: is it *our* internet, or the server?
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// No DNS or no route: the Pi's own internet is down.
    Offline,
    /// The server refused the connection (blocked, or restarting).
    Refused,
    /// 403/429: the server answered and turned us away.
    Blocked,
    Timeout,
    Other,
}

impl Failure {
    pub fn as_str(self) -> &'static str {
        match self {
            Failure::Offline => "offline",
            Failure::Refused => "refused",
            Failure::Blocked => "blocked",
            Failure::Timeout => "timeout",
            Failure::Other => "error",
        }
    }

    /// Classify an error from `reqwest` (or anything wrapping an `io::Error`).
    pub fn of(e: &anyhow::Error) -> Self {
        if let Some(r) = e.downcast_ref::<reqwest::Error>() {
            if r.status().is_some_and(|s| matches!(s.as_u16(), 403 | 429)) {
                return Failure::Blocked;
            }
            if r.is_timeout() {
                return Failure::Timeout;
            }
        }
        let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(e.as_ref());
        while let Some(err) = cur {
            if let Some(io) = err.downcast_ref::<std::io::Error>() {
                use std::io::ErrorKind as K;
                match io.kind() {
                    K::ConnectionRefused => return Failure::Refused,
                    K::NetworkUnreachable | K::HostUnreachable | K::NetworkDown => return Failure::Offline,
                    K::TimedOut => return Failure::Timeout,
                    _ => {}
                }
            }
            let text = err.to_string().to_ascii_lowercase();
            if text.contains("dns error") || text.contains("failed to lookup address") || text.contains("name or service not known") {
                return Failure::Offline;
            }
            cur = err.source();
        }
        Failure::Other
    }
}

pub fn build_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(8))
        .pool_idle_timeout(Duration::from_secs(50))
        .tcp_keepalive(Duration::from_secs(30))
        .build()
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_urls() {
        assert_eq!(
            super::parse_http_url("http://relay2.livemasjid.com:8000/x.mp3"),
            Some(("relay2.livemasjid.com".into(), 8000, "/x.mp3".into()))
        );
        assert_eq!(super::parse_http_url("http://a.b"), Some(("a.b".into(), 80, "/".into())));
        assert_eq!(super::parse_http_url("https://a.b/"), None);
    }

    #[test]
    fn parses_more_urls() {
        assert_eq!(super::parse_http_url("http://a.b:80"), Some(("a.b".into(), 80, "/".into())));
        assert_eq!(super::parse_http_url("http://a.b/x/y?z=1"), Some(("a.b".into(), 80, "/x/y?z=1".into())));
        assert_eq!(super::parse_http_url("http://[::1]:8000/x"), Some(("[::1]".into(), 8000, "/x".into())));
        assert_eq!(super::parse_http_url("http://a.b:notaport/x"), None);
        assert_eq!(super::parse_http_url("a.b/x"), None);
    }

    #[test]
    fn endpoint_lists() {
        let s = super::status_sources();
        assert_eq!(s.len(), 2);
        assert!(s[0].website && s[0].complete && s[0].url.ends_with("www.livemasjid.com/api/status-json.xsl"), "{s:?}");
        assert!(!s[1].website && !s[1].complete && s[1].url.ends_with(":8000/status-json.xsl"), "the relay lists only some mounts");
        assert_eq!(super::www_bases().len(), if cfg!(feature = "tls") { 2 } else { 1 });
        assert!(super::www_bases().iter().all(|b| b.starts_with("http")));
        assert!(super::USER_AGENT.starts_with("livemasjid-pi/"));
        assert_eq!(super::STREAM_HOSTS[0].0, "relay.livemasjid.com", "the relay first, like livemasjid's own player");
    }

    #[test]
    fn only_livemasjid_hosts_can_be_learnt() {
        use super::is_livemasjid_host as ok;
        assert!(ok("relay.livemasjid.com") && ok("relay3.livemasjid.com") && ok("livemasjid.com"));
        assert!(!ok("www.livemasjid.com"), "the website is not a stream server");
        assert!(!ok("evil.com") && !ok("livemasjid.com.evil.com") && !ok("xlivemasjid.com") && !ok(""));
        assert!(!ok("relay..livemasjid.com") && !ok("Relay.livemasjid.com") && !ok("relay.livemasjid.com:8000"));
        assert!(!ok(&format!("{}.livemasjid.com", "a".repeat(60))));
    }

    #[test]
    fn a_learnt_host_goes_first_without_duplicates() {
        // The only test that touches the learnt host (a process-wide setting).
        super::set_learned_host(Some("relay9.livemasjid.com"));
        let h = super::stream_hosts();
        assert_eq!(h[0], ("relay9.livemasjid.com".to_string(), 8000));
        assert_eq!(h.len(), 3);
        super::set_learned_host(Some("relay.livemasjid.com"));
        assert_eq!(super::stream_hosts().len(), 2, "already in the list");
        super::set_learned_host(Some("evil.com"));
        assert_eq!(super::stream_hosts()[0].0, "relay.livemasjid.com", "rejected");
        assert_eq!(super::learned_host(), None);
        super::set_learned_host(None);
        assert_eq!(super::stream_hosts().len(), 2);
    }

    #[test]
    fn repeated_refusals_pause_an_address_with_back_off() {
        use std::time::Duration;
        assert_eq!(super::refused_pause(1), None);
        assert_eq!(super::refused_pause(2), None, "a restart refuses a few times");
        assert_eq!(super::refused_pause(3), Some(Duration::from_secs(300)));
        assert_eq!(super::refused_pause(4), Some(Duration::from_secs(600)));
        assert_eq!(super::refused_pause(9), Some(Duration::from_secs(3600)), "at most an hour");

        let a: std::net::SocketAddr = "203.0.113.7:8000".parse().unwrap();
        for _ in 0..2 {
            super::note_refused(a, true);
        }
        assert!(!super::refused_recently(&a));
        super::note_refused(a, true);
        assert!(super::refused_recently(&a), "third refusal in a row");
        assert!(super::refused_retry_at().is_some_and(|t| t > std::time::Instant::now()));
        super::note_refused(a, false);
        assert!(!super::refused_recently(&a), "a connection clears it");

        let local: std::net::SocketAddr = "127.0.0.1:9".parse().unwrap();
        for _ in 0..5 {
            super::note_refused(local, true);
        }
        assert!(!super::refused_recently(&local), "loopback is never paused");
    }

    #[test]
    fn classifies_failures() {
        use super::Failure;
        let io = |k| anyhow::Error::new(std::io::Error::new(k, "x"));
        assert_eq!(Failure::of(&io(std::io::ErrorKind::ConnectionRefused)), Failure::Refused);
        assert_eq!(Failure::of(&io(std::io::ErrorKind::NetworkUnreachable)), Failure::Offline);
        assert_eq!(Failure::of(&io(std::io::ErrorKind::TimedOut)), Failure::Timeout);
        assert_eq!(Failure::of(&anyhow::anyhow!("dns error: failed to lookup address information")), Failure::Offline);
        assert_eq!(Failure::of(&anyhow::anyhow!("something else")), Failure::Other);
        let wrapped = anyhow::Error::new(std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "no")).context("sending");
        assert_eq!(Failure::of(&wrapped), Failure::Refused, "looks through the chain");
        let names: Vec<_> =
            [Failure::Offline, Failure::Refused, Failure::Blocked, Failure::Timeout, Failure::Other].iter().map(|f| f.as_str()).collect();
        assert_eq!(names, ["offline", "refused", "blocked", "timeout", "error"]);
    }

    #[tokio::test]
    async fn classifies_real_http_failures() {
        use super::Failure;
        let client = super::build_client().unwrap();
        let (base, _) = crate::integrations::test_http::serve(|_| (429, String::new())).await;
        let e = client.get(&base).send().await.unwrap().error_for_status().err().unwrap();
        assert_eq!(Failure::of(&e.into()), Failure::Blocked);
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let e = client.get(format!("http://127.0.0.1:{port}/")).send().await.err().unwrap();
        assert_eq!(Failure::of(&e.into()), Failure::Refused);
    }

    #[test]
    fn open_errors_read_well() {
        assert_eq!(super::OpenError::NotFound.to_string(), "not live (404)");
        assert_eq!(super::OpenError::Other("boom".into()).to_string(), "boom");
    }

    use std::io::Read;
    use std::net::TcpListener;

    /// One-shot HTTP server on localhost: answers with `response`, then closes.
    fn serve(response: &[u8]) -> u16 {
        let response = response.to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req = [0u8; 2048];
            let _ = sock.read(&mut req);
            use std::io::Write;
            sock.write_all(&response).unwrap();
        });
        port
    }

    #[test]
    fn opens_a_stream_and_reads_headers() {
        let port = serve(b"HTTP/1.0 200 OK\r\nContent-Type: audio/OGG\r\nX-Other: 1\r\n\r\nbody");
        let c = super::open_stream("127.0.0.1", port, "/makkah").unwrap();
        assert_eq!(c.content_type, "audio/ogg");
        assert_eq!(c.url, format!("http://127.0.0.1:{port}/makkah"));
    }

    #[test]
    fn maps_status_codes_to_open_errors() {
        let port = serve(b"HTTP/1.0 404 Not Found\r\n\r\n");
        assert!(matches!(super::open_stream("127.0.0.1", port, "/x"), Err(super::OpenError::NotFound)));

        let port = serve(b"HTTP/1.0 503 Busy\r\n\r\n");
        let err = super::open_stream("127.0.0.1", port, "/x").err().expect("an error").to_string();
        assert!(err.contains("HTTP 503"), "{err}");

        let port = serve(b"not http at all\r\n\r\n");
        let err = super::open_stream("127.0.0.1", port, "/x").err().expect("an error").to_string();
        assert!(err.contains("bad response"), "{err}");
    }

    #[test]
    fn follows_a_redirect() {
        let target = serve(b"HTTP/1.0 200 OK\r\nContent-Type: audio/mpeg\r\n\r\n");
        let location = format!("http://127.0.0.1:{target}/relay");
        let first = serve(format!("HTTP/1.0 302 Found\r\nLocation: {location}\r\n\r\n").as_bytes());
        let c = super::open_stream("127.0.0.1", first, "/start").unwrap();
        assert_eq!(c.content_type, "audio/mpeg");
        assert_eq!(c.url, location);
    }

    #[test]
    fn rejects_a_redirect_without_a_usable_location() {
        let port = serve(b"HTTP/1.0 301 Moved\r\n\r\n");
        let err = super::open_stream("127.0.0.1", port, "/x").err().expect("an error").to_string();
        assert!(err.contains("redirect without location"), "{err}");

        let port = serve(b"HTTP/1.0 302 Found\r\nLocation: https://elsewhere/x\r\n\r\n");
        let err = super::open_stream("127.0.0.1", port, "/x").err().expect("an error").to_string();
        assert!(err.contains("unsupported redirect"), "{err}");
    }

    #[test]
    fn a_refused_connection_is_reported() {
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let err = super::open_stream("127.0.0.1", port, "/x").err().expect("an error");
        assert!(matches!(err, super::OpenError::Refused { now: true, .. }), "{err:?}");
        assert!(err.to_string().contains("connect"), "{err}");
    }
}
