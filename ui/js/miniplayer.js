// The player bar: one compact bar fixed at the bottom of every page (above the phone tab bar,
// beside the sidebar on wide screens). It has two parts, each shown only while in use:
//
//  - Speaker: what the Pi's speaker plays, from the live status. The live broadcast (while it
//    plays; not on the Now page, whose masjid card already shows it): stop, and the broadcast
//    volume behind the chevron; the title opens Now. Otherwise a Quran surah/playlist or a
//    recording: play/pause and stop are always at hand; tapping the title (or the chevron) opens
//    seek, previous/next, speed, the Quran volume and "Continue to next surah".
//  - This device: a recording played here with "Play here" (local.js), with play/pause, stop
//    and seek.
//
// Speaker controls are optimistic: a tap changes the bar at once (play/pause icon, position,
// "next…", hidden on stop) and the command goes to the Pi in the background. The live status
// confirms it (or, after a few seconds or an error, wins). Between status pushes the clock ticks
// locally.

import { api } from "./api.js";
import { $, runAction, toast } from "./dom.js";
import { clock, escapeHtml } from "./format.js";
import * as local from "./local.js";
import * as store from "./store.js";

const icon = (id) => `<svg aria-hidden="true"><use href="#i-${id}"/></svg>`;
/** How long an optimistic change may wait for the Pi to confirm it. */
const CONFIRM_MS = 4000;
/** Playback speeds the speed button steps through. */
const SPEEDS = [1, 1.25, 1.5, 1.75, 2, 0.75];
const speedLabel = (v) => `${Number(v.toFixed(2))}×`;

let navigate = () => {}; // the router's go()
let box = null; // the speaker part
let dev = null; // the "this device" part
/** Phases in which the speaker plays (or is about to play) the live broadcast. */
const LIVE_PHASES = ["connecting", "playing", "reconnecting"];

/** Re-render after navigation (the broadcast is shown everywhere except on Now). */
export function refresh() {
  if (box?._status) render();
}

/** Show `title` as starting right away (a Play button was tapped). */
export function starting(title, kind = "quran") {
  if (!box) return;
  box._opt = { starting: { title, kind }, until: Date.now() + CONFIRM_MS + 4000 };
  render();
}

/** Undo `starting` (the request failed). */
export function cancelStarting() {
  if (box?._opt?.starting) {
    box._opt = null;
    render();
  }
}

/** Build the bar once and follow the live status and local playback. `go` is the router. */
export function init(go) {
  if (go) navigate = go;
  const bar = $("#player-bar");
  box = bar.querySelector("#pb-speaker");
  dev = bar.querySelector("#pb-device");
  mountSpeaker();
  mountDevice();
  store.subscribe((s) => {
    box._status = s;
    render();
  });
  local.onChange(renderDevice);
}

/** Show the bar while either part is in use, and make room for it under the page. */
function layout() {
  const shown = !box.hidden || !dev.hidden;
  $("#player-bar").hidden = !shown;
  document.body.classList.toggle("has-player", shown);
}

function head(label) {
  return `
    <div class="pb-row">
      <button class="pb-text" type="button" data-act="expand" aria-expanded="false" title="More controls">
        <span class="mp-source truncate" data-f="source"></span>
        <span class="mp-title truncate" data-f="title"></span>
        <span class="mp-note truncate" data-f="note" hidden></span>
      </button>
      <div class="pb-quick" data-f="quick">
        <button class="icon-btn play" type="button" data-act="toggle" aria-label="Pause" title="Pause">${icon("pause")}</button>
        <button class="icon-btn" type="button" data-act="stop" aria-label="Stop ${label}" title="Stop">${icon("stop")}</button>
      </div>
      <button class="icon-btn pb-chev" type="button" data-act="expand" aria-label="More controls" title="More controls">${icon("up")}</button>
    </div>
    <div class="pb-progress" aria-hidden="true"><span data-f="bar"></span></div>`;
}

const seekRow = `
  <div class="mp-seek" data-f="seekrow">
    <span class="tabular" data-f="pos">0:00</span>
    <input type="range" min="0" max="1" value="0" step="1" aria-label="Position" data-f="seek">
    <span class="tabular" data-f="dur">–:––</span>
  </div>`;

