//! An IP block list for torrents: peers at its addresses are neither connected to nor
//! taken in. The list is an address on the web (fetched over the torrents' network, like
//! feeds, and again each week) or a file on this computer. P2P, eMule .dat, CIDR and plain
//! address lines are read, gzipped or not (see the librqbit patch). A copy of a fetched
//! list is kept beside the queue, so a restart doesn't wait for the web.

use super::*;
use librqbit::IpRanges;

/// Lists larger than this are refused (gzipped lists are a few MiB; unpacked, tens).
const MAX_LIST: usize = 64 << 20;
const FETCH_TIME: Duration = Duration::from_secs(120);
/// A list from the web is fetched again after this long...
const REFRESH: Duration = Duration::from_secs(7 * 24 * 3600);
/// ...or, when fetching it failed, this long after.
const RETRY: Duration = Duration::from_secs(3600);
const CACHE: &str = "blocklist.bin";

#[derive(Default)]
pub(super) struct Block {
    pub(super) source: Option<String>,
    /// The list in use (None: none).
    pub(super) list: Option<Arc<IpRanges>>,
    ranges: usize,
    /// When the list in use was fetched or read (Unix seconds).
    pub(super) updated: Option<u64>,
    error: Option<String>,
    /// When it was last tried (fetched, read or failed), this run.
    tried: Option<Instant>,
    loading: bool,
}

