//! Shared application state. Everything the UI shows lives in one `Status` value
//! published through a `watch` channel, so the UI gets push updates for free.

use crate::catalog::Station;
use crate::config::{Paths, Settings};
use crate::history::History;
use crate::sync::{LockExt, RwLockExt};
use serde::Serialize;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::{mpsc, watch};

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// No masjid selected.
    Idle,
    /// Watching for the selected masjid to go live.
    Waiting,
    /// Live signal received, opening the stream.
    Connecting,
    Playing,
    /// Stream dropped mid-session; reconnecting.
    Reconnecting,
    /// User pressed stop; resumes automatically next time the masjid goes live.
    Stopped,
    /// Playing a past recording (live resumes automatically afterwards).
    Recording,
}

/// The recording currently playing on the speaker.
#[derive(Clone, Debug, Serialize)]
pub struct RecordingStatus {
    pub mount: String,
    pub title: String,
    pub position_s: u64,
    pub duration_s: Option<u64>,
    pub paused: bool,
    /// "recording" (a past broadcast) or "quran".
    pub kind: &'static str,
    /// Quran: the surah number.
    pub surah: Option<u16>,
    /// Quran: the playlist being played, if any.
    pub playlist: Option<crate::quran::PlaylistCtx>,
    /// Quran: download progress (percent) while the surah is still downloading.
    pub loaded_pct: Option<u8>,
    /// Quran: the reciter (display name).
    pub reciter: Option<String>,
    /// Quran: the recitation key.
    pub reciter_key: Option<String>,
    /// Quran: playback speed.
    pub speed: f32,
}

/// The Quran was interrupted by a live broadcast and continues when it closes.
#[derive(Clone, Debug, Serialize)]
pub struct QuranResume {
    pub surah: u16,
    pub title: String,
    pub position_s: u64,
    /// Resume by itself (false if the user had paused it).
    pub auto: bool,
    pub playlist: Option<crate::quran::PlaylistCtx>,
    /// Recitation key.
    pub reciter: String,
    pub speed: f32,
}

#[derive(Clone, Debug, Serialize, Default)]
pub struct Signals {
    /// The latest status check got an answer.
    pub poll_ok: bool,
    /// When a status check last got an answer.
    pub poll_last_ms: u64,
    /// When a status check last ran (answered or not).
    pub poll_tried_ms: u64,
    /// That answer listed every live mount (the website's), not just the relay's partial list.
    pub poll_complete: bool,
    /// Why the latest check failed: "offline" (no internet), "refused", "blocked", "timeout", "error".
    pub poll_error: Option<&'static str>,
    /// Selected mount is listed as live by the Icecast status poll.
    pub poll_live: bool,
    /// A salah of the selected masjid is near, so checks run at the quick pace.
    pub near_salah: bool,
    /// Since when the stream servers refuse this network's connections (`None`: they don't).
    pub streams_refused_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Default)]
pub struct OutputStatus {
    /// "bluetooth" | "wired" | "none"
    pub kind: String,
    pub device: String,
    pub label: String,
    pub open: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Default)]
