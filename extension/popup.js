const $ = (id) => document.getElementById(id);
const DEFAULTS = { enabled: true, minSizeMB: 1, skip: "", incognito: false, bypassUntil: 0 };

async function load() {
  const s = { ...DEFAULTS, ...(await chrome.storage.local.get([...Object.keys(DEFAULTS), "lastError"])) };
  $("enabled").checked = s.enabled;
  $("minSizeMB").value = s.minSizeMB;
  $("skip").value = s.skip;
  $("incognito").checked = s.incognito;
  showBypass(s.bypassUntil);
  if (s.lastError) {
    $("error").textContent = `Last time dm couldn't take ${s.lastError.what}: ${s.lastError.error}. The browser kept it.`;
    $("error").hidden = false;
  }
  chrome.action.setBadgeText({ text: "" });
  status();
}

function showBypass(until) {
  const left = Math.ceil((until - Date.now()) / 1000);
  $("bypassing").hidden = left <= 0;
  $("bypassing").textContent = `Downloads stay in the browser for ${left} s more.`;
}

async function status() {
  const el = $("status");
  let r;
  try { r = await chrome.runtime.sendNativeMessage("app.dm.host", { type: "ping" }); } catch (e) { r = { ok: false, error: String(e?.message || e), missing: true }; }
  if (r?.ok && r.running) { el.textContent = `dm ${r.version || ""} is running`; el.className = "status ok"; }
  else if (r?.ok) { el.textContent = "dm starts when a download comes"; el.className = "status"; }
  else if (r?.missing) { el.textContent = "dm isn't installed"; el.className = "status bad"; el.title = r.error; }
  else { el.textContent = "dm doesn't answer"; el.className = "status bad"; el.title = r?.error || ""; }
}

for (const id of ["enabled", "incognito"]) $(id).addEventListener("change", (e) => chrome.storage.local.set({ [id]: e.target.checked }));
$("minSizeMB").addEventListener("change", (e) => chrome.storage.local.set({ minSizeMB: Math.max(0, Number(e.target.value) || 0) }));
$("skip").addEventListener("change", (e) => chrome.storage.local.set({ skip: e.target.value }));
$("bypass").addEventListener("click", async () => {
  const until = Date.now() + 60_000;
  await chrome.storage.local.set({ bypassUntil: until });
  showBypass(until);
});
$("open").addEventListener("click", async () => {
  try { await chrome.runtime.sendNativeMessage("app.dm.host", { type: "show" }); } catch {}
  window.close();
});

function fmtSize(n) {
  if (!n) return null;
  const u = ["B", "KB", "MB", "GB"];
  let i = 0;
  while (n >= 1000 && i < u.length - 1) { n /= 1000; i++; }
  return `${n.toFixed(i ? 1 : 0)} ${u[i]}`;
}

function fmtLength(s) {
  if (!s) return null;
  const m = Math.floor(s / 60), h = Math.floor(m / 60);
  return h ? `${h} h ${m % 60} min` : m ? `${m} min ${Math.round(s % 60)} s` : `${Math.round(s)} s`;
}

/** What the page played: HLS streams and video or sound files, newest last. */
async function found() {
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  if (!tab) return;
  const list = (await chrome.storage.session.get(`found:${tab.id}`))[`found:${tab.id}`] || [];
  $("found").hidden = !list.length;
  $("found-list").replaceChildren(...list.map((f) => {
    const li = document.createElement("li");
    const what = document.createElement("div");
    what.className = "what";
    const name = document.createElement("div");
    let file = "";
    try { file = decodeURIComponent(new URL(f.url).pathname.split("/").pop()); } catch {}
    name.textContent = f.title || file || f.url;
    name.title = f.url;
    const info = document.createElement("div");
    info.className = "muted small";
    const why = f.live ? "live: dm downloads only finished videos"
      : f.drm ? "protected (DRM): dm can't download it"
      : f.stitched ? "made of several parts (such as ads): dm can't download it" : null;
    const bits = f.kind !== "media"
      ? ["Stream", f.qualities ? `${f.qualities} ${f.qualities === 1 ? "quality" : "qualities"}${f.height ? `, up to ${f.height}p` : ""}` : null, fmtLength(f.duration), why]
      : [/^audio/i.test(f.mime) ? "Sound file" : "Video file", fmtSize(f.size)];
    info.textContent = bits.filter(Boolean).join(" · ");
    what.append(name, info);
    const b = document.createElement("button");
    b.textContent = "Download";
    b.disabled = !!why;
    b.addEventListener("click", async () => {
      b.disabled = true;
      b.textContent = "Sending…";
      const r = await chrome.runtime.sendMessage({ type: "found", tabId: tab.id, url: f.url }).catch((e) => ({ ok: false, error: String(e) }));
      b.textContent = r?.ok ? "Sent to dm" : "Failed";
      if (!r?.ok) { $("error").textContent = `dm couldn't take it: ${r?.error || "no answer"}`; $("error").hidden = false; b.disabled = false; }
    });
    li.append(what, b);
    return li;
  }));
}

load();
found();
