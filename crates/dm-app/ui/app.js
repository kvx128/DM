"use strict";

// ---------------------------------------------------------------------------
// Backend: the Tauri app, or sample data when the page is opened on its own.
// ---------------------------------------------------------------------------

const tauri = window.__TAURI__;
// dm's own server marks the page when it serves it (remote control): the page then calls
// dm over HTTP. Opened any other way, it shows sample data.
const remote = !tauri && document.querySelector('meta[name="dm-remote"]')?.content === "1";
const call = tauri ? (cmd, args) => tauri.core.invoke(cmd, args) : remote ? remoteBackend() : previewBackend();
// dm's own app on a phone (Android), which hides what it can't do there (torrents, the tray,
// the clipboard, a scanner). The sample page plays it with ?phone-app in its address.
const phoneApp = tauri ? /Android/i.test(navigator.userAgent) : !remote && /[?&]phone-app\b/.test(location.search);
if (phoneApp) document.documentElement.classList.add("phone-app");
// A phone's screen (the app, or the remote-control page in a phone's browser): the list is
// cards, the details a sheet, and the sidebar a panel (styles.css).
const phone = matchMedia("(max-width: 600px)");

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

const $ = (id) => document.getElementById(id);

function fmtBytes(b) {
  if (b === null || b === undefined) return "–";
  const u = [N_("{n} B"), N_("{n} KiB"), N_("{n} MiB"), N_("{n} GiB"), N_("{n} TiB")];
  let v = b, i = 0;
  while (v >= 1024 && i < u.length - 1) { v /= 1024; i++; }
  return i === 0 ? t(u[0], { n: b }) : t(u[i], { n: num(v, v >= 100 ? 0 : 1) });
}

/** A percentage, its sign where the language puts it. */
const pctText = (v) => t("{percent}%", { percent: v });

// Too slow to show as a speed (fmtBps shows "–"): test this, not the text.
const noSpeed = (bps) => !bps || bps < 500;

function fmtBps(bps) {
  if (noSpeed(bps)) return "–";
  if (bps >= 1e9) return t("{n} Gbit/s", { n: num(bps / 1e9, 2) });
  if (bps >= 1e6) return t("{n} Mbit/s", { n: num(bps / 1e6, 1) });
  return t("{n} kbit/s", { n: Math.round(bps / 1e3) });
}

function fmtSecs(s) {
  if (s === null || s === undefined || !isFinite(s)) return "–";
  if (s < 1) return t("<1 s");
  if (s < 60) return t("{s} s", { s: Math.round(s) });
  if (s < 3600) return t("{m} min {s} s", { m: Math.floor(s / 60), s: String(Math.round(s % 60)).padStart(2, "0") });
  if (s < 86400) return t("{h} h {m} min", { h: Math.floor(s / 3600), m: Math.round((s % 3600) / 60) });
  return t("{d} d {h} h", { d: Math.floor(s / 86400), h: Math.round((s % 86400) / 3600) });
}

function fmtWhen(unix) {
  if (!unix) return "–";
  const d = new Date(unix * 1000), now = new Date();
  const time = d.toLocaleTimeString(dateLocale(), { hour: "2-digit", minute: "2-digit" });
  if (d.toDateString() === now.toDateString()) return time;
  return t("{date} {time}", { date: d.toLocaleDateString(dateLocale(), { day: "numeric", month: "short" }), time });
}

function hostOf(url) {
  try { return new URL(url).host; } catch { return url; }
}

function fileNameOf(url) {
  try {
    const u = new URL(url);
    if (!/^(https?|s?ftp):$/.test(u.protocol)) return null;
    const last = decodeURIComponent(u.pathname.split("/").pop() || "");
    return last || u.host;
  } catch { return null; }
}

function el(tag, cls, text) {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  if (text !== undefined && text !== null) e.textContent = text;
  return e;
}

function setText(e, t) { if (e.textContent !== t) e.textContent = t; }

// Each network keeps its colour for as long as the app is open.
const palette = ["#1d9bb5", "#7c5ce6", "#e08a1e", "#e0456b", "#2fa45a", "#5a7fa6"];
const colours = new Map();
function colourOf(name) {
  if (!colours.has(name)) colours.set(name, palette[colours.size % palette.length]);
  return colours.get(name);
}

// The names are ids (Rust sends them, prefs keep them); catLabel shows one.
const CATEGORIES = [
  [N_("Video"), "🎬"], [N_("Music"), "🎵"], [N_("Documents"), "📄"], [N_("Compressed"), "🗜️"],
  [N_("Programs"), "💿"], [N_("Disk images"), "💽"], [N_("Pictures"), "🖼️"], [N_("Other"), "📦"],
];
const catIcon = (c) => (CATEGORIES.find((x) => x[0] === c) || [0, "📦"])[1];
const catLabel = (c) => t(c);

function categoryOf(name) {
  const ext = (name.split(".").pop() || "").toLowerCase();
  const m = {
    Video: "mp4 mkv avi mov webm wmv flv m4v mpg mpeg ts",
    Music: "mp3 flac wav aac ogg m4a opus wma",
    Documents: "pdf doc docx xls xlsx ppt pptx txt epub odt csv md",
    Compressed: "zip rar 7z tar gz xz bz2 zst tgz",
    Programs: "exe msi msix appx dmg pkg deb rpm apk appimage",
    "Disk images": "iso img vhd vhdx qcow2 vmdk",
    Pictures: "jpg jpeg png gif webp svg bmp tiff heic",
  };
  for (const [k, v] of Object.entries(m)) if (v.split(" ").includes(ext)) return k;
  return "Other"; // i18n: literal (a category's id: catLabel shows it)
}

let toastTimer;
function toast(msg) {
  const t = $("toast");
  t.textContent = msg;
  t.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => (t.hidden = true), 3200);
}

const prefs = Object.assign(
  { sort: "added", dir: -1, filter: "all", kind: null, cat: null, tab: "general", detailsH: 260 },
  JSON.parse(localStorage.getItem("dm-prefs") || "{}"),
);
const savePrefs = () => localStorage.setItem("dm-prefs", JSON.stringify(prefs));

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

let view = { jobs: [], networks: [], max_active: 1, folder: "", bps: 0 };
const selected = new Set();
let focusId = null;
let anchorId = null; // for shift-click ranges
let visible = [];    // jobs shown, in order

const stateOf = (j) => (j.kind === "torrent" && j.state === "done" && j.seeding ? "seeding" : j.state);
// Pause also stops a finished torrent sharing; resume shares again while it is below its ratio.
const pausable = (j) => j.state === "running" || j.state === "queued" || stateOf(j) === "seeding" || !!j.retry;
const resumable = (j) => j.state === "paused" || j.state === "failed" || wantsSharing(j);
// A finished torrent below its ratio and within its time limit, not sharing now.
const wantsSharing = (j) => j.kind === "torrent" && j.state === "done" && !j.seeding && j.seed_ratio > 0 &&
  (j.ratio ?? 0) < j.seed_ratio && (j.seed_time == null || (j.seeded_secs ?? 0) < j.seed_time);
// Minutes typed in a field, as seconds (null: empty, no limit).
const minutesField = (id) => { const v = $(id).value.trim(); return v === "" ? null : Math.round(Number(v) * 60); };
const shareRule = (j) => j.seed_ratio
  ? (j.seed_time
    ? t("shares until ratio {ratio} or for {time}", { ratio: numAsIs(j.seed_ratio), time: fmtSecs(j.seed_time) })
    : t("shares until ratio {ratio}", { ratio: numAsIs(j.seed_ratio) }))
  : t("doesn't share once finished");
// Shown with t().
const STATE_LABEL = {
  queued: N_("Queued"), running: N_("Downloading"), paused: N_("Paused"), done: N_("Finished"), failed: N_("Failed"), seeding: N_("Seeding"),
};

// Labels shown with t(): groups of downloads, apart from one download's state.
const FILTERS = [
  ["all", NC_("filter", "All"), "≡", () => true],
  ["running", NC_("filter", "Downloading"), "↓", (j) => j.state === "running" || j.state === "queued"],
  ["paused", NC_("filter", "Paused"), "⏸", (j) => j.state === "paused"],
  ["done", NC_("filter", "Finished"), "✓", (j) => j.state === "done"],
  ["seeding", NC_("filter", "Seeding"), "↑", (j) => stateOf(j) === "seeding"],
  ["failed", NC_("filter", "Failed"), "!", (j) => j.state === "failed"],
];
const KINDS = [["http", N_("Web downloads"), "🌐"], ["torrent", N_("Torrents"), "🧲"]];

function matches(j) {
  const f = FILTERS.find((x) => x[0] === prefs.filter) || FILTERS[0];
  if (!f[3](j)) return false;
  if (prefs.kind && j.kind !== prefs.kind) return false;
  if (prefs.cat && j.category !== prefs.cat) return false;
  if (prefs.tag && !(j.tags || []).some((t) => sameTag(t, prefs.tag))) return false;
  const q = $("search").value.trim().toLowerCase();
  if (q && !(j.name.toLowerCase().includes(q) || (j.url || "").toLowerCase().includes(q) || (j.tags || []).some((t) => t.toLowerCase().includes(q)))) return false;
  return true;
}

// ---------------------------------------------------------------------------
// Sidebar
// ---------------------------------------------------------------------------

function filterItem(list, key, label, icon, count, on, onClick) {
  let li = list.querySelector(`[data-key="${CSS.escape(key)}"]`);
  if (!li) {
    li = el("li");
    li.dataset.key = key;
    li.append(el("span", "ico", icon), el("span", "lbl", label), el("span", "count"));
    li.addEventListener("click", onClick);
    list.append(li);
  }
  li.classList.toggle("on", on);
  li.classList.toggle("empty-filter", count === 0 && !on);
  setText(li.querySelector(".count"), count ? String(count) : "");
}

const sameTag = (a, b) => a.toLowerCase() === b.toLowerCase();

// Every tag in use, once each (in its spelling), in order.
function allTags() {
  const out = [];
  for (const j of view.jobs) for (const t of j.tags || []) if (!out.some((o) => sameTag(o, t))) out.push(t);
  return out.sort((a, b) => a.toLowerCase().localeCompare(b.toLowerCase()));
}

function renderSidebar() {
  const jobs = view.jobs;
  for (const [key, label, icon, test] of FILTERS) {
    filterItem($("f-state"), key, t(label), icon, jobs.filter(test).length, prefs.filter === key, () => {
      prefs.filter = key; savePrefs(); render();
    });
  }
  for (const [key, label, icon] of KINDS) {
    filterItem($("f-kind"), key, t(label), icon, jobs.filter((j) => j.kind === key).length, prefs.kind === key, () => {
      prefs.kind = prefs.kind === key ? null : key; savePrefs(); render();
    });
  }
  for (const [key, icon] of CATEGORIES) {
    filterItem($("f-cat"), key, catLabel(key), icon, jobs.filter((j) => j.category === key).length, prefs.cat === key, () => {
      prefs.cat = prefs.cat === key ? null : key; savePrefs(); render();
    });
  }
  const tags = allTags();
  if (prefs.tag && !tags.some((t) => sameTag(t, prefs.tag))) { prefs.tag = null; savePrefs(); }
  $("tags-group").hidden = !tags.length;
  const list = $("f-tag");
  for (const li of [...list.children]) if (!tags.includes(li.dataset.key)) li.remove();
  for (const t of tags) {
    filterItem(list, t, t, "🏷", jobs.filter((j) => (j.tags || []).some((x) => sameTag(x, t))).length, !!prefs.tag && sameTag(prefs.tag, t), () => {
      prefs.tag = prefs.tag && sameTag(prefs.tag, t) ? null : t; savePrefs(); render();
    });
    const li = list.querySelector(`[data-key="${CSS.escape(t)}"]`);
    li.oncontextmenu = (e) => { e.preventDefault(); openTagEdit(t); };
  }
  // In order, as tags come and go.
  for (const t of tags) list.append(list.querySelector(`[data-key="${CSS.escape(t)}"]`));
}

function openTagEdit(tag) {
  $("tag-name").value = tag;
  $("tag-error").hidden = true;
  $("dlg-tag").dataset.tag = tag;
  $("dlg-tag").showModal();
  $("tag-name").select();
}

async function renameTag(to) {
  try {
    await call("rename_tag", { from: $("dlg-tag").dataset.tag, to });
    if (prefs.tag && sameTag(prefs.tag, $("dlg-tag").dataset.tag)) { prefs.tag = to; savePrefs(); }
    $("dlg-tag").close();
    refresh();
  } catch (e) { showErr("tag-error", String(e)); }
}
$("tag-form").addEventListener("submit", (e) => { e.preventDefault(); renameTag($("tag-name").value); });
$("tag-remove").addEventListener("click", () => renameTag(null));

// The tags of the selected downloads: ticked if all have one, half-ticked if some do.
function openTags(js) {
  const box = $("tags-list");
  box.replaceChildren();
  for (const t of allTags()) {
    const n = js.filter((j) => (j.tags || []).some((x) => sameTag(x, t))).length;
    const l = el("label", "check");
    const c = el("input");
    c.type = "checkbox";
    c.dataset.tag = t;
    c.checked = n === js.length;
    c.indeterminate = n > 0 && n < js.length;
    l.append(c, ` ${t}`);
    box.append(l);
  }
  if (!box.children.length) box.append(el("span", "muted small", t("No tags yet.")));
  setText($("tags-title"), js.length === 1 ? t("Tags of {name}", { name: js[0].name }) : tn(js.length, "Tags of {n} downloads", "Tags of {n} downloads"));
  $("tags-new").value = "";
  $("tags-error").hidden = true;
  $("dlg-tags").ids = js.map((j) => j.id);
  $("dlg-tags").showModal();
}

$("tags-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const add = [], remove = [];
  for (const c of $("tags-list").querySelectorAll("input")) {
    if (c.indeterminate) continue;
    (c.checked ? add : remove).push(c.dataset.tag);
  }
  for (const t of $("tags-new").value.split(",")) if (t.trim()) add.push(t.trim());
  try {
    await call("set_tags", { ids: $("dlg-tags").ids, add, remove });
    $("dlg-tags").close();
    refresh();
  } catch (err) { showErr("tags-error", String(err)); }
});

// ---------------------------------------------------------------------------
// Networks
// ---------------------------------------------------------------------------

// "x of y" for each cap period, a whole sentence each (shown with t()).
const CAP_USED = { day: N_("{used} of {limit} today"), month: N_("{used} of {limit} this month") };

function fmtDay(ymd) {
  const [y, m, d] = ymd.split("-").map(Number);
  return new Date(y, m - 1, d).toLocaleDateString(dateLocale(), { day: "numeric", month: "short" });
}

// A network card's data-cap line: a bar and "x of y this month", or a link to set one.
function renderCap(card, n) {
  const box = card.querySelector(".net-cap");
  const cap = n.cap;
  box.classList.toggle("reached", !!cap?.reached);
  card.querySelector(".cap-bar").hidden = !cap;
  setText(card.querySelector(".cap-edit"), cap ? t("Edit") : t("Set data cap"));
  if (!cap) { setText(card.querySelector(".cap-text"), ""); return; }
  card.querySelector(".cap-bar i").style.width = `${Math.min(100, (cap.used * 100) / Math.max(1, cap.stop_at))}%`;
  const resets = cap.resets ? ` · ${t("resets {date}", { date: fmtDay(cap.resets) })}` : "";
  setText(card.querySelector(".cap-text"), cap.reached
    ? t("Cap reached") + resets
    : t(CAP_USED[cap.period.every] || N_("{used} of {limit}"), { used: fmtBytes(cap.used), limit: fmtBytes(cap.limit) }) + resets);
  box.title = cap.reached
    ? t("dm stopped using {network} at {used} ({percent}% of the {limit} cap)", { network: n.name, used: fmtBytes(cap.used), limit: fmtBytes(cap.limit), percent: cap.stop_percent })
    : t("dm stops at {stop} ({percent}% of the cap)", { stop: fmtBytes(cap.stop_at), percent: cap.stop_percent });
}

let capFor = null;

function openCap(name) {
  capFor = name;
  const n = view.networks.find((x) => x.name === name);
  const cap = n?.cap;
  $("cap-error").hidden = true;
  setText($("cap-title"), t("Data cap: {name}", { name }));
  const GiB = 1073741824, MiB = 1048576;
  const limit = cap?.limit ?? GiB;
  const unit = limit % GiB === 0 || limit >= GiB ? GiB : MiB;
  $("cap-unit").value = String(unit);
  $("cap-amount").value = String(+(limit / unit).toFixed(2));
  $("cap-period").value = cap?.period.every ?? (n?.mobile || n?.metered ? "day" : "month");
  $("cap-day").value = String(cap?.period.from_day ?? 1);
  $("cap-remove").hidden = !cap;
  $("cap-reset").hidden = !cap;
  setText($("cap-note"), cap
    ? (cap.resets
      ? t("Used so far: {used}, counted again from {day}.", { used: fmtBytes(cap.used), day: fmtDay(cap.resets) })
      : t("Used so far: {used}.", { used: fmtBytes(cap.used) }))
    : t("A new cap counts from now."));
  syncCapDay();
  $("dlg-cap").showModal();
}

function syncCapDay() { $("cap-day-field").hidden = $("cap-period").value !== "month"; }
$("cap-period").addEventListener("change", syncCapDay);

function capPeriod() {
  const every = $("cap-period").value;
  return every === "month" ? { every, from_day: Number($("cap-day").value) } : { every };
}

$("cap-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const limit = Math.round(Number($("cap-amount").value) * Number($("cap-unit").value));
  try {
    await call("set_cap", { name: capFor, limit, period: capPeriod() });
    $("dlg-cap").close();
    refresh();
  } catch (err) { showErr("cap-error", String(err)); }
});

$("cap-remove").addEventListener("click", async () => {
  await call("set_cap", { name: capFor, limit: null, period: { every: "never" } });
  $("dlg-cap").close();
  refresh();
});

$("cap-reset").addEventListener("click", async () => {
  if (await confirmBox(t("Reset {name}'s count?", { name: capFor }), t("Its data cap counts from zero again."), t("Reset"))) {
    await call("reset_cap", { name: capFor });
    $("dlg-cap").close();
    refresh();
  }
});

const netCards = new Map();

// Why a network can't be used, as dm's Rust side says (links.rs, android.rs, manager.rs).
const NET_REASONS = new Set([N_("down"), N_("no IPv4 address"), N_("no gateway (no internet route)"), N_("not connected"),
  N_("no internet (Android hasn't confirmed it)")]);
const netReason = (r) => (r && NET_REASONS.has(r) ? t(r) : r);

function renderNetworks() {
  const nets = view.networks;
  const shown = nets.filter((n) => n.usable || n.used > 0 || n.cap);
  const others = nets.filter((n) => !n.usable && n.used === 0 && !n.cap);
  const box = $("nets");
  const keep = new Set();
  shown.forEach((n, i) => {
    keep.add(n.name);
    let c = netCards.get(n.name);
    if (!c) {
      c = el("div", "net");
      c.innerHTML = `<div class="net-top"><span class="net-name"></span><span class="net-badge" hidden></span>
        <label class="switch"><input type="checkbox"><span></span></label></div>
        <div class="net-line"><span class="net-speed"></span><span class="net-conns"></span></div>
        <div class="net-line"><span class="net-ip"></span><span class="net-used"></span></div>
        <div class="net-cap"><div class="cap-bar" hidden><i></i></div>
          <div class="cap-row"><span class="cap-text"></span><button type="button" class="link cap-edit"></button></div></div>`;
      c.querySelector(".switch").title = t("Use this network for downloads");
      c.querySelector("input").addEventListener("change", (e) => {
        call("set_network", { name: n.name, on: e.target.checked }).then(refresh);
      });
      c.querySelector(".cap-edit").addEventListener("click", () => openCap(n.name));
      netCards.set(n.name, c);
    }
    c.style.setProperty("--c", colourOf(n.name));
    c.classList.toggle("off", !n.on || !n.usable);
    setText(c.querySelector(".net-name"), n.name);
    c.querySelector(".net-name").title = n.name;
    const badge = c.querySelector(".net-badge");
    badge.hidden = !n.mobile && !n.metered;
    setText(badge, n.mobile ? t("mobile") : t("metered"));
    badge.title = view.torrent_metered
      ? (n.mobile ? t("Looks like a phone or mobile connection: torrents only download over it") : t("The system says it's metered: torrents only download over it, and extra work doesn't use it"))
      : (n.mobile ? t("Looks like a phone or mobile connection: torrents don't use it") : t("The system says it's metered: torrents and extra work don't use it"));
    c.querySelector("input").checked = n.on;
    c.querySelector("input").disabled = !n.usable && !n.on;
    setText(c.querySelector(".net-speed"), n.usable ? (n.on ? (n.bps > 500 ? fmtBps(n.bps) : t("idle")) : t("off")) : (netReason(n.reason) || t("not connected")));
    setText(c.querySelector(".net-conns"), n.connections ? tn(n.connections, "{n} conn", "{n} conn") : "");
    setText(c.querySelector(".net-ip"), n.ip || "");
    setText(c.querySelector(".net-used"), t("{size} used", { size: fmtBytes(n.used) }));
    renderCap(c, n);
    if (box.children[i] !== c) box.insertBefore(c, box.children[i] || null);
  });
  for (const [name, c] of netCards) if (!keep.has(name)) { c.remove(); netCards.delete(name); }

  const det = $("unusable");
  det.hidden = others.length === 0;
  setText($("unusable-summary"), tn(others.length, "{n} other interface can't be used", "{n} other interfaces can't be used"));
  const list = $("unusable-list");
  const text = others.map((n) => `${n.name}: ${n.reason}`).join("\n");
  if (list.dataset.text !== text) {
    list.dataset.text = text;
    list.replaceChildren(...others.map((n) => el("li", null, t("{name}: {reason}", { name: n.name, reason: netReason(n.reason) }))));
  }
}

// ---------------------------------------------------------------------------
// Downloads table
// ---------------------------------------------------------------------------

const COLUMNS = [
  { key: "queue", label: N_("#"), width: "38px", cls: "num", sort: (j) => j.queue ?? Infinity, title: N_("Place in the queue: the first waiting download starts first") },
  { key: "name", label: N_("Name"), width: "", sort: (j) => j.name.toLowerCase() },
  { key: "size", label: N_("Size"), width: "86px", cls: "num", sort: (j) => j.total ?? -1 },
  { key: "progress", label: N_("Progress"), width: "150px", sort: (j) => (j.total ? j.done / j.total : 0) },
  { key: "status", label: N_("Status"), width: "130px", sort: (j) => stateOf(j) },
  { key: "down", label: N_("Down"), width: "92px", cls: "num", sort: (j) => j.bps },
  { key: "up", label: N_("Up"), width: "84px", cls: "num", sort: (j) => j.up_bps || 0 },
  { key: "eta", label: N_("Time left"), width: "92px", cls: "num", sort: (j) => j.eta ?? Infinity },
  { key: "nets", label: N_("Networks"), width: "78px", sort: (j) => (j.nets || []).filter((n) => n.bps > 500).length },
  { key: "added", label: N_("Added"), width: "96px", cls: "num", sort: (j) => j.added || 0 },
];

function buildHead() {
  const row = $("thead-row");
  const cols = COLUMNS.map((c) => {
    const th = el("th", `${c.cls || ""} c-${c.key}`);
    if (c.key !== "name") th.style.width = c.width;
    th.dataset.key = c.key;
    if (c.title) th.title = t(c.title);
    th.append(el("span", null, t(c.label)), el("span", "dir"));
    th.addEventListener("click", () => {
      if (prefs.sort === c.key) prefs.dir = -prefs.dir;
      else { prefs.sort = c.key; prefs.dir = ["name", "status", "queue"].includes(c.key) ? 1 : -1; }
      savePrefs();
      render();
    });
    return th;
  });
  row.replaceChildren(...cols);
  $("sort-by").replaceChildren(...COLUMNS.map((c) => {
    const o = el("option", null, t(c.key === "queue" ? N_("Place in the queue") : c.label));
    o.value = c.key;
    return o;
  }));
  // Narrow windows drop the least useful columns first, until the name has room.
  new ResizeObserver(([e]) => fitColumns(e.contentRect.width)).observe($("table-wrap"));
}

// The columns a narrow table drops, least useful first, and the room the name keeps.
const DROP_ORDER = ["added", "up", "nets", "eta", "size", "down", "queue"];
const NAME_ROOM = 160;

/** Hide columns, in DROP_ORDER, until those left leave the name NAME_ROOM pixels. */
function fitColumns(width) {
  const jobs = $("jobs");
  const fixed = (key) => {
    const c = COLUMNS.find((x) => x.key === key);
    return parseInt(c.width, 10); // the cells are border-box: padding included
  };
  let need = COLUMNS.filter((c) => c.key !== "name").reduce((n, c) => n + fixed(c.key), 0) + NAME_ROOM;
  for (const key of DROP_ORDER) {
    // A phone's cards choose their own cells (styles.css).
    const hide = !phone.matches && need > width;
    jobs.classList.toggle(`hide-${key}`, hide);
    if (hide) need -= fixed(key);
  }
}

function progressBar(j, big) {
  const bar = el("div", "bar");
  bar.append(el("span", "pct"));
  return bar;
}