function toggleOpen(part, open = !part._open) {
  part._open = open;
  part.classList.toggle("open", open);
  part._f("more").hidden = !open;
  for (const b of part.querySelectorAll('[data-act="expand"]')) b.setAttribute("aria-expanded", String(open));
}

function paintToggle(part, paused) {
  const t = part.querySelector('[data-act="toggle"]');
  t.innerHTML = icon(paused ? "play" : "pause");
  t.setAttribute("aria-label", paused ? "Play" : "Pause");
  t.title = paused ? "Play" : "Pause";
}

function paintPosition(part, pos) {
  const f = part._f;
  const seek = f("seek");
  const dur = Number(seek.max) || 1;
  const pct = Math.min(100, (100 * pos) / dur);
  seek.value = String(Math.min(pos, dur));
  seek.style.setProperty("--fill", `${pct}%`);
  f("bar").style.width = part._hasDur ? `${pct}%` : "0";
  f("pos").textContent = clock(pos);
}

// ------------------------------------------------------------------ the speaker

function mountSpeaker() {
  box.innerHTML = `${head("on the speaker")}
    <div class="pb-more" data-f="more" hidden>
      ${seekRow}
      <div class="mp-controls" data-f="controls">
        <button class="icon-btn" type="button" data-act="prev" aria-label="Previous surah" title="Previous">${icon("prev")}</button>
        <button class="icon-btn" type="button" data-act="next" aria-label="Next surah" title="Next">${icon("next")}</button>
        <button class="speed-btn tabular" type="button" data-act="speed" title="Playback speed" aria-label="Playback speed">1×</button>
      </div>
      <div class="mp-volume" data-f="volume" hidden>
        ${icon("volume")}
        <input type="range" min="0" max="100" aria-label="Quran volume" title="Quran volume (the broadcast has its own)" data-f="vol">
        <output class="tabular" data-f="volval">–</output>
      </div>
      <div class="pb-option" data-f="controw" hidden>
        <span><b>Continue to next surah</b><span class="xsmall text-3">When this surah ends, play the next one</span></span>
        <label class="switch"><input type="checkbox" data-f="cont" aria-label="Continue to next surah"><span></span></label>
      </div>
    </div>
    <div class="mp-resume" data-f="resume" hidden>
      <button class="btn small" type="button" data-act="continue">${icon("play")}Continue now</button>
      <button class="btn small ghost" type="button" data-act="dismiss">Don't continue</button>
    </div>`;
  const f = (name) => box.querySelector(`[data-f="${name}"]`);
  box._f = f;
  box._open = false;
  box._seeking = false;
  box._opt = null; // optimistic change waiting for confirmation
  box._clock = null; // { pos, at, running, dur, rate } for local ticking

  const vol = f("vol");
  let volTimer;
  vol.addEventListener("input", () => {
    box._volBusy = true;
    paintVolume(Number(vol.value));
    clearTimeout(volTimer);
    volTimer = setTimeout(() => {
      // The broadcast and the Quran each have their own volume.
      runAction(null, () => api("settings", { [box._volKey]: Number(vol.value) })).finally(() => { box._volBusy = false; });
    }, 120);
  });

  f("cont").addEventListener("change", (e) => {
    const on = e.target.checked;
    runAction(null, () => api("settings", { quran_continue: on }), on ? "The next surah will play" : "Stops after this surah");
  });

  const seek = f("seek");
  seek.addEventListener("input", () => {
    box._seeking = true;
    paintPosition(box, Number(seek.value));
  });
  seek.addEventListener("change", () => {
    const to = Number(seek.value);
    box._seeking = false;
    optimistic({ position: to }, api("quran/seek", { position_s: to }));
  });

  box.addEventListener("click", (e) => {
    const b = e.target.closest("[data-act]");
    if (!b) return;
    const s = box._status;
    const r = effective();
    const q = s?.quran_resume;
    switch (b.dataset.act) {
      case "expand":
        // The broadcast's controls live on Now; its title goes there.
        if (box._live && b.classList.contains("pb-text")) navigate("now");
        else toggleOpen(box);
        break;
      case "toggle":
        if (r) optimistic({ paused: !r.paused }, api("recordings/pause", { pause: !r.paused }));
        break;
      case "prev":
      case "next": {
        if (!r) break;
        const by = b.dataset.act === "next" ? 1 : -1;
        optimistic({ stepping: by, from: r.surah, position: 0, paused: false }, api("quran/step", { by }));
        break;
      }
      case "stop":
        if (box._live) {
          box._liveStop = Date.now() + CONFIRM_MS;
          render();
          api("player/stop", {}).then(() => toast("Stopped until the next broadcast")).catch((err) => {
            box._liveStop = 0;
            render();
            toast(err.message);
          });
          break;
        }
        optimistic({ stopped: true }, api("recordings/stop", {}));
        break;
      case "dismiss":
        optimistic({ stopped: true }, api("recordings/stop", {}));
        break;
      case "speed": {
        if (!r) break;
        const cur = r.speed || 1;
        const next = SPEEDS[(SPEEDS.findIndex((v) => Math.abs(v - cur) < 0.01) + 1) % SPEEDS.length] ?? 1;
        optimistic({ speed: next }, api("quran/speed", { speed: next }));
        break;
      }
      case "continue":
        if (!q) break;
        runAction(b, () => api("quran/play", q.playlist
          ? { playlist: q.playlist.id, index: q.playlist.index, position_s: q.position_s }
          : { surah: q.surah, position_s: q.position_s }));
        break;
    }
  });

  // Local clock: advance the position between status pushes while playing.
  setInterval(() => {
    if (box.hidden || box._seeking || !box._clock?.running) return;
    const c = box._clock;
    paintPosition(box, Math.min(c.dur || Infinity, c.pos + ((Date.now() - c.at) / 1000) * (c.rate || 1)));
  }, 500);
}

