//! Salah times and recordings. All third-party fetching happens on the Pi, cached
//! (see `crate::integrations`), so browsing the UI never adds load to those sites.

use crate::integrations::{recordings, salah, valid_mount};
use crate::state::{App, PlayerCmd};
use crate::sync::{LockExt, RwLockExt};
use crate::web::{ApiError, ApiResult, ok};
use axum::Json;
use axum::extract::{Query, State};
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;

#[derive(Deserialize)]
pub struct MountQuery {
    mount: Option<String>,
}

/// The requested mount, or the selected one.
fn mount_or_selected(app: &App, q: MountQuery) -> Result<String, ApiError> {
    let m = q.mount.or_else(|| app.settings().mount).ok_or_else(|| ApiError::bad("no masjid selected"))?;
    if !valid_mount(&m) {
        return Err(ApiError::bad("invalid masjid"));
    }
    Ok(m)
}

pub async fn salah_times(State(app): State<App>, Query(q): Query<MountQuery>) -> ApiResult<Json<salah::SalahTimes>> {
    let mount = mount_or_selected(&app, q)?;
    Ok(Json(salah::get(&app, &mount).await))
}

#[derive(Deserialize)]
pub struct BoardChoice {
    mount: String,
    /// A masjidboardlive link or id; "auto" to match automatically; "none" for masjidscreen only.
    board: String,
}

/// Choose where a masjid's salah times come from. A board is checked before it is saved.
pub async fn salah_board(State(app): State<App>, Json(c): Json<BoardChoice>) -> ApiResult<Json<salah::SalahTimes>> {
    use crate::integrations::masjidboard::{self, Lookup};
    if !valid_mount(&c.mount) {
        return Err(ApiError::bad("invalid masjid"));
    }
    let key = c.mount.strip_suffix(".mp3").unwrap_or(&c.mount).to_ascii_lowercase();
    let choice = match c.board.trim() {
        "" | "auto" => None,
        "none" => Some("none".to_string()),
        input => {
            let id = masjidboard::parse_board_ref(input).ok_or_else(|| ApiError::bad("That doesn't look like a masjidboardlive link"))?;
            match masjidboard::lookup(&app, &id).await {
                // Save the board's canonical id (the link may use an alias).
                Lookup::Found(t) => Some(t.board.map(|b| b.id).filter(|b| !b.is_empty()).unwrap_or(id)),
                Lookup::NotFound => return Err(ApiError::bad("No masjidboardlive board has that link")),
                Lookup::Blocked | Lookup::Failed => return Err(ApiError::bad("Couldn't reach masjidboardlive.com; try again later")),
            }
        }
    };
    app.update_settings(|s| match choice {
        Some(v) => {
            s.salah_boards.insert(key.clone(), v);
        }
        None => {
            s.salah_boards.remove(&key);
        }
    })?;
    Ok(Json(salah::get(&app, &c.mount).await))
}

/// How far a recording's time may be from a broadcast's start to share its salah label.
const SALAH_WINDOW_MS: u64 = 15 * 60_000;

/// The salah of the broadcast a recording captured (from the play history), if it was heard here.
fn recording_salah(app: &App, mount: &str, rec: &recordings::Recording) -> Option<String> {
    let parts = recordings::published_parts(rec.published.as_deref()?)?;
    let at = recordings::local_to_ms(parts, crate::salah_match::utc_offset_s())?;
    app.history.locked().salah_near(mount, at, SALAH_WINDOW_MS)
}

/// The list, each item with the salah it belongs to when the history knows it.
pub async fn recording_list(State(app): State<App>, Query(q): Query<MountQuery>) -> ApiResult<Json<serde_json::Value>> {
    let mount = mount_or_selected(&app, q)?;
    let list = recordings::list(&app, &mount).await;
    let salah: Vec<Option<String>> = list.items.iter().map(|r| recording_salah(&app, &mount, r)).collect();
    let mut v = serde_json::to_value(&list).map_err(ApiError::bad)?;
    if let Some(items) = v.get_mut("items").and_then(|i| i.as_array_mut()) {
        for (item, label) in items.iter_mut().zip(salah) {
            if let (Some(obj), Some(label)) = (item.as_object_mut(), label) {
                obj.insert("salah".into(), json!(label));
            }
        }
    }
    Ok(Json(v))
}

