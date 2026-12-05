// Recording list pieces, used on each masjid's page: rows with "Play on speaker", "Play here"
// (when browser listening is on) and "Download" (through the Pi, under a readable name such as
// "Lakewood Estate Masjid - Zuhr - Sat 5 Dec 2026 12.29.mp3"), the fallback text, and the click
// handler. Whatever plays shows in the player bar at the bottom of every page.

import { api } from "../api.js";
import { emptyState } from "../components.js";
import { runAction, toast } from "../dom.js";
import { duration, escapeHtml, fileSize, shortDate } from "../format.js";
import { getStatus } from "../store.js";
import * as local from "../local.js";
import * as miniplayer from "../miniplayer.js";

function meta(r) {
  const parts = [];
  if (r.salah) parts.push(r.salah);
  // livemasjid titles already contain the date ("Recording Sat, 07 Nov …"); don't repeat it.
  if (r.published && !r.title.includes(r.published)) {
    const d = new Date(r.published);
    parts.push(isNaN(d) ? r.published : `${shortDate(d.getTime())}, ${d.toTimeString().slice(0, 5)}`);
  }
  if (r.duration_s) parts.push(duration(r.duration_s * 1000));
  if (r.size_bytes) parts.push(fileSize(r.size_bytes));
  return parts.join(" · ");
}

const downloadUrl = (mount, id) => escapeHtml(`/api/recordings/download?mount=${encodeURIComponent(mount)}&id=${encodeURIComponent(id)}`);

/** List rows with Download and Play buttons each. */
export function rows(list, limit) {
  const items = limit ? list.items.slice(0, limit) : list.items;
  const here = Boolean(getStatus()?.browser_listening);
  return items.map((r) => `
    <div class="item wrap">
      <div class="grow">
        <div class="item-title truncate">${escapeHtml(r.title)}</div>
        <div class="item-meta truncate">${escapeHtml(meta(r))}</div>
      </div>
      <div class="item-actions">
        <a class="btn small ghost dl" href="${downloadUrl(list.mount, r.id)}" download title="Download (saved with the masjid, salah and date in its name)" aria-label="Download ${escapeHtml(r.title)}"><svg aria-hidden="true"><use href="#i-download"/></svg><span>Download</span></a>
        ${here ? `<button class="btn small ghost" data-play-here="${escapeHtml(r.id)}" data-mount="${escapeHtml(list.mount)}">Play here</button>` : ""}
        <button class="btn small" data-play-recording="${escapeHtml(r.id)}" data-mount="${escapeHtml(list.mount)}">Play on speaker</button>
      </div>
    </div>`).join("");
}

/** Fallback text for a non-ok list. */
export function fallback(list) {
  const msg = list?.message || "Recordings are unavailable right now.";
  return emptyState(msg, { small: true });
}

/** Handle a click on any "Play on speaker" button (event delegation). */
export function onPlayClick(e) {
  const here = e.target.closest("[data-play-here]");
  if (here) {
    runAction(here, () => local.playRecording(here.dataset.mount, here.dataset.playHere));
    return;
  }
  const btn = e.target.closest("[data-play-recording]");
  if (!btn) return;
  // Show it in the player card at once; the Pi confirms (or the card goes back) moments later.
  const title = btn.closest(".item")?.querySelector(".item-title")?.textContent ?? "Recording";
  miniplayer.starting(title, "recording");
  api("recordings/play", { mount: btn.dataset.mount, id: btn.dataset.playRecording })
    .catch((err) => { miniplayer.cancelStarting(); toast(err.message); });
}