function updateBar(bar, j) {
  const total = j.total || 0;
  // A stream's size isn't known until the end: its segments count instead.
  const parts = !total && j.parts && j.parts[1] ? j.parts : null;
  const pct = total ? Math.min(100, (j.done / total) * 100) : parts ? (100 * parts[0]) / parts[1] : (j.state === "done" ? 100 : 0);
  // Coloured by how much each network brought in.
  const nets = (j.nets || []).filter((n) => n.bytes > 0);
  const sum = nets.reduce((a, n) => a + n.bytes, 0);
  const key = nets.map((n) => n.name).join("|");
  if (bar.dataset.key !== key) {
    bar.dataset.key = key;
    bar.querySelectorAll(".seg").forEach((s) => s.remove());
    const segs = nets.length ? nets : [{ name: "", bytes: 1 }];
    for (const n of segs) {
      const s = el("div", "seg");
      s.style.background = n.name ? colourOf(n.name) : "var(--accent)";
      s.title = n.name;
      bar.insertBefore(s, bar.querySelector(".pct"));
    }
  }
  const segs = bar.querySelectorAll(".seg");
  if (nets.length) nets.forEach((n, i) => (segs[i].style.width = `${(pct * n.bytes) / sum}%`));
  else segs[0].style.width = `${pct}%`;
  bar.classList.toggle("done", j.state === "done");
  setText(bar.querySelector(".pct"), total || parts ? pctText(pct >= 99.95 || j.state === "done" ? 100 : num(pct, 1)) : (j.state === "done" ? pctText(100) : ""));
}

/** A finished download's virus scan and unpacking, in a few words. */
function afterText(a) {
  if (a.step === "scanning") return t("Scanning for viruses…");
  if (a.step === "unpacking") return a.progress != null ? t("Unpacking {percent}%", { percent: Math.floor(a.progress * 100) }) : t("Unpacking…");
  if (a.scan && !a.scan.clean) {
    return a.scan.detail
      ? t("⚠ {scanner} flagged it: {detail}", { scanner: a.scan.by, detail: a.scan.detail })
      : t("⚠ {scanner} flagged it", { scanner: a.scan.by });
  }
  if (a.error) return t("Done · {error}", { error: a.error });
  if (a.unpacked) {
    if (a.scan) {
      return a.unpacked.deleted
        ? t("Done · unpacked, archive deleted, no threats found by {scanner}", { scanner: a.scan.by })
        : t("Done · unpacked, no threats found by {scanner}", { scanner: a.scan.by });
    }
    return a.unpacked.deleted ? t("Done · unpacked, archive deleted") : t("Done · unpacked");
  }
  if (a.scan) return t("Done · no threats found by {scanner}", { scanner: a.scan.by });
  return null;
}

const ARCHIVE = /\.(zip|7z|rar|tar|tgz|tbz2?|txz|tzst|gz|bz2|xz|zst)$/i;
// As dm unpacks them: of a split RAR, only the first part ("x.part1.rar").
const isArchive = (n) => {
  if (!ARCHIVE.test(n)) return false;
  const m = /\.part(\d+)\.rar$/i.exec(n);
  return !m || m[1].replace(/^0+/, "") === "1";
};

function statusText(j) {
  const s = stateOf(j);
  if (j.state === "failed" && j.retry) {
    const secs = Math.max(1, Math.ceil(j.retry.in_secs));
    const wait = secs >= 60 ? t("{m} min", { m: Math.ceil(secs / 60) }) : t("{s} s", { s: secs });
    const tries = { wait, attempt: j.retry.next, attempts: j.retry.of };
    return j.error
      ? t("Trying again in {wait} (try {attempt} of {attempts}): {error}", { ...tries, error: j.error })
      : t("Trying again in {wait} (try {attempt} of {attempts})", tries);
  }
  if (j.state === "failed") return j.error ? t("Failed: {error}", { error: j.error }) : t("Failed");
  if (j.moving) return t("Moving files…");
  if (j.move_error && j.state !== "running") return t("Not moved: {error}", { error: j.move_error });
  if (j.state === "queued" && j.error) return j.error;
  if (j.state === "running" && j.kind === "torrent" && j.checking) return t("Checking files already on disk…");
  if (j.state === "running" && j.kind === "torrent" && j.peers) return tn(j.peers.connected, "Downloading ({n} peers)", "Downloading ({n} peers)");
  if (s === "seeding" && j.ratio !== undefined) return t("Seeding · ratio {ratio}", { ratio: num(j.ratio, 2) });
  if (j.state === "running" && j.limit) return t("Downloading · at most {limit} KiB/s", { limit: Math.round(j.limit / 1024) });
  if (j.state === "running" && j.parts) return t("Downloading · segment {segment} of {segments}", { segment: j.parts[0], segments: j.parts[1] });
  if (j.state === "done" && j.after) { const after = afterText(j.after); if (after) return after; }
  if (j.state === "done" && j.note) return t("Done · {note}", { note: j.note });
  return STATE_LABEL[s] ? t(STATE_LABEL[s]) : s;
}

const rows = new Map();

function makeRow(j) {
  const tr = el("tr");
  tr.dataset.id = j.id;
  tr.innerHTML = `<td class="num c-queue"></td><td class="c-name"><div class="name-cell"><span class="cat"></span><span class="nm"></span><span class="tag" hidden></span><span class="chips"></span></div></td>
    <td class="num c-size"></td><td class="c-progress"></td><td class="c-status"><span class="status"><span class="dot"></span><span class="st"></span></span></td>
    <td class="num c-down"></td><td class="num c-up"></td><td class="num c-eta"></td><td class="c-nets"><span class="netdots"></span></td><td class="num c-added"></td>`;
  tr.querySelector(".c-progress").append(progressBar(j));
  tr.addEventListener("mousedown", (e) => onRowClick(e, j.id));
  tr.addEventListener("dblclick", () => onRowDouble(j.id));
  tr.addEventListener("contextmenu", (e) => {
    e.preventDefault();
    if (!selected.has(j.id)) {
      if (!picking) selected.clear();
      selected.add(j.id); focusId = j.id; anchorId = j.id; render();
    }
    openMenu(e.clientX, e.clientY);
  });
  return tr;
}

function updateRow(tr, j) {
  const s = stateOf(j);
  tr.classList.toggle("sel", selected.has(j.id));
  setText(tr.querySelector(".cat"), j.kind === "torrent" ? "🧲" : catIcon(j.category));
  setText(tr.querySelector(".nm"), j.name);
  tr.querySelector(".nm").title = `${j.name}\n${j.url || ""}`;
  tr.querySelector(".tag").hidden = j.kind !== "torrent" && j.kind !== "stream";
  setText(tr.querySelector(".tag"), j.kind === "torrent" ? t("torrent") : j.kind === "stream" ? t("stream") : j.kind);
  const chips = tr.querySelector(".chips"), tagKey = (j.tags || []).join("\n");
  if (chips.dataset.key !== tagKey) {
    chips.dataset.key = tagKey;
    chips.replaceChildren(...(j.tags || []).map((t) => el("span", "chip", t)));
  }
  setText(tr.querySelector(".c-size"), j.total ? fmtBytes(j.total) : "–");
  updateBar(tr.querySelector(".bar"), j);
  const st = tr.querySelector(".status");
  st.className = `status st-${j.retry ? "retrying" : s}`;
  const text = statusText(j);
  setText(st.querySelector(".st"), text);
  tr.querySelector(".c-status").title = text;
  setText(tr.querySelector(".c-down"), j.state === "running" ? fmtBps(j.bps) : "");
  setText(tr.querySelector(".c-up"), j.up_bps ? fmtBps(j.up_bps) : "");
  setText(tr.querySelector(".c-eta"), j.state === "running" && j.eta ? fmtSecs(j.eta) : "");
  const dots = tr.querySelector(".netdots");
  const active = (j.nets || []).filter((n) => n.bps > 500);
  const key = active.map((n) => n.name).join("|");
  if (dots.dataset.key !== key) {
    dots.dataset.key = key;
    dots.replaceChildren(...active.map((n) => { const i = el("i"); i.style.background = colourOf(n.name); i.title = n.name; return i; }));
  }
  tr.querySelector(".c-nets").title = active.map((n) => `${n.name}: ${fmtBps(n.bps)}`).join("\n");
  setText(tr.querySelector(".c-added"), fmtWhen(j.added));
  setText(tr.querySelector(".c-queue"), j.queue ? String(j.queue) : "");
}

function renderTable() {
  const col = COLUMNS.find((c) => c.key === prefs.sort) || COLUMNS[COLUMNS.length - 1];
  visible = view.jobs.filter(matches).sort((a, b) => {
    const x = col.sort(a), y = col.sort(b);
    return (x < y ? -1 : x > y ? 1 : b.id - a.id) * prefs.dir;
  });
  const body = $("tbody");
  const keep = new Set();
  visible.forEach((j, i) => {
    keep.add(j.id);
    let tr = rows.get(j.id);
    if (!tr) { tr = makeRow(j); rows.set(j.id, tr); }
    updateRow(tr, j);
    if (body.children[i] !== tr) body.insertBefore(tr, body.children[i] || null);
  });
  for (const [id, tr] of rows) if (!keep.has(id)) { tr.remove(); rows.delete(id); }
  // Selection only covers downloads that still exist.
  for (const id of [...selected]) if (!view.jobs.some((j) => j.id === id)) selected.delete(id);
  if (focusId !== null && !view.jobs.some((j) => j.id === focusId)) focusId = null;

  document.querySelectorAll("#thead-row th").forEach((th) => {
    const on = th.dataset.key === prefs.sort;
    th.classList.toggle("sorted", on);
    setText(th.querySelector(".dir"), on ? (prefs.dir > 0 ? "▲" : "▼") : "");
  });
  $("sort-by").value = col.key;
  setText($("sort-dir"), prefs.dir > 0 ? "▲" : "▼");
  const empty = $("empty");
  empty.hidden = visible.length > 0;
  if (view.jobs.length && !visible.length) {
    setText(empty.querySelector(".empty-title"), t("No downloads match"));
    setText(empty.querySelector(".empty-hint"), t("Try another filter in the sidebar, or clear the search."));
  } else if (!view.jobs.length) {
    setText(empty.querySelector(".empty-title"), t("Nothing here yet"));
    if (phone.matches) rich(empty.querySelector(".empty-hint"), "Tap <b>+</b> to add a download link.");
    else rich(empty.querySelector(".empty-hint"), "Paste a link (Ctrl+V), click <b>Add link</b>, or drop a <b>.torrent</b> file on the window.");
  }
}

function onRowClick(e, id) {
  if (e.button === 2) return;
  if (e.shiftKey && anchorId !== null) {
    const ids = visible.map((j) => j.id);
    const [a, b] = [ids.indexOf(anchorId), ids.indexOf(id)].sort((x, y) => x - y);
    if (!e.ctrlKey) selected.clear();
    ids.slice(a, b + 1).forEach((x) => selected.add(x));
  } else if (e.ctrlKey || e.metaKey) {
    selected.has(id) ? selected.delete(id) : selected.add(id);
    anchorId = id;
  } else if (picking) {
    selected.has(id) ? selected.delete(id) : selected.add(id);
    anchorId = id;
    // The last one unticked ends select mode, as on Android's own lists.
    if (!selected.size) { setPicking(false); return; }
  } else {
    selected.clear();
    selected.add(id);
    anchorId = id;
    if (phone.matches) showSheet(true);
  }
  focusId = id;
  render();
}

// Select mode, on a phone's screen: taps tick downloads rather than open them, and the
// toolbar and a long press act on all that are ticked. The menu's Select starts it; Done,
// the back button, or unticking the last one ends it, and with it the selection (which
// the toolbar would otherwise still act on, unseen).
let picking = false;
function setPicking(on) {
  on = on && phone.matches;
  if (on === picking) return;
  picking = on;
  document.querySelector(".app").classList.toggle("picking", on);
  if (on) { showSheet(false); layerOpened(); } else { selected.clear(); layerClosed(); }
  render();
}

function onRowDouble(id) {
  const j = view.jobs.find((x) => x.id === id);
  if (!j) return;
  if (j.state === "done" && remote) toast(t("Open it on the computer dm runs on"));
  else if (j.state === "done") call("open_file", { id }).catch(() => call("reveal", { id }).catch((e) => toast(String(e))));
  else if (pausable(j)) act("pause", [id]);
  else if (resumable(j)) act("resume", [id]);
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

const sel = () => view.jobs.filter((j) => selected.has(j.id));

async function act(cmd, ids) {
  for (const id of ids) {
    try { await call(cmd, { id }); } catch (e) { toast(String(e)); }
  }
  refresh();
}

function pauseOrResumeSelected() {
  const js = sel();
  if (!js.length) return;
  const anyRunning = js.some(pausable);
  act(anyRunning ? "pause" : "resume", js.filter(anyRunning ? pausable : resumable).map((j) => j.id));
}

async function removeSelected() {
  const js = sel();
  if (!js.length) return;
  const unfinished = js.filter((j) => j.state !== "done").length;
  const title = js.length === 1 ? t("Remove “{name}”?", { name: js[0].name }) : tn(js.length, "Remove {n} download?", "Remove {n} downloads?");
  const detail = !unfinished ? t("The files stay on disk; only the list entries go.")
    : unfinished === js.length ? tn(js.length, "Its partial data will be deleted. Finished files stay on disk.", "Its partial data will be deleted. Finished files stay on disk.")
    : tn(unfinished, "{n} unfinished download's partial data will be deleted. Finished files stay on disk.", "{n} unfinished downloads' partial data will be deleted. Finished files stay on disk.");
  if (await confirmBox(title, detail, t("Remove"))) {
    await act("remove", js.map((j) => j.id));
    selected.clear();
    render();
  }
}

function confirmBox(title, text, ok) {
  return new Promise((resolve) => {
    const d = el("dialog", "dialog");
    d.innerHTML = `<form method="dialog"><header class="dlg-head"><h2></h2></header><div class="dlg-body"><p style="margin:0"></p></div>
      <footer class="dlg-foot"><span class="grow"></span><button class="btn" value="no"></button><button class="btn primary" value="yes"></button></footer></form>`;
    d.querySelector("h2").textContent = title;
    d.querySelector("p").textContent = text;
    d.querySelector("[value=no]").textContent = t("Cancel");
    d.querySelector("[value=yes]").textContent = ok;
    document.body.append(d);
    d.addEventListener("close", () => { resolve(d.returnValue === "yes"); d.remove(); });
    d.showModal();
    d.querySelector("[value=yes]").focus();
  });
}

function copy(text) {
  navigator.clipboard.writeText(text).then(() => toast(t("Copied")), () => toast(t("Couldn't copy")));
}

// Queue order

async function moveSel(to) {
  const ids = sel().filter((j) => j.queue).map((j) => j.id);
  if (!ids.length) return;
  // Show the queue's order, so the move can be seen.
  if (prefs.sort !== "queue") { prefs.sort = "queue"; prefs.dir = 1; savePrefs(); }
  await call("move_jobs", { ids, to }).catch((e) => toast(String(e)));
  refresh();
}

// Many links at once

const MAX_BATCH = 2000;
const BATCH_RANGE = /\[(\d+)-(\d+)\]|\[([a-z])-([a-z])\]|\[([A-Z])-([A-Z])\]/;

/** One link per number or letter of the first range, then the next range, and so on. */
function expandRanges(u, out = []) {
  const m = u.match(BATCH_RANGE);
  if (!m) { out.push(u); return out; }
  const items = [];
  if (m[1] !== undefined) {
    const a = Number(m[1]), b = Number(m[2]);
    const width = m[1].length === m[2].length && /^0\d/.test(m[1]) ? m[1].length : 0;
    const step = a <= b ? 1 : -1;
    for (let i = a; step > 0 ? i <= b : i >= b; i += step) {
      items.push(String(i).padStart(width, "0"));
      if (items.length > MAX_BATCH) break;
    }
  } else {
    const [x, y] = m[3] !== undefined ? [m[3], m[4]] : [m[5], m[6]];
    for (let c = x.charCodeAt(0); c <= y.charCodeAt(0); c++) items.push(String.fromCharCode(c));
  }
  for (const it of items) {
    if (out.length > MAX_BATCH) break;
    expandRanges(u.slice(0, m.index) + it + u.slice(m.index + m[0].length), out);
  }
  return out;
}

/** The http(s) links in a text, ranges expanded, each once. */
function linksIn(text) {
  const found = (text.match(/https?:\/\/[^\s"'<>]+/gi) || []).flatMap((u) => expandRanges(u));
  return [...new Set(found)];
}

function openBatch(text) {
  $("b-error").hidden = true;
  $("b-links").value = text || "";
  $("b-folder").value = view.folder || "";
  $("b-paused").checked = false;
  batchCount();
  $("dlg-batch").showModal();
  $("b-links").focus();
}

function batchCount() {
  const links = linksIn($("b-links").value);
  const dup = new Set(view.jobs.filter((j) => j.kind === "http").map((j) => j.url));
  const known = links.filter((u) => dup.has(u)).length;
  const first = links[0], last = links[links.length - 1];
  setText($("b-count"), !links.length ? t("No links yet.")
    : links.length > MAX_BATCH ? t("Over {max} links: split them up.", { max: MAX_BATCH })
    : links.length === 1 ? (known ? t("1 link: {first} ({known} already in the list)", { first, known }) : t("1 link: {first}", { first }))
    : known ? tn(links.length, "{n} link: {first} … {last} ({known} already in the list)", "{n} links: {first} … {last} ({known} already in the list)", { first, last, known })
    : tn(links.length, "{n} link: {first} … {last}", "{n} links: {first} … {last}", { first, last }));
  $("b-start").disabled = !links.length || links.length > MAX_BATCH;
}
$("b-links").addEventListener("input", batchCount);
$("a-many").addEventListener("click", () => { const t = $("a-url").value.trim(); add.dlg.close(); openBatch(t); });
// Several links pasted into the add dialog's one-link field: the many-links dialog.
$("a-url").addEventListener("paste", (e) => {
  const text = e.clipboardData?.getData("text") || "";
  if (linksIn(text).length > 1) { e.preventDefault(); add.dlg.close(); openBatch(text); }
});

$("batch-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const links = linksIn($("b-links").value);
  if (!links.length || links.length > MAX_BATCH) return;
  const known = new Set(view.jobs.filter((j) => j.kind === "http").map((j) => j.url));
  const todo = $("b-skip").checked ? links.filter((u) => !known.has(u)) : links;
  const typed = $("b-folder").value.trim();
  const folder = typed && typed !== (view.folder || "") ? typed : null;
  $("b-start").disabled = true;
  let added = 0;
  const failed = [];
  for (const url of todo) {
    try {
      await call("add", { download: { url, mirrors: [], sha256: null, folder, paused: $("b-paused").checked } });
      added++;
    } catch (err) {
      failed.push(`${url}: ${err}`);
    }
  }
  $("b-start").disabled = false;
  refresh();
  const skipped = links.length - todo.length;
  if (failed.length) {
    const list = failed.slice(0, 5).join("; ");
    showErr("b-error", failed.length > 5 ? t("Added {added}. Not added: {failed}; and {more} more", { added, failed: list, more: failed.length - 5 })
      : t("Added {added}. Not added: {failed}", { added, failed: list }));
    return;
  }
  $("dlg-batch").close();
  toast(addedText(added, skipped));
});

/** "Added 3 downloads, skipped 2 already in the list": each count with its own plural. */
function addedText(added, skipped) {
  const a = tn(added, "Added {n} download", "Added {n} downloads");
  return skipped ? t("{added}, {skipped}", { added: a, skipped: tn(skipped, "skipped {n} already in the list", "skipped {n} already in the list") }) : a;
}

// The site grabber: files a web page links to

const PAGES = N_("Web pages");
const grab = { found: [], picked: new Set(), shown: new Set(), asked: 0 };

function openGrab(page) {
  $("g-error").hidden = true;
  $("g-page").value = page || "";
  $("g-folder").value = view.folder || "";
  $("g-paused").checked = false;
  if (!grab.found.length || page) {
    Object.assign(grab, { found: [], picked: new Set(), shown: new Set() });
    setText($("g-status"), "");
    $("g-filter").value = "";
  }
  renderGrab();
  $("dlg-grab").showModal();
  $("g-page").focus();
}

async function lookGrab() {
  const page = $("g-page").value.trim();
  if (!page) return;
  const asked = ++grab.asked;
  $("g-error").hidden = true;
  $("g-look").disabled = true;
  setText($("g-status"), $("g-deeper").checked ? t("Reading the page and the pages it links to…") : t("Reading the page…"));
  try {
    const r = await call("grab_page", { url: page, deeper: $("g-deeper").checked });
    if (asked !== grab.asked) return;
    const g = r.grabbed;
    grab.found = g.found;
    grab.picked = new Set();
    // Every kind of file found is shown at first; pages only when asked for.
    grab.shown = new Set(g.found.filter((f) => !f.page).map((f) => f.category));
    const files = g.found.filter((f) => !f.page).length;
    const parts = [tn(files, "{n} file found over {network}", "{n} files found over {network}", { network: r.network })];
    if ($("g-deeper").checked) parts.push(tn(g.deeper, "{n} more page read", "{n} more pages read"));
    if (g.failed.length) parts.push(tn(g.failed.length, "{n} couldn't be read", "{n} couldn't be read"));
    if (g.cut) parts.push(t("only the first 5000 links"));
    setText($("g-status"), parts.join(" · "));
    $("g-status").title = g.failed.map(([u, e]) => `${u}: ${e}`).join("\n");
  } catch (e) {
    if (asked !== grab.asked) return;
    setText($("g-status"), "");
    showErr("g-error", String(e));
  } finally {
    if (asked === grab.asked) $("g-look").disabled = false;
  }
  renderGrab();
}

/** The name filter: words match anywhere in the name, `*` patterns the whole name. */
function grabFilter() {
  const words = $("g-filter").value.trim().toLowerCase().split(/[\s,;]+/).filter(Boolean);
  if (!words.length) return () => true;
  const tests = words.map((w) => {
    if (!w.includes("*") && !w.includes("?")) return (n) => n.includes(w);
    const re = new RegExp("^" + w.replace(/[.+^${}()|[\]\\]/g, "\\$&").replace(/\*/g, ".*").replace(/\?/g, ".") + "$");
    return (n) => re.test(n);
  });
  return (f) => tests.some((t) => t(f.name.toLowerCase()));
}

function grabShown() {
  const match = grabFilter();
  return grab.found.filter((f) => grab.shown.has(f.category) && match(f));
}

function grabTodo() {
  return grabShown().filter((f) => grab.picked.has(f.url));
}

function renderGrab() {
  const kinds = [...CATEGORIES.map((c) => c[0]), PAGES]
    .map((k) => [k, grab.found.filter((f) => f.category === k).length])
    .filter(([, n]) => n);
  $("g-kinds").replaceChildren(...kinds.map(([k, n]) => {
    const box = el("input");
    box.type = "checkbox";
    box.checked = grab.shown.has(k);
    box.addEventListener("change", () => { if (box.checked) grab.shown.add(k); else grab.shown.delete(k); renderGrab(); });
    const label = el("label");
    label.append(box, `${k === PAGES ? "🌐" : catIcon(k)} ${k === PAGES ? t(PAGES) : catLabel(k)} (${n})`);
    if (k === PAGES) label.title = t("Links to web pages, and links with no file type (some of them may be files)");
    return label;
  }));
  const rows = grabShown();
  const known = new Set(view.jobs.filter((j) => j.kind === "http").map((j) => j.url));
  if (!rows.length) {
    const why = !grab.found.length ? t("Enter a page's address and press Look.") : t("Nothing matches: tick a kind above, or change the filter.");
    $("g-list").replaceChildren(el("div", "empty muted small", why));
  } else {
    $("g-list").replaceChildren(...rows.slice(0, 1000).map((f) => {
      const row = el("label", "feed-item grab-row");
      const box = el("input");
      box.type = "checkbox";
      box.checked = grab.picked.has(f.url);
      box.addEventListener("change", () => { if (box.checked) grab.picked.add(f.url); else grab.picked.delete(f.url); grabCount(); });
      const name = el("span", "t", f.name);
      let where = f.url;
      try { const u = new URL(f.url); where = u.host + u.pathname.replace(/[^/]*$/, ""); } catch {}
      const w = el("span", "where muted small", known.has(f.url) ? t("in the list · {where}", { where }) : where);
      row.title = f.url;
      row.append(box, el("span", "ico", f.page ? "🌐" : catIcon(f.category)), name, w);
      return row;
    }));
    if (rows.length > 1000) $("g-list").append(el("div", "empty muted small", t("and {count} more: narrow them down with the filter", { count: rows.length - 1000 })));
  }
  grabCount();
}

function grabCount() {
  const n = grabTodo().length;
  setText($("g-add"), n ? t("Add {count}", { count: n }) : t("Add"));
  $("g-add").disabled = !n || n > MAX_BATCH;
  $("g-add").title = n > MAX_BATCH ? t("At most {max} at once", { max: MAX_BATCH }) : "";
}

$("a-grab").addEventListener("click", () => { const t = $("a-url").value.trim(); add.dlg.close(); openGrab(/^https?:\/\//i.test(t) ? t : ""); });
$("g-look").addEventListener("click", lookGrab);
$("g-page").addEventListener("keydown", (e) => { if (e.key === "Enter") { e.preventDefault(); lookGrab(); } });
$("g-filter").addEventListener("input", renderGrab);
$("g-all").addEventListener("click", () => { for (const f of grabShown()) grab.picked.add(f.url); renderGrab(); });
$("g-none").addEventListener("click", () => { grab.picked.clear(); renderGrab(); });

$("grab-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const picked = grabTodo();
  if (!picked.length || picked.length > MAX_BATCH) return;
  const known = new Set(view.jobs.filter((j) => j.kind === "http").map((j) => j.url));
  const todo = $("g-skip").checked ? picked.filter((f) => !known.has(f.url)) : picked;
  const typed = $("g-folder").value.trim();
  const folder = typed && typed !== (view.folder || "") ? typed : null;
  $("g-add").disabled = true;
  let added = 0;
  const failed = [];
  for (const f of todo) {
    try {
      await call("add", { download: { url: f.url, mirrors: [], sha256: null, folder, paused: $("g-paused").checked } });
      added++;
      grab.picked.delete(f.url);
    } catch (err) {
      failed.push(`${f.name}: ${err}`);
    }
  }
  refresh();
  const skipped = picked.length - todo.length;
  if (failed.length) {
    renderGrab();
    const list = failed.slice(0, 5).join("; ");
    showErr("g-error", failed.length > 5 ? t("Added {added}. Not added: {failed}; and {more} more", { added, failed: list, more: failed.length - 5 })
      : t("Added {added}. Not added: {failed}", { added, failed: list }));
    return;
  }
  grab.picked.clear();
  $("dlg-grab").close();
  toast(addedText(added, skipped));
});

// A new address for a download (an expired link)

let urlId = null;
function openUrl(j) {
  urlId = j.id;
  $("url-error").hidden = true;
  $("url-title").textContent = t("Change address: {name}", { name: j.name });
  $("url-in").value = j.url;
  $("dlg-url").showModal();
  $("url-in").select();
}

$("url-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  try {
    await call("set_url", { id: urlId, url: $("url-in").value.trim() });
    $("dlg-url").close();
    refresh();
  } catch (err) {
    showErr("url-error", String(err));
  }
});

// A site's login (HTTP basic authentication). The page never has the password.

const login = { job: null, had: false };

// The site of a link as dm keeps it: host, and the port unless it is the usual one.
function siteOf(u) {
  try {
    const x = new URL(u.includes("://") ? u : `http://${u}`);
    const usual = !x.port || x.port === "80" || x.port === "443";
    return usual ? x.hostname : `${x.hostname}:${x.port}`;
  } catch { return ""; }
}

// From a download (its site, fixed) or from Settings (any site).
function openLogin(j) {
  login.job = j || null;
  const site = j ? siteOf(j.url) : "";
  const known = (view.logins || []).find((l) => l.site === site);
  login.had = !!known;
  $("lg-site").value = site;
  $("lg-site").readOnly = !!j;
  $("lg-user").value = known?.user || "";
  $("lg-pass").value = "";
  $("lg-pass").placeholder = known ? t("unchanged") : "";
  setText($("login-title"), j ? t("Log in to {site}", { site }) : t("Log in to a site"));
  setText($("lg-note"), view.secrets_kept === false ? t("dm sends it to this site only, never to mirrors. The password is kept until dm closes.")
    : t("dm sends it to this site only, never to mirrors. The password is kept sealed for your account."));
  $("lg-error").hidden = true;
  $("dlg-login").showModal();
  (j ? (known ? $("lg-pass") : $("lg-user")) : $("lg-site")).focus();
}

$("login-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const typed = $("lg-pass").value;
  try {
    await call("set_login", { site: $("lg-site").value.trim(), user: $("lg-user").value.trim(), password: typed !== "" || !login.had ? typed : null });
    $("dlg-login").close();
    // A download that stopped for want of a login starts again with it.
    if (login.job?.state === "failed") await call("resume", { id: login.job.id });
    await refresh();
    if ($("dlg-settings").open) fillLogins();
    toast(t("Login saved"));
  } catch (err) {
    showErr("lg-error", String(err));
  }
});

function fillLogins() {
  const list = view.logins || [];
  $("s-logins").replaceChildren(...list.map((l) => {
    const row = el("div", "login-row");
    const edit = el("button", "link small", t("Change…"));
    edit.type = "button";
    edit.addEventListener("click", () => openLogin({ url: `http://${l.site}/`, state: "" }));
    const rm = el("button", "link small", t("Remove"));
    rm.type = "button";
    rm.addEventListener("click", async () => { await call("remove_login", { site: l.site }); await refresh(); fillLogins(); });
    row.append(el("span", "grow", `${l.site} — ${l.user}`), edit, rm);
    return row;
  }));
  if (!list.length) $("s-logins").append(el("span", "muted small", t("None yet.")));
}
$("s-login-add").addEventListener("click", () => openLogin(null));

// A download's own speed limit (a torrent's: download and upload).

// Sharing rules of finished torrents (right-click → Sharing).
let seedIds = [];
function openSeed(js) {
  seedIds = js.map((j) => j.id);
  $("seed-error").hidden = true;
  $("seed-title").textContent = js.length === 1 ? t("Sharing: {name}", { name: js[0].name }) : tn(js.length, "Sharing: {n} torrent", "Sharing: {n} torrents");
  $("seed-ratio").value = String(js[0].seed_ratio ?? 1);
  $("seed-minutes").value = js[0].seed_time ? String(Math.round(js[0].seed_time / 60)) : "";
  setText($("seed-note"), js.length === 1
    ? t("Shared for {time} and ratio {ratio} so far. Ratio 0: stop sharing. A finished torrent that may share more starts again.", { time: fmtSecs(js[0].seeded_secs || 0), ratio: num(js[0].ratio ?? 0, 2) })
    : t("Ratio 0: stop sharing. A finished torrent that may share more starts again."));
  $("dlg-seed").showModal();
  $("seed-ratio").focus();
}

$("seed-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  try {
    const rule = { ratio: Number($("seed-ratio").value), time: minutesField("seed-minutes") };
    for (const id of seedIds) await call("set_seeding", { id, rule });
    $("dlg-seed").close();
    refresh();
  } catch (err) {
    showErr("seed-error", String(err));
  }
});

