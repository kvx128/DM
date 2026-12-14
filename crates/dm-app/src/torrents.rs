//! BitTorrent through librqbit: reading .torrent files and magnet links, the session
//! (bound to one network), and what a running torrent reports.
//!
//! Windows can't bind librqbit's sockets to a network on its own; dm's patched copies
//! (patches/) add that, so every peer connection, the DHT, trackers and the listener go
//! over the chosen network and never fall onto the default route, which may be a phone.

use librqbit::dht::DhtPersistenceConfig;
use librqbit::{DhtSessionConfig, DmLocalFilter, FolderBitVFactory, ListenerOptions, Magnet, ManagedTorrent, Session, SessionOptions};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Instant;

/// Largest .torrent file read (real ones are well under 10 MB).
const MAX_TORRENT_FILE: u64 = 16 * 1024 * 1024;
/// Peers listed in the details pane, fastest first.
const MAX_PEERS_SHOWN: usize = 200;

/// Where a torrent comes from: the file's bytes (picked in the page), a file on disk
/// (dropped on the window), or a magnet link.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Source {
    #[serde(default)]
    pub bytes: Option<Vec<u8>>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub magnet: Option<String>,
}

/// A torrent the user asked for.
#[derive(Clone, Debug, Deserialize)]
pub struct NewTorrent {
    pub source: Source,
    #[serde(default)]
    pub folder: Option<String>,
    /// File indexes (as `Info::files` gives them) to download; all when None.
    #[serde(default)]
    pub only_files: Option<Vec<usize>>,
    /// Keep sharing (on non-mobile networks) until uploaded/size reaches this; 0 = stop
    /// once finished.
    #[serde(default = "one")]
    pub seed_ratio: f64,
    /// And for at most this long (seconds of sharing after it finished); None: no limit.
    #[serde(default)]
    pub seed_time: Option<u64>,
    /// Add it paused (it doesn't start, so it uses no data).
    #[serde(default)]
    pub paused: bool,
}

fn one() -> f64 {
    1.0
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TFile {
    /// librqbit's file index (padding files are left out of the list, not the count).
    pub index: usize,
    pub path: String,
    pub size: u64,
}

/// What's known about a torrent before it starts.
#[derive(Clone, Debug, Serialize)]
pub struct Info {
    pub name: Option<String>,
    pub info_hash: String,
    /// Known once the metadata is (a magnet link has none until peers send it).
    pub total: Option<u64>,
    pub files: Vec<TFile>,
    pub trackers: Vec<String>,
    /// One file, saved straight into the folder (else a folder named after it).
    pub single_file: bool,
    /// The .torrent file's bytes, when it came from one.
    #[serde(skip)]
    pub meta: Option<Vec<u8>>,
    #[serde(skip)]
    pub magnet: Option<String>,
}

/// Read a torrent's details without starting it (and without using the network).
pub fn inspect(src: &Source) -> Result<Info, String> {
    if let Some(m) = src.magnet.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
        return parse_magnet(m);
    }
    if let Some(b) = &src.bytes {
        return parse_meta(b);
    }
    if let Some(p) = src.path.as_deref().filter(|p| !p.is_empty()) {
        let len = std::fs::metadata(p).map_err(|e| format!("Can't read {p}: {e}"))?.len();
        if len > MAX_TORRENT_FILE {
            return Err(format!("{p} is too big to be a .torrent file"));
        }
        let b = std::fs::read(p).map_err(|e| format!("Can't read {p}: {e}"))?;
        return parse_meta(&b);
    }
    Err("Choose a .torrent file or paste a magnet link.".into())
}

