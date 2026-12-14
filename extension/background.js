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

// The extension's own text, in the browser's language (_locales/<code>/messages.json).
const msg = (name, ...subs) => chrome.i18n.getMessage(name, subs.map(String));

/** Send one message to dm. Never throws: failures come back as { ok: false, error }. */
async function send(message) {
  try {
    const r = await chrome.runtime.sendNativeMessage(HOST, message);
    return r || { ok: false, error: msg("errNoAnswer") };
  } catch (e) {
    const text = String(e?.message || e);
    const missing = /not found|no such native application|access to the specified native/i.test(text);
    return { ok: false, missing, error: missing ? msg("errHelperMissing") : text };
  }
}

/** `what`: the kind of thing dm was handed ("torrent", "download", "magnet", "link",
 * "video", "stream"), for the popup to say. */
async function report(r, what) {
  if (r?.ok) {
    await chrome.storage.local.set({ lastError: null });
    await chrome.action.setBadgeText({ text: "" });
  } else {
    await chrome.storage.local.set({ lastError: { what, error: r?.error || msg("errUnknown"), at: Date.now() } });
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
  if (!resp.ok) return { ok: false, error: msg("errTorrentHttp", resp.status) };
  const len = Number(resp.headers.get("content-length") || 0);
  if (len > MAX_TORRENT) return { ok: false, error: msg("errTorrentTooLarge") };
  const bytes = new Uint8Array(await resp.arrayBuffer());
  if (!bytes.length || bytes.length > MAX_TORRENT) return { ok: false, error: msg("errTorrentEmpty") };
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
    }).catch((e) => ({ ok: false, error: String(e?.message || e) }));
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
  await report(r, torrent ? "torrent" : "download");
}

chrome.downloads.onCreated.addListener((item) => {
  onDownload(item).catch((e) => console.warn("dm:", e));
});

// Magnet links clicked on a page (content.js).
chrome.runtime.onMessage.addListener((m, sender, reply) => {
  if (m?.type !== "magnet" || !/^magnet:\?/i.test(m.uri || "")) return false;
  (async () => {
    const s = await settings();
    if (!s.enabled || (sender.tab?.incognito && !s.incognito)) return { ok: false, off: true };
    const r = await send({ type: "magnet", uri: m.uri });
    await report(r, "magnet");
    return r;
  })().then(reply, (e) => reply({ ok: false, error: String(e) }));
  return true;
});