/** Apply `patch` now; send `request`; undo (and say why) if it fails. */
function optimistic(patch, request) {
  box._opt = { ...patch, until: Date.now() + CONFIRM_MS };
  render();
  request.catch((err) => {
    box._opt = null;
    render();
    toast(err.message);
  });
}

/** The item as the bar should show it: the live status plus any unconfirmed change. */
function effective() {
  const s = box._status;
  const r = s?.recording ? { ...s.recording } : null;
  const o = box._opt;
  if (!o) return r;
  if (o.starting) {
    // A Play button was tapped: show it until the Pi reports that recording/surah.
    if ((r && r.title === o.starting.title) || Date.now() > o.until) {
      box._opt = null;
      return r;
    }
    return { kind: o.starting.kind, title: o.starting.title, position_s: 0, duration_s: 0, paused: false, playlist: null, reciter: null, loaded_pct: null, starting: true };
  }
  // Confirmed (the Pi now reports what we expected) or expired: drop the overlay.
  const confirmed = o.stopped ? !r
    : o.stepping ? r && r.surah !== o.from
    : !r ? false
    : "speed" in o ? Math.abs((r.speed || 1) - o.speed) < 0.01
    : ("paused" in o && !("position" in o)) ? r.paused === o.paused
    : "position" in o ? Math.abs(r.position_s - o.position) < 4
    : true;
  if (confirmed || Date.now() > o.until) {
    box._opt = null;
    return r;
  }
  if (!r || o.stopped) return null;
  if ("paused" in o) r.paused = o.paused;
  if ("speed" in o) r.speed = o.speed;
  if ("position" in o) r.position_s = o.position;
  if (o.stepping) {
    r.title = o.stepping > 0 ? "Next surah…" : "Previous surah…";
    r.loaded_pct = null;
  }
  return r;
}

function paintVolume(v) {
  box._f("vol").style.setProperty("--fill", `${v}%`);
  box._f("volval").textContent = v;
}

/** Is the broadcast what the bar should show? (Playing, not just stopped here, not on Now.) */
function liveShown(s) {
  if (!LIVE_PHASES.includes(s?.phase)) {
    box._liveStop = 0;
    return false;
  }
  if (box._liveStop && Date.now() < box._liveStop) return false;
  return document.body.dataset.page !== "now";
}