pub fn parse_meta(bytes: &[u8]) -> Result<Info, String> {
    let t = librqbit::torrent_from_bytes(bytes).map_err(|e| format!("Not a valid .torrent file: {e}"))?;
    let info = t.info.data.clone().validate().map_err(|e| format!("Not a valid .torrent file: {e}"))?;
    let name = info.name().map(|n| safe_name(&n));
    let mut files = Vec::new();
    for (index, d) in info.iter_file_details().enumerate() {
        if d.attrs().padding {
            continue;
        }
        files.push(TFile { index, path: d.filename.to_pathbuf().display().to_string(), size: d.len });
    }
    let trackers = t
        .iter_announce()
        .map(|b| String::from_utf8_lossy(b.as_ref()).into_owned())
        .fold(Vec::new(), |mut v, u| {
            if !v.contains(&u) {
                v.push(u);
            }
            v
        });
    Ok(Info {
        name,
        info_hash: t.info_hash.as_string(),
        total: Some(info.lengths().total_length()),
        single_file: info.info().files.is_none(),
        files,
        trackers,
        meta: Some(bytes.to_vec()),
        magnet: None,
    })
}

pub fn parse_magnet(m: &str) -> Result<Info, String> {
    if !m.to_ascii_lowercase().starts_with("magnet:?") {
        return Err("A magnet link starts with magnet:?".into());
    }
    let mg = Magnet::parse(m).map_err(|e| format!("Not a valid magnet link: {e:#}"))?;
    let hash = mg.as_id20().ok_or("This magnet link has no BitTorrent v1 hash (v2-only links aren't supported yet)")?;
    Ok(Info {
        name: mg.name.as_deref().map(safe_name),
        info_hash: hash.as_string(),
        total: None,
        files: Vec::new(),
        trackers: mg.trackers.clone(),
        single_file: false,
        meta: None,
        magnet: Some(m.to_string()),
    })
}

/// A torrent's name as a file or folder name: no path separators or characters
/// Windows refuses, no "..".
pub fn safe_name(n: &str) -> String {
    let s: String = n.chars().map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c }).collect();
    let s = s.trim().trim_end_matches('.').trim_start_matches('.').to_string();
    if s.is_empty() { "torrent".into() } else { s }
}

/// The network a session is bound to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Net {
    pub name: String,
    pub index: u32,
    pub ip: Ipv4Addr,
    /// The system's name for it (what sockets bind to outside Windows).
    pub device: String,
    /// Its router (asked to forward the torrents' port by PCP or NAT-PMP).
    pub gateway: Option<Ipv4Addr>,
}

/// Session settings. The defaults are the app's; tests turn binding and the internet
/// parts off and point torrents at a local peer.
#[derive(Clone, Debug)]
pub struct TorrentOptions {
    /// Bind every socket to the network (off only in loopback tests).
    pub bind: bool,
    pub dht: bool,
    pub trackers: bool,
    /// Address to accept peers on; the network's own address by default.
    pub listen_ip: Option<IpAddr>,
    /// The IPv6 address to take IPv6 peers on (tests); by default any of the network's
    /// own global IPv6 addresses, if it has any.
    pub listen_ip6: Option<Ipv6Addr>,
    /// Where to ask for the port by PCP or NAT-PMP (tests); by default the network's gateway.
    pub natpmp: Option<SocketAddr>,
    /// Peers every torrent is told about at the start (tests).
    pub initial_peers: Vec<SocketAddr>,
    /// How many peers a torrent connects to at once (tests); librqbit's 128 by default.
    /// Download-only networks may reach half as many again, beyond it.
    pub peer_limit: Option<usize>,
}

impl Default for TorrentOptions {
    fn default() -> Self {
        TorrentOptions { bind: true, dht: true, trackers: true, listen_ip: None, listen_ip6: None, natpmp: None, initial_peers: Vec::new(), peer_limit: None }
    }
}

/// Which of a torrent's files download first: high, then normal, then low (each file
/// from its start, after its first and last pieces).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    High,
    #[default]
    Normal,
    Low,
}