/// Downloads running at once (each streams through the Pi's Wi-Fi).
static DOWNLOADS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
const MAX_DOWNLOADS: usize = 2;

/// Counts a running download; the count drops when the response body is finished or dropped.
struct DownloadSlot;
impl DownloadSlot {
    fn take() -> Option<Self> {
        use std::sync::atomic::Ordering;
        let n = DOWNLOADS.fetch_add(1, Ordering::SeqCst);
        if n >= MAX_DOWNLOADS {
            DOWNLOADS.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Self)
    }
}
impl Drop for DownloadSlot {
    fn drop(&mut self) {
        DOWNLOADS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// `Content-Disposition` for `name`: a plain ASCII fallback plus the UTF-8 name (RFC 6266).
fn attachment(name: &str) -> String {
    let ascii: String = name.chars().map(|c| if c.is_ascii() && c != '"' && !c.is_ascii_control() { c } else { '_' }).collect();
    let mut encoded = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            encoded.push(char::from(b));
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

/// Download a listed recording through the Pi, saved under a readable name
/// ("Lakewood Estate Masjid - Zuhr - Sat 5 Dec 2026 12.29.mp3"). Only listed ids, never a URL.
pub async fn recording_download(State(app): State<App>, Query(r): Query<RecordingRef>) -> Result<axum::response::Response, ApiError> {
    if !valid_mount(&r.mount) {
        return Err(ApiError::bad("invalid masjid"));
    }
    let rec = recordings::find(&app, &r.mount, &r.id).await.ok_or_else(|| ApiError::bad("recording not found; refresh the list"))?;
    let masjid = app.catalog.read_lock().iter().find(|s| s.mount == r.mount).map(|s| s.name.clone()).unwrap_or_default();
    let name = recordings::file_name(&masjid, &rec, recording_salah(&app, &r.mount, &rec).as_deref());
    let mut cmd = tokio::process::Command::new("curl");
    // Gentle on the Pi's shared Wi-Fi/Bluetooth chip, like the Quran downloads.
    cmd.args(["-sSfL", "--max-time", "3600", "--limit-rate", "1M", "-A", crate::integrations::USER_AGENT, &rec.url]);
    stream_download(cmd, &name).await
}

/// Run `cmd` (which writes the file to stdout) and stream its output as an attachment named `name`.
async fn stream_download(mut cmd: tokio::process::Command, name: &str) -> Result<axum::response::Response, ApiError> {
    use axum::http::header;
    use axum::response::IntoResponse;
    use tokio::io::AsyncReadExt;
    let slot = DownloadSlot::take().ok_or_else(|| ApiError::bad("Two downloads are already running; try again when one finishes"))?;
    let unavailable = || ApiError::bad("Couldn't fetch this recording from livemasjid.com");
    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| unavailable())?;
    let mut out = child.stdout.take().ok_or_else(unavailable)?;
    // Wait for the first bytes so a failed fetch is an error, not an empty file.
    let mut first = vec![0u8; 64 * 1024];
    let n =
        tokio::time::timeout(Duration::from_secs(30), out.read(&mut first)).await.map_err(|_| unavailable())?.map_err(|_| unavailable())?;
    if n == 0 {
        return Err(unavailable());
    }
    first.truncate(n);
    let stream = futures_util::stream::unfold((child, out, Some(first), slot), |(child, mut out, first, slot)| async move {
        if let Some(b) = first {
            return Some((Ok::<_, std::io::Error>(bytes::Bytes::from(b)), (child, out, None, slot)));
        }
        let mut buf = vec![0u8; 64 * 1024];
        match out.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok(bytes::Bytes::from(buf)), (child, out, None, slot)))
            }
            Err(e) => Some((Err(e), (child, out, None, slot))),
        }
    });
    Ok((
        [
            (header::CONTENT_TYPE, "audio/mpeg".to_string()),
            (header::CONTENT_DISPOSITION, attachment(name)),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        axum::body::Body::from_stream(stream),
    )
        .into_response())
}

