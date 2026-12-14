const $ = (id) => document.getElementById(id);

// The extension's own text, in the browser's language (_locales/<code>/messages.json; English
// where there's none). A message's $NAME$ placeholders take the arguments in order.
const msg = (name, ...subs) => chrome.i18n.getMessage(name, subs.map(String));
// (Written as a browser does, pt-BR; a folder name, pt_BR, read as one; anything else: English.)
const LOCALE = (() => {
  try { return Intl.getCanonicalLocales((msg("locale") || "en").replace(/_/g, "-"))[0]; } catch { return "en"; }
})();
/** A message with plural forms: name_one, name_few, name_many, name_other, as the language has. */
function msgN(n, name, ...subs) {
  return msg(`${name}_${new Intl.PluralRules(LOCALE).select(n)}`, n, ...subs) || msg(`${name}_other`, n, ...subs);
}
/** `v` with `digits` decimals, as the language writes numbers. */
function num(v, digits) {
  if (LOCALE === "en") return v.toFixed(digits);
  return new Intl.NumberFormat(LOCALE, { minimumFractionDigits: digits, maximumFractionDigits: digits, useGrouping: false }).format(v);
}

/** The popup's own text: data-msg (the text; a {name} in it stands for the child with
 * data-slot="name", kept where the translation puts it) and data-msg-title. */
function translatePopup() {
  document.documentElement.lang = LOCALE;
  for (const e of document.querySelectorAll("[data-msg-title]")) e.title = msg(e.dataset.msgTitle);
  for (const e of document.querySelectorAll("[data-msg]")) {
    const text = msg(e.dataset.msg);
    if (!text) continue;
    const slots = Object.fromEntries([...e.querySelectorAll("[data-slot]")].map((c) => [c.dataset.slot, c]));
    e.replaceChildren(...text.split(/\{(\w+)\}/).map((p, i) => (i % 2 ? slots[p] ?? `{${p}}` : p)).filter((p) => p !== ""));
  }
}
translatePopup();
const DEFAULTS = { enabled: true, minSizeMB: 1, skip: "", incognito: false, bypassUntil: 0 };

async function load() {
  const s = { ...DEFAULTS, ...(await chrome.storage.local.get([...Object.keys(DEFAULTS), "lastError"])) };
  $("enabled").checked = s.enabled;
  $("minSizeMB").value = s.minSizeMB;
  $("skip").value = s.skip;
  $("incognito").checked = s.incognito;
  showBypass(s.bypassUntil);
  if (s.lastError) {
    // What it was is a kind ("magnet"); before, an English phrase ("a magnet link").
    const { what, error } = s.lastError;
    $("error").textContent = msg(`lastError_${what}`, error) || msg("lastErrorOther", what, error);
    $("error").hidden = false;
  }
  chrome.action.setBadgeText({ text: "" });
  status();
}

let bypassTimer = null;
/** "Downloads stay in the browser for N s more", counting down while the popup is open. */
function showBypass(until) {
  clearTimeout(bypassTimer);
  const left = Math.ceil((until - Date.now()) / 1000);
  $("bypassing").hidden = left <= 0;
  $("bypassing").textContent = msg("bypassLeft", left);
  if (left > 0) bypassTimer = setTimeout(() => showBypass(until), 1000);
}

async function status() {
  const el = $("status");
  let r;
  try { r = await chrome.runtime.sendNativeMessage("app.dm.host", { type: "ping" }); } catch (e) { r = { ok: false, error: String(e?.message || e), missing: true }; }
  if (r?.ok && r.running) { el.textContent = msg("statusRunning", r.version || ""); el.className = "status ok"; }
  else if (r?.ok) { el.textContent = msg("statusStarts"); el.className = "status"; }
  else if (r?.missing) { el.textContent = msg("statusMissing"); el.className = "status bad"; el.title = r.error; }
  else { el.textContent = msg("statusNoAnswer"); el.className = "status bad"; el.title = r?.error || ""; }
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
  const u = ["sizeB", "sizeKB", "sizeMB", "sizeGB"];
  let i = 0;
  while (n >= 1000 && i < u.length - 1) { n /= 1000; i++; }
  return msg(u[i], num(n, i ? 1 : 0));
}

function fmtLength(s) {
  if (!s) return null;
  const m = Math.floor(s / 60), h = Math.floor(m / 60);
  return h ? msg("lengthHours", h, m % 60) : m ? msg("lengthMinutes", m, Math.round(s % 60)) : msg("lengthSeconds", Math.round(s));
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
    const why = f.live ? msg("whyLive") : f.drm ? msg("whyDrm") : null;
    const qualities = !f.qualities ? null : f.height ? msgN(f.qualities, "qualitiesUpTo", f.height) : msgN(f.qualities, "qualities");
    const bits = f.kind !== "media"
      ? [msg("stream"), qualities, fmtLength(f.duration), why || (f.stitched ? msg("stitched") : null)]
      : [/^audio/i.test(f.mime) ? msg("soundFile") : msg("videoFile"), fmtSize(f.size)];
    info.textContent = bits.filter(Boolean).join(" · ");
    what.append(name, info);
    const b = document.createElement("button");
    b.textContent = msg("download");
    b.disabled = !!why;
    b.addEventListener("click", async () => {
      b.disabled = true;
      b.textContent = msg("sending");
      const r = await chrome.runtime.sendMessage({ type: "found", tabId: tab.id, url: f.url }).catch((e) => ({ ok: false, error: String(e) }));
      b.textContent = r?.ok ? msg("sentToDm") : msg("failed");
      if (!r?.ok) { $("error").textContent = msg("couldntTake", r?.error || msg("noAnswer")); $("error").hidden = false; b.disabled = false; }
    });
    li.append(what, b);
    return li;
  }));
}

load();
found();