/// How long a finished torrent shares: until it has uploaded `ratio` times its size
/// (0: not at all), and for at most `time` seconds (None: no limit).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SeedRule {
    pub ratio: f64,
    pub time: Option<u64>,
}

impl Default for SeedRule {
    fn default() -> Self {
        SeedRule { ratio: 1.0, time: None }
    }
}

impl SeedRule {
    pub fn check(self) -> Result<Self, String> {
        if !(self.ratio.is_finite() && self.ratio >= 0.0) {
            return Err("The sharing ratio must be 0 or more".into());
        }
        if self.time == Some(0) {
            return Err("A sharing time limit must be at least a minute; leave it empty for no limit".into());
        }
        Ok(self)
    }
}

/// How torrents take peers that connect to dm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listen {
    /// The port to listen on; None: a new one each time torrents start.
    pub port: Option<u16>,
    /// Ask the router (UPnP) to forward the port, on the torrents' network only.
    pub upnp: bool,
}

impl Default for Listen {
    fn default() -> Self {
        Listen { port: None, upnp: true }
    }
}

/// Speed limits for all torrents together, in bytes per second (None: no limit).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeedLimits {
    pub down: Option<u32>,
    pub up: Option<u32>,
}

/// librqbit asks its limiter for one 16 KiB block at a time, which a lower limit could
/// never grant.
pub const MIN_LIMIT: u32 = 16 * 1024;

impl SpeedLimits {
    pub fn check(self) -> Result<Self, String> {
        if self.down.into_iter().chain(self.up).any(|v| v < MIN_LIMIT) {
            return Err(format!("A speed limit must be at least {} KiB/s", MIN_LIMIT / 1024));
        }
        Ok(self)
    }

    pub(crate) fn config(self) -> librqbit::limits::LimitsConfig {
        librqbit::limits::LimitsConfig {
            download_bps: self.down.and_then(std::num::NonZeroU32::new),
            upload_bps: self.up.and_then(std::num::NonZeroU32::new),
        }
    }

    /// Change a running session's limits.
    pub fn apply(self, s: &Session) {
        let c = self.config();
        s.ratelimits.set_download_bps(c.download_bps);
        s.ratelimits.set_upload_bps(c.upload_bps);
    }
}

