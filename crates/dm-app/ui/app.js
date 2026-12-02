"use strict";

// ---------------------------------------------------------------------------
// Backend: the Tauri app, or sample data when the page is opened on its own.
// ---------------------------------------------------------------------------

const tauri = window.__TAURI__;
const call = tauri ? (cmd, args) => tauri.core.invoke(cmd, args) : previewBackend();

// ---------------------------------------------------------------------------
// Formatting
// ---------------------------------------------------------------------------

function fmtBytes(b) {
  const u = ["B", "KiB", "MiB", "GiB", "TiB"];
  let v = b, i = 0;
  while (v >= 1024 && i < u.length - 1) { v /= 1024; i++; }
  return i === 0 ? `${b} B` : `${v.toFixed(v >= 100 ? 0 : 1)} ${u[i]}`;
}

function fmtBps(bps) {
  if (bps >= 1e9) return `${(bps / 1e9).toFixed(2)} Gbit/s`;
  if (bps >= 1e6) return `${(bps / 1e6).toFixed(1)} Mbit/s`;
  return `${Math.round(bps / 1e3)} kbit/s`;
}

function fmtSecs(s) {
  if (s < 1) return "<1 s";
  if (s < 60) return `${Math.round(s)} s`;
  if (s < 3600) return `${Math.floor(s / 60)} min ${Math.round(s % 60)} s`;
  return `${Math.floor(s / 3600)} h ${Math.round((s % 3600) / 60)} min`;
}

function hostOf(url) {
  try { return new URL(url).host; } catch { return url; }
}

// Each network keeps its colour for as long as the app is open.
const palette = ["#1d9bb5", "#7c5ce6", "#e08a1e", "#e0456b", "#2fa45a", "#5a7fa6"];
const colours = new Map();
function colourOf(name) {
  if (!colours.has(name)) colours.set(name, palette[colours.size % palette.length]);
  return colours.get(name);
}

function el(tag, cls, text) {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  if (text !== undefined) e.textContent = text;
  return e;
}

function setText(e, t) { if (e.textContent !== t) e.textContent = t; }

// ---------------------------------------------------------------------------
// Add form
// ---------------------------------------------------------------------------

const $ = (id) => document.getElementById(id);
const form = $("add-form"), urlIn = $("url"), addErr = $("add-error");

$("more-toggle").addEventListener("click", () => {
  const more = $("more");
  more.hidden = !more.hidden;
  $("more-toggle").setAttribute("aria-expanded", String(!more.hidden));
  setText($("more-toggle"), more.hidden ? "More options" : "Fewer options");
});

form.addEventListener("submit", async (ev) => {
  ev.preventDefault();
  addErr.hidden = true;
  const url = urlIn.value.trim();
  if (!url) { urlIn.focus(); return; }
  const download = {
    url,
    mirrors: $("mirrors").value.split(/\s+/).filter(Boolean),
    sha256: $("sha").value.trim() || null,
    folder: $("folder").value.trim() || null,
  };
  $("add-btn").disabled = true;
  try {
    await call("add", { download });
    urlIn.value = "";
    $("mirrors").value = "";
    $("sha").value = "";
    refresh();
  } catch (e) {
    addErr.textContent = String(e);
    addErr.hidden = false;
  } finally {
    $("add-btn").disabled = false;
  }
});

$("reset-usage").addEventListener("click", () => confirmThen($("reset-usage"), "Reset? Click again", () => call("reset_usage")));
$("pause-all").addEventListener("click", () => call("pause_all").then(refresh));
$("resume-all").addEventListener("click", () => call("resume_all").then(refresh));
$("clear-done").addEventListener("click", () => call("clear_done").then(refresh));
$("max-active").addEventListener("change", (e) => call("set_max_active", { n: Number(e.target.value) }).then(refresh));

