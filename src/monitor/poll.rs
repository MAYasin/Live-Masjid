//! Layer 1: is the masjid live? Polite status checks.
//!
//! * Source: the website's copy of the origin's Icecast status (`www/api/status-json.xsl`, exactly
//!   what livemasjid's own page polls every 60 s), then the relay's own list as a partial fallback
//!   (the relay only lists mounts somebody listens to, so it can say "live" but never "offline").
//! * Pace: salah-aware. Every `poll_secs` (30 s) from 15 min before each adhān until 45 min after the
//!   iqāmah, every 60 s otherwise (livemasjid's own page's pace, so talks outside salah times start at most
//!   about a minute late); ±20 % jitter; exponential
//!   back-off after failures. A 403/429 from the website trips the shared [`crate::site::SiteGuard`].
//! * Also feeds the live badges for the whole directory in the UI.

use super::jitter;
use crate::integrations::salah::SalahTimes;
use crate::net::{Failure, StatusSource};
use crate::state::{App, LiveInfo, Phase, Signal, now_ms};
use crate::sync::RwLockExt;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

pub type LiveMap = HashMap<String, Vec<(String, LiveInfo)>>;

/// Away from salah times (the owner's choice, 2026-12-28: the pace of livemasjid's own page), and
/// while the masjid's salah times are unknown.
pub const SLOW_SECS: u64 = 60;
/// Longest wait after repeated failures.
const MAX_BACKOFF_SECS: u64 = 600;

/// Today's salah times for a mount (`None` when unknown). Real: the cached salah integration.
pub type SalahLookup = Box<dyn Fn(App, String) -> Pin<Box<dyn Future<Output = Option<SalahTimes>> + Send>> + Send + Sync>;

pub async fn run(app: App) {
    let salah: SalahLookup = Box::new(|app, mount| {
        Box::pin(async move {
            let t = crate::integrations::salah::get(&app, &mount).await;
            (t.status == "ok").then_some(t)
        })
    });
    let a = app.clone();
    let sources = move || {
        let mut v = crate::net::status_sources();
        // Leave the relay alone while it refuses us: only the website's list then.
        if a.status.borrow().signals.streams_refused_ms.is_some() {
            v.retain(|s| s.website);
        }
        v
    };
    run_with(app, sources, salah).await;
}

/// Where the poll loop is between rounds.
#[derive(Default)]
struct PollState {
    /// Checks in a row that found no source answering.
    fails: u32,
    was_live: Option<bool>,
}

async fn run_with(app: App, sources: impl Fn() -> Vec<StatusSource>, salah: SalahLookup) {
    let mut st = PollState::default();
    let mut gen_rx = app.mount_gen.subscribe();
    loop {
        poll_once(&app, &sources(), &mut st).await;
        let near = match app.settings().mount {
            Some(m) => salah(app.clone(), m).await.map(|t| {
                let (weekday, minute) = crate::salah_match::local_day_minute(now_ms(), crate::salah_match::utc_offset_s());
                crate::salah_match::near_salah(&t, weekday, minute)
            }),
            None => Some(false),
        };
        let wait = {
            let s = app.status.borrow();
            let waiting_for_live = s.signals.poll_live && s.phase == Phase::Waiting;
            backoff(interval(app.settings().poll_secs, near, waiting_for_live), st.fails)
        };
        app.status.send_modify(|s| s.signals.near_salah = near == Some(true));
        tokio::select! {
            () = tokio::time::sleep(Duration::from_secs(jitter(wait))) => {}
            _ = gen_rx.changed() => { st.was_live = None; }
        }
    }
}

/// Seconds until the next check when all is well. `near`: is a salah close (`None`: times unknown).
/// Listed live but not playing yet (a start attempt raced the mount): keep checking quickly.
pub fn interval(fast: u64, near: Option<bool>, waiting_for_live: bool) -> u64 {
    match near {
        _ if waiting_for_live => fast,
        Some(true) => fast,
        Some(false) | None => SLOW_SECS.max(fast),
    }
}

/// After `fails` checks in a row with no answer, wait exponentially longer (at most 10 min).
pub fn backoff(secs: u64, fails: u32) -> u64 {
    if fails == 0 { secs } else { (secs << fails.min(5)).clamp(secs, MAX_BACKOFF_SECS.max(secs)) }
}