pub async fn new_session(
    net: &Net,
    opts: &TorrentOptions,
    limits: SpeedLimits,
    listen: Listen,
    blocklist: Option<Arc<librqbit::IpRanges>>,
    folder: PathBuf,
    keep: Option<&Path>,
) -> Result<Arc<Session>, String> {
    // librqbit's HTTPS client (trackers) uses the rustls provider dm installs.
    dm_core::install_tls();
    let listen_ip = opts.listen_ip.unwrap_or(IpAddr::V4(net.ip));
    // IPv6 peers, if the network has IPv6: they connect to whichever of its addresses
    // they learnt (its temporary ones change), so the IPv6 listener is on [::] and keeps
    // only connections sent to the network's own addresses, never another network's.
    let ipv6: Option<DmLocalFilter> = match opts.listen_ip6 {
        Some(a) => Some(DmLocalFilter(Arc::new(move |ip| ip == IpAddr::V6(a)))),
        None if opts.bind && !dm_core::global_ipv6(net.index).is_empty() => {
            let index = net.index;
            Some(DmLocalFilter(Arc::new(move |ip| match ip {
                IpAddr::V6(a) => dm_core::global_ipv6(index).contains(&a),
                IpAddr::V4(_) => false,
            })))
        }
        None => None,
    };
    let so = SessionOptions {
        // The DHT's nodes are saved every minute while torrents run, so the next start
        // finds peers sooner than from the bootstrap servers alone.
        dht: opts.dht.then(|| DhtSessionConfig {
            bootstrap_addrs: None,
            port: None,
            persistence: keep.map(|k| DhtPersistenceConfig { dump_interval: None, config_filename: Some(dht_file(k)) }),
        }),
        // The patched socket library takes Windows' interface index; elsewhere the name.
        bind_device_name: opts
            .bind
            .then(|| if cfg!(windows) { net.index.to_string() } else { net.device.clone() })
            .filter(|d| !d.is_empty()),
        bind_local_ip: opts.bind.then_some(IpAddr::V4(net.ip)),
        disable_trackers: !opts.trackers,
        listen: Some(ListenerOptions {
            listen_addr: SocketAddr::new(listen_ip, listen.port.unwrap_or(0)),
            // The router of the network the session is bound to (librqbit looks for it
            // on that interface); a 60 s lease, renewed while torrents run.
            enable_upnp_port_forwarding: listen.upnp && opts.bind,
            ipv4_only: true,
            dm_ipv6: ipv6.clone(),
            ..Default::default()
        }),
        // Peers at IPv6 addresses are tried (out of the network, like everything else),
        // and the DHT works over both.
        ipv4_only: ipv6.is_none(),
        // Peers on the same network, found by multicast on it alone (only when bound to
        // it: unbound, it would go out of every network).
        disable_local_service_discovery: !opts.bind,
        // Fast resume: each torrent's pieces are noted, so a restart checks a sample of
        // them instead of reading every file again.
        fastresume: false,
        dm_bitv_folder: keep.map(pieces_folder),
        persistence: None,
        ratelimits: limits.config(),
        // Peers at these addresses are neither connected to nor taken in.
        dm_blocklist: blocklist,
        peer_limit: opts.peer_limit,
        ..Default::default()
    };
    Session::new_with_opts(folder, so).await.map_err(|e| {
        let e = format!("{e:#}");
        // Linux and macOS: "address already in use". Windows: 10048, or 10013 when the
        // holder took it exclusively or Windows keeps the port for itself.
        let taken = ["in use", "10048", "only one usage", "10013", "access permissions"]
            .iter()
            .any(|w| e.to_ascii_lowercase().contains(w));
        match listen.port {
            Some(p) if taken => format!(
                "Port {p} can't be used: another program has it, or the system keeps it. Choose another for torrents in Settings"
            ),
            _ => format!("Couldn't start BitTorrent on {}: {e}", net.name),
        }
    })
}

#[derive(Clone, Debug, Serialize)]
pub struct PeerView {
    pub addr: String,
    pub network: String,
    pub client: Option<String>,
    pub down_bps: f64,
    pub up_bps: f64,
}

/// A running torrent, read once a second.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub total: u64,
    pub done: u64,
    pub finished: bool,
    /// Bytes received / sent since this run's start (all peers, incl. thrown-away data).
    pub fetched: u64,
    pub uploaded: u64,
    pub down_bps: f64,
    pub up_bps: f64,
    pub connected: usize,
    pub seen: usize,
    pub peers: Vec<PeerView>,
    pub file_done: Vec<u64>,
    pub error: Option<String>,
    /// Still checking the files already on disk.
    pub checking: bool,
    /// Which pieces it has, as [`piece_map`] gives them, and how many there are.
    pub pieces: Vec<u8>,
    pub piece_count: u32,
    /// What each network carried in this run, the session's own first.
    pub nets: Vec<NetShare>,
}

/// A torrent's traffic over one network in this run.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NetShare {
    pub name: String,
    /// Bytes received (every block, wanted or not) and sent since the run started.
    pub down: u64,
    pub up: u64,
    pub down_bps: f64,
    /// Peers connected over it.
    pub connections: usize,
}

/// Most cells in a piece map.
pub const PIECE_CELLS: usize = 160;