// The networks some torrents reach peers over: every one but those left out. The
// torrents' own network is always used.
function openTorrentNets(js) {
  const box = $("tnets-list");
  box.replaceChildren();
  const own = view.torrent_network;
  if (own) {
    const l = el("label", "check");
    const c = el("input");
    c.type = "checkbox";
    c.checked = true;
    c.disabled = true;
    l.append(c, ` ${t("{network} (the torrents' own: always used)", { network: own })}`);
    box.append(l);
  }
  for (const n of view.networks || []) {
    if (n.name === own) continue;
    const k = js.filter((j) => (j.nets_off || []).includes(n.name)).length;
    const l = el("label", "check");
    const c = el("input");
    c.type = "checkbox";
    c.dataset.net = n.name;
    c.checked = k === 0;
    c.indeterminate = k > 0 && k < js.length;
    l.append(c, ` ${n.name}`);
    box.append(l);
  }
  setText($("tnets-title"), js.length === 1 ? t("Networks: {name}", { name: js[0].name }) : tn(js.length, "Networks: {n} torrent", "Networks: {n} torrents"));
  setText($("tnets-note"), t("Peers are reached over the networks ticked. The torrents' own network is always used: trackers, the DHT and peers that connect in come over it. A network turned off isn't used whatever is ticked, nor a metered one unless Settings lets torrents use metered networks."));
  $("tnets-error").hidden = true;
  $("dlg-tnets").jobs = js;
  $("dlg-tnets").showModal();
}

$("tnets-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const boxes = [...$("tnets-list").querySelectorAll("input[data-net]")];
  const shown = new Set(boxes.map((c) => c.dataset.net));
  try {
    for (const j of $("dlg-tnets").jobs) {
      const had = j.nets_off || [];
      // Half-ticked keeps each torrent's own choice, as does a network not listed now.
      const off = boxes.filter((c) => c.indeterminate ? had.includes(c.dataset.net) : !c.checked).map((c) => c.dataset.net)
        .concat(had.filter((n) => !shown.has(n)));
      await call("set_torrent_nets", { ids: [j.id], off });
    }
    $("dlg-tnets").close();
    refresh();
  } catch (err) {
    showErr("tnets-error", String(err));
  }
});

let moveId = null;
function openMove(j) {
  moveId = j.id;
  $("move-error").hidden = true;
  $("move-title").textContent = t("Move: {name}", { name: j.name });
  $("move-folder").value = view.folder || "";
  $("dlg-move").showModal();
  $("move-folder").select();
}

$("move-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  try {
    await call("move_download", { id: moveId, folder: $("move-folder").value.trim() });
    $("dlg-move").close();
    refresh();
  } catch (err) {
    showErr("move-error", String(err));
  }
});

// ---------------------------------------------------------------------------
// RSS feeds and their download rules
// ---------------------------------------------------------------------------

let feedsView = null, feedSel = null, feedTimer = null, ruleIndex = null;

async function loadFeeds() {
  feedsView = await call("feeds");
  renderFeeds();
}

function openFeeds() {
  $("fd-error").hidden = true;
  $("dlg-feeds").showModal();
  loadFeeds().then(() => { $("fd-every").value = feedsView.every; });
  clearInterval(feedTimer);
  feedTimer = setInterval(() => { if ($("dlg-feeds").open) loadFeeds(); else clearInterval(feedTimer); }, 2000);
}
$("t-feeds").addEventListener("click", openFeeds);

const ITEM_STATE = { new: ["", N_("new")], added: ["ok", N_("added")], retrying: ["parked", N_("trying again")], failed: ["bad", N_("failed")] };

function linkBtn(text, onClick) {
  const b = el("button", "link small", text);
  b.type = "button";
  b.addEventListener("click", onClick);
  return b;
}

function renderFeeds() {
  const v = feedsView;
  if (!v) return;
  if (!v.feeds.some((f) => f.url === feedSel)) feedSel = v.feeds[0]?.url ?? null;
  $("fd-list").replaceChildren(...v.feeds.map((f) => {
    const row = el("div", "feed-row" + (f.url === feedSel ? " sel" : ""));
    row.title = f.url;
    const checking = v.checking === f.url;
    const status = checking ? t("checking…") : f.error ? f.error
      : f.checked ? t("checked {when} · {entries}", { when: fmtWhen(f.checked), entries: tn(f.items.length, "{n} entry", "{n} entries") }) : t("not checked yet");
    const rm = linkBtn(t("Remove"), async (e) => { e.stopPropagation(); await call("remove_feed", { url: f.url }); loadFeeds(); });
    row.append(el("span", "name", f.title || hostOf(f.url)), el("span", "status grow" + (f.error && !checking ? " bad" : ""), status), rm);
    row.addEventListener("click", () => { feedSel = f.url; renderFeeds(); });
    return row;
  }));
  const f = v.feeds.find((x) => x.url === feedSel);
  setText($("fd-items-title"), f ? t("Entries: {feed}", { feed: f.title || hostOf(f.url) }) : t("Entries"));
  const items = f ? f.items : [];
  $("fd-items").replaceChildren(...items.map((i) => {
    const row = el("div", "feed-item");
    const st = ITEM_STATE[i.state];
    const [cls, label] = st ? [st[0], t(st[1])] : ["", i.state];
    const pill = el("span", "pill " + cls, label);
    if (i.error) pill.title = i.error;
    const name = el("span", "t", i.title || i.id);
    name.title = [i.title, i.date, i.error].filter(Boolean).join("\n");
    row.append(name, pill);
    if (i.state !== "added" && i.torrent) {
      const dl = linkBtn(t("Download"), async () => {
        dl.disabled = true;
        try { await call("add_feed_item", { url: f.url, id: i.id }); $("fd-error").hidden = true; refresh(); }
        catch (err) { showErr("fd-error", String(err)); }
        loadFeeds();
      });
      row.append(dl);
    }
    return row;
  }));
  if (!items.length) $("fd-items").append(el("div", "muted small empty", !f ? t("Add a feed above.") : f.checked ? t("The feed lists nothing.") : t("Not checked yet.")));
  $("fd-rules").replaceChildren(...v.rules.map((r, n) => {
    const row = el("div", "login-row");
    const on = el("input");
    on.type = "checkbox";
    on.checked = r.enabled;
    on.title = t("On");
    on.addEventListener("change", () => saveRules(v.rules.map((x, k) => (k === n ? { ...x, enabled: on.checked } : x))));
    const what = [t("with “{words}”", { words: r.must }), r.not && t("without “{words}”", { words: r.not }), r.feeds.length && tn(r.feeds.length, "from {n} feed", "from {n} feeds"),
      r.folder && t("into {folder}", { folder: r.folder })].filter(Boolean).join(" · ");
    row.append(on, el("span", "grow", t("{name}: {rule}", { name: r.name, rule: what })), linkBtn(t("Change…"), () => openRule(n)),
      linkBtn(t("Remove"), () => saveRules(v.rules.filter((_, k) => k !== n))));
    return row;
  }));
  if (!v.rules.length) $("fd-rules").append(el("span", "muted small", t("No rules yet: nothing is added by itself.")));
}

async function saveRules(rules) {
  try { await call("set_feed_rules", { rules }); $("fd-error").hidden = true; }
  catch (err) { showErr("fd-error", String(err)); }
  loadFeeds();
}

$("feeds-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const url = $("fd-url").value.trim();
  if (!url) return;
  try { await call("add_feed", { url }); $("fd-url").value = ""; feedSel = url; $("fd-error").hidden = true; }
  catch (err) { showErr("fd-error", String(err)); }
  loadFeeds();
});
$("fd-refresh").addEventListener("click", async () => { await call("refresh_feeds"); loadFeeds(); });
$("fd-every").addEventListener("change", async () => {
  try { await call("set_feed_interval", { minutes: Number($("fd-every").value) }); $("fd-error").hidden = true; }
  catch (err) { showErr("fd-error", String(err)); $("fd-every").value = feedsView.every; }
});
$("fd-add-rule").addEventListener("click", () => openRule(null));

function ruleFromForm() {
  const boxes = [...$("rl-feeds").querySelectorAll("input")];
  const all = boxes.find((c) => c.value === "")?.checked;
  return {
    name: $("rl-name").value.trim(),
    enabled: $("rl-enabled").checked,
    must: $("rl-must").value.trim(),
    not: $("rl-not").value.trim(),
    feeds: all ? [] : boxes.filter((c) => c.checked && c.value).map((c) => c.value),
    folder: $("rl-folder").value.trim() || null,
  };
}

function openRule(n) {
  ruleIndex = n;
  const r = n === null ? { name: "", enabled: true, must: "", not: "", feeds: [], folder: null } : feedsView.rules[n];
  $("rule-title").textContent = n === null ? t("New download rule") : t("Rule: {name}", { name: r.name });
  $("rl-name").value = r.name;
  $("rl-must").value = r.must;
  $("rl-not").value = r.not;
  $("rl-folder").value = r.folder || "";
  $("rl-enabled").checked = r.enabled;
  const opt = (value, label, checked) => {
    const l = el("label", "check");
    const c = el("input");
    c.type = "checkbox";
    c.value = value;
    c.checked = checked;
    l.append(c, document.createTextNode(" " + label));
    return l;
  };
  $("rl-feeds").replaceChildren(opt("", t("All feeds"), !r.feeds.length),
    ...feedsView.feeds.map((f) => opt(f.url, f.title || hostOf(f.url), r.feeds.includes(f.url))));
  $("rl-error").hidden = true;
  $("dlg-rule").showModal();
  previewRule();
}

// "All feeds" or some: ticking one side clears the other.
$("rl-feeds").addEventListener("change", (e) => {
  const boxes = [...$("rl-feeds").querySelectorAll("input")];
  if (e.target.checked) for (const c of boxes) if (c !== e.target && (e.target.value === "" || c.value === "")) c.checked = false;
  if (!boxes.some((c) => c.checked)) boxes[0].checked = true;
  previewRule();
});
for (const id of ["rl-must", "rl-not"]) $(id).addEventListener("input", previewRule);

let previewToken = 0;
async function previewRule() {
  const token = ++previewToken;
  const r = ruleFromForm();
  const list = r.must ? await call("preview_rule", { rule: r }) : [];
  if (token !== previewToken) return;
  setText($("rl-count"), !r.must ? t("type a word the titles must have") : tn(list.length, "{n} entry", "{n} entries"));
  $("rl-preview").replaceChildren(...list.map((m) => {
    const row = el("div", "feed-item");
    row.append(el("span", "t", m.title), el("span", "muted small", m.feed));
    if (m.added) row.append(el("span", "pill ok", t("added")));
    return row;
  }));
  if (r.must && !list.length) $("rl-preview").append(el("div", "muted small empty", t("Nothing in the feeds matches now.")));
}

$("rule-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const r = ruleFromForm();
  const rules = ruleIndex === null ? [...feedsView.rules, r] : feedsView.rules.map((x, k) => (k === ruleIndex ? r : x));
  try { await call("set_feed_rules", { rules }); $("dlg-rule").close(); loadFeeds(); }
  catch (err) { showErr("rl-error", String(err)); }
});

// ---------------------------------------------------------------------------
// Torrent search over the user's own sources
// ---------------------------------------------------------------------------

let sources = [], sourceOld = null, searching = 0;

async function loadSources() {
  sources = await call("search_sources");
  $("sr-sources").replaceChildren(...sources.map((src) => {
    const row = el("div", "login-row");
    const on = el("input");
    on.type = "checkbox";
    on.checked = src.enabled;
    on.title = t("Ask this source");
    on.addEventListener("change", async () => { await call("enable_search_source", { name: src.name, on: on.checked }); loadSources(); });
    const at = { name: src.name, host: hostOf(src.url.replace(/\{(query|key)\}/g, "x")) };
    row.append(on, el("span", "grow", src.needs_key && !src.has_key ? t("{name} — {host} (give its key again)", at) : t("{name} — {host}", at)),
      linkBtn(t("Change…"), () => openSource(src)),
      linkBtn(t("Remove"), async () => { await call("remove_search_source", { name: src.name }); loadSources(); }));
    return row;
  }));
  if (!sources.length) $("sr-sources").append(el("span", "muted small", t("None yet: add one to search.")));
}

function openSearch() {
  $("sr-error").hidden = true;
  $("dlg-search").showModal();
  loadSources();
  $("sr-query").focus();
}
$("t-search").addEventListener("click", openSearch);

$("search-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const query = $("sr-query").value.trim();
  if (!query) return;
  const token = ++searching;
  $("sr-error").hidden = true;
  $("sr-go").disabled = true;
  setText($("sr-status"), t("Searching…"));
  try {
    const r = await call("search_torrents", { query });
    if (token !== searching) return;
    const said = r.sources.map((a) => a.error ? t("{source}: {error}", { source: a.name, error: a.error }) : t("{source}: {found}", { source: a.name, found: a.found })).join(" · ");
    setText($("sr-status"), tn(r.results.length, "{n} found over {network}. {sources}", "{n} found over {network}. {sources}", { network: r.network, sources: said }));
    $("sr-results").replaceChildren(...r.results.map((f) => {
      const tr = el("tr");
      const name = el("td", "t", f.title);
      name.title = [f.title, f.date, f.page].filter(Boolean).join("\n");
      const num = (v, fmt) => el("td", "num", v === null || v === undefined ? "–" : fmt ? fmt(v) : String(v));
      const dl = linkBtn(t("Download…"), async () => {
        dl.disabled = true;
        try {
          const got = await call("fetch_result", { url: f.torrent });
          if (got.magnet) openTorrent(got.magnet);
          else { openTorrent(); inspect({ bytes: got.bytes, name: `${f.title}.torrent` }); }
        } catch (err) { showErr("sr-error", String(err)); }
        dl.disabled = false;
      });
      const act = el("td");
      act.append(dl);
      tr.append(name, num(f.size, fmtBytes), num(f.seeders), num(f.leechers), el("td", "muted", f.source), act);
      return tr;
    }));
    $("sr-table").hidden = !r.results.length;
  } catch (err) {
    if (token !== searching) return;
    setText($("sr-status"), "");
    showErr("sr-error", String(err));
  } finally {
    if (token === searching) $("sr-go").disabled = false;
  }
});

$("sr-add-source").addEventListener("click", () => openSource(null));

function openSource(src) {
  sourceOld = src ? src.name : null;
  $("source-title").textContent = src ? t("Source: {name}", { name: src.name }) : t("New search source");
  $("so-name").value = src?.name || "";
  $("so-url").value = src?.url || "";
  $("so-key").value = "";
  $("so-key").placeholder = src?.has_key ? t("kept (type a new one to change it)") : "";
  setText($("so-note"), view.secrets_kept === false
    ? t("The key is kept only until dm closes on this system.")
    : t("The key is sealed for your user account before it is saved."));
  $("so-error").hidden = true;
  $("dlg-source").showModal();
}

$("source-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  try {
    await call("set_search_source", { old: sourceOld, name: $("so-name").value, url: $("so-url").value, key: $("so-key").value || null });
    $("dlg-source").close();
    loadSources();
  } catch (err) {
    showErr("so-error", String(err));
  }
});

// ---------------------------------------------------------------------------
// Making a torrent of the user's own files
// ---------------------------------------------------------------------------

let saveTouched = false, makeTimer = null;

function openCreate() {
  for (const id of ["cr-error"]) $(id).hidden = true;
  $("cr-result").hidden = true;
  $("cr-progress").hidden = true;
  $("cr-ratio").value = String(view.seed_default?.ratio || 1);
  $("cr-share").checked = true;
  $("cr-make").disabled = false;
  $("dlg-create").showModal();
  $("cr-path").focus();
}
$("t-create").addEventListener("click", openCreate);

const lines = (id) => $(id).value.split(/\r?\n/).map((l) => l.trim()).filter(Boolean);

// The .torrent goes beside what it shares unless the user says otherwise.
$("cr-path").addEventListener("input", () => {
  const p = $("cr-path").value.trim().replace(/[\\/]+$/, "");
  if (!saveTouched) $("cr-save").value = p ? `${p}.torrent` : "";
});
$("cr-save").addEventListener("input", () => { saveTouched = !!$("cr-save").value; });
$("cr-copy").addEventListener("click", () => copy($("cr-magnet").value));
$("cr-cancel").addEventListener("click", () => call("cancel_create"));

async function showMaking() {
  const p = await call("creating");
  if (!p) return;
  $("cr-bar").style.width = `${p.total ? Math.min(100, (100 * p.hashed) / p.total) : 0}%`;
  setText($("cr-done"), t("{done} of {total} read", { done: fmtBytes(p.hashed), total: fmtBytes(p.total) }));
}

$("create-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  $("cr-error").hidden = true;
  $("cr-result").hidden = true;
  $("cr-make").disabled = true;
  $("cr-progress").hidden = false;
  $("cr-bar").style.width = "0%";
  setText($("cr-done"), "");
  makeTimer = setInterval(showMaking, 300);
  try {
    const share = $("cr-share").checked;
    const c = await call("create_torrent", { create: {
      path: $("cr-path").value.trim(),
      trackers: lines("cr-trackers"),
      web_seeds: lines("cr-seeds"),
      comment: $("cr-comment").value.trim() || null,
      source: $("cr-source").value.trim() || null,
      private: $("cr-private").checked,
      piece_length: $("cr-piece").value ? Number($("cr-piece").value) : null,
      save_to: $("cr-save").value.trim(),
      seed: share,
      seed_ratio: Number($("cr-ratio").value),
      seed_time: null,
    } });
    const made = { path: c.path, size: fmtBytes(c.total), piece: fmtBytes(c.piece_length) };
    setText($("cr-summary"), c.id ?
      tn(c.pieces, "Saved {path}: {size} in {n} pieces of {piece}. It's in the list, sharing.", "Saved {path}: {size} in {n} pieces of {piece}. It's in the list, sharing.", made) :
      tn(c.pieces, "Saved {path}: {size} in {n} pieces of {piece}.", "Saved {path}: {size} in {n} pieces of {piece}.", made));
    $("cr-magnet").value = c.magnet;
    $("cr-result").hidden = false;
    saveTouched = false;
    refresh();
  } catch (err) {
    showErr("cr-error", String(err));
  } finally {
    clearInterval(makeTimer);
    $("cr-progress").hidden = true;
    $("cr-make").disabled = false;
  }
});

// A field in KiB/s: the same value for all, or empty.
function kibField(id, vals) {
  const u = [...new Set(vals.map((v) => v ?? null))];
  $(id).value = u.length === 1 && u[0] ? String(Math.round(u[0] / 1024)) : "";
}
function kibValue(id) {
  const v = $(id).value.trim();
  return v === "" ? null : Math.round(Number(v) * 1024);
}

