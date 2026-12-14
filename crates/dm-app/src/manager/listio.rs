//! The download list written to a file and read back (on this computer or another),
//! and a history of the downloads removed from the list.
//!
//! An exported list holds what's needed to add each download again: its address and
//! servers, checksum, file name and tags; a torrent's .torrent file (or magnet
//! link), files picked and sharing rule. Nothing secret: no cookies, no logins (an
//! FTP or SFTP download needs its login again, or the site's saved one), and no paths
//! of this computer. An imported list is untrusted: every entry goes through `add` or
//! `add_torrent` like a link typed in, lands in the download folder under a name made
//! safe, and is added paused, so importing starts nothing. A plain text file of links,
//! one per line, is taken too.

use super::*;
use base64::Engine as _;

/// The most removed downloads remembered.
pub(super) const HISTORY_MAX: usize = 1000;
/// The largest list file read (a list with torrents' files in it can be big).
pub(super) const IMPORT_MAX_BYTES: usize = 64 << 20;
/// The most entries taken from one list.
pub(super) const IMPORT_MAX_ENTRIES: usize = 10_000;
/// This format's version (`dm_list` in the file).
const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct ListFile {
    dm_list: u32,
    /// Unix seconds.
    #[serde(default)]
    exported: u64,
    #[serde(default)]
    downloads: Vec<Entry>,
}

#[derive(Default, Serialize, Deserialize)]
struct Entry {
    /// A web download's address (without a login).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    mirrors: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    /// The file's name (a torrent's: its name).
    #[serde(default)]
    name: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    stream: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quality: Option<usize>,
    /// A stream's sound track, by language.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    audio: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    /// It had finished: not added again on import.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    magnet: Option<String>,
    /// The .torrent file, Base64.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    torrent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    only_files: Option<Vec<usize>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seed_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seed_time: Option<u64>,
}

/// What an import did.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct ImportReport {
    pub added: usize,
    /// Already in the list.
    pub skipped: usize,
    /// Finished when the list was exported.
    pub finished: usize,
    /// Why each entry that couldn't be added wasn't.
    pub failed: Vec<String>,
}

/// A removed download, as the history keeps it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Removed {
    pub id: u64,
    /// "http" or "torrent".
    pub kind: String,
    pub name: String,
    /// The address to add it again: a web download's (without a login) or a magnet link.
    pub link: String,
    pub size: Option<u64>,
    /// It had finished.
    pub finished: bool,
    /// Where it was (or is) saved.
    pub out: String,
    /// Unix seconds.
    pub added: u64,
    pub completed: Option<u64>,
    pub removed: u64,
}

/// A torrent's magnet link: its own, else one made from its hash, name and trackers.
fn magnet_of(t: &Tor) -> String {
    if let Some(m) = t.magnet.as_deref().filter(|m| !m.is_empty()) {
        return m.to_string();
    }
    let mut m = format!("magnet:?xt=urn:btih:{}&dn={}", t.info_hash, url_enc(&t.name));
    for tr in &t.trackers {
        m.push_str("&tr=");
        m.push_str(&url_enc(tr));
    }
    m
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
}

/// Where the history is kept: beside the queue's file.
fn history_path(store: Option<&Path>) -> Option<PathBuf> {
    Some(store?.parent()?.join("history.json"))
}

pub(super) fn load_history(store: Option<&Path>) -> Vec<Removed> {
    let Some(p) = history_path(store) else { return Vec::new() };
    let mut h: Vec<Removed> = std::fs::read(p).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    if h.len() > HISTORY_MAX {
        h.drain(..h.len() - HISTORY_MAX);
    }
    h
}

impl Manager {
    /// The history entry for `j`, removed now.
    fn removed(&self, g: &Inner, j: &Job) -> Removed {
        let id = g.history.last().map_or(1, |r| r.id + 1);
        match &j.t {
            Some(t) => Removed {
                id,
                kind: "torrent".into(),
                name: t.name.clone(),
                link: magnet_of(t),
                size: j.total,
                finished: j.state == State::Done,
                out: t.folder.join(&t.name).display().to_string(),
                added: j.added,
                completed: j.completed,
                removed: now_secs(),
            },
            None => Removed {
                id,
                kind: "http".into(),
                name: file_name(&j.out),
                link: j.url.clone(),
                size: j.total,
                finished: j.state == State::Done,
                out: j.out.display().to_string(),
                added: j.added,
                completed: j.completed,
                removed: now_secs(),
            },
        }
    }