pub struct BtStatus {
    pub available: bool,
    pub powered: bool,
    pub device: Option<String>,
    pub name: Option<String>,
    pub connected: bool,
    pub battery: Option<u8>,
    pub scanning: bool,
    /// Controller reset in progress.
    pub recovering: bool,
    /// The speaker refuses audio (lost pairing): it must be re-paired.
    pub needs_repair: bool,
    pub bluealsa: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Status {
    pub version: &'static str,
    /// "native" (the Pi install) or "container" (Docker): what the Updates page can offer.
    pub platform: &'static str,
    pub phase: Phase,
    pub mount: Option<String>,
    pub station_name: Option<String>,
    pub station_location: Option<String>,
    pub phase_since_ms: u64,
    pub codec: Option<String>,
    pub stream_url: Option<String>,
    pub trigger: Option<String>,
    pub last_heard_ms: Option<u64>,
    pub autoplay: bool,
    pub volume: u8,
    pub keep_awake: bool,
    pub signals: Signals,
    pub output: OutputStatus,
    pub bt: BtStatus,
    pub password_set: bool,
    pub started_ms: u64,
    pub live_count: usize,
    /// Audio waiting in the jitter buffer while playing (ms).
    pub buffer_ms: u64,
    /// Set while a past recording is playing.
    pub recording: Option<RecordingStatus>,
    /// Set while the Quran waits for a live broadcast to end.
    pub quran_resume: Option<QuranResume>,
    /// A scheduled playlist waiting for the live broadcast to end (its name).
    pub quran_pending: Option<String>,
    /// The Quran's own volume (percent of the main volume).
    pub quran_volume: u8,
    /// Play the next surah after a single surah ends.
    pub quran_continue: bool,
    /// Visitors may listen on their own device.
    pub browser_listening: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct LogLine {
    pub t: u64,
    pub level: &'static str,
    pub msg: String,
}

/// What the Icecast status says about a live mount.
#[derive(Clone, Debug, Serialize)]
pub struct LiveInfo {
    pub server_type: String,
    pub stream_start: Option<String>,
    pub listeners: Option<u64>,
    pub title: Option<String>,
}

#[derive(Debug)]
pub enum PlayerCmd {
    PlayNow,
    Stop,
    TestTone,
    /// Selected mount changed (or settings that affect playback).
    Reconfigure,
    /// Play a listed recording on the speaker.
    PlayRecording {
        mount: String,
        title: String,
        url: String,
        duration_s: Option<u64>,
    },
    PauseRecording(bool),
    StopRecording,
    /// Play a Quran surah (downloading it first if needed) from a position.
    PlayQuran {
        surah: u16,
        position_ms: u64,
        playlist: Option<crate::quran::PlaylistCtx>,
        reciter: String,
        speed: f32,
    },
    /// Change the playing Quran's speed.
    QuranSpeed(f32),
    /// A playlist's scheduled time has come (playlist id).
    ScheduledPlaylist(String),
    /// Seek within the playing surah.
    QuranSeek(u64),
    /// Previous (-1) / next (+1) surah.
    QuranStep(i32),
}

/// Live/offline evidence for the selected mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    PollOnline,
    PollOffline,
}

pub struct AppState {
    pub paths: Paths,
    pub settings: RwLock<Settings>,
    pub status: watch::Sender<Status>,
    pub catalog: RwLock<Vec<Station>>,
    pub catalog_fetched_ms: AtomicU64,
    /// mount (without extension) -> info for each extension variant
    pub live: RwLock<crate::monitor::LiveMap>,
    pub history: Mutex<History>,
    pub logs: Mutex<VecDeque<LogLine>>,
    pub player_tx: mpsc::UnboundedSender<PlayerCmd>,
    pub signal_tx: mpsc::UnboundedSender<Signal>,
    /// Bumped whenever the selected mount changes so monitors restart.
    pub mount_gen: watch::Sender<u64>,
    pub volume: Arc<AtomicU8>,
    pub http: reqwest::Client,
    pub sink: crate::sink::SinkHandle,
    /// Heartbeats for the systemd watchdog (ms timestamps).
    pub hb_player: AtomicU64,
    /// Back-off state for www.livemasjid.com.
    pub site: crate::site::SiteGuard,
    /// Salah times and recordings (caches + per-site guards).
    pub integrations: crate::integrations::Integrations,
    /// Quran recitation stored on the Pi.
    pub quran: Arc<crate::quran::Library>,
    /// When the device was off.
    pub outages: crate::outage::Outages,
}

pub type App = Arc<AppState>;

impl AppState {
    pub fn log(&self, level: &'static str, msg: impl Into<String>) {
        let msg = msg.into();
        match level {
            "error" => tracing::error!("{msg}"),
            "warn" => tracing::warn!("{msg}"),
            _ => tracing::info!("{msg}"),
        }
        let mut l = self.logs.locked();
        if l.len() >= 300 {
            l.pop_front();
        }
        l.push_back(LogLine { t: now_ms(), level, msg });
    }

    pub fn settings(&self) -> Settings {
        self.settings.read_lock().clone()
    }

    /// Mutate settings, persist them and refresh the derived status fields.
    pub fn update_settings(&self, f: impl FnOnce(&mut Settings)) -> anyhow::Result<Settings> {
        let snapshot = {
            let mut s = self.settings.write_lock();
            f(&mut s);
            s.sanitize();
            s.save(&self.paths.settings)?;
            s.clone()
        };
        self.volume.store(snapshot.volume, Ordering::Relaxed);
        self.sink.quran_volume.store(snapshot.quran_volume, Ordering::Relaxed);
        self.sink.set_keep_awake(snapshot.keep_awake);
        let (loc, last) = self.station_meta(snapshot.mount.as_deref());
        self.status.send_modify(|st| {
            st.autoplay = snapshot.autoplay;
            st.volume = snapshot.volume;
            st.quran_volume = snapshot.quran_volume;
            st.quran_continue = snapshot.quran_continue;
            st.keep_awake = snapshot.keep_awake;
            st.password_set = snapshot.password_hash.is_some();
            st.browser_listening = snapshot.browser_listening;
            st.mount.clone_from(&snapshot.mount);
            st.station_name.clone_from(&snapshot.station_name);
            st.station_location = loc;
            st.last_heard_ms = last;
            st.bt.device.clone_from(&snapshot.bt_device);
            st.bt.name.clone_from(&snapshot.bt_name);
        });
        Ok(snapshot)
    }

