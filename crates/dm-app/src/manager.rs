//! The app's download queue. It runs downloads a few at a time over the networks the
//! user has turned on, pauses and resumes them through the engine's journal, and counts
//! each network's data use. It knows nothing about Tauri, so it is tested directly.

use crate::caps::{Cap, CapView, Period, SavedCap};
use crate::torrents::{self, Info, Listen, Meter, Net, NewTorrent, PeerView, Priority, SeedRule, Snapshot, SpeedLimits, TFile, TorrentOptions};
use crate::schedule::{Schedule, WhenDone};
use chrono::{NaiveDate, NaiveDateTime};
use dm_core::mirrors::{Found, MirrorGroup, Tested};
use dm_core::{DATA_CAP_REACHED, Link, LinkInfo, LinkProgress, Options, Progress, RateLimit, Summary};
use librqbit::{AddTorrent, AddTorrentOptions, AddTorrentResponse, DmPath, Session};
use std::net::IpAddr;
pub use librqbit::dm_mse::DmEncryption;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

/// Lists the machine's network interfaces (`dm_core::discover`, or a stand-in in tests).
pub type Discover = Arc<dyn Fn() -> Vec<LinkInfo> + Send + Sync>;

/// Reads the network adapters' byte counters, by device (`dm_core::adapter_counters`,
/// or a stand-in in tests).
pub type Counters = Arc<dyn Fn() -> HashMap<String, u64> + Send + Sync>;

/// How often capped networks' adapter counters are read (see `Cap::meter`).
const METER_EVERY: Duration = Duration::from_secs(1);

const MAX_ACTIVE: usize = 4;
/// How long a network list is reused before asking the OS again.
const NETWORKS_FRESH: Duration = Duration::from_secs(2);
/// Data use is saved at least this often while downloads run.
const SAVE_EVERY: Duration = Duration::from_secs(10);
/// How often caps are checked for a new day or month.
const TICK_EVERY: Duration = Duration::from_secs(15);
/// How often the watch folder is looked at.
const WATCH_EVERY: Duration = Duration::from_secs(2);
/// The lowest speed limit for web downloads, bytes per second (as for torrents).
pub const MIN_WEB_LIMIT: u32 = 16 * 1024;
/// A failed download is tried again after these waits, then left failed. The count
/// starts over whenever a try gets some of the file.
const RETRY_WAITS: [Duration; 5] = [
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(300),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Queued,
    Running,
    Paused,
    Done,
    Failed,
}

/// Receives [`Notice`]s.
/// What the app does when the queue is done: see [`Manager::on_done`].
pub type DoneFn = Arc<dyn Fn(WhenDone) + Send + Sync>;

pub type NoticeFn = Arc<dyn Fn(Notice) + Send + Sync>;

/// A proxy for web downloads (not torrents: their connections are librqbit's own), as
/// the user set it. Its password is kept apart: sealed when saved, never in [`View`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxySet {
    /// "http", "https" or "socks5".
    pub kind: String,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub user: String,
}

impl ProxySet {
    /// The address the engine takes, with the login percent-encoded. SOCKS5 lets the
    /// proxy look names up (socks5h), as browsers do.
    fn url(&self, pass: Option<&str>) -> String {
        let scheme = if self.kind == "socks5" { "socks5h" } else { self.kind.as_str() };
        let pass = pass.filter(|p| !p.is_empty());
        let login = if self.user.is_empty() && pass.is_none() {
            String::new()
        } else {
            format!("{}{}@", url_enc(&self.user), pass.map(|p| format!(":{}", url_enc(p))).unwrap_or_default())
        };
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        format!("{scheme}://{login}{host}:{}", self.port)
    }
}

/// A proxy from the Settings dialog. `password` None keeps the one dm has.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ProxyInput {
    pub kind: String,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub password: Option<String>,
}

/// The proxy, for the page: whether there is a password, not what it is.
#[derive(Clone, Debug, Serialize)]
pub struct ProxyView {
    pub kind: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub has_password: bool,
}

/// A site's login (HTTP basic authentication), sent to that site only.
#[derive(Clone, Debug)]
struct Login {
    user: String,
    pass: String,
}

#[derive(Serialize, Deserialize)]
struct SavedLogin {
    site: String,
    user: String,
    /// The password, sealed (see `secret`). A login whose password can't be kept
    /// isn't saved.
    sealed: String,
}

/// A site's login, for the page: never the password.
#[derive(Clone, Debug, Serialize)]
pub struct LoginView {
    pub site: String,
    pub user: String,
}

/// The site a link or a typed site name is on: its host, lowercased, and its port
/// unless it is the usual one (as browsers keep logins apart by port), without a login:
/// "https://User@Files.Example.com/a" and "files.example.com" give "files.example.com";
/// "http://10.0.0.5:8080/x" gives "10.0.0.5:8080".
pub fn site_of(s: &str) -> Option<String> {
    let s = s.trim();
    let rest = s.split_once("://").map_or(s, |(_, r)| r);
    let auth = rest.split(['/', '?', '#']).next()?;
    let hostport = auth.rsplit_once('@').map_or(auth, |(_, h)| h).to_ascii_lowercase();
    let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
        let (h, after) = v6.split_once(']')?;
        (format!("[{h}]"), after.strip_prefix(':'))
    } else {
        match hostport.split_once(':') {
            Some((h, p)) => (h.to_string(), Some(p)),
            None => (hostport.clone(), None),
        }
    };
    let host = host.trim_end_matches('.').to_string();
    let host_ok = !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || "-._:[]".contains(c));
    match port.filter(|p| !p.is_empty()) {
        _ if !host_ok => None,
        None | Some("80") | Some("443") => Some(host),
        Some(p) if p.parse::<u16>().is_ok_and(|n| n > 0) => Some(format!("{host}:{p}")),
        Some(_) => None,
    }
}

/// An address without its login, and the login as a Basic Authorization header (how
/// an FTP or SFTP download is given a saved login too).
fn split_login(url: &str) -> (String, Option<(String, String)>) {
    use base64::Engine as _;
    let Ok(mut u) = url::Url::parse(url) else { return (url.to_string(), None) };
    if u.username().is_empty() && u.password().is_none() {
        return (url.to_string(), None);
    }
    let user = dm_core::naming::percent_decode(u.username());
    let pass = dm_core::naming::percent_decode(u.password().unwrap_or(""));
    let _ = u.set_username("");
    let _ = u.set_password(None);
    let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
    (u.to_string(), Some(("Authorization".into(), format!("Basic {token}"))))
}

/// See [`Inner::login_header`] (apart, for when a job of `Inner` is borrowed).
fn login_header(logins: &BTreeMap<String, Login>, url: &str) -> Option<(String, String)> {
    use base64::Engine as _;
    let l = logins.get(&site_of(url)?)?;
    let token = base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", l.user, l.pass));
    Some(("Authorization".into(), format!("Basic {token}")))
}

/// Percent-encode a user name or password for a URL.
fn url_enc(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

/// Where to move downloads in the queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Move {
    Top,
    Up,
    Down,
    Bottom,
}

/// Something worth telling the user about outside the window.
#[derive(Clone, Debug, PartialEq)]
pub enum Notice {
    Finished { id: u64, name: String },
    /// Failed for good (not while it waits to be tried again).
    Failed { id: u64, name: String, error: String },
    /// The virus scanner flagged a finished file.
    Threat { id: u64, name: String, by: String },
}

/// A download the user asked for.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct NewDownload {
    pub url: String,
    #[serde(default)]
    pub mirrors: Vec<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    /// Folder to save into; the app's default folder when empty.
    #[serde(default)]
    pub folder: Option<String>,
    /// Add it paused (it doesn't start, so it uses no data).
    #[serde(default)]
    pub paused: bool,
    /// Caught in the browser: the token [`Manager::catch`] gave, whose headers (cookies,
    /// referer, user agent) the download then sends to its URL.
    #[serde(default)]
    pub browser: Option<u64>,
    /// The name to save as (else it comes from the URL).
    #[serde(default)]
    pub file_name: Option<String>,
    /// A video stream (HLS playlist), also when its address doesn't end in .m3u8.
    #[serde(default)]
    pub stream: bool,
    /// The stream's quality, an index into its master playlist's (None: the best).
    #[serde(default)]
    pub quality: Option<usize>,
    /// The language of the stream's sound track (`en`; None: its default track).
    #[serde(default)]
    pub audio: Option<String>,
}

/// A link the browser extension caught, as the add dialog shows it. Its headers stay
/// here, in the app; the page only gets the token.
#[derive(Clone, Debug, Serialize)]
pub struct CaughtView {
    pub token: u64,
    pub url: String,
    pub file_name: Option<String>,
    pub referrer: Option<String>,
    pub size: Option<u64>,
    pub mime: Option<String>,
    /// The browser sent cookies for it.
    pub cookies: bool,
}

/// Headers that are secrets: sealed before they're saved (see [`crate::secret`]).
fn secret_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("cookie") || name.eq_ignore_ascii_case("authorization")
}