#[derive(Deserialize)]
pub struct PlayReq {
    mount: String,
    id: String,
}

pub async fn play(State(app): State<App>, Json(r): Json<PlayReq>) -> ApiResult {
    if !valid_mount(&r.mount) {
        return Err(ApiError::bad("invalid masjid"));
    }
    // Only recordings we listed ourselves can be played (no arbitrary URLs).
    let rec = recordings::find(&app, &r.mount, &r.id).await.ok_or_else(|| ApiError::bad("recording not found; refresh the list"))?;
    let _ = app.player_tx.send(PlayerCmd::PlayRecording { mount: r.mount, title: rec.title, url: rec.url, duration_s: rec.duration_s });
    ok()
}

#[derive(Deserialize)]
pub struct PauseReq {
    pause: bool,
}

pub async fn pause(State(app): State<App>, Json(r): Json<PauseReq>) -> ApiResult {
    let _ = app.player_tx.send(PlayerCmd::PauseRecording(r.pause));
    ok()
}

pub async fn stop(State(app): State<App>) -> ApiResult {
    let _ = app.player_tx.send(PlayerCmd::StopRecording);
    Ok(Json(json!({ "ok": true })))
}

// ------------------------------------------------------------------ listening in the browser

fn browser_listening_enabled(app: &App) -> Result<(), ApiError> {
    if app.settings().browser_listening { Ok(()) } else { Err(ApiError::bad("Listening in the browser is turned off (Settings)")) }
}

/// Stream URLs for the visitor's own device. MP3 first (plays everywhere, incl. iOS Safari),
/// relay before origin (keeps load off the origin). The Pi's own output is untouched.
pub async fn listen(State(app): State<App>, Query(q): Query<MountQuery>) -> ApiResult {
    browser_listening_enabled(&app)?;
    let mount = mount_or_selected(&app, q)?;
    let base = mount.strip_suffix(".mp3").unwrap_or(&mount).to_string();
    let live = crate::monitor::is_live(&app.live.read_lock(), &base);
    // First: the Pi's own output, in sync with the speaker (and plays recordings too).
    // Fallback: livemasjid's streams directly (not in sync).
    let mut sources = vec![json!({ "url": "/api/listen/live.wav", "type": "audio/wav", "synced": true })];
    for (path, kind) in [(format!("{base}.mp3"), "audio/mpeg"), (base.clone(), "audio/ogg")] {
        for (host, port) in crate::net::STREAM_HOSTS.iter().rev() {
            sources.push(json!({ "url": format!("http://{host}:{port}/{path}"), "type": kind }));
        }
    }
    let playing = matches!(
        app.status.borrow().phase,
        crate::state::Phase::Playing | crate::state::Phase::Reconnecting | crate::state::Phase::Recording
    );
    Ok(Json(json!({ "mount": base, "live": live || playing, "sources": sources })))
}

#[derive(Deserialize)]
pub struct RecordingRef {
    mount: String,
    id: String,
}

/// The file URL of a listed recording, for playing it on the visitor's device.
pub async fn recording_url(State(app): State<App>, Query(r): Query<RecordingRef>) -> ApiResult {
    browser_listening_enabled(&app)?;
    if !valid_mount(&r.mount) {
        return Err(ApiError::bad("invalid masjid"));
    }
    let rec = recordings::find(&app, &r.mount, &r.id).await.ok_or_else(|| ApiError::bad("recording not found; refresh the list"))?;
    Ok(Json(json!({ "url": rec.url, "title": rec.title })))
}

/// Most simultaneous browser listeners (each costs ~48 KB/s of the Pi's Wi-Fi).
const MAX_MIRROR_LISTENERS: usize = 6;