/// A torrent's pieces in at most `cells` cells, each the share of its pieces present
/// (0 to 255). `bits`: one bit per piece, most significant first.
pub fn piece_map(bits: &[u8], pieces: usize, cells: usize) -> Vec<u8> {
    let cells = cells.min(pieces);
    let have = |i: usize| bits.get(i / 8).is_some_and(|b| b & (0x80 >> (i % 8)) != 0);
    (0..cells)
        .map(|c| {
            let (a, b) = (c * pieces / cells, (c + 1) * pieces / cells);
            let n = (a..b).filter(|i| have(*i)).count();
            ((n * 255 + (b - a) / 2) / (b - a).max(1)) as u8
        })
        .collect()
}

/// Turns counters into speeds between reads.
#[derive(Default)]
pub struct Meter {
    last: Option<(Instant, u64, u64)>,
    down: f64,
    up: f64,
    /// Fetched/uploaded counters at the start of the run: 0, or where a torrent that
    /// was still live had got to ([`Meter::from_now`]).
    base: (u64, u64),
    peers: HashMap<String, (u64, u64)>,
    /// The same by network: where each started, and the last reading and speed.
    net_base: HashMap<String, (u64, u64)>,
    nets: HashMap<String, (u64, f64)>,
}

impl Meter {
    /// For a torrent that is live already: only what comes from now on counts.
    pub fn from_now(h: &ManagedTorrent) -> Self {
        let base = h.live().map(|l| {
            let s = l.stats_snapshot();
            (s.fetched_bytes, s.uploaded_bytes)
        });
        let net_base = h
            .live()
            .map(|l| l.dm_net_bytes().into_iter().map(|(n, d, u)| (n, (d, u))).collect())
            .unwrap_or_default();
        Self { base: base.unwrap_or_default(), net_base, ..Default::default() }
    }
}

pub fn snapshot(h: &ManagedTorrent, m: &mut Meter, net: &str) -> Snapshot {
    let st = h.stats();
    let mut s = Snapshot {
        total: st.total_bytes,
        done: st.progress_bytes,
        finished: st.finished,
        error: st.error.clone(),
        file_done: st.file_progress.clone(),
        checking: matches!(st.state, librqbit::TorrentStatsState::Initializing { .. }),
        ..Default::default()
    };
    if let (Some(bits), Ok(n)) = (h.dm_have_pieces(), h.with_metadata(|m| m.lengths().total_pieces())) {
        s.piece_count = n;
        s.pieces = piece_map(&bits, n as usize, PIECE_CELLS);
    }
    let now = Instant::now();
    if let Some(live) = h.live() {
        let snap = live.stats_snapshot();
        let (base_f, base_u) = m.base;
        s.fetched = snap.fetched_bytes.saturating_sub(base_f);
        s.uploaded = snap.uploaded_bytes.saturating_sub(base_u);
        s.connected = snap.peer_stats.live as usize;
        s.seen = snap.peer_stats.seen as usize;
        let dt = m.last.map(|(t, _, _)| now.duration_since(t).as_secs_f64()).unwrap_or(0.0);
        if let Some((_, f0, u0)) = m.last.filter(|_| dt > 0.05) {
            let down = s.fetched.saturating_sub(f0) as f64 * 8.0 / dt;
            let up = s.uploaded.saturating_sub(u0) as f64 * 8.0 / dt;
            // Smoothed over a few seconds, as a client's speed display is.
            m.down = if m.down == 0.0 { down } else { m.down * 0.6 + down * 0.4 };
            m.up = if m.up == 0.0 { up } else { m.up * 0.6 + up * 0.4 };
        }
        m.last = Some((now, s.fetched, s.uploaded));
        s.down_bps = m.down;
        s.up_bps = m.up;
        let per = live.per_peer_stats_snapshot(Default::default());
        // Each network's share ("" is the session's own, `net`, which always shows).
        let mut by_net: Vec<(String, u64, u64)> = live.dm_net_bytes();
        if !by_net.iter().any(|(n, ..)| n.is_empty()) {
            by_net.push((String::new(), 0, 0));
        }
        let k = if dt > 0.05 { 8.0 / dt } else { 0.0 };
        s.nets = by_net
            .into_iter()
            .map(|(key, d, u)| {
                let (d0, u0) = m.net_base.get(&key).copied().unwrap_or_default();
                let (down, up) = (d.saturating_sub(d0), u.saturating_sub(u0));
                let bps = match m.nets.get(&key) {
                    Some(&(last, old)) if k > 0.0 => {
                        let now = down.saturating_sub(last) as f64 * k;
                        if old == 0.0 { now } else { old * 0.6 + now * 0.4 }
                    }
                    Some(&(_, old)) => old,
                    None => 0.0,
                };
                m.nets.insert(key.clone(), (down, bps));
                let name = if key.is_empty() { net.to_string() } else { key };
                NetShare { name, down, up, down_bps: bps, connections: 0 }
            })
            .collect();
        s.nets.sort_by_key(|n| n.name != net);
        for p in per.peers.values() {
            let name = p.dm_net.as_deref().unwrap_or(net);
            if let Some(n) = s.nets.iter_mut().find(|n| n.name == name) {
                n.connections += 1;
            }
        }
        let mut peers: Vec<PeerView> = per
            .peers
            .into_iter()
            .map(|(addr, p)| {
                let (f, u) = (p.counters.fetched_bytes, p.counters.uploaded_bytes);
                let (f0, u0) = m.peers.insert(addr.clone(), (f, u)).unwrap_or((f, u));
                PeerView {
                    addr,
                    network: p.dm_net.unwrap_or_else(|| net.to_string()),
                    client: p.client_name,
                    down_bps: f.saturating_sub(f0) as f64 * k,
                    up_bps: u.saturating_sub(u0) as f64 * k,
                }
            })
            .collect();
        peers.sort_by(|a, b| (b.down_bps + b.up_bps).total_cmp(&(a.down_bps + a.up_bps)));
        peers.truncate(MAX_PEERS_SHOWN);
        s.peers = peers;
    } else {
        m.last = None;
        m.down = 0.0;
        m.up = 0.0;
        m.nets.clear();
    }
    s
}