function render() {
  const s = box._status;
  const f = box._f;
  box._live = liveShown(s);
  if (box._live) {
    renderLive(s);
    return;
  }
  box.classList.remove("live");
  const r = effective();
  const q = box._opt?.stopped ? null : s?.quran_resume;
  const pending = s?.quran_pending;
  box.hidden = !r && !q && !pending;
  layout();
  if (box.hidden) {
    box._clock = null;
    if (box._open) toggleOpen(box, false);
    return;
  }
  // The Quran has its own volume (recitations are louder than broadcasts).
  const quranOn = (r && r.kind === "quran") || (!r && q);
  f("volume").hidden = !quranOn;
  box._volKey = "quran_volume";
  f("vol").setAttribute("aria-label", "Quran volume");
  if (quranOn && !box._volBusy && s) {
    f("vol").value = String(s.quran_volume ?? 100);
    paintVolume(s.quran_volume ?? 100);
  }
  // "Continue to next surah" matters only for a single surah (playlists play through).
  f("controw").hidden = !(r && r.kind === "quran" && !r.playlist);
  f("cont").checked = Boolean(s?.quran_continue);

  if (!r && !q) {
    // Only a scheduled playlist waiting for the broadcast.
    f("source").textContent = "Scheduled";
    f("title").textContent = pending;
    f("note").hidden = false;
    f("note").textContent = "Starts when the live broadcast ends.";
    f("quick").hidden = true;
    box.querySelector(".pb-chev").hidden = true;
    f("resume").hidden = true;
    box._hasDur = false;
    f("bar").style.width = "0";
    box._clock = null;
    if (box._open) toggleOpen(box, false);
    return;
  }
  box.querySelector(".pb-chev").hidden = false;
  box.querySelector('[data-act="toggle"]').hidden = false;
  box.querySelector(".pb-text").title = "More controls";

  if (r) {
    const quran = r.kind === "quran";
    const pl = r.playlist;
    f("source").textContent = quran
      ? ["On the speaker", pl ? `${pl.name}, ${pl.index + 1} of ${pl.surahs.length}` : "Quran", r.reciter].filter(Boolean).join(" · ")
      : "On the speaker · Recording";
    f("title").textContent = r.title;
    const loading = r.starting ? "Starting on the speaker…" : r.loaded_pct != null ? `Downloading to the Pi: ${r.loaded_pct}%` : "";
    const waiting = pending ? `"${pending}" starts when the live broadcast ends.` : "";
    f("note").hidden = !loading && !r.paused && !waiting;
    f("note").textContent = loading || waiting || (r.paused ? "Paused" : "");
    const dur = r.duration_s || 0;
    const seek = f("seek");
    seek.max = String(Math.max(1, dur));
    seek.disabled = !quran || !dur;
    box._hasDur = Boolean(dur);
    f("dur").textContent = dur ? clock(dur) : "–:––";
    box._clock = { pos: r.position_s, at: Date.now(), running: !r.paused && !box._opt?.stepping && !r.starting, dur, rate: r.speed || 1 };
    if (!box._seeking) paintPosition(box, Math.min(r.position_s, dur || r.position_s));
    paintToggle(box, r.paused);
    f("controls").hidden = !quran;
    const sp = box.querySelector('[data-act="speed"]');
    sp.textContent = speedLabel(r.speed || 1);
    sp.classList.toggle("on", Math.abs((r.speed || 1) - 1) > 0.01);
    f("seekrow").hidden = false;
    f("quick").hidden = false;
    f("resume").hidden = true;
  } else {
    const pl = q.playlist;
    f("source").textContent = pl ? `${pl.name}, ${pl.index + 1} of ${pl.surahs.length}` : "Quran";
    f("title").textContent = q.title;
    f("note").hidden = false;
    f("note").textContent = q.auto
      ? `Paused at ${clock(q.position_s)} for the live broadcast; continues when it ends.`
      : `Paused at ${clock(q.position_s)}.`;
    f("seekrow").hidden = true;
    f("controls").hidden = true;
    f("quick").hidden = true;
    box.querySelector(".pb-chev").hidden = true;
    if (box._open) toggleOpen(box, false);
    f("resume").hidden = false;
    box._hasDur = false;
    f("bar").style.width = "0";
    box._clock = null;
  }
}