/// WAV header for an endless mono 16-bit stream (sizes set to the maximum).
fn wav_header(rate: u32) -> Vec<u8> {
    let mut h = Vec::with_capacity(44);
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&u32::MAX.to_le_bytes());
    h.extend_from_slice(b"WAVEfmt ");
    h.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    h.extend_from_slice(&1u16.to_le_bytes()); // PCM
    h.extend_from_slice(&1u16.to_le_bytes()); // mono
    h.extend_from_slice(&rate.to_le_bytes());
    h.extend_from_slice(&(rate * 2).to_le_bytes()); // byte rate
    h.extend_from_slice(&2u16.to_le_bytes()); // block align
    h.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    h.extend_from_slice(b"data");
    h.extend_from_slice(&(u32::MAX - 36).to_le_bytes());
    h
}

/// Exactly what the Pi's speaker is playing, as an endless WAV stream, paced by the Pi's
/// audio device — so the visitor hears the same audio at (nearly) the same moment.
pub async fn listen_live(State(app): State<App>) -> Result<axum::response::Response, ApiError> {
    use axum::http::header;
    use axum::response::IntoResponse;
    use tokio::sync::broadcast::error::RecvError;
    browser_listening_enabled(&app)?;
    if app.sink.mirror.receiver_count() >= MAX_MIRROR_LISTENERS {
        return Err(ApiError::bad("Too many devices are listening right now"));
    }
    let rx = app.sink.mirror.subscribe();
    let header = bytes::Bytes::from(wav_header(crate::sink::MIRROR_RATE));
    let stream = futures_util::stream::unfold((rx, Some(header)), |(mut rx, header)| async move {
        if let Some(h) = header {
            return Some((Ok::<_, std::convert::Infallible>(h), (rx, None)));
        }
        loop {
            match rx.recv().await {
                Ok(chunk) => return Some((Ok(bytes::Bytes::copy_from_slice(&chunk)), (rx, None))),
                // A slow listener fell behind: skip ahead rather than drift.
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return None,
            }
        }
    });
    Ok((
        [
            (header::CONTENT_TYPE, "audio/wav"),
            (header::CACHE_CONTROL, "no-store"),
            (header::HeaderName::from_static("x-accel-buffering"), "no"),
        ],
        axum::body::Body::from_stream(stream),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::test_app;

    fn app() -> App {
        let dir = std::env::temp_dir().join(format!("livemasjid-extras-api-{}", crate::config::random_hex(6)));
        test_app(&dir)
    }

    #[test]
    fn wav_header_is_well_formed() {
        let h = super::wav_header(24_000);
        assert_eq!(h.len(), 44);
        assert_eq!(&h[0..4], b"RIFF");
        assert_eq!(&h[8..16], b"WAVEfmt ");
        assert_eq!(u32::from_le_bytes(h[24..28].try_into().unwrap()), 24_000);
        assert_eq!(&h[36..40], b"data");
    }

    #[test]
    fn mount_selection_rules() {
        let app = app();
        assert!(super::mount_or_selected(&app, MountQuery { mount: None }).is_err(), "none selected");
        assert_eq!(super::mount_or_selected(&app, MountQuery { mount: Some("m".into()) }).ok(), Some("m".into()));
        assert!(super::mount_or_selected(&app, MountQuery { mount: Some("a/b".into()) }).is_err());
        app.update_settings(|s| s.mount = Some("selected".into())).unwrap();
        assert_eq!(super::mount_or_selected(&app, MountQuery { mount: None }).ok(), Some("selected".into()));
    }

    #[tokio::test]
    async fn browser_listening_switch_and_simple_commands() {
        let app = app();
        assert!(super::browser_listening_enabled(&app).is_ok());
        assert!(super::pause(State(app.clone()), Json(PauseReq { pause: true })).await.is_ok());
        assert!(super::stop(State(app.clone())).await.is_ok());
        app.update_settings(|s| s.browser_listening = false).unwrap();
        assert!(super::browser_listening_enabled(&app).is_err());
        let url = super::recording_url(State(app.clone()), Query(RecordingRef { mount: "m".into(), id: "x".into() })).await;
        assert!(url.is_err(), "listening is off");
    }

    #[tokio::test]
    async fn listen_lists_synced_then_direct_sources() {
        let app = app();
        app.update_settings(|s| s.mount = Some("m".into())).unwrap();
        let Json(v) = super::listen(State(app.clone()), Query(MountQuery { mount: None })).await.ok().expect("listen");
        assert_eq!(v["mount"], "m");
        assert_eq!(v["live"], false);
        let sources = v["sources"].as_array().expect("sources");
        assert_eq!(sources[0]["url"], "/api/listen/live.wav");
        assert_eq!(sources[0]["synced"], true);
        assert!(sources.iter().any(|s| s["type"] == "audio/mpeg"));
        assert!(sources.iter().any(|s| s["type"] == "audio/ogg"));
        app.set_phase(crate::state::Phase::Playing);
        let Json(v) = super::listen(State(app.clone()), Query(MountQuery { mount: Some("m".into()) })).await.ok().expect("listen");
        assert_eq!(v["live"], true, "a playing phase counts as live");
    }

    // ------------------------------------------------------------- cached third-party data
    // Everything below is served from pre-filled caches: nothing reaches the internet.

    use crate::integrations::masjidboard::Lookup;
    use crate::integrations::recordings::{Recording, RecordingList};
    use std::time::Duration;

    const HOUR: Duration = Duration::from_secs(3600);

    fn cache_recordings(app: &App, mount: &str) {
        let rec = Recording {
            id: "r1".into(),
            title: "Esha".into(),
            url: "https://cdn.livemasjid.com/m/esha.mp3".into(),
            published: None,
            size_bytes: None,
            duration_s: Some(600),
        };
        let list = RecordingList { status: "ok".into(), mount: mount.into(), items: vec![rec], ..Default::default() };
        app.integrations.recordings.put(mount, list, HOUR);
    }

    /// masjidscreen "not listed" for `mount`, and no automatic board.
    fn cache_masjidscreen(app: &App, mount: &str) {
        let t = salah::SalahTimes { status: "not_listed".into(), provider: "masjidscreen".into(), ..Default::default() };
        app.integrations.salah.put(mount, t, HOUR);
        app.integrations.boards.put(mount, Lookup::NotFound, HOUR);
    }

    fn board(id: &str) -> Lookup {
        let b = salah::Board { id: id.into(), name: "Board".into(), city: None, url: String::new(), stream: None };
        let t = salah::SalahTimes {
            status: "ok".into(),
            provider: "masjidboardlive".into(),
            date: Some(salah::today()),
            board: Some(b),
            ..Default::default()
        };
        Lookup::Found(Box::new(t))
    }

    #[tokio::test]
    async fn salah_times_for_the_selected_masjid() {
        let app = app();
        assert!(super::salah_times(State(app.clone()), Query(MountQuery { mount: None })).await.is_err(), "none selected");
        app.update_settings(|s| s.mount = Some("m".into())).unwrap();
        cache_masjidscreen(&app, "m");
        let Json(t) = super::salah_times(State(app.clone()), Query(MountQuery { mount: None })).await.ok().expect("times");
        assert_eq!(t.status, "not_listed");
        assert!(!t.manual);
    }

    #[tokio::test]
    async fn salah_board_choices() {
        let app = app();
        cache_masjidscreen(&app, "m");
        let it = &app.integrations;
        it.boards.put("alias", board("canonical"), HOUR);
        it.boards.put("canonical", board("canonical"), HOUR);
        it.boards.put("gone", Lookup::NotFound, HOUR);
        it.boards.put("down", Lookup::Failed, HOUR);
        it.boards.put("refused", Lookup::Blocked, HOUR);
        let choose = |mount: &str, board: &str| {
            super::salah_board(State(app.clone()), Json(BoardChoice { mount: mount.into(), board: board.into() }))
        };

        assert!(choose("a/b", "auto").await.is_err(), "invalid masjid");
        assert!(choose("m", "not a link!").await.is_err());
        for missing in ["gone", "down", "refused"] {
            assert!(choose("m", missing).await.is_err(), "{missing}");
        }
        assert!(app.settings().salah_boards.is_empty(), "nothing saved after a failure");

        // A link to an alias saves the board's canonical id.
        let Json(t) = choose("M.mp3", "https://masjidboardlive.com/boards/?id=alias").await.ok().expect("board");
        assert_eq!(app.settings().salah_boards.get("m").map(String::as_str), Some("canonical"));
        assert_eq!(t.provider, "masjidboardlive");
        assert!(t.manual);

        let Json(t) = choose("m", "none").await.ok().expect("masjidscreen only");
        assert_eq!(app.settings().salah_boards.get("m").map(String::as_str), Some("none"));
        assert_eq!(t.provider, "masjidscreen");
        assert!(t.manual);

        let Json(t) = choose("m", " auto ").await.ok().expect("automatic");
        assert!(app.settings().salah_boards.is_empty());
        assert!(!t.manual);
    }

    #[tokio::test]
    async fn recordings_play_only_listed_items() {
        let app = app();
        cache_recordings(&app, "m");
        let Json(list) = super::recording_list(State(app.clone()), Query(MountQuery { mount: Some("m".into()) })).await.ok().expect("list");
        assert_eq!(list["items"].as_array().map(Vec::len), Some(1));
        assert!(list["items"][0].get("salah").is_none(), "no date, so no salah");

        let play = |mount: &str, id: &str| super::play(State(app.clone()), Json(PlayReq { mount: mount.into(), id: id.into() }));
        assert!(play("a/b", "r1").await.is_err());
        assert!(play("m", "unknown").await.is_err(), "only listed recordings");
        assert!(play("m", "r1").await.is_ok());

        let url =
            |mount: &str, id: &str| super::recording_url(State(app.clone()), Query(RecordingRef { mount: mount.into(), id: id.into() }));
        assert!(url("a/b", "r1").await.is_err());
        assert!(url("m", "unknown").await.is_err());
        let Json(v) = url("m", "r1").await.ok().expect("url");
        assert_eq!(v["url"], "https://cdn.livemasjid.com/m/esha.mp3");
        assert_eq!(v["title"], "Esha");
    }

    #[tokio::test]
    async fn a_recording_gets_the_salah_of_the_broadcast_it_captured() {
        let app = app();
        let id = app.history.locked().begin("m", "M", "opus", "poll");
        app.history.locked().set_salah(id, Some("Asr".into()));
        let start = app.history.locked().recent(1, None)[0].start_ms;
        // The feed's date in local time, a few minutes before the session started.
        let local = i64::try_from(start / 1000).unwrap() + crate::salah_match::utc_offset_s() - 120;
        let (h, mi) = (local.rem_euclid(86_400) / 3600, local.rem_euclid(3600) / 60);
        let date = crate::history::local_date(start - 120_000, crate::salah_match::utc_offset_s());
        let (y, mo, d) = (&date[0..4], &date[5..7], &date[8..10]);
        const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
        let published = format!("Day, {d} {} {y} {h:02}:{mi:02}:00 SAST", MONTHS[mo.parse::<usize>().unwrap() - 1]);
        let rec = Recording {
            id: "r2".into(),
            title: "T".into(),
            url: "https://cdn.x/a.mp3".into(),
            published: Some(published),
            size_bytes: None,
            duration_s: None,
        };
        app.integrations.recordings.put(
            "m",
            RecordingList { status: "ok".into(), mount: "m".into(), items: vec![rec], ..Default::default() },
            HOUR,
        );
        let Json(list) = super::recording_list(State(app.clone()), Query(MountQuery { mount: Some("m".into()) })).await.ok().expect("list");
        assert_eq!(list["items"][0]["salah"], "Asr");
    }

    #[test]
    fn attachment_names_survive_any_browser() {
        assert_eq!(super::attachment("A - B.mp3"), "attachment; filename=\"A - B.mp3\"; filename*=UTF-8''A%20-%20B.mp3");
        assert_eq!(super::attachment("Jumu'ah ā.mp3"), "attachment; filename=\"Jumu'ah _.mp3\"; filename*=UTF-8''Jumu%27ah%20%C4%81.mp3");
    }

    #[tokio::test]
    async fn downloads_stream_through_the_pi_with_a_name() {
        use axum::body::to_bytes;
        let app = app();
        cache_recordings(&app, "m");
        let get = |mount: &str, id: &str| {
            super::recording_download(State(app.clone()), Query(RecordingRef { mount: mount.into(), id: id.into() }))
        };
        assert!(get("a/b", "r1").await.is_err(), "bad mount");
        assert!(get("m", "unknown").await.is_err(), "only listed recordings");

        // The streaming part, with a local command instead of curl (nothing leaves the host).
        let sh = |script: &str| {
            let mut c = tokio::process::Command::new("sh");
            c.args(["-c", script]);
            c
        };
        let res = super::stream_download(sh("printf 'ID3data'; printf 'more'"), "M - Esha.mp3").await.ok().expect("streams");
        assert_eq!(res.headers()["content-type"], "audio/mpeg");
        assert!(res.headers()["content-disposition"].to_str().unwrap().contains("filename=\"M - Esha.mp3\""));
        let body = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        assert!(body.starts_with(b"ID3data"));
        assert!(super::stream_download(sh("exit 22"), "x.mp3").await.is_err(), "a failed fetch is an error, not an empty file");
        assert!(super::stream_download(tokio::process::Command::new("/no/such/program"), "x.mp3").await.is_err());

        // At most two at once; a slot frees when its response is dropped.
        let a = super::stream_download(sh("printf a; sleep 5"), "a.mp3").await.ok().expect("first");
        let b = super::stream_download(sh("printf b; sleep 5"), "b.mp3").await.ok().expect("second");
        assert!(super::stream_download(sh("printf c"), "c.mp3").await.is_err(), "third refused");
        drop(a);
        let c = super::stream_download(sh("printf c"), "c.mp3").await;
        assert!(c.is_ok(), "a slot came free");
        drop((b, c));
    }

    #[tokio::test]
    async fn play_sends_the_recording_to_the_player() {
        let dir = std::env::temp_dir().join(format!("livemasjid-extras-api-{}", crate::config::random_hex(6)));
        let mut app = test_app(&dir);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        std::sync::Arc::get_mut(&mut app).expect("sole owner").player_tx = tx;
        cache_recordings(&app, "m");
        assert!(super::play(State(app.clone()), Json(PlayReq { mount: "m".into(), id: "r1".into() })).await.is_ok());
        match rx.try_recv() {
            Ok(PlayerCmd::PlayRecording { mount, title, url, duration_s }) => {
                assert_eq!((mount.as_str(), title.as_str(), duration_s), ("m", "Esha", Some(600)));
                assert!(url.ends_with("esha.mp3"));
            }
            other => panic!("unexpected {other:?}"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn live_wav_streams_the_mirror() {
        use futures_util::StreamExt;
        let app = app();
        let resp = super::listen_live(State(app.clone())).await.ok().expect("stream");
        assert_eq!(resp.headers()[axum::http::header::CONTENT_TYPE], "audio/wav");
        assert_eq!(resp.headers()[axum::http::header::CACHE_CONTROL], "no-store");
        let mut body = resp.into_body().into_data_stream();
        let header = body.next().await.expect("header").expect("bytes");
        assert_eq!(&header[..4], b"RIFF");

        let _ = app.sink.mirror.send(std::sync::Arc::from(vec![1u8, 2, 3, 4]));
        let chunk = body.next().await.expect("chunk").expect("bytes");
        assert_eq!(&chunk[..], &[1, 2, 3, 4]);

        // A listener that falls behind skips ahead to what is current.
        for i in 0..100u8 {
            let _ = app.sink.mirror.send(std::sync::Arc::from(vec![i]));
        }
        let chunk = body.next().await.expect("chunk").expect("bytes");
        assert!(chunk[0] >= 36, "skipped ahead to the newest chunks, got {}", chunk[0]);
    }

    #[tokio::test]
    async fn live_wav_has_a_listener_limit_and_a_switch() {
        let app = app();
        let held: Vec<_> = (0..MAX_MIRROR_LISTENERS).map(|_| app.sink.mirror.subscribe()).collect();
        let Err(e) = super::listen_live(State(app.clone())).await else { panic!("over the limit") };
        assert!(e.1.contains("Too many"));
        drop(held);
        app.update_settings(|s| s.browser_listening = false).unwrap();
        assert!(super::listen_live(State(app.clone())).await.is_err(), "listening is off");
    }
}