let limitJobs = [];
function openLimit(js) {
  limitJobs = js.map((j) => ({ id: j.id, torrent: j.kind === "torrent" }));
  const ts = js.filter((j) => j.kind === "torrent");
  $("limit-error").hidden = true;
  $("limit-title").textContent = js.length === 1 ? t("Speed limit: {name}", { name: js[0].name }) : tn(js.length, "Speed limit: {n} downloads", "Speed limit: {n} downloads");
  kibField("limit-kib", js.map((j) => (j.kind === "torrent" ? j.limits?.down : j.limit)));
  kibField("limit-up-kib", ts.map((j) => j.limits?.up));
  $("limit-up-row").hidden = !ts.length;
  $("limit-down-label").textContent = ts.length ? t("Download at most") : t("At most");
  setText($("limit-note"),
    ts.length === js.length ? t("Leave empty for no limit; at least 16 KiB/s. The limits for all torrents (in Settings) apply too.") :
      ts.length ? t("Leave empty for no limit; at least 16 KiB/s. The limits for all web downloads and for all torrents (in Settings) apply too.") :
        t("Leave empty for no limit; at least 16 KiB/s. The limit for all web downloads (in Settings) applies too."));
  $("dlg-limit").showModal();
  $("limit-kib").focus();
}

$("limit-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const limit = kibValue("limit-kib");
  const up = kibValue("limit-up-kib");
  try {
    for (const j of limitJobs) {
      if (j.torrent) await call("set_torrent_limit", { id: j.id, limits: { down: limit, up } });
      else await call("set_limit", { id: j.id, limit });
    }
    $("dlg-limit").close();
    refresh();
  } catch (err) {
    showErr("limit-error", String(err));
  }
});

// Context menu

// Web downloads that aren't finished, and torrents (which may share when finished).
const limitable = (j) => j.kind === "torrent" || (j.kind === "http" && j.state !== "done");

function openMenu(x, y) {
  const js = sel();
  if (!js.length) return;
  const one = js.length === 1 ? js[0] : null;
  const canPause = js.some(pausable);
  const canResume = js.some(resumable);
  const items = [
    // Only on a phone's screen: the mouse has Ctrl and Shift.
    ...(phone.matches && !picking ? [[t("Select"), "", true, () => setPicking(true)], null] : []),
    [t("Open"), t("Enter"), !remote && !phoneApp && one && one.state === "done", () => call("open_file", { id: one.id }).catch((e) => toast(String(e)))],
    [t("Show in folder"), "", !remote && !phoneApp && !!one, () => call("reveal", { id: one.id }).catch((e) => toast(String(e)))],
    null,
    [t("Resume"), t("Space"), canResume, () => act("resume", js.filter(resumable).map((j) => j.id))],
    [t("Pause"), t("Space"), canPause, () => act("pause", js.filter(pausable).map((j) => j.id))],
    null,
    [t("Move to top"), t("Ctrl+Home"), js.some((j) => j.queue), () => moveSel("top")],
    [t("Move up"), t("Ctrl+↑"), js.some((j) => j.queue), () => moveSel("up")],
    [t("Move down"), t("Ctrl+↓"), js.some((j) => j.queue), () => moveSel("down")],
    [t("Move to bottom"), t("Ctrl+End"), js.some((j) => j.queue), () => moveSel("bottom")],
    null,
    [t("Change address…"), "", one && one.kind === "http" && one.state !== "done" && one.state !== "running", () => openUrl(one)],
    [t("Log in to this site…"), "", one && one.kind === "http" && one.state !== "done", () => openLogin(one)],
    [t("Sharing…"), "", js.some((j) => j.kind === "torrent"), () => openSeed(js.filter((j) => j.kind === "torrent"))],
    [one && one.super_seed ? t("Stop super-seeding") : t("Super-seed"), "", one && one.kind === "torrent",
      () => call("set_super_seed", { id: one.id, on: !one.super_seed })
        .then(() => { toast(one.super_seed ? t("Peers are told of all pieces again") : t("Each peer is offered one piece at a time, once all are here")); refresh(); })
        .catch((e) => toast(String(e)))],
    [t("Networks…"), "", js.some((j) => j.kind === "torrent"), () => openTorrentNets(js.filter((j) => j.kind === "torrent"))],
    [t("Move to…"), "", one && !one.moving && !(one.after && one.after.step), () => openMove(one)],
    [t("Check files again"), "", js.some((j) => j.kind === "torrent"), () => act("recheck", js.filter((j) => j.kind === "torrent").map((j) => j.id))],
    [t("Ask for peers now"), "", js.some((j) => j.kind === "torrent" && (j.state === "running" || j.seeding)),
      () => act("reannounce", js.filter((j) => j.kind === "torrent" && (j.state === "running" || j.seeding)).map((j) => j.id))
        .then(() => toast(t("Asking the trackers and the DHT for peers")))],
    [t("Speed limit…"), "", js.some(limitable), () => openLimit(js.filter(limitable))],
    [t("Tags…"), "", true, () => openTags(js)],
    [t("Add servers…"), "", one && one.kind === "http" && one.state !== "done", () => { prefs.tab = "servers"; focusId = one.id; render(); setTimeout(() => $("srv-in")?.focus(), 50); }],
    [t("Scan for viruses"), "", !phoneApp && one && one.kind !== "torrent" && one.state === "done" && !one.after?.step,
      () => call("scan_now", { id: one.id }).then(refresh).catch((e) => toast(String(e)))],
    [t("Unpack"), "", one && one.kind === "http" && one.state === "done" && !one.after?.step && isArchive(one.name),
      () => call("unpack_now", { id: one.id }).then(refresh).catch((e) => toast(String(e)))],
    [t("Copy link"), "", one && !!one.url, () => copy(one.url)],
    [t("Copy SHA-256"), "", one && !!one.sha256, () => copy(one.sha256)],
    null,
    [t("Remove…"), t("Del"), true, removeSelected, "danger"],
  ];
  const m = $("menu");
  m.replaceChildren();
  // On a phone a long menu is scrolled with a finger: only what applies is shown.
  const list = [];
  for (const it of items) if (!phone.matches || (it ? it[2] : list.length && list[list.length - 1])) list.push(it);
  while (list.length && !list[list.length - 1]) list.pop();
  for (const it of list) {
    if (!it) { m.append(el("hr")); continue; }
    const [label, key, enabled, fn, cls] = it;
    const b = el("button", cls);
    b.append(el("span", null, label), el("span", "k", key));
    b.disabled = !enabled;
    b.addEventListener("click", () => { closeMenu(); fn(); });
    m.append(b);
  }
  m.hidden = false;
  layerOpened();
  const r = m.getBoundingClientRect();
  // Never off the window's top or left: a menu taller than the window scrolls instead.
  m.style.left = `${Math.max(6, Math.min(x, innerWidth - r.width - 6))}px`;
  m.style.top = `${Math.max(6, Math.min(y, innerHeight - r.height - 6))}px`;
}
function closeMenu() {
  if ($("menu").hidden) return;
  $("menu").hidden = true;
  layerClosed();
}
document.addEventListener("mousedown", (e) => { if (!$("menu").contains(e.target)) closeMenu(); });
window.addEventListener("blur", closeMenu);

// Toolbar

$("t-add").addEventListener("click", () => openAdd(""));
$("t-torrent").addEventListener("click", () => openTorrent());
$("t-resume").addEventListener("click", () => act("resume", sel().filter(resumable).map((j) => j.id)));
$("t-pause").addEventListener("click", () => act("pause", sel().filter(pausable).map((j) => j.id)));
$("t-remove").addEventListener("click", removeSelected);
$("t-resume-all").addEventListener("click", () => call("resume_all").then(refresh));
$("t-pause-all").addEventListener("click", () => call("pause_all").then(refresh));
$("t-settings").addEventListener("click", openSettings);
$("t-schedule").addEventListener("click", openSchedule);
$("st-schedule").addEventListener("click", openSchedule);
$("st-slow").addEventListener("click", () => call("set_slow", { on: !view.slow?.on }).then(refresh).catch((e) => toast(String(e))));
$("search").addEventListener("input", render);
$("max-active").addEventListener("change", (e) => call("set_max_active", { n: Number(e.target.value) }).then(refresh));
$("reset-usage").addEventListener("click", async () => {
  if (await confirmBox(t("Reset the data counters?"), t("Each network's “used” count goes back to zero."), t("Reset"))) call("reset_usage").then(refresh);
});

function renderToolbar() {
  const js = sel();
  $("t-resume").disabled = !js.some(resumable);
  $("t-pause").disabled = !js.some(pausable);
  $("t-remove").disabled = !js.length;
  $("t-resume-all").disabled = !view.jobs.some((j) => j.state === "paused");
  $("t-pause-all").disabled = !view.jobs.some((j) => j.state === "running" || j.state === "queued");
  const sch = view.schedule;
  $("t-schedule").classList.toggle("on", !!sch?.on);
  $("t-schedule").title = sch?.on ? t("Downloads run {when}", { when: schWindow(sch) }) : t("Download only at set times");
  setText($("sp-down"), noSpeed(view.bps) ? t("{n} kbit/s", { n: 0 }) : fmtBps(view.bps));
  const lim = view.torrent_limits || {};
  const kibs = (v) => t("{n} KiB/s", { n: Math.round(v / 1024) });
  $("sp-down").parentElement.title =
    view.web_limit && lim.down ? t("Total download speed (web downloads limited to {web}, torrents to {torrents})", { web: kibs(view.web_limit), torrents: kibs(lim.down) }) :
      view.web_limit ? t("Total download speed (web downloads limited to {web})", { web: kibs(view.web_limit) }) :
        lim.down ? t("Total download speed (torrents to {torrents})", { torrents: kibs(lim.down) }) : t("Total download speed");
  $("sp-up").parentElement.title = lim.up ? t("Total upload speed (torrents limited to {limit})", { limit: kibs(lim.up) }) : t("Total upload speed (torrents)");
  const up = view.up_bps || 0;
  setText($("sp-up"), noSpeed(up) ? t("{n} kbit/s", { n: 0 }) : fmtBps(up));
}

// Keyboard

document.addEventListener("keydown", (e) => {
  if (document.querySelector("dialog[open]")) return;
  if (e.key === "Escape" && document.querySelector(".app").classList.contains("sheet-open")) { showSheet(false); return; }
  if (e.key === "Escape" && $("t-side").getAttribute("aria-expanded") === "true") { showSide(false); return; }
  const typing = /^(INPUT|TEXTAREA|SELECT)$/.test(document.activeElement?.tagName);
  if (e.ctrlKey && e.shiftKey && e.key.toLowerCase() === "n") { e.preventDefault(); openBatch(""); return; }
  if (e.ctrlKey && e.shiftKey && e.key.toLowerCase() === "g") { e.preventDefault(); openGrab(""); return; }
  if (e.ctrlKey && e.key.toLowerCase() === "n") { e.preventDefault(); openAdd(""); return; }
  if (e.ctrlKey && e.key.toLowerCase() === "o") { e.preventDefault(); openTorrent(); return; }
  if (e.ctrlKey && e.key.toLowerCase() === "f") { e.preventDefault(); $("search").focus(); return; }
  if (typing) return;
  if (e.ctrlKey && (e.key === "ArrowUp" || e.key === "ArrowDown" || e.key === "Home" || e.key === "End")) {
    e.preventDefault();
    moveSel({ ArrowUp: "up", ArrowDown: "down", Home: "top", End: "bottom" }[e.key]);
    return;
  }
  if (e.key === "Delete") { e.preventDefault(); removeSelected(); }
  else if (e.key === " ") { e.preventDefault(); pauseOrResumeSelected(); }
  else if (e.key === "Enter" && focusId !== null) { e.preventDefault(); onRowDouble(focusId); }
  else if (e.ctrlKey && e.key.toLowerCase() === "a") { e.preventDefault(); visible.forEach((j) => selected.add(j.id)); render(); }
  else if (e.key === "ArrowDown" || e.key === "ArrowUp") {
    e.preventDefault();
    const ids = visible.map((j) => j.id);
    if (!ids.length) return;
    let i = ids.indexOf(focusId);
    i = i < 0 ? 0 : Math.max(0, Math.min(ids.length - 1, i + (e.key === "ArrowDown" ? 1 : -1)));
    if (!e.shiftKey) selected.clear();
    selected.add(ids[i]);
    focusId = ids[i];
    if (!e.shiftKey) anchorId = ids[i];
    render();
    rows.get(ids[i])?.scrollIntoView({ block: "nearest" });
  } else if (e.key === "Escape") { selected.clear(); if (picking) setPicking(false); else render(); }
});

// Pasting a link anywhere (outside a text box) opens the add dialog with it.
document.addEventListener("paste", (e) => {
  if (document.querySelector("dialog[open]")) return;
  if (/^(INPUT|TEXTAREA)$/.test(document.activeElement?.tagName)) return;
  if (addFromText(e.clipboardData?.getData("text") || "")) e.preventDefault();
});

/** A magnet link, one link, or text with links in it: the dialog that adds it. */
function addFromText(text) {
  text = text.trim();
  if (/^magnet:\?/i.test(text)) openTorrent(text);
  else if (/^(https?|s?ftp):\/\/\S+$/i.test(text) && !BATCH_RANGE.test(text)) openAdd(text);
  else if (linksIn(text).length === 1) openAdd(linksIn(text)[0]);
  else if (linksIn(text).length) openBatch(text);
  else return false;
  return true;
}

// Text shared to dm's Android app from another app (Share → dm; MainActivity.kt): as if
// pasted. Shared from a browser it is often the page's title, then its link. "wait" while
// the page has no list yet or a dialog is open (MainActivity tries again).
window.dmShared = (text) => {
  if (!stateSeen || document.querySelector("dialog[open]")) return "wait";
  closeMenu();
  showSheet(false);
  setPicking(false);
  if (!addFromText(text)) toast(t("No download link in what was shared"));
  return "ok";
};

// Clicking empty table space clears the selection.
$("table-wrap").addEventListener("mousedown", (e) => {
  if (e.target === $("table-wrap") || e.target.closest(".empty")) { selected.clear(); render(); }
});

// ---------------------------------------------------------------------------
// Details pane
// ---------------------------------------------------------------------------

function tabsFor(j) {
  if (!j) return [];
  const list = [["general", N_("General")], ["networks", N_("Networks")]];
  if (j.kind === "torrent") list.push(["peers", N_("Peers"), j.peers?.connected], ["files", N_("Files"), j.files?.length], ["trackers", N_("Trackers")]);
  else list.push(["servers", N_("Servers"), (j.sources || []).length]);
  return list;
}

// A server's state as shown (the state itself is its pill's class).
const SOURCE_STATE = {
  active: N_("active"), starting: N_("waiting for data"), parked: N_("parked"), dropped: N_("dropped"), idle: N_("idle"),
};

/** The header cells of the table in `box`, in order ("" for none). */
function setHeads(box, texts) {
  box.querySelectorAll("th").forEach((th, i) => setText(th, texts[i] ?? ""));
}

let detailsKey = "";

function renderDetails() {
  // The focused download, while it is selected (Escape or a click on empty space clears both).
  const j = view.jobs.find((x) => x.id === focusId && selected.has(x.id)) || (selected.size === 1 ? sel()[0] : null);
  const tabs = tabsFor(j);
  if (j && !tabs.some((t) => t[0] === prefs.tab)) prefs.tab = "general";
  const tabBar = $("tabs");
  const key = tabs.map((t) => t[0]).join("|");
  if (tabBar.dataset.key !== key) {
    tabBar.dataset.key = key;
    tabBar.replaceChildren(...tabs.map(([k, label]) => {
      const b = el("button", "tab");
      b.dataset.tab = k;
      b.append(el("span", null, t(label)), el("span", "badge"));
      b.addEventListener("click", () => { prefs.tab = k; savePrefs(); renderDetails(); });
      return b;
    }));
  }
  tabBar.querySelectorAll(".tab").forEach((b) => {
    const t = tabs.find((x) => x[0] === b.dataset.tab);
    b.classList.toggle("on", b.dataset.tab === prefs.tab);
    const badge = b.querySelector(".badge");
    badge.hidden = !t || !t[2];
    setText(badge, t && t[2] ? String(t[2]) : "");
  });
  const body = $("tab-body");
  if (!j) {
    if (detailsKey !== "none") {
      detailsKey = "none";
      body.replaceChildren(el("p", "muted pad", selected.size > 1 ? tn(selected.size, "{n} download selected.", "{n} downloads selected.") : t("Select a download to see its details.")));
    }
    return;
  }
  const want = `${j.id}:${prefs.tab}`;
  if (detailsKey !== want) {
    detailsKey = want;
    body.replaceChildren(buildTab(prefs.tab, j));
  }
  updateTab(prefs.tab, j, body);
}

function buildTab(tab, j) {
  const box = el("div", `tab-${tab}`);
  if (tab === "general") {
    box.innerHTML = `<div class="big-bar"></div><div class="legend"></div><p class="error-line" hidden></p><dl class="kv"></dl>`;
    box.querySelector(".big-bar").append(progressBar(j, true));
  } else if (tab === "networks") {
    box.innerHTML = `<table class="grid"><thead><tr><th></th><th class="num"></th><th class="num"></th><th class="num"></th><th></th><th></th></tr></thead><tbody></tbody></table>`;
    setHeads(box, [t("Network"), t("Speed"), t("Connections"), t("Data"), t("Share"), t("Note")]);
  } else if (tab === "servers") {
    box.innerHTML = `<table class="grid"><thead><tr><th></th><th></th><th class="num"></th><th class="num"></th><th class="num"></th><th></th><th></th></tr></thead><tbody></tbody></table>
      <div class="servers-foot"><input id="srv-in" type="url" spellcheck="false">
      <button class="btn small" id="srv-add"></button><button class="btn small" id="srv-find"></button></div>
      <p class="muted small pad" style="padding-top:0"></p>`;
    setHeads(box, [t("Server"), t("State"), t("Speed"), t("Conns"), t("Data"), t("Networks"), ""]);
    box.querySelector("#srv-in").placeholder = t("Add a server: another link to the same file");
    setText(box.querySelector("#srv-add"), t("Add"));
    setText(box.querySelector("#srv-find"), t("Find mirrors"));
    setText(box.querySelector(".servers-foot + p"), t("Adding or removing a server restarts the download at once on the new set; it carries on from where it was."));
    const add = async (urls) => {
      try { await call("add_mirrors", { id: j.id, urls }); $("srv-in").value = ""; refresh(); toast(tn(urls.length, "Server added", "{n} servers added")); }
      catch (e) { toast(String(e)); }
    };
    box.querySelector("#srv-add").addEventListener("click", () => { const v = $("srv-in").value.trim(); if (v) add([v]); });
    box.querySelector("#srv-in").addEventListener("keydown", (e) => { if (e.key === "Enter") { e.preventDefault(); const v = e.target.value.trim(); if (v) add([v]); } });
    box.querySelector("#srv-find").addEventListener("click", async (e) => {
      const b = e.currentTarget;
      b.disabled = true;
      setText(b, t("Looking…"));
      try {
        const r = await call("find_mirrors", { url: j.url });
        const have = new Set([j.url, ...(j.mirrors || [])]);
        const fresh = r.found.mirrors.map((m) => m.url).filter((u) => !have.has(u));
        if (!fresh.length) { toast(t("No other servers found")); return; }
        setText(b, tn(fresh.length, "Testing {n}…", "Testing {n}…"));
        const tested = await call("test_mirrors", { urls: fresh, size: j.total ?? null });
        const ok = tested.results.filter((x) => x.ok).map((x) => x.url);
        if (ok.length) add(ok);
        else toast(tn(fresh.length, "Found {n}, but none had the same file", "Found {n}, but none had the same file"));
      } catch (err) { toast(String(err)); }
      finally { b.disabled = false; setText(b, t("Find mirrors")); }
    });
  } else if (tab === "peers") {
    box.innerHTML = `<table class="grid"><thead><tr><th></th><th></th><th></th><th class="num"></th><th class="num"></th><th class="num"></th></tr></thead><tbody></tbody></table>`;
    setHeads(box, [t("Peer"), t("Network"), t("Client"), t("Down"), t("Up"), t("Has")]);
  } else if (tab === "files") {
    box.innerHTML = `<div class="pieces-row"><span class="muted small pieces-label"></span><div class="pieces"></div></div>` +
      `<table class="grid"><thead><tr><th></th><th></th><th class="num"></th><th></th><th></th></tr></thead><tbody></tbody></table>`;
    setHeads(box, ["", t("File"), t("Size"), t("Progress"), t("Priority")]);
    box.querySelector("th").title = t("Download this file");
  } else if (tab === "trackers") {
    box.innerHTML = `<table class="grid"><thead><tr><th></th><th></th><th></th></tr></thead><tbody></tbody></table>` +
      `<form class="row tight pad tracker-add"><input type="text" placeholder="udp://tracker.example.org:1337/announce" spellcheck="false"><button class="btn" type="submit"></button></form>`; // i18n: literal
    setHeads(box, [t("Tracker"), t("Status"), ""]);
    setText(box.querySelector("form button"), t("Add tracker"));
    const form = box.querySelector("form");
    form.addEventListener("submit", async (e) => {
      e.preventDefault();
      const input = form.querySelector("input");
      const add = input.value.split(/\s+/).filter(Boolean);
      if (!add.length) return;
      const now = (view.jobs.find((x) => x.id === j.id)?.trackers || []).map((t) => t.url || t);
      try { await call("set_trackers", { id: j.id, trackers: [...now, ...add] }); input.value = ""; } catch (err) { toast(String(err)); }
      refresh();
    });
  }
  return box;
}

function kvPairs(j) {
  const f = j.finished;
  const pairs = [
    [N_("Saved to"), j.out, "wrap full"],
    [j.kind === "torrent" ? N_("Source") : N_("Link"), j.kind === "torrent" ? (j.info_hash ? t("info hash {hash}", { hash: j.info_hash }) : t("magnet")) : j.url, "wrap full"],
    [N_("Size"), j.total ? fmtBytes(j.total) : j.parts ? t("unknown yet (segment {part} of {parts})", { part: j.parts[0], parts: j.parts[1] }) : t("unknown yet")],
    [N_("Downloaded"), fmtBytes(j.done)],
    [N_("Status"), statusText(j)],
    [N_("Time downloading"), fmtSecs(j.active_secs)],
  ];
  if (j.state === "running") pairs.push([N_("Speed"), fmtBps(j.bps)], [N_("Time left"), j.eta ? fmtSecs(j.eta) : "–"]);
  if (f) pairs.push([N_("Average speed"), fmtBps(f.bps)], [NC_("time", "Finished"), fmtWhen(j.completed)]);
  if (f && f.resumed) pairs.push([N_("Already on disk"), fmtBytes(f.resumed)]);
  if (j.kind === "torrent") pairs.push([N_("Uploaded"), fmtBytes(j.uploaded || 0)],
    [N_("Ratio"), t("{ratio} ({rule})", { ratio: num(j.ratio ?? 0, 2), rule: shareRule(j) })],
    [N_("Time shared"), fmtSecs(j.seeded_secs || 0)],
    [N_("Network"), j.network || view.torrent_network || t("none (waiting)")]);
  else if (j.kind === "stream") pairs.push([N_("Stream"), t("HLS or DASH: its segments joined into one file")]);
  else pairs.push([N_("Servers"), String(1 + (j.mirrors || []).length)]);
  if (j.note) pairs.push([N_("Note"), j.note, "wrap full"]);
  if ((j.sends || []).length) pairs.push([N_("From the browser"), t("sends its {headers} to {host}", { headers: j.sends.join(", "), host: hostOf(j.url) }), "wrap full"]);
  if (j.kind !== "stream") pairs.push(["SHA-256", j.sha256 || (j.kind === "torrent" ? t("checked piece by piece") : t("not given")), "wrap full"]); // i18n: literal (the hash's name)
  pairs.push([N_("Added"), fmtWhen(j.added)]);
  return pairs;
}

