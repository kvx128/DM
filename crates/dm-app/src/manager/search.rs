//! Torrent search. dm comes with no sites of its own: the user adds search sources, each
//! an address that answers a search with an RSS feed (a site's own RSS search, or a
//! Torznab address from Jackett or Prowlarr). A search asks all of them at once over the
//! torrents' network (never a mobile one) and lists what they found, most seeders first.
//! A source on this computer (Jackett, Prowlarr) is asked directly (see `dm_core::fetch`),
//! still only while torrents have a network; it then reaches the sites itself.

use super::*;
use crate::rss;
use futures_util::future::join_all;

/// The longest one source may take to answer.
const SEARCH_TIME: Duration = Duration::from_secs(30);
/// Answers larger than this are refused.
const MAX_ANSWER: usize = 10 << 20;
/// Results kept from one search, most seeders first.
pub const MAX_RESULTS: usize = 500;
/// .torrent files larger than this are refused.
const MAX_TORRENT: usize = 16 << 20;

pub(super) struct Source {
    name: String,
    /// With `{query}` where the words go, and `{key}` where the key goes, if it has one.
    url: String,
    key: Option<String>,
    enabled: bool,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct SavedSource {
    name: String,
    url: String,
    #[serde(default = "yes")]
    enabled: bool,
    /// Sealed (see `secret`); not saved where it can't be.
    #[serde(default)]
    key: Option<String>,
}

fn yes() -> bool {
    true
}

pub(super) fn load(saved: Vec<SavedSource>) -> Vec<Source> {
    saved
        .into_iter()
        .map(|s| Source {
            key: s.key.as_deref().and_then(crate::secret::unseal).and_then(|b| String::from_utf8(b).ok()),
            name: s.name,
            url: s.url,
            enabled: s.enabled,
        })
        .collect()
}

pub(super) fn saved(sources: &[Source]) -> Vec<SavedSource> {
    sources
        .iter()
        .map(|s| SavedSource {
            name: s.name.clone(),
            url: s.url.clone(),
            enabled: s.enabled,
            key: s.key.as_deref().and_then(|k| crate::secret::seal(k.as_bytes())),
        })
        .collect()
}

#[derive(Clone, Debug, Serialize)]
pub struct SearchSourceView {
    pub name: String,
    pub url: String,
    pub enabled: bool,
    /// The address has `{key}`...
    pub needs_key: bool,
    /// ...and dm has the key (it isn't kept across restarts where it can't be sealed).
    pub has_key: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct SearchHit {
    pub title: String,
    /// A .torrent file's address or a magnet link.
    pub torrent: String,
    pub page: Option<String>,
    pub size: Option<u64>,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
    pub date: Option<String>,
    pub source: String,
}

/// How one source answered.
#[derive(Clone, Debug, Serialize)]
pub struct Asked {
    pub name: String,
    pub found: usize,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SearchResults {
    pub network: String,
    pub results: Vec<SearchHit>,
    pub sources: Vec<Asked>,
}

/// A torrent a result points to: its file, or the magnet link its address led to.
#[derive(Clone, Debug, Serialize)]
pub struct Fetched {
    pub bytes: Option<Vec<u8>>,
    pub magnet: Option<String>,
}

/// Put `text` into an address, encoded (spaces as %20, which paths and queries both take).
fn encode(text: &str) -> String {
    url::form_urlencoded::byte_serialize(text.as_bytes()).collect::<String>().replace('+', "%20")
}

/// `e` without `key`, as typed or as put in an address.
fn hide(e: String, key: Option<&str>) -> String {
    match key.filter(|k| !k.is_empty()) {
        Some(k) => e.replace(&encode(k), "…").replace(k, "…"),
        None => e,
    }
}

impl Manager {
    pub fn search_sources(&self) -> Vec<SearchSourceView> {
        self.lock()
            .sources
            .iter()
            .map(|s| SearchSourceView {
                name: s.name.clone(),
                url: s.url.clone(),
                enabled: s.enabled,
                needs_key: s.url.contains("{key}"),
                has_key: s.key.is_some(),
            })
            .collect()
    }

    /// Add a source, or change the one named `old` (its key is kept if `key` is None).
    pub fn set_search_source(&self, old: Option<&str>, name: &str, url: &str, key: Option<String>) -> Result<(), String> {
        let name = name.trim();
        let url = url.trim();
        if name.is_empty() {
            return Err("Give the source a name".into());
        }
        if !url.contains("{query}") {
            return Err("Put {query} in the address where the search words go".into());
        }
        let u = url::Url::parse(&url.replace("{query}", "q").replace("{key}", "k"))
            .map_err(|_| "Give the source's full address (https://…)".to_string())?;
        if !matches!(u.scheme(), "http" | "https") {
            return Err("The address must start with http:// or https://".into());
        }
        let key = key.map(|k| k.trim().to_string()).filter(|k| !k.is_empty());
        let mut g = self.lock();
        if g.sources.iter().any(|s| s.name == name && Some(s.name.as_str()) != old) {
            return Err(format!("There is already a source called {name}"));
        }
        let i = old.and_then(|o| g.sources.iter().position(|s| s.name == o));
        let key = key.or_else(|| i.and_then(|i| g.sources[i].key.clone()));
        if url.contains("{key}") && key.is_none() {
            return Err("The address has {key}: give the key".into());
        }
        let s = Source { name: name.to_string(), url: url.to_string(), key, enabled: true };
        match i {
            Some(i) => g.sources[i] = Source { enabled: g.sources[i].enabled, ..s },
            None => g.sources.push(s),
        }
        self.save(&mut g);
        Ok(())
    }

