// dm extension: hands the browser's downloads, .torrent files and magnet links to the
// dm app, through its native-messaging host ("app.dm.host", installed with dm).
//
// It fails open: a download is paused while dm is asked, cancelled only once dm says
// it has it, and resumed in the browser on any error (dm not installed, not answering).

const HOST = "app.dm.host";
const MiB = 1024 * 1024;
const MAX_TORRENT = 10 * MiB;
const DEFAULTS = {
  enabled: true,
  // Smaller downloads stay in the browser (unknown sizes go to dm).
  minSizeMB: 1,
  // File types and sites the browser keeps, e.g. "pdf, jpg, example.com".
  skip: "",
  incognito: false,
  // Until then, downloads stay in the browser ("let the browser have the next one").
  bypassUntil: 0,
};

async function settings() {
  return { ...DEFAULTS, ...(await chrome.storage.local.get(Object.keys(DEFAULTS))) };
}

/** Send one message to dm. Never throws: failures come back as { ok: false, error }. */
async function send(msg) {
  try {
    const r = await chrome.runtime.sendNativeMessage(HOST, msg);
    return r || { ok: false, error: "dm gave no answer" };
  } catch (e) {
    const text = String(e?.message || e);
    const missing = /not found|no such native application|access to the specified native/i.test(text);
    return { ok: false, missing, error: missing ? "dm's browser helper isn't installed" : text };
  }
}

async function report(r, what) {
  if (r?.ok) {
    await chrome.storage.local.set({ lastError: null });
    await chrome.action.setBadgeText({ text: "" });
  } else {
    await chrome.storage.local.set({ lastError: { what, error: r?.error || "unknown error", at: Date.now() } });
    await chrome.action.setBadgeBackgroundColor({ color: "#b91c1c" });
    await chrome.action.setBadgeText({ text: "!" });
  }
}