/** The live broadcast: masjid name, stop, and its volume behind the chevron. */
function renderLive(s) {
  const f = box._f;
  box.hidden = false;
  box.classList.add("live");
  layout();
  f("source").innerHTML = `<span class="dot live"></span>On the speaker · Live`;
  f("title").textContent = s.station_name ?? s.mount ?? "Live broadcast";
  const notes = [];
  if (s.phase === "connecting") notes.push("Connecting…");
  if (s.phase === "reconnecting") notes.push("Reconnecting…");
  if (s.quran_resume) notes.push(`"${s.quran_resume.title}" continues after the broadcast`);
  else if (s.quran_pending) notes.push(`"${s.quran_pending}" starts when the broadcast ends`);
  f("note").hidden = !notes.length;
  f("note").textContent = notes.join(" · ");
  f("quick").hidden = false;
  box.querySelector('[data-act="toggle"]').hidden = true;
  box.querySelector(".pb-chev").hidden = false;
  box.querySelector(".pb-text").title = "Open Now playing";
  f("resume").hidden = true;
  f("seekrow").hidden = true;
  f("controls").hidden = true;
  f("controw").hidden = true;
  f("volume").hidden = false;
  box._volKey = "volume";
  f("vol").setAttribute("aria-label", "Broadcast volume");
  if (!box._volBusy) {
    f("vol").value = String(s.volume ?? 85);
    paintVolume(s.volume ?? 85);
  }
  box._hasDur = false;
  f("bar").style.width = "0";
  box._clock = null;
}

// ------------------------------------------------------------------ this device

function mountDevice() {
  dev.innerHTML = `${head("on this device")}
    <div class="pb-more" data-f="more" hidden>${seekRow}</div>`;
  const f = (name) => dev.querySelector(`[data-f="${name}"]`);
  dev._f = f;
  dev._open = false;
  dev.hidden = true;
  const el = local.element();
  const seek = f("seek");
  seek.addEventListener("input", () => { dev._seeking = true; paintPosition(dev, Number(seek.value)); });
  seek.addEventListener("change", () => {
    dev._seeking = false;
    if (Number.isFinite(el.duration)) el.currentTime = Number(seek.value);
  });
  dev.addEventListener("click", (e) => {
    const b = e.target.closest("[data-act]");
    if (!b) return;
    if (b.dataset.act === "expand") toggleOpen(dev);
    else if (b.dataset.act === "stop") local.stop();
    else if (b.dataset.act === "toggle") {
      if (el.paused) el.play().catch(() => toast("Tap again to allow audio"));
      else el.pause();
    }
  });
  for (const ev of ["timeupdate", "durationchange", "play", "pause", "waiting", "playing"]) {
    el.addEventListener(ev, () => paintDevice());
  }
}

function renderDevice(current) {
  const rec = current?.kind === "recording";
  dev.hidden = !rec;
  if (!rec && dev._open) toggleOpen(dev, false);
  layout();
  if (!rec) return;
  dev._f("source").textContent = "On this device · Recording";
  dev._f("title").innerHTML = escapeHtml(current.title);
  paintDevice();
}

function paintDevice() {
  if (dev.hidden) return;
  const el = local.element();
  const f = dev._f;
  const dur = Number.isFinite(el.duration) ? el.duration : 0;
  const seek = f("seek");
  seek.max = String(Math.max(1, Math.floor(dur)));
  seek.disabled = !dur;
  dev._hasDur = Boolean(dur);
  f("dur").textContent = dur ? clock(dur) : "–:––";
  if (!dev._seeking) paintPosition(dev, el.currentTime || 0);
  paintToggle(dev, el.paused);
  const loading = !el.paused && el.readyState < 3;
  f("note").hidden = !loading && !el.paused;
  f("note").textContent = loading ? "Loading…" : el.paused ? "Paused" : "";
}
