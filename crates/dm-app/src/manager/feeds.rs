//! RSS and Atom feeds of torrents. Each feed is fetched now and then over the torrents'
//! network (never a mobile one); the entries a rule matches are added as torrents, each
//! at most once: what was dealt with is kept across restarts, so a torrent the user
//! removes doesn't come back.

use super::*;
use crate::rss::{self, Item, Rule};
use crate::torrents::Source;

/// How often feeds are checked unless the user says otherwise, and the least, minutes.
pub const FEED_EVERY: u32 = 30;
pub const MIN_FEED_EVERY: u32 = 5;
/// How often the manager looks for a feed that is due.
pub(super) const FEED_TICK: Duration = Duration::from_secs(5);
/// Feeds and .torrent files larger than this are refused.
const MAX_FEED: usize = 10 << 20;
/// The longest a feed or .torrent fetch may take (checks hold one lock).
const FETCH_TIME: Duration = Duration::from_secs(60);
/// An entry whose torrent can't be added is tried at this many checks, then left.
pub const FEED_TRIES: u32 = 3;

const NO_NETWORK: &str =
    "Waiting for a network that isn't metered or a phone or mobile connection, and has data left (feeds and searches use the torrents' network)";

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct SavedFeed {
    pub(super) url: String,
    #[serde(default)]
    pub(super) title: Option<String>,
    /// Entries dealt with (added, already in the list, or given up on), by id. Only ids
    /// the feed no longer lists are forgotten.
    #[serde(default)]
    pub(super) handled: BTreeSet<String>,
    /// Entries whose torrent couldn't be added: the tries so far and the last reason.
    #[serde(default)]
    pub(super) failed: BTreeMap<String, (u32, String)>,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct SavedFeeds {
    #[serde(default)]
    feeds: Vec<SavedFeed>,
    #[serde(default)]
    rules: Vec<Rule>,
    #[serde(default)]
    every: Option<u32>,
}

pub(super) struct Feed {
    pub(super) s: SavedFeed,
    /// The entries at the last fetch (not kept across restarts: feeds are fetched at start).
    items: Vec<Item>,
    /// When it was last fetched (or failed to be), if it was.
    checked: Option<Instant>,
    checked_unix: Option<u64>,
    error: Option<String>,
}

pub(super) struct Feeds {
    pub(super) list: Vec<Feed>,
    rules: Vec<Rule>,
    /// Minutes between checks.
    every: u32,
    /// The feed being fetched now.
    checking: Option<String>,
    /// The rules changed: apply them to the entries already fetched.
    apply: bool,
}

impl Feeds {
    pub(super) fn load(s: SavedFeeds) -> Feeds {
        Feeds {
            list: s
                .feeds
                .into_iter()
                .map(|s| Feed { s, items: Vec::new(), checked: None, checked_unix: None, error: None })
                .collect(),
            rules: s.rules,
            every: s.every.unwrap_or(FEED_EVERY).max(MIN_FEED_EVERY),
            checking: None,
            apply: false,
        }
    }

    pub(super) fn saved(&self) -> SavedFeeds {
        SavedFeeds {
            feeds: self.list.iter().map(|f| f.s.clone()).collect(),
            rules: self.rules.clone(),
            every: Some(self.every),
        }
    }

    fn get(&mut self, url: &str) -> Option<&mut Feed> {
        self.list.iter_mut().find(|f| f.s.url == url)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct FeedsView {
    pub feeds: Vec<FeedView>,
    pub rules: Vec<Rule>,
    /// Minutes between checks.
    pub every: u32,
    pub checking: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct FeedView {
    pub url: String,
    pub title: Option<String>,
    /// Seconds since 1970 of the last check.
    pub checked: Option<u64>,
    pub error: Option<String>,
    pub items: Vec<ItemView>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ItemView {
    pub id: String,
    pub title: String,
    pub torrent: Option<String>,
    pub page: Option<String>,
    pub date: Option<String>,
    /// "new", "added" (or already in the list), "retrying" or "failed".
    pub state: &'static str,
    pub error: Option<String>,
}

/// An entry a rule (or the user) picked.
#[derive(Clone, Debug, Serialize)]
pub struct Matched {
    pub feed: String,
    pub title: String,
    pub added: bool,
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl Manager {
    /// Follow a feed. Its entries are matched against the rules at the next check
    /// (within seconds), the ones it already lists included.
    pub fn add_feed(&self, url: &str) -> Result<(), String> {
        let url = url.trim();
        let u = url::Url::parse(url).map_err(|_| "Give the feed's full address (https://…)".to_string())?;
        if !matches!(u.scheme(), "http" | "https") {
            return Err("The feed's address must start with http:// or https://".into());
        }
        let mut g = self.lock();
        if g.feeds.list.iter().any(|f| f.s.url == url) {
            return Err("This feed is already in the list".into());
        }
        g.feeds.list.push(Feed {
            s: SavedFeed { url: url.to_string(), ..Default::default() },
            items: Vec::new(),
            checked: None,
            checked_unix: None,
            error: None,
        });
        self.save(&mut g);
        Ok(())
    }

    pub fn remove_feed(&self, url: &str) {
        let mut g = self.lock();
        let before = g.feeds.list.len();
        g.feeds.list.retain(|f| f.s.url != url);
        if g.feeds.list.len() != before {
            self.save(&mut g);
        }
    }

    /// Check every feed now (within seconds).
    pub fn refresh_feeds(&self) {
        for f in &mut self.lock().feeds.list {
            f.checked = None;
        }
    }

    pub fn set_feed_rules(&self, rules: Vec<Rule>) -> Result<(), String> {
        for r in &rules {
            r.check().map_err(|e| if r.name.trim().is_empty() { e } else { format!("{}: {e}", r.name.trim()) })?;
        }
        let rules = rules
            .into_iter()
            .map(|r| Rule {
                name: r.name.trim().to_string(),
                folder: r.folder.map(|f| f.trim().to_string()).filter(|f| !f.is_empty()),
                ..r
            })
            .collect();
        let mut g = self.lock();
        g.feeds.rules = rules;
        g.feeds.apply = true;
        self.save(&mut g);
        Ok(())
    }

    pub fn set_feed_interval(&self, minutes: u32) -> Result<(), String> {
        if minutes < MIN_FEED_EVERY {
            return Err(format!("Feeds can't be checked more often than every {MIN_FEED_EVERY} minutes"));
        }
        let mut g = self.lock();
        g.feeds.every = minutes;
        self.save(&mut g);
        Ok(())
    }

    pub fn feeds(&self) -> FeedsView {
        let g = self.lock();
        let f = &g.feeds;
        FeedsView {
            feeds: f
                .list
                .iter()
                .map(|feed| FeedView {
                    url: feed.s.url.clone(),
                    title: feed.s.title.clone(),
                    checked: feed.checked_unix,
                    error: feed.error.clone(),
                    items: feed
                        .items
                        .iter()
                        .map(|i| {
                            let failed = feed.s.failed.get(&i.id);
                            let state = match (feed.s.handled.contains(&i.id), failed) {
                                (true, Some(_)) => "failed",
                                (true, None) => "added",
                                (false, Some(_)) => "retrying",
                                (false, None) => "new",
                            };
                            ItemView {
                                id: i.id.clone(),
                                title: i.title.clone(),
                                torrent: i.torrent.clone(),
                                page: i.page.clone(),
                                date: i.date.clone(),
                                state,
                                error: failed.map(|(_, e)| e.clone()),
                            }
                        })
                        .collect(),
                })
                .collect(),
            rules: f.rules.clone(),
            every: f.every,
            checking: f.checking.clone(),
        }
    }

    /// The entries (as last fetched) that `rule` matches, for the rule dialog.
    pub fn preview_rule(&self, rule: &Rule) -> Vec<Matched> {
        let rule = Rule { enabled: true, ..rule.clone() };
        let g = self.lock();
        g.feeds
            .list
            .iter()
            .flat_map(|f| {
                let rule = &rule;
                f.items.iter().filter(move |i| rule.matches(&f.s.url, &i.title)).map(move |i| Matched {
                    feed: f.s.title.clone().unwrap_or_else(|| f.s.url.clone()),
                    title: i.title.clone(),
                    added: f.s.handled.contains(&i.id),
                })
            })
            .collect()
    }

    /// The torrents' network and a link for fetching over it (feeds, search results and
    /// their .torrent files), with the web proxy unless that network skips it. Never a
    /// mobile network, nor one at its cap.
    pub(super) fn torrents_link(&self) -> Result<(String, Link), String> {
        let mut g = self.lock();
        let net = self.torrent_net(&mut g).ok_or(NO_NETWORK)?;
        let nets = self.networks(&mut g);
        let info = nets.iter().find(|n| n.name == net.name).ok_or(NO_NETWORK)?;
        Ok((net.name, g.link(info).ok_or(NO_NETWORK)?))
    }

    /// Fetch the feeds that are due, one at a time, and add what the rules match.
    pub(crate) async fn check_feeds(&self) {
        let _one = self.feed_lock.lock().await;
        let (due, apply) = {
            let mut g = self.lock();
            let every = Duration::from_secs(u64::from(g.feeds.every) * 60);
            let due: Vec<String> =
                g.feeds.list.iter().filter(|f| f.checked.is_none_or(|c| c.elapsed() >= every)).map(|f| f.s.url.clone()).collect();
            (due, std::mem::take(&mut g.feeds.apply))
        };
        if due.is_empty() && !apply {
            return;
        }
        let link = match self.torrents_link() {
            Ok((_, l)) => l,
            Err(e) => {
                // Nothing is fetched; tried again at the next tick.
                let mut g = self.lock();
                for url in &due {
                    if let Some(f) = g.feeds.get(url) {
                        f.error = Some(e.clone());
                    }
                }
                g.feeds.apply |= apply;
                return;
            }
        };
        for url in &due {
            self.lock().feeds.checking = Some(url.clone());
            let r = get(url, &link).await.and_then(|b| rss::parse(&b));
            let mut g = self.lock();
            g.feeds.checking = None;
            let Some(f) = g.feeds.get(url) else { continue };
            f.checked = Some(Instant::now());
            f.checked_unix = Some(unix_now());
            match r {
                Err(e) => f.error = Some(e),
                Ok(feed) => {
                    f.error = None;
                    if feed.title.is_some() {
                        f.s.title = feed.title;
                    }
                    // Forget only what the feed no longer lists (and nothing when it
                    // lists nothing: a feed emptied for a moment would bring all back).
                    if !feed.items.is_empty() {
                        let ids: BTreeSet<&str> = feed.items.iter().map(|i| i.id.as_str()).collect();
                        f.s.handled.retain(|h| ids.contains(h.as_str()));
                        f.s.failed.retain(|h, _| ids.contains(h.as_str()));
                    }
                    f.items = feed.items;
                }
            }
            self.save(&mut g);
        }
        let urls: Vec<String> = if apply { self.lock().feeds.list.iter().map(|f| f.s.url.clone()).collect() } else { due };
        for url in urls {
            self.apply_rules(&url, &link).await;
        }
    }

    /// Add the entries of feed `url` that a rule matches and that weren't dealt with.
    async fn apply_rules(&self, url: &str, link: &Link) {
        let todo: Vec<(Item, Option<String>)> = {
            let g = self.lock();
            let Some(f) = g.feeds.list.iter().find(|f| f.s.url == url) else { return };
            f.items
                .iter()
                .filter(|i| i.torrent.is_some() && !f.s.handled.contains(&i.id))
                .filter_map(|i| {
                    let r = g.feeds.rules.iter().find(|r| r.matches(url, &i.title))?;
                    Some((i.clone(), r.folder.clone()))
                })
                .collect()
        };
        for (item, folder) in todo {
            let r = self.add_item(url, &item, folder, link).await;
            let mut g = self.lock();
            let Some(f) = g.feeds.get(url) else { return };
            note(f, &item.id, r.map(|_| ()));
            self.save(&mut g);
        }
    }

    /// Add one entry of a feed now (whatever the rules say).
    pub async fn add_feed_item(&self, url: &str, id: &str) -> Result<(), String> {
        let _one = self.feed_lock.lock().await;
        let item = {
            let g = self.lock();
            let f = g.feeds.list.iter().find(|f| f.s.url == url).ok_or("The feed was removed")?;
            f.items.iter().find(|i| i.id == id).cloned().ok_or("The feed no longer lists it")?
        };
        let (_, link) = self.torrents_link()?;
        let r = self.add_item(url, &item, None, &link).await;
        let mut g = self.lock();
        if let Some(f) = g.feeds.get(url) {
            // Asked by hand: one try, then it counts as dealt with either way.
            f.s.handled.insert(item.id.clone());
            match &r {
                Ok(_) => {
                    f.s.failed.remove(&item.id);
                }
                Err(e) => {
                    f.s.failed.insert(item.id.clone(), (FEED_TRIES, e.clone()));
                }
            }
            self.save(&mut g);
        }
        r.map(|_| ())
    }

    /// Get an entry's torrent and add it, as the add dialog would with its defaults
    /// (into `folder` if given). Ok(None): it is already in the list.
    async fn add_item(&self, feed: &str, item: &Item, folder: Option<String>, link: &Link) -> Result<Option<u64>, String> {
        let t = item.torrent.as_deref().ok_or("The entry has no torrent")?;
        let source = if t.starts_with("magnet:") {
            Source { magnet: Some(t.to_string()), ..Default::default() }
        } else {
            // Addresses may be relative to the feed's.
            let u = url::Url::parse(feed).and_then(|b| b.join(t)).map_err(|_| format!("Not a torrent link: {t}"))?;
            if !matches!(u.scheme(), "http" | "https") {
                return Err(format!("Not a torrent link: {t}"));
            }
            let bytes = get(u.as_str(), link).await.map_err(|e| format!("Couldn't get the torrent: {e}"))?;
            Source { bytes: Some(bytes), ..Default::default() }
        };
        let seed = self.lock().seed_default;
        match self.add_torrent(NewTorrent {
            source,
            folder,
            only_files: None,
            seed_ratio: seed.ratio,
            seed_time: seed.time,
            paused: false,
        }) {
            Ok(id) => Ok(Some(id)),
            Err(e) if e.contains("already in the list") => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// A feed or .torrent file, within [`MAX_FEED`] and [`FETCH_TIME`].
async fn get(url: &str, link: &Link) -> Result<Vec<u8>, String> {
    match tokio::time::timeout(FETCH_TIME, dm_core::fetch(url, link, MAX_FEED)).await {
        Ok(r) => r.map_err(|e| e.to_string()),
        Err(_) => Err(format!("no answer within {} s", FETCH_TIME.as_secs())),
    }
}

/// Record how adding entry `id` went: dealt with, or one more failed try (dealt with
/// after [`FEED_TRIES`]).
fn note(f: &mut Feed, id: &str, r: Result<(), String>) {
    match r {
        Ok(()) => {
            f.s.handled.insert(id.to_string());
            f.s.failed.remove(id);
        }
        Err(e) => {
            let tries = f.s.failed.get(id).map_or(0, |t| t.0) + 1;
            f.s.failed.insert(id.to_string(), (tries, e));
            if tries >= FEED_TRIES {
                f.s.handled.insert(id.to_string());
            }
        }
    }
}