/// The .torrent bytes of a torrent whose metadata is known (a magnet's, once resolved).
pub fn meta_bytes(h: &ManagedTorrent) -> Option<Vec<u8>> {
    h.with_metadata(|m| m.torrent_bytes.to_vec()).ok()
}

/// Where librqbit writes a torrent's files: a single file straight into the folder,
/// several into a folder named after the torrent.
pub fn output_folder(folder: &Path, name: &str, single_file: bool) -> PathBuf {
    if single_file { folder.to_path_buf() } else { folder.join(name) }
}

/// A torrent file's path inside its output folder, if it is a plain relative path.
fn rel_path(f: &TFile) -> Option<&Path> {
    let rel = Path::new(&f.path);
    rel.components().all(|c| matches!(c, std::path::Component::Normal(_))).then_some(rel)
}

/// Delete a torrent's files (only those it lists) and the folders they leave empty,
/// `out_folder` itself only when it is the torrent's own folder (`own_folder`).
pub fn delete_files(out_folder: &Path, files: &[TFile], own_folder: bool) {
    for rel in files.iter().filter_map(rel_path) {
        let _ = std::fs::remove_file(out_folder.join(rel));
    }
    remove_empty_folders(out_folder, files, own_folder);
}

/// Remove the folders a torrent's files were in, if they are now empty.
fn remove_empty_folders(out_folder: &Path, files: &[TFile], own_folder: bool) {
    let mut dirs = Vec::new();
    for rel in files.iter().filter_map(rel_path) {
        let p = out_folder.join(rel);
        let mut d = p.parent();
        while let Some(dir) = d {
            if !dir.starts_with(out_folder) || (dir == out_folder && !own_folder) {
                break;
            }
            dirs.push(dir.to_path_buf());
            d = dir.parent();
        }
    }
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    dirs.dedup();
    for d in dirs {
        // Only if empty: never a folder that holds anything else.
        let _ = std::fs::remove_dir(d);
    }
}