function updateTab(tab, j, body) {
  if (tab === "general") {
    updateBar(body.querySelector(".bar"), j);
    const legend = body.querySelector(".legend");
    const sum = (j.nets || []).reduce((a, n) => a + n.bytes, 0);
    const lkey = (j.nets || []).map((n) => `${n.name}:${n.bytes}`).join("|");
    if (legend.dataset.key !== lkey) {
      legend.dataset.key = lkey;
      legend.replaceChildren(...(j.nets || []).filter((n) => n.bytes > 0).map((n) => {
        const s = el("span");
        const i = el("i");
        i.style.background = colourOf(n.name);
        s.append(i, el("b", null, n.name), el("span", "muted", ` ${fmtBytes(n.bytes)} (${pctText(Math.round((n.bytes * 100) / (sum || 1)))})`));
        return s;
      }));
    }
    const err = body.querySelector(".error-line");
    err.hidden = !j.error;
    setText(err, j.error || "");
    const kv = body.querySelector(".kv");
    const pairs = kvPairs(j);
    const key = pairs.map((p) => p[0]).join("|");
    if (kv.dataset.key !== key) {
      kv.dataset.key = key;
      kv.replaceChildren(...pairs.flatMap(([k, , c]) => [el("dt", null, t(k)), el("dd", c || "")]));
    }
    const dds = kv.querySelectorAll("dd");
    pairs.forEach((p, i) => { setText(dds[i], p[1]); dds[i].title = p[1]; });
  } else if (tab === "networks") {
    const tb = body.querySelector("tbody");
    const sum = (j.nets || []).reduce((a, n) => a + n.bytes, 0);
    tb.replaceChildren(...(j.nets || []).map((n) => {
      const tr = el("tr");
      const name = el("td");
      const sw = el("i");
      sw.style.cssText = `display:inline-block;width:10px;height:10px;border-radius:2px;margin-right:7px;background:${colourOf(n.name)}`;
      name.append(sw, el("span", null, n.name));
      const share = el("td");
      const mb = el("span", "minibar"), fill = el("i");
      fill.style.width = `${(n.bytes * 100) / (sum || 1)}%`;
      fill.style.background = colourOf(n.name);
      mb.append(fill);
      share.append(mb, el("span", "muted", ` ${pctText(Math.round((n.bytes * 100) / (sum || 1)))}`));
      tr.append(name, el("td", "num", fmtBps(n.bps)), el("td", "num", n.connections ? String(n.connections) : "–"),
        el("td", "num", fmtBytes(n.bytes)), share, el("td", "muted", n.note || ""));
      return tr;
    }));
    if (!(j.nets || []).length) tb.replaceChildren(rowNote(6, t("No network has carried data for this download yet.")));
  } else if (tab === "servers") {
    const tb = body.querySelector("tbody");
    const sources = j.sources || [];
    tb.replaceChildren(...sources.map((s) => {
      const tr = el("tr");
      const host = el("td", "url");
      host.append(el("b", null, s.server), s.primary ? el("span", "muted small", "  " + t("link you added")) : "");
      host.title = s.url;
      const state = el("td");
      const pill = el("span", `pill ${s.state}`, SOURCE_STATE[s.state] ? t(SOURCE_STATE[s.state]) : s.state);
      if (s.note) pill.title = s.note;
      state.append(pill);
      const nets = el("td");
      for (const n of s.networks || []) {
        const i = el("i");
        i.style.cssText = `display:inline-block;width:9px;height:9px;border-radius:2px;margin-right:3px;background:${colourOf(n.name)}`;
        i.title = tn(n.connections, "{network}: {speed}, {n} conn", "{network}: {speed}, {n} conn", { network: n.name, speed: fmtBps(n.bps) });
        nets.append(i);
      }
      const act = el("td");
      if (!s.primary && j.state !== "done") {
        const rm = el("button", "link small danger", t("remove"));
        rm.addEventListener("click", () => call("remove_mirror", { id: j.id, url: s.url }).then(refresh).catch((e) => toast(String(e))));
        act.append(rm);
      }
      const copyB = el("button", "link small", t("copy"));
      copyB.style.marginLeft = "8px";
      copyB.addEventListener("click", () => copy(s.url));
      act.append(copyB);
      tr.append(host, state, el("td", "num", fmtBps(s.bps)), el("td", "num", s.connections ? String(s.connections) : "–"),
        el("td", "num", fmtBytes(s.bytes)), nets, act);
      return tr;
    }));
    body.querySelector(".servers-foot").hidden = j.state === "done";
  } else if (tab === "peers") {
    const tb = body.querySelector("tbody");
    const peers = j.peer_list || [];
    tb.replaceChildren(...peers.map((p) => {
      const tr = el("tr");
      tr.append(el("td", null, p.addr), el("td", null, p.network || "–"), el("td", "muted", p.client || ""),
        el("td", "num", fmtBps(p.down_bps)), el("td", "num", fmtBps(p.up_bps)), el("td", "num", p.has !== undefined ? pctText(Math.round(p.has * 100)) : ""));
      return tr;
    }));
    if (!peers.length) tb.replaceChildren(rowNote(6, j.peers ? tn(j.peers.connected, "{n} connected, {known} known.", "{n} connected, {known} known.", { known: j.peers.seen || 0 }) : t("No peers yet.")));
  } else if (tab === "files") {
    const tb = body.querySelector("tbody");
    const cells = j.pieces || [];
    const done = j.state === "done" && !cells.length;
    const strip = body.querySelector(".pieces");
    const key = done ? "done" : cells.join(",");
    if (strip.dataset.key !== key) {
      strip.dataset.key = key;
      strip.replaceChildren(...(done ? [255] : cells).map((v) => { const c = el("i"); c.style.opacity = String(0.08 + (v / 255) * 0.92); return c; }));
    }
    setText(body.querySelector(".pieces-label"), j.piece_count ? t("Pieces ({count})", { count: j.piece_count }) : done ? t("Pieces") : t("Pieces: shown while it runs"));
    // Not while a priority list is open: rebuilding it would close it.
    if (tb.contains(document.activeElement) && document.activeElement.tagName === "SELECT") return;
    const files = j.files || [];
    tb.replaceChildren(...files.map((f) => {
      const tr = el("tr");
      const box = el("input");
      box.type = "checkbox";
      box.checked = f.wanted !== false;
      box.title = t("Download this file");
      box.addEventListener("change", async () => {
        const wanted = [...tb.querySelectorAll("input[type=checkbox]")].filter((b) => b.checked).map((b) => Number(b.dataset.i));
        try { await call("set_files", { id: j.id, wanted }); } catch (e) { toast(String(e)); }
        refresh();
      });
      box.dataset.i = String(f.index);
      const p = el("td");
      const mb = el("span", "minibar"), fill = el("i");
      fill.style.width = `${f.size ? (f.done * 100) / f.size : 0}%`;
      mb.append(fill);
      p.append(mb, el("span", "muted", ` ${pctText(f.size ? Math.floor((f.done * 100) / f.size) : 0)}`));
      if (f.wanted === false) p.replaceChildren(el("span", "muted", f.done ? t("skipped ({size} kept)", { size: fmtBytes(f.done) }) : t("skipped")));
      const pri = el("select", "tiny");
      for (const [v, label] of [["high", N_("First")], ["normal", N_("Normal")], ["low", N_("Last")]]) {
        const o = el("option", null, t(label));
        o.value = v;
        pri.append(o);
      }
      pri.value = f.priority || "normal";
      pri.disabled = f.wanted === false;
      pri.addEventListener("change", async () => {
        try { await call("set_priority", { id: j.id, files: [f.index], priority: pri.value }); } catch (e) { toast(String(e)); }
        pri.blur();
        refresh();
      });
      const c0 = el("td"), c4 = el("td");
      c0.append(box);
      c4.append(pri);
      tr.append(c0, el("td", "url", f.path), el("td", "num", fmtBytes(f.size)), p, c4);
      return tr;
    }));
    if (!files.length) tb.replaceChildren(rowNote(5, t("The file list comes with the torrent's metadata, from peers.")));
  } else if (tab === "trackers") {
    const tb = body.querySelector("tbody");
    const list = (j.trackers || []).map((t) => t.url || t);
    const key = list.join(" ") + (j.trackers || []).map((t) => t.status || "").join("|");
    if (tb.dataset.key !== key) {
      tb.dataset.key = key;
      tb.replaceChildren(...(j.trackers || []).map((tk) => {
        const tr = el("tr");
        const rm = el("button", "link small", t("Remove"));
        rm.type = "button";
        rm.addEventListener("click", async () => {
          try { await call("set_trackers", { id: j.id, trackers: list.filter((u) => u !== (tk.url || tk)) }); } catch (err) { toast(String(err)); }
          refresh();
        });
        const c = el("td");
        c.append(rm);
        tr.append(el("td", "url", tk.url || tk), el("td", "muted", tk.status || ""), c);
        return tr;
      }));
      if (!list.length) tb.replaceChildren(rowNote(3, t("No trackers: peers are found through the DHT and other peers.")));
    }
  }
}

function rowNote(span, text) {
  const tr = el("tr"), td = el("td", "muted", text);
  td.colSpan = span;
  tr.append(td);
  return tr;
}

// Splitter
(() => {
  const d = $("details");
  d.style.height = `${prefs.detailsH}px`;
  let startY = 0, startH = 0;
  const move = (e) => {
    const h = Math.max(110, Math.min(innerHeight - 220, startH + (startY - e.clientY)));
    d.style.height = `${h}px`;
    prefs.detailsH = h;
  };
  $("splitter").addEventListener("mousedown", (e) => {
    startY = e.clientY; startH = d.offsetHeight;
    document.addEventListener("mousemove", move);
    document.addEventListener("mouseup", () => { document.removeEventListener("mousemove", move); savePrefs(); }, { once: true });
    e.preventDefault();
  });
})();

// ---------------------------------------------------------------------------
// Status bar
// ---------------------------------------------------------------------------

/** A time dm gives as "23:00", or "Tue 23:00" on another day (schedule.rs), with the day's
 * name in the language. */
function fmtNext(s) {
  const m = /^(Mon|Tue|Wed|Thu|Fri|Sat|Sun) (\d\d:\d\d)$/.exec(s || "");
  return m ? t("{day} {time}", { day: t(m[1]), time: m[2] }) : s;
}

function renderStatus() {
  const n = view.jobs.length, running = view.jobs.filter((j) => j.state === "running").length;
  setText($("st-count"), n ? tn(n, "{n} download", "{n} downloads") + (running ? ` · ${tn(running, "{n} running", "{n} running")}` : "") : t("No downloads"));
  const ma = $("max-active");
  if (document.activeElement !== ma) ma.value = String(view.max_active);
  setText($("st-lookup"), view.lookup_network ? t("Lookups over {network}", { network: view.lookup_network }) : "");
  const sch = view.schedule, bits = [];
  if (sch?.on) bits.push(view.schedule_open ? t("Scheduled {window}: running now", { window: schWindow(sch) }) : t("Scheduled: starts {when}", { when: fmtNext(view.schedule_next) }));
  const done = {
    quit: N_("dm quits when the queue is done"),
    sleep: N_("the computer sleeps when the queue is done"),
    shutdown: N_("the computer shuts down when the queue is done"),
  }[view.when_done];
  if (done) bits.push(t(done));
  $("st-schedule").hidden = !bits.length;
  setText($("st-schedule"), bits.join(" · "));
  const slow = view.slow;
  $("st-slow").classList.toggle("on", !!slow?.on);
  setText($("st-slow"), `🐢 ${slow?.on ? (slow.next ? t("Slow mode until {when}", { when: fmtNext(slow.next) }) : t("Slow mode")) : t("Slow mode off")}`);
  const used = view.networks.filter((x) => x.used > 0).map((x) => `${x.name} ${fmtBytes(x.used)}`).join(" · ");
  setText($("st-data"), used ? t("Data used: {used}", { used }) : "");
  $("st-data").title = $("st-data").textContent;
}

// ---------------------------------------------------------------------------
// Schedule dialog
// ---------------------------------------------------------------------------

const DAY_NAMES = [N_("Mon"), N_("Tue"), N_("Wed"), N_("Thu"), N_("Fri"), N_("Sat"), N_("Sun")];
const hhmm = (min) => `${String(Math.floor(min / 60)).padStart(2, "0")}:${String(min % 60).padStart(2, "0")}`;
const minutesOf = (t) => { const [h, m] = t.split(":").map(Number); return h * 60 + m; };

// "23:00–06:00", "23:00–06:00 on weekdays", "all day on Sat, Sun"
function schWindow(s) {
  const d = s.days & 0x7f, allDay = s.start === s.stop;
  const time = allDay ? "" : `${hhmm(s.start)}–${hhmm(s.stop)}`;
  if (d === 0x7f) return allDay ? t("all day") : time;
  if (d === 0x1f) return allDay ? t("all day on weekdays") : t("{time} on weekdays", { time });
  if (d === 0x60) return allDay ? t("all day at weekends") : t("{time} at weekends", { time });
  const days = DAY_NAMES.filter((_, i) => s.days & (1 << i)).map((x) => t(x)).join(", ");
  return allDay ? t("all day on {days}", { days }) : t("{time} on {days}", { time, days });
}

for (const id of ["sch-days", "slow-days"]) (function buildDays() {
  const box = $(id);
  DAY_NAMES.forEach((d, i) => {
    const l = el("label");
    const c = el("input");
    c.type = "checkbox";
    c.dataset.bit = String(i);
    l.append(c, t(d));
    box.append(l);
  });
})();

function syncSchedule() {
  $("sch-times").disabled = !$("sch-on").checked;
  $("slow-times").disabled = !$("slow-on-times").checked;
}
$("sch-on").addEventListener("change", syncSchedule);
$("slow-on-times").addEventListener("change", syncSchedule);

function syncDoneNote() {
  $("sch-done-note").hidden = !["sleep", "shutdown"].includes($("sch-done").value);
}
$("sch-done").addEventListener("change", syncDoneNote);
// A phone can't be put to sleep or shut down by dm.
if (tauri || remote) call("can_power").then((can) => {
  if (!can) for (const o of $("sch-done").querySelectorAll("[data-power]")) o.remove();
  // Nor can a phone's downloads go through a proxy yet.
  if (!can) $("s-proxy-field").hidden = true;
}, () => {});

// ---------------------------------------------------------------------------
// Sleep or shut down when the queue is done: a minute's warning, with Cancel.
// ---------------------------------------------------------------------------

const power = { timer: 0 };

async function showPower() {
  let p = null;
  try { p = await call("power_pending"); } catch (e) { console.error(e); }
  clearInterval(power.timer);
  const d = $("dlg-power");
  if (!p) { if (d.open) d.close(); return; }
  const sleep = p.action === "sleep";
  setText($("pw-now"), sleep ? t("Sleep now") : t("Shut down now"));
  const end = Date.now() + p.in_secs * 1000;
  const tick = () => {
    const s = Math.max(0, Math.round((end - Date.now()) / 1000));
    setText($("pw-text"), sleep ? t("The computer goes to sleep in {secs} s.", { secs: s })
      : t("The computer shuts down in {secs} s. dm saves its list and quits first; save your work in other programs.", { secs: s }));
    if (s === 0) { clearInterval(power.timer); if (d.open) d.close(); }
  };
  tick();
  power.timer = setInterval(tick, 1000);
  if (!d.open) d.showModal();
}

$("power-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  clearInterval(power.timer);
  await call("cancel_power");
  $("dlg-power").close();
  toast(t("Cancelled"));
  refresh();
});
$("pw-now").addEventListener("click", async () => {
  clearInterval(power.timer);
  $("dlg-power").close();
  await call("power_now");
});
// Escape is Cancel too.
$("dlg-power").addEventListener("cancel", (e) => { e.preventDefault(); $("power-form").requestSubmit(); });
if (tauri?.event) tauri.event.listen("dm://power", showPower);
if (tauri || remote) showPower();
// The window is told when a countdown starts; a remote page looks now and then. It can't
// skip the minute.
if (remote) {
  setInterval(() => { if (!$("dlg-power").open) showPower(); }, 5000);
  $("pw-now").hidden = true;
  for (const e of document.querySelectorAll("[data-desktop]")) e.hidden = true;
}
// On the computer only (not from a phone's browser): the history and the list's file.
if (remote) for (const e of document.querySelectorAll("[data-local]")) e.hidden = true;

// Removed downloads

let removed = [];

async function openHistory() {
  try { removed = await call("history"); } catch (e) { toast(String(e)); return; }
  $("h-search").value = "";
  renderHistory();
  $("dlg-history").showModal();
}

function renderHistory() {
  const q = $("h-search").value.trim().toLowerCase();
  const rows = removed.filter((r) => !q || r.name.toLowerCase().includes(q) || r.link.toLowerCase().includes(q));
  $("h-clear").disabled = !removed.length;
  if (!rows.length) {
    $("h-list").replaceChildren(el("div", "empty muted small", removed.length ? t("Nothing matches.") : t("No downloads have been removed.")));
    return;
  }
  $("h-list").replaceChildren(...rows.slice(0, 300).map((r) => {
    const row = el("div", "feed-item");
    const name = el("span", "t", r.name || r.link);
    name.title = r.out ? `${r.link}\n${r.out}` : r.link;
    const info = [r.size != null ? fmtBytes(r.size) : null, r.finished ? t("finished") : t("not finished"), t("removed {when}", { when: fmtWhen(r.removed) })].filter(Boolean).join(" · ");
    const cp = el("button", "link small", t("Copy link"));
    cp.type = "button";
    cp.addEventListener("click", () => copy(r.link));
    const again = el("button", "btn small", t("Add again"));
    again.type = "button";
    again.disabled = !r.link;
    again.addEventListener("click", () => { $("dlg-history").close(); if (r.kind === "torrent") openTorrent(r.link); else openAdd(r.link); });
    const forget = el("button", "icon-btn", "✕");
    forget.type = "button";
    forget.title = t("Forget it");
    forget.setAttribute("aria-label", t("Forget {name}", { name: r.name }));
    forget.addEventListener("click", async () => {
      try { await call("forget_removed", { id: r.id }); } catch (e) { toast(String(e)); return; }
      removed = removed.filter((x) => x.id !== r.id);
      renderHistory();
    });
    row.append(el("span", "ico", r.kind === "torrent" ? "🧲" : catIcon(categoryOf(r.name))), name, el("span", "muted small", info), cp, again, forget);
    return row;
  }));
  if (rows.length > 300) $("h-list").append(el("div", "empty muted small", tn(rows.length - 300, "and {n} more: search to find them", "and {n} more: search to find them")));
}

$("open-history").addEventListener("click", openHistory);
$("h-search").addEventListener("input", renderHistory);
$("h-clear").addEventListener("click", async () => {
  if (!removed.length || !(await confirmBox(t("Clear the history?"), t("dm forgets every removed download listed here. No file is touched."), t("Clear")))) return;
  try { await call("forget_removed", { id: null }); } catch (e) { toast(String(e)); return; }
  removed = [];
  renderHistory();
});

// The download list in a file

$("s-export").addEventListener("click", async () => {
  try { toast(t("Saved the list in {path}", { path: await call("export_list") })); } catch (e) { toast(String(e)); }
});
$("s-import").addEventListener("change", async (ev) => {
  const f = ev.target.files[0];
  ev.target.value = "";
  if (!f) return;
  if (f.size > 64 * 1024 * 1024) { toast(t("The file is too big for a download list")); return; }
  let r;
  try { r = await call("import_list", { text: await f.text() }); } catch (e) { toast(String(e)); return; }
  await refresh();
  const parts = [tn(r.added, "Added {n} download, paused", "Added {n} downloads, paused")];
  if (r.skipped) parts.push(tn(r.skipped, "{n} already in the list", "{n} already in the list"));
  if (r.finished) parts.push(tn(r.finished, "{n} finished ones left out", "{n} finished ones left out"));
  toast(parts.join("; "));
  if (r.failed.length) {
    const more = r.failed.length > 12 ? `\n${tn(r.failed.length - 12, "…and {n} more", "…and {n} more")}` : "";
    confirmBox(tn(r.failed.length, "{n} couldn't be added", "{n} couldn't be added"), r.failed.slice(0, 12).join("\n") + more, t("OK"));
  }
});

function openSchedule() {
  const s = view.schedule || { on: false, days: 0x7f, start: 0, stop: 360 };
  $("sch-on").checked = s.on;
  for (const c of $("sch-days").querySelectorAll("input")) c.checked = !!(s.days & (1 << Number(c.dataset.bit)));
  $("sch-start").value = hhmm(s.start);
  $("sch-stop").value = hhmm(s.stop);
  $("sch-done").value = view.when_done || "nothing";
  const slow = view.slow || { limits: {}, schedule: { on: false, days: 0x7f, start: 0, stop: 360 } };
  const kibOf = (v) => v ? String(Math.round(v / 1024)) : "";
  $("slow-web").value = kibOf(slow.limits.web);
  $("slow-down").value = kibOf(slow.limits.down);
  $("slow-up").value = kibOf(slow.limits.up);
  $("slow-on-times").checked = slow.schedule.on;
  for (const c of $("slow-days").querySelectorAll("input")) c.checked = !!(slow.schedule.days & (1 << Number(c.dataset.bit)));
  $("slow-start").value = hhmm(slow.schedule.start);
  $("slow-stop").value = hhmm(slow.schedule.stop);
  syncDoneNote();
  $("sch-error").hidden = true;
  syncSchedule();
  $("dlg-schedule").showModal();
}

$("sch-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  let days = 0;
  for (const c of $("sch-days").querySelectorAll("input")) if (c.checked) days |= 1 << Number(c.dataset.bit);
  const schedule = { on: $("sch-on").checked, days, start: minutesOf($("sch-start").value), stop: minutesOf($("sch-stop").value) };
  let slowDays = 0;
  for (const c of $("slow-days").querySelectorAll("input")) if (c.checked) slowDays |= 1 << Number(c.dataset.bit);
  const kib = (id) => { const v = $(id).value.trim(); return v === "" ? null : Math.round(Number(v) * 1024); };
  const slow = {
    limits: { web: kib("slow-web"), down: kib("slow-down"), up: kib("slow-up") },
    schedule: { on: $("slow-on-times").checked, days: slowDays, start: minutesOf($("slow-start").value), stop: minutesOf($("slow-stop").value) },
  };
  try {
    await call("set_schedule", { schedule });
    await call("set_slow_settings", slow);
    await call("set_when_done", { when: $("sch-done").value });
    $("dlg-schedule").close();
    refresh();
  } catch (err) { showErr("sch-error", String(err)); }
});

// ---------------------------------------------------------------------------
// Add-link dialog
// ---------------------------------------------------------------------------

const add = {
  dlg: $("dlg-add"),
  // url -> { url, origin, checked, test }
  servers: new Map(),
  found: null,
  lookupFor: "",
  token: 0,
};

for (const d of document.querySelectorAll("dialog")) {
  d.addEventListener("click", (e) => { if (e.target.closest("[data-close]")) d.close(); });
}

// `caught`: a link the browser extension caught (its cookies stay in the app; the page
// only has the token that names them).
function openAdd(url, caught) {
  add.servers.clear();
  add.found = caught?.size ? { size: caught.size, mirrors: [], notes: [] } : null;
  add.lookupFor = "";
  add.token++;
  add.caught = caught || null;
  add.primaryTest = null;
  $("a-url").value = url || "";
  const b = $("a-browser");
  b.hidden = !caught;
  if (caught) {
    const to = { host: hostOf(caught.url) };
    const sends = caught.cookies && caught.referrer ? t("dm sends its cookies and the page's address to {host} only, as the browser would.", to)
      : caught.cookies ? t("dm sends its cookies to {host} only, as the browser would.", to)
      : caught.referrer ? t("dm sends the page's address to {host} only, as the browser would.", to) : "";
    setText(b, (caught.referrer ? t("Caught in your browser on {host}.", { host: hostOf(caught.referrer) }) : t("Caught in your browser.")) +
      (sends ? ` ${sends}` : ""));
  }
  $("a-sha").value = "";
  setText($("a-sha-from"), "");
  $("a-folder").value = view.folder || "";
  $("a-folder-note").hidden = !view.by_category;
  $("a-error").hidden = true;
  add.dupOk = null;
  $("a-mirror-in").value = "";
  $("a-paused").checked = false;
  $("a-notes").replaceChildren();
  setText($("a-lookup-status"), "");
  updateAddFile();
  renderAddServers();
  add.dlg.showModal();
  $("a-url").focus();
  if (url) lookupMirrors();
}

// The browser's headers and file name go with the link it caught, not another one.
function caughtFor(url) {
  return add.caught && add.caught.url === url ? add.caught : null;
}

// An HLS playlist or a DASH manifest: downloaded as a video stream (see stream.rs). Known by its address,
// or by the type the browser saw for it.
function isStreamUrl(url) {
  if (/mpegurl|dash\+xml/i.test(caughtFor(url)?.mime || "")) return true;
  try { return /\.(m3u8?|mpd)$/i.test(new URL(url).pathname); } catch { return false; }
}

// FTP and SFTP: no mirrors (and no stream).
function isFtpUrl(url) {
  try { return ["ftp:", "sftp:"].includes(new URL(url).protocol); } catch { return false; }
}

function updateAddFile() {
  const url = $("a-url").value.trim();
  const stream = !isFtpUrl(url) && isStreamUrl(url);
  $("a-stream").hidden = !stream;
  $("a-mirrors-box").hidden = stream || isFtpUrl(url);
  $("a-sha-field").hidden = stream;
  let name = fileNameOf(url) && (caughtFor(url)?.file_name || fileNameOf(url));
  // Saved as a video (.ts or .mp4, by what the stream holds).
  if (name && stream) name = name.replace(/\.(m3u8?|mpd)$/i, ".mp4");
  setText($("a-name"), name || t("Paste or type a link"));
  const cat = name ? categoryOf(name) : "Other"; // i18n: literal (an id)
  setText($("a-cat-icon"), name ? catIcon(cat) : "🔗");
  const size = add.found?.size;
  setText($("a-size"), name ? `${catLabel(cat)}${size ? ` · ${fmtBytes(size)}` : ""} · ${t("from {host}", { host: hostOf(url) })}` : "");
}

let lookupTimer;
$("a-url").addEventListener("input", () => {
  updateAddFile();
  clearTimeout(lookupTimer);
  lookupTimer = setTimeout(lookupMirrors, 700);
});
$("a-find").addEventListener("click", () => lookupMirrors(true));
$("a-test").addEventListener("click", () => testServers());
$("a-mirror-add").addEventListener("click", addTypedMirror);
$("a-mirror-in").addEventListener("keydown", (e) => { if (e.key === "Enter") { e.preventDefault(); addTypedMirror(); } });

function addTypedMirror() {
  const v = $("a-mirror-in").value.trim();
  if (!fileNameOf(v) || isFtpUrl(v)) { toast(t("A server link starts with http:// or https://")); return; }
  if (!add.servers.has(v) && v !== $("a-url").value.trim()) add.servers.set(v, { url: v, origin: "you", checked: true, test: null });
  $("a-mirror-in").value = "";
  renderAddServers();
  testServers([v]);
}