/** A second click within 3 s confirms. */
function confirmThen(button, prompt, action) {
  if (button.dataset.armed) {
    delete button.dataset.armed;
    button.classList.remove("danger");
    setText(button, button.dataset.label);
    action().then(refresh);
    return;
  }
  button.dataset.armed = "1";
  button.dataset.label = button.textContent;
  button.classList.add("danger");
  setText(button, prompt);
  setTimeout(() => {
    if (button.dataset.armed) {
      delete button.dataset.armed;
      button.classList.remove("danger");
      setText(button, button.dataset.label);
    }
  }, 3000);
}

// ---------------------------------------------------------------------------
// Networks
// ---------------------------------------------------------------------------

const netCards = new Map();

function renderNetworks(networks) {
  const usable = networks.filter((n) => n.usable || n.used > 0);
  const others = networks.filter((n) => !n.usable && n.used === 0);
  const box = $("nets");
  const seen = new Set();
  usable.forEach((n, i) => {
    seen.add(n.name);
    let c = netCards.get(n.name);
    if (!c) {
      c = makeNetCard(n.name);
      netCards.set(n.name, c);
    }
    if (box.children[i] !== c.root) box.insertBefore(c.root, box.children[i] || null);
    c.root.style.setProperty("--net", colourOf(n.name));
    c.root.classList.toggle("off", !n.on || !n.usable);
    setText(c.ip, n.ip || "");
    c.toggle.checked = n.on;
    c.toggle.disabled = !n.usable && !n.on;
    setText(c.speed, n.on && n.usable ? fmtBps(n.bps) : n.usable ? "Off" : "Not connected");
    setText(c.conns, n.connections ? `${n.connections} connection${n.connections === 1 ? "" : "s"}` : "idle");
    setText(c.used, `${fmtBytes(n.used)} used`);
    c.state.hidden = n.usable;
    setText(c.state, n.reason ? `Not usable: ${n.reason}` : "");
  });
  for (const [name, c] of netCards) {
    if (!seen.has(name)) { c.root.remove(); netCards.delete(name); }
  }
  const det = $("other-nets");
  det.hidden = others.length === 0;
  setText(det.querySelector("summary"), `${others.length} other interface${others.length === 1 ? "" : "s"} can't be used`);
  const list = others.map((n) => `${n.name}: ${n.reason || "not usable"}`).join("\n");
  if (det.dataset.list !== list) {
    det.dataset.list = list;
    const ul = det.querySelector("ul");
    ul.replaceChildren(...others.map((n) => el("li", "", `${n.name}: ${n.reason || "not usable"}`)));
  }
  if (usable.length === 0) {
    box.replaceChildren(el("div", "empty", "No usable network found. Connect Wi-Fi, Ethernet or a phone tether."));
    netCards.clear();
  } else if (box.querySelector(".empty")) {
    box.querySelector(".empty").remove();
  }
}

function makeNetCard(name) {
  const root = el("div", "card net");
  const head = el("div", "net-head");
  const titles = el("div");
  titles.append(el("div", "net-name", name));
  const ip = el("div", "net-ip");
  titles.append(ip);
  const sw = el("label", "switch");
  sw.title = "Use this network for downloads";
  const toggle = el("input");
  toggle.type = "checkbox";
  toggle.setAttribute("aria-label", `Use ${name}`);
  sw.append(toggle, el("span"));
  toggle.addEventListener("change", () => call("set_network", { name, on: toggle.checked }).then(refresh));
  head.append(titles, sw);
  const speed = el("div", "net-speed");
  const meta = el("div", "net-meta");
  const conns = el("span"), used = el("span");
  meta.append(conns, used);
  const state = el("div", "net-state");
  root.append(head, speed, meta, state);
  return { root, ip, toggle, speed, conns, used, state };
}

// ---------------------------------------------------------------------------
// Downloads
// ---------------------------------------------------------------------------

const jobRows = new Map();
const stateLabel = { queued: "Waiting", running: "Downloading", paused: "Paused", done: "Done", failed: "Failed" };

