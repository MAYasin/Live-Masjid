// "Now playing": selected masjid, playback controls, volume, health stats and salah times.
// Recordings are on the masjid's own page; the card links there.

import { api } from "../api.js";
import { $, runAction, setStat, toast } from "../dom.js";
import { duration, lowerFirst, timeAgo } from "../format.js";
import { getStatus, subscribe } from "../store.js";
import * as local from "../local.js";
import * as salah from "./salah.js";

const PHASES = {
  idle: "No masjid selected",
  waiting: "Waiting for broadcast",
  connecting: "Connecting",
  playing: "Live",
  reconnecting: "Reconnecting",
  stopped: "Stopped",
  recording: "Waiting for broadcast",
};

let volumeTimer;
let salahMount = null;
let salahCard;
let navigate = () => {};

export function init(go) {
  navigate = go;
  // Optimistic: the card changes on the tap; the live status confirms it (or puts it back).
  $("#play").addEventListener("click", () => liveAction("Connecting", true, api("player/play", {})));
  $("#stop").addEventListener("click", () => liveAction("Stopped", false, api("player/stop", {}), "Stopped until the next broadcast"));
  $("#autoplay").addEventListener("change", (e) =>
    runAction(null, () => api("settings", { autoplay: e.target.checked }), e.target.checked ? "Auto-play on" : "Auto-play off"));
  $("#volume").addEventListener("input", () => {
    paintVolume();
    clearTimeout(volumeTimer);
    volumeTimer = setTimeout(() => runAction(null, () => api("settings", { volume: Number($("#volume").value) })), 120);
  });
  $("#now-recordings").addEventListener("click", () => {
    const mount = getStatus()?.mount;
    if (mount) navigate(`masjid/${mount}/recordings`);
  });
  $("#listen-here").addEventListener("click", (e) => {
    const s = getStatus();
    runAction(e.currentTarget, () => local.playLive(s?.mount, s?.recording?.title ?? s?.station_name));
  });
  local.onChange(() => { const s = getStatus(); if (s) render(s); });
  salah.init();
  salahCard = new salah.SalahCard($("#now-salah"));
  subscribe(render); // renders at once, so the card above must exist
}

export function show() {
  salahCard.load(getStatus()?.mount);
}

function paintVolume() {
  const v = $("#volume").value;
  $("#volume").style.setProperty("--fill", `${v}%`);
  $("#volume-value").textContent = v;
}

function detailLine(s) {
  const out = s.output;
  switch (s.phase) {
    case "playing":
      return `Playing for ${duration(Date.now() - s.phase_since_ms)} · ${String(s.codec ?? "").toUpperCase()} · ${out.open ? out.label : "no output"}`;
    case "reconnecting":
      return s.buffer_ms > 1000 ? "Connection dropped; still playing from the buffer" : "Connection dropped; reconnecting";
    case "stopped":
      return "Resumes automatically at the next broadcast";
    case "connecting":
      return "Opening stream…";
    default:
      return `Last heard ${lowerFirst(timeAgo(s.last_heard_ms))}`;
  }
}

function render(s) {
  const active = ["playing", "connecting", "reconnecting"].includes(s.phase);
  const rec = s.recording;
  if (s.mount !== salahMount) {
    salahMount = s.mount;
    salahCard.load(s.mount);
  }
  $("#no-selection").hidden = Boolean(s.mount);
  $("#now-panel").hidden = !s.mount;
  $("#now-panel").className = `panel phase-${s.phase}`;
  $("#phase").textContent = PHASES[s.phase] ?? s.phase;
  // The masjid card is always about the broadcast; the Quran or a recording has its own card.
  $("#station-name").textContent = s.station_name || s.mount || "—";
  $("#station-location").textContent = s.station_location ?? "";
  $("#station-location").hidden = !s.station_location;
  const liveNow = s.signals.poll_live;
  if (rec) {
    $("#phase").textContent = liveNow ? "Live now" : "Waiting for broadcast";
    $("#now-panel").className = `panel phase-${liveNow ? "stopped" : "waiting"}`;
  }
  $("#station-detail").textContent = rec
    ? (liveNow ? `On air; the speaker is playing ${rec.kind === "quran" ? "the Quran" : "a recording"}. Play now to listen live.`
      : `Last heard ${lowerFirst(timeAgo(s.last_heard_ms))}. The live broadcast takes over when it starts.`)
    : detailLine(s);
  $("#play").hidden = active;
  $("#stop").hidden = !active;
  // The Pi mirrors whatever it plays (live or a recording) to the browser, in sync.
  const onAir = s.signals.poll_live || ["playing", "reconnecting", "recording"].includes(s.phase);
  $("#listen-here").hidden = !s.browser_listening || !onAir || local.isPlaying();
  $("#autoplay").checked = s.autoplay;
  if (document.activeElement !== $("#volume")) $("#volume").value = s.volume;
  paintVolume();

  // Only speak up when something needs attention (details live on Speaker and System).
  const alert = alertFor(s);
  $("#now-alert").hidden = !alert;
  if (alert) $("#now-alert").innerHTML = alert;

  paintTiles(s, active);

  document.title = s.phase === "playing" ? `● ${s.station_name ?? "Live Masjid"}` : "Live Masjid";
}