/// The headers a browser would send for a caught link.
fn browser_headers(c: &dm_host::Caught) -> Vec<(String, String)> {
    let mut h = Vec::new();
    let mut add = |k: &str, v: &Option<String>| {
        if let Some(v) = v.as_deref().map(str::trim).filter(|v| !v.is_empty() && !v.contains(['\r', '\n'])) {
            h.push((k.to_string(), v.to_string()));
        }
    };
    add("Cookie", &c.cookies);
    add("Referer", &c.referrer.clone().filter(|r| r.starts_with("http://") || r.starts_with("https://")));
    add("Origin", &c.origin.clone().filter(|r| r.starts_with("http://") || r.starts_with("https://")));
    add("User-Agent", &c.user_agent);
    h
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Finished {
    /// Time spent downloading, over every run (pauses and restarts left out).
    pub secs: f64,
    /// Average speed over that time, bits/s.
    pub bps: f64,
    /// Bytes on disk that no run counted here fetched (e.g. from before an upgrade).
    pub resumed: u64,
}

/// One server of a download (the URL asked for, or a mirror).
#[derive(Clone, Debug, Serialize)]
pub struct SourceView {
    pub url: String,
    pub server: String,
    /// The URL asked for: it defines the file and can't be removed.
    pub primary: bool,
    pub bps: f64,
    pub connections: usize,
    /// Bytes received from it, over every run.
    pub bytes: u64,
    /// "active", "starting" (no data yet), "parked", "dropped" or "idle".
    pub state: &'static str,
    pub note: Option<String>,
    pub networks: Vec<SourceNet>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SourceNet {
    pub name: String,
    pub bps: f64,
    pub connections: usize,
}

/// One network's share of a download right now.
#[derive(Clone, Debug, Serialize)]
pub struct NetLive {
    pub name: String,
    pub bps: f64,
    pub connections: usize,
    pub bytes: u64,
    /// Why it isn't helping, when it isn't: rate-limited, dropped, parked mirror.
    pub note: Option<String>,
}

/// A network torrents reach peers over besides their own, and whether they upload
/// over it.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct TorrentAlso {
    pub name: String,
    pub upload: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct JobView {
    pub id: u64,
    pub kind: &'static str,
    pub name: String,
    /// File-type group, as download managers sort them.
    pub category: &'static str,
    pub url: String,
    pub mirrors: Vec<String>,
    pub sha256: Option<String>,
    pub out: String,
    /// Unix seconds.
    pub added: u64,
    pub completed: Option<u64>,
    pub sources: Vec<SourceView>,
    /// Names of the browser's headers it sends (Cookie, Referer…), for a caught link.
    pub sends: Vec<String>,
    pub state: State,
    pub error: Option<String>,
    pub total: Option<u64>,
    pub done: u64,
    pub bps: f64,
    /// Seconds left at the current speed.
    pub eta: Option<f64>,
    /// Per network, over every run: data use, so it can add up to a little more than
    /// the file (chunks in flight when a run stopped are fetched again).
    pub nets: Vec<NetLive>,
    pub finished: Option<Finished>,
    /// Seconds spent downloading so far, over every run.
    pub active_secs: f64,
    /// A failed download that will be tried again by itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryView>,
    /// Its own speed limit, bytes per second.
    pub limit: Option<u32>,
    pub tags: Vec<String>,
    /// A stream: segments saved, of how many (its size isn't known until the end).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parts: Option<(u64, u64)>,
    /// Something to know about the finished file (a stream's sound kept apart, say).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Its virus scan and unpacking, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<after::After>,
    /// Its place in the queue (1 starts first), unless it has finished.
    pub queue: Option<usize>,
    /// Its files are being moved to another folder.
    pub moving: bool,
    /// Why the last move failed.
    pub move_error: Option<String>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub torrent: Option<TorrentView>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RetryView {
    /// Seconds until the next try.
    pub in_secs: f64,
    /// The try that comes next (2 = the first retry), of `of`.
    pub next: u32,
    pub of: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct TorrentView {
    pub info_hash: String,
    pub up_bps: f64,
    /// Over every run.
    pub uploaded: u64,
    /// Uploaded / size.
    pub ratio: f64,
    /// Finished and still sharing.
    pub seeding: bool,
    pub seed_ratio: f64,
    /// Longest time to share after finishing (seconds), and the time shared so far.
    pub seed_time: Option<u64>,
    pub seeded_secs: f64,
    pub peers: PeerCount,
    pub peer_list: Vec<PeerView>,
    pub files: Vec<FileView>,
    pub trackers: Vec<TrackerView>,
    /// Which pieces it has (cells of 0 to 255; empty if not known), of how many.
    pub pieces: Vec<u8>,
    pub piece_count: u32,
    /// The network it runs on.
    pub network: Option<String>,
    /// Checking the data already on disk.
    pub checking: bool,
    /// Its own speed limits.
    pub limits: SpeedLimits,
    /// Super-seeding (while it has every piece).
    pub super_seed: bool,
    /// Networks its peers aren't reached over (the torrents' own is always used).
    pub nets_off: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PeerCount {
    pub connected: usize,
    pub seen: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct FileView {
    pub index: usize,
    pub path: String,
    pub size: u64,
    pub done: u64,
    pub wanted: bool,
    pub priority: Priority,
}

#[derive(Clone, Debug, Serialize)]
pub struct TrackerView {
    pub url: String,
    pub status: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct NetView {
    pub name: String,
    pub ip: Option<String>,
    pub usable: bool,
    pub reason: Option<String>,
    /// The user wants downloads to use it.
    pub on: bool,
    /// Looks like a phone or mobile connection (often metered).
    pub mobile: bool,
    /// The system says it's metered.
    pub metered: bool,
    pub bps: f64,
    pub connections: usize,
    /// Bytes downloaded over it by the app (kept across restarts until reset).
    pub used: u64,
    /// Its data cap, if it has one.
    pub cap: Option<CapView>,
}

#[derive(Clone, Debug, Serialize)]
pub struct View {
    pub jobs: Vec<JobView>,
    pub networks: Vec<NetView>,
    pub max_active: usize,
    /// Where downloads go unless the add dialog says otherwise.
    pub folder: String,
    /// The system's Downloads folder (the default until one is chosen).
    pub system_folder: String,
    /// Web downloads go into a folder per category (Video, Music…) inside `folder`.
    pub by_category: bool,
    pub notify: bool,
    /// The interface's language.
    pub language: crate::i18n::LanguageView,
    /// Virus scans and unpacking of finished downloads.
    pub after: AfterView,
    /// A link to a file copied in another program is offered for download.
    pub clipboard: bool,
    /// The proxy for web downloads, if one is set, and the networks that don't use it.
    pub proxy: Option<ProxyView>,
    pub proxy_skip: Vec<String>,
    /// Sites dm has a login for.
    pub logins: Vec<LoginView>,
    /// Passwords are kept across restarts (sealed for this user: Windows, and Linux and
    /// macOS once their store has answered); otherwise only until dm closes.
    pub secrets_kept: bool,
    pub bps: f64,
    /// Upload speed of all torrents, bits/s.
    pub up_bps: f64,
    /// The network torrents use (never one that looks mobile), if any.
    pub torrent_network: Option<String>,
    /// The other networks torrents' peers are reached over (see `torrent_paths`).
    pub torrent_also: Vec<TorrentAlso>,
    /// The network mirror lookups and tests use.
    pub lookup_network: Option<String>,
    /// ...and whether it's metered or looks like a mobile one (the app then doesn't test
    /// servers without being asked).
    pub lookup_metered: bool,
    /// The user's choice of lookup network (None = automatic).
    pub lookup_choice: Option<String>,
    pub browser_ask: bool,
    pub close_to_tray: bool,
    pub schedule: Schedule,
    /// Downloads may run now (always, with the schedule off).
    pub schedule_open: bool,
    /// When the schedule next lets downloads run, if it doesn't now: "23:00", "Tue 23:00".
    pub schedule_next: Option<String>,
    pub when_done: WhenDone,
    pub torrent_limits: SpeedLimits,
    pub encryption: DmEncryption,
    /// Torrents may also download over metered networks (never uploading over them).
    pub torrent_metered: bool,
    pub slow: SlowView,
    /// What new torrents share by default.
    pub seed_default: SeedRule,
    /// Torrents' port setting, and the port they listen on now (while they run).
    pub listen: Listen,
    pub listening: Option<u16>,
    /// What the router said when asked (PCP, NAT-PMP) to forward that port.
    pub forwarded: Option<String>,
    /// Bytes per second for all web downloads together.
    pub web_limit: Option<u32>,
    /// The folder whose .torrent files are added, and the last one that couldn't be.
    pub watch: Option<String>,
    pub watch_error: Option<String>,
    pub remote: RemoteView,
    pub blocklist: BlockView,
}

/// What survives a restart.
#[derive(Default, Serialize, Deserialize)]
struct Saved {
    jobs: Vec<SavedJob>,
    #[serde(default)]
    off: BTreeSet<String>,
    #[serde(default)]
    max_active: usize,
    #[serde(default)]
    used: BTreeMap<String, u64>,
    /// None = dm's own list.
    #[serde(default)]
    groups: Option<Vec<MirrorGroup>>,
    #[serde(default)]
    lookup_network: Option<String>,
    #[serde(default)]
    browser_ask: Option<bool>,
    #[serde(default)]
    close_to_tray: Option<bool>,
    /// Data caps by network name.
    #[serde(default)]
    caps: BTreeMap<String, SavedCap>,
    #[serde(default)]
    schedule: Schedule,
    #[serde(default)]
    torrent_limits: SpeedLimits,
    /// None: never set (encrypted peers are taken; dm connects plainly).
    #[serde(default)]
    encryption: Option<DmEncryption>,
    #[serde(default)]
    torrent_metered: bool,
    #[serde(default)]
    slow: slow::SavedSlow,
    #[serde(default)]
    listen: Listen,
    #[serde(default)]
    seed_default: SeedRule,
    #[serde(default)]
    watch: Option<PathBuf>,
    /// RSS feeds and their download rules.
    #[serde(default)]
    feeds: feeds::SavedFeeds,
    #[serde(default)]
    search_sources: Vec<search::SavedSource>,
    #[serde(default)]
    web_limit: Option<u32>,
    #[serde(default)]
    folder: Option<PathBuf>,
    #[serde(default)]
    by_category: bool,
    #[serde(default)]
    notify: Option<bool>,
    /// The interface's language: a code, or "" for the system's.
    #[serde(default)]
    language: String,
    #[serde(default)]
    after: Option<AfterSettings>,
    #[serde(default)]
    clipboard: Option<bool>,
    #[serde(default)]
    proxy: Option<ProxySet>,
    /// Sealed (see `secret`); not saved where it can't be.
    #[serde(default)]
    proxy_pass: Option<String>,
    #[serde(default)]
    proxy_skip: BTreeSet<String>,
    #[serde(default)]
    logins: Vec<SavedLogin>,
    #[serde(default)]
    remote: Option<remote::SavedRemote>,
    /// The IP block list's address or file, and when the copy kept of it was fetched.
    #[serde(default)]
    blocklist: Option<String>,
    #[serde(default)]
    blocklist_updated: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct SavedJob {
    /// Its own speed limit, bytes per second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    moved_from: Option<String>,
    /// Browser headers that aren't secret (Referer, User-Agent).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    headers: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stream: Option<Stream>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    after: Option<after::After>,
    /// A finished stream's other files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    also: Vec<PathBuf>,
    /// The secret ones (Cookie), sealed for this Windows user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sealed: Option<String>,
    id: u64,
    url: String,
    mirrors: Vec<String>,
    sha256: Option<String>,
    out: PathBuf,
    state: State,
    error: Option<String>,
    total: Option<u64>,
    done: u64,
    finished: Option<Finished>,
    #[serde(default)]
    added: u64,
    #[serde(default)]
    completed: Option<u64>,
    #[serde(default)]
    active_secs: f64,
    #[serde(default)]
    net_bytes: BTreeMap<String, u64>,
    #[serde(default)]
    server_bytes: BTreeMap<String, u64>,
    #[serde(default)]
    torrent: Option<SavedTorrent>,
}

#[derive(Clone, Serialize, Deserialize)]
struct SavedTorrent {
    info_hash: String,
    #[serde(default)]
    magnet: Option<String>,
    /// Copy of the .torrent file (a magnet's, once peers sent the metadata).
    #[serde(default)]
    meta_file: Option<PathBuf>,
    folder: PathBuf,
    name: String,
    single_file: bool,
    #[serde(default)]
    files: Vec<TFile>,
    #[serde(default)]
    only_files: Option<Vec<usize>>,
    #[serde(default)]
    trackers: Vec<String>,
    seed_ratio: f64,
    #[serde(default)]
    seed_time: Option<u64>,
    #[serde(default)]
    seeded_secs: f64,
    #[serde(default)]
    priority: BTreeMap<usize, Priority>,
    #[serde(default)]
    limits: SpeedLimits,
    #[serde(default)]
    uploaded: u64,
    #[serde(default)]
    super_seed: bool,
    #[serde(default)]
    nets_off: Vec<String>,
}

/// A stopped run's counts, so its last report still adds what came in since.
struct EndedRun {
    run: u64,
    nets: HashMap<String, u64>,
    servers: HashMap<String, u64>,
    urls: Vec<String>,
}

struct Job {
    id: u64,
    url: String,
    mirrors: Vec<String>,
    sha256: Option<String>,
    out: PathBuf,
    state: State,
    error: Option<String>,
    total: Option<u64>,
    done: u64,
    nets: Vec<NetLive>,
    finished: Option<Finished>,
    /// Counts runs, so a late report from a stopped run is ignored.
    run: u64,
    task: Option<JoinHandle<()>>,
    /// Its last run is still shutting down; it doesn't start again until that's over,
    /// so two runs never write the same file.
    stopping: bool,
    /// Bytes each network had received so far in this run, to count data use.
    seen: HashMap<String, u64>,
    /// The same per server URL.
    seen_servers: HashMap<String, u64>,
    /// The run `seen` and `seen_servers` belong to.
    counting: u64,
    /// The last run that was stopped, with what was counted for it: the engine's last
    /// report of it can arrive after it was stopped.
    ended: Option<EndedRun>,
    added: u64,
    completed: Option<u64>,
    /// Over runs that have ended.
    active_secs: f64,
    net_bytes: BTreeMap<String, u64>,
    server_bytes: BTreeMap<String, u64>,
    /// When the current run started.
    run_started: Option<Instant>,
    /// The current run's servers (the URL, then its mirrors) and latest per-source report.
    run_urls: Vec<String>,
    links: Vec<LinkProgress>,
    /// A torrent (else a web download).
    t: Option<Tor>,
    /// Sent to `url` only (not to mirrors): the browser's, for a link caught there.
    headers: Vec<(String, String)>,
    /// Failed tries in a row that got none of the file.
    tries: u32,
    /// A try is due at this time, for the run that failed (dropped by anything that
    /// changes the download's state).
    retry: Option<(u64, Instant)>,
    /// Bytes it had when the current run started.
    run_from: u64,
    /// Its own speed limit (bytes per second), which `limiter` keeps to.
    limit: Option<u32>,
    limiter: Arc<RateLimit>,
    /// The address it had before the user changed it: what was downloaded from there
    /// is kept if the new address serves the same file.
    moved_from: Option<String>,
    /// The user's own words for it (see tags.rs).
    tags: Vec<String>,
    /// A video stream (see stream.rs), not a file.
    stream: Option<Stream>,
    /// A stream's segments saved, of how many, in the current run.
    parts: Option<(u64, u64)>,
    note: Option<String>,
    /// Its virus scan and unpacking (see after.rs).
    after: Option<after::After>,
    /// Stops the scan or unpacking running for it.
    after_stop: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// That work's task, waited for when dm quits.
    after_task: Option<JoinHandle<()>>,
    /// A finished stream's other files (its sound, when kept apart), which move with it.
    also: Vec<PathBuf>,
    /// The folder to move to once it has stopped; moving now; why a move failed.
    move_to: Option<PathBuf>,
    moving: bool,
    move_error: Option<String>,
}

struct Tor {
    info_hash: String,
    magnet: Option<String>,
    meta: Option<Arc<Vec<u8>>>,
    /// The folder the user chose; the files go in `torrents::output_folder` of it.
    folder: PathBuf,
    name: String,
    single_file: bool,
    files: Vec<TFile>,
    only_files: Option<Vec<usize>>,
    trackers: Vec<String>,
    seed_ratio: f64,
    seed_time: Option<u64>,
    /// Time shared after finishing, and when that was last counted (while it shares).
    seeded_secs: f64,
    seed_mark: Option<Instant>,
    /// Over runs that have ended.
    uploaded: u64,
    /// In the current run; and by network.
    run_up: u64,
    run_up_nets: BTreeMap<String, u64>,
    seeding: bool,
    up_bps: f64,
    connected: usize,
    seen: usize,
    peers: Vec<PeerView>,
    file_done: Vec<u64>,
    /// The network of the current run.
    net: Option<String>,
    checking: bool,
    /// Check every file when it next starts (forget what fast resume noted).
    recheck: bool,
    /// Files that aren't of normal priority.
    priority: BTreeMap<usize, Priority>,
    /// The pieces it had at the last report.
    piece_map: Vec<u8>,
    piece_count: u32,
    /// Its own speed limits (beside those for all torrents).
    limits: SpeedLimits,
    /// Super-seeding while it has every piece.
    super_seed: bool,
    /// Networks its peers aren't reached over (by name; the torrents' own is always
    /// used).
    nets_off: Vec<String>,
}

impl Tor {
    fn new(info: &Info, folder: PathBuf, only_files: Option<Vec<usize>>, seed_ratio: f64, seed_time: Option<u64>) -> Self {
        Tor {
            info_hash: info.info_hash.clone(),
            magnet: info.magnet.clone(),
            meta: info.meta.clone().map(Arc::new),
            folder,
            name: info.name.clone().unwrap_or_else(|| info.info_hash.clone()),
            single_file: info.single_file,
            files: info.files.clone(),
            only_files,
            trackers: info.trackers.clone(),
            seed_ratio,
            seed_time,
            seeded_secs: 0.0,
            seed_mark: None,
            uploaded: 0,
            run_up: 0,
            run_up_nets: BTreeMap::new(),
            seeding: false,
            up_bps: 0.0,
            connected: 0,
            seen: 0,
            peers: Vec::new(),
            file_done: Vec::new(),
            net: None,
            checking: false,
            recheck: false,
            priority: BTreeMap::new(),
            piece_map: Vec::new(),
            piece_count: 0,
            limits: SpeedLimits::default(),
            super_seed: false,
            nets_off: Vec::new(),
        }
    }

    /// The files to download first, in order: high, normal, then low; by name in each.
    fn file_order(&self) -> Vec<usize> {
        let mut fs: Vec<&TFile> = self.files.iter().collect();
        fs.sort_by(|a, b| {
            let p = |f: &TFile| self.priority.get(&f.index).copied().unwrap_or_default();
            p(a).cmp(&p(b)).then_with(|| a.path.cmp(&b.path))
        });
        fs.into_iter().map(|f| f.index).collect()
    }

    /// The size of the files chosen.
    fn wanted_total(&self) -> u64 {
        self.files.iter().filter(|f| self.only_files.as_ref().is_none_or(|o| o.contains(&f.index))).map(|f| f.size).sum()
    }

    fn out_folder(&self) -> PathBuf {
        torrents::output_folder(&self.folder, &self.name, self.single_file)
    }

    fn uploaded(&self) -> u64 {
        self.uploaded + self.run_up
    }

    fn ratio(&self, total: Option<u64>) -> f64 {
        self.uploaded() as f64 / total.unwrap_or(0).max(1) as f64
    }

    /// Should still share (finished): its ratio not reached, nor its time limit.
    fn wants_seeding(&self, total: Option<u64>) -> bool {
        self.seed_ratio > 0.0
            && self.ratio(total) < self.seed_ratio
            && self.seed_time.is_none_or(|t| self.seeded_secs < t as f64)
    }

    /// Count the time shared up to now.
    fn count_seeding(&mut self, sharing: bool) {
        if let Some(m) = self.seed_mark.take() {
            self.seeded_secs += m.elapsed().as_secs_f64();
        }
        if sharing {
            self.seed_mark = Some(Instant::now());
        }
    }

    fn cleanup(&self, delete: bool) -> Cleanup {
        Cleanup::Torrent {
            hash: self.info_hash.clone(),
            delete: delete.then(|| (self.out_folder(), self.files.clone(), !self.single_file)),
        }
    }
}

impl Job {
    fn new(id: u64, url: String, mirrors: Vec<String>, sha256: Option<String>, out: PathBuf) -> Self {
        Job {
            id,
            url,
            mirrors,
            sha256,
            out,
            state: State::Queued,
            error: None,
            total: None,
            done: 0,
            nets: Vec::new(),
            finished: None,
            run: 0,
            task: None,
            stopping: false,
            seen: HashMap::new(),
            seen_servers: HashMap::new(),
            counting: 0,
            ended: None,
            added: now_secs(),
            completed: None,
            active_secs: 0.0,
            net_bytes: BTreeMap::new(),
            server_bytes: BTreeMap::new(),
            run_started: None,
            run_urls: Vec::new(),
            links: Vec::new(),
            t: None,
            headers: Vec::new(),
            tries: 0,
            retry: None,
            run_from: 0,
            limit: None,
            limiter: Arc::new(RateLimit::new(0)),
            moved_from: None,
            tags: Vec::new(),
            stream: None,
            parts: None,
            note: None,
            after: None,
            after_stop: None,
            after_task: None,
            also: Vec::new(),
            move_to: None,
            moving: false,
            move_error: None,
        }
    }

    /// Fold the current run's counts into the totals (it has ended or is ending).
    fn end_run(&mut self) {
        if self.run_started.is_some() {
            self.ended = Some(EndedRun {
                run: self.counting,
                nets: self.seen.clone(),
                servers: self.seen_servers.clone(),
                urls: self.run_urls.clone(),
            });
        }
        if let Some(t) = self.run_started.take() {
            self.active_secs += t.elapsed().as_secs_f64();
        }
        for (n, b) in self.seen.drain() {
            *self.net_bytes.entry(n).or_insert(0) += b;
        }
        for (u, b) in self.seen_servers.drain() {
            *self.server_bytes.entry(u).or_insert(0) += b;
        }
        self.links.iter_mut().for_each(|l| {
            l.bps = 0.0;
            l.connections = 0;
        });
        if let Some(t) = &mut self.t {
            t.count_seeding(false);
            t.uploaded += std::mem::take(&mut t.run_up);
            t.run_up_nets.clear();
            t.up_bps = 0.0;
            t.connected = 0;
            t.peers.clear();
            t.checking = false;
        }
    }

    /// A stopped run's last report: add what it carried since its last counted one.
    /// Whether it counted anything.
    fn count_late(&mut self, run: u64, p: &Progress, used: &mut BTreeMap<String, u64>) -> bool {
        let Some(e) = self.ended.as_mut().filter(|e| e.run == run) else { return false };
        let mut any = false;
        for n in per_network(&p.links) {
            let seen = e.nets.entry(n.name.clone()).or_insert(0);
            let more = n.bytes.saturating_sub(*seen);
            *seen = (*seen).max(n.bytes);
            *self.net_bytes.entry(n.name.clone()).or_insert(0) += more;
            *used.entry(n.name).or_insert(0) += more;
            any |= more > 0;
        }
        for (i, u) in e.urls.iter().enumerate() {
            let b: u64 = p.links.iter().filter(|l| l.source == i).map(|l| l.bytes).sum();
            let seen = e.servers.entry(u.clone()).or_insert(0);
            *self.server_bytes.entry(u.clone()).or_insert(0) += b.saturating_sub(*seen);
            *seen = (*seen).max(b);
        }
        any
    }

    /// Count a run's per-network bytes so far into its totals and the networks' use.
    fn count_nets(&mut self, used: &mut BTreeMap<String, u64>) {
        for n in &self.nets {
            let seen = self.seen.entry(n.name.clone()).or_insert(0);
            *used.entry(n.name.clone()).or_insert(0) += n.bytes.saturating_sub(*seen);
            *seen = (*seen).max(n.bytes);
        }
    }

    fn torrent_view(&self) -> Option<TorrentView> {
        let t = self.t.as_ref()?;
        let running = self.task.is_some();
        Some(TorrentView {
            info_hash: t.info_hash.clone(),
            up_bps: if running { t.up_bps } else { 0.0 },
            uploaded: t.uploaded(),
            ratio: t.ratio(self.total),
            seeding: t.seeding && running,
            seed_ratio: t.seed_ratio,
            seed_time: t.seed_time,
            seeded_secs: t.seeded_secs + t.seed_mark.map_or(0.0, |m| m.elapsed().as_secs_f64()),
            peers: PeerCount { connected: t.connected, seen: t.seen },
            peer_list: t.peers.clone(),
            files: t
                .files
                .iter()
                .map(|f| FileView {
                    index: f.index,
                    path: f.path.clone(),
                    size: f.size,
                    done: t.file_done.get(f.index).copied().unwrap_or(if self.state == State::Done { f.size } else { 0 }),
                    wanted: t.only_files.as_ref().is_none_or(|o| o.contains(&f.index)),
                    priority: t.priority.get(&f.index).copied().unwrap_or_default(),
                })
                .collect(),
            trackers: t
                .trackers
                .iter()
                .map(|u| TrackerView {
                    url: u.clone(),
                    status: if running { "in use".into() } else { String::new() },
                })
                .collect(),
            pieces: t.piece_map.clone(),
            piece_count: t.piece_count,
            network: t.net.clone().filter(|_| running),
            checking: t.checking && running,
            limits: t.limits,
            super_seed: t.super_seed,
            nets_off: t.nets_off.clone(),
        })
    }

    fn active_secs(&self) -> f64 {
        self.active_secs + self.run_started.map_or(0.0, |t| t.elapsed().as_secs_f64())
    }

    /// Per network, over every run.
    fn nets_total(&self) -> Vec<NetLive> {
        let mut out: Vec<NetLive> = self.nets.clone();
        for n in &mut out {
            n.bytes = n.bytes.max(self.seen.get(&n.name).copied().unwrap_or(0)) + self.net_bytes.get(&n.name).copied().unwrap_or(0);
        }
        for (name, b) in &self.net_bytes {
            if !out.iter().any(|n| &n.name == name) {
                out.push(NetLive { name: name.clone(), bps: 0.0, connections: 0, bytes: *b, note: None });
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    fn sources(&self) -> Vec<SourceView> {
        let running = self.state == State::Running;
        let urls: Vec<&String> = std::iter::once(&self.url).chain(&self.mirrors).collect();
        urls.iter()
            .map(|&u| {
                let idx = self.run_urls.iter().position(|r| r == u);
                let mine: Vec<&LinkProgress> = self.links.iter().filter(|l| Some(l.source) == idx).collect();
                let live = |f: fn(&LinkProgress) -> bool| running && !mine.is_empty() && mine.iter().all(|l| f(l));
                let dropped = !mine.is_empty() && mine.iter().all(|l| l.disabled.is_some());
                let (state, note) = if dropped {
                    ("dropped", mine[0].disabled.clone())
                } else if live(|l| l.parked) {
                    ("parked", Some("far slower than another server on the same network".into()))
                } else if running && mine.iter().any(|l| l.started && l.disabled.is_none()) {
                    ("active", mine.iter().any(|l| l.throttled).then(|| "asked to slow down (rate-limited)".to_string()))
                } else if running && idx.is_some() {
                    ("starting", None)
                } else {
                    ("idle", None)
                };
                let networks = mine
                    .iter()
                    .filter(|l| l.disabled.is_none())
                    .map(|l| SourceNet { name: l.name.clone(), bps: if running { l.bps } else { 0.0 }, connections: if running { l.connections } else { 0 } })
                    .collect::<Vec<_>>();
                SourceView {
                    url: u.clone(),
                    server: server_of(u),
                    primary: *u == self.url,
                    bps: networks.iter().map(|n| n.bps).sum(),
                    connections: networks.iter().map(|n| n.connections).sum(),
                    bytes: self.server_bytes.get(u).copied().unwrap_or(0) + self.seen_servers.get(u).copied().unwrap_or(0),
                    state,
                    note,
                    networks,
                }
            })
            .collect()
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// "host" (plus ":port" if given) of a URL.
fn server_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split(['/', '?', '#']).next().unwrap_or(rest).to_string()
}

pub use dm_core::naming::category;

struct Inner {
    jobs: Vec<Job>,
    next_id: u64,
    off: BTreeSet<String>,
    max_active: usize,
    used: BTreeMap<String, u64>,
    networks: Option<(Instant, Vec<LinkInfo>)>,
    saved_at: Instant,
    groups: Option<Vec<MirrorGroup>>,
    lookup_network: Option<String>,
    /// The network torrents run on now.
    tnet: Option<Net>,
    /// Links caught in the browser, by token, waiting for the user to add them: the
    /// URL and the browser's headers for it. Only the newest few are kept.
    caught: BTreeMap<u64, (String, Vec<(String, String)>)>,
    next_caught: u64,
    /// Show the add dialog for links caught in the browser (else they start at once).
    browser_ask: bool,
    /// The window's close button hides it (dm keeps running in the tray).
    close_to_tray: bool,
    /// Data caps by network name.
    caps: BTreeMap<String, Cap>,
    schedule: Schedule,
    /// Whether the schedule let downloads run when last checked.
    sched_open: bool,
    when_done: WhenDone,
    torrent_limits: SpeedLimits,
    encryption: DmEncryption,
    torrent_metered: bool,
    /// The other networks torrents' peers are reached over now (see `torrent_paths`).
    tpaths: Vec<DmPath>,
    slow: slow::SavedSlow,
    /// Whether slow mode's set times held when last checked.
    slow_in: bool,
    listen: Listen,
    seed_default: SeedRule,
    watch: Option<PathBuf>,
    watch_error: Option<String>,
    /// The size and time of each .torrent file there at the last look.
    watch_seen: BTreeMap<PathBuf, (u64, Option<std::time::SystemTime>)>,
    feeds: feeds::Feeds,
    /// Torrent search sources.
    sources: Vec<search::Source>,
    /// The port the torrent session listens on, while there is one.
    listening: Option<u16>,
    forwarded: Option<String>,
    web_limit: Option<u32>,
    /// The chosen download folder (None: the system's).
    folder: Option<PathBuf>,
    by_category: bool,
    /// System notifications when downloads finish or fail.
    notify: bool,
    /// The interface's language: a code, or "" for the system's.
    language: String,
    /// The languages the page's browser says the user reads (where the system doesn't say).
    page_languages: Vec<String>,
    /// Scanning and unpacking finished downloads (see after.rs).
    after: AfterSettings,
    /// Offer links to files copied elsewhere.
    clipboard: bool,
    proxy: Option<ProxySet>,
    proxy_pass: Option<String>,
    /// Networks that don't use the proxy.
    proxy_skip: BTreeSet<String>,
    /// Site logins, by host.
    logins: BTreeMap<String, Login>,
    /// Remote control's settings and logins.
    remote: remote::Remote,
    /// The IP block list for torrents.
    block: blocklist::Block,
    /// Downloads removed from the list (see listio.rs), the oldest first.
    history: Vec<listio::Removed>,
}

impl Inner {
    /// The Authorization header for `url`'s site, if dm has a login for it. Only for
    /// that URL (Options::headers never go to mirrors; reqwest drops it when a redirect
    /// leaves the host).
    fn login_header(&self, url: &str) -> Option<(String, String)> {
        login_header(&self.logins, url)
    }

    /// `headers` for `url`, with the site's login unless they already carry one.
    fn with_login(&self, mut headers: Vec<(String, String)>, url: &str) -> Vec<(String, String)> {
        if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            && let Some(h) = self.login_header(url)
        {
            headers.push(h);
        }
        headers
    }

    /// The link for downloading over network `n`: through the proxy unless `n` skips it,
    /// and metered if it is ([`metered`]). Every link dm makes comes from here, so
    /// lookups use the proxy too.
    fn link(&self, n: &LinkInfo) -> Option<Link> {
        let l = n.link()?.metered(metered(n));
        Some(match &self.proxy {
            Some(p) if !self.proxy_skip.contains(&n.name) => l.via_proxy(p.url(self.proxy_pass.as_deref())),
            _ => l,
        })
    }

    /// Network `name` has used up its data cap for now.
    fn capped(&self, name: &str) -> bool {
        self.caps.get(name).is_some_and(Cap::reached)
    }
}

/// Caught links waiting for the user beyond this many are forgotten, oldest first.
const MAX_CAUGHT: usize = 32;

/// What happens once a stopped run has really ended.
enum AfterStop {
    /// Paused: nothing more.
    Nothing,
    /// Start again (e.g. with a different set of networks).
    Restart,
    /// Taken off the list.
    Remove(Cleanup),
}

enum Cleanup {
    /// A web download's partial file and journal.
    Http(PathBuf),
    /// Take a torrent out of the session; with `delete`, also its files (the folder they
    /// go in, the files, whether that folder is the torrent's own).
    Torrent { hash: String, delete: Option<(PathBuf, Vec<TFile>, bool)> },
}

/// What a running torrent does after reporting.
enum Next {
    Go,
    /// Finished and done sharing: pause it in the session and end the run.
    Stop,
    /// The run was stopped or replaced.
    Gone,
}

pub struct Manager {
    inner: Mutex<Inner>,
    rt: Handle,
    discover: Discover,
    store: Option<PathBuf>,
    folder: PathBuf,
    /// Engine settings every download starts from.
    base: Options,
    me: Weak<Manager>,
    torrent_opts: Mutex<TorrentOptions>,
    /// The BitTorrent session and the network it is bound to (made when first needed,
    /// replaced when torrents move to another network).
    swarm: tokio::sync::Mutex<Option<(Net, Arc<Session>)>>,
    /// The session's port forwarded by PCP or NAT-PMP, while it runs.
    forward: Mutex<Option<crate::natpmp::Forward>>,
    /// The time for data caps and the schedule, if set (tests); else the local time.
    now: Mutex<Option<NaiveDateTime>>,
    /// Called (on the runtime) when the queue is done and `when_done` says to do something.
    on_done: Mutex<Option<DoneFn>>,
    /// [`RETRY_WAITS`], shorter in tests.
    retry_waits: Mutex<Vec<Duration>>,
    /// Told when a download finishes or fails, if notifications are on.
    on_notice: Mutex<Option<NoticeFn>>,
    /// The limit all web downloads share.
    web_limiter: Arc<RateLimit>,
    /// Held while feeds are checked or an entry is added: one feed at a time.
    feed_lock: tokio::sync::Mutex<()>,
    /// The torrent being made, if one is.
    making: Mutex<Option<create::Making>>,
    /// The adapters' counters, for caps.
    counters: Mutex<Counters>,
    /// Caps are metered every second (tests meter by hand).
    metering: std::sync::atomic::AtomicBool,
}

impl Manager {
    /// `store`: file the queue is kept in across restarts. Downloads that were running
    /// or waiting when the app closed come back paused, so nothing uses data (perhaps
    /// mobile data) until the user says so.
    pub fn new(rt: Handle, discover: Discover, store: Option<PathBuf>, folder: PathBuf, base: Options) -> Arc<Self> {
        // Ask the system's store for the sealing key (making one if it has none) on a
        // thread of its own, so saving never waits for the store. Opening what the queue
        // kept, below, waits for the store's answer (Linux and macOS; at once elsewhere).
        std::thread::spawn(crate::secret::prepare);
        let saved: Saved = store
            .as_deref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let web_limit = saved.web_limit.filter(|&v| v >= MIN_WEB_LIMIT);
        let jobs: Vec<Job> = saved
            .jobs
            .into_iter()
            .map(|s| Job {
                state: match s.state {
                    State::Running | State::Queued => State::Paused,
                    st => st,
                },
                error: s.error,
                total: s.total,
                done: s.done,
                finished: s.finished,
                added: s.added,
                completed: s.completed,
                active_secs: s.active_secs,
                net_bytes: s.net_bytes,
                server_bytes: s.server_bytes,
                t: s.torrent.map(|st| Tor {
                    meta: st.meta_file.as_deref().and_then(|p| std::fs::read(p).ok()).map(Arc::new),
                    magnet: st.magnet,
                    folder: st.folder,
                    name: st.name,
                    single_file: st.single_file,
                    files: st.files,
                    only_files: st.only_files,
                    trackers: st.trackers,
                    seed_ratio: st.seed_ratio,
                    seed_time: st.seed_time,
                    seeded_secs: st.seeded_secs,
                    priority: st.priority,
                    limits: st.limits,
                    super_seed: st.super_seed,
                    nets_off: st.nets_off,
                    uploaded: st.uploaded,
                    ..Tor::new(
                        &Info {
                            name: None,
                            info_hash: st.info_hash,
                            total: None,
                            files: Vec::new(),
                            trackers: Vec::new(),
                            single_file: false,
                            meta: None,
                            magnet: None,
                        },
                        PathBuf::new(),
                        None,
                        0.0,
                        None,
                    )
                }),
                headers: {
                    // Sealed cookies that no longer open (another user or machine) are
                    // dropped: the download goes on without them.
                    let mut h = s.headers;
                    if let Some(plain) = s.sealed.as_deref().and_then(crate::secret::unseal)
                        && let Ok(secret) = serde_json::from_slice::<Vec<(String, String)>>(&plain)
                    {
                        h.extend(secret);
                    }
                    h
                },
                limit: s.limit,
                moved_from: s.moved_from,
                tags: s.tags,
                stream: s.stream,
                note: s.note,
                also: s.also,
                after: s.after.map(|a| a.interrupted(&s.out)),
                after_stop: None,
                after_task: None,
                limiter: Arc::new(RateLimit::new(s.limit.unwrap_or(0).into())),
                ..Job::new(s.id, s.url, s.mirrors, s.sha256, s.out)
            })
            .collect();
        let next_id = jobs.iter().map(|j| j.id + 1).max().unwrap_or(1);
        let now = chrono::Local::now().naive_local();
        let today = now.date();
        let schedule = saved.schedule.check().unwrap_or_default();
        let mut slow = saved.slow.checked();
        let slow_in = slow.in_window(now);
        if slow.schedule.on {
            // Times may have opened or closed while dm was off.
            slow.on = slow_in;
        }
        let caps = saved
            .caps
            .into_iter()
            .filter_map(|(name, s)| {
                let period = s.period.check().ok()?;
                let mut c = Cap::new(s.limit, period, s.key, s.used, base.chunk_size);
                c.budget.set_overhead(s.overhead.min(crate::caps::OVERHEAD_MAX));
                // A new day or month may have begun while dm was closed.
                c.roll(today);
                Some((name, c))
            })
            .collect();
        let m = Arc::new_cyclic(|me| Manager {
            inner: Mutex::new(Inner {
                jobs,
                next_id,
                off: saved.off,
                max_active: saved.max_active.clamp(1, MAX_ACTIVE),
                used: saved.used,
                networks: None,
                saved_at: Instant::now(),
                groups: saved.groups,
                lookup_network: saved.lookup_network,
                tnet: None,
                caught: BTreeMap::new(),
                next_caught: 1,
                browser_ask: saved.browser_ask.unwrap_or(true),
                close_to_tray: saved.close_to_tray.unwrap_or(true),
                caps,
                schedule,
                sched_open: schedule.open(now),
                when_done: WhenDone::Nothing,
                torrent_limits: saved.torrent_limits.check().unwrap_or_default(),
                encryption: saved.encryption.unwrap_or(DmEncryption::Allow),
                torrent_metered: saved.torrent_metered,
                tpaths: Vec::new(),
                slow,
                slow_in,
                listen: saved.listen,
                seed_default: saved.seed_default.check().unwrap_or_default(),
                watch: saved.watch,
                watch_error: None,
                watch_seen: BTreeMap::new(),
                feeds: feeds::Feeds::load(saved.feeds),
                sources: search::load(saved.search_sources),
                listening: None,
                forwarded: None,
                web_limit,
                folder: saved.folder,
                by_category: saved.by_category,
                notify: saved.notify.unwrap_or(true),
                language: saved.language,
                page_languages: Vec::new(),
                after: saved.after.unwrap_or_default(),
                clipboard: saved.clipboard.unwrap_or(true),
                proxy: saved.proxy,
                proxy_pass: saved
                    .proxy_pass
                    .as_deref()
                    .and_then(crate::secret::unseal)
                    .and_then(|b| String::from_utf8(b).ok()),
                proxy_skip: saved.proxy_skip,
                logins: saved
                    .logins
                    .into_iter()
                    .filter_map(|l| {
                        let pass = String::from_utf8(crate::secret::unseal(&l.sealed)?).ok()?;
                        Some((l.site, Login { user: l.user, pass }))
                    })
                    .collect(),
                remote: remote::Remote::load(saved.remote),
                block: blocklist::Block::load(saved.blocklist, saved.blocklist_updated),
                history: listio::load_history(store.as_deref()),
            }),
            rt,
            discover,
            store,
            folder,
            base,
            me: me.clone(),
            torrent_opts: Mutex::new(TorrentOptions::default()),
            swarm: tokio::sync::Mutex::new(None),
            forward: Mutex::new(None),
            now: Mutex::new(None),
            on_done: Mutex::new(None),
            retry_waits: Mutex::new(RETRY_WAITS.to_vec()),
            on_notice: Mutex::new(None),
            web_limiter: Arc::new(RateLimit::new(web_limit.unwrap_or(0).into())),
            feed_lock: tokio::sync::Mutex::new(()),
            making: Mutex::new(None),
            counters: Mutex::new(Arc::new(dm_core::adapter_counters)),
            metering: std::sync::atomic::AtomicBool::new(true),
        });
        m.web_limiter.set_rate(Self::web_rate(&m.lock()));
        // Caps that start again each day or month, and the schedule opening or closing,
        // are noticed within a few seconds, window open or not.
        let weak = Arc::downgrade(&m);
        m.rt.spawn(async move {
            let mut every = tokio::time::interval(TICK_EVERY);
            every.tick().await;
            loop {
                every.tick().await;
                match weak.upgrade() {
                    Some(m) => {
                        m.check_caps();
                        m.check_schedule();
                        m.check_slow();
                    }
                    None => break,
                }
            }
        });
        let weak = Arc::downgrade(&m);
        m.rt.spawn(async move {
            let mut every = tokio::time::interval(METER_EVERY);
            loop {
                every.tick().await;
                match weak.upgrade() {
                    Some(m) if m.metering.load(std::sync::atomic::Ordering::Relaxed) => m.meter_caps(),
                    Some(_) => {}
                    None => break,
                }
            }
        });
        let weak = Arc::downgrade(&m);
        m.rt.spawn(async move {
            let mut every = tokio::time::interval(WATCH_EVERY);
            loop {
                every.tick().await;
                match weak.upgrade() {
                    Some(m) => m.check_watch(),
                    None => break,
                }
            }
        });
        let weak = Arc::downgrade(&m);
        m.rt.spawn(async move {
            let mut every = tokio::time::interval(feeds::FEED_TICK);
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                every.tick().await;
                match weak.upgrade() {
                    Some(m) => {
                        m.check_feeds().await;
                        m.check_blocklist().await;
                    }
                    None => break,
                }
            }
        });
        m
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queue a download. Returns its id, or why it can't be added.
    pub fn add(&self, d: NewDownload) -> Result<u64, String> {
        let url = d.url.trim().to_string();
        let name = dm_core::naming::download_file_name(&url).ok_or("The address must start with http://, https://, ftp:// or sftp://")?;
        let name = d.file_name.as_deref().and_then(dm_core::naming::safe_file_name).unwrap_or(name);
        // FTP and SFTP: no mirrors, no streams, and the login kept apart.
        let scheme = url.split_once("://").map(|(s, _)| s.to_ascii_lowercase()).unwrap_or_default();
        let ftp = scheme == "ftp" || scheme == "sftp";
        if ftp && !d.mirrors.iter().all(|m| m.trim().is_empty()) {
            return Err("Mirrors work for web (http, https) addresses only".into());
        }
        // A login in the address is kept apart, sealed like a browser's cookies: not in
        // the address dm shows and saves.
        let (url, login) = if ftp { split_login(&url) } else { (url, None) };
        let is_stream = !ftp && (d.stream || d.quality.is_some() || d.audio.is_some() || dm_core::stream::is_stream_url(&url));
        // A stream's file is a video: named so (its real extension, .ts or .mp4, is set
        // when it's joined), so it goes where videos go.
        let name = match name.rsplit_once('.') {
            Some((stem, ext)) if is_stream && ["m3u8", "m3u", "mpd"].iter().any(|e| ext.eq_ignore_ascii_case(e)) => format!("{stem}.mp4"),
            _ => name,
        };
        if is_stream && (!d.mirrors.iter().all(|m| m.trim().is_empty()) || d.sha256.as_deref().is_some_and(|s| !s.trim().is_empty())) {
            return Err("Mirrors and checksums don't apply to video streams".into());
        }
        let mut mirrors = Vec::new();
        for m in d.mirrors.iter().map(|m| m.trim()).filter(|m| !m.is_empty()) {
            dm_core::naming::file_name_from_url(m).ok_or(format!("Mirror {m:?} must start with http:// or https://"))?;
            if m != url && !mirrors.iter().any(|x: &String| x == m) {
                mirrors.push(m.to_string());
            }
        }
        let sha256 = match d.sha256.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(s) if s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit()) => Some(s.to_ascii_lowercase()),
            Some(_) => return Err("SHA-256 must be 64 hexadecimal characters".into()),
        };
        let audio = d.audio.as_deref().map(str::trim).filter(|a| !a.is_empty()).map(String::from);
        if audio.as_ref().is_some_and(|a| a.len() > 35 || !a.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')) {
            return Err("A language is a tag such as en or pt-BR".into());
        }
        let mut g = self.lock();
        let folder = match d.folder.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(f) => PathBuf::from(f),
            None => self.folder_for(&g, &name),
        };
        std::fs::create_dir_all(&folder).map_err(|e| format!("Can't use folder {}: {e}", folder.display()))?;
        let out =
            dm_core::naming::free_path_avoiding(&folder.join(name), |p| g.jobs.iter().any(|j| j.out == p));
        let id = g.next_id;
        g.next_id += 1;
        // The browser's headers belong to the link it caught: not to another one typed
        // into the same dialog.
        let headers = d.browser.and_then(|t| g.caught.remove(&t)).filter(|(u, _)| *u == url).map(|(_, h)| h);
        let stream = is_stream.then_some(Stream { quality: d.quality, audio });
        let mut j = Job::new(id, url, mirrors, sha256, out);
        j.headers = headers.unwrap_or_default();
        j.headers.extend(login);
        j.stream = stream;
        if d.paused {
            j.state = State::Paused;
        }
        g.jobs.push(j);
        self.pump(&mut g);
        self.save(&mut g);
        Ok(id)
    }

    pub fn pause(&self, id: u64) {
        let mut g = self.lock();
        let Some(i) = g.jobs.iter().position(|j| j.id == id) else { return };
        match g.jobs[i].state {
            State::Running => {
                g.jobs[i].state = State::Paused;
                self.stop(&mut g.jobs[i], AfterStop::Nothing);
            }
            State::Queued => g.jobs[i].state = State::Paused,
            State::Failed if g.jobs[i].retry.is_some() => {
                g.jobs[i].state = State::Paused;
                g.jobs[i].retry = None;
            }
            // A finished torrent that is sharing: stop sharing.
            State::Done if g.jobs[i].task.is_some() => {
                if let Some(t) = &mut g.jobs[i].t {
                    t.seeding = false;
                }
                self.stop(&mut g.jobs[i], AfterStop::Nothing);
            }
            _ => return,
        }
        self.pump(&mut g);
        self.save(&mut g);
    }

    /// Resume a paused download, or retry a failed one (from where it got to).
    pub fn resume(&self, id: u64) {
        let mut g = self.lock();
        let Some(j) = g.jobs.iter_mut().find(|j| j.id == id) else { return };
        // A finished torrent below its ratio shares again.
        let reseed = j.state == State::Done && j.task.is_none() && j.t.as_ref().is_some_and(|t| t.wants_seeding(j.total));
        if matches!(j.state, State::Paused | State::Failed) || reseed {
            j.state = State::Queued;
            j.error = None;
            j.retry = None;
            j.tries = 0;
            self.pump(&mut g);
            self.save(&mut g);
        }
    }

    pub fn pause_all(&self) {
        let ids: Vec<u64> =
            self.lock().jobs.iter().filter(|j| matches!(j.state, State::Running | State::Queued)).map(|j| j.id).collect();
        ids.into_iter().for_each(|id| self.pause(id));
    }

    pub fn resume_all(&self) {
        let ids: Vec<u64> = self.lock().jobs.iter().filter(|j| j.state == State::Paused).map(|j| j.id).collect();
        ids.into_iter().for_each(|id| self.resume(id));
    }

    /// Take a download off the list. An unfinished one's partial files are deleted; a
    /// finished file is kept.
    pub fn remove(&self, id: u64) {
        let mut g = self.lock();
        let Some(i) = g.jobs.iter().position(|j| j.id == id) else { return };
        if g.jobs[i].moving || g.jobs[i].move_to.is_some() {
            // Not while its files move: they would be half in each place.
            return;
        }
        let mut job = g.jobs.remove(i);
        if let Some(s) = &job.after_stop {
            s.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.remember_removed(&mut g, &[&job]);
        if let Some(t) = &job.t {
            // An unfinished torrent's files go; a finished one's stay.
            let c = t.cleanup(job.state != State::Done);
            self.stop(&mut job, AfterStop::Remove(c));
        } else if job.state != State::Done {
            let out = job.out.clone();
            if job.task.is_some() || job.stopping {
                self.stop(&mut job, AfterStop::Remove(Cleanup::Http(out)));
            } else {
                delete_partial(&out);
            }
        }
        self.pump(&mut g);
        self.save(&mut g);
    }

    /// Add servers to a download. A running one restarts on the new set at once,
    /// resuming from its journal.
    pub fn add_mirrors(&self, id: u64, urls: &[String]) -> Result<(), String> {
        let mut g = self.lock();
        let j = g.jobs.iter_mut().find(|j| j.id == id).ok_or("No such download")?;
        let mut added = false;
        for u in urls.iter().map(|u| u.trim()).filter(|u| !u.is_empty()) {
            dm_core::naming::file_name_from_url(u).ok_or(format!("{u:?} must start with http:// or https://"))?;
            if u != j.url && !j.mirrors.iter().any(|m| m == u) {
                j.mirrors.push(u.to_string());
                added = true;
            }
        }
        if added {
            self.restart_if_running(&mut g, id);
            self.save(&mut g);
        }
        Ok(())
    }

    /// Stop using a mirror (not the URL asked for: that one defines the file).
    pub fn remove_mirror(&self, id: u64, url: &str) {
        let mut g = self.lock();
        let Some(j) = g.jobs.iter_mut().find(|j| j.id == id) else { return };
        let before = j.mirrors.len();
        j.mirrors.retain(|m| m != url);
        if j.mirrors.len() != before {
            self.restart_if_running(&mut g, id);
            self.save(&mut g);
        }
    }

    fn restart_if_running(&self, g: &mut Inner, id: u64) {
        if let Some(j) = g.jobs.iter_mut().find(|j| j.id == id && j.state == State::Running) {
            j.state = State::Queued;
            self.stop(j, AfterStop::Restart);
        }
        self.pump(g);
    }

    pub fn groups(&self) -> Vec<MirrorGroup> {
        self.lock().groups.clone().unwrap_or_else(dm_core::mirrors::default_groups)
    }

    /// Replace the mirror groups; an empty list brings back dm's own.
    pub fn set_groups(&self, groups: Vec<MirrorGroup>) -> Result<(), String> {
        let mut clean = Vec::new();
        for g in groups {
            let mut bases = Vec::new();
            for b in g.bases.iter().map(|b| b.trim()).filter(|b| !b.is_empty()) {
                if !(b.starts_with("http://") || b.starts_with("https://")) {
                    return Err(format!("{b:?} must start with http:// or https://"));
                }
                let b = if b.ends_with('/') { b.to_string() } else { format!("{b}/") };
                if !bases.contains(&b) {
                    bases.push(b);
                }
            }
            if bases.len() >= 2 {
                clean.push(MirrorGroup { name: g.name.trim().to_string(), bases });
            }
        }
        let mut g = self.lock();
        g.groups = (!clean.is_empty()).then_some(clean);
        self.save(&mut g);
        Ok(())
    }

    /// Choose the network mirror lookups and tests go over (None = automatic).
    pub fn set_lookup_network(&self, name: Option<String>) {
        let mut g = self.lock();
        g.lookup_network = name.filter(|n| !n.is_empty());
        self.save(&mut g);
    }

    /// The network for lookups: the one chosen, else the best turned-on one by
    /// [`lookup_pick`]. Lookups are bound to it, so they never fall onto the default
    /// route (which may be the phone).
    fn lookup_link(&self, g: &mut Inner) -> Option<Link> {
        let nets = self.networks(g);
        let ok: Vec<&LinkInfo> =
            nets.iter().filter(|n| n.usable && !g.off.contains(&n.name) && !g.capped(&n.name)).collect();
        if let Some(want) = &g.lookup_network {
            return ok.iter().find(|n| &n.name == want).and_then(|n| g.link(n));
        }
        lookup_pick(&ok).and_then(|n| g.link(n))
    }

    /// Look for mirrors and a published checksum of `url`.
    pub async fn find_mirrors(&self, url: &str, browser: Option<u64>) -> Result<(String, Found), String> {
        let url = url.trim();
        dm_core::naming::file_name_from_url(url).ok_or("The address must start with http:// or https://")?;
        let (link, groups, headers) = {
            let mut g = self.lock();
            let link = self.lookup_link(&mut g).ok_or("No network is turned on and connected")?;
            (link, g.groups.clone().unwrap_or_else(dm_core::mirrors::default_groups), self.caught_headers(&g, browser, url))
        };
        let found = dm_core::mirrors::find_with(url, &link, &groups, &headers).await;
        Ok((link.name, found))
    }

    /// The links of a web page (the site grabber), and with `deeper` the files of the
    /// pages it links to on the same site: read over the lookup network, with the
    /// site's login if dm has one.
    pub async fn grab_page(&self, url: &str, deeper: bool) -> Result<(String, dm_core::grab::Grabbed), String> {
        let url = url.trim();
        let (link, headers) = {
            let mut g = self.lock();
            let link = self.lookup_link(&mut g).ok_or("No network is turned on and connected")?;
            (link, g.login_header(url).into_iter().collect::<Vec<_>>())
        };
        let found = dm_core::grab::grab(url, &link, &headers, deeper).await.map_err(|e| e.to_string())?;
        Ok((link.name, found))
    }

    /// Try each server: does it have the file (at `size` bytes, if given), how fast?
    /// Each test fetches up to 256 KiB. A caught link's browser headers go to that
    /// link only.
    pub async fn test_mirrors(
        &self,
        urls: &[String],
        size: Option<u64>,
        browser: Option<u64>,
    ) -> Result<(String, Vec<Tested>), String> {
        let (link, with) = {
            let mut g = self.lock();
            let link = self.lookup_link(&mut g).ok_or("No network is turned on and connected")?;
            let with: Vec<Vec<(String, String)>> = urls.iter().map(|u| self.caught_headers(&g, browser, u)).collect();
            (link, with)
        };
        let tests = urls.iter().zip(&with).map(|(u, h)| dm_core::mirrors::test_with(u, &link, size, h));
        Ok((link.name.clone(), futures_util::future::join_all(tests).await))
    }

    /// The browser's headers for `url`, if it is the link caught under `token`.
    /// With the site's login, if dm has one.
    fn caught_headers(&self, g: &Inner, token: Option<u64>, url: &str) -> Vec<(String, String)> {
        let caught = token
            .and_then(|t| g.caught.get(&t))
            .filter(|(u, _)| u == url.trim())
            .map(|(_, h)| h.clone())
            .unwrap_or_default();
        g.with_login(caught, url)
    }

    /// Keep a link the browser caught, with its headers, until the user adds it.
    /// Returns what the add dialog shows (with a token, not the headers).
    pub fn catch(&self, c: &dm_host::Caught) -> Result<CaughtView, String> {
        let url = c.url.trim().to_string();
        dm_core::naming::file_name_from_url(&url).ok_or("Only http:// and https:// links can be downloaded")?;
        let headers = browser_headers(c);
        let mut g = self.lock();
        let token = g.next_caught;
        g.next_caught += 1;
        let cookies = headers.iter().any(|(k, _)| secret_header(k));
        g.caught.insert(token, (url.clone(), headers));
        while g.caught.len() > MAX_CAUGHT {
            g.caught.pop_first();
        }
        Ok(CaughtView {
            token,
            url,
            file_name: c.file_name.as_deref().and_then(dm_core::naming::safe_file_name),
            referrer: c.referrer.clone(),
            size: c.size.filter(|&s| s > 0),
            mime: c.mime.clone(),
            cookies,
        })
    }

    pub fn browser_ask(&self) -> bool {
        self.lock().browser_ask
    }

    pub fn close_to_tray(&self) -> bool {
        self.lock().close_to_tray
    }

    pub fn set_browser_ask(&self, on: bool) {
        let mut g = self.lock();
        g.browser_ask = on;
        self.save(&mut g);
    }

    pub fn set_close_to_tray(&self, on: bool) {
        let mut g = self.lock();
        g.close_to_tray = on;
        self.save(&mut g);
    }

    /// (downloads running, total download speed in bits/s), for the tray's tooltip.
    pub fn activity(&self) -> (usize, f64) {
        let g = self.lock();
        let running: Vec<&Job> = g.jobs.iter().filter(|j| j.state == State::Running).collect();
        (running.len(), running.iter().flat_map(|j| j.nets.iter()).map(|n| n.bps).sum())
    }

    /// Clear finished downloads from the list (their files stay).
    pub fn clear_done(&self) {
        let mut g = self.lock();
        let (done, keep): (Vec<Job>, Vec<Job>) = std::mem::take(&mut g.jobs).into_iter().partition(|j| j.state == State::Done);
        g.jobs = keep;
        self.remember_removed(&mut g, &done.iter().collect::<Vec<_>>());
        for mut j in done {
            if let Some(s) = &j.after_stop {
                s.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            if let Some(t) = &j.t {
                let c = t.cleanup(false);
                self.stop(&mut j, AfterStop::Remove(c));
            }
        }
        self.save(&mut g);
    }

    /// Turn a network on or off for downloads. Running downloads restart at once on the
    /// new set of networks, resuming from their journal.
    pub fn set_network(&self, name: &str, on: bool) {
        let mut g = self.lock();
        let changed = if on { g.off.remove(name) } else { g.off.insert(name.to_string()) };
        if !changed {
            return;
        }
        // Torrents move only if their network changes (pump sees to that).
        for j in g.jobs.iter_mut().filter(|j| j.state == State::Running && j.t.is_none()) {
            j.state = State::Queued;
            self.stop(j, AfterStop::Restart);
        }
        self.pump(&mut g);
        self.save(&mut g);
    }

    fn now(&self) -> NaiveDateTime {
        self.now.lock().unwrap_or_else(|e| e.into_inner()).unwrap_or_else(|| chrono::Local::now().naive_local())
    }

    fn today(&self) -> NaiveDate {
        self.now().date()
    }

    /// Use this date (at noon) instead of the local one (tests of caps that reset).
    #[doc(hidden)]
    pub fn pretend_today(&self, d: Option<NaiveDate>) {
        self.pretend_now(d.and_then(|d| d.and_hms_opt(12, 0, 0)));
    }

    /// Use this time instead of the local one (tests of caps and the schedule).
    #[doc(hidden)]
    pub fn pretend_now(&self, t: Option<NaiveDateTime>) {
        *self.now.lock().unwrap_or_else(|e| e.into_inner()) = t;
        self.check_caps();
        self.check_schedule();
        self.check_slow();
    }

    /// Download only at set times (see [`Schedule`]). Running downloads outside the new
    /// window go back to the queue at once.
    pub fn set_schedule(&self, s: Schedule) -> Result<(), String> {
        let s = s.check()?;
        let mut g = self.lock();
        g.schedule = s;
        self.save(&mut g);
        drop(g);
        self.check_schedule();
        Ok(())
    }

    /// Check all of a torrent's files again, as if it were new (the files stay). A
    /// running or sharing one restarts to do it; a finished one starts for it (and stops
    /// again after, unless it should share); a paused one is checked when resumed.
    pub fn recheck(&self, id: u64) -> Result<(), String> {
        let mut g = self.lock();
        let keep = self.keep();
        let j = g.jobs.iter_mut().find(|j| j.id == id).ok_or("No such download")?;
        let t = j.t.as_mut().ok_or("Only torrents can be checked")?;
        if j.task.is_some() || j.stopping {
            t.recheck = true;
            j.state = State::Queued;
            if j.task.is_some() {
                self.stop(j, AfterStop::Restart);
            }
        } else {
            if let Some(f) = keep.and_then(|k| torrents::pieces_file(&k, &t.info_hash)) {
                let _ = std::fs::remove_file(f);
            }
            if j.state == State::Done {
                j.state = State::Queued;
            }
        }
        self.pump(&mut g);
        self.save(&mut g);
        Ok(())
    }

    /// Move a download's files to another folder: a torrent's, or a web download's file
    /// (finished) or its partial file, journal and a stream's segments (not finished).
    /// A running one stops, moves and starts again from where it was; one that isn't
    /// running moves now. The move happens in the background: the view shows `moving`,
    /// then `move_error` if it failed (the files are then all where they were).
    pub fn move_download(&self, id: u64, to: &str) -> Result<(), String> {
        let to = PathBuf::from(to.trim());
        if !to.is_absolute() {
            return Err("Give the folder's full path".into());
        }
        let mut g = self.lock();
        let j = g.jobs.iter().find(|j| j.id == id).ok_or("No such download")?;
        if j.moving || j.move_to.is_some() {
            return Err("Its files are already moving".into());
        }
        if j.after.as_ref().is_some_and(|a| a.step.is_some()) {
            return Err("It's being scanned or unpacked: move it when that's done".into());
        }
        if j.t.is_none() && j.state == State::Done && !j.out.is_file() {
            return Err(format!("{} isn't there any more", j.out.display()));
        }
        std::fs::create_dir_all(&to).map_err(|e| format!("Can't use folder {}: {e}", to.display()))?;
        let same = |a: &Path, b: &Path| a == b || a.canonicalize().ok().is_some_and(|a| b.canonicalize().ok() == Some(a));
        if j.t.is_none()
            && let Some(name) = j.out.file_name()
            && !same(j.out.parent().unwrap_or(Path::new("")), &to)
        {
            // The name it has, or will finish as: taken there, it would fail at the end.
            let dest = to.join(name);
            if dest.exists() || g.jobs.iter().any(|o| o.id != id && same(&o.out, &dest)) {
                return Err(format!("{} is already there", dest.display()));
            }
        }
        let j = g.jobs.iter_mut().find(|j| j.id == id).ok_or("No such download")?;
        let from = match &j.t {
            Some(t) => t.folder.clone(),
            None => j.out.parent().map(Path::to_path_buf).unwrap_or_default(),
        };
        if same(&from, &to) {
            return Ok(());
        }
        j.move_to = Some(to);
        j.move_error = None;
        if j.task.is_some() {
            j.state = State::Queued;
            self.stop(j, AfterStop::Restart);
        } else if !j.stopping {
            // Kept from starting until the files are in place.
            j.stopping = true;
            let (me, hash) = (self.me.clone(), j.t.as_ref().map(|t| t.info_hash.clone()));
            self.rt.spawn(async move {
                let Some(m) = me.upgrade() else { return };
                if let Some(hash) = hash {
                    // A run that just ended may not have left the session yet.
                    m.forget_in_session(&hash).await;
                }
                m.move_now(id).await;
                {
                    let mut g = m.lock();
                    if let Some(j) = g.jobs.iter_mut().find(|j| j.id == id) {
                        j.stopping = false;
                    }
                    m.pump(&mut g);
                }
                m.idle_swarm().await;
            });
        }
        // (Stopping already: the stop moves it when done.)
        self.save(&mut g);
        Ok(())
    }

    /// Move a stopped download's files to the folder it was asked to move to, if any.
    async fn move_now(&self, id: u64) {
        enum Files {
            Torrent { from: PathBuf, to: PathBuf, files: Vec<TFile>, own: bool },
            Web(Vec<PathBuf>),
        }
        let (to, files) = {
            let mut g = self.lock();
            let Some(j) = g.jobs.iter_mut().find(|j| j.id == id) else { return };
            let Some(to) = j.move_to.take() else { return };
            j.moving = true;
            let files = match &j.t {
                Some(t) => Files::Torrent {
                    from: t.out_folder(),
                    to: torrents::output_folder(&to, &t.name, t.single_file),
                    files: t.files.clone(),
                    own: !t.single_file,
                },
                None => Files::Web(web_files(j)),
            };
            (to, files)
        };
        let dest = to.clone();
        let r = tokio::task::spawn_blocking(move || match files {
            Files::Torrent { from, to, files, own } => torrents::move_files(&from, &to, &files, own),
            Files::Web(paths) => move_into_folder(&paths, &dest),
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        let mut g = self.lock();
        let Some(j) = g.jobs.iter_mut().find(|j| j.id == id) else { return };
        j.moving = false;
        match r {
            Ok(()) => match j.t.as_mut() {
                Some(t) => {
                    t.folder = to;
                    j.out = t.folder.join(&t.name);
                }
                None => {
                    let into = |p: &Path| p.file_name().map_or_else(|| p.to_path_buf(), |n| to.join(n));
                    j.out = into(&j.out);
                    j.also = j.also.iter().map(|p| into(p)).collect();
                }
            },
            Err(e) => j.move_error = Some(e),
        }
        self.save(&mut g);
    }

    /// Ask a running torrent's trackers and the DHT for peers now, telling them dm is
    /// here (for a minute, beside the usual announces).
    pub fn reannounce(&self, id: u64) -> Result<(), String> {
        let hash = {
            let g = self.lock();
            let j = g.jobs.iter().find(|j| j.id == id).ok_or("No such download")?;
            let t = j.t.as_ref().ok_or("Only torrents announce")?;
            if j.task.is_none() {
                return Err("Only a running torrent can ask for peers".into());
            }
            t.info_hash.clone()
        };
        let me = self.me.clone();
        self.rt.spawn(async move {
            let Some(m) = me.upgrade() else { return };
            let sw = m.swarm.lock().await;
            let Some((_, s)) = &*sw else { return };
            let Ok(h) = librqbit_core::hash_id::Id20::from_str(&hash) else { return };
            if let Some(handle) = s.get(h.into()) {
                let _ = s.dm_reannounce(&handle, Duration::from_secs(60));
            }
        });
        Ok(())
    }

    /// Choose again which of a torrent's files download. Files no longer wanted stay on
    /// disk as they are. A running torrent restarts on the new choice (quickly, from what
    /// fast resume noted); a finished one with new files starts for them.
    pub fn set_files(&self, id: u64, wanted: Vec<usize>) -> Result<(), String> {
        let mut g = self.lock();
        let j = g.jobs.iter_mut().find(|j| j.id == id).ok_or("No such download")?;
        let t = j.t.as_mut().ok_or("Only torrents have files to choose")?;
        if t.files.is_empty() {
            return Err("The torrent's file list isn't known yet".into());
        }
        if wanted.is_empty() {
            return Err("Pick at least one file.".into());
        }
        if let Some(bad) = wanted.iter().find(|i| !t.files.iter().any(|f| f.index == **i)) {
            return Err(format!("The torrent has no file number {bad}"));
        }
        let all = t.files.iter().all(|f| wanted.contains(&f.index));
        let before: Vec<usize> = t.files.iter().filter(|f| t.only_files.as_ref().is_none_or(|o| o.contains(&f.index))).map(|f| f.index).collect();
        let more = wanted.iter().any(|i| !before.contains(i));
        let mut wanted = wanted;
        wanted.sort_unstable();
        wanted.dedup();
        t.only_files = (!all).then_some(wanted);
        j.total = Some(t.wanted_total());
        if j.task.is_some() {
            if j.state == State::Running || more {
                j.state = State::Queued;
                self.stop(j, AfterStop::Restart);
            }
        } else if j.state == State::Done && more {
            j.state = State::Queued;
        }
        self.pump(&mut g);
        self.save(&mut g);
        Ok(())
    }

    /// Replace a torrent's trackers (http, https or udp). A running one restarts to
    /// use them, quickly (fast resume).
    pub fn set_trackers(&self, id: u64, trackers: Vec<String>) -> Result<(), String> {
        let mut list: Vec<String> = Vec::new();
        for u in trackers.iter().map(|u| u.trim()).filter(|u| !u.is_empty()) {
            let ok = url::Url::parse(u).is_ok_and(|p| matches!(p.scheme(), "http" | "https" | "udp") && p.host().is_some());
            if !ok {
                return Err(format!("{u:?} isn't a tracker address (http://, https:// or udp://)"));
            }
            if !list.iter().any(|x| x == u) {
                list.push(u.to_string());
            }
        }
        let mut g = self.lock();
        let j = g.jobs.iter_mut().find(|j| j.id == id).ok_or("No such download")?;
        let t = j.t.as_mut().ok_or("Only torrents have trackers")?;
        if t.trackers == list {
            return Ok(());
        }
        t.trackers = list;
        if j.task.is_some() {
            j.state = State::Queued;
            self.stop(j, AfterStop::Restart);
        }
        self.pump(&mut g);
        self.save(&mut g);
        Ok(())
    }

    /// Set files' priority. A running torrent takes the new order at once.
    pub fn set_priority(&self, id: u64, files: Vec<usize>, priority: Priority) -> Result<(), String> {
        let (hash, order, running) = {
            let mut g = self.lock();
            let j = g.jobs.iter_mut().find(|j| j.id == id).ok_or("No such download")?;
            let running = j.task.is_some();
            let t = j.t.as_mut().ok_or("Only torrents have files")?;
            for i in files {
                if !t.files.iter().any(|f| f.index == i) {
                    return Err(format!("The torrent has no file number {i}"));
                }
                if priority == Priority::Normal {
                    t.priority.remove(&i);
                } else {
                    t.priority.insert(i, priority);
                }
            }
            let r = (t.info_hash.clone(), t.file_order(), running);
            self.save(&mut g);
            r
        };
        if running {
            let me = self.me.clone();
            self.rt.spawn(async move {
                let Some(m) = me.upgrade() else { return };
                let sw = m.swarm.lock().await;
                let Some((_, s)) = &*sw else { return };
                let Ok(h) = librqbit_core::hash_id::Id20::from_str(&hash) else { return };
                if let Some(handle) = s.get(h.into()) {
                    let _ = handle.dm_set_file_order(&order);
                }
            });
        }
        Ok(())
    }

    /// The watch folder: .torrent files saved there are added (None: no folder).
    pub fn set_watch_folder(&self, folder: Option<String>) -> Result<(), String> {
        let folder = folder.map(|f| f.trim().to_string()).filter(|f| !f.is_empty()).map(PathBuf::from);
        if let Some(f) = &folder {
            if !f.is_absolute() {
                return Err("Give the watch folder's full path".into());
            }
            std::fs::create_dir_all(f).map_err(|e| format!("Can't use folder {}: {e}", f.display()))?;
        }
        let mut g = self.lock();
        if g.watch != folder {
            g.watch = folder;
            g.watch_error = None;
            self.save(&mut g);
        }
        Ok(())
    }

    /// Add the .torrent files in the watch folder, as the add dialog would with its
    /// defaults (the download folder, the sharing rule for new torrents). Each is then
    /// renamed `….torrent.added`, or `….torrent.invalid` if it can't be added. A file is
    /// taken once two looks in a row find the same size and time: one still being
    /// written waits (a copy can keep the original file's time).
    pub fn check_watch(&self) {
        let (watch, seed) = {
            let g = self.lock();
            let Some(w) = g.watch.clone() else { return };
            (w, g.seed_default)
        };
        let Ok(entries) = std::fs::read_dir(&watch) else { return };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("torrent")) && p.is_file())
            .collect();
        files.sort();
        let now: BTreeMap<PathBuf, (u64, Option<std::time::SystemTime>)> = files
            .iter()
            .filter_map(|p| std::fs::metadata(p).ok().map(|m| (p.clone(), (m.len(), m.modified().ok()))))
            .collect();
        let before = std::mem::replace(&mut self.lock().watch_seen, now.clone());
        for (p, seen) in now {
            if before.get(&p) != Some(&seen) {
                continue;
            }
            let Ok(bytes) = std::fs::read(&p) else { continue };
            let r = self.add_torrent(NewTorrent {
                source: torrents::Source { bytes: Some(bytes), ..Default::default() },
                folder: None,
                only_files: None,
                seed_ratio: seed.ratio,
                seed_time: seed.time,
                paused: false,
            });
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let (ext, error) = match r {
                Ok(_) => ("added", None),
                // Added before (perhaps from this folder, if the rename failed).
                Err(e) if e.contains("already in the list") => ("added", None),
                Err(e) => ("invalid", Some(format!("{name}: {e}"))),
            };
            let to = p.with_file_name(format!("{name}.{ext}"));
            let _ = std::fs::remove_file(&to);
            let _ = std::fs::rename(&p, &to);
            if let Some(e) = error {
                self.lock().watch_error = Some(e);
            }
        }
    }

    /// What new torrents share by default (the add dialog starts from it).
    pub fn set_seed_default(&self, r: SeedRule) -> Result<(), String> {
        let r = r.check()?;
        let mut g = self.lock();
        g.seed_default = r;
        self.save(&mut g);
        Ok(())
    }

    /// Change how long a torrent shares. A finished one that should now share again
    /// starts; one sharing past the new limits stops at its next report.
    pub fn set_seeding(&self, id: u64, r: SeedRule) -> Result<(), String> {
        let r = r.check()?;
        let mut g = self.lock();
        let j = g.jobs.iter_mut().find(|j| j.id == id).ok_or("No such download")?;
        let total = j.total;
        let t = j.t.as_mut().ok_or("Only torrents share")?;
        t.seed_ratio = r.ratio;
        t.seed_time = r.time;
        if j.state == State::Done && j.task.is_none() && t.wants_seeding(total) {
            j.state = State::Queued;
            self.pump(&mut g);
        }
        self.save(&mut g);
        Ok(())
    }

    /// Torrents' port (None: a new one each time) and UPnP. It applies the next time the
    /// torrent session starts (when torrents start after all have stopped).
    pub fn set_listen(&self, l: Listen) -> Result<(), String> {
        if l.port.is_some_and(|p| p < 1024) {
            return Err("Choose a port from 1024 to 65535".into());
        }
        let mut g = self.lock();
        g.listen = l;
        self.save(&mut g);
        Ok(())
    }

    /// When peer connections are encrypted (connections made from now on).
    pub fn set_encryption(&self, e: DmEncryption) {
        let mut g = self.lock();
        g.encryption = e;
        self.save(&mut g);
        drop(g);
        let me = self.me.clone();
        self.rt.spawn(async move {
            let Some(m) = me.upgrade() else { return };
            if let Some((_, s)) = &*m.swarm.lock().await {
                s.dm_set_encryption(m.lock().encryption);
            }
        });
    }

    /// Whether torrents may also download over metered networks (peers reached over
    /// them are never uploaded to). Running torrents take it up at once.
    pub fn set_torrent_metered(&self, on: bool) {
        let mut g = self.lock();
        g.torrent_metered = on;
        self.save(&mut g);
        self.pump(&mut g);
    }

    /// Speed limits for all torrents together; running ones slow down at once.
    pub fn set_torrent_limits(&self, l: SpeedLimits) -> Result<(), String> {
        let l = l.check()?;
        let mut g = self.lock();
        g.torrent_limits = l;
        self.save(&mut g);
        drop(g);
        let me = self.me.clone();
        self.rt.spawn(async move {
            let Some(m) = me.upgrade() else { return };
            let sw = m.swarm.lock().await;
            if let Some((_, s)) = &*sw {
                // The newest setting, should two changes cross.
                Self::torrent_rate(&m.lock()).apply(s);
            }
        });
        Ok(())
    }

    /// Where a web download named `name` goes when the add dialog doesn't say.
    fn folder_for(&self, g: &Inner, name: &str) -> PathBuf {
        let base = g.folder.clone().unwrap_or_else(|| self.folder.clone());
        match category(name) {
            "Other" => base,
            c if g.by_category => base.join(c),
            _ => base,
        }
    }

    /// The download folder (None: the system's Downloads folder again), and whether
    /// web downloads go into a folder per category inside it.
    pub fn set_folder(&self, folder: Option<String>, by_category: bool) -> Result<(), String> {
        let folder = folder.map(|f| f.trim().to_string()).filter(|f| !f.is_empty()).map(PathBuf::from);
        if let Some(f) = &folder {
            if !f.is_absolute() {
                return Err("Give the folder's full path".into());
            }
            std::fs::create_dir_all(f).map_err(|e| format!("Can't use folder {}: {e}", f.display()))?;
        }
        let mut g = self.lock();
        g.folder = folder.filter(|f| *f != self.folder);
        g.by_category = by_category;
        self.save(&mut g);
        Ok(())
    }

    /// A web download in the list with this address (as its link or one of its
    /// servers), unless it was removed: adding it again is likely a mistake.
    pub fn duplicate(&self, url: &str) -> Option<JobView> {
        let url = url.trim();
        let id = self.lock().jobs.iter().find(|j| j.t.is_none() && (j.url == url || j.mirrors.iter().any(|m| m == url))).map(|j| j.id)?;
        self.view().jobs.into_iter().find(|j| j.id == id)
    }

    /// Give a stopped web download a new address (an expired link, say). What it has
    /// is kept if the new address serves the same file (same version tag); otherwise
    /// it starts over when resumed.
    pub fn set_url(&self, id: u64, url: &str) -> Result<(), String> {
        let url = url.trim();
        dm_core::naming::download_file_name(url).ok_or("The address must start with http://, https://, ftp:// or sftp://")?;
        let mut g = self.lock();
        let Some(j) = g.jobs.iter_mut().find(|j| j.id == id) else { return Err("No such download".into()) };
        if j.t.is_some() {
            return Err("A torrent's address can't be changed".into());
        }
        if matches!(j.state, State::Running | State::Done) || j.stopping {
            return Err("Pause it first".into());
        }
        if j.url == url {
            return Ok(());
        }
        // The browser's cookies belonged to the old address.
        j.headers.clear();
        let old = std::mem::replace(&mut j.url, url.to_string());
        j.mirrors.retain(|m| m != url);
        // What it has belongs to the address its journal names (the one before last,
        // if it was changed twice without resuming in between).
        let journal_url = std::fs::read(dm_core::journal_path(&j.out))
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| v.get("url")?.as_str().map(String::from));
        j.moved_from = journal_url.or(Some(old)).filter(|u| u != url);
        j.retry = None;
        self.save(&mut g);
        Ok(())
    }

    /// Move downloads in the queue: the order decides which waiting one starts next.
    /// Finished ones keep their places and don't count.
    pub fn move_jobs(&self, ids: &[u64], to: Move) {
        let mut g = self.lock();
        let slots: Vec<usize> = (0..g.jobs.len()).filter(|&i| g.jobs[i].state != State::Done).collect();
        let mut order: Vec<usize> = slots.clone();
        let picked = |i: &usize, g: &Inner| ids.contains(&g.jobs[*i].id);
        match to {
            Move::Top | Move::Bottom => {
                let (mut sel, rest): (Vec<usize>, Vec<usize>) = order.iter().partition(|i| picked(i, &g));
                order = if to == Move::Top {
                    sel.extend(rest);
                    sel
                } else {
                    rest.into_iter().chain(sel).collect()
                };
            }
            Move::Up => {
                for k in 1..order.len() {
                    if picked(&order[k], &g) && !picked(&order[k - 1], &g) {
                        order.swap(k, k - 1);
                    }
                }
            }
            Move::Down => {
                for k in (0..order.len().saturating_sub(1)).rev() {
                    if picked(&order[k], &g) && !picked(&order[k + 1], &g) {
                        order.swap(k, k + 1);
                    }
                }
            }
        }
        let mut old: Vec<Option<Job>> = std::mem::take(&mut g.jobs).into_iter().map(Some).collect();
        let moved: Vec<Job> = order.iter().map(|&i| old[i].take().expect("each once")).collect();
        let mut moved = moved.into_iter();
        g.jobs = (0..old.len())
            .map(|i| if slots.contains(&i) { moved.next().expect("as many") } else { old[i].take().expect("finished") })
            .collect();
        self.pump(&mut g);
        self.save(&mut g);
    }

    /// A speed limit for all web downloads together (None: none); running ones follow
    /// at once.
    pub fn set_web_limit(&self, limit: Option<u32>) -> Result<(), String> {
        check_limit(limit)?;
        let mut g = self.lock();
        g.web_limit = limit;
        self.web_limiter.set_rate(Self::web_rate(&g));
        self.save(&mut g);
        Ok(())
    }

    /// A web download's own speed limit (None: none).
    pub fn set_limit(&self, id: u64, limit: Option<u32>) -> Result<(), String> {
        check_limit(limit)?;
        let mut g = self.lock();
        let Some(j) = g.jobs.iter_mut().find(|j| j.id == id) else { return Err("No such download".into()) };
        if j.t.is_some() {
            return Err("A torrent has its own limits, for download and upload".into());
        }
        j.limit = limit;
        j.limiter.set_rate(limit.unwrap_or(0).into());
        self.save(&mut g);
        Ok(())
    }

    /// A torrent's own speed limits, beside those for all torrents. A running one
    /// takes them at once.
    pub fn set_torrent_limit(&self, id: u64, l: SpeedLimits) -> Result<(), String> {
        let l = l.check()?;
        let mut g = self.lock();
        let j = g.jobs.iter_mut().find(|j| j.id == id).ok_or("No such download")?;
        let running = j.task.is_some();
        let t = j.t.as_mut().ok_or("Only torrents have limits each way")?;
        t.limits = l;
        let hash = t.info_hash.clone();
        self.save(&mut g);
        drop(g);
        if running {
            let me = self.me.clone();
            self.rt.spawn(async move {
                let Some(m) = me.upgrade() else { return };
                let sw = m.swarm.lock().await;
                let Some((_, s)) = &*sw else { return };
                let Ok(h) = librqbit_core::hash_id::Id20::from_str(&hash) else { return };
                // The newest setting, should two changes cross.
                let Some(l) = m.lock().jobs.iter().find(|j| j.id == id).and_then(|j| j.t.as_ref()).map(|t| t.limits) else { return };
                if let Some(handle) = s.get(h.into()) {
                    handle.dm_set_ratelimits(l.config());
                }
            });
        }
        Ok(())
    }

    /// Super-seeding for a torrent: while it has every piece, each peer that connects is
    /// told of one piece at a time (see the librqbit patch). Peers already connected keep
    /// what they were told.
    pub fn set_super_seed(&self, id: u64, on: bool) -> Result<(), String> {
        let mut g = self.lock();
        let j = g.jobs.iter_mut().find(|j| j.id == id).ok_or("No such download")?;
        let running = j.task.is_some();
        let t = j.t.as_mut().ok_or("Only torrents can super-seed")?;
        t.super_seed = on;
        let hash = t.info_hash.clone();
        self.save(&mut g);
        drop(g);
        if running {
            let me = self.me.clone();
            self.rt.spawn(async move {
                let Some(m) = me.upgrade() else { return };
                let sw = m.swarm.lock().await;
                let Some((_, s)) = &*sw else { return };
                let Ok(h) = librqbit_core::hash_id::Id20::from_str(&hash) else { return };
                // The newest setting, should two changes cross.
                let Some(on) = m.lock().jobs.iter().find(|j| j.id == id).and_then(|j| j.t.as_ref()).map(|t| t.super_seed) else { return };
                if let Some(handle) = s.get(h.into()) {
                    handle.dm_set_super_seed(on);
                }
            });
        }
        Ok(())
    }

    /// The networks some torrents' peers aren't reached over (by name). The torrents'
    /// own network is always used: trackers, the DHT and peers that connect in come
    /// over it. Running ones drop their peers on a network newly left out.
    pub fn set_torrent_nets(&self, ids: &[u64], off: Vec<String>) -> Result<(), String> {
        let mut off: Vec<String> = off.into_iter().map(|n| n.trim().to_owned()).filter(|n| !n.is_empty()).collect();
        off.sort();
        off.dedup();
        let mut g = self.lock();
        if !ids.iter().all(|id| g.jobs.iter().any(|j| j.id == *id && j.t.is_some())) {
            return Err("Only torrents have networks to choose".into());
        }
        let mut running = Vec::new();
        for j in g.jobs.iter_mut().filter(|j| ids.contains(&j.id)) {
            let t = j.t.as_mut().expect("checked");
            t.nets_off = off.clone();
            if j.task.is_some() {
                running.push((j.id, t.info_hash.clone()));
            }
        }
        self.save(&mut g);
        drop(g);
        if !running.is_empty() {
            let me = self.me.clone();
            self.rt.spawn(async move {
                let Some(m) = me.upgrade() else { return };
                let sw = m.swarm.lock().await;
                let Some((_, s)) = &*sw else { return };
                for (id, hash) in running {
                    let Ok(h) = librqbit_core::hash_id::Id20::from_str(&hash) else { continue };
                    // The newest choice, should two changes cross.
                    let Some(off) = m.lock().jobs.iter().find(|j| j.id == id).and_then(|j| j.t.as_ref()).map(|t| t.nets_off.clone()) else { continue };
                    if let Some(handle) = s.get(h.into()) {
                        handle.dm_set_nets_off(off);
                    }
                }
            });
        }
        Ok(())
    }

    /// What to do once nothing is left to download (once).
    pub fn set_when_done(&self, w: WhenDone) {
        self.lock().when_done = w;
    }

    /// What the app does for [`WhenDone`] (quit, sleep, shut down) when the queue is done.
    pub fn on_done(&self, f: DoneFn) {
        *self.on_done.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }

    /// Called (on the runtime, not under the queue's lock) for each [`Notice`].
    pub fn on_notice(&self, f: NoticeFn) {
        *self.on_notice.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }

    fn notice(&self, notify: bool, n: Notice) {
        if !notify {
            return;
        }
        let f = self.on_notice.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(f) = f {
            self.rt.spawn(async move { f(n) });
        }
    }

    pub fn set_notify(&self, on: bool) {
        let mut g = self.lock();
        g.notify = on;
        self.save(&mut g);
    }

    /// The language shown: the one chosen, else the first of the user's that dm has
    /// (as the system says, then as the page's browser says), else English.
    pub fn lang(&self) -> &'static str {
        Self::lang_of(&self.lock())
    }

    fn lang_of(g: &Inner) -> &'static str {
        let mut wanted = crate::i18n::system_languages().to_vec();
        wanted.extend(g.page_languages.iter().cloned());
        crate::i18n::resolve(&g.language, &wanted)
    }

    fn language_view(g: &Inner) -> crate::i18n::LanguageView {
        crate::i18n::LanguageView {
            setting: g.language.clone(),
            lang: Self::lang_of(g).into(),
            languages: crate::i18n::available().into_iter().map(|(c, n)| (c.into(), n.into())).collect(),
        }
    }

    /// The page, starting: the languages its browser says the user reads (for a system
    /// that doesn't say). The language to show.
    pub fn page_language(&self, browser: Vec<String>) -> crate::i18n::LanguageView {
        let mut g = self.lock();
        g.page_languages = browser.into_iter().filter(|l| l.len() <= 35).take(20).collect();
        Self::language_view(&g)
    }

    /// Choose the interface's language: a code dm has, or "" for the system's.
    pub fn set_language(&self, language: &str) -> Result<crate::i18n::LanguageView, String> {
        if !language.is_empty() && !crate::i18n::available().iter().any(|(c, _)| *c == language) {
            return Err(format!("dm has no {language} translation"));
        }
        let mut g = self.lock();
        g.language = language.into();
        self.save(&mut g);
        Ok(Self::language_view(&g))
    }

    pub fn set_clipboard(&self, on: bool) {
        let mut g = self.lock();
        g.clipboard = on;
        self.save(&mut g);
    }

    /// Set the proxy for web downloads (None: none), and the networks that go direct.
    /// Downloads that are running keep their connections; new ones use it.
    pub fn set_proxy(&self, p: Option<ProxyInput>, skip: Vec<String>) -> Result<(), String> {
        if cfg!(mobile) && p.is_some() {
            return Err("Proxies can't be used on phones yet".into());
        }
        let mut g = self.lock();
        match p {
            None => {
                g.proxy = None;
                g.proxy_pass = None;
            }
            Some(i) => {
                let kind = i.kind.trim().to_ascii_lowercase();
                if !["http", "https", "socks5"].contains(&kind.as_str()) {
                    return Err("The proxy must be HTTP, HTTPS or SOCKS5".into());
                }
                let host = i.host.trim().trim_start_matches('[').trim_end_matches(']').to_string();
                let name_ok = !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || "-._".contains(c));
                if !name_ok && host.parse::<std::net::IpAddr>().is_err() {
                    return Err("The proxy's address isn't a valid name or IP address".into());
                }
                if i.port == 0 {
                    return Err("The proxy needs its port".into());
                }
                if let Some(pw) = i.password {
                    g.proxy_pass = (!pw.is_empty()).then_some(pw);
                }
                g.proxy = Some(ProxySet { kind, host, port: i.port, user: i.user.trim().to_string() });
            }
        }
        g.proxy_skip = skip.into_iter().collect();
        self.save(&mut g);
        Ok(())
    }

    /// Keep a login for `site` (a host, or any link on it). `password` None keeps the
    /// one dm has. Downloads from the site use it from their next start.
    pub fn set_login(&self, site: &str, user: &str, password: Option<String>) -> Result<String, String> {
        let site = site_of(site).ok_or("Type the site's name, such as files.example.com")?;
        let user = user.trim();
        if user.is_empty() {
            return Err("The login needs a user name".into());
        }
        if user.contains(':') {
            return Err("A user name can't contain \":\"".into());
        }
        let mut g = self.lock();
        let pass = match password {
            Some(p) => p,
            None => g.logins.get(&site).map(|l| l.pass.clone()).ok_or("Type the password")?,
        };
        g.logins.insert(site.clone(), Login { user: user.to_string(), pass });
        self.save(&mut g);
        Ok(site)
    }

    pub fn remove_login(&self, site: &str) {
        let mut g = self.lock();
        if let Some(site) = site_of(site) {
            g.logins.remove(&site);
        }
        self.save(&mut g);
    }

    /// Whether to offer links copied in other programs.
    pub fn clipboard(&self) -> bool {
        self.lock().clipboard
    }

    /// The schedule opened or closed: start what waits, or send what runs back to the
    /// queue (it resumes from its journal next time).
    fn check_schedule(&self) {
        let now = self.now();
        let mut g = self.lock();
        let open = g.schedule.open(now);
        if open == g.sched_open {
            return;
        }
        g.sched_open = open;
        if !open {
            for j in g.jobs.iter_mut().filter(|j| j.state == State::Running) {
                j.state = State::Queued;
                self.stop(j, AfterStop::Restart);
            }
        }
        self.pump(&mut g);
        self.save(&mut g);
    }

    /// Why queued downloads wait for the schedule, if they do.
    fn schedule_wait(&self, g: &Inner) -> Option<String> {
        let now = self.now();
        let next = g.schedule.next_open(now)?;
        Some(format!("Waiting for the schedule: downloads start at {}", Schedule::when(now, next)))
    }

    /// After a download finished or failed: if nothing is left to do and the user asked
    /// for something then (quit, sleep, shut down), it happens.
    fn check_done(&self, g: &mut Inner) {
        if g.when_done == WhenDone::Nothing
            || g.jobs.iter().any(|j| {
                matches!(j.state, State::Queued | State::Running)
                    || j.retry.is_some()
                    || j.after.as_ref().is_some_and(|a| a.step.is_some())
            })
        {
            return;
        }
        let w = std::mem::take(&mut g.when_done);
        let done = self.on_done.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(done) = done {
            // Not under the queue's lock: quitting saves the queue.
            self.rt.spawn(async move { done(w) });
        }
    }

    /// Set network `name`'s data cap: `limit` bytes per `period`; None removes it. A new
    /// cap counts from now. Changing the limit or period keeps what was used.
    pub fn set_cap(&self, name: &str, cap: Option<(u64, Period)>) -> Result<(), String> {
        let today = self.today();
        let mut g = self.lock();
        let was = g.capped(name);
        match cap {
            None => {
                g.caps.remove(name);
            }
            Some((limit, period)) => {
                if limit == 0 {
                    return Err("A data cap must be more than 0".into());
                }
                let period = period.check()?;
                match g.caps.get_mut(name) {
                    Some(c) => {
                        c.set_limit(limit);
                        if c.period != period {
                            c.period = period;
                            c.key = period.key(today);
                        }
                    }
                    None => {
                        g.caps.insert(name.to_string(), Cap::new(limit, period, period.key(today), 0, self.base.chunk_size));
                    }
                }
            }
        }
        self.caps_changed(&mut g, was.then_some(name));
        Ok(())
    }

    /// Start network `name`'s cap count again from 0.
    pub fn reset_cap(&self, name: &str) {
        let mut g = self.lock();
        let was = g.capped(name);
        if let Some(c) = g.caps.get(name) {
            c.budget.set_spent(0);
        }
        self.caps_changed(&mut g, was.then_some(name));
    }

    /// A new day or month starts caps that reset over again.
    fn check_caps(&self) {
        let today = self.today();
        let mut g = self.lock();
        let freed: Vec<String> =
            g.caps.iter_mut().filter_map(|(n, c)| (c.reached() && c.roll(today)).then(|| n.clone())).collect();
        // Those not reached roll quietly (their count starts again; nothing to restart).
        for c in g.caps.values_mut() {
            c.roll(today);
        }
        if freed.is_empty() {
            return;
        }
        for n in &freed {
            self.caps_changed(&mut g, Some(n));
        }
    }

    /// Read the adapter counters of networks with caps, and put their counts right (see
    /// `Cap::meter`).
    fn meter_caps(&self) {
        let devices: Vec<(String, String)> = {
            let mut g = self.lock();
            if g.caps.is_empty() {
                return;
            }
            let nets = self.networks(&mut g);
            let caps: Vec<String> = g.caps.keys().cloned().collect();
            caps.into_iter()
                .filter_map(|c| Some((c.clone(), nets.iter().find(|n| n.name == c)?.device.clone())))
                .collect()
        };
        let read = self.counters.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let counts = if devices.is_empty() { HashMap::new() } else { read() };
        let mut g = self.lock();
        let mut freed = Vec::new();
        let mut reached = false;
        for (name, c) in g.caps.iter_mut() {
            let was = c.reached();
            let device = devices.iter().find(|(n, _)| n == name).map(|(_, d)| d);
            c.meter(device.and_then(|d| counts.get(d).copied()));
            match (was, c.reached()) {
                (true, false) => freed.push(name.clone()),
                (false, true) => reached = true,
                _ => {}
            }
        }
        for n in &freed {
            self.caps_changed(&mut g, Some(n));
        }
        if reached && freed.is_empty() {
            self.caps_changed(&mut g, None);
        }
    }

    /// Read adapter counters with `read` instead, every second or only when
    /// `meter_caps` is called (tests).
    pub fn set_counters(&self, read: Counters, every_second: bool) {
        *self.counters.lock().unwrap_or_else(|e| e.into_inner()) = read;
        self.metering.store(every_second, std::sync::atomic::Ordering::Relaxed);
    }

    /// After a cap change: if network `freed` was out of data and isn't any more,
    /// running downloads restart to take it back (they resume from their journal).
    fn caps_changed(&self, g: &mut Inner, freed: Option<&str>) {
        if freed.is_some_and(|n| !g.capped(n)) {
            for j in g.jobs.iter_mut().filter(|j| j.state == State::Running && j.t.is_none()) {
                j.state = State::Queued;
                self.stop(j, AfterStop::Restart);
            }
        }
        self.pump(g);
        self.save(g);
    }

    pub fn set_max_active(&self, n: usize) {
        let mut g = self.lock();
        g.max_active = n.clamp(1, MAX_ACTIVE);
        self.pump(&mut g);
        self.save(&mut g);
    }

    pub fn reset_usage(&self) {
        let mut g = self.lock();
        g.used.clear();
        self.save(&mut g);
    }

    /// The downloaded file, or the partial one's folder, for "show in folder".
    pub fn location(&self, id: u64) -> Option<(PathBuf, bool)> {
        let g = self.lock();
        let j = g.jobs.iter().find(|j| j.id == id)?;
        Some((j.out.clone(), j.state == State::Done && j.out.exists()))
    }

    /// Stop every download (the app is closing) and wait briefly for them to save their
    /// journals. They come back paused next time.
    pub fn shutdown(&self) {
        let (tasks, after): (Vec<JoinHandle<()>>, Vec<JoinHandle<()>>) = {
            let mut g = self.lock();
            let tasks = g
                .jobs
                .iter_mut()
                .filter_map(|j| {
                    j.run += 1;
                    j.end_run();
                    j.task.take()
                })
                .collect::<Vec<_>>();
            // Scans and unpacks stop: an unpack clears its work folder, a scanner is
            // ended rather than left running.
            let after: Vec<JoinHandle<()>> = g
                .jobs
                .iter_mut()
                .filter_map(|j| {
                    if let Some(s) = j.after_stop.take() {
                        s.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    j.after_task.take()
                })
                .collect();
            self.save(&mut g);
            (tasks, after)
        };
        for t in &tasks {
            t.abort();
        }
        let forward = self.forward.lock().unwrap_or_else(|e| e.into_inner()).take();
        let wait = async move {
            for t in tasks {
                let _ = tokio::time::timeout(Duration::from_secs(2), t).await;
            }
            let _ = tokio::time::timeout(Duration::from_secs(5), futures_util::future::join_all(after)).await;
            // The router is told the port is free.
            if let Some(f) = forward {
                f.stop().await;
            }
        };
        if Handle::try_current().is_ok() {
            // Can't block inside the runtime; the journals save as the tasks drop.
            return;
        }
        self.rt.block_on(wait);
    }

    pub fn view(&self) -> View {
        let today = self.today();
        let retry_count = self.retry_waits.lock().unwrap_or_else(|e| e.into_inner()).len() as u32;
        let (scanner, rar) = (after::system_scanner(), after::rar_tool());
        let mut place = 0;
        let mut g = self.lock();
        let networks = self.networks(&mut g);
        let mut live: HashMap<&str, (f64, usize)> = HashMap::new();
        for j in g.jobs.iter().filter(|j| j.state == State::Running) {
            for n in &j.nets {
                let e = live.entry(n.name.as_str()).or_default();
                e.0 += n.bps;
                e.1 += n.connections;
            }
        }
        let mut nets: Vec<NetView> = networks
            .iter()
            .map(|n| {
                let (bps, connections) = live.get(n.name.as_str()).copied().unwrap_or_default();
                NetView {
                    name: n.name.clone(),
                    ip: n.ipv4.map(|ip| ip.to_string()),
                    usable: n.usable,
                    reason: n.reason.clone(),
                    on: !g.off.contains(&n.name),
                    mobile: looks_mobile(n),
                    metered: n.metered == Some(true),
                    bps,
                    connections,
                    used: g.used.get(&n.name).copied().unwrap_or(0),
                    cap: g.caps.get(&n.name).map(|c| c.view(today)),
                }
            })
            .collect();
        // Networks used before, or with a cap, but not present now (tether unplugged)
        // keep their count.
        let absent: BTreeSet<&String> = g.used.keys().chain(g.caps.keys()).collect();
        for name in absent {
            if !nets.iter().any(|n| &n.name == name) {
                nets.push(NetView {
                    name: name.clone(),
                    ip: None,
                    usable: false,
                    reason: Some("not connected".into()),
                    on: !g.off.contains(name),
                    mobile: false,
                    metered: false,
                    bps: 0.0,
                    connections: 0,
                    used: g.used.get(name).copied().unwrap_or(0),
                    cap: g.caps.get(name).map(|c| c.view(today)),
                });
            }
        }
        let jobs: Vec<JobView> = g
            .jobs
            .iter()
            .map(|j| {
                let running = j.state == State::Running;
                let bps: f64 = if running { j.nets.iter().map(|n| n.bps).sum() } else { 0.0 };
                let eta = j.total.filter(|_| running && bps > 1.0).map(|t| t.saturating_sub(j.done) as f64 * 8.0 / bps);
                let name = j.out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                // A torrent's kind of file: its biggest file's.
                let cat = match &j.t {
                    Some(t) => t.files.iter().max_by_key(|f| f.size).map_or("Other", |f| category(&f.path)),
                    None => category(&name),
                };
                JobView {
                    id: j.id,
                    kind: if j.t.is_some() {
                        "torrent"
                    } else if j.stream.is_some() {
                        "stream"
                    } else {
                        "http"
                    },
                    category: cat,
                    name,
                    url: j.url.clone(),
                    mirrors: j.mirrors.clone(),
                    sha256: j.sha256.clone(),
                    out: j.out.display().to_string(),
                    added: j.added,
                    completed: j.completed,
                    sources: if j.t.is_some() { Vec::new() } else { j.sources() },
                    sends: j.headers.iter().map(|(k, _)| k.clone()).collect(),
                    state: j.state,
                    error: j.error.clone(),
                    total: j.total,
                    done: j.done,
                    bps,
                    eta,
                    nets: j.nets_total(),
                    finished: j.finished.clone(),
                    active_secs: j.active_secs(),
                    retry: j.retry.map(|(_, at)| RetryView {
                        in_secs: at.saturating_duration_since(Instant::now()).as_secs_f64(),
                        next: j.tries + 1,
                        of: retry_count + 1,
                    }),
                    limit: j.limit,
                    tags: j.tags.clone(),
                    parts: j.parts.filter(|_| j.state != State::Done),
                    note: j.note.clone(),
                    after: j.after.clone(),
                    moving: j.moving || j.move_to.is_some(),
                    move_error: j.move_error.clone(),
                    torrent: j.torrent_view(),
                    queue: (j.state != State::Done).then(|| {
                        place += 1;
                        place
                    }),
                }
            })
            .collect();
        let lookup_network = self.lookup_link(&mut g).map(|l| l.name);
        let now = self.now();
        let schedule_next = g.schedule.next_open(now).map(|t| Schedule::when(now, t));
        let lookup_metered = networks.iter().any(|n| Some(&n.name) == lookup_network.as_ref() && metered(n));
        View {
            bps: jobs.iter().map(|j| j.bps).sum(),
            up_bps: jobs.iter().filter_map(|j| j.torrent.as_ref()).map(|t| t.up_bps).sum(),
            torrent_also: self
                .torrent_net(&mut g)
                .map(|n| self.torrent_paths(&mut g, &n))
                .unwrap_or_default()
                .into_iter()
                .map(|p| TorrentAlso { name: p.name, upload: p.upload })
                .collect(),
            torrent_network: self.torrent_net(&mut g).map(|n| n.name),
            jobs,
            networks: nets,
            max_active: g.max_active,
            folder: g.folder.as_ref().unwrap_or(&self.folder).display().to_string(),
            system_folder: self.folder.display().to_string(),
            by_category: g.by_category,
            notify: g.notify,
            language: Self::language_view(&g),
            after: Self::after_view(&g, scanner, rar),
            clipboard: g.clipboard,
            proxy: g.proxy.as_ref().map(|p| ProxyView {
                kind: p.kind.clone(),
                host: p.host.clone(),
                port: p.port,
                user: p.user.clone(),
                has_password: g.proxy_pass.as_deref().is_some_and(|p| !p.is_empty()),
            }),
            proxy_skip: g.proxy_skip.iter().cloned().collect(),
            logins: g.logins.iter().map(|(site, l)| LoginView { site: site.clone(), user: l.user.clone() }).collect(),
            secrets_kept: crate::secret::kept_now(),
            lookup_network,
            lookup_metered,
            lookup_choice: g.lookup_network.clone(),
            browser_ask: g.browser_ask,
            close_to_tray: g.close_to_tray,
            schedule: g.schedule,
            schedule_open: schedule_next.is_none(),
            schedule_next,
            when_done: g.when_done,
            torrent_limits: g.torrent_limits,
            encryption: g.encryption,
            torrent_metered: g.torrent_metered,
            slow: self.slow_view(&g, now),
            seed_default: g.seed_default,
            listen: g.listen,
            listening: g.listening,
            forwarded: g.forwarded.clone(),
            web_limit: g.web_limit,
            watch: g.watch.as_ref().map(|w| w.display().to_string()),
            watch_error: g.watch_error.clone(),
            remote: self.remote_view_in(&mut g),
            blocklist: self.block_view(&g),
        }
    }

    fn networks(&self, g: &mut Inner) -> Vec<LinkInfo> {
        match &g.networks {
            Some((at, list)) if at.elapsed() < NETWORKS_FRESH => list.clone(),
            _ => {
                let list = (self.discover)();
                g.networks = Some((Instant::now(), list.clone()));
                list
            }
        }
    }

    /// Start waiting downloads while there is room.
    fn pump(&self, g: &mut Inner) {
        let wait = self.schedule_wait(g);
        self.pump_torrents(g, wait.as_deref());
        if let Some(why) = wait {
            for j in g.jobs.iter_mut().filter(|j| j.t.is_none() && j.state == State::Queued) {
                j.error = Some(why.clone());
            }
            return;
        }
        // A run that is still shutting down keeps its place until it has. Torrents don't
        // take web downloads' places.
        let mut active = g.jobs.iter().filter(|j| j.t.is_none() && (j.state == State::Running || j.stopping)).count();
        let (links, capped): (Vec<dm_core::Link>, Vec<String>) = {
            let nets = self.networks(g);
            let on: Vec<&LinkInfo> = nets.iter().filter(|n| n.usable && !g.off.contains(&n.name)).collect();
            (
                on.iter().filter(|n| !g.capped(&n.name)).filter_map(|n| g.link(n)).collect(),
                on.iter().filter(|n| g.capped(&n.name)).map(|n| n.name.clone()).collect(),
            )
        };
        for j in g.jobs.iter_mut().filter(|j| j.t.is_none() && j.state == State::Queued && !j.stopping) {
            if active >= g.max_active {
                break;
            }
            if links.is_empty() {
                j.error = Some(if capped.is_empty() {
                    "Waiting for a network: none is turned on and connected".into()
                } else {
                    format!("Waiting: the data cap is reached on {}", capped.join(", "))
                });
                continue;
            }
            let login = login_header(&g.logins, &j.url);
            self.start(j, links.clone(), &g.caps, login);
            active += 1;
        }
    }

    /// `login`: the site's Authorization header, sent unless the job's own headers
    /// (a browser's) have one.
    fn start(&self, j: &mut Job, links: Vec<dm_core::Link>, caps: &BTreeMap<String, Cap>, login: Option<(String, String)>) {
        j.state = State::Running;
        j.error = None;
        j.run += 1;
        j.end_run();
        j.nets.clear();
        j.links.clear();
        j.finished = None;
        j.counting = j.run;
        j.retry = None;
        j.run_from = j.done;
        j.parts = None;
        j.note = None;
        j.run_started = Some(Instant::now());
        j.run_urls = std::iter::once(j.url.clone()).chain(j.mirrors.iter().cloned()).fold(Vec::new(), |mut v, u| {
            if !v.contains(&u) {
                v.push(u);
            }
            v
        });
        let (id, run) = (j.id, j.run);
        let me = self.me.clone();
        let opts = Options {
            mirrors: j.mirrors.clone(),
            headers: {
                let mut h = j.headers.clone();
                if let Some(l) = login.filter(|_| !h.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization"))) {
                    h.push(l);
                }
                h
            },
            budgets: caps.iter().map(|(n, c)| (n.clone(), c.budget.clone())).collect(),
            expected_sha256: j.sha256.clone(),
            limits: vec![self.web_limiter.clone(), j.limiter.clone()],
            previous_url: j.moved_from.clone(),
            progress: Some(Arc::new(move |p: &Progress| {
                if let Some(m) = me.upgrade() {
                    m.on_progress(id, run, p);
                }
            })),
            ..self.base.clone()
        };
        let (url, out, me, stream) = (j.url.clone(), j.out.clone(), self.me.clone(), j.stream.clone());
        j.task = Some(self.rt.spawn(async move {
            let r = match stream {
                Some(s) => dm_core::stream::download(&url, &out, &links, opts, s.quality, s.audio.as_deref()).await,
                None => dm_core::download(&url, &out, &links, opts).await,
            };
            if let Some(m) = me.upgrade() {
                m.on_finished(id, run, r);
            }
        }));
    }

    /// Stop a job's run; `then` happens once it has really ended.
    fn stop(&self, j: &mut Job, then: AfterStop) {
        j.run += 1;
        j.end_run();
        j.nets.clear();
        let hash = j.t.as_ref().map(|t| t.info_hash.clone());
        let Some(task) = j.task.take() else {
            match then {
                AfterStop::Remove(Cleanup::Http(out)) => delete_partial(&out),
                // It may still be in the session, paused.
                AfterStop::Remove(c @ Cleanup::Torrent { .. }) => {
                    let me = self.me.clone();
                    self.rt.spawn(async move {
                        if let Some(m) = me.upgrade() {
                            m.cleanup(c).await;
                            m.idle_swarm().await;
                        }
                    });
                }
                AfterStop::Nothing | AfterStop::Restart => {}
            }
            return;
        };
        task.abort();
        j.stopping = true;
        let (id, me) = (j.id, self.me.clone());
        self.rt.spawn(async move {
            let _ = task.await;
            match then {
                AfterStop::Remove(c) => {
                    if let Some(m) = me.upgrade() {
                        m.cleanup(c).await;
                    }
                }
                AfterStop::Nothing | AfterStop::Restart => {
                    if let Some(m) = me.upgrade() {
                        if let Some(h) = &hash {
                            // Out of the session, its files are closed: they can move.
                            m.forget_in_session(h).await;
                        }
                        m.move_now(id).await;
                    }
                }
            }
            if let Some(m) = me.upgrade() {
                {
                    let mut g = m.lock();
                    if let Some(j) = g.jobs.iter_mut().find(|j| j.id == id) {
                        j.stopping = false;
                    }
                    m.pump(&mut g);
                }
                if hash.is_some() {
                    m.idle_swarm().await;
                }
            }
        });
    }

    fn on_progress(&self, id: u64, run: u64, p: &Progress) {
        let mut g = self.lock();
        let Inner { jobs, used, .. } = &mut *g;
        let Some(j) = jobs.iter_mut().find(|j| j.id == id) else { return };
        if j.run != run || j.state != State::Running {
            // Counts that came in late are saved at once: the app may be closing.
            if j.count_late(run, p, used) {
                self.save(&mut g);
            }
            return;
        }
        j.total = p.total;
        j.done = p.done_bytes;
        j.parts = p.parts;
        j.nets = per_network(&p.links);
        j.count_nets(used);
        for (i, u) in j.run_urls.iter().enumerate() {
            let b: u64 = p.links.iter().filter(|l| l.source == i).map(|l| l.bytes).sum();
            let seen = j.seen_servers.entry(u.clone()).or_insert(0);
            *seen = (*seen).max(b);
        }
        j.links = p.links.clone();
        if g.saved_at.elapsed() >= SAVE_EVERY {
            self.save(&mut g);
        }
    }

    fn on_finished(&self, id: u64, run: u64, r: Result<Summary, dm_core::Error>) {
        let scanner = r.is_ok().then(after::system_scanner).flatten();
        let mut g = self.lock();
        let Inner { jobs, logins, .. } = &mut *g;
        let Some(j) = jobs.iter_mut().find(|j| j.id == id) else { return };
        let ok = r.is_ok();
        // A run that was stopped (paused, restarted) as it ended: its failure doesn't
        // count, but a finished file does, or resuming would find it already there.
        if j.run != run && r.is_err() {
            return;
        }
        if j.run == run {
            j.task = None;
        }
        match r {
            Ok(s) => {
                // The final count of the run that finished (its last progress report
                // can be up to half a second old).
                if j.run == run {
                    for n in per_network(&s.links) {
                        let seen = j.seen.entry(n.name.clone()).or_insert(0);
                        *seen = (*seen).max(n.bytes);
                    }
                    for (i, u) in j.run_urls.iter().enumerate() {
                        let b: u64 = s.links.iter().filter(|l| l.source == i).map(|l| l.bytes).sum();
                        let seen = j.seen_servers.entry(u.clone()).or_insert(0);
                        *seen = (*seen).max(b);
                    }
                    j.links = s.links.clone();
                }
                j.end_run();
                j.nets.clear();
                let secs = j.active_secs.max(1e-3);
                let fetched: u64 = j.net_bytes.values().sum();
                j.state = State::Done;
                j.tries = 0;
                // A stream's file is named for what it holds (.ts, .mp4).
                j.out = s.path;
                j.also = s.also;
                j.note = s.note;
                j.total = Some(s.bytes);
                j.done = s.bytes;
                j.completed = Some(now_secs());
                j.finished = Some(Finished {
                    secs,
                    bps: fetched.min(s.bytes) as f64 * 8.0 / secs,
                    resumed: s.bytes.saturating_sub(fetched),
                });
            }
            Err(e) => {
                j.end_run();
                j.nets.clear();
                // Every network it had ran out of data: it waits for one (pump says why),
                // rather than failing.
                let out_of_data = matches!(&e, dm_core::Error::AllLinksFailed(why)
                    if why.split("; ").all(|w| w.ends_with(DATA_CAP_REACHED)));
                if out_of_data {
                    j.state = State::Queued;
                    j.error = None;
                } else {
                    j.state = State::Failed;
                    j.error = Some(match &e {
                        dm_core::Error::Status(401) if login_header(logins, &j.url).is_some() => {
                            "The server turned the login down: right-click → Log in to this site to change it".into()
                        }
                        dm_core::Error::Status(401) => {
                            "The server wants a user name and password: right-click → Log in to this site".into()
                        }
                        _ => e.to_string(),
                    });
                    if retryable(&e) {
                        if j.done > j.run_from {
                            j.tries = 0;
                        }
                        j.tries += 1;
                        let waits = self.retry_waits.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        if let Some(&wait) = waits.get(j.tries as usize - 1) {
                            j.retry = Some((j.run, Instant::now() + wait));
                            let me = self.me.clone();
                            self.rt.spawn(async move {
                                tokio::time::sleep(wait).await;
                                if let Some(m) = me.upgrade() {
                                    m.retry_due(id, run);
                                }
                            });
                        }
                    }
                }
            }
        }
        let name = || j.out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        // Scanned and unpacked like any finished file, even one that finished as it was
        // paused.
        let finished = ok && j.state == State::Done && j.t.is_none();
        let notice = match j.state {
            State::Done if j.run == run => Some(Notice::Finished { id, name: name() }),
            State::Failed if j.retry.is_none() => {
                Some(Notice::Failed { id, name: name(), error: j.error.clone().unwrap_or_default() })
            }
            _ => None,
        };
        if let Some(n) = notice {
            self.notice(g.notify, n);
        }
        if finished {
            self.after_finished(&mut g, id, scanner);
        }
        self.pump(&mut g);
        self.save(&mut g);
        self.check_done(&mut g);
    }

    /// A failed download's wait is over: try it again, unless something changed it.
    fn retry_due(&self, id: u64, run: u64) {
        let mut g = self.lock();
        let Some(j) = g.jobs.iter_mut().find(|j| j.id == id) else { return };
        if j.state != State::Failed || j.retry.map(|(r, _)| r) != Some(run) {
            return;
        }
        j.retry = None;
        j.state = State::Queued;
        j.error = None;
        self.pump(&mut g);
        self.save(&mut g);
    }

    /// Waits between tries of a failed download (tests make them short).
    pub fn set_retry_waits(&self, waits: Vec<Duration>) {
        *self.retry_waits.lock().unwrap_or_else(|e| e.into_inner()) = waits;
    }

    /// Settings for BitTorrent sessions made from now on (tests use loopback peers).
    pub fn set_torrent_options(&self, o: TorrentOptions) {
        *self.torrent_opts.lock().unwrap_or_else(|e| e.into_inner()) = o;
    }

    /// A torrent's name, size and files, without starting it or using the network.
    pub fn torrent_info(&self, src: &torrents::Source) -> Result<Info, String> {
        torrents::inspect(src)
    }

    /// Queue a torrent. Returns its id, or why it can't be added.
    pub fn add_torrent(&self, nt: NewTorrent) -> Result<u64, String> {
        let info = torrents::inspect(&nt.source)?;
        if let Some(o) = &nt.only_files {
            if o.is_empty() {
                return Err("Pick at least one file.".into());
            }
            if let Some(bad) = o.iter().find(|i| !info.files.iter().any(|f| f.index == **i)) {
                return Err(format!("The torrent has no file number {bad}"));
            }
        }
        SeedRule { ratio: nt.seed_ratio, time: nt.seed_time }.check()?;
        let folder = match nt.folder.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(f) => PathBuf::from(f),
            None => self.lock().folder.clone().unwrap_or_else(|| self.folder.clone()),
        };
        std::fs::create_dir_all(&folder).map_err(|e| format!("Can't use folder {}: {e}", folder.display()))?;
        let mut g = self.lock();
        if g.jobs.iter().any(|j| j.t.as_ref().is_some_and(|t| t.info_hash == info.info_hash)) {
            return Err("This torrent is already in the list.".into());
        }
        let t = Tor::new(&info, folder, nt.only_files, nt.seed_ratio, nt.seed_time);
        let id = g.next_id;
        g.next_id += 1;
        let mut j = Job::new(id, info.magnet.clone().unwrap_or_default(), Vec::new(), None, t.folder.join(&t.name));
        j.total = info.total.filter(|_| t.only_files.is_none()).or_else(|| {
            let o = t.only_files.as_ref()?;
            Some(t.files.iter().filter(|f| o.contains(&f.index)).map(|f| f.size).sum())
        });
        j.t = Some(t);
        if nt.paused {
            j.state = State::Paused;
        }
        g.jobs.push(j);
        self.pump(&mut g);
        self.save(&mut g);
        Ok(id)
    }

    /// The network torrents use: the first turned-on, connected network that isn't
    /// metered (see [`metered`]). None if there isn't one; torrents then wait (they
    /// never use metered or mobile data in this version).
    fn torrent_net(&self, g: &mut Inner) -> Option<Net> {
        let nets = self.networks(g);
        nets.iter()
            .filter(|n| n.usable && !g.off.contains(&n.name) && !metered(n) && !g.capped(&n.name))
            .find_map(|n| Some(Net { name: n.name.clone(), index: n.index, ip: n.ipv4?, device: n.device.clone(), gateway: n.gateway }))
    }

    /// The other networks torrents' peers are reached over, besides `own` (which keeps
    /// the listener, the DHT and trackers): every other turned-on, connected network
    /// with data left that isn't metered, and the metered ones too if the user allows
    /// it. Peers reached over a metered one are never uploaded to.
    fn torrent_paths(&self, g: &mut Inner, own: &Net) -> Vec<DmPath> {
        let bind = self.torrent_opts.lock().unwrap_or_else(|e| e.into_inner()).bind;
        let nets = self.networks(g);
        nets.iter()
            .filter(|n| n.usable && n.name != own.name && !g.off.contains(&n.name) && !g.capped(&n.name))
            .filter(|n| g.torrent_metered || !metered(n))
            .filter_map(|n| {
                Some(DmPath {
                    name: n.name.clone(),
                    // As the session binds its own (see `torrents::new_session`).
                    bind_device_name: bind
                        .then(|| if cfg!(windows) { n.index.to_string() } else { n.device.clone() })
                        .filter(|d| !d.is_empty()),
                    local_ip: Some(IpAddr::V4(n.ipv4?)),
                    upload: !metered(n),
                    ipv6: bind && n.ipv6.is_some(),
                })
            })
            .collect()
    }

    /// Charge each network's cap for what torrents received over it since last time,
    /// as the session `s` (on network `own`) counts it, and give the session the room
    /// each has left. Received bytes the cap wasn't charged for yet count against the
    /// room in the session, so none slip through between a count and the room (as they
    /// did when caps were charged from each torrent's own once-a-second count). Under
    /// the lock, so the room set is never older than the charge.
    fn charge_torrents(&self, s: &Session, own: &str) {
        let g = self.lock();
        for (net, got) in s.dm_take_received() {
            if let Some(c) = g.caps.get(net.as_deref().unwrap_or(own)) {
                c.budget.spend(got);
            }
        }
        let room = |n: &str| g.caps.get(n).map(|c| c.budget.room());
        s.dm_set_room(None, room(own));
        for p in &g.tpaths {
            s.dm_set_room(Some(&p.name), room(&p.name));
        }
    }

    fn pump_torrents(&self, g: &mut Inner, wait: Option<&str>) {
        let tnet = self.torrent_net(g);
        if tnet != g.tnet {
            // Their network changed: runs on the old one start again on the new one.
            for j in g.jobs.iter_mut().filter(|j| j.t.is_some() && j.task.is_some()) {
                j.state = State::Queued;
                self.stop(j, AfterStop::Restart);
            }
            g.tnet = tnet.clone();
        }
        // The others change without a restart: one taken away (turned off, out of data)
        // has its peers dropped; the session's own network stays.
        let paths = match &tnet {
            Some(n) => self.torrent_paths(g, n),
            None => Vec::new(),
        };
        if paths != g.tpaths {
            g.tpaths = paths;
            let me = self.me.clone();
            self.rt.spawn(async move {
                let Some(m) = me.upgrade() else { return };
                let sw = m.swarm.lock().await;
                if let Some((n, s)) = &*sw {
                    // What came over a network about to go is charged first.
                    m.charge_torrents(s, &n.name);
                    // The latest list, whatever order these tasks run in.
                    let p = m.lock().tpaths.clone();
                    let _ = s.dm_set_paths(p);
                    m.charge_torrents(s, &n.name);
                }
            });
        }
        for j in g.jobs.iter_mut().filter(|j| j.t.is_some() && j.state == State::Queued && !j.stopping) {
            if let Some(why) = wait {
                j.error = Some(why.to_string());
                continue;
            }
            match &tnet {
                Some(net) => self.start_torrent(j, net.clone()),
                None => {
                    j.error = Some(
                        "Waiting for a network that isn't metered or a phone or mobile connection, and has data left (torrents don't run on metered or mobile data alone)"
                            .into(),
                    )
                }
            }
        }
    }

    fn start_torrent(&self, j: &mut Job, net: Net) {
        j.state = State::Running;
        j.error = None;
        j.run += 1;
        j.end_run();
        j.nets.clear();
        j.run_started = Some(Instant::now());
        let Some(t) = j.t.as_mut() else { return };
        t.net = Some(net.name.clone());
        t.seeding = false;
        let add = match (&t.meta, &t.magnet) {
            (Some(b), _) => AddTorrent::from_bytes(b.as_slice().to_vec()),
            (None, Some(m)) => AddTorrent::from_url(m.clone()),
            (None, None) => {
                j.state = State::Failed;
                j.error = Some("The torrent's metadata is missing (its .torrent copy was deleted?)".into());
                return;
            }
        };
        let peers = self.torrent_opts.lock().unwrap_or_else(|e| e.into_inner()).initial_peers.clone();
        let opts = AddTorrentOptions {
            output_folder: Some(t.out_folder().display().to_string()),
            only_files: t.only_files.clone(),
            // Resume (or seed) from the files already there.
            overwrite: true,
            initial_peers: (!peers.is_empty()).then_some(peers),
            dm_file_order: Some(t.file_order()),
            // The list as the user has it (trackers can be added and removed).
            dm_trackers: Some(t.trackers.clone()),
            ratelimits: t.limits.config(),
            dm_super_seed: t.super_seed,
            dm_nets_off: t.nets_off.clone(),
            ..Default::default()
        };
        // Asked to check every file: what fast resume noted goes first. (A stopped
        // torrent is out of the session, so nothing holds the note.)
        if std::mem::take(&mut t.recheck)
            && let Some(f) = self.keep().and_then(|k| torrents::pieces_file(&k, &t.info_hash))
        {
            let _ = std::fs::remove_file(f);
        }
        let (id, run, me) = (j.id, j.run, self.me.clone());
        j.task = Some(self.rt.spawn(async move {
            let r = Self::run_torrent(me.clone(), id, run, net, add, opts).await;
            if let (Err(e), Some(m)) = (r, me.upgrade()) {
                m.on_torrent_failed(id, run, e);
            }
        }));
    }

    async fn run_torrent(
        me: Weak<Manager>,
        id: u64,
        run: u64,
        net: Net,
        add: AddTorrent<'static>,
        opts: AddTorrentOptions,
    ) -> Result<(), String> {
        let session = me.upgrade().ok_or("closing")?.swarm_for(&net).await?;
        // What this run fetches and uploads counts from 0, except for a torrent still
        // live from before, whose counters go on from where they are now. (Taken at the
        // first reading instead, data that came before it would never be counted.)
        let (handle, meter) = match session.add_torrent(add, Some(opts)).await.map_err(|e| format!("{e:#}"))? {
            AddTorrentResponse::Added(_, h) => (h, Meter::default()),
            AddTorrentResponse::AlreadyManaged(_, h) => {
                if h.is_paused() {
                    session.unpause(&h).await.map_err(|e| format!("{e:#}"))?;
                    (h, Meter::default())
                } else {
                    let m = Meter::from_now(&h);
                    (h, m)
                }
            }
            AddTorrentResponse::ListOnly(_) => return Err("librqbit only listed the torrent".into()),
        };
        let mut meter = meter;
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tick.tick().await;
            let snap = torrents::snapshot(&handle, &mut meter, &net.name);
            let Some(m) = me.upgrade() else { return Ok(()) };
            // Caps charged for what came (after the snapshot: no less than it counts).
            m.charge_torrents(&session, &net.name);
            match m.on_torrent(id, run, snap, || torrents::meta_bytes(&handle)) {
                Next::Go => {
                    // What each network's cap has room for, uploads charged too:
                    // requests over it fit.
                    m.charge_torrents(&session, &net.name);
                }
                Next::Stop => {
                    // Out of the session, so its files aren't held open.
                    let _ = session.delete(handle.id().into(), false).await;
                    drop(m);
                    if let Some(m) = me.upgrade() {
                        m.idle_swarm().await;
                    }
                    return Ok(());
                }
                Next::Gone => return Ok(()),
            }
        }
    }

    /// The session bound to `net`, made (and an old one on another network stopped)
    /// if need be.
    /// The folder dm keeps its state in (beside the queue's file), if it keeps any.
    fn keep(&self) -> Option<PathBuf> {
        self.store.as_ref().and_then(|s| s.parent()).map(Path::to_path_buf)
    }

    async fn swarm_for(&self, net: &Net) -> Result<Arc<Session>, String> {
        let mut sw = self.swarm.lock().await;
        if let Some((n, s)) = &*sw {
            if n == net {
                return Ok(s.clone());
            }
            self.charge_torrents(s, &n.name);
            s.stop().await;
            *sw = None;
            self.end_forward().await;
        }
        let opts = self.torrent_opts.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let (limits, listen, block) = {
            let g = self.lock();
            (Self::torrent_rate(&g), g.listen, g.block.list.clone())
        };
        let s = torrents::new_session(net, &opts, limits, listen, block, self.folder.clone(), self.keep().as_deref()).await?;
        s.dm_set_encryption(self.lock().encryption);
        let paths = self.lock().tpaths.clone();
        s.dm_set_paths(paths).map_err(|e| format!("{e:#}"))?;
        self.charge_torrents(&s, &net.name);
        let port = s.listen_addr().map(|a| a.port());
        self.lock().listening = port;
        if let Some(port) = port {
            let me = self.me.clone();
            let report = move |st: crate::natpmp::State| {
                if let Some(m) = me.upgrade() {
                    m.lock().forwarded = Some(st.describe());
                }
            };
            *self.forward.lock().unwrap_or_else(|e| e.into_inner()) = torrents::start_natpmp(net, &opts, listen, port, report);
        }
        *sw = Some((net.clone(), s.clone()));
        Ok(s)
    }

    /// The session has stopped: so does the port's forwarding (the router is told).
    async fn end_forward(&self) {
        let f = self.forward.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(f) = f {
            f.stop().await;
        }
        let mut g = self.lock();
        g.listening = None;
        g.forwarded = None;
    }

    /// Take a stopped torrent out of the session (its files are closed; resuming adds
    /// it again, and librqbit checks the data already on disk).
    async fn forget_in_session(&self, hash: &str) {
        let sw = self.swarm.lock().await;
        let Some((_, s)) = &*sw else { return };
        let Ok(id) = librqbit_core::hash_id::Id20::from_str(hash) else { return };
        let _ = s.delete(id.into(), false).await;
    }

    /// With no torrent running or sharing, stop the session: no DHT or listener left
    /// running while torrents are idle. The next torrent starts a new one.
    async fn idle_swarm(&self) {
        let mut sw = self.swarm.lock().await;
        let busy = self.lock().jobs.iter().any(|j| j.t.is_some() && (j.task.is_some() || j.stopping));
        if busy {
            return;
        }
        if let Some((n, s)) = sw.take() {
            self.charge_torrents(&s, &n.name);
            s.stop().await;
            self.end_forward().await;
        }
    }

    async fn cleanup(&self, c: Cleanup) {
        match c {
            Cleanup::Http(out) => delete_partial(&out),
            Cleanup::Torrent { hash, delete } => {
                {
                    let sw = self.swarm.lock().await;
                    if let (Some((_, s)), Ok(id)) = (&*sw, librqbit_core::hash_id::Id20::from_str(&hash)) {
                        let _ = s.delete(id.into(), false).await;
                    }
                }
                if let Some((folder, files, own)) = delete {
                    torrents::delete_files(&folder, &files, own);
                }
                // What fast resume knew of it goes too.
                if let Some(f) = self.keep().and_then(|k| torrents::pieces_file(&k, &hash)) {
                    let _ = std::fs::remove_file(f);
                }
            }
        }
    }

    /// A running torrent's report. `meta` gives its .torrent bytes (asked for only
    /// until they are known).
    fn on_torrent(&self, id: u64, run: u64, s: Snapshot, meta: impl FnOnce() -> Option<Vec<u8>>) -> Next {
        let mut g = self.lock();
        let notify = g.notify;
        let Inner { jobs, used, caps, .. } = &mut *g;
        let Some(j) = jobs.iter_mut().find(|j| j.id == id && j.run == run) else { return Next::Gone };
        if !matches!(j.state, State::Running | State::Done) || j.t.is_none() {
            return Next::Gone;
        }
        if let Some(e) = s.error {
            j.end_run();
            j.nets.clear();
            j.task = None;
            j.state = State::Failed;
            j.error = Some(e);
            self.save(&mut g);
            self.check_done(&mut g);
            return Next::Gone;
        }
        let net = j.t.as_ref().and_then(|t| t.net.clone()).unwrap_or_default();
        if j.t.as_ref().is_some_and(|t| t.meta.is_none()) {
            // A magnet's metadata has arrived: keep it, and learn the files.
            if let Some(b) = meta()
                && let (Ok(info), Some(t)) = (torrents::parse_meta(&b), j.t.as_mut()) {
                    t.files = info.files;
                    t.trackers.extend(info.trackers.into_iter().filter(|u| !t.trackers.contains(u)).collect::<Vec<_>>());
                    t.meta = Some(Arc::new(b));
                }
        }
        if s.total > 0 {
            j.total = Some(s.total);
        }
        j.done = s.done;
        // Each network it went over, the session's own first.
        j.nets = s
            .nets
            .iter()
            .map(|n| NetLive { name: n.name.clone(), bps: n.down_bps, connections: n.connections, bytes: n.down, note: None })
            .collect();
        if j.nets.is_empty() {
            j.nets = vec![NetLive { name: net.clone(), bps: s.down_bps, connections: s.connected, bytes: s.fetched, note: None }];
        }
        j.count_nets(used);
        let total = j.total;
        let t = j.t.as_mut().expect("torrent");
        // A cap counts both ways: a carrier charges for uploads too. What came is
        // charged from the session's own count (`charge_torrents`), what went from here.
        let mut out_of_data = false;
        for n in &s.nets {
            let last = t.run_up_nets.insert(n.name.clone(), n.up).unwrap_or(0);
            let up = n.up.saturating_sub(last);
            if let Some(c) = caps.get(&n.name) {
                c.budget.spend(up);
                out_of_data |= c.reached();
            }
        }
        t.run_up = s.uploaded;
        t.up_bps = s.up_bps;
        t.connected = s.connected;
        t.seen = s.seen;
        t.peers = s.peers;
        t.file_done = s.file_done;
        if s.piece_count > 0 {
            t.piece_map = s.pieces;
            t.piece_count = s.piece_count;
        }
        t.checking = s.checking;
        // A finished torrent whose files turn out incomplete (checked again, or changed
        // on disk) downloads again.
        if j.state == State::Done && !s.finished && !s.checking {
            j.state = State::Running;
            t.count_seeding(false);
            t.seeding = false;
        }
        let j_done = s.finished && !s.checking && j.state == State::Running;
        // Finished before, and nothing fetched since (started to share again, or checked
        // again): finished as it was, without telling the user twice.
        let again = j_done && j.finished.is_some() && j.seen.values().all(|b| *b == 0);
        if again {
            // As below: time spent sharing (or checking) isn't download time.
            j.run_started = None;
            j.state = State::Done;
        } else if j_done {
            // Finished: the download's time stops here (sharing isn't counted).
            if let Some(st) = j.run_started.take() {
                j.active_secs += st.elapsed().as_secs_f64();
            }
            let secs = j.active_secs.max(1e-3);
            let fetched: u64 = j.net_bytes.values().sum::<u64>() + j.seen.values().sum::<u64>();
            let size = total.unwrap_or(s.done);
            j.state = State::Done;
            j.completed = Some(now_secs());
            j.finished = Some(Finished {
                secs,
                bps: fetched.min(size) as f64 * 8.0 / secs,
                resumed: size.saturating_sub(fetched),
            });
            let name = j.t.as_ref().map(|t| t.name.clone()).unwrap_or_default();
            self.notice(notify, Notice::Finished { id, name });
        }
        let mut next = Next::Go;
        if j.state == State::Done {
            let t = j.t.as_mut().expect("torrent");
            t.count_seeding(t.seeding);
            t.seeding = t.wants_seeding(total);
            if t.seeding && t.seed_mark.is_none() {
                t.seed_mark = Some(Instant::now());
            }
            if !t.seeding {
                j.end_run();
                j.nets.clear();
                j.task = None;
                next = Next::Stop;
            }
        }
        if !matches!(next, Next::Go) || g.saved_at.elapsed() >= SAVE_EVERY {
            self.save(&mut g);
        }
        if matches!(next, Next::Stop) || out_of_data {
            // Out of data: torrents move to another network, or wait.
            self.pump(&mut g);
        }
        if j_done && !again {
            self.check_done(&mut g);
        }
        next
    }

    fn on_torrent_failed(&self, id: u64, run: u64, e: String) {
        let mut g = self.lock();
        let Some(j) = g.jobs.iter_mut().find(|j| j.id == id && j.run == run) else { return };
        j.end_run();
        j.nets.clear();
        j.task = None;
        j.state = State::Failed;
        j.error = Some(e.clone());
        let name = j.t.as_ref().map(|t| t.name.clone()).unwrap_or_default();
        self.notice(g.notify, Notice::Failed { id, name, error: e });
        self.save(&mut g);
        self.check_done(&mut g);
    }

    fn save(&self, g: &mut Inner) {
        g.saved_at = Instant::now();
        let Some(path) = &self.store else { return };
        let meta_dir = path.parent().unwrap_or(Path::new(".")).join("torrents");
        let saved = Saved {
            jobs: g
                .jobs
                .iter()
                .map(|j| SavedJob {
                    headers: j.headers.iter().filter(|(k, _)| !secret_header(k)).cloned().collect(),
                    sealed: {
                        let secret: Vec<&(String, String)> = j.headers.iter().filter(|(k, _)| secret_header(k)).collect();
                        if secret.is_empty() {
                            None
                        } else {
                            serde_json::to_vec(&secret).ok().and_then(|b| crate::secret::seal(&b))
                        }
                    },
                    limit: j.limit,
                    moved_from: j.moved_from.clone(),
                    tags: j.tags.clone(),
                    stream: j.stream.clone(),
                    note: j.note.clone(),
                    after: j.after.clone(),
                    also: j.also.clone(),
                    id: j.id,
                    url: j.url.clone(),
                    mirrors: j.mirrors.clone(),
                    sha256: j.sha256.clone(),
                    out: j.out.clone(),
                    state: j.state,
                    error: j.error.clone(),
                    total: j.total,
                    done: j.done,
                    finished: j.finished.clone(),
                    added: j.added,
                    completed: j.completed,
                    active_secs: j.active_secs(),
                    net_bytes: {
                        let mut m = j.net_bytes.clone();
                        for (n, b) in &j.seen {
                            *m.entry(n.clone()).or_insert(0) += b;
                        }
                        m
                    },
                    server_bytes: {
                        let mut m = j.server_bytes.clone();
                        for (u, b) in &j.seen_servers {
                            *m.entry(u.clone()).or_insert(0) += b;
                        }
                        m
                    },
                    torrent: j.t.as_ref().map(|t| SavedTorrent {
                        info_hash: t.info_hash.clone(),
                        magnet: t.magnet.clone(),
                        meta_file: t.meta.as_ref().and_then(|b| {
                            let f = meta_dir.join(format!("{}.torrent", t.info_hash));
                            if !f.exists() {
                                std::fs::create_dir_all(&meta_dir).ok()?;
                                std::fs::write(&f, b.as_slice()).ok()?;
                            }
                            Some(f)
                        }),
                        folder: t.folder.clone(),
                        name: t.name.clone(),
                        single_file: t.single_file,
                        files: t.files.clone(),
                        only_files: t.only_files.clone(),
                        trackers: t.trackers.clone(),
                        seed_ratio: t.seed_ratio,
                        seed_time: t.seed_time,
                        seeded_secs: t.seeded_secs + t.seed_mark.map_or(0.0, |m| m.elapsed().as_secs_f64()),
                        priority: t.priority.clone(),
                        limits: t.limits,
                        uploaded: t.uploaded(),
                        super_seed: t.super_seed,
                        nets_off: t.nets_off.clone(),
                    }),
                })
                .collect(),
            off: g.off.clone(),
            max_active: g.max_active,
            used: g.used.clone(),
            groups: g.groups.clone(),
            lookup_network: g.lookup_network.clone(),
            browser_ask: Some(g.browser_ask),
            close_to_tray: Some(g.close_to_tray),
            caps: g.caps.iter().map(|(n, c)| (n.clone(), c.saved())).collect(),
            schedule: g.schedule,
            torrent_limits: g.torrent_limits,
            encryption: Some(g.encryption),
            torrent_metered: g.torrent_metered,
            slow: g.slow,
            listen: g.listen,
            seed_default: g.seed_default,
            watch: g.watch.clone(),
            feeds: g.feeds.saved(),
            search_sources: search::saved(&g.sources),
            web_limit: g.web_limit,
            folder: g.folder.clone(),
            by_category: g.by_category,
            notify: Some(g.notify),
            language: g.language.clone(),
            after: Some(g.after.clone()),
            clipboard: Some(g.clipboard),
            proxy: g.proxy.clone(),
            proxy_pass: g.proxy_pass.as_deref().and_then(|p| crate::secret::seal(p.as_bytes())),
            proxy_skip: g.proxy_skip.clone(),
            logins: g
                .logins
                .iter()
                .filter_map(|(site, l)| {
                    let sealed = crate::secret::seal(l.pass.as_bytes())?;
                    Some(SavedLogin { site: site.clone(), user: l.user.clone(), sealed })
                })
                .collect(),
            remote: Some(g.remote.saved()),
            blocklist: g.block.source.clone(),
            blocklist_updated: g.block.updated,
        };
        let Ok(bytes) = serde_json::to_vec_pretty(&saved) else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

/// A phone's USB tether, or a mobile-broadband adapter: often metered.
fn check_limit(limit: Option<u32>) -> Result<(), String> {
    match limit {
        Some(v) if v < MIN_WEB_LIMIT => Err(format!("A speed limit must be at least {} KiB/s", MIN_WEB_LIMIT / 1024)),
        _ => Ok(()),
    }
}

/// Worth trying again later: the network or the server had trouble. Not a missing or
/// forbidden file, a wrong checksum or a problem on this computer.
fn retryable(e: &dm_core::Error) -> bool {
    use dm_core::Error as E;
    match e {
        E::Status(s) => *s == 408 || *s == 425 || *s == 429 || *s >= 500,
        E::Unreachable(_) | E::AllLinksFailed(_) | E::Protocol(_) => true,
        E::NoLinks
        | E::RemoteChanged
        | E::Checksum { .. }
        | E::Client(_)
        | E::ProxyLogin
        | E::Exists(_)
        | E::Io(_)
        | E::Unsupported(_)
        | E::Remote(_) => false,
    }
}

/// Data on `n` costs, as far as dm can tell: the system says it's metered, or it looks
/// like a phone or mobile connection (whose plan usually is, whatever the system says).
/// Only needed work goes over it: no endgame copies, lookups, server tests, torrents,
/// feeds, searches or remote control.
fn metered(n: &LinkInfo) -> bool {
    n.metered == Some(true) || looks_mobile(n)
}

/// Of the networks a lookup may use, the first not metered; else the first metered
/// one that isn't a phone's mobile data (Wi-Fi the system calls metered, as Android
/// does a hotspot's); else mobile data. Before, with every network metered the first
/// in the list won, and on a phone that was its mobile data while Wi-Fi was there.
fn lookup_pick<'a>(ok: &[&'a LinkInfo]) -> Option<&'a LinkInfo> {
    // min_by_key keeps the first of equals, so the list's own order breaks ties.
    ok.iter().copied().min_by_key(|n| (metered(n), looks_mobile(n)))
}

fn looks_mobile(n: &LinkInfo) -> bool {
    // On a phone Android says which networks are cellular. The words below are for a
    // phone tethered to a computer, and "android" would match the phone's own Wi-Fi.
    if cfg!(target_os = "android") {
        return n.kind == "cellular";
    }
    // Windows describes the adapter; Linux gives its driver (rndis_host, cdc_ether and
    // cdc_ncm for Android tethering, ipheth for an iPhone, qmi_wwan/cdc_mbim for a
    // modem); macOS names the service ("iPhone USB").
    let d = format!("{} {}", n.description.as_deref().unwrap_or(""), n.name).to_ascii_lowercase();
    let dev = n.device.to_ascii_lowercase();
    ["remote ndis", "rndis", "mobile", "cellular", "wwan", "broadband", "iphone", "android", "ipheth", "cdc_ether", "cdc_ncm", "cdc_mbim"]
        .iter()
        .any(|k| d.contains(k))
        || ["usb", "wwan", "wwp", "rmnet"].iter().any(|p| dev.starts_with(p))
        || n.kind.to_ascii_lowercase().contains("wwan")
}

/// A web download's files on disk: the file (and a stream's other files) when
/// finished; else its partial file, its journal and a stream's segments, those there.
fn web_files(j: &Job) -> Vec<PathBuf> {
    let out = &j.out;
    let all = if j.state == State::Done {
        std::iter::once(out.clone()).chain(j.also.iter().cloned()).collect::<Vec<_>>()
    } else {
        vec![dm_core::part_path(out), dm_core::journal_path(out), dm_core::hls::parts_dir(out)]
    };
    all.into_iter().filter(|p| p.exists()).collect()
}

/// Move files (or folders) into a folder, keeping their names. All or nothing: nothing
/// moves if one is already there, and after a failure those moved go back.
fn move_into_folder(paths: &[PathBuf], to: &Path) -> Result<(), String> {
    let dest = |p: &Path| p.file_name().map(|n| to.join(n)).ok_or_else(|| format!("{} has no name", p.display()));
    for p in paths {
        let d = dest(p)?;
        if d.exists() {
            return Err(format!("{} is already there", d.display()));
        }
    }
    let mut moved: Vec<(&Path, PathBuf)> = Vec::new();
    for p in paths {
        let d = dest(p)?;
        if let Err(e) = torrents::move_path(p, &d) {
            for (from, d) in moved.iter().rev() {
                let _ = torrents::move_path(d, from);
            }
            return Err(format!("Can't move {}: {e}", p.display()));
        }
        moved.push((p, d));
    }
    Ok(())
}

fn delete_partial(out: &Path) {
    let _ = std::fs::remove_file(dm_core::part_path(out));
    let _ = std::fs::remove_file(dm_core::journal_path(out));
    // A stream's segments.
    let _ = std::fs::remove_dir_all(dm_core::hls::parts_dir(out));
}

/// One entry per network: with mirrors the engine reports each (network, server)
/// pair, added up here.
fn per_network(links: &[LinkProgress]) -> Vec<NetLive> {
    let mut out: Vec<NetLive> = Vec::new();
    for l in links {
        let i = match out.iter().position(|n| n.name == l.name) {
            Some(i) => i,
            None => {
                out.push(NetLive { name: l.name.clone(), bps: 0.0, connections: 0, bytes: 0, note: None });
                out.len() - 1
            }
        };
        let n = &mut out[i];
        n.bytes += l.bytes;
        if l.disabled.is_none() {
            n.bps += l.bps;
            n.connections += l.connections;
        }
        if l.throttled {
            n.note = Some("server rate-limited it".into());
        }
    }
    for n in &mut out {
        let mine: Vec<&LinkProgress> = links.iter().filter(|l| l.name == n.name).collect();
        if let Some(why) = mine.iter().all(|l| l.disabled.is_some()).then(|| mine[0].disabled.clone()).flatten() {
            n.note = Some(format!("dropped: {why}"));
        }
    }
    out
}

mod after;
pub use after::{AfterSettings, AfterView, ScanWith};
mod blocklist;
mod create;
mod feeds;
mod listio;
pub use listio::{ImportReport, Removed};
mod remote;
mod search;
mod slow;
mod stream;
mod tags;
pub use blocklist::BlockView;
pub use create::{CreatedView, MakingView, NewCreate};
pub use remote::{private_peer, Bind, LoginError, RemoteView, DEFAULT_PORT as REMOTE_PORT};
pub use feeds::{FeedView, FeedsView, ItemView, Matched};
pub use slow::{SlowLimits, SlowView};
pub use stream::Stream;
pub use search::{Asked, Fetched, SearchHit, SearchResults, SearchSourceView};

#[cfg(test)]
mod tests;