// Right-click a link: "Download with dm".
function menus() {
  chrome.contextMenus.removeAll(() => {
    chrome.contextMenus.create({ id: "dm-link", title: msg("menuDownloadWithDm"), contexts: ["link"] });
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
  else r = { ok: false, error: msg("errOnlyHttp") };
  await report(r, "link");
});

// ---------------------------------------------------------------------------------------
// Video and sound on pages
//
// The extension watches the responses pages get (their addresses and content types,
// never their contents) to spot video streams (HLS playlists and DASH manifests) and
// the files <video> and <audio>
// elements play, and lists them per tab in its popup. Nothing goes to dm until the
// user picks one there. A playlist found is fetched once more, as the page did, to tell
// its qualities and length, and whether dm can download it (not live, not DRM).

const MAX_FOUND = 30;
const MAX_PLAYLIST = 4 * MiB;
const HLS_MIME = "application/vnd.apple.mpegurl";
const DASH_MIME = "application/dash+xml";

function header(d, name) {
  return (d.responseHeaders || []).find((h) => h.name.toLowerCase() === name)?.value || "";
}

/** "hls", "dash", "media" or null. Media only from <video>/<audio> elements: a player's own
 *  requests for video (segments, DASH pieces) are parts, not files. */
function kindOf(d, mime) {
  let path = "";
  try { path = new URL(d.url).pathname.toLowerCase(); } catch { return null; }
  if (/mpegurl/i.test(mime) || /\.m3u8?$/.test(path)) return "hls";
  if (/dash\+xml/i.test(mime) || /\.mpd$/.test(path)) return "dash";
  if (d.type === "media" && /^(video|audio)\//i.test(mime) && !/mp2t|iso\.segment/i.test(mime) && !/\.(ts|m4s)$/.test(path)) return "media";
  return null;
}

/** The whole file's size: from Content-Range on a partial answer, else Content-Length. */
function sizeOf(d) {
  const total = header(d, "content-range").match(/\/(\d+)\s*$/)?.[1];
  const n = Number(total || header(d, "content-length") || 0);
  return n > 0 ? n : null;
}

/** What a playlist says: a master's qualities (and the playlists they're in), or a
 *  quality's length; live and DRM marked. */
function describe(text, base) {
  const out = { parts: [] };
  if (!/^﻿?#EXTM3U/.test(text)) return { notPlaylist: true };
  let next = false;
  const abs = (u) => { try { return new URL(u.trim(), base).href; } catch { return null; } };
  let duration = 0, segments = 0, ended = false, height = 0, qualities = 0;
  for (const raw of text.split(/\r?\n/)) {
    const line = raw.trim();
    if (!line) continue;
    if (line.startsWith("#EXT-X-STREAM-INF:")) {
      next = true;
      qualities++;
      const h = Number(line.match(/RESOLUTION=\d+x(\d+)/i)?.[1] || 0);
      if (h > height) height = h;
    } else if (line.startsWith("#EXT-X-MEDIA:") || line.startsWith("#EXT-X-I-FRAME-STREAM-INF:")) {
      const u = line.match(/URI="([^"]+)"/)?.[1];
      if (u && abs(u)) out.parts.push(abs(u));
    } else if (/^#EXT-X-(SESSION-)?KEY:/.test(line)) {
      const method = line.match(/METHOD=([A-Z0-9-]+)/)?.[1] || "NONE";
      const format = line.match(/KEYFORMAT="([^"]+)"/)?.[1] || "identity";
      if (method !== "NONE" && (method !== "AES-128" || format !== "identity")) out.drm = true;
    } else if (line.startsWith("#EXTINF:")) {
      duration += parseFloat(line.slice(8)) || 0;
    } else if (line === "#EXT-X-ENDLIST" || line === "#EXT-X-PLAYLIST-TYPE:VOD") {
      ended = true;
    } else if (!line.startsWith("#")) {
      if (next) { if (abs(line)) out.parts.push(abs(line)); next = false; }
      else segments++;
    }
  }
  if (qualities) return { ...out, master: true, qualities, height: height || null };
  return { ...out, duration, segments, live: !ended };
}

/** `PnDTnHnMn.nS` in seconds. */
function isoSeconds(v) {
  const m = /^P(?:(\d+(?:\.\d+)?)D)?(?:T(?:(\d+(?:\.\d+)?)H)?(?:(\d+(?:\.\d+)?)M)?(?:(\d+(?:\.\d+)?)S)?)?$/.exec((v || "").trim());
  if (!m) return 0;
  const [d, h, mi, s] = m.slice(1).map((x) => Number(x || 0));
  return d * 86400 + h * 3600 + mi * 60 + s;
}

/** What a DASH manifest says: its video qualities, the tallest, its length; live and DRM
 *  marked, and several periods (parts stitched together, such as ads: dm joins them
 *  with ffmpeg, and says so if it isn't installed).
 *  Read with patterns: a service worker has no XML parser. */
function describeDash(text) {
  const mpd = text.match(/<(?:\w+:)?MPD\b[^>]*>/)?.[0];
  if (!mpd) return { notPlaylist: true };
  const reps = text.match(/<(?:\w+:)?Representation\b[^>]*>/g) || [];
  const heights = [...text.matchAll(/<(?:\w+:)?(?:Representation|AdaptationSet)\b[^>]*\sheight="(\d+)"/g)].map((m) => Number(m[1]));
  const video = reps.filter((r) => /\sheight="|mimeType="video\//.test(r)).length;
  return {
    parts: [],
    qualities: video || null,
    height: heights.length ? Math.max(...heights) : null,
    duration: isoSeconds(mpd.match(/\smediaPresentationDuration="([^"]+)"/)?.[1]),
    live: /\stype="dynamic"/.test(mpd),
    drm: /<(?:\w+:)?ContentProtection\b/.test(text),
    stitched: (text.match(/<(?:\w+:)?Period\b/g) || []).length > 1,
  };
}

async function inspectPlaylist(url, kind) {
  try {
    const r = await fetch(url, { credentials: "include" });
    if (!r.ok) return {};
    const text = await r.text();
    if (text.length > MAX_PLAYLIST) return {};
    return kind === "dash" ? describeDash(text) : describe(text, r.url || url);
  } catch {
    return {};
  }
}

const key = (tabId) => `found:${tabId}`;

async function foundIn(tabId) {
  return (await chrome.storage.session.get(key(tabId)))[key(tabId)] || [];
}

async function setFound(tabId, list) {
  await chrome.storage.session.set({ [key(tabId)]: list });
  const shown = list.filter((f) => !f.notPlaylist).length;
  await chrome.action.setBadgeBackgroundColor({ tabId, color: "#2563eb" }).catch(() => {});
  await chrome.action.setBadgeText({ tabId, text: shown ? String(shown) : "" }).catch(() => {});
}

// Changes to a tab's list, one at a time (responses come in bursts).
let queue = Promise.resolve();
const serial = (fn) => (queue = queue.then(fn, fn));

async function record(tabId, item) {
  const s = await settings();
  if (!s.enabled) return;
  const tab = await chrome.tabs.get(tabId).catch(() => null);
  if (!tab || (tab.incognito && !s.incognito)) return;
  let list = await foundIn(tabId);
  if (list.some((f) => f.url === item.url || (f.parts || []).includes(item.url))) return;
  if (item.kind !== "media") Object.assign(item, await inspectPlaylist(item.url, item.kind));
  if (item.notPlaylist) return;
  // A master playlist stands for the playlists of its qualities and sound tracks.
  if (item.master) list = list.filter((f) => !item.parts.includes(f.url));
  list.push({ ...item, title: tab.title || "", page: tab.url || "", at: Date.now() });
  await setFound(tabId, list.slice(-MAX_FOUND));
}

chrome.webRequest.onHeadersReceived.addListener(
  (d) => {
    if (d.tabId < 0 || d.statusCode >= 300) return;
    const mime = header(d, "content-type");
    const kind = kindOf(d, mime);
    if (!kind) return;
    serial(() => record(d.tabId, { url: d.url, kind, mime, size: sizeOf(d) })).catch((e) => console.warn("dm:", e));
  },
  { urls: ["http://*/*", "https://*/*"], types: ["xmlhttprequest", "media", "other"] },
  ["responseHeaders"],
);

// A new page in the tab starts a new list.
chrome.tabs.onUpdated.addListener((tabId, info) => {
  if (info.status === "loading" && info.url) serial(() => setFound(tabId, []));
});
chrome.tabs.onRemoved.addListener((tabId) => {
  serial(() => chrome.storage.session.remove(key(tabId)));
});

/** A file name from the page's title. */
function nameFrom(title, url, kind) {
  const clean = (title || "").replace(/[\\/:*?"<>|\u0000-\u001f]+/g, " ").replace(/\s+/g, " ").trim().slice(0, 100);
  if (!clean) return null;
  if (kind !== "media") return `${clean}.mp4`;
  const ext = (() => { try { return new URL(url).pathname.match(/\.([a-z0-9]{2,5})$/i)?.[1]; } catch { return null; } })();
  return ext ? `${clean}.${ext}` : null;
}

// The popup's Download button.
chrome.runtime.onMessage.addListener((m, sender, reply) => {
  if (m?.type !== "found") return false;
  (async () => {
    const f = (await foundIn(m.tabId)).find((x) => x.url === m.url);
    if (!f) return { ok: false, error: msg("errGone") };
    const tab = await chrome.tabs.get(m.tabId).catch(() => null);
    let origin = null;
    try { origin = new URL(f.page).origin; } catch {}
    const r = await send({
      type: "download",
      url: f.url,
      file_name: nameFrom(f.title, f.url, f.kind),
      referrer: f.page || null,
      origin,
      cookies: await cookiesFor(f.url, tab?.cookieStoreId),
      user_agent: navigator.userAgent,
      size: f.kind === "media" ? f.size : null,
      mime: { hls: HLS_MIME, dash: DASH_MIME }[f.kind] || f.mime || null,
    });
    await report(r, f.kind === "media" ? "video" : "stream");
    return r;
  })().then(reply, (e) => reply({ ok: false, error: String(e) }));
  return true;
});