/// One check: the first source that answers wins. Updates the live map and status signals.
async fn poll_once(app: &App, sources: &[StatusSource], st: &mut PollState) {
    let mut failure = None;
    let mut found = None;
    for src in sources {
        if src.website && app.site.blocked_until().is_some() {
            failure = Some(Failure::Blocked);
            continue;
        }
        match fetch(app, &src.url).await {
            Ok(map) => {
                if src.website {
                    app.site.ok();
                }
                found = Some((map, src.complete));
                break;
            }
            Err(e) => {
                let f = Failure::of(&e);
                if src.website && f == Failure::Blocked {
                    let until = app.site.refused();
                    let hours = until.saturating_sub(now_ms()).div_ceil(3_600_000);
                    app.log("warn", format!("livemasjid.com refused the status check ({e}); pausing website requests for {hours} h"));
                }
                // Our own internet being down outranks what any one server said.
                if failure != Some(Failure::Offline) {
                    failure = Some(f);
                }
                tracing::debug!("status check {} failed: {e}", src.url);
            }
        }
    }
    let now = now_ms();
    let Some((map, complete)) = found else {
        st.fails += 1;
        let f = failure.unwrap_or(Failure::Other);
        if st.fails == 1 {
            app.log("warn", format!("Status check failing on every server ({})", describe(f)));
        }
        app.status.send_modify(|s| {
            s.signals.poll_ok = false;
            s.signals.poll_tried_ms = now;
            s.signals.poll_error = Some(f.as_str());
        });
        return;
    };
    if st.fails > 0 {
        app.log("info", "Status check working again");
    }
    st.fails = 0;
    let live = app.settings().mount.as_deref().is_some_and(|m| is_live(&map, m));
    let count = map.len();
    *app.live.write_lock() = map;
    app.status.send_modify(|s| {
        s.signals.poll_ok = true;
        s.signals.poll_complete = complete;
        s.signals.poll_last_ms = now;
        s.signals.poll_tried_ms = now;
        s.signals.poll_error = None;
        s.signals.poll_live = live;
        s.live_count = count;
    });
    // Every time while live (re-triggers if a start attempt raced the mount); offline only on
    // edges, and only from a complete list (missing from the relay's list proves nothing).
    if live {
        let _ = app.signal_tx.send(Signal::PollOnline);
    } else if complete && st.was_live != Some(false) {
        let _ = app.signal_tx.send(Signal::PollOffline);
    }
    if live || complete {
        st.was_live = Some(live);
    }
}

fn describe(f: Failure) -> &'static str {
    match f {
        Failure::Offline => "no internet connection",
        Failure::Refused => "the servers refuse this network's connections",
        Failure::Blocked => "livemasjid.com is refusing requests from this network",
        Failure::Timeout => "no answer in time",
        Failure::Other => "unexpected answer",
    }
}

pub fn is_live(map: &LiveMap, mount: &str) -> bool {
    let base = mount.strip_suffix(".mp3").unwrap_or(mount);
    map.get(base).is_some_and(|v| !v.is_empty())
}

async fn fetch(app: &App, url: &str) -> anyhow::Result<LiveMap> {
    let bytes = app.http.get(url).timeout(Duration::from_secs(8)).send().await?.error_for_status()?.bytes().await?;
    parse(&bytes)
}

