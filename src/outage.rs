//! When was the device off? A power cut leaves no trace of its own, so the app notes every minute
//! that it is running (`alive.json`) and, after the next boot, records the gap (`outages.json`).
//!
//! * Another boot id than last time means the device restarted. The note says whether it was shut
//!   down properly; if not, the power was cut (or the system froze).
//! * A Raspberry Pi has no battery-backed clock: after a power cut it continues from the last saved
//!   time until the network sets it. So nothing is judged, and the old note is left alone, until
//!   the clock is right. A second cut before that simply extends the same outage.
//! * The start is known to the minute; the end is when the system booted.

use crate::state::{App, now_ms};
use crate::sync::LockExt;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const NOTE_EVERY: Duration = Duration::from_secs(60);
const CLOCK_CHECK_EVERY: Duration = Duration::from_secs(5);
/// Without systemd-timesyncd there is no sign that the clock was set: trust it after this long.
const TRUST_CLOCK_AFTER_S: f64 = 15.0 * 60.0;
/// A proper restart shorter than this (an update, a reboot) is only mentioned in the activity log.
const SHORT_RESTART_MS: u64 = 2 * 60_000;
const KEEP: usize = 200;
const KEEP_MS: u64 = 365 * 24 * 3_600_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Not shut down properly: the power was cut, or the system froze.
    PowerCut,
    /// Shut down or restarted properly.
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outage {
    pub from_ms: u64,
    pub to_ms: u64,
    pub kind: Kind,
}

/// The note left behind by the running app.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Alive {
    boot_id: String,
    alive_ms: u64,
    /// The app was asked to stop (so a restart that follows is a proper one).
    clean: bool,
}

/// The outage between the last note and this boot (`None`: the same boot, only the app restarted).
fn judge(prev: &Alive, boot_id: &str, booted_ms: u64) -> Option<Outage> {
    (prev.boot_id != boot_id).then(|| Outage {
        from_ms: prev.alive_ms,
        to_ms: booted_ms.max(prev.alive_ms),
        kind: if prev.clean { Kind::Shutdown } else { Kind::PowerCut },
    })
}

/// Worth a row in History? Power cuts always; proper restarts only if they took a while.
fn notable(o: &Outage) -> bool {
    o.kind == Kind::PowerCut || o.to_ms - o.from_ms >= SHORT_RESTART_MS
}

fn describe(o: &Outage, offset_s: i64) -> String {
    let at = |ms| {
        let (_, minute) = crate::salah_match::local_day_minute(ms, offset_s);
        format!("{:02}:{:02}", minute / 60, minute % 60)
    };
    let what = match o.kind {
        Kind::PowerCut => "Power cut or crash: the device was off",
        Kind::Shutdown => "The device was restarted: off",
    };
    let mins = (o.to_ms - o.from_ms).div_ceil(60_000).max(1);
    format!("{what} from about {} to {} ({mins} min)", at(o.from_ms), at(o.to_ms))
}

pub struct Outages {
    alive: PathBuf,
    path: PathBuf,
    list: Mutex<Vec<Outage>>,
    /// The previous run has been judged, so the note may be overwritten.
    judged: AtomicBool,
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn write<T: Serialize>(path: &Path, value: &T) {
    let saved = serde_json::to_vec(value).map_err(std::io::Error::from).and_then(|b| crate::config::write_atomic(path, &b));
    if let Err(e) = saved {
        tracing::warn!("saving {}: {e}", path.display());
    }
}

impl Outages {
    pub fn new(data_dir: &Path) -> Self {
        let path = data_dir.join("outages.json");
        let list = Mutex::new(read(&path).unwrap_or_default());
        Self { alive: data_dir.join("alive.json"), path, list, judged: AtomicBool::new(false) }
    }

    /// Outages that began in [from, to), newest first.
    pub fn between(&self, from: Option<u64>, to: Option<u64>) -> Vec<Outage> {
        let list = self.list.locked();
        list.iter().rev().filter(|o| from.is_none_or(|f| o.from_ms >= f) && to.is_none_or(|t| o.from_ms < t)).copied().collect()
    }

    pub fn clear(&self) {
        self.list.locked().clear();
        write(&self.path, &Vec::<Outage>::new());
    }

    /// Compare the last run's note with this boot, once the clock is right. Returns the outage, if any.
    fn resolve(&self, boot_id: &str, booted_ms: u64) -> Option<Outage> {
        let found = read::<Alive>(&self.alive).and_then(|prev| judge(&prev, boot_id, booted_ms));
        if let Some(o) = found.filter(notable) {
            let mut list = self.list.locked();
            list.push(o);
            list.retain(|x| x.to_ms + KEEP_MS >= booted_ms);
            let extra = list.len().saturating_sub(KEEP);
            list.drain(..extra);
            write(&self.path, &*list);
        }
        self.judged.store(true, Ordering::SeqCst);
        self.note(boot_id, false);
        found
    }

    /// Note that the app is running (or, with `clean`, stopping properly).
    fn note(&self, boot_id: &str, clean: bool) {
        if self.judged.load(Ordering::SeqCst) {
            write(&self.alive, &Alive { boot_id: boot_id.into(), alive_ms: now_ms(), clean });
        }
    }

    /// The app was asked to stop.
    pub fn stopping(&self) {
        if let Some(id) = boot_id() {
            self.note(&id, true);
        }
    }