impl Block {
    pub(super) fn load(source: Option<String>, updated: Option<u64>) -> Self {
        Block { source, updated, ..Default::default() }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct BlockView {
    pub source: Option<String>,
    pub ranges: usize,
    pub updated: Option<u64>,
    pub error: Option<String>,
    pub loading: bool,
    /// Connections refused because of it since torrents started.
    pub blocked: u64,
}

fn is_web(source: &str) -> bool {
    source.starts_with("http://") || source.starts_with("https://")
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Manager {
    pub(super) fn block_view(&self, g: &Inner) -> BlockView {
        let b = &g.block;
        // (The session is busy only while it starts or stops: then nothing is counted.)
        let blocked = self
            .swarm
            .try_lock()
            .ok()
            .and_then(|s| s.as_ref().map(|(_, s)| s.stats_snapshot().counters))
            .map_or(0, |c| c.blocked_incoming + c.blocked_outgoing);
        BlockView { source: b.source.clone(), ranges: b.ranges, updated: b.updated, error: b.error.clone(), loading: b.loading, blocked }
    }

    /// Use the list at `source` (an http(s) address or a file's full path), or none.
    pub fn set_blocklist(&self, source: Option<String>) -> Result<(), String> {
        let source = source.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        if let Some(s) = &source {
            if is_web(s) {
                url::Url::parse(s).map_err(|_| "Give the list's full address (https://…)".to_string())?;
            } else if !Path::new(s).is_absolute() {
                return Err("Give the list's address (https://…) or its file's full path".into());
            } else if !Path::new(s).is_file() {
                return Err(format!("There is no file {s}"));
            }
        }
        {
            let mut g = self.lock();
            if g.block.source == source {
                return Ok(());
            }
            g.block = Block::load(source.clone(), None);
            self.save(&mut g);
        }
        if let Some(k) = self.keep() {
            let _ = std::fs::remove_file(k.join(CACHE));
        }
        let me = self.me.clone();
        self.rt.spawn(async move {
            if let Some(m) = me.upgrade() {
                // No list: none in use from now on. A new one: in use once loaded.
                m.apply_blocklist(None).await;
                if source.is_some() {
                    let _ = m.update_blocklist().await;
                }
            }
        });
        Ok(())
    }

    /// Fetch (or read) the list now and use it. On failure the list in use stays.
    pub async fn update_blocklist(&self) -> Result<(), String> {
        let source = {
            let mut g = self.lock();
            if g.block.loading {
                return Err("The block list is being loaded already".into());
            }
            let Some(s) = g.block.source.clone() else { return Ok(()) };
            g.block.loading = true;
            g.block.tried = Some(Instant::now());
            s
        };
        let got = self.read_blocklist(&source).await;
        let ok = got.as_ref().map(|(l, _)| l.clone()).map_err(Clone::clone);
        {
            let mut g = self.lock();
            g.block.loading = false;
            if g.block.source.as_deref() != Some(source.as_str()) {
                return Err("The block list was changed meanwhile".into());
            }
            match &got {
                Ok((list, bytes)) => {
                    g.block.ranges = list.len();
                    g.block.updated = Some(now_secs());
                    g.block.error = None;
                    g.block.list = Some(list.clone());
                    if is_web(&source)
                        && let Some(k) = self.keep()
                    {
                        let _ = std::fs::create_dir_all(&k);
                        let _ = std::fs::write(k.join(CACHE), bytes);
                    }
                }
                Err(e) => g.block.error = Some(e.clone()),
            }
            self.save(&mut g);
        }
        let list = ok?;
        self.apply_blocklist(Some(list)).await;
        Ok(())
    }

    /// The list from its address (over the torrents' network) or its file.
    async fn read_blocklist(&self, source: &str) -> Result<(Arc<IpRanges>, Vec<u8>), String> {
        let bytes = if is_web(source) {
            let (_, link) = self.torrents_link()?;
            match tokio::time::timeout(FETCH_TIME, dm_core::fetch(source, &link, MAX_LIST)).await {
                Ok(r) => r.map_err(|e| format!("Couldn't get the block list: {e}"))?,
                Err(_) => return Err(format!("Couldn't get the block list: no answer within {} s", FETCH_TIME.as_secs())),
            }
        } else {
            let len = tokio::fs::metadata(source).await.map_err(|e| format!("Can't read {source}: {e}"))?.len();
            if len > MAX_LIST as u64 {
                return Err(format!("{source} is too large for a block list"));
            }
            tokio::fs::read(source).await.map_err(|e| format!("Can't read {source}: {e}"))?
        };
        Ok((parse(&bytes).await?, bytes))
    }

    /// Give torrents the list in use (or none), now and whenever they start again.
    pub(super) async fn apply_blocklist(&self, list: Option<Arc<IpRanges>>) {
        let list = list.unwrap_or_default();
        if let Some((_, s)) = &*self.swarm.lock().await {
            s.dm_set_blocklist(list);
        }
    }

    /// At start: the copy kept of a fetched list, or the file. Then, every so often, a
    /// list from the web is fetched again.
    pub(super) async fn check_blocklist(&self) {
        let (source, loaded, updated, tried, loading) = {
            let g = self.lock();
            let b = &g.block;
            (b.source.clone(), b.list.is_some(), b.updated, b.tried, b.loading)
        };
        let Some(source) = source else { return };
        if loading {
            return;
        }
        if !loaded && tried.is_none() && is_web(&source) {
            // The copy kept from last time, if there is one.
            let kept = self.keep().and_then(|k| std::fs::read(k.join(CACHE)).ok());
            if let Some(bytes) = kept
                && let Ok(list) = parse(&bytes).await
            {
                {
                    let mut g = self.lock();
                    if g.block.source.as_deref() == Some(source.as_str()) {
                        g.block.ranges = list.len();
                        g.block.list = Some(list.clone());
                    }
                }
                self.apply_blocklist(Some(list)).await;
            }
        }
        let due = if is_web(&source) {
            let age = updated.map(|u| Duration::from_secs(now_secs().saturating_sub(u)));
            let stale = age.is_none_or(|a| a >= REFRESH) || self.lock().block.list.is_none();
            stale && tried.is_none_or(|t| t.elapsed() >= RETRY)
        } else {
            tried.is_none()
        };
        if due {
            let _ = self.update_blocklist().await;
        }
    }
}

/// Read a list (plain or gzipped); one with no addresses in it is refused.
async fn parse(bytes: &[u8]) -> Result<Arc<IpRanges>, String> {
    let list = IpRanges::dm_from_bytes(bytes).await.map_err(|e| format!("Not a block list: {e:#}"))?;
    if list.len() == 0 {
        return Err("No addresses in it: dm reads P2P (name:first-last), eMule .dat, CIDR and plain address lines".into());
    }
    Ok(Arc::new(list))
}