async function lookupMirrors(force) {
  const url = $("a-url").value.trim();
  if (!fileNameOf(url) || isFtpUrl(url)) return;
  if (add.lookupFor === url && !force) return;
  add.lookupFor = url;
  const token = ++add.token;
  if (isStreamUrl(url)) { inspectStream(url, token); return; }
  // Drop suggestions for a different link; keep ones the user typed.
  for (const [k, s] of add.servers) if (s.origin !== "you") add.servers.delete(k);
  add.found = null;
  renderAddServers();
  $("a-status-spin")?.remove();
  setText($("a-lookup-status"), "");
  $("a-lookup-status").append(el("span", "spin"), " " + t("looking for mirrors and a checksum…"));
  $("a-find").disabled = true;
  try {
    const r = await call("find_mirrors", { url, browser: caughtFor(url)?.token ?? null });
    if (token !== add.token) return;
    add.found = { ...r.found, size: r.found.size ?? caughtFor(url)?.size ?? null };
    for (const m of r.found.mirrors) {
      if (!add.servers.has(m.url)) add.servers.set(m.url, { url: m.url, origin: m.origin, location: m.location, checked: m.origin !== "group", test: null });
    }
    if (r.found.sha256 && !$("a-sha").value.trim()) {
      $("a-sha").value = r.found.sha256;
      setText($("a-sha-from"), t("(found: {source})", { source: r.found.sha256_from }));
    }
    $("a-notes").replaceChildren(...r.found.notes.map((n) => el("li", null, n)));
    const n = r.found.mirrors.length;
    setText($("a-lookup-status"), n
      ? tn(n, "{n} other server found (over {network})", "{n} other servers found (over {network})", { network: r.network })
      : t("no other servers found (over {network})", { network: r.network }));
    updateAddFile();
    renderAddServers();
    // Testing fetches 256 KiB per server: done automatically except over a metered network.
    if (n && !view.lookup_metered) testServers();
  } catch (e) {
    if (token !== add.token) return;
    setText($("a-lookup-status"), t("lookup failed: {error}", { error: e }));
  } finally {
    if (token === add.token) $("a-find").disabled = false;
  }
}

async function testServers(only) {
  const url = $("a-url").value.trim();
  if (!fileNameOf(url)) return;
  const urls = only || [url, ...add.servers.keys()];
  if (!urls.length) return;
  const token = add.token;
  for (const u of urls) { const s = add.servers.get(u); if (s) s.test = "testing"; }
  if (urls.includes(url)) add.primaryTest = "testing";
  renderAddServers();
  $("a-test").disabled = true;
  try {
    // The link itself first: its size is what the mirrors must match.
    let size = add.found?.size ?? null;
    if (urls.includes(url)) {
      const r = await call("test_mirrors", { urls: [url], size: null, browser: caughtFor(url)?.token ?? null });
      if (token !== add.token) return;
      add.primaryTest = r.results[0];
      size = r.results[0].size ?? size;
      if (add.found) add.found.size = size; else add.found = { size, mirrors: [], notes: [] };
      updateAddFile();
    }
    const rest = urls.filter((u) => u !== url);
    if (rest.length) {
      const r = await call("test_mirrors", { urls: rest, size });
      if (token !== add.token) return;
      for (const res of r.results) {
        const s = add.servers.get(res.url);
        if (!s) continue;
        s.test = res;
        s.checked = res.ok;
      }
    }
  } catch (e) {
    toast(String(e));
  } finally {
    if (token === add.token) $("a-test").disabled = false;
    renderAddServers();
  }
}

function testCells(r) {
  const check = el("td"), ttfb = el("td", "num"), speed = el("td", "num");
  if (r === "testing") check.append(el("span", "spin"));
  else if (r && r.ok) check.append(el("span", "pill ok", t("same file")));
  else if (r) { const p = el("span", "pill bad", t("no")); p.title = r.problem || ""; check.append(p, el("span", "muted small", ` ${r.problem || ""}`)); }
  else check.append(el("span", "muted", "–"));
  if (r && r !== "testing") {
    setText(ttfb, r.ttfb_ms !== null && r.ttfb_ms !== undefined ? t("{n} ms", { n: r.ttfb_ms }) : "–");
    setText(speed, r.bps ? fmtBps(r.bps) : "–");
  }
  return [check, ttfb, speed];
}

function renderAddServers() {
  const url = $("a-url").value.trim();
  const tb = $("a-mirrors");
  const rowsOut = [];
  if (fileNameOf(url)) {
    const tr = el("tr", "primary");
    const c = el("td", "c-check");
    const box = el("input");
    box.type = "checkbox"; box.checked = true; box.disabled = true;
    box.title = t("The link you added defines the file");
    c.append(box);
    tr.append(c, el("td", "host", hostOf(url)), el("td", "muted", t("your link")), ...testCells(add.primaryTest));
    rowsOut.push(tr);
  }
  const ORIGIN = { metalink: N_("Metalink"), header: N_("server's list"), group: N_("mirror list"), you: N_("you") };
  for (const s of add.servers.values()) {
    const tr = el("tr");
    const c = el("td", "c-check");
    const box = el("input");
    box.type = "checkbox";
    box.checked = s.checked;
    box.addEventListener("change", () => { s.checked = box.checked; });
    c.append(box);
    const host = el("td", "host", hostOf(s.url) + (s.location ? ` (${s.location})` : ""));
    host.title = s.url;
    tr.append(c, host, el("td", "muted", ORIGIN[s.origin] ? t(ORIGIN[s.origin]) : s.origin), ...testCells(s.test));
    rowsOut.push(tr);
  }
  tb.replaceChildren(...rowsOut);
  $("a-test").disabled = !fileNameOf(url);
}

// "Already in the list", one sentence per state (as statusText shows a bare state).
const DUP_IN = {
  queued: N_("\"{name}\" is already in the list (queued). Choose Download again to add a second copy, or Cancel."),
  running: N_("\"{name}\" is already in the list (downloading). Choose Download again to add a second copy, or Cancel."),
  paused: N_("\"{name}\" is already in the list (paused). Choose Download again to add a second copy, or Cancel."),
  done: N_("\"{name}\" is already in the list (finished). Choose Download again to add a second copy, or Cancel."),
  failed: N_("\"{name}\" is already in the list (failed). Choose Download again to add a second copy, or Cancel."),
  seeding: N_("\"{name}\" is already in the list (seeding). Choose Download again to add a second copy, or Cancel."),
};

$("add-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const url = $("a-url").value.trim();
  if (!fileNameOf(url)) { showErr("a-error", t("The link must start with http://, https://, ftp:// or sftp://")); return; }
  // Already in the list: say so once; a second click adds it anyway.
  if (add.dupOk !== url) {
    const dup = await call("duplicate", { url }).catch(() => null);
    if (dup) {
      add.dupOk = url;
      // Its state's own sentence; a fuller status (an error, a retry, a note) goes in as shown.
      const s = stateOf(dup), status = statusText(dup);
      showErr("a-error", DUP_IN[s] && STATE_LABEL[s] && status === t(STATE_LABEL[s]) ? t(DUP_IN[s], { name: dup.name })
        : t("\"{name}\" is already in the list ({status}). Choose Download again to add a second copy, or Cancel.", { name: dup.name, status: I18N.lang === "en" ? status.toLowerCase() : status }));
      return;
    }
  }
  const download = {
    url,
    mirrors: [...add.servers.values()].filter((s) => s.checked).map((s) => s.url),
    sha256: $("a-sha").value.trim() || null,
    folder: ($("a-folder").value.trim() !== (view.folder || "") && $("a-folder").value.trim()) || null,
    browser: caughtFor(url)?.token ?? null,
    file_name: caughtFor(url)?.file_name ?? null,
  };
  if (isFtpUrl(url)) download.mirrors = [];
  else if (isStreamUrl(url)) {
    Object.assign(download, { mirrors: [], sha256: null, stream: true, quality: streamQuality(), audio: streamAudio() });
  }
  $("a-start").disabled = true;
  try {
    const id = await call("add", { download: { ...download, paused: $("a-paused").checked } });
    add.token++;
    add.dlg.close();
    selected.clear(); selected.add(id); focusId = id; anchorId = id;
    refresh();
  } catch (err) {
    showErr("a-error", String(err));
  } finally {
    $("a-start").disabled = false;
  }
});

function showErr(id, text) { const e = $(id); e.textContent = text; e.hidden = false; }

// Read a stream's playlist: its qualities, length, and whether dm can download it.
async function inspectStream(url, token) {
  const status = $("a-stream-status"), q = $("a-quality"), note = $("a-stream-note");
  add.stream = null;
  q.hidden = true;
  $("a-audio-field").hidden = true;
  note.hidden = true;
  status.classList.remove("error-text");
  status.replaceChildren(el("span", "spin"), " " + t("reading the stream…"));
  try {
    const r = await call("inspect_stream", { url, browser: caughtFor(url)?.token ?? null });
    if (token !== add.token) return;
    const info = r.info;
    add.stream = info;
    const bits = [fmtSecs(info.duration), tn(info.segments, "{n} segments", "{n} segments")];
    if (info.encrypted) bits.push(t("encrypted with a plain key (dm decrypts it)"));
    setText(status, t("{details} (over {network})", { details: bits.join(" · "), network: r.network }));
    q.replaceChildren(...info.qualities.map((v, i) => {
      const label = [v.resolution ? `${v.resolution[0]}×${v.resolution[1]}` : null, v.bandwidth ? fmtBps(v.bandwidth) : null,
        v.separate_audio ? t("sound apart") : null].filter(Boolean).join(" · ");
      const o = el("option", null, i === info.best ? t("{quality} (best)", { quality: label }) : label);
      o.value = String(i);
      return o;
    }));
    if (info.qualities.length) { q.value = String(info.best); q.hidden = false; }
    const tracks = info.audio_tracks || [];
    $("a-audio").replaceChildren(...tracks.map((a) => {
      const label = [languageName(a.language), a.name].filter((x, i, all) => x && (i === 0 || x !== all[0])).join(" · ");
      const o = el("option", null, a.default ? t("{track} (default)", { track: label }) : label);
      o.value = a.language;
      o.selected = a.default;
      return o;
    }));
    $("a-audio-field").hidden = tracks.length < 2;
    streamNote();
  } catch (e) {
    if (token !== add.token) return;
    status.classList.add("error-text");
    setText(status, t("can't download it: {error}", { error: e }));
  }
}

function streamQuality() {
  const q = $("a-quality");
  if (!add.stream || q.hidden || Number(q.value) === add.stream.best) return null;
  return Number(q.value);
}

// The sound track chosen, by language: null for the stream's own default.
function streamAudio() {
  const tracks = add.stream?.audio_tracks || [];
  if ($("a-audio-field").hidden) return null;
  const chosen = tracks.find((a) => a.language === $("a-audio").value);
  return chosen && !chosen.default ? chosen.language : null;
}

// A language tag's name in the interface's language ("fr": "French"), else the tag.
function languageName(tag) {
  try { return new Intl.DisplayNames([I18N.lang, "en"], { type: "language" }).of(tag) || tag; } catch { return tag; }
}

function streamNote() {
  const note = $("a-stream-note"), info = add.stream;
  const v = info?.qualities[Number($("a-quality").value)];
  note.hidden = !(v?.separate_audio && !info.ffmpeg);
  setText(note, t("This quality keeps its sound apart. ffmpeg isn't installed, so dm will save the sound as a second file beside the video."));
}

$("a-quality").addEventListener("change", streamNote);

// ---------------------------------------------------------------------------
// Torrent dialog
// ---------------------------------------------------------------------------

const tor = { source: null, info: null };

function openTorrent(magnet) {
  tor.source = null;
  tor.info = null;
  $("t-magnet").value = magnet || "";
  $("t-folder").value = view.folder || "";
  $("t-error").hidden = true;
  $("t-info").hidden = true;
  $("t-paused").checked = false;
  const rule = view.seed_default || { ratio: 1, time: null };
  $("t-ratio").value = String(rule.ratio || 1);
  $("t-minutes").value = rule.time ? String(Math.round(rule.time / 60)) : "";
  document.querySelector(`input[name=seed][value=${rule.ratio > 0 ? "wifi" : "none"}]`).checked = true;
  $("t-file").value = "";
  const also = (view.torrent_also || []).map((n) => n.upload ? n.name : t("{network} (download only)", { network: n.name }));
  setText($("t-net"), !view.torrent_network
    ? t("No network that isn't metered or a phone or mobile connection is on: torrents wait until one is (they don't run on metered or mobile data alone).")
    : also.length
      ? t("Torrents run over {network}, and reach peers over {others} too.", { network: view.torrent_network, others: also.join(", ") })
      : t("Torrents run over {network} only, downloading and sharing.", { network: view.torrent_network }));
  $("t-net").classList.toggle("warn", !view.torrent_network);
  $("dlg-torrent").showModal();
  if (magnet) inspect({ magnet });
}

async function inspect(source) {
  tor.source = source;
  tor.info = null;
  $("t-error").hidden = true;
  $("t-info").hidden = true;
  try {
    const info = await call("torrent_info", { source });
    tor.info = info;
    setText($("t-name"), info.name || t("(name not known yet)"));
    const nfiles = (info.files || []).length;
    setText($("t-summary"), [info.total ? fmtBytes(info.total) : null, nfiles ? tn(nfiles, "{n} file", "{n} files") : null,
      info.info_hash ? t("hash {hash}…", { hash: info.info_hash.slice(0, 12) }) : null].filter(Boolean).join(" · ") || t("details arrive from peers once it starts"));
    $("t-files").replaceChildren(...(info.files || []).map((f, i) => {
      const l = el("label");
      const c = el("input");
      c.type = "checkbox"; c.checked = true; c.dataset.i = f.index ?? i;
      l.append(c, el("span", null, f.path), el("span", "sz", fmtBytes(f.size)));
      return l;
    }));
    $("t-info").hidden = false;
  } catch (e) {
    showErr("t-error", String(e).includes("not found") ? t("Torrent support isn't in this build yet.") : String(e));
  }
}

$("t-file").addEventListener("change", async (e) => {
  const f = e.target.files[0];
  if (!f) return;
  const bytes = Array.from(new Uint8Array(await f.arrayBuffer()));
  $("t-magnet").value = "";
  inspect({ bytes, name: f.name });
});
$("t-magnet").addEventListener("change", () => {
  const v = $("t-magnet").value.trim();
  if (/^magnet:\?/i.test(v)) inspect({ magnet: v });
  else if (v) showErr("t-error", t("A magnet link starts with magnet:?"));
});
$("t-all").addEventListener("click", () => $("t-files").querySelectorAll("input").forEach((c) => (c.checked = true)));
$("t-none").addEventListener("click", () => $("t-files").querySelectorAll("input").forEach((c) => (c.checked = false)));
(() => {
  const drop = $("t-drop");
  drop.addEventListener("dragover", (e) => { e.preventDefault(); drop.classList.add("over"); });
  drop.addEventListener("dragleave", () => drop.classList.remove("over"));
  drop.addEventListener("drop", async (e) => {
    e.preventDefault();
    drop.classList.remove("over");
    const f = e.dataTransfer.files[0];
    if (f) inspect({ bytes: Array.from(new Uint8Array(await f.arrayBuffer())), name: f.name });
  });
})();

$("torrent-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  if (!tor.source) {
    const v = $("t-magnet").value.trim();
    if (/^magnet:\?/i.test(v)) tor.source = { magnet: v };
    else { showErr("t-error", t("Choose a .torrent file or paste a magnet link.")); return; }
  }
  const only = [...$("t-files").querySelectorAll("input")].filter((c) => c.checked).map((c) => Number(c.dataset.i));
  const all = $("t-files").querySelectorAll("input").length;
  if (all && !only.length) { showErr("t-error", t("Pick at least one file.")); return; }
  const seedMode = document.querySelector("input[name=seed]:checked").value;
  const torrent = {
    source: tor.source,
    folder: $("t-folder").value.trim() || null,
    only_files: all && only.length < all ? only : null,
    seed_ratio: seedMode === "none" ? 0 : Number($("t-ratio").value) || 0,
    seed_time: seedMode === "none" ? null : minutesField("t-minutes"),
  };
  $("t-start").disabled = true;
  try {
    const id = await call("add_torrent", { torrent: { ...torrent, paused: $("t-paused").checked } });
    $("dlg-torrent").close();
    selected.clear(); selected.add(id); focusId = id; anchorId = id;
    refresh();
  } catch (err) {
    showErr("t-error", String(err).includes("not found") ? t("Torrent support isn't in this build yet.") : String(err));
  } finally {
    $("t-start").disabled = false;
  }
});

// Dropping a .torrent file on the window (Tauri gives the file's path).
if (tauri?.event) {
  tauri.event.listen("tauri://drag-enter", () => ($("dropping").hidden = false));
  tauri.event.listen("tauri://drag-leave", () => ($("dropping").hidden = true));
  tauri.event.listen("tauri://drag-drop", (e) => {
    $("dropping").hidden = true;
    const p = (e.payload?.paths || []).find((x) => /\.torrent$/i.test(x));
    if (p) {
      if (!$("dlg-torrent").open) openTorrent();
      inspect({ path: p });
    } else if ((e.payload?.paths || []).length) toast(t("Only .torrent files can be dropped here"));
  });
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

function groupsToText(groups) {
  return groups.map((g) => [g.name, ...g.bases].join("\n")).join("\n\n");
}

function textToGroups(text) {
  return text.split(/\n\s*\n/).map((block) => {
    const lines = block.split("\n").map((l) => l.trim()).filter(Boolean);
    if (!lines.length) return null;
    const named = !/^https?:\/\//i.test(lines[0]);
    return { name: named ? lines[0] : "", bases: named ? lines.slice(1) : lines };
  }).filter(Boolean);
}

async function openSettings() {
  $("s-error").hidden = true;
  const lv = view.language;
  $("s-language").replaceChildren(
    el("option", null, t("As the system")),
    ...(lv?.languages || [["en", "English"]]).map(([code, name]) => { const o = el("option", null, name); o.value = code; o.lang = code; return o; }), // i18n: literal (each language in itself)
  );
  $("s-language").options[0].value = "";
  $("s-language").value = lv?.setting || "";
  // A setting this build has no catalogue for matches no choice (none is selected): kept
  // unless one is picked, "As the system" too.
  $("s-language").dataset.shown = lv?.setting || "";
  const sel = $("s-lookup");
  const nets = view.networks.filter((n) => n.usable);
  sel.replaceChildren(el("option", null, t("Automatic")), ...nets.map((n) => el("option", null, n.name)));
  sel.options[0].value = "";
  sel.value = view.lookup_choice || "";
  $("s-browser-ask").checked = view.browser_ask ?? true;
  $("s-tray").checked = view.close_to_tray ?? true;
  $("s-notify").checked = view.notify ?? true;
  const af = view.after || {};
  const sys = $("s-scan").querySelector('option[value="system"]');
  sys.textContent = af.system_scanner || t("The system's scanner (none found)");
  sys.disabled = !af.system_scanner;
  $("s-scan").value = af.scan?.kind || "off";
  $("s-scan-prog").value = af.scan?.kind === "custom" ? af.scan.program : "";
  $("s-scan-args").value = af.scan?.kind === "custom" ? af.scan.args : "{file}";
  $("s-scan-custom").hidden = $("s-scan").value !== "custom";
  $("s-unpack").checked = !!af.unpack;
  $("s-unpack-del").checked = !!af.delete_archive;
  $("s-unpack-del").disabled = !af.unpack;
  setText($("s-rar-note"), phoneApp ? "" : af.rar_tool ? t("; RAR with {tool}", { tool: af.rar_tool }) : t("; RAR needs 7-Zip installed"));
  $("s-clipboard").checked = view.clipboard ?? true;
  fillProxy();
  fillLogins();
  if (!remote) try { $("s-autostart").checked = settingsAutostart = !!await call("autostart"); } catch (e) { $("s-autostart").checked = settingsAutostart = false; }
  fillRemote();
  fillBlock();
  $("s-enc").value = view.encryption || "allow";
  $("s-tmetered").checked = !!view.torrent_metered;
  $("s-folder").value = view.folder || "";
  $("s-bycat").checked = !!view.by_category;
  $("s-wdown").value = view.web_limit ? String(Math.round(view.web_limit / 1024)) : "";
  const lim = view.torrent_limits || {};
  $("s-tdown").value = lim.down ? String(Math.round(lim.down / 1024)) : "";
  $("s-tup").value = lim.up ? String(Math.round(lim.up / 1024)) : "";
  const sd = view.seed_default || { ratio: 1, time: null };
  $("s-sratio").value = String(sd.ratio);
  $("s-sminutes").value = sd.time ? String(Math.round(sd.time / 60)) : "";
  const listen = view.listen || { port: null, upnp: true };
  $("s-tport").value = listen.port ? String(listen.port) : "";
  $("s-upnp").checked = !!listen.upnp;
  setText($("s-tport-note"), (view.listening ? (view.forwarded
    ? t("Listening on port {port} now; {forwarding}.", { port: view.listening, forwarding: view.forwarded })
    : t("Listening on port {port} now.", { port: view.listening })) + " " : "") +
    t("A fixed port, forwarded by the router, lets more peers reach dm. Only the torrents' network's router is asked; a change applies when torrents next start after all have stopped."));
  $("s-watch").value = view.watch || "";
  setText($("s-watch-note"), t(".torrent files saved there are added, with the settings above, and renamed .torrent.added.") +
    (view.watch_error ? " " + t("Not added: {error}", { error: view.watch_error }) : ""));
  try { $("s-groups").value = groupsToText(await call("mirror_groups")); } catch (e) { $("s-groups").value = ""; }
  $("dlg-settings").showModal();
}

// Proxy (Settings). The page never sees the password: only whether there is one.
function fillProxy() {
  const p = view.proxy;
  $("s-proxy-kind").value = p?.kind || "";
  $("s-proxy-host").value = p?.host || "";
  $("s-proxy-port").value = p?.port ? String(p.port) : "";
  $("s-proxy-user").value = p?.user || "";
  $("s-proxy-pass").value = "";
  $("s-proxy-pass").placeholder = p?.has_password ? t("unchanged") : "";
  const skip = new Set(view.proxy_skip || []);
  const names = [...new Set([...view.networks.filter((n) => n.usable).map((n) => n.name), ...skip])];
  $("s-proxy-nets").replaceChildren(...names.map((name) => {
    const box = el("input");
    box.type = "checkbox";
    box.checked = !skip.has(name);
    box.dataset.net = name;
    const label = el("label", "check");
    label.append(box, " " + t("Use on {network}", { network: name }));
    return label;
  }));
  syncProxy();
}

function syncProxy() {
  const on = $("s-proxy-kind").value !== "";
  for (const id of ["s-proxy-host", "s-proxy-port", "s-proxy-user", "s-proxy-pass"]) $(id).disabled = !on;
  $("s-proxy-nets").hidden = !on || !$("s-proxy-nets").children.length;
  $("s-proxy-note").hidden = !on;
  if (on && !$("s-proxy-port").value) $("s-proxy-port").value = $("s-proxy-kind").value === "socks5" ? "1080" : "8080";
  setText($("s-proxy-note"), t("Each network reaches the proxy over itself (a proxy on this computer, such as Tor's, is reached directly). New downloads use it; running ones once they start again.") +
    (view.secrets_kept === false ? " " + t("The password is kept until dm closes.") : ""));
}
$("s-proxy-kind").addEventListener("change", syncProxy);

async function saveProxy() {
  const kind = $("s-proxy-kind").value;
  const skip = [...$("s-proxy-nets").querySelectorAll("input")].filter((b) => !b.checked).map((b) => b.dataset.net);
  if (!kind) return call("set_proxy", { proxy: null, skip });
  const user = $("s-proxy-user").value.trim(), typed = $("s-proxy-pass").value;
  // An empty password field keeps the one dm has; no user name means no login.
  const password = !user ? "" : typed !== "" ? typed : view.proxy?.has_password ? null : "";
  const port = Number($("s-proxy-port").value);
  if (!Number.isInteger(port) || port < 1 || port > 65535) throw t("The proxy's port must be a number from 1 to 65535");
  return call("set_proxy", { proxy: { kind, host: $("s-proxy-host").value.trim(), port, user, password }, skip });
}

// IP block list (Settings).
function fillBlock() {
  const b = view.blocklist || {};
  $("s-block").value = b.source || "";
  const parts = [];
  if (b.loading) parts.push(t("Loading…"));
  else if (b.source && b.ranges) {
    const count = b.ranges.toLocaleString(dateLocale());
    parts.push(b.updated
      ? tn(b.ranges, "{count} address ranges, updated {when}.", "{count} address ranges, updated {when}.", { count, when: fmtWhen(b.updated) })
      : tn(b.ranges, "{count} address ranges.", "{count} address ranges.", { count }));
  }
  if (b.error) parts.push(t("Not updated: {error}.", { error: b.error }));
  if (b.blocked) parts.push(tn(b.blocked, "{count} connections refused since torrents started.", "{count} connections refused since torrents started.", { count: b.blocked.toLocaleString(dateLocale()) }));
  parts.push(t("Peers at its addresses are neither connected to nor taken in (P2P, eMule .dat, CIDR or one address a line; gzipped too). A list from the web is fetched over the torrents' network, and again each week."));
  setText($("s-block-note"), parts.join(" "));
  $("s-block-update").hidden = !b.source;
}

$("s-block-update").addEventListener("click", async () => {
  $("s-block-update").disabled = true;
  try {
    await call("update_blocklist");
    view = await call("state");
    toast(t("Block list updated"));
  } catch (e) {
    showErr("s-error", String(e));
    try { view = await call("state"); } catch (_) { /* keep the last view */ }
  } finally {
    $("s-block-update").disabled = false;
    fillBlock();
  }
});

// Remote control (Settings): changed only in the window, never from a remote page.
function fillRemote() {
  const r = view.remote;
  $("s-remote-field").hidden = !r?.possible;
  if (!r?.possible) return;
  $("s-remote-on").checked = r.on;
  $("s-remote-port").value = String(r.port);
  $("s-remote-others").checked = r.others;
  $("s-remote-pass").value = "";
  $("s-remote-pass").placeholder = r.has_password ? t("unchanged") : t("at least 8 characters");
  for (const id of ["s-remote-on", "s-remote-port", "s-remote-others", "s-remote-pass"]) $(id).disabled = remote;
  $("s-remote-out").hidden = !remote;
  $("s-remote-addresses").replaceChildren(...(r.on ? r.addresses : []).map((a) => el("code", null, a)));
  setText($("s-remote-note"), remote
    ? t("You are using dm remotely. Remote control's settings are changed on the computer dm runs on.")
    : (r.error ? `${r.error}. ` : r.on && r.addresses.length ? t("Open one of these in a browser.") + " " : "") +
      t("Other devices connect from home networks only (private addresses), never over a metered network or a phone or mobile connection, and not over IPv6; Windows may ask whether to let dm through its firewall (allow it on private networks).") + " " +
      t("It is plain HTTP: the password and everything you do cross the network unencrypted, so allow other devices only on a network you trust.") + " " +
      t("Whoever has the password can add downloads to any folder dm can write to, and share any file on this computer as a torrent."));
}

async function saveRemote() {
  const r = view.remote;
  if (remote || !r?.possible) return;
  const on = $("s-remote-on").checked, others = $("s-remote-others").checked, password = $("s-remote-pass").value;
  const port = Number($("s-remote-port").value);
  if (on === r.on && port === r.port && others === r.others && !password) return;
  if (!Number.isInteger(port) || port < 1024 || port > 65535) throw t("Remote control: choose a port from 1024 to 65535");
  await call("set_remote", { on, port, others, password: password || null });
}

$("s-logout").addEventListener("click", async () => {
  await fetch("/api/logout", { method: "POST", headers: { Authorization: `Bearer ${localStorage.getItem("dm-token") || ""}` } }).catch(() => {}); // i18n: literal (HTTP)
  localStorage.removeItem("dm-token");
  location.reload();
});

// Whether dm starts with the system, as the system said when Settings opened.
let settingsAutostart = false;

$("s-folder-reset").addEventListener("click", () => { $("s-folder").value = view.system_folder || ""; });

$("s-groups-reset").addEventListener("click", async () => {
  await call("set_mirror_groups", { groups: [] });
  $("s-groups").value = groupsToText(await call("mirror_groups"));
});

$("s-scan").addEventListener("change", () => { $("s-scan-custom").hidden = $("s-scan").value !== "custom"; });
$("s-unpack").addEventListener("change", () => { $("s-unpack-del").disabled = !$("s-unpack").checked; });

/** The scan and unpack settings, if they changed. */
async function saveAfter() {
  const kind = $("s-scan").value;
  const scan = kind === "custom" ? { kind, program: $("s-scan-prog").value.trim(), args: $("s-scan-args").value.trim() } : { kind };
  const after = { unpack: $("s-unpack").checked, delete_archive: $("s-unpack").checked && $("s-unpack-del").checked, scan };
  const was = view.after || {};
  if (JSON.stringify(after) === JSON.stringify({ unpack: !!was.unpack, delete_archive: !!was.delete_archive, scan: was.scan || { kind: "off" } })) return;
  await call("set_after", { after });
}

$("settings-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  try {
    await call("set_mirror_groups", { groups: textToGroups($("s-groups").value) });
    await call("set_lookup_network", { name: $("s-lookup").value || null });
    await call("set_browser_ask", { on: $("s-browser-ask").checked });
    if (!remote) await call("set_close_to_tray", { on: $("s-tray").checked });
    await call("set_notify", { on: $("s-notify").checked });
    if (!remote) await call("set_clipboard", { on: $("s-clipboard").checked });
    if (!remote) await saveAfter();
    await saveProxy();
    if (!remote && $("s-autostart").checked !== settingsAutostart) await call("set_autostart", { on: $("s-autostart").checked });
    await saveRemote();
    if ($("s-enc").value !== (view.encryption || "allow")) await call("set_encryption", { encryption: $("s-enc").value });
    if ($("s-tmetered").checked !== !!view.torrent_metered) await call("set_torrent_metered", { on: $("s-tmetered").checked });
    const block = $("s-block").value.trim() || null;
    if (block !== (view.blocklist?.source ?? null)) await call("set_blocklist", { source: block });
    const kib = (id) => { const v = $(id).value.trim(); return v === "" ? null : Math.round(Number(v) * 1024); };
    const folder = $("s-folder").value.trim();
    await call("set_folder", { folder: folder && folder !== view.system_folder ? folder : null, byCategory: $("s-bycat").checked });
    await call("set_web_limit", { limit: kib("s-wdown") });
    await call("set_torrent_limits", { limits: { down: kib("s-tdown"), up: kib("s-tup") } });
    const tport = $("s-tport").value.trim();
    const port = tport === "" ? null : Number(tport);
    if (port !== null && (!Number.isInteger(port) || port < 1024 || port > 65535)) throw t("Choose a port from 1024 to 65535");
    await call("set_listen", { listen: { port, upnp: $("s-upnp").checked } });
    await call("set_seed_default", { rule: { ratio: Number($("s-sratio").value || 0), time: minutesField("s-sminutes") } });
    await call("set_watch_folder", { folder: $("s-watch").value.trim() || null });
    // Another language: the page starts again in it (now, or once nothing would be lost).
    const ls = $("s-language");
    let lang = null;
    if (ls.selectedIndex >= 0 && ls.value !== ls.dataset.shown) lang = (await call("set_language", { language: ls.value }))?.lang;
    $("dlg-settings").close();
    if (lang && lang !== (dmLang ?? I18N.lang)) {
      dmLang ??= I18N.lang;
      if (reloadWhenIdle()) return;
    }
    refresh();
  } catch (err) {
    showErr("s-error", String(err));
  }
});