    pub fn remove_search_source(&self, name: &str) {
        let mut g = self.lock();
        g.sources.retain(|s| s.name != name);
        self.save(&mut g);
    }

    pub fn enable_search_source(&self, name: &str, on: bool) {
        let mut g = self.lock();
        if let Some(s) = g.sources.iter_mut().find(|s| s.name == name) {
            s.enabled = on;
            self.save(&mut g);
        }
    }

    /// Ask every turned-on source for `query`, at once.
    pub async fn search(&self, query: &str) -> Result<SearchResults, String> {
        let query = query.trim();
        if query.is_empty() {
            return Err("Type what to search for".into());
        }
        let asks: Vec<(String, String, Option<String>)> = {
            let g = self.lock();
            g.sources
                .iter()
                .filter(|s| s.enabled)
                .map(|s| {
                    let key = s.key.clone().unwrap_or_default();
                    let url = s.url.replace("{query}", &encode(query)).replace("{key}", &encode(&key));
                    (s.name.clone(), url, s.key.clone())
                })
                .collect()
        };
        if asks.is_empty() {
            return Err("Add a search source first (and turn it on)".into());
        }
        let (network, link) = self.torrents_link()?;
        let answers = join_all(asks.iter().map(|(_, url, _)| async {
            match tokio::time::timeout(SEARCH_TIME, dm_core::fetch(url, &link, MAX_ANSWER)).await {
                Ok(r) => r.map_err(|e| e.to_string()).and_then(|b| rss::parse(&b)),
                Err(_) => Err(format!("no answer within {} s", SEARCH_TIME.as_secs())),
            }
        }))
        .await;
        let mut results = Vec::new();
        let mut sources = Vec::new();
        for ((name, url, key), answer) in asks.into_iter().zip(answers) {
            match answer {
                Ok(feed) => {
                    let base = url::Url::parse(&url).ok();
                    let before = results.len();
                    for i in feed.items {
                        let Some(t) = i.torrent else { continue };
                        // Addresses may be relative to the source's.
                        let torrent = match &base {
                            Some(b) if !t.starts_with("magnet:") => b.join(&t).map(String::from).unwrap_or(t),
                            _ => t,
                        };
                        if results.iter().any(|f: &SearchHit| f.torrent == torrent) {
                            continue;
                        }
                        results.push(SearchHit {
                            title: i.title,
                            torrent,
                            page: i.page,
                            size: i.size,
                            seeders: i.seeders,
                            leechers: i.leechers,
                            date: i.date,
                            source: name.clone(),
                        });
                    }
                    sources.push(Asked { name, found: results.len() - before, error: None });
                }
                Err(e) => {
                    // The address may be in the message: never with its key.
                    let e = hide(e, key.as_deref());
                    sources.push(Asked { name, found: 0, error: Some(e) });
                }
            }
        }
        // Most seeders first; those that don't say, last.
        results.sort_by_key(|f| std::cmp::Reverse(f.seeders.map(|s| s as i64).unwrap_or(-1)));
        results.truncate(MAX_RESULTS);
        Ok(SearchResults { network, results, sources })
    }

    /// Get a result's .torrent file (over the torrents' network), or the magnet link its
    /// address leads to, for the torrent dialog.
    pub async fn fetch_result(&self, url: &str) -> Result<Fetched, String> {
        if url.starts_with("magnet:") {
            return Ok(Fetched { bytes: None, magnet: Some(url.to_string()) });
        }
        let (_, link) = self.torrents_link()?;
        match tokio::time::timeout(SEARCH_TIME, dm_core::fetch_torrent(url, &link, MAX_TORRENT)).await {
            Ok(Ok(dm_core::TorrentFile::Bytes(b))) => Ok(Fetched { bytes: Some(b), magnet: None }),
            Ok(Ok(dm_core::TorrentFile::Magnet(m))) => Ok(Fetched { bytes: None, magnet: Some(m) }),
            Ok(Err(e)) => {
                // Jackett's links carry its key: the message has no source's key.
                let keys: Vec<String> = self.lock().sources.iter().filter_map(|s| s.key.clone()).collect();
                Err(keys.iter().fold(format!("Couldn't get the torrent: {e}"), |e, k| hide(e, Some(k))))
            }
            Err(_) => Err(format!("Couldn't get the torrent: no answer within {} s", SEARCH_TIME.as_secs())),
        }
    }
}