/** The browser's cookies for `url`, as a Cookie header. */
async function cookiesFor(url, storeId) {
  try {
    const list = await chrome.cookies.getAll(storeId ? { url, storeId } : { url });
    return list.map((c) => `${c.name}=${c.value}`).join("; ") || null;
  } catch {
    return null;
  }
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

/** The name the browser picked (from the server's Content-Disposition, say). Chrome
 *  settles it just after the download starts; Firefox has it at once. */
async function chosenName(id) {
  for (let i = 0; i < 15; i++) {
    const [d] = await chrome.downloads.search({ id });
    if (d?.filename) return d.filename.split(/[\\/]/).pop() || null;
    await sleep(100);
  }
  return null;
}

function skipped(s, url, name) {
  const words = s.skip.split(/[\s,;]+/).map((w) => w.trim().toLowerCase().replace(/^\*?\./, "")).filter(Boolean);
  if (!words.length) return false;
  let host = "";
  try { host = new URL(url).hostname.toLowerCase(); } catch {}
  const ext = ((name || new URL(url).pathname).match(/\.([a-z0-9]{1,10})$/i)?.[1] || "").toLowerCase();
  return words.some((w) => w === ext || host === w || host.endsWith("." + w));
}

function looksLikeTorrent(item, url) {
  return /bittorrent/i.test(item.mime || "") || /\.torrent(?:$|[?#])/i.test(url) || /\.torrent$/i.test(item.filename || "");
}

function toBase64(bytes) {
  let s = "";
  for (let i = 0; i < bytes.length; i += 0x8000) s += String.fromCharCode.apply(null, bytes.subarray(i, i + 0x8000));
  return btoa(s);
}

/** Fetch a .torrent file as the browser would (with its cookies) and hand dm its bytes. */
async function sendTorrent(item, url) {
  const resp = await fetch(url, { credentials: "include" });
  if (!resp.ok) return { ok: false, error: `the .torrent link answered HTTP ${resp.status}` };
  const len = Number(resp.headers.get("content-length") || 0);
  if (len > MAX_TORRENT) return { ok: false, error: "that .torrent file is too large" };
  const bytes = new Uint8Array(await resp.arrayBuffer());
  if (!bytes.length || bytes.length > MAX_TORRENT) return { ok: false, error: "that .torrent file is empty or too large" };
  return send({ type: "torrent", data: toBase64(bytes), name: await chosenName(item.id) });
}

async function onDownload(item) {
  const s = await settings();
  if (!s.enabled || Date.now() < s.bypassUntil) return;
  // Started by an extension (this one included), or not an http(s) download (blob:,
  // data:, file:): the browser keeps it.
  if (item.byExtensionId) return;
  const url = item.finalUrl || item.url;
  if (!/^https?:\/\//i.test(url)) return;
  if (item.incognito && !s.incognito) return;
  if (item.state && item.state !== "in_progress") return;
  const torrent = looksLikeTorrent(item, url);
  if (!torrent && skipped(s, url, item.filename)) return;
  const size = item.totalBytes > 0 ? item.totalBytes : item.fileSize > 0 ? item.fileSize : null;
  if (!torrent && size !== null && size < s.minSizeMB * MiB) return;

  await chrome.downloads.pause(item.id).catch(() => {});
  // Already finished (a small file outran us) or failed on its own: the browser has
  // it. Firefox pauses by stopping the download: it then reports "interrupted", and
  // with no data yet (or a server that can't resume) the error "USER_CANCELED". That
  // is our pause, not the end.
  const [now] = await chrome.downloads.search({ id: item.id });
  if (!now || now.state === "complete") return;
  if (now.state === "interrupted" && now.error && now.error !== "USER_CANCELED") return;

  let r;
  if (torrent) {
    r = await sendTorrent(item, url).catch((e) => ({ ok: false, error: String(e?.message || e) }));
  } else {
    r = await send({
      type: "download",
      url,
      file_name: await chosenName(item.id),
      referrer: item.referrer || null,
      cookies: await cookiesFor(url, item.cookieStoreId),
      user_agent: navigator.userAgent,
      size,
      mime: item.mime || null,
    });
  }
  if (r.ok) {
    await chrome.downloads.cancel(item.id).catch(() => {});
    await chrome.downloads.erase({ id: item.id }).catch(() => {});
  } else if (!(await chrome.downloads.resume(item.id).then(() => true, () => false))) {
    // Firefox can't resume a download from a server that doesn't take ranges once it
    // has paused it: start it over in the browser (this extension's own downloads
    // aren't caught again).
    const name = now.filename ? now.filename.split(/[\\/]/).pop() : null;
    await chrome.downloads.erase({ id: item.id }).catch(() => {});
    await chrome.downloads.download(name ? { url, filename: name } : { url }).catch(() => {});
  }
  await report(r, torrent ? "a .torrent file" : "a download");
}

chrome.downloads.onCreated.addListener((item) => {
  onDownload(item).catch((e) => console.warn("dm:", e));
});

// Magnet links clicked on a page (content.js).
chrome.runtime.onMessage.addListener((msg, sender, reply) => {
  if (msg?.type !== "magnet" || !/^magnet:\?/i.test(msg.uri || "")) return false;
  (async () => {
    const s = await settings();
    if (!s.enabled || (sender.tab?.incognito && !s.incognito)) return { ok: false, off: true };
    const r = await send({ type: "magnet", uri: msg.uri });
    await report(r, "a magnet link");
    return r;
  })().then(reply, (e) => reply({ ok: false, error: String(e) }));
  return true;
});

// Right-click a link: "Download with dm".
function menus() {
  chrome.contextMenus.removeAll(() => {
    chrome.contextMenus.create({ id: "dm-link", title: "Download with dm", contexts: ["link"] });
  });
}
chrome.runtime.onInstalled.addListener(menus);
chrome.runtime.onStartup.addListener(menus);

chrome.contextMenus.onClicked.addListener(async (info, tab) => {
  const url = info.linkUrl || "";
  let r;
  if (/^magnet:\?/i.test(url)) r = await send({ type: "magnet", uri: url });
  else if (/^https?:\/\//i.test(url))
    r = await send({
      type: "download",
      url,
      referrer: info.pageUrl || tab?.url || null,
      cookies: await cookiesFor(url, tab?.cookieStoreId),
      user_agent: navigator.userAgent,
    });
  else r = { ok: false, error: "dm downloads http(s) and magnet links" };
  await report(r, "a link");
});
