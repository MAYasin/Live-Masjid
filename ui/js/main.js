// Entry point: routing, connection indicator, login, and view wiring.

import { api, setUnauthorizedHandler } from "./api.js";
import { $, $$, closeModal, initModals, openModal } from "./dom.js";
import * as install from "./install.js";
import * as local from "./local.js";
import * as miniplayer from "./miniplayer.js";
import * as store from "./store.js";
import * as historyView from "./views/history.js";
import * as masjid from "./views/masjid.js";
import * as masjids from "./views/masjids.js";
import * as now from "./views/now.js";
import * as playback from "./views/playback.js";
import * as quran from "./views/quran.js";
import * as security from "./views/security.js";
import * as settings from "./views/settings.js";
import * as speaker from "./views/speaker.js";
import * as system from "./views/system.js";
import * as updates from "./views/updates.js";

/** Every page. `section` is the navigation item that stays highlighted on it. */
const VIEWS = {
  now: { title: "Now playing", module: now },
  masjids: { title: "Masjids", module: masjids },
  quran: { title: "Quran", module: quran },
  history: { title: "History", module: historyView },
  settings: { title: "Settings", module: settings },
  speaker: { title: "Speaker", module: speaker, section: "settings" },
  playback: { title: "Playback", module: playback, section: "settings" },
  system: { title: "Device & app", module: system, section: "settings" },
  updates: { title: "Updates", module: updates, section: "settings" },
  security: { title: "Password", module: security, section: "settings" },
  masjid: { title: "Masjid", module: masjid, section: "masjids" },
};

function go(route) {
  // Routes look like "masjids" or "masjid/lakewood/recordings" (view + optional argument).
  const [first, ...rest] = String(route ?? "").split("/");
  const arg = rest.join("/");
  const name = first === "recordings" ? "masjid" : first; // old links
  const view = VIEWS[name] ? name : "now";
  const hash = arg ? `${view}/${arg}` : view;
  const section = VIEWS[view].section ?? view;
  for (const b of $$("[data-view]")) b.classList.toggle("active", b.dataset.view === section);
  for (const s of $$(".view")) s.classList.toggle("active", s.id === `view-${view}`);
  $("#page-title").textContent = VIEWS[view].title;
  document.body.dataset.page = view; // not data-view: that attribute means "navigate on click"
  miniplayer.refresh();
  window.scrollTo(0, 0);
  if (location.hash !== `#${hash}`) history.pushState(null, "", `#${hash}`);
  VIEWS[view].module.show(arg);
}

function initNavigation() {
  document.addEventListener("click", (e) => {
    const target = e.target.closest("[data-view], [data-go]");
    if (target) go(target.dataset.view ?? target.dataset.go);
  });
  window.addEventListener("hashchange", () => go(location.hash.slice(1)));
}

function initConnectionIndicator() {
  store.onConnection((connected) => {
    $("#conn-dot").className = `dot ${connected ? "ok" : "err"}`;
    $("#conn-text").textContent = connected ? "Connected" : "Offline";
    $("#offline").hidden = connected;
  });
  store.subscribe((s) => { $("#version").textContent = `Version ${s.version}`; });
}

function initLogin() {
  setUnauthorizedHandler(() => openModal("login-modal", "#login-password"));
  $("#login-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    $("#login-error").textContent = "";
    try {
      await api("login", { password: $("#login-password").value });
      closeModal("login-modal");
      boot();
    } catch (err) {
      $("#login-error").textContent = err.message;
    }
  });
}

let started = false;

async function boot() {
  try {
    await store.start();
  } catch {
    return; // login modal or offline notice is already showing
  }
  if (!started) {
    started = true;
    miniplayer.init(go);
    for (const { module } of Object.values(VIEWS)) module.init(go);
  }
  go(location.hash.slice(1));
}

initModals();
local.init();
initNavigation();
install.init();
initConnectionIndicator();
initLogin();
boot();