    /// Note `jobs` in the history (they're leaving the list).
    pub(super) fn remember_removed(&self, g: &mut Inner, jobs: &[&Job]) {
        if jobs.is_empty() {
            return;
        }
        for j in jobs {
            let r = self.removed(g, j);
            g.history.push(r);
        }
        if g.history.len() > HISTORY_MAX {
            let extra = g.history.len() - HISTORY_MAX;
            g.history.drain(..extra);
        }
        self.save_history(g);
    }

    fn save_history(&self, g: &Inner) {
        let Some(p) = history_path(self.store.as_deref()) else { return };
        if let Ok(b) = serde_json::to_vec(&g.history) {
            let tmp = p.with_extension("json.tmp");
            if std::fs::write(&tmp, b).is_ok() {
                let _ = std::fs::rename(&tmp, &p);
            }
        }
    }

    /// The removed downloads, the latest first.
    pub fn history(&self) -> Vec<Removed> {
        self.lock().history.iter().rev().cloned().collect()
    }

    /// Forget one removed download (by its history id), or all of them (None).
    pub fn forget_removed(&self, id: Option<u64>) {
        let mut g = self.lock();
        match id {
            Some(id) => g.history.retain(|r| r.id != id),
            None => g.history.clear(),
        }
        self.save_history(&g);
    }

    /// The download list as an exported file's text (see the module's description).
    pub fn export_text(&self) -> String {
        let g = self.lock();
        let downloads = g
            .jobs
            .iter()
            .map(|j| {
                let done = j.state == State::Done;
                match &j.t {
                    Some(t) => Entry {
                        name: t.name.clone(),
                        tags: j.tags.clone(),
                        done,
                        magnet: Some(magnet_of(t)),
                        torrent: t.meta.as_ref().map(|m| base64::engine::general_purpose::STANDARD.encode(m.as_slice())),
                        // Indexes only mean something with the .torrent file.
                        only_files: t.meta.as_ref().and(t.only_files.clone()),
                        seed_ratio: Some(t.seed_ratio),
                        seed_time: t.seed_time,
                        ..Default::default()
                    },
                    None => Entry {
                        url: Some(j.url.clone()),
                        mirrors: j.mirrors.clone(),
                        sha256: j.sha256.clone(),
                        name: file_name(&j.out),
                        stream: j.stream.is_some(),
                        quality: j.stream.as_ref().and_then(|s| s.quality),
                        audio: j.stream.as_ref().and_then(|s| s.audio.clone()),
                        tags: j.tags.clone(),
                        done,
                        ..Default::default()
                    },
                }
            })
            .collect();
        let f = ListFile { dm_list: VERSION, exported: now_secs(), downloads };
        serde_json::to_string_pretty(&f).unwrap_or_default()
    }

    /// Write the download list into the download folder (`dm-list-<date>.json`, a new
    /// name if there's one already); returns the file's path.
    pub fn export_list(&self) -> Result<String, String> {
        let text = self.export_text();
        let folder = self.lock().folder.clone().unwrap_or_else(|| self.folder.clone());
        std::fs::create_dir_all(&folder).map_err(|e| format!("Can't use folder {}: {e}", folder.display()))?;
        let name = format!("dm-list-{}.json", self.now().format("%Y-%m-%d"));
        let path = dm_core::naming::free_path_avoiding(&folder.join(name), |_| false);
        std::fs::write(&path, text).map_err(|e| format!("Can't write {}: {e}", path.display()))?;
        Ok(path.display().to_string())
    }