/// Move a torrent's files (those it lists that are there) from one output folder to
/// another, keeping their paths: renamed where that works, else copied and deleted.
/// All or nothing: nothing moves if one is already at the new place, and after a
/// failure the files already moved go back. The folders left empty go.
pub fn move_files(from: &Path, to: &Path, files: &[TFile], own_folder: bool) -> Result<(), String> {
    let rels: Vec<&Path> = files.iter().filter_map(rel_path).filter(|r| from.join(r).is_file()).collect();
    if let Some(r) = rels.iter().find(|r| to.join(r).exists()) {
        return Err(format!("{} is already there", to.join(r).display()));
    }
    let mut moved = Vec::new();
    for r in &rels {
        if let Err(e) = move_file(&from.join(r), &to.join(r)) {
            for m in moved.iter().rev() {
                let _ = move_file(&to.join(m), &from.join(m));
            }
            remove_empty_folders(to, files, own_folder);
            return Err(format!("Can't move {}: {e}", from.join(r).display()));
        }
        moved.push(*r);
    }
    remove_empty_folders(from, files, own_folder);
    Ok(())
}

fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    if let Some(d) = to.parent() {
        std::fs::create_dir_all(d)?;
    }
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    // Another drive: copy, then delete.
    if let Err(e) = std::fs::copy(from, to) {
        let _ = std::fs::remove_file(to);
        return Err(e);
    }
    std::fs::remove_file(from)
}

/// Move a file or a folder: renamed where that works, else (another drive) copied and
/// deleted; a folder that can't be copied whole is taken back out of the new place.
pub(crate) fn move_path(from: &Path, to: &Path) -> std::io::Result<()> {
    if !from.is_dir() {
        return move_file(from, to);
    }
    if let Some(d) = to.parent() {
        std::fs::create_dir_all(d)?;
    }
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
        std::fs::create_dir(to)?;
        for e in std::fs::read_dir(from)? {
            let e = e?;
            let (f, t) = (e.path(), to.join(e.file_name()));
            if e.file_type()?.is_dir() {
                copy_dir(&f, &t)?;
            } else {
                std::fs::copy(&f, &t)?;
            }
        }
        Ok(())
    }
    if let Err(e) = copy_dir(from, to) {
        let _ = std::fs::remove_dir_all(to);
        return Err(e);
    }
    std::fs::remove_dir_all(from)
}

/// Where torrents' state is kept, in dm's own data folder.
fn pieces_folder(keep: &Path) -> PathBuf {
    keep.join("pieces")
}

pub fn dht_file(keep: &Path) -> PathBuf {
    keep.join("dht.json")
}

/// The file a torrent's pieces are noted in (fast resume).
pub fn pieces_file(keep: &Path, info_hash: &str) -> Option<PathBuf> {
    let id = librqbit_core::hash_id::Id20::from_str(info_hash).ok()?;
    Some(FolderBitVFactory::file(&pieces_folder(keep), &id))
}

/// Torrent sockets bound to a network on Windows (the patched librqbit-dualstack-sockets).
#[cfg(all(test, windows))]
mod windows_binding {
    use librqbit_dualstack_sockets::{BindDevice, BindOpts, UdpSocket};
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{getsockopt, IPPROTO_IP, IP_MULTICAST_IF, IP_UNICAST_IF};