function renderJobs(jobs) {
  const box = $("jobs");
  $("empty").hidden = jobs.length > 0;
  const seen = new Set();
  jobs.forEach((j, i) => {
    seen.add(j.id);
    let r = jobRows.get(j.id);
    if (!r) {
      r = makeJobRow(j.id);
      jobRows.set(j.id, r);
    }
    if (box.children[i] !== r.root) box.insertBefore(r.root, box.children[i] || null);
    updateJobRow(r, j);
  });
  for (const [id, r] of jobRows) {
    if (!seen.has(id)) { r.root.remove(); jobRows.delete(id); }
  }
}

function makeJobRow(id) {
  const root = el("div", "card job");
  const top = el("div", "job-top");
  const main = el("div", "job-main");
  const nameLine = el("div", "job-name");
  const name = el("span");
  const pill = el("span", "pill");
  nameLine.append(name, pill);
  const src = el("div", "job-src");
  main.append(nameLine, src);
  const actions = el("div", "job-actions");
  const primary = el("button");
  const reveal = el("button", "", "Show in folder");
  const remove = el("button", "", "Remove");
  actions.append(primary, reveal, remove);
  top.append(main, actions);

  const bar = el("div", "bar");
  const fill = el("div", "bar-fill");
  bar.append(fill);
  const line = el("div", "job-line");
  const left = el("span"), right = el("span");
  line.append(left, right);
  const hint = el("div", "job-hint");
  const error = el("div", "job-error");
  const chips = el("div", "chips");
  root.append(top, bar, line, hint, error, chips);

  const r = { root, name, pill, src, primary, reveal, remove, fill, left, right, hint, error, chips, state: null, segs: new Map() };
  primary.addEventListener("click", () => {
    const cmd = r.state === "running" || r.state === "queued" ? "pause" : "resume";
    call(cmd, { id }).then(refresh);
  });
  reveal.addEventListener("click", () => call("reveal", { id }).catch((e) => showRowError(r, e)));
  remove.addEventListener("click", () => {
    if (r.state === "done") call("remove", { id }).then(refresh);
    else confirmThen(remove, "Delete partial file?", () => call("remove", { id }));
  });
  return r;
}

function showRowError(r, e) {
  r.error.hidden = false;
  setText(r.error, String(e));
}