    /// Add the downloads in a list file's text (dm's, or links one per line), paused.
    pub fn import_list(&self, text: &str) -> Result<ImportReport, String> {
        if text.len() > IMPORT_MAX_BYTES {
            return Err(format!("The file is too big for a download list (at most {} MB)", IMPORT_MAX_BYTES >> 20));
        }
        let text = text.trim_start_matches('\u{feff}').trim();
        let entries: Vec<Entry> = if text.starts_with('{') {
            let f: ListFile = serde_json::from_str(text).map_err(|e| format!("Not a dm download list: {e}"))?;
            if f.dm_list == 0 || f.dm_list > VERSION {
                return Err(format!("This list is from a newer dm (version {}); update dm to read it", f.dm_list));
            }
            f.downloads
        } else {
            let mut v = Vec::new();
            for (n, line) in text.lines().enumerate() {
                let l = line.trim();
                if l.is_empty() || l.starts_with('#') {
                    continue;
                }
                if l.len() >= 7 && l[..7].eq_ignore_ascii_case("magnet:") {
                    v.push(Entry { magnet: Some(l.to_string()), ..Default::default() });
                } else if dm_core::naming::download_file_name(l).is_some() {
                    v.push(Entry { url: Some(l.to_string()), ..Default::default() });
                } else if v.is_empty() && n == 0 {
                    return Err("Not a download list: a list is dm's file, or links one per line".into());
                } else {
                    v.push(Entry { name: format!("line {}: not a link", n + 1), ..Default::default() });
                }
            }
            v
        };
        if entries.len() > IMPORT_MAX_ENTRIES {
            return Err(format!("The list has {} downloads; dm takes at most {IMPORT_MAX_ENTRIES} at once", entries.len()));
        }
        let mut r = ImportReport::default();
        let seed = self.lock().seed_default;
        for e in entries {
            if e.done {
                r.finished += 1;
                continue;
            }
            let label = if e.name.is_empty() { e.url.clone().or(e.magnet.clone()).unwrap_or_default() } else { e.name.clone() };
            let added = if let Some(url) = &e.url {
                if self.lock().jobs.iter().any(|j| j.t.is_none() && j.url == *url) {
                    r.skipped += 1;
                    continue;
                }
                self.add(NewDownload {
                    url: url.clone(),
                    mirrors: e.mirrors.clone(),
                    sha256: e.sha256.clone(),
                    paused: true,
                    file_name: Some(e.name.clone()).filter(|n| !n.is_empty()),
                    stream: e.stream,
                    quality: e.quality,
                    audio: e.audio.clone(),
                    ..Default::default()
                })
            } else if e.torrent.is_some() || e.magnet.is_some() {
                let bytes = match &e.torrent {
                    Some(b) => match base64::engine::general_purpose::STANDARD.decode(b.trim()) {
                        Ok(b) => Some(b),
                        Err(_) => {
                            r.failed.push(format!("{label}: its .torrent file is damaged"));
                            continue;
                        }
                    },
                    None => None,
                };
                let only_files = if bytes.is_some() { e.only_files.clone() } else { None };
                let source = torrents::Source { bytes, magnet: e.magnet.clone().filter(|_| e.torrent.is_none()), path: None };
                match self.add_torrent(NewTorrent {
                    source,
                    folder: None,
                    only_files,
                    seed_ratio: e.seed_ratio.filter(|r| r.is_finite() && *r >= 0.0).unwrap_or(seed.ratio),
                    seed_time: e.seed_time.or(seed.time),
                    paused: true,
                }) {
                    Err(m) if m.contains("already in the list") => {
                        r.skipped += 1;
                        continue;
                    }
                    other => other,
                }
            } else {
                Err(if e.name.is_empty() { "no address".into() } else { String::new() })
            };
            match added {
                Ok(id) => {
                    r.added += 1;
                    let tags: Vec<String> = e.tags.into_iter().take(20).collect();
                    if !tags.is_empty() {
                        let _ = self.set_tags(&[id], tags, Vec::new());
                    }
                }
                Err(m) if m.is_empty() => r.failed.push(label),
                Err(m) => r.failed.push(format!("{label}: {m}")),
            }
        }
        Ok(r)
    }
}