// ---------------------------------------------------------------------------
// Main loop
// ---------------------------------------------------------------------------

function render() {
  renderSidebar();
  renderNetworks();
  renderTable();
  renderToolbar();
  renderDetails();
  renderStatus();
  renderPicking();
}

function renderPicking() {
  $("pick-bar").hidden = !picking;
  if (picking) setText($("pick-count"), tn(selected.size, "{n} selected", "{n} selected"));
}
$("pick-all").addEventListener("click", () => { visible.forEach((j) => selected.add(j.id)); render(); });
$("pick-done").addEventListener("click", () => setPicking(false));

let refreshing = false;
// Set once dm's state has come (the list, the folder): until then a shared link waits.
let stateSeen = false;
// Whether anyone can see the window. dm says so (dm://shown): WebView2 keeps
// document.hidden false while the window is hidden in the tray or minimized.
let shown = true;
async function refresh() {
  // In the tray or minimized there is nothing to draw.
  if (refreshing || document.hidden || !shown) return;
  refreshing = true;
  try {
    view = await call("state");
    stateSeen = true;
    if (dmLang && view.language?.lang && view.language.lang !== dmLang && reloadWhenIdle()) return;
    render();
  } catch (e) {
    console.error(e);
  } finally {
    refreshing = false;
  }
}

/** dm's language as this page started, when dm said it (to follow a change made elsewhere). */
let dmLang = null;

// Start the page again (in dm's language), unless that would lose something: a dialog being
// filled in, or what the browser handed over and the page hasn't shown yet (dm gives it to
// the page once). A later refresh tries again.
function reloadWhenIdle() {
  if (document.querySelector("dialog[open]") || pendingIntents.length) return false;
  location.reload();
  return true;
}

/**
 * The language to show. The app's: as dm says (the one chosen, else the system's, else
 * what this page's browser says the user reads). Remote control's: as dm's server says,
 * in the page. On its own (sample data): ?lang=<code>, else English.
 */
async function startLanguage() {
  if (tauri) {
    try { return (dmLang = (await call("language", { browser: [...navigator.languages] })).lang); } catch (e) { console.error(e); return "en"; }
  }
  if (remote) return (dmLang = document.querySelector('meta[name="dm-lang"]')?.content || null) || "en";
  return new URLSearchParams(location.search).get("lang") || "en";
}

// Nothing is shown until the language is known.
const ready = startLanguage().then(useLanguage).then(() => translatePage(document.body));
ready.then(() => {
  fitToolbar();
  buildHead();
  refresh();
  setInterval(refresh, 500);
});

// The toolbar shows its buttons' labels while they fit (longer words in another language,
// or a narrower window, need more room), and icons alone when they don't: the tooltips
// have the words. Measured with the labels in, every time.
function fitToolbar() {
  const bar = document.querySelector("header.toolbar");
  bar.classList.remove("compact");
  if (bar.scrollWidth > bar.clientWidth) bar.classList.add("compact");
}
window.addEventListener("resize", fitToolbar);

// Under 860 px (only the remote-control page in a narrow browser window: the window's own
// minimum is 860) the sidebar is a panel over the list. The toolbar's first button opens
// it; picking a filter, a click beside it, Escape, or a wider window closes it.
const narrow = matchMedia("(max-width: 859px)");
function showSide(open) {
  open = open && narrow.matches;
  document.querySelector(".app").classList.toggle("side-open", open);
  $("side-shade").hidden = !open;
  $("t-side").setAttribute("aria-expanded", String(open));
  if (open) layerOpened(); else layerClosed();
}
$("t-side").addEventListener("click", () => showSide(!document.querySelector(".app").classList.contains("side-open")));
$("side-shade").addEventListener("click", () => showSide(false));
$("sidebar").addEventListener("click", (e) => { if (e.target.closest(".filters li")) showSide(false); });
window.addEventListener("resize", () => { if (!narrow.matches) showSide(false); if (!phone.matches) { showSheet(false); setPicking(false); } });

// On a phone the details are a sheet over the list: tapping a download opens it; Close, a
// tap beside it, Escape or the back button closes it (the download stays selected).
function showSheet(open) {
  open = open && phone.matches;
  document.querySelector(".app").classList.toggle("sheet-open", open);
  if (open) layerOpened(); else layerClosed();
}
$("sheet-close").addEventListener("click", () => showSheet(false));
$("sheet-shade").addEventListener("click", () => showSheet(false));
$("sort-by").addEventListener("change", (e) => {
  prefs.sort = e.target.value;
  prefs.dir = ["name", "status", "queue"].includes(prefs.sort) ? 1 : -1;
  savePrefs();
  render();
});
$("sort-dir").addEventListener("click", () => { prefs.dir = -prefs.dir; savePrefs(); render(); });

// The back button (Android's, or a phone browser's) closes what is open over the list (a
// dialog, the menu, the details, the sidebar) before it leaves dm: while any is open, the
// page has one history entry of its own for back to take.
function openLayers() {
  const app = document.querySelector(".app");
  return [document.querySelector("dialog[open]"), !$("menu").hidden && $("menu"),
    app.classList.contains("sheet-open") && "sheet", app.classList.contains("side-open") && "side", picking && "pick"].filter(Boolean);
}
function layerOpened() {
  if (phone.matches && !goingBack && !history.state?.dmLayer) history.pushState({ dmLayer: true }, "");
}
// Set while dm itself goes back: what opens meanwhile gets its entry once that is done.
let goingBack = false;
function layerClosed() {
  // Back is taken once nothing is open, so that the next press leaves dm.
  if (history.state?.dmLayer && !goingBack && !openLayers().length) { goingBack = true; history.back(); }
}
window.addEventListener("popstate", () => {
  if (goingBack) { goingBack = false; if (openLayers().length) layerOpened(); return; }
  const top = openLayers()[0];
  if (!top) return;
  if (top === $("menu")) closeMenu();
  else if (top === "sheet") showSheet(false);
  else if (top === "side") showSide(false);
  else if (top === "pick") setPicking(false);
  else {
    // As Escape does: a dialog that refuses its cancel (a countdown, say) stays.
    const ev = new Event("cancel", { cancelable: true });
    if (top.dispatchEvent(ev)) top.close();
  }
  if (openLayers().length) layerOpened();
});
for (const d of document.querySelectorAll("dialog")) {
  new MutationObserver(() => (d.open ? layerOpened() : layerClosed())).observe(d, { attributes: true, attributeFilter: ["open"] });
}

// A long press is a right-click: it opens a download's menu, or a tag's. Android's webview
// fires contextmenu on a long press itself on most versions; where it doesn't, dm does,
// once, and the tap that ends the press isn't taken as a click.
(() => {
  let timer = null, at = null, pressed = false, lastMenu = -1e9;
  document.addEventListener("contextmenu", () => { lastMenu = performance.now(); }, true);
  document.addEventListener("touchstart", (e) => {
    clearTimeout(timer);
    pressed = false;
    if (e.touches.length !== 1 || e.target.closest("input, textarea, select, [contenteditable]")) return;
    const p = e.touches[0];
    at = { x: p.clientX, y: p.clientY, target: e.target };
    timer = setTimeout(() => {
      pressed = true;
      if (performance.now() - lastMenu < 700) return;
      at.target.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: at.x, clientY: at.y, button: 2 }));
    }, 550);
  }, { passive: true });
  document.addEventListener("touchmove", (e) => {
    const p = e.touches[0];
    if (at && Math.hypot(p.clientX - at.x, p.clientY - at.y) > 10) clearTimeout(timer);
  }, { passive: true });
  document.addEventListener("touchend", (e) => {
    clearTimeout(timer);
    if (pressed) { pressed = false; if (e.cancelable) e.preventDefault(); }
  });
  document.addEventListener("touchcancel", () => clearTimeout(timer));
})();
document.addEventListener("visibilitychange", () => { if (!document.hidden) ready.then(refresh); });
if (tauri?.event) {
  tauri.event.listen("dm://shown", (e) => {
    shown = e.payload === true;
    if (shown) ready.then(refresh);
  });
  // In case the window was hidden before the listener was there.
  call("window_shown").then((s) => { shown = s !== false; }, () => {});
}

// ---------------------------------------------------------------------------
// What the browser extension (or Windows, opening a .torrent or magnet link with dm)
// sends: the app keeps it until the page takes it, so nothing is lost while loading.
// ---------------------------------------------------------------------------

const pendingIntents = [];

async function takeIntents() {
  if (!tauri) return;
  try { pendingIntents.push(...await call("take_intents")); } catch (e) { console.error(e); }
  nextIntent();
}

// One at a time: a dialog that is open (being filled in) isn't replaced; the next
// opens when it closes.
function nextIntent() {
  while (pendingIntents.length) {
    const i = pendingIntents[0];
    if (i.kind === "added") {
      pendingIntents.shift();
      toast(t("Downloading {name} (from your browser)", { name: i.name }));
      refresh();
      continue;
    }
    if ($("dlg-add").open || $("dlg-torrent").open) return;
    pendingIntents.shift();
    if (i.kind === "caught") openAdd(i.url, i);
    else if (i.kind === "copied") { openAdd(i.url); setText($("a-browser"), t("Copied in another program. (Turn this off in Settings.)")); $("a-browser").hidden = false; }
    else if (i.kind === "magnet") openTorrent(i.uri);
    else if (i.kind === "torrent") { openTorrent(); inspect({ bytes: i.bytes, name: i.name ?? null }); }
    else if (i.kind === "torrent_path") { openTorrent(); inspect({ path: i.path }); }
    return;
  }
}

for (const d of [$("dlg-add"), $("dlg-torrent")]) d.addEventListener("close", () => setTimeout(nextIntent, 0));
if (tauri?.event) tauri.event.listen("dm://intent", () => ready.then(takeIntents));
ready.then(takeIntents);

// ---------------------------------------------------------------------------
// Preview backend: sample data for looking at the page in a plain browser.
// ---------------------------------------------------------------------------

// Remote control: each command is a POST to dm's server, with the login's token. Without a
// valid one, the page asks for the password (once, however many calls are waiting).
function remoteBackend() {
  let asking = null;
  const logIn = () => asking ??= new Promise((done) => {
    const d = $("dlg-dm-login");
    $("dl-error").hidden = true;
    $("dl-pass").value = "";
    d.addEventListener("cancel", (e) => e.preventDefault());
    $("dm-login-form").onsubmit = async (e) => {
      e.preventDefault();
      $("dl-go").disabled = true;
      try {
        const r = await fetch("/api/login", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ password: $("dl-pass").value }) }); // i18n: literal (HTTP)
        const body = await r.json().catch(() => ({}));
        if (!r.ok) throw body.error || t("dm answered {status}", { status: r.status });
        localStorage.setItem("dm-token", body.token);
        d.close();
        asking = null;
        done();
      } catch (err) {
        showErr("dl-error", String(err));
      } finally {
        $("dl-go").disabled = false;
      }
    };
    if (!d.open) d.showModal();
    $("dl-pass").focus();
  });
  return async (cmd, args) => {
    for (;;) {
      const r = await fetch(`/api/${cmd}`, {
        method: "POST", // i18n: literal (HTTP)
        headers: { "Content-Type": "application/json", Authorization: `Bearer ${localStorage.getItem("dm-token") || ""}` }, // i18n: literal (HTTP)
        body: JSON.stringify(args ?? {}),
      });
      if (r.status === 401) { await logIn(); continue; }
      const body = await r.json().catch(() => null);
      if (!r.ok) throw body?.error || t("dm answered {status}", { status: r.status });
      return body;
    }
  };
}