function updateJobRow(r, j) {
  r.state = j.state;
  r.root.className = `card job ${j.state}`;
  setText(r.name, j.name);
  setText(r.pill, stateLabel[j.state]);
  r.pill.className = `pill ${j.state}`;
  const servers = j.mirrors ? ` + ${j.mirrors} mirror${j.mirrors === 1 ? "" : "s"}` : "";
  setText(r.src, `${hostOf(j.url)}${servers} → ${j.out}`);
  r.src.title = j.url;

  const running = j.state === "running", queued = j.state === "queued";
  r.primary.hidden = j.state === "done";
  setText(r.primary, running || queued ? "Pause" : j.state === "failed" ? "Retry" : "Resume");

  // Progress bar: the done part, split by how much each network brought in.
  const pct = j.total ? Math.min(100, (j.done / j.total) * 100) : j.state === "done" ? 100 : 0;
  r.fill.style.width = `${pct}%`;
  const fetched = j.nets.reduce((s, n) => s + n.bytes, 0);
  const segNames = new Set();
  for (const n of j.nets) {
    segNames.add(n.name);
    let s = r.segs.get(n.name);
    if (!s) { s = el("span"); r.segs.set(n.name, s); r.fill.append(s); }
    s.style.background = colourOf(n.name);
    s.style.flexGrow = String(fetched ? n.bytes / fetched : 0);
    s.title = `${n.name}: ${fmtBytes(n.bytes)}`;
  }
  for (const [name, s] of r.segs) if (!segNames.has(name)) { s.remove(); r.segs.delete(name); }
  if (j.nets.length === 0 || fetched === 0) {
    // Nothing fetched in this run yet (e.g. resumed): show the done part in grey-blue.
    if (!r.segs.has("")) { const s = el("span"); s.style.flexGrow = "1"; s.style.background = "var(--faint)"; r.segs.set("", s); r.fill.append(s); }
  } else if (r.segs.has("")) { r.segs.get("").remove(); r.segs.delete(""); }

  const size = j.total != null ? `${fmtBytes(j.done)} of ${fmtBytes(j.total)}` : fmtBytes(j.done);
  if (running) {
    setText(r.left, `${size}${j.total ? ` · ${pct.toFixed(1)}%` : ""}`);
    setText(r.right, `${fmtBps(j.bps)}${j.eta != null ? ` · ${fmtSecs(j.eta)} left` : ""}`);
  } else if (j.state === "done" && j.finished) {
    const f = j.finished;
    const resumed = f.resumed ? ` (${fmtBytes(f.resumed)} resumed)` : "";
    setText(r.left, `${fmtBytes(j.total || j.done)} in ${fmtSecs(f.secs)}${resumed}`);
    setText(r.right, `${fmtBps(f.bps)} average`);
  } else {
    setText(r.left, j.done ? size : j.total ? `0 of ${fmtBytes(j.total)}` : "");
    setText(r.right, "");
  }

  r.hint.hidden = !(queued && j.error);
  setText(r.hint, queued && j.error ? j.error : "");
  r.error.hidden = !(j.state === "failed" && j.error);
  if (j.state === "failed") setText(r.error, j.error || "");

  // One chip per network: its speed now, connections, and bytes this run.
  const showChips = running || (j.state === "done" && j.nets.length > 1);
  r.chips.hidden = !showChips;
  if (showChips) {
    const key = j.nets.map((n) => n.name).join("|");
    if (r.chips.dataset.key !== key) {
      r.chips.dataset.key = key;
      r.chips.replaceChildren(...j.nets.map((n) => {
        const c = el("span", "chip");
        c.style.setProperty("--net", colourOf(n.name));
        c.append(el("span", "dot"), el("b", "", n.name), el("span", "val"), el("span", "note"));
        return c;
      }));
    }
    j.nets.forEach((n, i) => {
      const c = r.chips.children[i];
      const share = fetched ? Math.round((n.bytes / fetched) * 100) : 0;
      const val = running
        ? `${fmtBps(n.bps)} · ${n.connections} conn · ${fmtBytes(n.bytes)}`
        : `${fmtBytes(n.bytes)} (${share}%)`;
      setText(c.querySelector(".val"), val);
      setText(c.querySelector(".note"), n.note ? `· ${n.note}` : "");
    });
  }
}

// ---------------------------------------------------------------------------
// Refresh loop
// ---------------------------------------------------------------------------

let busy = false;
async function refresh() {
  if (busy) return;
  busy = true;
  try {
    const s = await call("state");
    setText($("total-speed"), fmtBps(s.bps));
    $("folder").placeholder = s.folder;
    if (document.activeElement !== $("max-active")) $("max-active").value = String(s.max_active);
    renderNetworks(s.networks);
    renderJobs(s.jobs);
  } catch (e) {
    console.error(e);
  } finally {
    busy = false;
  }
}

refresh();
setInterval(() => { if (!document.hidden) refresh(); }, 500);
urlIn.focus();

// ---------------------------------------------------------------------------
// Preview: sample data, so the layout can be checked in a plain browser.
// ---------------------------------------------------------------------------