pub fn parse(bytes: &[u8]) -> anyhow::Result<LiveMap> {
    let v: serde_json::Value = serde_json::from_slice(bytes)?;
    let stats = v.get("icestats").ok_or_else(|| anyhow::anyhow!("no icestats"))?;
    let sources = match stats.get("source") {
        Some(serde_json::Value::Array(a)) => a.clone(),
        Some(o @ serde_json::Value::Object(_)) => vec![o.clone()],
        _ => vec![],
    };
    let mut map = LiveMap::new();
    for s in sources {
        let str_field = |k: &str| s.get(k).and_then(|x| x.as_str()).map(str::to_owned);
        let Some(listen) = str_field("listenurl") else { continue };
        let name = listen.rsplit('/').next().unwrap_or("").to_string();
        // Listed but no source connected → not live.
        let Some(stream_start) = str_field("stream_start") else { continue };
        if name.is_empty() {
            continue;
        }
        let base = name.strip_suffix(".mp3").unwrap_or(&name).to_string();
        let info = LiveInfo {
            server_type: str_field("server_type").unwrap_or_default(),
            stream_start: Some(stream_start),
            listeners: s.get("listeners").and_then(serde_json::Value::as_u64),
            title: str_field("title"),
        };
        map.entry(base).or_default().push((name, info));
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use crate::sync::RwLockExt;
    #[test]
    fn parses_status() {
        let j = br#"{"icestats":{"source":[
          {"listenurl":"http://livemasjid.com:8000/makkah","server_type":"audio/ogg","stream_start":"06/Nov/2026:19:47:13 +0200"},
          {"listenurl":"http://livemasjid.com:8000/makkah.mp3","server_type":"audio/mpeg","stream_start":"x"},
          {"listenurl":"http://livemasjid.com:8000/idle","server_type":"audio/mpeg"}]}}"#;
        let m = super::parse(j).unwrap();
        assert_eq!(m["makkah"].len(), 2);
        assert!(!m.contains_key("idle"));
        assert!(super::is_live(&m, "makkah"));
        assert!(super::is_live(&m, "makkah.mp3"));
        let single = br#"{"icestats":{"source":{"listenurl":"http://h/a","stream_start":"x"}}}"#;
        assert!(super::is_live(&super::parse(single).unwrap(), "a"));
    }

    #[test]
    fn ignores_mounts_without_a_stream() {
        let j = br#"{"icestats":{"source":[
          {"listenurl":"http://h/offline","server_type":"audio/mpeg"},
          {"listenurl":"http://h/","stream_start":"x"},
          {"server_type":"audio/mpeg","stream_start":"x"}]}}"#;
        let m = super::parse(j).unwrap();
        assert!(m.is_empty(), "no source with both a mount name and stream_start");
        assert!(!super::is_live(&m, "offline"));
        assert!(!super::is_live(&m, "missing"));
    }

    #[test]
    fn rejects_bad_status_json() {
        assert!(super::parse(b"not json").is_err());
        assert!(super::parse(br#"{"other":{}}"#).is_err(), "no icestats");
        assert!(super::parse(br#"{"icestats":{}}"#).unwrap().is_empty(), "no sources at all");
        assert!(super::parse(br#"{"icestats":{"source":[]}}"#).unwrap().is_empty());
    }

    #[test]
    fn mp3_suffix_shares_the_base_mount() {
        let j = br#"{"icestats":{"source":[
          {"listenurl":"http://h/m.mp3","stream_start":"x"},
          {"listenurl":"http://h/m","stream_start":"y"}]}}"#;
        let m = super::parse(j).unwrap();
        assert_eq!(m["m"].len(), 2);
        assert!(super::is_live(&m, "m.mp3") && super::is_live(&m, "m"));
    }

    /// One-shot HTTP server: replies with `status` and `body`.
    async fn serve(status: &'static str, body: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 2048];
            let _ = sock.read(&mut req).await;
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(response.as_bytes()).await;
        });
        format!("http://{addr}/status-json.xsl")
    }

    #[tokio::test]
    async fn fetches_and_parses_a_status_response() {
        let dir = std::env::temp_dir().join(format!("lm-poll-{}", crate::config::random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let app = crate::state::test_app(&dir);
        let url = serve("200 OK", r#"{"icestats":{"source":{"listenurl":"http://h/makkah","stream_start":"x"}}}"#).await;
        let map = super::fetch(&app, &url).await.unwrap();
        assert!(super::is_live(&map, "makkah"));

        let bad = serve("503 Service Unavailable", "").await;
        assert!(super::fetch(&app, &bad).await.is_err());

        let _ = std::fs::remove_dir_all(dir);
    }

    fn src(url: String, website: bool, complete: bool) -> crate::net::StatusSource {
        crate::net::StatusSource { url, website, complete }
    }

    #[tokio::test]
    async fn each_check_updates_the_live_map_and_signals() {
        use super::{PollState, poll_once};
        let dir = std::env::temp_dir().join(format!("lm-poll1-{}", crate::config::random_hex(6)));
        let app = crate::state::test_app(&dir);
        app.update_settings(|s| s.mount = Some("makkah".into())).unwrap();
        let (base, hits) = crate::integrations::test_http::serve(|path| match path {
            "/live" => (200, r#"{"icestats":{"source":{"listenurl":"http://h/makkah","stream_start":"x"}}}"#.into()),
            "/idle" => (200, r#"{"icestats":{}}"#.into()),
            "/slow" => (429, String::new()),
            _ => (500, String::new()),
        })
        .await;

        let mut st = PollState::default();
        poll_once(&app, &[src(format!("{base}/live"), true, true)], &mut st).await;
        assert_eq!(st.was_live, Some(true));
        {
            let s = app.status.borrow();
            assert!(s.signals.poll_ok && s.signals.poll_live && s.signals.poll_complete);
            assert_eq!(s.live_count, 1);
            assert_eq!(s.signals.poll_error, None);
        }
        assert!(super::is_live(&app.live.read_lock(), "makkah"));

        poll_once(&app, &[src(format!("{base}/idle"), true, true)], &mut st).await;
        assert_eq!(st.was_live, Some(false));
        assert!(!app.status.borrow().signals.poll_live);

        // The first source fails, the second answers in the same check.
        let n = hits.load(std::sync::atomic::Ordering::SeqCst);
        poll_once(&app, &[src(format!("{base}/down"), true, true), src(format!("{base}/live"), false, false)], &mut st).await;
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), n + 2);
        assert!(app.status.borrow().signals.poll_live && !app.status.borrow().signals.poll_complete);
        assert_eq!(st.fails, 0);

        // A partial list without the mount proves nothing: no offline edge, state kept.
        st.was_live = Some(true);
        poll_once(&app, &[src(format!("{base}/idle"), false, false)], &mut st).await;
        assert_eq!(st.was_live, Some(true), "the relay can't say offline");

        // Nothing answers: a failure, counted for the back-off.
        poll_once(&app, &[src(format!("{base}/down"), true, true)], &mut st).await;
        assert_eq!(st.fails, 1);
        {
            let s = app.status.borrow();
            assert!(!s.signals.poll_ok && s.signals.poll_tried_ms > 0);
            assert_eq!(s.signals.poll_error, Some("error"));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_refusal_from_the_website_pauses_it_and_uses_the_relay() {
        use super::{PollState, poll_once};
        let dir = std::env::temp_dir().join(format!("lm-poll3-{}", crate::config::random_hex(6)));
        let app = crate::state::test_app(&dir);
        let (base, hits) = crate::integrations::test_http::serve(|path| match path {
            "/www" => (403, String::new()),
            _ => (200, r#"{"icestats":{}}"#.into()),
        })
        .await;
        let sources = [src(format!("{base}/www"), true, true), src(format!("{base}/relay"), false, false)];
        let mut st = PollState::default();
        poll_once(&app, &sources, &mut st).await;
        assert!(app.site.blocked_until().is_some(), "403 trips the website guard");
        assert!(app.status.borrow().signals.poll_ok, "the relay answered");
        let n = hits.load(std::sync::atomic::Ordering::SeqCst);
        poll_once(&app, &sources, &mut st).await;
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), n + 1, "the website is left alone");

        // Only the website, and it is paused: reported as blocked.
        poll_once(&app, &sources[..1], &mut st).await;
        assert_eq!(app.status.borrow().signals.poll_error, Some("blocked"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn checks_quickly_only_around_salah_times() {
        use super::{SLOW_SECS, backoff, interval};
        assert_eq!(interval(30, Some(true), false), 30);
        assert_eq!(interval(30, Some(false), false), SLOW_SECS);
        assert_eq!(SLOW_SECS, 60, "a talk outside salah times starts at most ~1 min late");
        assert_eq!(interval(30, None, false), SLOW_SECS, "times unknown");
        assert_eq!(interval(30, Some(false), true), 30, "listed live but not playing yet");
        assert_eq!(interval(120, None, false), 120, "never faster than the slow paces");
        assert_eq!(backoff(30, 0), 30);
        assert_eq!(backoff(30, 1), 60);
        assert_eq!(backoff(30, 3), 240);
        assert_eq!(backoff(180, 2), 600, "at most 10 min");
        assert_eq!(backoff(30, 40), 600);
    }

    #[tokio::test]
    async fn the_loop_polls_until_stopped_and_restarts_on_a_new_mount() {
        let dir = std::env::temp_dir().join(format!("lm-poll2-{}", crate::config::random_hex(6)));
        let app = crate::state::test_app(&dir);
        app.update_settings(|s| s.mount = Some("makkah".into())).unwrap();
        let (base, hits) = crate::integrations::test_http::serve(|_| (200, r#"{"icestats":{}}"#.into())).await;
        let url = format!("{base}/status-json.xsl");
        let salah: super::SalahLookup = Box::new(|_, _| Box::pin(async { None }));
        let task = tokio::spawn(super::run_with(app.clone(), move || vec![src(url.clone(), false, true)], salah));
        for _ in 0..50 {
            if hits.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!app.status.borrow().signals.near_salah, "times unknown");
        app.mount_gen.send_modify(|g| *g += 1);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(hits.load(std::sync::atomic::Ordering::SeqCst) >= 2, "a new mount polls at once");
        task.abort();
        let _ = std::fs::remove_dir_all(dir);
    }
}