function previewBackend() {
  const now = Date.now() / 1000;
  const MiB = 1 << 20;
  const s = {
    max_active: 2,
    folder: "C:\\Users\\you\\Downloads",
    system_folder: "C:\\Users\\you\\Downloads",
    lookup_network: "Sample network A",
    lookup_choice: "",
    lookup_metered: false,
    off: new Set(),
    schedule: { on: true, days: 0x7f, start: 23 * 60, stop: 6 * 60 },
    when_done: "nothing",
    torrent_limits: { down: null, up: 256 * 1024 },
    slow: { on: false, limits: { web: 512 * 1024, down: 512 * 1024, up: 128 * 1024 }, schedule: { on: false, days: 0x7f, start: 8 * 60, stop: 18 * 60 }, next: null },
    caps: { "Sample network B": { limit: 1536 * MiB, period: { every: "day" }, used: 900 * MiB, stop_at: Math.floor(1536 * MiB * 0.94), stop_percent: 94, counted: false, overhead: 0, reached: false, resets: "2026-12-04" } },
    feed_every: 30,
    feeds: [{ url: "https://feeds.example.org/releases.rss", title: "Sample releases", checked: now - 420, error: null, items: [
      { id: "r-4", title: "Example OS 24.04 desktop amd64", torrent: "https://feeds.example.org/t/4.torrent", page: null, date: null, state: "added", error: null },
      { id: "r-3", title: "Example OS 24.04 server amd64", torrent: "https://feeds.example.org/t/3.torrent", page: null, date: null, state: "new", error: null },
      { id: "r-2", title: "Example OS 24.10 beta desktop amd64", torrent: "https://feeds.example.org/t/2.torrent", page: null, date: null, state: "new", error: null },
      { id: "r-1", title: "Sample Open Movie 1080p", torrent: "https://feeds.example.org/t/1.torrent", page: null, date: null, state: "failed", error: "Couldn't get the torrent: HTTP 404" }] },
      { url: "https://news.example.net/feed", title: null, checked: now - 60, error: "not an RSS or Atom feed", items: [] }],
    rules: [{ name: "Example OS desktop", enabled: true, must: "example os desktop", not: "beta", feeds: [], folder: null }],
    groups: [{ name: "Example mirrors", bases: ["https://mirror-one.example/pub/", "https://mirror-two.example/pub/"] }],
    jobs: [
      { id: 1, kind: "http", name: "example-os-24.04-x86_64.iso", category: "Disk images", url: "https://downloads.example.org/os/example-os-24.04-x86_64.iso",
        mirrors: ["https://mirror-one.example/os/example-os-24.04-x86_64.iso"], sha256: "0".repeat(64), out: "C:\\Users\\you\\Downloads\\example-os-24.04-x86_64.iso",
        state: "running", error: null, total: 1200 * MiB, done: 430 * MiB, bps: 74e6, eta: 87, added: now - 300, completed: null, active_secs: 61, finished: null,
        nets: [{ name: "Sample network A", bps: 41e6, connections: 4, bytes: 250 * MiB, note: null }, { name: "Sample network B", bps: 33e6, connections: 3, bytes: 180 * MiB, note: null }],
        sources: [
          { url: "https://downloads.example.org/os/example-os-24.04-x86_64.iso", server: "downloads.example.org", primary: true, bps: 52e6, connections: 5, bytes: 300 * MiB, state: "active", note: null,
            networks: [{ name: "Sample network A", bps: 30e6, connections: 3 }, { name: "Sample network B", bps: 22e6, connections: 2 }] },
          { url: "https://mirror-one.example/os/example-os-24.04-x86_64.iso", server: "mirror-one.example", primary: false, bps: 22e6, connections: 2, bytes: 130 * MiB, state: "active", note: null,
            networks: [{ name: "Sample network A", bps: 11e6, connections: 1 }, { name: "Sample network B", bps: 11e6, connections: 1 }] },
        ] },
      { id: 2, kind: "torrent", name: "Sample Open Movie (1080p)", category: "Video", tags: ["films"], url: null, mirrors: [], sha256: null, info_hash: "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
        out: "C:\\Users\\you\\Downloads\\Sample Open Movie (1080p)", state: "running", error: null, total: 3.4 * 1024 * MiB, done: 1.1 * 1024 * MiB, bps: 28e6, up_bps: 3.1e6,
        eta: 690, added: now - 1200, completed: null, active_secs: 400, finished: null, uploaded: 210 * MiB, ratio: 0.19, peers: { connected: 23, seen: 140 },
        nets: [{ name: "Sample network A", bps: 28e6, connections: 23, bytes: 1130 * MiB, note: null }],
        files: [{ index: 0, path: "movie.mkv", size: 3.3 * 1024 * MiB, done: 1.05 * 1024 * MiB, wanted: true, priority: "normal" },
          { index: 1, path: "subtitles/en.srt", size: 90 * 1024, done: 90 * 1024, wanted: true, priority: "high" }],
        peer_list: [{ addr: "198.51.100.23:51413", network: "Sample network A", client: "Example client 4.6", down_bps: 4.2e6, up_bps: 0.4e6, has: 1 },
          { addr: "203.0.113.77:6881", network: "Sample network A", client: "Example client 2.1", down_bps: 2.8e6, up_bps: 0, has: 0.62 }],
        trackers: [{ url: "udp://tracker.example.net:1337/announce", status: "in use" }], sources: [], pieces: Array.from({ length: 160 }, (_, i) => (i < 48 ? 255 : i < 60 ? 128 : i % 7 === 0 ? 255 : 0)), piece_count: 13824, seed_ratio: 1, seed_time: 86400, seeded_secs: 4520, network: "Sample network A", checking: false },
      { id: 3, kind: "http", name: "report-2026.pdf", category: "Documents", tags: ["work", "to read"], url: "https://files.example.com/report-2026.pdf", mirrors: [], sha256: null,
        out: "C:\\Users\\you\\Downloads\\report-2026.pdf", state: "done", error: null, total: 8.4 * MiB, done: 8.4 * MiB, bps: 0, eta: null, added: now - 86400, completed: now - 86390,
        active_secs: 3.2, finished: { secs: 3.2, bps: 22e6, resumed: 0 },
        nets: [{ name: "Sample network A", bps: 0, connections: 0, bytes: 5 * MiB, note: null }, { name: "Sample network B", bps: 0, connections: 0, bytes: 3.4 * MiB, note: null }],
        sources: [{ url: "https://files.example.com/report-2026.pdf", server: "files.example.com", primary: true, bps: 0, connections: 0, bytes: 8.4 * MiB, state: "idle", note: null, networks: [] }] },
      { id: 4, kind: "http", name: "toolkit-setup-3.2.exe", category: "Programs", url: "https://cdn.example.net/toolkit-setup-3.2.exe", mirrors: [], sha256: null,
        out: "C:\\Users\\you\\Downloads\\toolkit-setup-3.2.exe", state: "paused", error: null, total: 240 * MiB, done: 96 * MiB, bps: 0, eta: null, added: now - 5000, completed: null,
        active_secs: 20, finished: null, nets: [{ name: "Sample network A", bps: 0, connections: 0, bytes: 96 * MiB, note: null }], sources: [] },
      { id: 5, kind: "http", name: "dataset.tar.zst", category: "Compressed", url: "https://data.example.edu/dataset.tar.zst", mirrors: [], sha256: null,
        out: "C:\\Users\\you\\Downloads\\dataset.tar.zst", state: "failed", error: "server replied HTTP 404", total: null, done: 0, bps: 0, eta: null, added: now - 9000, completed: null,
        active_secs: 1, finished: null, nets: [], sources: [] },
      { id: 6, kind: "http", name: "podcast-episode-212.mp3", category: "Music", url: "https://media.example.org/podcast-episode-212.mp3", mirrors: [], sha256: null,
        out: "C:\\Users\\you\\Downloads\\podcast-episode-212.mp3", state: "failed", error: "server replied HTTP 502", total: 58 * MiB, done: 21 * MiB, bps: 0, eta: null, added: now - 700, completed: null,
        active_secs: 6, finished: null, nets: [], sources: [], retry: { in_secs: 24, next: 2, of: 6 } },
    ],
  };
  const nets = () => [
    { name: "Sample network A", ip: "192.0.2.10", usable: true, reason: null, mobile: false, metered: false, on: !s.off.has("Sample network A"), bps: 61e6, connections: 19, used: 2.1 * 1024 * MiB },
    { name: "Sample network B", ip: "198.51.100.7", usable: true, reason: null, mobile: true, metered: true, on: !s.off.has("Sample network B"), bps: 41e6, connections: 11, used: 610 * MiB,
      cap: s.caps["Sample network B"] || null },
    { name: "Sample adapter C", ip: null, usable: false, reason: "down", mobile: false, metered: false, on: true, bps: 0, connections: 0, used: 0 },
  ];
  const job = (id) => s.jobs.find((j) => j.id === id);
  const language = () => ({ setting: s.language || "", lang: I18N.lang, languages: [["en", "English"]] });
  return async (cmd, a) => {
    switch (cmd) {
      case "set_language": s.language = a.language; return language();
      case "state": return { jobs: (() => { let q = 0; return s.jobs.map((j) => ({ ...j, queue: j.state === "done" ? null : ++q })); })(), networks: nets(), max_active: s.max_active, folder: s.folder, bps: 102e6, up_bps: 3.1e6, lookup_network: s.lookup_network, lookup_choice: s.lookup_choice, lookup_mobile: s.lookup_mobile, torrent_network: "Sample network A",
        schedule: s.schedule, schedule_open: !s.schedule.on, schedule_next: s.schedule.on ? "23:00" : null, when_done: s.when_done, language: language(),
        torrent_limits: s.torrent_limits, encryption: s.encryption ?? "allow", torrent_metered: !!s.torrent_metered,
        torrent_also: s.torrent_metered ? [{ name: "Sample network B", upload: false }] : [], slow: s.slow, web_limit: s.web_limit ?? null, system_folder: s.system_folder, by_category: !!s.by_category, notify: s.notify ?? true, clipboard: s.clipboard ?? true,
        after: { unpack: false, delete_archive: false, scan: { kind: "off" }, system_scanner: "Windows Defender", rar_tool: "7z", ...(s.after || {}) },
        proxy: s.proxy || null, proxy_skip: s.proxy_skip || [], secrets_kept: true, logins: s.logins || [],
        listen: s.listen || { port: null, upnp: true }, seed_default: s.seed_default || { ratio: 1, time: null }, listening: (s.listen && s.listen.port) || 51413,
        watch: s.watch || null, watch_error: s.watch_error || null,
        blocklist: { source: s.block || null, ranges: s.block ? 41234 : 0, updated: s.block ? Math.floor(Date.now() / 1000) - 3600 : null, error: null, loading: false, blocked: s.block ? 17 : 0 },
        remote: { possible: true, on: !!s.remote_on, port: s.remote_port || 8765, others: !!s.remote_others, has_password: !!s.remote_pass, error: null,
          addresses: s.remote_on ? ["http://127.0.0.1:" + (s.remote_port || 8765) + "/", ...(s.remote_others ? ["http://192.168.1.5:" + (s.remote_port || 8765) + "/"] : [])] : [] },
        forwarded: s.listen && s.listen.upnp === false ? null : `the router forwards 203.0.113.5:${(s.listen && s.listen.port) || 51413} (PCP)` };
      case "set_notify": s.notify = a.on; return;
      case "set_clipboard": s.clipboard = a.on; return;
      case "set_login": {
        const site = siteOf(a.site);
        if (!site) throw "Type the site's name, such as files.example.com";
        if (!a.user) throw "The login needs a user name";
        s.logins = (s.logins || []).filter((l) => l.site !== site).concat([{ site, user: a.user }]);
        return site;
      }
      case "remove_login": s.logins = (s.logins || []).filter((l) => l.site !== a.site); return;
      case "history": return (s.history ??= [
        { id: 3, kind: "http", name: "report-2026.pdf", link: "https://files.example.com/report-2026.pdf", size: 2 * MiB, finished: true, out: "C:\\Users\\you\\Downloads\\Documents\\report-2026.pdf", added: now - 86400 * 3, completed: now - 86400 * 3 + 40, removed: now - 3600 },
        { id: 2, kind: "torrent", name: "Sample Open Movie", link: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Sample%20Open%20Movie", size: 700 * MiB, finished: false, out: "C:\\Users\\you\\Downloads\\Sample Open Movie", added: now - 86400 * 5, completed: null, removed: now - 86400 * 2 },
        { id: 1, kind: "http", name: "backup.tar.gz", link: "sftp://nas.example.lan/~/backup.tar.gz", size: null, finished: false, out: "", added: now - 86400 * 9, completed: null, removed: now - 86400 * 8 },
      ]).slice();
      case "forget_removed": s.history = a.id == null ? [] : (s.history || []).filter((r) => r.id !== a.id); return;
      case "export_list": return `${s.folder}\\dm-list-2026-12-06.json`;
      case "import_list": {
        const links = a.text.split(/\r?\n/).map((l) => l.trim()).filter((l) => l && !l.startsWith("#"));
        if (!a.text.trim().startsWith("{") && !links.some((l) => /^(https?|s?ftp|magnet):/i.test(l))) throw "Not a download list: a list is dm's file, or links one per line";
        return { added: links.filter((l) => /^(https?|s?ftp|magnet):/i.test(l)).length, skipped: 0, finished: 0, failed: links.filter((l) => !/^(https?|s?ftp|magnet):/i.test(l)).map((l, i) => `line ${i + 1}: not a link`) };
      }
      case "set_proxy": {
        if (a.proxy && !a.proxy.host) throw "The proxy's address isn't a valid name or IP address";
        const had = s.proxy?.has_password && a.proxy?.password === null;
        s.proxy = a.proxy && { kind: a.proxy.kind, host: a.proxy.host, port: a.proxy.port, user: a.proxy.user, has_password: had || !!a.proxy.password };
        s.proxy_skip = a.skip;
        return;
      }
      case "autostart": return !!s.autostart;
      case "set_autostart": s.autostart = a.on; return;
      case "duplicate": return s.jobs.find((j) => j.kind === "http" && (j.url === a.url || (j.mirrors || []).includes(a.url))) || null;
      case "set_url": {
        if (!/^(https?|s?ftp):\/\//.test(a.url)) throw "The address must start with http://, https://, ftp:// or sftp://";
        const j = s.jobs.find((x) => x.id === a.id);
        if (j.state === "running") throw "Pause it first";
        j.url = a.url; return;
      }
      case "move_jobs": {
        const open = s.jobs.filter((j) => j.state !== "done"), picked = (j) => a.ids.includes(j.id);
        let order = open.slice();
        if (a.to === "top") order = [...order.filter(picked), ...order.filter((j) => !picked(j))];
        if (a.to === "bottom") order = [...order.filter((j) => !picked(j)), ...order.filter(picked)];
        if (a.to === "up") for (let k = 1; k < order.length; k++) if (picked(order[k]) && !picked(order[k - 1])) [order[k - 1], order[k]] = [order[k], order[k - 1]];
        if (a.to === "down") for (let k = order.length - 2; k >= 0; k--) if (picked(order[k]) && !picked(order[k + 1])) [order[k + 1], order[k]] = [order[k], order[k + 1]];
        let n = 0; s.jobs = s.jobs.map((j) => (j.state === "done" ? j : order[n++]));
        return;
      }
      case "set_folder":
        s.folder = a.folder || s.system_folder; s.by_category = a.byCategory; return;
      case "set_web_limit":
        if (a.limit !== null && a.limit < 16384) throw "A speed limit must be at least 16 KiB/s";
        s.web_limit = a.limit; return;
      case "set_limit": {
        if (a.limit !== null && a.limit < 16384) throw "A speed limit must be at least 16 KiB/s";
        const j = s.jobs.find((x) => x.id === a.id); if (j) j.limit = a.limit; return;
      }
      case "set_files": {
        if (!a.wanted.length) throw "Pick at least one file.";
        const j = job(a.id); if (j) j.files.forEach((f) => { f.wanted = a.wanted.includes(f.index); }); return;
      }
      case "set_trackers": {
        const j = job(a.id); if (j) j.trackers = a.trackers.map((url) => ({ url, status: "in use" })); return;
      }
      case "set_priority": {
        const j = job(a.id); if (j) j.files.forEach((f) => { if (a.files.includes(f.index)) f.priority = a.priority; }); return;
      }
      case "recheck": { const j = job(a.id); if (j) { j.checking = true; setTimeout(() => { j.checking = false; }, 1500); } return; }
      case "reannounce": return;
      case "move_download": {
        const j = job(a.id); if (!j) return;
        if (!/^([a-z]:[\\/]|[\\/])/i.test(a.folder)) throw "Give the folder's full path";
        j.moving = true; j.move_error = null;
        setTimeout(() => { j.moving = false; j.out = `${a.folder.replace(/[\\/]+$/, "")}\\${j.name}`; }, 1500);
        return;
      }
      case "set_seed_default":
        if (!(a.rule.ratio >= 0)) throw "The sharing ratio must be 0 or more";
        s.seed_default = a.rule; return;
      case "set_seeding": {
        if (!(a.rule.ratio >= 0)) throw "The sharing ratio must be 0 or more";
        const j = job(a.id); if (j) { j.seed_ratio = a.rule.ratio; j.seed_time = a.rule.time; } return;
      }
      case "set_listen":
        if (a.listen.port !== null && a.listen.port < 1024) throw "Choose a port from 1024 to 65535";
        s.listen = a.listen; return;
      case "set_super_seed": { const j = job(a.id); if (j) j.super_seed = a.on; return; }
      case "set_torrent_nets": { for (const id of a.ids) { const j = job(id); if (j) j.nets_off = a.off; } return; }
      case "set_torrent_limit": {
        if ([a.limits.down, a.limits.up].some((v) => v !== null && v < 16384)) throw "A speed limit must be at least 16 KiB/s";
        const j = job(a.id); if (j) j.limits = a.limits; return;
      }
      case "feeds": return { feeds: s.feeds, rules: s.rules, every: s.feed_every, checking: null };
      case "add_feed":
        if (!/^https?:\/\/./.test(a.url)) throw "Give the feed's full address (https://…)";
        if (s.feeds.some((f) => f.url === a.url)) throw "This feed is already in the list";
        s.feeds.push({ url: a.url, title: null, checked: null, error: null, items: [] }); return;
      case "remove_feed": s.feeds = s.feeds.filter((f) => f.url !== a.url); return;
      case "refresh_feeds": for (const f of s.feeds) f.checked = Date.now() / 1000; return;
      case "set_feed_interval": if (!(a.minutes >= 5)) throw "Feeds can't be checked more often than every 5 minutes"; s.feed_every = a.minutes; return;
      case "set_feed_rules":
        for (const r of a.rules) {
          if (!r.name) throw "Give the rule a name";
          if (!r.must) throw `${r.name}: Give at least one word the titles must have`;
        }
        s.rules = a.rules; return;
      case "preview_rule": {
        const words = (t) => t.split(/\s+/).filter(Boolean).map((w) => w.toLowerCase());
        const ok = (t) => words(a.rule.must).every((w) => t.toLowerCase().includes(w)) && !words(a.rule.not).some((w) => t.toLowerCase().includes(w));
        return s.feeds.filter((f) => !a.rule.feeds.length || a.rule.feeds.includes(f.url))
          .flatMap((f) => f.items.filter((i) => ok(i.title)).map((i) => ({ feed: f.title || f.url, title: i.title, added: i.state === "added" })));
      }
      case "add_feed_item": {
        const i = s.feeds.find((f) => f.url === a.url)?.items.find((x) => x.id === a.id);
        if (i) { i.state = "added"; i.error = null; }
        return;
      }
      case "creating": return s.making || null;
      case "cancel_create": s.makingCancel = true; return;
      case "create_torrent": {
        const o = a.create;
        if (!/^([a-z]:[\\/]|[\\/])/i.test(o.path)) throw "Choose the file or folder to share";
        if (!/^([a-z]:[\\/]|[\\/])/i.test(o.save_to)) throw "Choose where to save the .torrent file";
        s.makingCancel = false;
        for (let i = 0; i <= 10; i++) {
          if (s.makingCancel) { s.making = null; throw "Cancelled"; }
          s.making = { hashed: i * 140 * MiB, total: 1400 * MiB };
          await new Promise((r) => setTimeout(r, 150));
        }
        s.making = null;
        const name = o.path.split(/[\\/]/).pop();
        return { path: o.save_to, name, info_hash: "c".repeat(40), magnet: `magnet:?xt=urn:btih:${"c".repeat(40)}&dn=${encodeURIComponent(name)}`,
          total: 1400 * MiB, piece_length: 1 << 20, pieces: 1400, id: o.seed ? 99 : null };
      }
      case "search_sources": return (s.sources ||= [
        { name: "Sample indexer", url: "https://indexer.example/api?apikey={key}&t=search&q={query}", enabled: true, needs_key: true, has_key: true },
        { name: "Sample site", url: "https://site.example/rss/search/{query}", enabled: false, needs_key: false, has_key: false }]);
      case "set_search_source": {
        if (!a.name.trim()) throw "Give the source a name";
        if (!a.url.includes("{query}")) throw "Put {query} in the address where the search words go";
        if (!/^https?:\/\/./.test(a.url)) throw "The address must start with http:// or https://";
        const old = s.sources.find((x) => x.name === a.old);
        if (a.url.includes("{key}") && !a.key && !old?.has_key) throw "The address has {key}: give the key";
        const v = { name: a.name.trim(), url: a.url.trim(), enabled: old ? old.enabled : true, needs_key: a.url.includes("{key}"), has_key: !!a.key || !!old?.has_key };
        s.sources = old ? s.sources.map((x) => (x === old ? v : x)) : s.sources.concat([v]);
        return;
      }
      case "remove_search_source": s.sources = s.sources.filter((x) => x.name !== a.name); return;
      case "enable_search_source": { const x = s.sources.find((y) => y.name === a.name); if (x) x.enabled = a.on; return; }
      case "search_torrents": {
        await new Promise((r) => setTimeout(r, 500));
        const on = (s.sources || []).filter((x) => x.enabled);
        if (!on.length) throw "Add a search source first (and turn it on)";
        const q = a.query.trim();
        return { network: "Sample network A", sources: on.map((x) => ({ name: x.name, found: 3, error: null })),
          results: [
            { title: `${q} 24.04 desktop amd64`, torrent: "magnet:?xt=urn:btih:" + "a".repeat(40), page: null, size: 5.7 * 1024 * MiB, seeders: 812, leechers: 40, date: null, source: on[0].name },
            { title: `${q} 24.04 server amd64`, torrent: "https://indexer.example/dl/2", page: null, size: 2.6 * 1024 * MiB, seeders: 231, leechers: 12, date: null, source: on[0].name },
            { title: `${q} 23.10 desktop amd64`, torrent: "https://indexer.example/dl/3", page: null, size: null, seeders: null, leechers: null, date: null, source: on[0].name }] };
      }
      case "fetch_result": return { bytes: null, magnet: a.url.startsWith("magnet:") ? a.url : "magnet:?xt=urn:btih:" + "b".repeat(40) };
      case "set_blocklist": s.block = a.source; return;
      case "update_blocklist": if (!s.block) return; await new Promise((r) => setTimeout(r, 400)); return;
      case "set_remote":
        if (a.password && a.password.length < 8) throw "The password needs at least 8 characters";
        if (a.on && !a.password && !s.remote_pass) throw "Choose a password first";
        if (a.password) s.remote_pass = true;
        s.remote_on = a.on; s.remote_port = a.port; s.remote_others = a.others; return;
      case "set_watch_folder":
        if (a.folder && !/^([a-z]:[\\/]|[\\/])/i.test(a.folder)) throw "Give the watch folder's full path";
        s.watch = a.folder; s.watch_error = null; return;
      case "set_encryption": s.encryption = a.encryption; return;
      case "set_torrent_metered": s.torrent_metered = a.on; return;
      case "set_slow": s.slow.on = a.on; return;
      case "set_tags": {
        const clean = (t) => t.split(/\s+/).filter(Boolean).join(" ");
        if ([...a.add, ...a.remove].some((t) => !clean(t))) throw "A tag can't be empty";
        for (const j of s.jobs.filter((x) => a.ids.includes(x.id))) {
          j.tags = (j.tags || []).filter((t) => !a.remove.some((r) => sameTag(r, t)));
          for (const t of a.add.map(clean)) if (!j.tags.some((x) => sameTag(x, t))) j.tags.push(t);
          j.tags.sort((x, y) => x.toLowerCase().localeCompare(y.toLowerCase()));
        }
        return;
      }
      case "rename_tag": {
        const inUse = s.jobs.flatMap((j) => j.tags || []).find((t) => a.to && sameTag(t, a.to) && !sameTag(t, a.from));
        if (inUse) a.to = inUse;
        for (const j of s.jobs) {
          if (!(j.tags || []).some((t) => sameTag(t, a.from))) continue;
          j.tags = j.tags.filter((t) => !sameTag(t, a.from));
          if (a.to && !j.tags.some((t) => sameTag(t, a.to))) j.tags.push(a.to.trim());
          j.tags.sort((x, y) => x.toLowerCase().localeCompare(y.toLowerCase()));
        }
        return;
      }
      case "set_slow_settings":
        if ([a.limits.web, a.limits.down, a.limits.up].some((v) => v !== null && v < 16384)) throw "A speed limit must be at least 16 KiB/s";
        Object.assign(s.slow, { limits: a.limits, schedule: a.schedule, next: a.schedule.on ? "18:00" : null }); return;
      case "set_torrent_limits":
        if ([a.limits.down, a.limits.up].some((v) => v !== null && v < 16384)) throw "A speed limit must be at least 16 KiB/s";
        s.torrent_limits = a.limits; return;
      case "set_schedule":
        if (a.schedule.on && !a.schedule.days) throw "Pick at least one day";
        s.schedule = a.schedule; return;
      case "set_when_done": s.when_done = a.when; return;
      case "can_power": return true;
      case "power_pending": return s.power || null;
      case "cancel_power": s.power = null; return;
      case "power_now": s.power = null; return;
      case "preview_power": s.power = a; return; // to look at the countdown
      case "pause": { const j = job(a.id); if (j) { j.state = "paused"; j.bps = 0; } return; }
      case "resume": { const j = job(a.id); if (j) j.state = "running"; return; }
      case "remove": s.jobs = s.jobs.filter((j) => j.id !== a.id); return;
      case "set_network": a.on ? s.off.delete(a.name) : s.off.add(a.name); return;
      case "set_cap":
        if (a.limit === null) { delete s.caps[a.name]; return; }
        s.caps[a.name] = { limit: a.limit, period: a.period, used: s.caps[a.name]?.used ?? 0, stop_at: Math.floor(a.limit * 0.94), stop_percent: 94, counted: false, overhead: 0, reached: false,
          resets: a.period.every === "never" ? null : "2027-01-01" };
        return;
      case "reset_cap": if (s.caps[a.name]) s.caps[a.name].used = 0; return;
      case "set_max_active": s.max_active = a.n; return;
      case "mirror_groups": return s.groups;
      case "set_mirror_groups": s.groups = a.groups; return;
      case "set_lookup_network": s.lookup_choice = a.name || ""; return;
      case "set_after": {
        if (a.after.scan.kind === "custom" && !a.after.scan.program) throw "Name the scanner's program";
        s.after = { ...s.after, ...a.after };
        return;
      }
      case "scan_now": case "unpack_now": {
        const j = s.jobs.find((x) => x.id === a.id);
        if (!j || j.state !== "done") throw "Only a finished web download can be scanned or unpacked";
        if (cmd === "scan_now" && (s.after?.scan?.kind || "off") === "off") throw "Choose a virus scanner in Settings first";
        const scanning = cmd === "scan_now";
        j.after = { ...(j.after || {}), step: scanning ? "scanning" : "unpacking", progress: scanning ? undefined : 0, error: undefined };
        const tick = setInterval(() => {
          if (!scanning && j.after.progress < 1) { j.after.progress = Math.min(1, j.after.progress + 0.25); return; }
          clearInterval(tick);
          j.after.step = undefined; j.after.progress = undefined;
          if (scanning) j.after.scan = { by: s.after?.system_scanner || "Windows Defender", clean: true, at: Math.floor(Date.now() / 1000) };
          else j.after.unpacked = { path: j.out.replace(/\.[^.\\]+$/, ""), files: 12, bytes: 3 * MiB, skipped: 0, deleted: false };
        }, 400);
        return;
      }
      case "grab_page": {
        await new Promise((r) => setTimeout(r, 500));
        if (!/^https?:\/\//i.test(a.url)) throw "A web page's address starts with http:// or https://";
        const base = a.url.replace(/[^/]*$/, "");
        const f = (n, page = false) => ({ url: base + encodeURI(n), name: n, category: page ? "Web pages" : categoryOf(n), page });
        const found = [f("example-os-24.04-x86_64.iso"), f("example-os-24.04-arm64.iso"), f("SHA256SUMS.txt"), f("release notes.pdf"),
          f("screenshot-1.png"), f("screenshot-2.png"), f("logo.svg"), f("intro.mp4"), f("theme.mp3"), f("tools-1.2.zip"), f("setup.exe"),
          f("older/", true), f("about.html", true), f("download", true)];
        if (a.deeper) found.push(f("older/example-os-22.04-x86_64.iso"), f("older/notes-22.04.pdf"));
        return { network: "Sample network A", grabbed: { page: a.url, found, deeper: a.deeper ? 2 : 0, failed: a.deeper ? [[base + "about.html", "server replied HTTP 404"]] : [], cut: false } };
      }
      case "find_mirrors": await new Promise((r) => setTimeout(r, 600));
        return { network: "Sample network A", found: { mirrors: [
          { url: a.url.replace(/^https?:\/\/[^/]+/, "https://mirror-one.example"), origin: "metalink", priority: 1, location: "DE" },
          { url: a.url.replace(/^https?:\/\/[^/]+/, "https://mirror-two.example"), origin: "group", priority: null, location: null }],
          sha256: "f".repeat(64), sha256_from: "Metalink", size: 70254592, notes: ["Metalink: 1 mirror(s)", "mirror list: 1 suggestion(s)"] } };
      case "inspect_stream": await new Promise((r) => setTimeout(r, 500));
        if (a.url.includes("live")) throw "this is a live stream (its playlist has no end yet); dm downloads only finished videos";
        return { network: "Sample network A", info: { best: 2, duration: 754.2, segments: 189, encrypted: true, ffmpeg: false, qualities: [
          { bandwidth: 800000, resolution: [640, 360], codecs: "avc1.4d401e,mp4a.40.2", separate_audio: false },
          { bandwidth: 1400000, resolution: [854, 480], codecs: "avc1.4d401f,mp4a.40.2", separate_audio: false },
          { bandwidth: 2800000, resolution: [1280, 720], codecs: "avc1.4d401f", separate_audio: true }],
          audio_tracks: [{ language: "en", name: "English", default: true }, { language: "fr", name: "Français", default: false },
            { language: "en-GB", name: "English (commentary)", default: false }] } };
      case "test_mirrors": await new Promise((r) => setTimeout(r, 700));
        return { network: "Sample network A", results: a.urls.map((u, i) => ({ url: u, ok: !u.includes("two"), problem: u.includes("two") ? "HTTP 404" : null,
          size: 70254592, ttfb_ms: 80 + i * 60, bps: 30e6 / (i + 1) })) };
      case "add": { const id = Math.max(0, ...s.jobs.map((j) => j.id)) + 1; const stream = !!a.download.stream;
        const name = (fileNameOf(a.download.url) || "download").replace(/\.(m3u8?|mpd)$/i, stream ? ".mp4" : "$&");
        s.jobs.push({ id, kind: stream ? "stream" : "http", parts: stream ? [0, 189] : undefined, name, category: categoryOf(name), url: a.download.url, mirrors: a.download.mirrors, sha256: a.download.sha256, out: `${s.folder}\\${name}`,
          state: "queued", error: null, total: null, done: 0, bps: 0, eta: null, added: Date.now() / 1000, completed: null, active_secs: 0, finished: null, nets: [], sources: [] });
        return id; }
      case "torrent_info": throw "command torrent_info not found";
      case "add_torrent": throw "command add_torrent not found";
      default: return null;
    }
  };
}