    /// A bound UDP socket also sends multicast (UPnP's search for the router) out of its
    /// network: IP_UNICAST_IF alone leaves multicast to the system's default interface,
    /// which could be a phone.
    /// IPv6-only sockets (Windows' default, and the IPv6 peer listener) can be bound to
    /// a network: they take IPV6_UNICAST_IF alone. The IPv4 option, which the patch set
    /// on every IPv6 socket, made Windows refuse them (error 10022).
    #[tokio::test]
    async fn ipv6_only_sockets_are_bound_to_the_network() {
        use windows_sys::Win32::Networking::WinSock::{IPPROTO_IPV6, IPV6_UNICAST_IF};
        let index = dm_core::discover().into_iter().find(|n| n.ipv4.is_some()).map(|n| n.index).expect("a network");
        let bd = BindDevice::new_from_name(&index.to_string()).unwrap();
        let l = librqbit_dualstack_sockets::TcpListener::bind_tcp(
            "[::]:0".parse().unwrap(),
            BindOpts { device: Some(&bd), request_dualstack: false, ..Default::default() },
        )
        .expect("an IPv6-only listener bound to the network");
        assert!(l.bind_addr().is_ipv6());
        let s = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None).unwrap();
        bd.bind_sref(&s, true).expect("an IPv6-only socket for an outgoing connection");
        let (mut v, mut len) = (0u32, std::mem::size_of::<u32>() as i32);
        // SAFETY: a live socket, and a u32 buffer whose size is passed along.
        let r = unsafe { getsockopt(s.as_raw_socket() as usize, IPPROTO_IPV6, IPV6_UNICAST_IF, (&mut v as *mut u32).cast(), &mut len) };
        assert_eq!(r, 0, "{}", std::io::Error::last_os_error());
        assert_eq!(v, index, "sent out of the network");
    }

    #[tokio::test]
    async fn udp_multicast_leaves_by_the_bound_network() {
        let index = dm_core::discover().into_iter().find(|n| n.ipv4.is_some()).map(|n| n.index).expect("a network with IPv4");
        let bd = BindDevice::new_from_name(&index.to_string()).unwrap();
        let s = UdpSocket::bind_udp("0.0.0.0:0".parse().unwrap(), BindOpts { device: Some(&bd), ..Default::default() }).unwrap();
        let get = |opt: i32| {
            let (mut v, mut len) = (0u32, std::mem::size_of::<u32>() as i32);
            // SAFETY: a live socket, and a u32 buffer whose size is passed along.
            let r = unsafe { getsockopt(s.socket().as_raw_socket() as usize, IPPROTO_IP, opt, (&mut v as *mut u32).cast(), &mut len) };
            assert_eq!(r, 0, "{}", std::io::Error::last_os_error());
            v
        };
        // Windows reads IP_UNICAST_IF back in host order, though it's set in network order.
        assert_eq!(get(IP_UNICAST_IF), index);
        // Without the patch's IP_MULTICAST_IF this is 0: the system's default interface.
        // An index reads back as the address 0.0.0.<index>, in network order.
        assert_eq!(get(IP_MULTICAST_IF), index.to_be(), "multicast goes out of the bound network");
    }
}

/// Start asking the router to forward the torrents' port by PCP or NAT-PMP, if the port is to
/// be forwarded: from the network's own address, bound to it, to its gateway.
pub fn start_natpmp(net: &Net, opts: &TorrentOptions, listen: Listen, port: u16, report: impl Fn(crate::natpmp::State) + Send + Sync + 'static) -> Option<crate::natpmp::Forward> {
    if !listen.upnp {
        return None;
    }
    let gateway = match opts.natpmp {
        Some(g) => g,
        None if opts.bind => SocketAddr::from((net.gateway?, crate::natpmp::PORT)),
        None => return None,
    };
    let local = match opts.listen_ip {
        Some(IpAddr::V4(a)) => a,
        _ => net.ip,
    };
    let device = opts
        .bind
        .then(|| if cfg!(windows) { net.index.to_string() } else { net.device.clone() })
        .filter(|d| !d.is_empty())
        .and_then(|d| librqbit_dualstack_sockets::BindDevice::new_from_name(&d).ok());
    if opts.bind && device.is_none() {
        // Unbound, it could leave by another network.
        return None;
    }
    crate::natpmp::Forward::start(local, device, gateway, port, report).ok()
}