    pub fn station_meta(&self, mount: Option<&str>) -> (Option<String>, Option<u64>) {
        let Some(m) = mount else { return (None, None) };
        let loc = self.catalog.read_lock().iter().find(|s| s.mount == m).map(|s| s.location.clone()).filter(|l| !l.is_empty());
        let last = self.history.locked().last_heard(m);
        (loc, last)
    }

    fn streams_refused_file(&self) -> std::path::PathBuf {
        self.paths.site.with_file_name("streams-refused.json")
    }

    /// Restore "the stream servers refuse us" after a restart, so the warning doesn't vanish.
    pub fn load_streams_refused(&self) {
        let since = std::fs::read(self.streams_refused_file()).ok().and_then(|b| serde_json::from_slice(&b).ok());
        self.status.send_modify(|st| st.signals.streams_refused_ms = since);
    }

    /// Every stream server refused us, or one let us in again. Logged and saved when it changes.
    pub fn set_streams_refused(&self, refused: bool) {
        if self.status.borrow().signals.streams_refused_ms.is_some() == refused {
            return;
        }
        let since = refused.then(now_ms);
        self.status.send_modify(|st| st.signals.streams_refused_ms = since);
        if since.is_some() {
            self.log("warn", "livemasjid's stream servers refuse this network's connections, so live broadcasts can't be played");
            let _ = crate::config::write_atomic(&self.streams_refused_file(), since.unwrap_or_default().to_string().as_bytes());
        } else {
            self.log("info", "livemasjid's stream servers accept this network again");
            let _ = std::fs::remove_file(self.streams_refused_file());
        }
    }

    pub fn set_phase(&self, phase: Phase) {
        self.status.send_if_modified(|st| {
            if st.phase != phase {
                st.phase = phase;
                st.phase_since_ms = now_ms();
                true
            } else {
                false
            }
        });
    }
}

/// A throwaway app rooted in `dir`, for tests: real channels, caches and sink, no audio device.
#[cfg(test)]
pub fn test_app(dir: &std::path::Path) -> App {
    use std::sync::atomic::AtomicU8;
    let _ = std::fs::create_dir_all(dir);
    let paths = Paths {
        settings: dir.join("settings.json"),
        catalog: dir.join("catalog.json"),
        history: dir.join("history.jsonl"),
        site: dir.join("site.json"),
    };
    let settings = Settings::default();
    let _ = settings.save(&paths.settings);
    let volume = Arc::new(AtomicU8::new(settings.volume));
    let (player_tx, _) = mpsc::unbounded_channel();
    let (signal_tx, _) = mpsc::unbounded_channel();
    let status = Status {
        version: "test",
        platform: "native",
        phase: Phase::Idle,
        mount: None,
        station_name: None,
        station_location: None,
        phase_since_ms: now_ms(),
        codec: None,
        stream_url: None,
        trigger: None,
        last_heard_ms: None,
        autoplay: settings.autoplay,
        volume: settings.volume,
        keep_awake: settings.keep_awake,
        signals: Signals::default(),
        output: OutputStatus::default(),
        bt: BtStatus::default(),
        password_set: false,
        started_ms: now_ms(),
        live_count: 0,
        buffer_ms: 0,
        recording: None,
        quran_resume: None,
        quran_pending: None,
        quran_volume: settings.quran_volume,
        quran_continue: settings.quran_continue,
        browser_listening: settings.browser_listening,
    };
    Arc::new(AppState {
        settings: RwLock::new(settings),
        status: watch::Sender::new(status),
        catalog: RwLock::new(Vec::new()),
        catalog_fetched_ms: AtomicU64::new(0),
        live: RwLock::new(Default::default()),
        history: Mutex::new(History::load(paths.history.clone())),
        logs: Mutex::new(Default::default()),
        player_tx,
        signal_tx,
        mount_gen: watch::Sender::new(0),
        volume: volume.clone(),
        http: crate::net::build_client().unwrap(),
        sink: crate::sink::SinkHandle::spawn(volume, false),
        hb_player: AtomicU64::new(now_ms()),
        site: crate::site::SiteGuard::load(paths.site.clone()),
        integrations: crate::integrations::Integrations::new(dir),
        quran: crate::quran::Library::new(dir),
        outages: crate::outage::Outages::new(dir),
        paths,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_is_a_recent_unix_timestamp() {
        let sys = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        let t = now_ms();
        assert!(t > 1_600_000_000_000, "after 2020");
        assert!(t <= sys && sys - t < 5_000);
    }

    #[test]
    fn phases_serialize_in_snake_case() {
        assert_eq!(serde_json::to_string(&Phase::Idle).unwrap(), "\"idle\"");
        assert_eq!(serde_json::to_string(&Phase::Waiting).unwrap(), "\"waiting\"");
        assert_eq!(serde_json::to_string(&Phase::Reconnecting).unwrap(), "\"reconnecting\"");
    }
}