    /// Only the app restarted since the last note (then the clock doesn't matter).
    fn same_boot(&self, boot_id: &str) -> bool {
        read::<Alive>(&self.alive).is_some_and(|a| a.boot_id == boot_id)
    }
}

fn boot_id() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok().map(|s| s.trim().to_string())
}

fn uptime_s() -> Option<f64> {
    std::fs::read_to_string("/proc/uptime").ok()?.split_whitespace().next()?.parse().ok()
}

/// Has the clock been set since boot? systemd-timesyncd leaves a marker file; without it, wait a
/// while. A container's host keeps its own clock.
fn clock_ok(container: bool, timesync: &Path, uptime_s: f64) -> bool {
    container || timesync.join("synchronized").exists() || (!timesync.exists() && uptime_s > TRUST_CLOCK_AFTER_S)
}

pub async fn run(app: App) {
    let Some(id) = boot_id() else { return }; // not Linux
    while !app.outages.same_boot(&id)
        && !clock_ok(!crate::platform::is_native(), Path::new("/run/systemd/timesync"), uptime_s().unwrap_or(0.0))
    {
        tokio::time::sleep(CLOCK_CHECK_EVERY).await;
    }
    let booted_ms = now_ms().saturating_sub(uptime_s().map_or(0, |s| Duration::from_secs_f64(s).as_millis() as u64));
    if let Some(o) = app.outages.resolve(&id, booted_ms) {
        let level = if o.kind == Kind::PowerCut { "warn" } else { "info" };
        app.log(level, describe(&o, crate::salah_match::utc_offset_s()));
    }
    loop {
        tokio::time::sleep(NOTE_EVERY).await;
        app.outages.note(&id, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("lm-outage-{}", crate::config::random_hex(8)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn alive(boot: &str, alive_ms: u64, clean: bool) -> Alive {
        Alive { boot_id: boot.into(), alive_ms, clean }
    }

    #[test]
    fn a_new_boot_is_an_outage_and_an_app_restart_is_not() {
        assert_eq!(judge(&alive("a", 1000, false), "a", 500), None);
        assert_eq!(judge(&alive("a", 1000, false), "b", 9000), Some(Outage { from_ms: 1000, to_ms: 9000, kind: Kind::PowerCut }));
        assert_eq!(judge(&alive("a", 1000, true), "b", 9000).map(|o| o.kind), Some(Kind::Shutdown));
        assert_eq!(judge(&alive("a", 1000, true), "b", 400).map(|o| o.to_ms), Some(1000), "never ends before it starts");
    }

    #[test]
    fn reads_well_in_the_log() {
        let o = Outage { from_ms: 17 * 3_600_000 + 37 * 60_000, to_ms: 17 * 3_600_000 + 43 * 60_000, kind: Kind::PowerCut };
        assert_eq!(describe(&o, 0), "Power cut or crash: the device was off from about 17:37 to 17:43 (6 min)");
        let o = Outage { kind: Kind::Shutdown, to_ms: o.from_ms, ..o };
        assert_eq!(describe(&o, 0), "The device was restarted: off from about 17:37 to 17:37 (1 min)");
    }

    #[test]
    fn a_power_cut_is_kept_and_a_quick_restart_is_not() {
        let d = dir();
        let now = now_ms();
        let o = Outages::new(&d);
        o.note("a", false);
        assert!(!d.join("alive.json").exists(), "the old note is safe until it has been judged");
        assert_eq!(o.resolve("a", now), None, "first run ever");
        assert!(o.same_boot("a") && !o.same_boot("b"));

        // The power went, and the device came back 10 min later.
        let o = Outages::new(&d);
        let cut = o.resolve("b", now + 600_000).unwrap();
        assert_eq!(cut.kind, Kind::PowerCut);
        assert_eq!(Outages::new(&d).between(None, None), vec![cut], "saved");
        assert_eq!(o.between(Some(cut.from_ms + 1), None), vec![]);
        assert_eq!(o.between(None, Some(cut.from_ms)), vec![]);

        // A proper, quick restart is reported but gets no row.
        o.note("b", true);
        let o = Outages::new(&d);
        assert_eq!(o.resolve("c", now_ms() + 20_000).map(|x| x.kind), Some(Kind::Shutdown));
        assert_eq!(o.between(None, None).len(), 1);
        o.clear();
        assert!(Outages::new(&d).between(None, None).is_empty());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn waits_for_the_clock() {
        let d = dir();
        let ts = d.join("timesync");
        assert!(clock_ok(true, &ts, 0.0), "a container's host has the time");
        assert!(!clock_ok(false, &ts, 60.0));
        assert!(clock_ok(false, &ts, 1000.0), "no timesyncd: trusted after a while");
        std::fs::create_dir_all(&ts).unwrap();
        assert!(!clock_ok(false, &ts, 9000.0), "timesyncd hasn't set it yet");
        std::fs::write(ts.join("synchronized"), b"").unwrap();
        assert!(clock_ok(false, &ts, 5.0));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn an_unwritable_folder_is_harmless() {
        let o = Outages::new(Path::new("/nonexistent/livemasjid"));
        assert_eq!(o.resolve("a", now_ms()), None);
        o.stopping();
        assert!(o.between(None, None).is_empty());
    }
}