/** One short warning for the home screen, or "" when all is well. */
function alertFor(s) {
  if (s.bt.needs_repair) return 'Your speaker forgot this Pi. Put it in pairing mode and <a href="#speaker">pair it again</a>.';
  if (!s.output.open && s.output.error) return 'No speaker is connected, so nothing can play. <a href="#speaker">Check the speaker</a>.';
  const sig = s.signals;
  const settled = (since) => Date.now() - Math.max(since || 0, s.started_ms || 0) > 3 * 60 * 1000;
  if (!s.mount) return "";
  if (sig.streams_refused_ms && !["playing", "reconnecting"].includes(s.phase)) {
    return "livemasjid's servers are refusing this internet connection, so live broadcasts can't play. Only livemasjid can lift this: ask them to unblock your network. The Pi tries again by itself.";
  }
  if (!sig.poll_ok) {
    if (!settled(sig.poll_last_ms)) return "";
    if (sig.poll_error === "offline") {
      return `The Pi has no internet connection, so it can't hear broadcasts. Check its Wi-Fi on <a href="#system">Device &amp; app</a>.`;
    }
    if (sig.poll_error === "refused" || sig.poll_error === "blocked") {
      return "livemasjid's servers are turning this network away, so broadcasts can't be detected. This is on their side: the Pi keeps checking gently and plays again by itself once they let it in.";
    }
    return "Can't reach livemasjid's servers to watch for broadcasts. The Pi keeps trying.";
  }
  if (!sig.poll_complete && settled(0) && !["playing", "reconnecting", "connecting"].includes(s.phase)) {
    return "livemasjid's full live list can't be reached right now, so a broadcast may start playing a few minutes late.";
  }
  return "";
}

/** The Internet tile: the Pi's own connection, not whether one server answered. */
function internetTile(sig) {
  if (!sig.poll_tried_ms) return ["Checking", ""];
  if (sig.poll_ok) return ["OK", "ok"];
  if (sig.poll_error === "offline") return ["Down", "err"];
  if (sig.poll_error === "timeout") return ["Slow", "warn"];
  return ["OK", "ok"]; // a server answered (even if only to refuse): the internet works
}

/** The four status tiles, in plain words; each opens the page with the details. */
function paintTiles(s, active) {
  const out = s.output;
  const sig = s.signals;
  // Speaker
  if (out.open) {
    const battery = out.kind === "bluetooth" && s.bt.battery != null ? ` · ${s.bt.battery}%` : "";
    setStat("stat-output", `${out.label}${battery}`, "ok");
  } else if (s.bt.needs_repair) {
    setStat("stat-output", "Re-pair", "err");
  } else {
    setStat("stat-output", out.error ? "Off" : "Ready", out.error ? "err" : "");
  }
  // Live signal: how the Pi hears that the masjid went live
  if (!s.mount) setStat("stat-signal", "—");
  else if (["playing", "reconnecting", "connecting"].includes(s.phase)) setStat("stat-signal", "On air", "ok");
  else if (!sig.poll_tried_ms) setStat("stat-signal", "Starting");
  else if (sig.streams_refused_ms) setStat("stat-signal", "Blocked", "err");
  else if (sig.poll_ok) setStat("stat-signal", sig.poll_complete ? "Watching" : "Limited", sig.poll_complete ? "ok" : "warn");
  else if (sig.poll_error === "refused" || sig.poll_error === "blocked") setStat("stat-signal", "Blocked", "err");
  else setStat("stat-signal", "Offline", "warn");
  // Internet: neutral until the first check ran
  setStat("stat-poll", ...internetTile(sig));
  // Fourth tile: the buffer while live, otherwise how many masjids are live
  if (active) {
    const secs = Math.round(s.buffer_ms / 1000);
    $("#stat-extra-key").textContent = "Buffer";
    setStat("stat-extra", s.phase === "reconnecting" ? "Reconnecting" : `${secs} s`, s.phase === "reconnecting" ? "warn" : "ok");
    $("#stat-extra-btn").dataset.go = "system";
  } else {
    $("#stat-extra-key").textContent = "Live now";
    setStat("stat-extra", sig.poll_live ? "Yours" : String(s.live_count), sig.poll_live ? "ok" : "");
    $("#stat-extra-btn").dataset.go = "masjids";
  }
}

/** Show the live card in its new state at once (Play/Stop), and send the command. */
function liveAction(phaseText, playing, request, done) {
  $("#phase").textContent = phaseText;
  $("#play").hidden = playing;
  $("#stop").hidden = !playing;
  request
    .then(() => { if (done) toast(done); })
    .catch((err) => {
      toast(err.message);
      const s = getStatus();
      if (s) render(s);
    });
}
