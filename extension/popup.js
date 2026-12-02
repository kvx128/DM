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

load();