function previewBackend() {
  document.getElementById("preview-note").hidden = false;
  const MiB = 1024 * 1024;
  const t0 = Date.now();
  let off = new Set();
  const jobs = [
    { id: 3, name: "alpine-standard-3.24.4-x86_64.iso", url: "https://dl-cdn.alpinelinux.org/alpine/v3.24/releases/x86_64/alpine-standard-3.24.4-x86_64.iso", mirrors: 1, out: "C:\\Users\\you\\Downloads\\alpine-standard-3.24.4-x86_64.iso", state: "running", error: null, total: 353 * MiB, done: 0, bps: 0, eta: null, nets: [], finished: null },
    { id: 4, name: "ubuntu-26.04-desktop-amd64.iso", url: "https://releases.ubuntu.com/26.04/ubuntu-26.04-desktop-amd64.iso", mirrors: 0, out: "C:\\Users\\you\\Downloads\\ubuntu-26.04-desktop-amd64.iso", state: "queued", error: null, total: null, done: 0, bps: 0, eta: null, nets: [], finished: null },
    { id: 2, name: "big-dataset.tar.zst", url: "https://data.example.org/big-dataset.tar.zst", mirrors: 0, out: "C:\\Users\\you\\Downloads\\big-dataset.tar.zst", state: "paused", error: null, total: 2048 * MiB, done: 611 * MiB, bps: 0, eta: null, nets: [], finished: null },
    { id: 1, name: "alpine-virt-3.24.4-x86_64.iso", url: "https://mirrors.tuna.tsinghua.edu.cn/alpine/v3.24/releases/x86_64/alpine-virt-3.24.4-x86_64.iso", mirrors: 1, out: "C:\\Users\\you\\Downloads\\alpine-virt-3.24.4-x86_64.iso", state: "done", error: null, total: 67 * MiB, done: 67 * MiB, bps: 0, eta: null, nets: [{ name: "Sample network A", bps: 0, connections: 0, bytes: 21 * MiB, note: null }, { name: "Sample network B", bps: 0, connections: 0, bytes: 46 * MiB, note: null }], finished: { secs: 7.8, bps: 71.7e6, resumed: 0 } },
    { id: 0, name: "old-release.zip", url: "https://example.com/old-release.zip", mirrors: 0, out: "C:\\Users\\you\\Downloads\\old-release.zip", state: "failed", error: "server replied HTTP 404", total: null, done: 0, bps: 0, eta: null, nets: [], finished: null },
  ];
  return async (cmd, args) => {
    if (cmd === "set_network") { args.on ? off.delete(args.name) : off.add(args.name); return; }
    if (cmd === "add") throw new Error("Preview only: open this page in the dm app to download.");
    if (cmd !== "state") return;
    const t = (Date.now() - t0) / 1000;
    const wifi = off.has("Sample network A") ? 0 : 38e6 + 6e6 * Math.sin(t / 2);
    const phone = off.has("Sample network B") ? 0 : 170e6 + 25e6 * Math.sin(t / 3 + 1);
    const j = jobs[0];
    j.done = Math.min(j.total, (40 + t * 22) * MiB);
    j.bps = wifi + phone;
    j.eta = (j.total - j.done) * 8 / j.bps;
    j.nets = [
      { name: "Sample network A", bps: wifi, connections: wifi ? 3 : 0, bytes: j.done * 0.18, note: null },
      { name: "Sample network B", bps: phone, connections: phone ? 4 : 0, bytes: j.done * 0.82, note: null },
    ];
    return {
      bps: j.bps, max_active: 1, folder: "C:\\Users\\you\\Downloads", jobs,
      networks: [
        { name: "Sample network A", ip: "192.0.2.10", usable: true, reason: null, on: !off.has("Sample network A"), bps: wifi, connections: wifi ? 3 : 0, used: 1.31 * 1024 * MiB },
        { name: "Sample network B", ip: "198.51.100.20", usable: true, reason: null, on: !off.has("Sample network B"), bps: phone, connections: phone ? 4 : 0, used: 4.52 * 1024 * MiB },
        { name: "Sample adapter C", ip: null, usable: false, reason: "down", on: true, bps: 0, connections: 0, used: 0 },
        { name: "Sample adapter D", ip: "203.0.113.5", usable: false, reason: "no gateway (no internet route)", on: true, bps: 0, connections: 0, used: 0 },
      ],
    };
  };
}
