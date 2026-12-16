//! Segmented, multi-link HTTP(S) download engine.
//!
//! Flow:
//! 1. **Probe race:** every link requests the first needed chunk at once; the first
//!    response wins and its body *is* that chunk, so the fastest link starts writing
//!    immediately (low time-to-first-byte) and no probe round trip is wasted.
//! 2. **Speed-sized requests:** each link runs up to `connections_per_link` workers. A
//!    worker asks for a run of chunks worth about `SPAN_TIME` at its own measured speed
//!    (less near the end, so every link finishes together), and sends its next request
//!    just before the current one ends, so there is no idle round trip. Because no
//!    request is much longer than that, work rarely has to be taken from a running
//!    request, which would mean cutting its connection and wasting the bytes in flight.
//! 3. **Slow links step aside:** near the end, a link that would finish a chunk later
//!    than the faster links can clear all remaining work leaves it to them.
//! 4. **Endgame:** an idle worker duplicates a chunk another link is fetching only if
//!    it would clearly finish first (e.g. that link stalled), and asks only for the
//!    part not yet received. A metered link ([`Link::metered`]) makes no duplicates,
//!    only rescues a chunk that has received nothing for a while.
//! 5. **Safe stitching:** every later range request carries `If-Range`; a `200` reply
//!    means the file changed on the server, so the download restarts instead of mixing
//!    versions.
//! 6. **Resume:** finished chunks are recorded in a journal next to the part file.

use crate::fileio::write_all_at;
use crate::journal::{journal_path, part_path, Journal};
use crate::links::Link;
use crate::ratelimit::RateLimit;
use bytes::{Bytes, BytesMut};
use futures_util::future::select_all;
use reqwest::{header, Client, Response, StatusCode};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

const WRITE_BUF: usize = 256 * 1024;
/// Endgame only duplicates a chunk that has been in flight at least this long...
const ENDGAME_MIN_AGE: Duration = Duration::from_millis(500);
/// ...whose current copy is estimated to need at least this much longer...
const ENDGAME_MIN_ETA: Duration = Duration::from_secs(1);
/// ...and only if the duplicate is expected to take at most this fraction of that.
const ENDGAME_MAX_RATIO: f64 = 0.5;
/// A chunk with no byte for this long counts as stalled; any link may duplicate it.
const STALL: Duration = Duration::from_secs(2);
/// Target length of one request, in time at the worker's own speed. Shorter means
/// more requests; longer means more to undo if a network slows down.
const SPAN_TIME: f64 = 2.0;
/// On a network the server has rate-limited, use fewer, longer requests.
const SPAN_TIME_THROTTLED: f64 = 8.0;
/// A link steps aside near the end only if the others are at least this much faster
/// per connection.
const DECLINE_SPEED_RATIO: f64 = 2.0;
/// The step-aside rule judges speeds over this long: the bytes a link brought in it,
/// over the time its connections spent streaming.
const STEADY_WINDOW: Duration = Duration::from_secs(3);
/// ...once its connections have streamed at least this long (connection-seconds) in it.
const STEADY_MIN_STREAMING: f64 = 0.5;
/// Another connection is only added if the last one raised the link's speed this much.
const RAMP_MIN_GAIN: f64 = 1.10;
/// Consecutive "slow down" replies (429/503) before a link is given up on (≈ 3 min of
/// exponential back-off).
const MAX_THROTTLES: u32 = 10;
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// After the server pushes back, wait this long before trying another connection again.
const RAMP_HOLD: Duration = Duration::from_secs(10);
/// With mirrors, how long a mirror's first answer waits for the URL asked for to
/// answer (that URL defines the file) before the mirror starts the download alone.
const PRIMARY_GRACE: Duration = Duration::from_secs(1);
/// With mirrors and a network's connections all in use, one moves from its slowest
/// server to its fastest when the fastest moves this much more per connection.
const REBALANCE_RATIO: f64 = 1.3;
/// ...and a server down to its last connection is parked (gets none) when the fastest
/// moves this much more per connection. On Wi-Fi, where the network is the limit,
/// servers measured at most ~5× apart; the slow mirror on the phone, 15–500×.
const PARK_RATIO: f64 = 8.0;
/// A move that gives a connection back to the server the last move on that link took
/// it from is made only when windows in a row judge it so: one window's burst on a
/// server's single connection (a 6× slower mirror measured 1.3× faster for a window on
/// the loopback) otherwise undid a move the next windows would have kept. A window in
/// which either server moved nothing measured nothing: it neither counts nor breaks
/// the row. A move back at `REVERSE_CLEAR` times or more goes at once: noise came out
/// at ~1.5×, and a server that really slowed down (rarely measured, as it brings little)
/// left the move waiting for a second window that took tens of seconds to come.
const REVERSE_WINDOWS: u32 = 2;
const REVERSE_CLEAR: f64 = 2.0;
/// A parked server is given a connection again, to be measured afresh, once the fastest
/// server in use on its network moves less than this many times what the parked one
/// moved per connection when it was parked, for `UNPARK_WINDOWS` windows in a row (the
/// fast server slowed down a lot, or stopped). Well under `PARK_RATIO`: if it measures
/// as it did, it keeps its connection and the usual moves share the network out;
/// parked again only if it is again 8× slower.
/// A window in which the fastest server moved nothing measured nothing (its network
/// may have left the last chunks to another, or its connections waited for answers):
/// it neither counts nor breaks the row. A server that stopped altogether fails on
/// its time-outs, and a network left with only parked servers takes them back.
const UNPARK_RATIO: f64 = 2.0;
const UNPARK_WINDOWS: u32 = 2;
/// ...and at least this long from the first of those windows' judgment to the last:
/// with the usual 2 s windows that is the second window anyway; with short windows (the
/// tests' 80 ms) two windows were a hiccup of 160 ms, in which the fast server moved
/// nothing and the parked one came back.
const UNPARK_AFTER: Duration = Duration::from_millis(1500);
/// With mirrors, a network's connections aren't moved between its servers during a
/// window in which one of them was still waiting for its first data (it looks slow but
/// hasn't started), unless that wait has gone on this long since the download began.
/// On the phone, a server lost a connection 2.6 s in while still waiting, and then
/// turned out to be the faster one.
const FIRST_BYTE_WAIT: Duration = Duration::from_secs(10);

/// What `Shared::rebalance` did (source indices).
enum Rebalanced {
    Moved { from: usize, to: usize },
    Parked { server: usize, to: usize },
}
const USER_AGENT: &str = concat!("dm/", env!("CARGO_PKG_VERSION"));

pub type ProgressFn = Arc<dyn Fn(&Progress) + Send + Sync>;
pub type EventFn = Arc<dyn Fn(&Event) + Send + Sync>;

/// Decisions the engine makes along the way, for logging (see [`Options::events`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// With mirrors, every rebalancing window (~2 s): each of a network's servers that
    /// is still in use, with its average speed per connection over that window.
    Speeds { network: String, servers: Vec<ServerSpeed> },
    /// With mirrors, a network's connection moved from a slower server to a faster one.
    ConnectionMoved { network: String, from: String, to: String },
    /// With mirrors, a server far slower than the fastest on its network gave its last
    /// connection to it; it's used again if the network has no other server left, or
    /// once the fastest there slows down a lot (see [`Unpark`]).
    Parked { network: String, server: String, to: String },
    /// A parked server is back in use, with one connection.
    Unparked { network: String, server: String, why: Unpark },
    // The chunk timeline: what each connection asked for and when each chunk began
    // and ended. `at` is the time since this attempt at the download started (its
    // first requests); `worker` is a connection, numbered across all networks;
    // chunks are numbered from 0, each `Options::chunk_size` long (the last shorter).
    /// A request for chunks `first..=last` was sent (or, for the first requests, was
    /// already on its way when the download started). `server` is set with mirrors.
    Asked { at: Duration, network: String, server: Option<String>, worker: usize, first: usize, last: usize, how: Ask },
    /// A chunk's bytes began arriving on this connection (`copy`: an endgame copy).
    ChunkStarted { at: Duration, network: String, worker: usize, chunk: usize, copy: bool },
    /// A chunk is complete, its last byte brought by this connection.
    ChunkDone { at: Duration, network: String, server: Option<String>, worker: usize, chunk: usize, copy: bool },
    /// This connection let go of a chunk it had started without finishing it: another
    /// copy finished it first (`finished_elsewhere`), or the request failed or was cut.
    ChunkLeft { at: Duration, network: String, worker: usize, chunk: usize, finished_elsewhere: bool },
    /// Near the end, this connection left the chunks still waiting to faster
    /// networks (the step-aside rule). Logged once until it takes work again.
    SteppedAside { at: Duration, network: String, worker: usize },
    /// This connection would have copied a slower network's chunk (endgame) but its
    /// network is metered, so it waited instead. Logged once per network and chunk.
    NoCopyMetered { at: Duration, network: String, worker: usize, chunk: usize },
}

/// Why a parked server is back in use (see [`Event::Unparked`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Unpark {
    /// Its network had no other server left (they failed, or served the wrong file).
    Alone,
    /// The fastest server in use on its network slowed down to `fastest` (bits per
    /// second per connection, over the last window) when this one had moved
    /// `parked_at` when it was parked: it's measured again.
    Slowed { parked_at: f64, fastest: f64 },
}

/// Which rule gave a connection its work (see [`Event::Asked`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    /// The download's first request on this network (the probe).
    First,
    /// Chunks no one had yet.
    Waiting,
    /// Chunks of a request that had no answer at all for a while.
    Silent,
    /// The end of a request that had fallen far behind (that request is cut short).
    Behind,
    /// An endgame copy of a chunk a slower connection is still bringing in.
    Copy,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ServerSpeed {
    pub server: String,
    /// Average speed per connection over the last window, bits/s (0 = moved nothing).
    pub conn_bps: f64,
    /// Connections it may use now.
    pub connections: usize,
}

#[derive(Clone)]
pub struct Options {
    /// Unit of work: the file is tracked, shared out and resumed in chunks of this size.
    /// A request covers as many chunks as its connection moves in ~2 s. Whoever holds
    /// the last chunk decides when the download ends, so it should take even a slow
    /// connection well under a second (1 MiB ≈ 0.85 s at 10 Mbit/s).
    pub chunk_size: u64,
    /// Parallel connections opened on each link. With mirrors, a link's servers share
    /// them (each still gets at least one), plus `extra_connections_per_mirror`.
    pub connections_per_link: usize,
    /// With mirrors, each server in use beyond the first adds this many connections to
    /// a network's budget. They are only opened while they raise the network's total
    /// speed: when servers, not the network, are the limit. On the phone two similar
    /// mirrors didn't add up because the network's four connections were the cap.
    /// The extra never takes a network past twice `connections_per_link`.
    pub extra_connections_per_mirror: usize,
    /// Consecutive transient failures before a link is dropped for this download.
    pub max_retries: u32,
    /// Base back-off after a transient failure (multiplied by the failure count).
    pub retry_delay: Duration,
    /// Verify the finished file against this SHA-256 (hex).
    pub expected_sha256: Option<String>,
    /// Replace `out` if it already exists. Off by default: the download fails with
    /// `Error::Exists` instead.
    pub overwrite: bool,
    pub progress: Option<ProgressFn>,
    pub progress_interval: Duration,
    /// Each link starts with one connection; every `ramp_interval` another is added
    /// (up to `connections_per_link`) while it still raises the link's speed and the
    /// server hasn't asked us to slow down.
    pub ramp_interval: Duration,
    /// How the decision to add a connection is made (see [`RampMode`]).
    pub ramp_mode: RampMode,
    /// Speeds remembered from earlier downloads, matched to links by name. A hinted
    /// link starts with its remembered connection count and speed, so work is split
    /// sensibly from the first request instead of after the first measurements.
    /// Measurements replace the hint within a second or two. Empty = off.
    pub link_hints: Vec<LinkHint>,
    /// Other URLs serving the same file. Every network then downloads from every
    /// server at once, each (network, server) pair scheduled like a network of its own,
    /// which helps when a server rather than the network is the limit. Each server keeps
    /// its own version tag (ETag), since servers rarely agree on them; a server whose
    /// file has a different size, isn't found, or ignores ranges is dropped. Only the
    /// size is compared across servers: set `expected_sha256` to be sure of the bytes.
    pub mirrors: Vec<String>,
    /// Extra request headers for the URL asked for only, never for mirrors: what a
    /// browser would send for this download (Cookie, Referer, User-Agent). A
    /// User-Agent here replaces dm's own. When a redirect leaves the host, reqwest
    /// drops Cookie and Authorization, as a browser would.
    pub headers: Vec<(String, String)>,
    /// Data caps, by link name: a network whose [`Budget`] runs out is dropped from the
    /// download at once (the others carry on), and one already out isn't used at all.
    /// Share one `Budget` between every download on a network.
    pub budgets: Vec<(String, Arc<Budget>)>,
    /// Called with each [`Event`], for logging.
    pub events: Option<EventFn>,
    /// The address this download had before (an expired link replaced by a fresh one):
    /// a journal made for it is resumed as this URL's, asking with its version tag
    /// (If-Range), so a different file starts over rather than being mixed in.
    pub previous_url: Option<String>,
    /// Speed limits this download keeps to, all at once (its own, and one shared with
    /// other downloads, say). Empty: as fast as the networks go.
    pub limits: Vec<Arc<RateLimit>>,
    /// SFTP: dm's own known-hosts file, where a server's host key is saved the first
    /// time and checked after (with `~/.ssh/known_hosts`). None: only servers already
    /// in `~/.ssh/known_hosts` are accepted.
    pub known_hosts: Option<std::path::PathBuf>,
}

/// Why a network was dropped from a download when its data cap ran out (in
/// [`LinkProgress::disabled`] and in [`Error::AllLinksFailed`]).
pub const DATA_CAP_REACHED: &str = "data cap reached";

/// A data cap: the bytes a network may bring in, shared by every download using it.
/// The engine charges it as data arrives, before writing it, and stops the network's
/// connections the moment it runs out, so a cap is overshot by at most one network
/// read per connection (plus whatever the network already had in flight).
///
/// `spent` is what the carrier counts as far as dm knows: data received plus the
/// protocol overhead the carrier also counts ([`Budget::set_overhead`]), which the app
/// learns from the network adapter's own counter and puts right each second.
#[derive(Debug, Default)]
pub struct Budget {
    limit: AtomicU64,
    spent: AtomicU64,
    /// The data itself, without overhead.
    data: AtomicU64,
    /// Overhead charged on top of each byte, in thousandths (58: 5.8%).
    overhead: AtomicU32,
}

impl Budget {
    pub fn new(limit: u64, spent: u64) -> Self {
        Self { limit: AtomicU64::new(limit), spent: AtomicU64::new(spent), ..Self::default() }
    }

    /// Charge this much overhead on top of every byte from now on, in thousandths.
    pub fn set_overhead(&self, per_mille: u32) {
        self.overhead.store(per_mille, Release);
    }

    pub fn overhead(&self) -> u32 {
        self.overhead.load(Acquire)
    }

    /// The data counted so far (every byte [`Budget::spend`] was given), overhead not
    /// included; it only grows.
    pub fn data(&self) -> u64 {
        self.data.load(Acquire)
    }

    /// Add `n` to what is spent, or take `-n` away (not below 0): the app's correction
    /// to the adapter's count.
    pub fn adjust(&self, n: i64) {
        if n >= 0 {
            self.spent.fetch_add(n as u64, AcqRel);
        } else {
            let mut s = self.spent.load(Acquire);
            while let Err(now) = self.spent.compare_exchange_weak(s, s.saturating_sub(n.unsigned_abs()), AcqRel, Acquire) {
                s = now;
            }
        }
    }

    /// How much more data fits under the limit, its overhead included.
    pub fn room(&self) -> u64 {
        (u128::from(self.left()) * 1000 / (1000 + u128::from(self.overhead()))) as u64
    }

    pub fn limit(&self) -> u64 {
        self.limit.load(Acquire)
    }

    pub fn set_limit(&self, limit: u64) {
        self.limit.store(limit, Release);
    }

    pub fn spent(&self) -> u64 {
        self.spent.load(Acquire)
    }

    pub fn set_spent(&self, spent: u64) {
        self.spent.store(spent, Release);
    }

    pub fn left(&self) -> u64 {
        self.limit().saturating_sub(self.spent())
    }

    pub fn exhausted(&self) -> bool {
        self.left() == 0
    }

    /// Count `n` bytes received, and their overhead. False once the cap is reached
    /// (these bytes included).
    pub fn spend(&self, n: u64) -> bool {
        self.data.fetch_add(n, AcqRel);
        let n = n.saturating_add(n.saturating_mul(u64::from(self.overhead())) / 1000);
        let spent = self.spent.fetch_add(n, AcqRel).saturating_add(n);
        spent < self.limit()
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            chunk_size: 1024 * 1024,
            connections_per_link: 4,
            extra_connections_per_mirror: 2,
            max_retries: 5,
            retry_delay: Duration::from_millis(500),
            expected_sha256: None,
            overwrite: false,
            progress: None,
            progress_interval: Duration::from_millis(500),
            ramp_interval: Duration::from_secs(1),
            ramp_mode: RampMode::Quick,
            link_hints: Vec::new(),
            mirrors: Vec::new(),
            headers: Vec::new(),
            budgets: Vec::new(),
            events: None,
            limits: Vec::new(),
            previous_url: None,
            known_hosts: None,
        }
    }
}

/// When to stop adding connections to a link.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RampMode {
    /// Every `ramp_interval`, compare the smoothed speed with the speed at the last
    /// added connection; stop at the first step that gained less than 10%. Fast, but
    /// on a network whose speed jumps around it can stop too early by chance.
    #[default]
    Quick,
    /// Compare average speeds over windows of 2 × `ramp_interval`, and stop only after
    /// two windows in a row without a 10% gain. Slower to settle, steadier on
    /// fluctuating networks such as mobile data.
    Steady,
}

/// A link's speed remembered from an earlier download.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkHint {
    /// Link name, as in [`Link::name`].
    pub name: String,
    /// Link speed in bits per second.
    pub bps: f64,
    /// Connections the link settled on.
    pub connections: usize,
}

#[derive(Debug, Clone)]
pub struct LinkProgress {
    pub name: String,
    /// The server this entry downloads from (host, plus port if one was given), when
    /// mirrors are used: then each network has one entry per server.
    pub server: Option<String>,
    /// Bytes received on this link (includes endgame duplicates).
    pub bytes: u64,
    /// Smoothed current speed, bits per second.
    pub bps: f64,
    /// Connections currently allowed on this link (adaptive).
    pub connections: usize,
    /// The server asked this link to slow down (HTTP 429/503) at least once.
    pub throttled: bool,
    /// Why the link was dropped from this download, if it was.
    pub disabled: Option<String>,
    /// With mirrors: this server was far slower than another on the same network and
    /// gave up its connections (it stays in reserve).
    pub parked: bool,
    /// Which server: 0 = the URL asked for, then the mirrors in the order given
    /// (duplicates removed).
    pub source: usize,
    /// Data has arrived from this server on this network.
    pub started: bool,
}

#[derive(Debug, Clone)]
pub struct Progress {
    pub total: Option<u64>,
    pub done_bytes: u64,
    pub ranged: bool,
    pub links: Vec<LinkProgress>,
    /// For a stream ([`crate::hls`]): pieces saved, of how many. Its size in bytes
    /// isn't known until the end.
    pub parts: Option<(u64, u64)>,
}

#[derive(Debug, Clone)]
pub struct Summary {
    pub path: PathBuf,
    pub bytes: u64,
    /// Bytes that were already on disk from an earlier, interrupted run.
    pub resumed_bytes: u64,
    pub elapsed: Duration,
    /// Time until the first response headers arrived.
    pub ttfb: Duration,
    /// Whether the server supported range requests (multi-link download).
    pub ranged: bool,
    pub links: Vec<LinkProgress>,
    /// Other files this download made: a stream's sound, kept apart when it couldn't
    /// be joined to the video. Their bytes are in `bytes`.
    pub also: Vec<PathBuf>,
    /// Something the user should know about the result.
    pub note: Option<String>,
}

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("no network links to download over")]
    NoLinks,
    #[error("server replied HTTP {0}")]
    Status(u16),
    #[error("could not reach the server on any link: {0}")]
    Unreachable(String),
    #[error("all network links failed: {0}")]
    AllLinksFailed(String),
    #[error("the file changed on the server during the download")]
    RemoteChanged,
    #[error("unexpected server response: {0}")]
    Protocol(String),
    #[error("checksum mismatch: expected {expected}, got {actual}")]
    Checksum { expected: String, actual: String },
    #[error("HTTP client setup failed: {0}")]
    Client(String),
    #[error("the proxy refused the login: check its user name and password")]
    ProxyLogin,
    #[error("{} already exists", .0.display())]
    Exists(PathBuf),
    /// Something dm can't download, said why (a live or DRM-protected stream, say).
    /// Trying again won't help.
    #[error("{0}")]
    Unsupported(String),
    /// A server of another protocol (FTP, SFTP) turned the request down for good (a
    /// login refused, no such file), in its own words.
    #[error("{0}")]
    Remote(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Download `url` to `out` over all given links.
///
/// Re-running with the same `url` and `out` after an interruption resumes from the
/// journal. If the file changes on the server mid-download, it restarts once.
pub async fn download(url: &str, out: &Path, links: &[Link], opts: Options) -> Result<Summary, Error> {
    match url.split_once("://").map(|(s, _)| s.to_ascii_lowercase()).as_deref() {
        Some("ftp") => return crate::ftp::download(url, out, links, opts).await,
        Some("sftp") => return crate::sftp::download(url, out, links, opts).await,
        Some("ftps") => return Err(Error::Unsupported("FTPS (FTP over TLS) isn't supported: try the ftp:// address".into())),
        _ => {}
    }
    if links.is_empty() {
        return Err(Error::NoLinks);
    }
    // Fail before downloading anything; `finish` checks again before the rename.
    if !opts.overwrite && out.exists() {
        return Err(Error::Exists(out.to_path_buf()));
    }
    install_crypto();
    let r = match download_once(url, out, links, &opts).await {
        Err(Error::RemoteChanged) => {
            let _ = std::fs::remove_file(journal_path(out));
            let _ = std::fs::remove_file(part_path(out));
            download_once(url, out, links, &opts).await
        }
        r => r,
    };
    r.map_err(proxy_login)
}

/// A proxy turning the login down shows up as a 407, a failed tunnel or a SOCKS
/// error, depending on the proxy: all of them become [`Error::ProxyLogin`] (trying
/// again won't help).
fn proxy_login(e: Error) -> Error {
    let refused = |m: &str| {
        let m = m.to_ascii_lowercase();
        [
            "proxy authorization required",
            "credentials not accepted",
            "server does not support user/pass authentication",
            "password auth failure",
            "no acceptable auth methods",
        ].iter().any(|p| m.contains(p))
    };
    match &e {
        Error::Status(407) => Error::ProxyLogin,
        Error::Unreachable(m) | Error::AllLinksFailed(m) | Error::Protocol(m) if refused(m) => Error::ProxyLogin,
        _ => e,
    }
}

pub(crate) fn install_crypto() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

// ---------------------------------------------------------------------------
// Per-link HTTP client
// ---------------------------------------------------------------------------

/// Resolves only addresses of the families the link's client is bound for. Without
/// this, an IPv4-bound client could connect to an IPv6 address unbound, i.e. over the
/// default route. With both families (a link with IPv6 too), IPv6 addresses come
/// first: they are tried first, and IPv4 300 ms later if none has connected.
/// Also the hook for per-link DNS servers later.
struct FamilyResolver {
    v4: bool,
    v6: bool,
}

impl FamilyResolver {
    /// The link's own family, and IPv6 too when its client binds both (`dual`).
    fn for_link(link: &Link, dual: Option<std::net::Ipv6Addr>) -> Self {
        Self { v4: link.local_ip.is_ipv4(), v6: link.local_ip.is_ipv6() || dual.is_some() }
    }
}

impl reqwest::dns::Resolve for FamilyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let (v4, v6) = (self.v4, self.v6);
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = family_order(tokio::net::lookup_host((host.as_str(), 0)).await?, v4, v6);
            if addrs.is_empty() {
                let fam = if v6 && v4 { "IP" } else if v4 { "IPv4" } else { "IPv6" };
                return Err(format!("{host} has no {fam} address").into());
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Fetch a small document (a feed, a .torrent file) over one link, as downloads use it
/// (pinned to its network, through the user's proxy if it has one): at most `max`
/// bytes, or an error. Not for files: no resuming, no other networks.
pub async fn fetch(url: &str, link: &Link, max: usize) -> Result<Vec<u8>, Error> {
    let resp = get_small(url, link, &[]).await?;
    read_capped(resp, max).await
}

/// The request [`fetch`] and [`fetch_torrent`] make. An address on this computer (a
/// Jackett or Prowlarr, say) is asked without pinning to `link`'s network, which can't
/// reach it, nor its proxy; and it may not redirect elsewhere, which would then go out
/// on whatever route the system picks. A redirect to a magnet link is not followed.
pub(crate) async fn get_small(url: &str, link: &Link, headers: &[(String, String)]) -> Result<reqwest::Response, Error> {
    let local = on_this_computer(url);
    let link = if local {
        let v6 = reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(|h| h.starts_with('['))).unwrap_or(false);
        Link::new(link.name.clone(), if v6 { IpAddr::V6(std::net::Ipv6Addr::LOCALHOST) } else { IpAddr::V4(std::net::Ipv4Addr::LOCALHOST) })
    } else {
        link.clone()
    };
    let client = client_builder(&link, 1, headers)?
        .redirect(reqwest::redirect::Policy::custom(move |a| {
            if a.url().scheme().eq_ignore_ascii_case("magnet") {
                a.stop()
            } else if local && !on_this_computer(a.url().as_str()) {
                a.error("redirected off this computer")
            } else if a.previous().len() >= 10 {
                a.error("too many redirects")
            } else {
                a.follow()
            }
        }))
        .build()
        .map_err(|e| Error::Client(err_chain(&e)))?;
    client.get(url).send().await.map_err(|e| Error::Unreachable(err_chain(&e)))
}

/// What a link to a .torrent file gave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TorrentFile {
    Bytes(Vec<u8>),
    /// It redirected to a magnet link (search proxies such as Jackett do this for
    /// torrents they only know by magnet).
    Magnet(String),
}

/// [`fetch`] a .torrent file, taking a redirect to a magnet link as the answer.
pub async fn fetch_torrent(url: &str, link: &Link, max: usize) -> Result<TorrentFile, Error> {
    let resp = get_small(url, link, &[]).await?;
    if resp.status().is_redirection()
        && let Some(m) = resp.headers().get(header::LOCATION).and_then(|v| v.to_str().ok())
        && m.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("magnet:"))
    {
        return Ok(TorrentFile::Magnet(m.to_string()));
    }
    read_capped(resp, max).await.map(TorrentFile::Bytes)
}

pub(crate) async fn read_capped(resp: reqwest::Response, max: usize) -> Result<Vec<u8>, Error> {
    use futures_util::StreamExt;
    if !resp.status().is_success() {
        return Err(Error::Status(resp.status().as_u16()));
    }
    if resp.content_length().is_some_and(|n| n > max as u64) {
        return Err(Error::Protocol(format!("larger than {} KiB", max / 1024)));
    }
    let mut body = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| Error::Unreachable(err_chain(&e)))?;
        if body.len() + chunk.len() > max {
            return Err(Error::Protocol(format!("larger than {} KiB", max / 1024)));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Whether a proxy's address is this computer (`localhost`, 127.x.x.x, `[::1]`).
pub fn proxy_on_this_computer(proxy: &str) -> bool {
    on_this_computer(proxy)
}

/// Whether an address (`scheme://host…`) is this computer: `localhost`, 127.x.x.x, `[::1]`.
pub fn on_this_computer(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else { return false };
    let host = u.host_str().unwrap_or("").trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok_and(|a| a.is_loopback())
}

/// Turn (name, value) pairs into headers; a pair that isn't a valid header is an error.
pub(crate) fn header_map(headers: &[(String, String)]) -> Result<header::HeaderMap, Error> {
    let mut map = header::HeaderMap::new();
    for (k, v) in headers {
        let name = header::HeaderName::from_bytes(k.trim().as_bytes())
            .map_err(|_| Error::Client(format!("bad header name {k:?}")))?;
        let value = header::HeaderValue::from_str(v.trim()).map_err(|_| Error::Client(format!("bad value for header {k}")))?;
        map.insert(name, value);
    }
    Ok(map)
}

/// A link's client, sending `headers` with every request (see [`Options::headers`]).
pub(crate) fn build_client_with(link: &Link, conns: usize, headers: &[(String, String)]) -> Result<Client, Error> {
    client_builder(link, conns, headers)?.build().map_err(|e| Error::Client(err_chain(&e)))
}

fn client_builder(link: &Link, conns: usize, headers: &[(String, String)]) -> Result<reqwest::ClientBuilder, Error> {
    // Every client, not just downloads' (block lists and feeds may come first).
    install_crypto();
    let extra = header_map(headers)?;
    let ua = extra.get(header::USER_AGENT).cloned().unwrap_or(header::HeaderValue::from_static(USER_AGENT));
    let builder = Client::builder();
    // A proxy on this computer (Tor, a VPN program's) picks the route itself, and a
    // connection pinned to a network can't reach 127.0.0.1: connect to it unpinned.
    // (A link that is itself on the loopback, as in tests, can reach it pinned.)
    let pin = link.local_ip.is_loopback() || !link.proxy.as_deref().is_some_and(proxy_on_this_computer);
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
    let builder = match &link.device {
        Some(d) if pin => builder.interface(d),
        _ => builder,
    };
    // Only the proxy the user chose, never one from the environment (it would apply
    // to every network alike).
    let builder = builder.no_proxy().local_address(pin.then_some(link.local_ip));
    let dual = dual_stack(link, pin);
    let builder = match (dual, link.local_ip) {
        (Some(v6), IpAddr::V4(v4)) => builder.local_addresses(v4, v6),
        _ => builder,
    };
    #[cfg(not(target_os = "android"))]
    let builder = match &link.proxy {
        // Not the address in the message: it may hold a password.
        Some(p) => builder.proxy(reqwest::Proxy::all(p).map_err(|_| Error::Client(format!("{}: the proxy's address isn't valid", link.name)))?),
        None => builder,
    };
    // Android's connections already go through a proxy of dm's own, which puts them on
    // the right network; another can't be put in front of it.
    #[cfg(target_os = "android")]
    if link.proxy.is_some() {
        return Err(Error::Client("proxies can't be used on Android".into()));
    }
    // Android: through the network's own proxy (see `pinned`). Without one, a
    // connection would go out on Android's default network, which may be mobile data
    // whatever this link is called: refuse instead.
    #[cfg(target_os = "android")]
    let builder = {
        let p = link
            .device
            .as_deref()
            .and_then(crate::pinned::proxy_for)
            .ok_or_else(|| Error::Client(format!("can't put connections on {}", link.name)))?;
        builder
            .local_address(None)
            .proxy(reqwest::Proxy::all(p).map_err(|e| Error::Client(err_chain(&e)))?)
            // Mozilla's roots, built in: reqwest's usual checker asks Android's, which
            // needs a Java component dm doesn't ship. Certificates the user installed
            // on the phone aren't trusted.
            .tls_certs_only(android_roots().iter().cloned())
    };
    Ok(builder
        .default_headers(extra)
        .dns_resolver(Arc::new(FamilyResolver::for_link(link, dual)))
        // Separate TCP connections (not HTTP/2 streams on one connection), because
        // servers and middleboxes commonly limit throughput per connection.
        .http1_only()
        .tcp_nodelay(true)
        // Each worker briefly has two requests open (the next is sent before the
        // current one ends), so keep both connections alive for reuse.
        .pool_max_idle_per_host(conns * 2)
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .user_agent(ua))
}

/// The IPv6 address a link's client binds IPv6 connections to, next to its IPv4 one:
/// only when it is pinned to its network and has no proxy (a proxy is reached as it
/// always was), and never on Android (connections go through dm's own proxy there).
fn dual_stack(link: &Link, pin: bool) -> Option<std::net::Ipv6Addr> {
    if cfg!(target_os = "android") || !pin || link.proxy.is_some() || !link.local_ip.is_ipv4() {
        return None;
    }
    link.ipv6
}

/// The addresses of the families wanted, IPv6 first (the system's order otherwise kept).
fn family_order(addrs: impl Iterator<Item = SocketAddr>, v4: bool, v6: bool) -> Vec<SocketAddr> {
    let mut addrs: Vec<SocketAddr> = addrs.filter(|a| if a.is_ipv4() { v4 } else { v6 }).collect();
    addrs.sort_by_key(SocketAddr::is_ipv4);
    addrs
}

#[cfg(test)]
#[path = "ipv6_tests.rs"]
mod ipv6_tests;

#[cfg(target_os = "android")]
fn android_roots() -> &'static [reqwest::Certificate] {
    static ROOTS: std::sync::OnceLock<Vec<reqwest::Certificate>> = std::sync::OnceLock::new();
    ROOTS.get_or_init(|| {
        webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().filter_map(|c| reqwest::Certificate::from_der(c.as_ref()).ok()).collect()
    })
}

pub(crate) fn err_chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut src = e.source();
    while let Some(c) = src {
        s.push_str(": ");
        s.push_str(&c.to_string());
        src = c.source();
    }
    s
}

// ---------------------------------------------------------------------------
// Shared download state
// ---------------------------------------------------------------------------

/// One source of data: a network, downloading from one server (`src` indexes
/// `Shared::urls`). Without mirrors there is one per network.
struct LinkState {
    link: Link,
    src: usize,
    /// Index of the network (into the `links` given to `download`): its sources share
    /// `connections_per_link`.
    net: usize,
    client: Client,
    bytes: AtomicU64,
    failures: AtomicU32,
    disabled: Mutex<Option<String>>,
    /// Workers allowed to run on this link right now (1..=max_conns).
    cap: AtomicUsize,
    max_conns: usize,
    /// Stop adding connections for good (the last one added no speed).
    ramp_done: AtomicBool,
    /// Gave up its connections to a much faster server on the same network (`cap` 0).
    parked: AtomicBool,
    /// While parked: its speed per connection when it was parked (f64 bits), and the
    /// windows in a row in which the fastest server in use moved less than
    /// `UNPARK_RATIO` times that.
    parked_bits: AtomicU64,
    slow_windows: AtomicU32,
    /// When the first of those windows was judged.
    slow_since: Mutex<Option<Instant>>,
    /// The link the last move to this one took its connection from (`usize::MAX`:
    /// none), and the windows in a row that judged a move back to it.
    moved_from: AtomicUsize,
    reverse_windows: AtomicU32,
    /// Don't add connections before this (set when the server pushed back).
    ramp_hold: Mutex<Option<Instant>>,
    /// Consecutive 429/503 replies; reset by any finished chunk.
    throttles: AtomicU32,
    was_throttled: AtomicBool,
    /// Smoothed link speed in bits/s (f64 bits), updated by the reporter.
    rate_bits: AtomicU64,
    /// Smoothed time from sending a request to its response headers, in µs (0 = not
    /// measured yet). Decides how early the next request is sent.
    hdr_us: AtomicU64,
    /// Responses currently streaming on this link. While none is, the measured speed is
    /// kept rather than decayed: an idle link isn't a slow one.
    streaming: AtomicUsize,
    /// When its first data arrived.
    first_byte: Mutex<Option<Instant>>,
    /// A request has been sent on it (so a missing first byte means it is waiting).
    requested: AtomicBool,
    /// Its network's data cap, if it has one.
    budget: Option<Arc<Budget>>,
    /// Speed per streaming connection over the last `STEADY_WINDOW` (bits/s, f64
    /// bits; 0 = not enough streaming yet), updated by the reporter. Steadier than
    /// `conn_rate`, which one burst or gap of data swings several times over.
    steady_bits: AtomicU64,
}

/// Counts a streaming response on its link for as long as it lives.
struct Streaming<'a>(&'a LinkState);

impl<'a> Streaming<'a> {
    fn new(l: &'a LinkState) -> Self {
        l.streaming.fetch_add(1, Relaxed);
        Self(l)
    }
}

impl Drop for Streaming<'_> {
    fn drop(&mut self) {
        self.0.streaming.fetch_sub(1, Relaxed);
    }
}

impl LinkState {
    #[cfg(test)]
    fn new(link: &Link, max_conns: usize, hint: Option<&LinkHint>) -> Result<Self, Error> {
        Self::with_headers(link, max_conns, hint, &[])
    }

    fn with_headers(
        link: &Link,
        max_conns: usize,
        hint: Option<&LinkHint>,
        headers: &[(String, String)],
    ) -> Result<Self, Error> {
        let cap = hint.map_or(1, |h| h.connections.clamp(1, max_conns));
        let bps = hint.map_or(0.0, |h| h.bps.max(0.0));
        Ok(Self {
            link: link.clone(),
            src: 0,
            net: 0,
            client: build_client_with(link, max_conns, headers)?,
            bytes: AtomicU64::new(0),
            failures: AtomicU32::new(0),
            disabled: Mutex::new(None),
            cap: AtomicUsize::new(cap),
            max_conns,
            ramp_done: AtomicBool::new(max_conns <= cap),
            parked: AtomicBool::new(false),
            parked_bits: AtomicU64::new(0),
            slow_windows: AtomicU32::new(0),
            slow_since: Mutex::new(None),
            moved_from: AtomicUsize::new(usize::MAX),
            reverse_windows: AtomicU32::new(0),
            ramp_hold: Mutex::new(None),
            throttles: AtomicU32::new(0),
            was_throttled: AtomicBool::new(false),
            rate_bits: AtomicU64::new(bps.to_bits()),
            hdr_us: AtomicU64::new(0),
            streaming: AtomicUsize::new(0),
            first_byte: Mutex::new(None),
            requested: AtomicBool::new(false),
            budget: None,
            steady_bits: AtomicU64::new(0),
        })
    }

    /// Smoothed link speed (bits/s); 0 until something was measured or hinted.
    fn rate(&self) -> f64 {
        f64::from_bits(self.rate_bits.load(Relaxed))
    }

    /// Measured speed per connection (bits/s); 0 until something was measured.
    fn conn_rate(&self) -> f64 {
        self.rate() / self.cap.load(Relaxed).max(1) as f64
    }

    /// Speed per connection over the last few seconds, or `conn_rate` until there is
    /// enough of that.
    fn steady_conn_rate(&self) -> f64 {
        match f64::from_bits(self.steady_bits.load(Relaxed)) {
            s if s > 0.0 => s,
            _ => self.conn_rate(),
        }
    }

    fn header_latency(&self) -> Duration {
        Duration::from_micros(self.hdr_us.load(Relaxed))
    }

    fn record_header_latency(&self, d: Duration) {
        let s = d.as_micros().min(u64::MAX as u128) as u64;
        let _ = self.hdr_us.try_update(Relaxed, Relaxed, |old| Some(if old == 0 { s } else { (old * 3 + s) / 4 }));
    }

    /// Drop one connection (never below one) and pause growing for `RAMP_HOLD`. A
    /// single 429 used to pin the link at fewer connections for the whole download.
    fn shed(&self) {
        self.hold_ramp();
        let _ = self.cap.try_update(AcqRel, Acquire, |c| (c > 1).then(|| c - 1));
    }

    fn hold_ramp(&self) {
        *self.ramp_hold.lock().unwrap() = Some(Instant::now() + RAMP_HOLD);
    }

    fn ramp_held(&self, now: Instant) -> bool {
        self.ramp_hold.lock().unwrap().is_some_and(|until| now < until)
    }

    fn count_bytes(&self, n: u64) {
        if self.bytes.fetch_add(n, Relaxed) == 0 && n > 0 {
            self.first_byte.lock().unwrap().get_or_insert_with(Instant::now);
        }
    }

    /// Charge `n` bytes just received to the network's data cap. False once it's reached.
    fn spend(&self, n: u64) -> bool {
        self.budget.as_ref().is_none_or(|b| b.spend(n))
    }

    /// The network's data cap is used up.
    fn capped(&self) -> bool {
        self.budget.as_ref().is_some_and(|b| b.exhausted())
    }
}

/// `Retry-After` in seconds (the HTTP-date form is rare for downloads and ignored).
fn retry_after(resp: &Response) -> Option<Duration> {
    let secs: u64 = resp.headers().get(header::RETRY_AFTER)?.to_str().ok()?.trim().parse().ok()?;
    Some(Duration::from_secs(secs).min(Duration::from_secs(120)))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Slot {
    Pending,
    /// Being fetched by `copies` workers; `owner` is the link of the first copy.
    Active { copies: u8, owner: usize, since: Instant },
    /// Covered by worker `wid`'s range request (sent, or about to be), not reached yet.
    /// Another worker may steal it; `wid` then stops its request when it gets there.
    Reserved { wid: usize },
    Done,
}

/// One range request: chunks `first..=last`, starting at byte `from` (the start of
/// `first`, except for an endgame duplicate, which asks only for the missing tail).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Job {
    first: usize,
    last: usize,
    from: u64,
    /// Endgame duplicate: `first` is already Active (its copy count includes this one).
    dup: bool,
    /// Sent without `If-Range` (a first request, before the file's version was known):
    /// check its validator against the download's.
    verify: bool,
}

impl Job {
    fn new(first: usize, last: usize, from: u64) -> Self {
        Self { first, last, from, dup: false, verify: false }
    }
}

/// The next request of a worker, sent while the current one is still streaming (or
/// the link's first request, still on its way when the download started).
struct Ahead {
    next: Option<(Job, InFlight)>,
    /// `next` was sent while this worker's previous request was still open.
    overlapped: bool,
    /// Don't ask for more work before this (the last attempt found none).
    next_try: Instant,
}

/// Requests that are cancelled unless taken out before this drops.
struct Cancel(Vec<(usize, InFlight)>);

impl Drop for Cancel {
    fn drop(&mut self) {
        for (_, h) in &self.0 {
            h.abort();
        }
    }
}

impl Ahead {
    fn new(first: Option<(Job, InFlight)>) -> Self {
        Self { next: first, overlapped: false, next_try: Instant::now() }
    }

    /// Cancel a request sent ahead and hand its chunks back.
    fn cancel(&mut self, sh: &Shared, wid: usize) {
        if let Some((job, h)) = self.next.take() {
            h.abort();
            sh.unreserve_range(wid, job.first, job.last);
        }
    }
}

impl Drop for Ahead {
    /// A worker aborted at the end of the download mustn't leave its request running.
    fn drop(&mut self) {
        if let Some((_, h)) = &self.next {
            h.abort();
        }
    }
}

enum ChunkErr {
    /// File version changed (If-Range mismatch) — restart the whole download.
    Changed,
    /// Server refused this link (e.g. IP-locked URL) — drop the link.
    Rejected(u16),
    /// Network hiccup or 5xx — retry with back-off.
    Transient(String),
    /// Server asked us to slow down (429/503) — use fewer connections and back off.
    Throttled(u16, Option<Duration>),
    /// With mirrors: this server doesn't have the file being downloaded (different
    /// size or version, not found, no ranges) — drop the server on every network.
    Differs(String),
    /// The network's data cap ran out: stop using the network for this download.
    Capped,
    Io(std::io::Error),
}

struct Shared {
    /// The servers: the URL asked for, then its mirrors.
    urls: Vec<String>,
    total: Option<u64>,
    chunk_size: u64,
    /// Per server: its version tag (strong ETag or Last-Modified), learned from its
    /// first answer (or the journal). Servers rarely agree on these, so each request
    /// carries its own server's in `If-Range`.
    validators: Vec<Mutex<Option<String>>>,
    ranged: bool,
    file: Arc<File>,
    links: Vec<LinkState>,
    slots: Mutex<Vec<Slot>>,
    done_flags: Vec<AtomicBool>,
    /// Bytes received so far for the furthest-along copy of each chunk.
    chunk_progress: Vec<AtomicU64>,
    /// Bytes received so far (written or still buffered) for the furthest-along copy of
    /// each chunk: the owner's pace, for endgame and end-of-download estimates.
    chunk_recv: Vec<AtomicU64>,
    remaining: AtomicUsize,
    done_bytes: AtomicU64,
    dirty: AtomicBool,
    stop: AtomicBool,
    fatal: Mutex<Option<Error>>,
    opts: Options,
    /// Workers per link; worker `wid` belongs to link `wid / conns`.
    conns: usize,
    /// Only one worker can ever run (one link, one connection): no one to share work
    /// with, so requests needn't be kept short.
    single: bool,
    /// Signalled when the last chunk is done or the download failed, so the download
    /// can end without waiting for workers stuck on a stalled connection.
    finished: tokio::sync::Notify,
    /// Per worker: the request it is waiting on response headers for (sent at, first
    /// and last chunk). A request silent for too long has its chunks taken over.
    asked: Mutex<Vec<Option<(Instant, usize, usize)>>>,
    /// Held while the journal is saved; true once the last save is done. The reporter
    /// can still be running when a download is dropped, and a save of its that lands
    /// after the caller deletes the journal would bring it back.
    journal_closed: Mutex<bool>,
    /// When this attempt started: the timeline's events are timed from here.
    started: Instant,
    /// Per worker: it has stepped aside and that is logged (until it takes work again).
    aside: Vec<AtomicBool>,
    /// (link, chunk) pairs already logged as not copied because the link is metered.
    no_copy_logged: Mutex<std::collections::HashSet<(usize, usize)>>,
}

/// What `take` did besides choosing a job, for the timeline (logged once the slots
/// are unlocked).
#[derive(Default)]
struct TakeNotes {
    stepped_aside: bool,
    /// A chunk this link would have copied but for being metered.
    no_copy: Option<usize>,
}

/// Runs of consecutive chunks reserved by one worker other than `me`: (first, last, wid).
/// How much sooner `run` (chunks `s..=e` reserved by worker `owner`) is done if worker
/// on link `li`, moving `my` bits/s per connection, takes chunks `first..=e` of it,
/// in seconds; None if it isn't sooner. The owner's time counts what its request
/// still has ahead of the run (the chunk it's on), at its link's speed per connection;
/// ours, one wait for an answer. Before, the owner's time was the run's alone, and
/// taking needed 3 s of it and gave a share t/(t+v) rounded down, which for one chunk
/// is none: on CI a phone sat idle 2.1 s while Wi-Fi finished a chunk and then fetched
/// the one it had reserved at the start.
fn behind_share(
    sh: &Shared,
    slots: &[Slot],
    asked: &[Option<(Instant, usize, usize)>],
    li: usize,
    my: f64,
    (s, e, owner): (usize, usize, usize),
    first: usize,
) -> Option<f64> {
    let ol = owner / sh.conns;
    let v = sh.links[ol].conn_rate();
    if v <= 0.0 || my <= 0.0 || !(s..=e).contains(&first) {
        return None;
    }
    let bits = |r: std::ops::Range<usize>| r.map(|i| sh.chunk_len(i)).sum::<u64>() as f64 * 8.0;
    let ahead: u64 = match asked.get(owner).copied().flatten() {
        Some((_, f, _)) => (f..s)
            .filter(|&i| matches!(slots[i], Slot::Active { owner: o, .. } if o == ol))
            .map(|i| sh.chunk_len(i).saturating_sub(sh.chunk_recv[i].load(Relaxed)))
            .sum(),
        None => 0,
    };
    let ahead = ahead as f64 * 8.0;
    let alone = (ahead + bits(s..e + 1)) / v;
    let rest = (ahead + bits(s..first)) / v;
    let mine = sh.links[li].header_latency().as_secs_f64() + bits(first..e + 1) / my;
    let saved = alone - rest.max(mine);
    (saved > 0.0).then_some(saved)
}

fn foreign_runs(slots: &[Slot], me: usize) -> Vec<(usize, usize, usize)> {
    let mut runs = Vec::new();
    let mut i = 0;
    while i < slots.len() {
        if let Slot::Reserved { wid } = slots[i]
            && wid != me
        {
            let start = i;
            while i + 1 < slots.len() && slots[i + 1] == (Slot::Reserved { wid }) {
                i += 1;
            }
            runs.push((start, i, wid));
        }
        i += 1;
    }
    runs
}

impl Shared {
    /// Save the journal, unless the last save has been made.
    fn save_journal(&self, path: &Path) {
        let closed = self.journal_closed.lock().unwrap_or_else(|e| e.into_inner());
        if !*closed {
            let _ = self.journal().save(path);
        }
    }

    /// The last save: none after it, so the caller may delete the journal.
    fn close_journal(&self, path: &Path) {
        let mut closed = self.journal_closed.lock().unwrap_or_else(|e| e.into_inner());
        if !*closed {
            let _ = self.journal().save(path);
            *closed = true;
        }
    }

    fn total(&self) -> u64 {
        self.total.unwrap_or(0)
    }

    fn chunk_range(&self, idx: usize) -> (u64, u64) {
        let start = idx as u64 * self.chunk_size;
        let end = (start + self.chunk_size).min(self.total()) - 1;
        (start, end)
    }

    fn chunk_len(&self, idx: usize) -> u64 {
        let (s, e) = self.chunk_range(idx);
        e - s + 1
    }

    fn is_disabled(&self, li: usize) -> bool {
        self.links[li].disabled.lock().unwrap().is_some()
    }

    /// Network `net`'s connection budget: `connections_per_link`, plus
    /// `extra_connections_per_mirror` for each server in use beyond the first, at most
    /// twice `connections_per_link` (five Alpine mirrors on Wi-Fi had grown to 12).
    fn net_budget(&self, net: usize) -> usize {
        let servers = (0..self.links.len())
            .filter(|&li| self.links[li].net == net && !self.is_disabled(li) && !self.links[li].parked.load(Acquire))
            .count();
        let base = self.opts.connections_per_link.max(1);
        base + (servers.saturating_sub(1) * self.opts.extra_connections_per_mirror).min(base)
    }

    /// Whether network `net` may open another connection: its sources still in use
    /// (one per server) share its budget (`net_budget`).
    fn net_has_room(&self, net: usize) -> bool {
        let used: usize = (0..self.links.len())
            .filter(|&li| self.links[li].net == net && !self.is_disabled(li))
            .map(|li| self.links[li].cap.load(Acquire))
            .sum();
        used < self.net_budget(net)
    }

    /// With network `net`'s connections all in use, move one from its slowest server
    /// (per connection) to its fastest, if the fastest moves at least
    /// `REBALANCE_RATIO` times as much per connection. Without this the budget went to
    /// whichever server ramped first: on real Wi-Fi a slow mirror held half of it.
    ///
    /// A server is parked instead (no connections at all) if the fastest moves at least
    /// `PARK_RATIO` times as much per connection, whether or not the budget is all in
    /// use: on the phone, a mirror ~15x slower kept one of
    /// four connections and cost the fast server more than the mirror added. A parked
    /// server is used again if its network has no other server left (see `unpark`), or
    /// once the fastest there has slowed down a lot (see `remeasure`).
    ///
    /// `conn_rates[li]` is source `li`'s average speed per connection over the last
    /// window (0 = it moved nothing), not the smoothed speed: that swings several-fold
    /// within a second and made connections bounce between servers.
    fn rebalance(&self, net: usize, conn_rates: &[f64]) -> Option<Rebalanced> {
        // A move back counts windows in a row: a window that measured both servers and
        // doesn't find the one it would go back to faster starts the count again.
        for li in (0..self.links.len()).filter(|&li| self.links[li].net == net) {
            let back_to = self.links[li].moved_from.load(Acquire);
            if back_to < self.links.len()
                && conn_rates[li] > 0.0
                && conn_rates[back_to] > 0.0
                && conn_rates[back_to] < conn_rates[li] * REBALANCE_RATIO
            {
                self.links[li].reverse_windows.store(0, Release);
            }
        }
        // Only while work is still waiting to be handed out: near the end a server that
        // ran out of work looks slow, and a move then achieves nothing.
        if !self.slots.lock().unwrap().contains(&Slot::Pending) {
            return None;
        }
        // Not a parked server: its last requests may still be coming in, and measured
        // against them the server in use was parked in its favour, leaving the network
        // none (both were then taken back, as when the fast one fails).
        let busy: Vec<usize> = (0..self.links.len())
            .filter(|&li| {
                self.links[li].net == net && !self.is_disabled(li) && !self.links[li].parked.load(Acquire) && conn_rates[li] > 0.0
            })
            .collect();
        let rate = |li: &usize| conn_rates[*li];
        let cap = |li: usize| self.links[li].cap.load(Acquire);
        let slowest = |min_cap: usize, max_cap: usize| {
            busy.iter().copied().filter(|&li| (min_cap..=max_cap).contains(&cap(li))).min_by(|a, b| rate(a).total_cmp(&rate(b)))
        };
        let can_grow = |li: usize| cap(li) < self.links[li].max_conns;
        let fastest = busy.iter().copied().max_by(|a, b| rate(a).total_cmp(&rate(b)))?;
        if let Some(s) = slowest(1, usize::MAX).filter(|&s| s != fastest && rate(&fastest) >= rate(&s) * PARK_RATIO) {
            // Its workers finish their current requests, then stop.
            self.links[s].parked_bits.store(rate(&s).to_bits(), Release);
            self.links[s].slow_windows.store(0, Release);
            *self.links[s].slow_since.lock().unwrap() = None;
            self.links[s].parked.store(true, Release);
            self.links[s].cap.store(0, Release);
            if can_grow(fastest) && self.net_has_room(net) {
                self.links[fastest].cap.fetch_add(1, AcqRel);
            }
            return Some(Rebalanced::Parked { server: s, to: fastest });
        }
        if self.net_has_room(net) {
            return None;
        }
        let f = busy.iter().copied().filter(|&li| can_grow(li)).max_by(|a, b| rate(a).total_cmp(&rate(b)))?;
        let s = slowest(2, usize::MAX).filter(|&s| s != f && rate(&f) >= rate(&s) * REBALANCE_RATIO)?;
        if self.links[s].moved_from.load(Acquire) == f
            && rate(&f) < rate(&s) * REVERSE_CLEAR
            && self.links[s].reverse_windows.fetch_add(1, AcqRel) + 1 < REVERSE_WINDOWS
        {
            return None;
        }
        self.links[s].reverse_windows.store(0, Release);
        // The slow server's extra worker finishes its current request, then stops.
        self.links[s].cap.fetch_sub(1, AcqRel);
        self.links[f].cap.fetch_add(1, AcqRel);
        self.links[f].moved_from.store(s, Release);
        self.links[s].moved_from.store(usize::MAX, Release);
        Some(Rebalanced::Moved { from: s, to: f })
    }

    /// A network whose servers are all dropped or parked takes its parked servers back
    /// (e.g. the fast server failed). Returns the sources unparked.
    fn unpark(&self, net: usize) -> Vec<usize> {
        let on_net: Vec<usize> =
            (0..self.links.len()).filter(|&li| self.links[li].net == net && !self.is_disabled(li)).collect();
        if on_net.iter().any(|&li| !self.links[li].parked.load(Acquire)) {
            return Vec::new();
        }
        for &li in &on_net {
            self.links[li].parked.store(false, Release);
            self.links[li].cap.store(1, Release);
        }
        on_net
    }

    /// After a window: each parked server on network `net` whose network's fastest
    /// server in use has, for `UNPARK_WINDOWS` windows in a row (and `UNPARK_AFTER`
    /// from the first of them to `now`), moved less per
    /// connection than `UNPARK_RATIO` times what the parked one moved when it was
    /// parked, gets one connection back, to be measured again; it's parked again only if
    /// it is again `PARK_RATIO` times slower. Before, a parked server waited for every
    /// other server on its network to fail, however slow they became. Only while work
    /// is still waiting to be handed out, as for moves. Returns (source, parked_at,
    /// fastest) for each.
    fn remeasure(&self, net: usize, conn_rates: &[f64], now: Instant) -> Vec<(usize, f64, f64)> {
        let on_net: Vec<usize> =
            (0..self.links.len()).filter(|&li| self.links[li].net == net && !self.is_disabled(li)).collect();
        let parked = |li: &usize| self.links[*li].parked.load(Acquire);
        // In use: not parked and allowed connections (a server none are left to is
        // `unpark`'s case).
        let Some(fastest) = on_net
            .iter()
            .filter(|li| !parked(li) && self.links[**li].cap.load(Acquire) > 0)
            .map(|&li| conn_rates[li])
            .max_by(f64::total_cmp)
        else {
            return Vec::new();
        };
        if fastest <= 0.0 {
            return Vec::new();
        }
        let pending = self.slots.lock().unwrap().contains(&Slot::Pending);
        let mut back = Vec::new();
        for li in on_net.into_iter().filter(parked) {
            let l = &self.links[li];
            let at = f64::from_bits(l.parked_bits.load(Acquire));
            let mut since = l.slow_since.lock().unwrap();
            if !pending || fastest >= at * UNPARK_RATIO {
                l.slow_windows.store(0, Release);
                *since = None;
            } else {
                let first = *since.get_or_insert(now);
                if l.slow_windows.fetch_add(1, AcqRel) + 1 >= UNPARK_WINDOWS && now.duration_since(first) >= UNPARK_AFTER {
                    l.slow_windows.store(0, Release);
                    *since = None;
                    l.parked.store(false, Release);
                    l.cap.store(1, Release);
                    back.push((li, at, fastest));
                }
            }
        }
        back
    }

    fn emit(&self, e: Event) {
        if let Some(cb) = &self.opts.events {
            cb(&e);
        }
    }

    /// Whether anyone is listening: the timeline's events are only made if so.
    fn logging(&self) -> bool {
        self.opts.events.is_some()
    }

    fn at(&self) -> Duration {
        self.started.elapsed()
    }

    fn net_name(&self, li: usize) -> String {
        self.links[li].link.name.clone()
    }

    fn log_asked(&self, at: Duration, li: usize, wid: usize, job: &Job, how: Ask) {
        self.emit(Event::Asked {
            at,
            network: self.net_name(li),
            server: self.server_label(li),
            worker: wid,
            first: job.first,
            last: job.last,
            how,
        });
    }

    fn log_started(&self, li: usize, wid: usize, chunk: usize, copy: bool) {
        if self.logging() {
            self.emit(Event::ChunkStarted { at: self.at(), network: self.net_name(li), worker: wid, chunk, copy });
        }
    }

    fn mirrored(&self) -> bool {
        self.urls.len() > 1
    }

    fn validator(&self, src: usize) -> Option<String> {
        self.validators[src].lock().unwrap().clone()
    }

    /// Server `src` doesn't serve the file this download is made of. Without mirrors
    /// (or for the URL asked for, once its version is known) the file changed: restart.
    /// A mirror is just dropped.
    fn differs(&self, src: usize, why: String) -> ChunkErr {
        if !self.mirrored() || (src == 0 && self.validator(0).is_some()) {
            ChunkErr::Changed
        } else {
            ChunkErr::Differs(why)
        }
    }

    /// Stop using server `src` on every network.
    fn drop_source(&self, src: usize, why: &str) {
        for li in (0..self.links.len()).filter(|&li| self.links[li].src == src) {
            self.disable(li, format!("{}: {why}", server_name(&self.urls[src])));
        }
    }

    /// With a data cap: what network `li`'s next request may ask for, and what its
    /// requests already out still have to bring. Requests are sized to end at the cap,
    /// rather than being cut off there: a cut connection still delivers what was in
    /// flight, which the carrier counts (0.9 MB on the phone at 63 Mbit/s). None: no cap.
    fn allowance(&self, li: usize, slots: &[Slot]) -> Option<(u64, u64)> {
        let b = self.links[li].budget.as_ref()?;
        let net = self.links[li].net;
        let on_net = |l: usize| self.links[l].net == net;
        let out: u64 = slots
            .iter()
            .enumerate()
            .map(|(i, s)| match *s {
                Slot::Reserved { wid } if on_net(wid / self.conns) => self.chunk_len(i),
                Slot::Active { owner, .. } if on_net(owner) => {
                    self.chunk_len(i).saturating_sub(self.chunk_recv[i].load(Relaxed))
                }
                _ => 0,
            })
            .sum();
        Some((b.room().saturating_sub(out), out))
    }

    /// Bytes from the start of `job` to the end of its last chunk.
    fn job_bytes(&self, job: &Job) -> u64 {
        (self.chunk_range(job.last).1 + 1).saturating_sub(job.from)
    }

    /// Link `li`'s network has used up its data cap: drop the network (every server on
    /// it) from this download.
    fn cap_reached(&self, li: usize) {
        let net = self.links[li].net;
        for i in (0..self.links.len()).filter(|&i| self.links[i].net == net) {
            self.disable(i, DATA_CAP_REACHED.into());
        }
    }

    /// The server name shown next to a network's name, when mirrors are used.
    fn server_label(&self, li: usize) -> Option<String> {
        self.mirrored().then(|| server_name(&self.urls[self.links[li].src]))
    }

    /// Next request for worker `wid` on link `li`, whose connection currently moves
    /// `my` bits/s (0 = not measured yet):
    /// 1. a run of pending chunks sized to the worker's speed (see `span_chunks`),
    ///    unless faster links will clear all remaining work first (`steps_aside`);
    /// 2. only when `idle`: the end of another worker's request, as much as ends the
    ///    download soonest, if that is at least `ENDGAME_MIN_ETA` sooner (see
    ///    `behind_share`);
    /// 3. only when `idle`: an endgame duplicate of a chunk whose copy would clearly
    ///    finish later than ours.
    fn take(&self, li: usize, wid: usize, my: f64, idle: bool) -> Option<Job> {
        let mut notes = TakeNotes::default();
        let got = self.take_inner(li, wid, my, idle, &mut notes);
        if self.logging() {
            let at = self.at();
            if notes.stepped_aside && !self.aside[wid].swap(true, Relaxed) {
                self.emit(Event::SteppedAside { at, network: self.net_name(li), worker: wid });
            }
            if let Some(chunk) = notes.no_copy
                && self.no_copy_logged.lock().unwrap().insert((li, chunk))
            {
                self.emit(Event::NoCopyMetered { at, network: self.net_name(li), worker: wid, chunk });
            }
            if let Some((job, how)) = &got {
                self.aside[wid].store(false, Relaxed);
                self.log_asked(at, li, wid, job, *how);
            }
        }
        got.map(|(job, _)| job)
    }

    fn take_inner(&self, li: usize, wid: usize, my: f64, idle: bool, notes: &mut TakeNotes) -> Option<(Job, Ask)> {
        if self.links[li].capped() {
            return None;
        }
        let mut slots = self.slots.lock().unwrap();
        let now = Instant::now();
        let cs = self.chunk_size;

        let allow = self.allowance(li, &slots);
        let fits = |job: &Job| allow.is_none_or(|(a, _)| self.job_bytes(job) <= a);
        let pending = slots.iter().filter(|s| **s == Slot::Pending).count();
        if pending > 0 {
            let limit = self.aside_limit(li, my, &slots, pending);
            if limit == Some(0) {
                notes.stepped_aside = true;
                return None;
            }
            let n = self.span_chunks(li, my, pending).min(limit.unwrap_or(usize::MAX));
            let first = slots.iter().position(|s| *s == Slot::Pending)?;
            let mut last = first;
            while last + 1 < slots.len() && last + 1 - first < n && slots[last + 1] == Slot::Pending {
                last += 1;
            }
            if let Some((a, out)) = allow {
                // Ask only for what the cap still allows.
                while last > first && !fits(&Job::new(first, last, first as u64 * cs)) {
                    last -= 1;
                }
                if self.chunk_len(first) > a {
                    if out == 0 {
                        // Not even one more chunk, and nothing on its way: this network
                        // is done for this download.
                        drop(slots);
                        self.cap_reached(li);
                    }
                    return None;
                }
            }
            for s in &mut slots[first..=last] {
                *s = Slot::Reserved { wid };
            }
            return Some((Job::new(first, last, first as u64 * cs), Ask::Waiting));
        }
        if !idle {
            return None;
        }

        // Take over the chunks of a request that got no response at all for a while (a
        // network that accepted it, then went silent). Its chunks are only Reserved,
        // so the endgame below would never duplicate them.
        {
            let asked = self.asked.lock().unwrap();
            for (owner, a) in asked.iter().enumerate() {
                let Some((sent, f, l)) = *a else { continue };
                let patience = STALL.max(self.links[owner / self.conns].header_latency() * 3);
                if owner == wid || now.duration_since(sent) < patience {
                    continue;
                }
                let Some(first) = (f..=l.min(slots.len() - 1)).find(|&i| slots[i] == Slot::Reserved { wid: owner })
                else {
                    continue;
                };
                let mut last = first;
                while last < l && slots.get(last + 1) == Some(&Slot::Reserved { wid: owner }) {
                    last += 1;
                }
                if !fits(&Job::new(first, last, first as u64 * cs)) {
                    continue;
                }
                for s in &mut slots[first..=last] {
                    *s = Slot::Reserved { wid };
                }
                return Some((Job::new(first, last, first as u64 * cs), Ask::Silent));
            }
        }

        // Take over the end of another worker's request (chunks it reserved and hasn't
        // reached). Nothing is left unclaimed by now, so the owner has nothing else to
        // move on to and only stops early.
        if my > 0.0 {
            let asked = self.asked.lock().unwrap();
            let mut best: Option<(usize, usize, f64)> = None; // (first, last, time saved)
            for (s, e, owner) in foreign_runs(&slots, wid) {
                let gain = |first: usize| {
                    let saved = behind_share(self, &slots, &asked, li, my, (s, e, owner), first)?;
                    (saved >= ENDGAME_MIN_ETA.as_secs_f64()).then_some(saved)
                };
                // The share that ends soonest, of 1 chunk to all of it.
                let pick = (s..=e).filter_map(|first| Some((first, gain(first)?))).max_by(|a, b| a.1.total_cmp(&b.1));
                if let Some((first, saved)) = pick
                    && best.is_none_or(|b| saved > b.2)
                {
                    best = Some((first, e, saved));
                }
            }
            drop(asked);
            if let Some((first, last, _)) = best
                && fits(&Job::new(first, last, first as u64 * cs))
            {
                for s in &mut slots[first..=last] {
                    *s = Slot::Reserved { wid };
                }
                return Some((Job::new(first, last, first as u64 * cs), Ask::Behind));
            }
        }

        if self.links.len() < 2 {
            return None;
        }
        // Duplicate the chunk whose copy is expected to finish last, but only if this
        // worker would get its missing part in at most half that time; and ask only for
        // the part not received yet. Duplicates used to be whole chunks fetched even by
        // networks slower than the one they were helping.
        let rtt = self.links[li].header_latency().as_secs_f64();
        let mut best: Option<(usize, f64, u64)> = None; // (chunk, owner eta, bytes got)
        for (i, slot) in slots.iter().enumerate() {
            let Slot::Active { copies: 1, owner, since } = *slot else { continue };
            if owner == li {
                continue;
            }
            let age = now.duration_since(since).as_secs_f64();
            if age < ENDGAME_MIN_AGE.as_secs_f64() {
                continue;
            }
            // The owner's pace from what it has received; the duplicate starts after what
            // is already written to disk.
            let recv = self.chunk_recv[i].load(Relaxed);
            let eta = if recv == 0 {
                f64::INFINITY
            } else {
                self.chunk_len(i).saturating_sub(recv) as f64 / (recv as f64 / age)
            };
            if eta < ENDGAME_MIN_ETA.as_secs_f64() {
                continue;
            }
            let written = self.chunk_progress[i].load(Relaxed);
            let left = (self.chunk_len(i) - written) as f64;
            let worth = if my > 0.0 {
                rtt + left * 8.0 / my <= eta * ENDGAME_MAX_RATIO
            } else {
                // Our speed is unknown: only rescue a chunk that has stalled outright.
                recv == 0 && age >= STALL.as_secs_f64()
            };
            // A metered network sends no copies: only a chunk that has had nothing at all
            // for a while is taken (a rescue; the connection may be dead, which would
            // otherwise hold the download up until it times out).
            if self.links[li].link.metered && !(recv == 0 && age >= STALL.as_secs_f64()) {
                if worth {
                    notes.no_copy = Some(i);
                }
                continue;
            }
            if worth && best.is_none_or(|(_, b, _)| eta > b) {
                best = Some((i, eta, written));
            }
        }
        let (i, _, written) = best?;
        if !fits(&Job::new(i, i, self.chunk_range(i).0 + written)) {
            return None;
        }
        if let Slot::Active { owner, since, .. } = slots[i] {
            slots[i] = Slot::Active { copies: 2, owner, since };
        }
        Some((Job { dup: true, ..Job::new(i, i, self.chunk_range(i).0 + written) }, Ask::Copy))
    }

    /// How many chunks one request should cover: about `SPAN_TIME` at this worker's
    /// speed, but no more than its speed-proportional share of what is pending, so all
    /// links run out of work at about the same time. Links whose speed isn't known yet
    /// get no share reserved: they may never deliver, and `SPAN_TIME` already leaves
    /// work for them to take. With no speed measured yet, one chunk.
    fn span_chunks(&self, li: usize, my: f64, pending: usize) -> usize {
        if self.single {
            return pending;
        }
        if my <= 0.0 {
            return 1;
        }
        let throttled = self.links[li].was_throttled.load(Relaxed);
        let t = if throttled { SPAN_TIME_THROTTLED } else { SPAN_TIME };
        let by_time = my * t / 8.0 / self.chunk_size as f64;
        let all: f64 = (0..self.links.len())
            .filter(|&i| !self.is_disabled(i))
            .map(|i| {
                let l = &self.links[i];
                l.cap.load(Relaxed) as f64 * l.conn_rate()
            })
            .sum();
        let fair = pending as f64 * my / all.max(my);
        (by_time.min(fair).floor() as usize).clamp(1, pending)
    }

    /// Near the end, a connection much slower than other links' connections leaves the
    /// pending chunks to them when they will finish *all* remaining work before this
    /// one could finish a single chunk. Only links at least `DECLINE_SPEED_RATIO`
    /// times slower per connection step aside, so the fastest link never does and
    /// equal links never wait for each other.
    ///
    /// Speeds per connection are the steady ones (over the last few seconds), not the
    /// ones requests are sized by: those swing several times over within a second, and
    /// one burst of data used to make a slow link that had stepped aside look fast
    /// enough to take the last chunks, which it then took far longer to bring than the
    /// others needed for everything else (seen in the chunk timeline).
    ///
    /// Not stepping aside, it takes no more chunks than it can bring in that time: a
    /// request is sized by the speed of the moment, and after a burst of data a slow
    /// network asked for two of the last chunks; the second began only when the first
    /// was in, 1.5 s later, while the phone waited 1.9 s for it (Windows CI).
    #[cfg(test)]
    fn steps_aside(&self, li: usize, my: f64, slots: &[Slot], pending: usize) -> bool {
        self.aside_limit(li, my, slots, pending) == Some(0)
    }

    /// How many chunks link `li`'s connection may take near the end (see
    /// `steps_aside`): 0 to step aside, None when no faster link makes it wait.
    fn aside_limit(&self, li: usize, my: f64, slots: &[Slot], pending: usize) -> Option<usize> {
        if my <= 0.0 || self.single {
            return None;
        }
        let my = self.links[li].steady_conn_rate();
        if my <= 0.0 {
            return None;
        }
        // Not a parked server: it takes no work, however fast it was. Counted, a failing
        // server stepped aside for the mirror parked for it, which isn't brought back
        // while that server is in use: the download stood still.
        let is_faster: Vec<bool> = (0..self.links.len())
            .map(|i| {
                i != li
                    && !self.is_disabled(i)
                    && !self.links[i].parked.load(Acquire)
                    && self.links[i].steady_conn_rate() >= my * DECLINE_SPEED_RATIO
            })
            .collect();
        // Their speed over the last few seconds too: near the end their connections
        // wait for answers more than they stream, and the speed of the moment dips.
        let faster: f64 = (0..self.links.len())
            .filter(|&i| is_faster[i])
            .map(|i| self.links[i].steady_conn_rate() * self.links[i].cap.load(Relaxed).max(1) as f64)
            .sum();
        if faster <= 0.0 {
            return None;
        }
        // What the faster links have to bring besides the pending chunks: their own
        // requests. Slower links' requests are no work of theirs; counting them made a
        // slow link take one of the last chunks when the fast ones would have finished
        // everything well before it.
        let in_flight: u64 = slots
            .iter()
            .enumerate()
            .map(|(i, s)| match *s {
                Slot::Active { owner, .. } if is_faster[owner] => {
                    self.chunk_len(i).saturating_sub(self.chunk_recv[i].load(Relaxed))
                }
                Slot::Reserved { wid } if is_faster[wid / self.conns] => self.chunk_len(i),
                _ => 0,
            })
            .sum();
        let left = pending as u64 * self.chunk_size + in_flight;
        let mine = self.chunk_size as f64 * 8.0 / my;
        Some((left as f64 * 8.0 / faster / mine).floor().min(pending as f64) as usize)
    }

    /// Move worker `wid` on to chunk `next` of its span, if it still owns it.
    fn advance(&self, li: usize, wid: usize, next: usize) -> bool {
        let mut slots = self.slots.lock().unwrap();
        if slots.get(next) == Some(&Slot::Reserved { wid }) {
            slots[next] = Slot::Active { copies: 1, owner: li, since: Instant::now() };
            true
        } else {
            false
        }
    }

    /// Return chunks `first..=last` that `wid` reserved but never reached to the
    /// pending pool.
    fn unreserve_range(&self, wid: usize, first: usize, last: usize) {
        let mut slots = self.slots.lock().unwrap();
        for s in slots.iter_mut().take(last + 1).skip(first) {
            if *s == (Slot::Reserved { wid }) {
                *s = Slot::Pending;
            }
        }
    }

    /// Hand back chunk `idx` (`success`: finished). True if this call finished it.
    fn release(&self, idx: usize, success: bool) -> bool {
        let mut slots = self.slots.lock().unwrap();
        match slots[idx] {
            Slot::Active { .. } if success => {
                slots[idx] = Slot::Done;
                self.done_flags[idx].store(true, Release);
                if self.remaining.fetch_sub(1, AcqRel) == 1 {
                    self.finished.notify_one();
                }
                self.done_bytes.fetch_add(self.chunk_len(idx), Relaxed);
                self.dirty.store(true, Relaxed);
                return true;
            }
            Slot::Active { copies, owner, since } if copies > 1 => {
                slots[idx] = Slot::Active { copies: copies - 1, owner, since };
            }
            Slot::Active { .. } => {
                slots[idx] = Slot::Pending;
                self.chunk_progress[idx].store(0, Relaxed);
                self.chunk_recv[idx].store(0, Relaxed);
            }
            Slot::Pending | Slot::Reserved { .. } | Slot::Done => {}
        }
        false
    }

    fn set_fatal(&self, e: Error) {
        let mut f = self.fatal.lock().unwrap();
        if f.is_none() {
            *f = Some(e);
        }
        self.stop.store(true, Release);
        self.finished.notify_one();
    }

    fn disable(&self, li: usize, reason: String) {
        {
            let mut d = self.links[li].disabled.lock().unwrap();
            if d.is_none() {
                *d = Some(reason);
            }
        }
        if (0..self.links.len()).all(|i| self.is_disabled(i)) {
            self.set_fatal(Error::AllLinksFailed(self.disabled_reasons()));
        }
    }

    fn disabled_reasons(&self) -> String {
        self.links
            .iter()
            .filter_map(|l| l.disabled.lock().unwrap().as_ref().map(|r| format!("{}: {r}", l.link.name)))
            .collect::<Vec<_>>()
            .join("; ")
    }

    async fn handle_err(&self, li: usize, e: ChunkErr) {
        match e {
            ChunkErr::Changed => self.set_fatal(Error::RemoteChanged),
            ChunkErr::Io(e) => self.set_fatal(Error::Io(e)),
            ChunkErr::Rejected(code) => {
                self.disable(li, format!("server refused this network (HTTP {code})"));
            }
            ChunkErr::Differs(why) => self.drop_source(self.links[li].src, &why),
            ChunkErr::Capped => self.cap_reached(li),
            ChunkErr::Transient(msg) => {
                let link = &self.links[li];
                // Fewer connections first; give the link up only if failures continue.
                link.shed();
                let n = link.failures.fetch_add(1, AcqRel) + 1;
                if n > self.opts.max_retries {
                    self.disable(li, msg);
                } else {
                    tokio::time::sleep(self.opts.retry_delay * n).await;
                }
            }
            ChunkErr::Throttled(code, hint) => {
                // "Slow down" is not a broken network: shed a connection and wait. Other
                // networks pick up the work this worker just released meanwhile.
                let link = &self.links[li];
                link.was_throttled.store(true, Relaxed);
                link.shed();
                // Rate limiters (e.g. Hetzner's mirrors: ~8 requests, then ~1 per 2 s,
                // refused requests counting too) are per address: every extra connection
                // costs requests, so stop adding them on this network for this download.
                link.ramp_done.store(true, Relaxed);
                let n = link.throttles.fetch_add(1, AcqRel) + 1;
                if n > MAX_THROTTLES {
                    self.disable(li, format!("server kept refusing with HTTP {code} (rate limited)"));
                    return;
                }
                // Without a Retry-After hint, start at 2 s (with default settings) and
                // double: quick retries were measured to keep a request quota exhausted.
                let backoff =
                    hint.unwrap_or_else(|| (self.opts.retry_delay * 4 * 2u32.pow((n - 1).min(8))).min(MAX_BACKOFF));
                tokio::time::sleep(backoff).await;
            }
        }
    }

    async fn write(&self, offset: u64, data: Bytes) -> Result<(), ChunkErr> {
        let file = self.file.clone();
        tokio::task::spawn_blocking(move || write_all_at(&file, &data, offset))
            .await
            .map_err(|e| ChunkErr::Io(std::io::Error::other(e)))?
            .map_err(ChunkErr::Io)
    }

    /// Note that worker `wid` is waiting for headers for `job` (None = not waiting).
    fn set_asked(&self, wid: usize, job: Option<Job>) {
        if let Some(a) = self.asked.lock().unwrap().get_mut(wid) {
            *a = job.map(|j| (Instant::now(), j.first, j.last));
        }
    }

    /// Send worker `wid`'s range request for `job` and wait for its response headers.
    async fn send(&self, li: usize, wid: usize, job: Job) -> Result<Response, ChunkErr> {
        self.set_asked(wid, Some(job));
        let r = self.send_inner(li, job).await;
        self.set_asked(wid, None);
        r
    }

    async fn send_inner(&self, li: usize, job: Job) -> Result<Response, ChunkErr> {
        let (start, end) = (job.from, self.chunk_range(job.last).1);
        let link = &self.links[li];
        link.requested.store(true, Relaxed);
        let mut req = link
            .client
            .get(&self.urls[link.src])
            .header(header::RANGE, format!("bytes={start}-{end}"))
            .header(header::ACCEPT_ENCODING, "identity");
        if let Some(v) = self.validator(link.src) {
            req = req.header(header::IF_RANGE, v);
        }
        let t = Instant::now();
        let resp = req.send().await.map_err(|e| ChunkErr::Transient(err_chain(&e)))?;
        link.record_header_latency(t.elapsed());
        Ok(resp)
    }

    /// While streaming, send this worker's next request once the current one is about
    /// to run out: when the bytes left would take about as long as getting response
    /// headers, so the next body starts arriving as this one ends.
    fn send_ahead(self: &Arc<Self>, li: usize, wid: usize, k: usize, rate: f64, left: u64, ahead: &mut Ahead) {
        let link = &self.links[li];
        let now = Instant::now();
        if ahead.next.is_some()
            || now < ahead.next_try
            || self.single
            || rate <= 0.0
            || k >= link.cap.load(Relaxed)
            // A server that limits requests would refuse the extra one.
            || link.was_throttled.load(Relaxed)
        {
            return;
        }
        let lead = (link.header_latency().as_secs_f64() * 1.5).max(0.05) + 0.05;
        if left as f64 * 8.0 / rate > lead {
            return;
        }
        match self.take(li, wid, rate, false) {
            Some(job) => {
                let sh = self.clone();
                ahead.next = Some((job, tokio::spawn(async move { sh.send(li, wid, job).await })));
                ahead.overlapped = true;
            }
            None => ahead.next_try = now + Duration::from_millis(50),
        }
    }

    /// Stream the response to `job` into the file, marking each chunk done as its last
    /// byte lands. Returns early (Ok) when the next chunk was stolen or the current one
    /// was finished by an endgame duplicate. `cur` is set to the chunk this worker
    /// holds while working on it, for the caller to release if it is unfinished.
    #[allow(clippy::too_many_arguments)]
    async fn consume(
        self: &Arc<Self>,
        li: usize,
        wid: usize,
        k: usize,
        job: Job,
        mut resp: Response,
        cur: &mut Option<usize>,
        ahead: &mut Ahead,
    ) -> Result<(), ChunkErr> {
        let (start, end) = (job.from, self.chunk_range(job.last).1);
        let src = self.links[li].src;
        match resp.status() {
            StatusCode::PARTIAL_CONTENT => {}
            StatusCode::OK | StatusCode::RANGE_NOT_SATISFIABLE => {
                return Err(self.differs(src, "doesn't serve this file in ranges".into()));
            }
            // A mirror without the file is no use on any network.
            s if matches!(s.as_u16(), 404 | 410) && self.mirrored() => {
                return Err(ChunkErr::Differs(format!("file not found (HTTP {})", s.as_u16())));
            }
            s if matches!(s.as_u16(), 401 | 403 | 404 | 407 | 410 | 451) => {
                return Err(ChunkErr::Rejected(s.as_u16()));
            }
            s if matches!(s.as_u16(), 429 | 503) => {
                return Err(ChunkErr::Throttled(s.as_u16(), retry_after(&resp)));
            }
            s => return Err(ChunkErr::Transient(format!("HTTP {s}"))),
        }
        match parse_content_range(&resp) {
            Some((a, b, Some(t))) if a == start && b == end && t == self.total() => {}
            Some((_, _, Some(t))) if t != self.total() => {
                return Err(self.differs(src, format!("its file is {t} bytes, not {}", self.total())));
            }
            other => return Err(ChunkErr::Transient(format!("bad Content-Range {other:?}"))),
        }
        // A request sent before this server's version was known carried no If-Range,
        // so check it got the version the download is made of. A mirror's first answer
        // sets its version; after that every answer is checked, since a mirror host may
        // be several machines that don't agree.
        {
            let theirs = validator_of(&resp);
            let mut known = self.validators[src].lock().unwrap();
            match &*known {
                None => *known = theirs,
                Some(_) if (job.verify || src != 0) && theirs != *known => {
                    drop(known);
                    return Err(self.differs(src, "sent a different version of the file".into()));
                }
                Some(_) => {}
            }
        }

        // Own the first chunk now that its bytes are arriving (a duplicate already does).
        if !job.dup && !self.advance(li, wid, job.first) {
            return Ok(()); // taken by another worker while this request was on its way
        }
        let mut c = job.first;
        *cur = Some(c);
        self.log_started(li, wid, c, job.dup);

        let link = &self.links[li];
        let _streaming = Streaming::new(link);
        let (mut cstart, mut cend) = self.chunk_range(c);
        let mut offset = start;
        let mut buf = BytesMut::with_capacity(WRITE_BUF);
        let t0 = Instant::now();
        let mut got = 0u64;
        loop {
            if self.done_flags[c].load(Acquire) || self.stop.load(Acquire) {
                return Ok(());
            }
            self.chunk_recv[c].fetch_max(offset + buf.len() as u64 - cstart, Relaxed);
            let piece = match resp.chunk().await {
                Ok(Some(p)) => p,
                Ok(None) => break,
                Err(e) => return Err(ChunkErr::Transient(err_chain(&e))),
            };
            link.count_bytes(piece.len() as u64);
            if !link.spend(piece.len() as u64) {
                // Dropping `resp` closes the connection: nothing more comes in on it.
                return Err(ChunkErr::Capped);
            }
            for l in &self.opts.limits {
                l.take(piece.len() as u64).await;
            }
            got += piece.len() as u64;
            // This connection's speed: the link's measured per-connection speed, or until
            // there is one, this response's own pace. The latter only after 100 ms: a
            // response sent ahead arrives with its first bytes already buffered, which
            // would make it look many times faster than it is.
            let secs = t0.elapsed().as_secs_f64();
            let rate = match link.conn_rate() {
                r if r > 0.0 => r,
                _ if secs >= 0.1 => got as f64 * 8.0 / secs,
                _ => 0.0,
            };
            let left = (end + 1).saturating_sub(start + got);
            self.send_ahead(li, wid, k, rate, left, ahead);
            let mut piece = &piece[..];
            while !piece.is_empty() {
                // Never let the buffer cross a chunk boundary.
                let room = (cend + 1 - offset) as usize - buf.len();
                let n = room.min(piece.len());
                buf.extend_from_slice(&piece[..n]);
                piece = &piece[n..];
                let chunk_full = offset + buf.len() as u64 == cend + 1;
                if buf.len() >= WRITE_BUF || chunk_full {
                    let data = buf.split().freeze();
                    let len = data.len() as u64;
                    self.write(offset, data).await?;
                    offset += len;
                    self.chunk_progress[c].fetch_max(offset - cstart, Relaxed);
                }
                if chunk_full {
                    if self.release(c, true) && self.logging() {
                        self.emit(Event::ChunkDone {
                            at: self.at(),
                            network: self.net_name(li),
                            server: self.server_label(li),
                            worker: wid,
                            chunk: c,
                            copy: job.dup,
                        });
                    }
                    *cur = None;
                    link.failures.store(0, Relaxed);
                    link.throttles.store(0, Relaxed);
                    if c == job.last {
                        // Read the end of the body so the connection goes back to the
                        // pool for the next request instead of being closed.
                        let _ = tokio::time::timeout(Duration::from_secs(1), resp.chunk()).await;
                        return Ok(());
                    }
                    if !self.advance(li, wid, c + 1) {
                        // The rest was stolen: dropping `resp` closes this connection.
                        return Ok(());
                    }
                    c += 1;
                    *cur = Some(c);
                    self.log_started(li, wid, c, false);
                    (cstart, cend) = self.chunk_range(c);
                }
            }
        }
        Err(ChunkErr::Transient("connection closed before the range finished".into()))
    }

    fn journal(&self) -> Journal {
        let done = self
            .slots
            .lock()
            .unwrap()
            .iter()
            .enumerate()
            .filter(|(_, s)| **s == Slot::Done)
            .map(|(i, _)| i as u32)
            .collect();
        let validators = self
            .urls
            .iter()
            .enumerate()
            .filter_map(|(src, u)| Some((u.clone(), self.validator(src)?)))
            .collect();
        Journal::new(&self.urls[0], self.total(), self.chunk_size, validators, done)
    }

    fn snapshot(&self, bps: &[f64]) -> Progress {
        Progress {
            total: self.total,
            done_bytes: self.done_bytes.load(Relaxed),
            ranged: self.ranged,
            links: self
                .links
                .iter()
                .enumerate()
                .map(|(i, l)| LinkProgress {
                    name: l.link.name.clone(),
                    server: self.server_label(i),
                    bytes: l.bytes.load(Relaxed),
                    bps: bps.get(i).copied().unwrap_or(0.0),
                    connections: l.cap.load(Relaxed),
                    throttled: l.was_throttled.load(Relaxed),
                    disabled: l.disabled.lock().unwrap().clone(),
                    parked: l.parked.load(Relaxed),
                    source: l.src,
                    started: l.first_byte.lock().unwrap().is_some(),
                })
                .collect(),
            parts: None,
        }
    }
}

/// Worker `k` (0-based within its link) only starts new requests while `k < cap` for
/// that link.
async fn worker(
    sh: Arc<Shared>,
    li: usize,
    k: usize,
    wid: usize,
    mut first: Option<(Job, Response)>,
    on_its_way: Option<(Job, InFlight)>,
) {
    let mut ahead = Ahead::new(on_its_way);
    loop {
        if sh.links[li].capped() {
            sh.cap_reached(li);
        }
        if sh.stop.load(Acquire) || sh.is_disabled(li) {
            ahead.cancel(&sh, wid);
            return;
        }
        // The first response, else the request sent ahead (or this link's first request
        // still on its way), else a new request.
        let (job, resp, was_ahead) = if let Some((job, r)) = first.take() {
            (job, Ok(r), false)
        } else if let Some((job, h)) = ahead.next.take() {
            let r = h.await.unwrap_or_else(|e| Err(ChunkErr::Transient(e.to_string())));
            sh.set_asked(wid, None); // (a link's first request doesn't go through `send`)
            (job, r, std::mem::take(&mut ahead.overlapped))
        } else {
            if k >= sh.links[li].cap.load(Acquire) {
                if sh.remaining.load(Acquire) == 0 {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
            let my = sh.links[li].conn_rate();
            match sh.take(li, wid, my, true) {
                Some(job) => (job, sh.send(li, wid, job).await, false),
                None => {
                    if sh.remaining.load(Acquire) == 0 {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    continue;
                }
            }
        };
        let mut cur = None;
        let res = match resp {
            Ok(r) => sh.consume(li, wid, k, job, r, &mut cur, &mut ahead).await,
            Err(e) => Err(e),
        };
        // Hand back whatever this request didn't finish (no-ops for finished chunks).
        if let Some(c) = cur {
            sh.release(c, false);
            if sh.logging() {
                sh.emit(Event::ChunkLeft {
                    at: sh.at(),
                    network: sh.net_name(li),
                    worker: wid,
                    chunk: c,
                    finished_elsewhere: sh.done_flags[c].load(Acquire),
                });
            }
        }
        sh.unreserve_range(wid, job.first, job.last);
        match res {
            Ok(()) => {}
            // The server refused a request sent ahead because the current one was
            // still open: it limits parallel requests. Stop sending ahead on this
            // network (and adding connections), and retry right away rather than
            // backing off — the cause was our own overlap, which is now gone.
            Err(ChunkErr::Throttled(..)) if was_ahead => {
                let link = &sh.links[li];
                link.was_throttled.store(true, Relaxed);
                link.ramp_done.store(true, Relaxed);
            }
            Err(e) => {
                ahead.cancel(&sh, wid);
                sh.handle_err(li, e).await;
            }
        }
    }
}

/// Adaptive connections for one link: add one while it still pays off.
#[derive(Clone)]
struct Ramp {
    /// When the current measurement window started, and the link's byte count then.
    since: Instant,
    bytes_at: u64,
    /// Speed measured before the last added connection (0 = none yet).
    baseline: f64,
    /// Steady mode: windows in a row that showed no gain.
    misses: u32,
}

impl Ramp {
    fn new(now: Instant) -> Self {
        Self { since: now, bytes_at: 0, baseline: 0.0, misses: 0 }
    }

    fn restart(&mut self, now: Instant, bytes: u64) {
        self.since = now;
        self.bytes_at = bytes;
    }

    /// `bytes` = the link's byte count, `smoothed` = its smoothed speed (bits/s).
    /// `room` = its network has connections to spare (with mirrors, a network's
    /// servers share `connections_per_link`).
    fn step(&mut self, l: &LinkState, bytes: u64, smoothed: f64, now: Instant, opts: &Options, room: bool) {
        let cap = l.cap.load(Acquire);
        if l.ramp_done.load(Relaxed) || l.parked.load(Acquire) || cap >= l.max_conns || smoothed <= 0.0 {
            return;
        }
        if !room {
            // Not a sign that another connection wouldn't help: wait, and judge afresh
            // once the network has one to spare (a server dropped or gave one back).
            self.restart(now, bytes);
            return;
        }
        if l.ramp_held(now) {
            // Retry once the hold ends, judged afresh (the old baseline is stale).
            self.baseline = 0.0;
            self.misses = 0;
            self.restart(now, bytes);
            return;
        }
        let window = match opts.ramp_mode {
            RampMode::Quick => opts.ramp_interval,
            RampMode::Steady => opts.ramp_interval * 2,
        };
        let elapsed = now.duration_since(self.since);
        if elapsed < window {
            return;
        }
        let speed = match opts.ramp_mode {
            RampMode::Quick => smoothed,
            // Average over the whole window: one good or bad half-second doesn't decide.
            RampMode::Steady => (bytes - self.bytes_at) as f64 * 8.0 / elapsed.as_secs_f64().max(1e-3),
        };
        self.restart(now, bytes);
        if self.baseline == 0.0 || speed > self.baseline * RAMP_MIN_GAIN {
            l.cap.store(cap + 1, Release);
            self.baseline = speed;
            self.misses = 0;
            return;
        }
        self.misses += 1;
        let allowed = match opts.ramp_mode {
            RampMode::Quick => 1,
            RampMode::Steady => 2,
        };
        if self.misses >= allowed {
            l.ramp_done.store(true, Relaxed);
        }
    }
}

/// The progress reporter of a running download. It stops when the download ends, and
/// also when the download's future is dropped (an app pausing it): a dropped download
/// must not keep reporting, saving its journal, or holding its part file open.
struct Reporter(Option<tokio::task::JoinHandle<()>>);

impl Reporter {
    async fn stop(mut self) {
        if let Some(h) = self.0.take() {
            h.abort();
            let _ = h.await;
        }
    }
}

impl Drop for Reporter {
    fn drop(&mut self) {
        if let Some(h) = &self.0 {
            h.abort();
        }
    }
}

/// Reports the counts one last time when the download ends or is dropped. The
/// periodic report can be up to an interval old, and a dropped download (paused,
/// restarted) gets no more: without this, the data that came in since would go
/// uncounted by whoever adds up what each network carried.
struct FinalReport(Arc<Shared>);

impl Drop for FinalReport {
    fn drop(&mut self) {
        if let Some(cb) = &self.0.opts.progress {
            cb(&self.0.snapshot(&vec![0.0; self.0.links.len()]));
        }
    }
}

/// Saves the journal one last time when the download stops, whether it finished,
/// failed or was dropped, so a resume re-fetches as little as possible.
struct SaveJournal(Arc<Shared>, PathBuf);

impl Drop for SaveJournal {
    fn drop(&mut self) {
        self.0.close_journal(&self.1);
    }
}

/// Periodically reports progress (with smoothed per-link speed) and saves the journal.
fn spawn_reporter(sh: Arc<Shared>, journal: Option<PathBuf>) -> Reporter {
    Reporter(Some(tokio::spawn(async move {
        let n = sh.links.len();
        let mut last = vec![0u64; n];
        // Hinted links start from their remembered speed; measurements blend in.
        let mut bps: Vec<f64> = sh.links.iter().map(|l| l.rate()).collect();
        // What the user sees: the speed right now, which falls to 0 while a link idles
        // (`bps` keeps an idle link's last speed for scheduling).
        let mut shown = vec![0f64; n];
        // A hinted link already starts at the connection count it settled on before; it
        // only adds more if they beat the remembered speed.
        let mut ramp: Vec<Ramp> = bps.iter().map(|&b| Ramp { baseline: b, ..Ramp::new(Instant::now()) }).collect();
        let mut t = Instant::now();
        let began = t;
        let rebalance_every = (sh.opts.ramp_interval * 2).max(sh.opts.progress_interval * 4);
        let mut next_rebalance = t + rebalance_every;
        // The current rebalancing window: when it began, each source's byte count then,
        // and the sum over its ticks of the connections each source had in use.
        let mut win_start = t;
        let mut win_bytes = vec![0u64; n];
        let mut win_conns = vec![0f64; n];
        let mut win_ticks = 0u32;
        // Per link: connection-seconds spent streaming so far, and (time, bytes, that)
        // at each tick of the last `STEADY_WINDOW`, for the steady speed.
        let mut streamed = vec![0f64; n];
        let mut history: Vec<std::collections::VecDeque<(Instant, u64, f64)>> = vec![Default::default(); n];
        let mut tick = tokio::time::interval(sh.opts.progress_interval);
        tick.tick().await;
        loop {
            tick.tick().await;
            let dt = t.elapsed().as_secs_f64().max(1e-3);
            t = Instant::now();
            for (i, l) in sh.links.iter().enumerate() {
                let b = l.bytes.load(Relaxed);
                let inst = (b - last[i]) as f64 * 8.0 / dt;
                shown[i] = if shown[i] == 0.0 { inst } else { 0.6 * shown[i] + 0.4 * inst };
                let streaming = l.streaming.load(Relaxed);
                let idle = b == last[i] && streaming == 0;
                if !idle {
                    bps[i] = if bps[i] == 0.0 { inst } else { 0.6 * bps[i] + 0.4 * inst };
                }
                l.rate_bits.store(bps[i].to_bits(), Relaxed);
                last[i] = b;
                streamed[i] += streaming as f64 * dt;
                let h = &mut history[i];
                h.push_back((t, b, streamed[i]));
                while h.len() > 2 && t.duration_since(h[1].0) >= STEADY_WINDOW {
                    h.pop_front();
                }
                let (_, b0, s0) = h[0];
                let secs = streamed[i] - s0;
                if secs >= STEADY_MIN_STREAMING {
                    l.steady_bits.store(((b - b0) as f64 * 8.0 / secs).to_bits(), Relaxed);
                }
            }
            for (i, l) in sh.links.iter().enumerate() {
                // With mirrors, a connection is worth adding only if it raises the whole
                // network's speed, not just its own server's share of it: on a network
                // that is itself the limit, one server would gain only what another lost.
                let (b, speed) = if sh.mirrored() {
                    (0..n)
                        .filter(|&j| sh.links[j].net == l.net && !sh.is_disabled(j))
                        .fold((0, 0.0), |(b, s), j| (b + last[j], s + bps[j]))
                } else {
                    (last[i], bps[i])
                };
                ramp[i].step(l, b, speed, t, &sh.opts, sh.net_has_room(l.net));
            }
            if sh.mirrored() {
                // A network left with only parked servers (the fast one failed) takes them
                // back at once, not at the next window.
                let nets = sh.links.iter().map(|l| l.net).max().map_or(0, |m| m + 1);
                for net in 0..nets {
                    for li in sh.unpark(net) {
                        sh.emit(Event::Unparked {
                            network: sh.links[li].link.name.clone(),
                            server: server_name(&sh.urls[sh.links[li].src]),
                            why: Unpark::Alone,
                        });
                    }
                }
                // Connections in use this tick: right after a move, the server that gave
                // one up still has it finishing a request.
                for (i, l) in sh.links.iter().enumerate() {
                    win_conns[i] += l.cap.load(Acquire).max(l.streaming.load(Relaxed)) as f64;
                }
                win_ticks += 1;
                if t >= next_rebalance {
                    let secs = t.duration_since(win_start).as_secs_f64().max(1e-3);
                    let conn_rates: Vec<f64> = (0..n)
                        .map(|i| {
                            let moved = (last[i] - win_bytes[i]) as f64 * 8.0 / secs;
                            moved / (win_conns[i] / win_ticks.max(1) as f64).max(1.0)
                        })
                        .collect();
                    let nets = sh.links.iter().map(|l| l.net).max().map_or(0, |m| m + 1);
                    for net in 0..nets {
                        let on_net: Vec<usize> =
                            (0..n).filter(|&li| sh.links[li].net == net && !sh.is_disabled(li)).collect();
                        let Some(&first) = on_net.first() else { continue };
                        let network = sh.links[first].link.name.clone();
                        if sh.opts.events.is_some() {
                            let servers = on_net
                                .iter()
                                .map(|&li| ServerSpeed {
                                    server: server_name(&sh.urls[sh.links[li].src]),
                                    conn_bps: conn_rates[li],
                                    connections: sh.links[li].cap.load(Acquire),
                                })
                                .collect();
                            sh.emit(Event::Speeds { network: network.clone(), servers });
                        }
                        let name = |li: usize| server_name(&sh.urls[sh.links[li].src]);
                        // A server still waiting for its first data during this window
                        // looks slow but hasn't started: judge at the next window.
                        let settling = on_net.iter().any(|&li| {
                            let l = &sh.links[li];
                            l.cap.load(Acquire) > 0
                                && match *l.first_byte.lock().unwrap() {
                                    Some(fb) => fb > win_start,
                                    None => l.requested.load(Relaxed) && t.duration_since(began) < FIRST_BYTE_WAIT,
                                }
                        });
                        if settling {
                            continue;
                        }
                        // A parked server measured again: this window's split is judged
                        // at the next, with it.
                        let back = sh.remeasure(net, &conn_rates, t);
                        if !back.is_empty() {
                            for (li, parked_at, fastest) in back {
                                sh.emit(Event::Unparked {
                                    network: network.clone(),
                                    server: name(li),
                                    why: Unpark::Slowed { parked_at, fastest },
                                });
                            }
                            continue;
                        }
                        match sh.rebalance(net, &conn_rates) {
                            Some(Rebalanced::Moved { from, to }) => {
                                sh.emit(Event::ConnectionMoved { network, from: name(from), to: name(to) })
                            }
                            Some(Rebalanced::Parked { server, to }) => {
                                sh.emit(Event::Parked { network, server: name(server), to: name(to) })
                            }
                            None => {}
                        }
                    }
                    // A fresh window, measured with the new split.
                    win_start = t;
                    win_bytes.clone_from(&last);
                    win_conns.iter_mut().for_each(|c| *c = 0.0);
                    win_ticks = 0;
                    next_rebalance = t + rebalance_every;
                }
            }
            if let Some(cb) = &sh.opts.progress {
                cb(&sh.snapshot(&shown));
            }
            if let Some(p) = &journal
                && sh.dirty.swap(false, Relaxed)
            {
                sh.save_journal(p);
            }
        }
    })))
}

// ---------------------------------------------------------------------------
// One download attempt
// ---------------------------------------------------------------------------

fn parse_content_range(resp: &Response) -> Option<(u64, u64, Option<u64>)> {
    let v = resp.headers().get(header::CONTENT_RANGE)?.to_str().ok()?;
    let rest = v.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (a, b) = range.split_once('-')?;
    let total = if total.trim() == "*" { None } else { Some(total.trim().parse().ok()?) };
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?, total))
}

/// Strong ETag if the server sent one, else Last-Modified.
fn validator_of(resp: &Response) -> Option<String> {
    let h = resp.headers();
    if let Some(etag) = h.get(header::ETAG).and_then(|v| v.to_str().ok())
        && !etag.starts_with("W/")
    {
        return Some(etag.to_string());
    }
    h.get(header::LAST_MODIFIED).and_then(|v| v.to_str().ok()).map(str::to_string)
}

/// "host" or "host:port" of a URL, for messages and progress.
fn server_name(url: &str) -> String {
    let Ok(u) = reqwest::Url::parse(url) else { return url.to_string() };
    match (u.host_str(), u.port()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (Some(h), None) => h.to_string(),
        _ => url.to_string(),
    }
}

/// A request on its way: resolves to its response (headers received) or the failure.
type InFlight = tokio::task::JoinHandle<Result<Response, ChunkErr>>;

/// A link's first request: `link` asks for bytes `start..=end` (`None` = to the end).
struct Probe {
    link: usize,
    chunk: usize,
    start: u64,
    end: Option<u64>,
    /// The version of the file on this link's server, from the journal (resume).
    if_range: Option<String>,
}

/// Send every link's first request at once, each for a different chunk. Returns at the
/// first response with data: its index into `probes`, the response, and the requests
/// still on their way (with their probe index). Those aren't cancelled: each becomes
/// that link's first piece of work. Cancelling them used to waste the bytes already on
/// their way and, with servers that count open connections, got the next request
/// refused.
///
/// With mirrors (`prefer_ranges`), a whole-file answer (a server without ranges) is
/// kept only as a fallback while any other server may still answer with a range.
async fn probe_race(
    links: &[LinkState],
    urls: &[String],
    probes: &[Probe],
    prefer_ranges: bool,
) -> Result<(usize, Response, Vec<(usize, InFlight)>), Error> {
    // Cancelled if the download is dropped mid-race; the probes still open when it
    // ends are handed to the caller.
    let mut pending = Cancel(Vec::new());
    pending.0 = probes
        .iter()
        .enumerate()
        .map(|(p, pr)| {
            let l = &links[pr.link];
            let range = match pr.end {
                Some(e) => format!("bytes={}-{e}", pr.start),
                None => format!("bytes={}-", pr.start),
            };
            let mut req =
                l.client.get(&urls[l.src]).header(header::RANGE, range).header(header::ACCEPT_ENCODING, "identity");
            if let Some(v) = &pr.if_range {
                req = req.header(header::IF_RANGE, v);
            }
            let name = l.link.name.clone();
            let task = tokio::spawn(async move {
                req.send().await.map_err(|e| ChunkErr::Transient(format!("{name}: {}", err_chain(&e))))
            });
            (p, task)
        })
        .collect();
    let mut last_err = None;
    let mut unsatisfiable = None;
    let mut whole = None;
    // With mirrors, the URL asked for defines the file (its size): a mirror's ranged
    // answer waits up to `PRIMARY_GRACE` for that URL's own, then wins without it.
    let from_primary = |p: usize| links[probes[p].link].src == 0;
    let mut held: Vec<(usize, Response)> = Vec::new();
    let mut deadline: Option<Instant> = None;
    loop {
        let primary_waiting = pending.0.iter().any(|(p, _)| from_primary(*p));
        if !held.is_empty() && (!primary_waiting || deadline.is_some_and(|d| Instant::now() >= d)) {
            // The URL asked for answered with the whole file (no ranges) and a different
            // size from the mirror's: its file is the one wanted, so stream it alone.
            if let Some((wp, wresp)) = whole.take_if(|(wp, wresp): &mut (usize, Response)| {
                let mirror_total = parse_content_range(&held[0].1).and_then(|(_, _, t)| t);
                from_primary(*wp) && wresp.content_length().is_some_and(|n| Some(n) != mirror_total)
            }) {
                return Ok((wp, wresp, std::mem::take(&mut pending.0)));
            }
            let (p, resp) = held.remove(0);
            // The other held answers become their sources' first work, like requests
            // still on their way.
            pending.0.extend(held.into_iter().map(|(q, r)| (q, tokio::spawn(async move { Ok(r) }))));
            return Ok((p, resp, std::mem::take(&mut pending.0)));
        }
        if pending.0.is_empty() {
            break;
        }
        let next = select_all(pending.0.iter_mut().map(|(_, h)| h));
        let (r, idx, _) = match deadline {
            Some(d) => match tokio::time::timeout_at(d.into(), next).await {
                Ok(x) => x,
                Err(_) => continue,
            },
            None => next.await,
        };
        let (p, _) = pending.0.remove(idx);
        match r {
            Ok(Ok(resp)) if prefer_ranges && resp.status() == StatusCode::PARTIAL_CONTENT && !from_primary(p) => {
                deadline.get_or_insert(Instant::now() + PRIMARY_GRACE);
                held.push((p, resp));
            }
            Ok(Ok(resp)) if prefer_ranges && resp.status() == StatusCode::OK => {
                whole.get_or_insert((p, resp));
            }
            Ok(Ok(resp)) if resp.status().is_success() => return Ok((p, resp, std::mem::take(&mut pending.0))),
            // Nothing at that offset: an empty file, one that shrank since the journal
            // was written, or (for a later chunk) a small file. An answer, but wait for
            // one with data; the caller falls back to a plain GET if none comes.
            Ok(Ok(resp)) if resp.status() == StatusCode::RANGE_NOT_SATISFIABLE => {
                unsatisfiable.get_or_insert((p, resp));
            }
            Ok(Ok(resp)) => last_err = Some(Error::Status(resp.status().as_u16())),
            Ok(Err(ChunkErr::Transient(m))) => last_err = Some(Error::Unreachable(m)),
            Ok(Err(_)) => {}
            Err(e) => last_err = Some(Error::Unreachable(e.to_string())),
        }
    }
    if let Some((p, resp)) = whole.or(unsatisfiable) {
        return Ok((p, resp, Vec::new()));
    }
    Err(last_err.unwrap_or(Error::NoLinks))
}

async fn download_once(url: &str, out: &Path, links: &[Link], opts: &Options) -> Result<Summary, Error> {
    let started = Instant::now();
    let part = part_path(out);
    let jpath = journal_path(out);
    let conns = opts.connections_per_link.max(1);

    // The servers: the URL asked for, then each distinct mirror.
    let mut urls = vec![url.to_string()];
    for m in &opts.mirrors {
        if !urls.contains(m) {
            urls.push(m.clone());
        }
    }
    let n_src = urls.len();
    // One source per (network, server), network by network. A network's servers share
    // its `connections_per_link` (each gets at least one), and with mirrors its
    // remembered speed and connections are split between them.
    let mut states = Vec::with_capacity(links.len() * n_src);
    for (net, l) in links.iter().enumerate() {
        let hint = opts.link_hints.iter().find(|h| h.name == l.name).map(|h| LinkHint {
            bps: h.bps / n_src as f64,
            connections: (h.connections / n_src).max(1),
            ..h.clone()
        });
        for src in 0..n_src {
            // The browser's headers (cookies above all) go to the URL asked for only.
            let headers: &[(String, String)] = if src == 0 { &opts.headers } else { &[] };
            let mut s = LinkState::with_headers(l, conns, hint.as_ref(), headers)?;
            s.src = src;
            s.net = net;
            s.budget = opts.budgets.iter().find(|(n, _)| *n == l.name).map(|(_, b)| b.clone());
            if s.capped() {
                *s.disabled.get_mut().unwrap() = Some(DATA_CAP_REACHED.into());
            }
            states.push(s);
        }
    }
    if states.iter().all(|s| s.capped()) {
        let names: Vec<String> = links.iter().map(|l| format!("{}: {DATA_CAP_REACHED}", l.name)).collect();
        return Err(Error::AllLinksFailed(names.join("; ")));
    }
    let single = states.len() == 1 && conns == 1;

    // A previous run's journal is only trusted if it has a version to check against.
    let prev = Journal::load(&jpath)
        .map(|mut j| {
            if j.url != url && opts.previous_url.as_deref() == Some(j.url.as_str()) {
                if let Some(v) = j.validators.remove(&j.url) {
                    j.validators.insert(url.to_string(), v);
                }
                j.validator = j.validators.get(url).cloned();
                j.url = url.to_string();
            }
            j
        })
        .filter(|j| j.url == url && !j.validators.is_empty() && part.exists());
    let cs = prev.as_ref().map_or(opts.chunk_size, |j| j.chunk_size).max(1);
    // Resuming, only sources whose server's version the journal knows race (with
    // If-Range): whichever answers first then proves the part file is still good. The
    // others start once the download is set up.
    let known = |j: &Journal| -> Vec<usize> {
        (0..states.len())
            .filter(|&li| !states[li].capped() && j.validators.contains_key(&urls[states[li].src]))
            .collect()
    };
    let prev = prev.filter(|j| !known(j).is_empty());
    let racers: Vec<usize> = match &prev {
        Some(j) => known(j),
        None => (0..states.len()).filter(|&li| !states[li].capped()).collect(),
    };
    // Each source's first request asks for a different chunk: the first missing ones
    // (on a fresh download, chunks 0, 1, 2, ...), so every source starts on its own
    // work. A finished file that was never renamed (crash at the very end) probes
    // chunk 0.
    let missing: Vec<usize> = match &prev {
        Some(j) => {
            let n = j.total.div_ceil(cs) as u32;
            (0..n).filter(|i| !j.done.contains(i)).take(racers.len()).map(|i| i as usize).collect()
        }
        None => (0..racers.len()).collect(),
    };
    let missing = if missing.is_empty() { vec![0] } else { missing };
    for &li in racers.iter().take(missing.len()) {
        states[li].requested.store(true, Relaxed);
    }
    let probes: Vec<Probe> = missing
        .iter()
        .zip(&racers)
        .map(|(&chunk, &link)| {
            let start = chunk as u64 * cs;
            // A lone connection asks for the rest of the file (fresh) or the first run
            // of missing chunks (resume), so it needs no further requests; otherwise one
            // chunk, and the next request, sized to measured speed, follows while it
            // streams. The server clamps the end of a range to the file's last byte.
            let end = if single {
                prev.as_ref().map(|j| {
                    let n = j.total.div_ceil(cs) as u32;
                    let mut last = chunk as u32;
                    while last + 1 < n && !j.done.contains(&(last + 1)) {
                        last += 1;
                    }
                    (last as u64 + 1) * cs - 1
                })
            } else {
                Some(start + cs - 1)
            };
            let if_range = prev.as_ref().and_then(|j| j.validators.get(&urls[states[link].src]).cloned());
            Probe { link, chunk, start, end, if_range }
        })
        .collect();

    // If every link is told to slow down (429/503) on the very first request, wait and
    // try again a few times rather than failing outright.
    let mut attempt = 0u32;
    let mut probes_sent;
    let (win, resp, others) = loop {
        probes_sent = Instant::now();
        let r = probe_race(&states, &urls, &probes, n_src > 1).await;
        match r {
            Err(Error::Status(429 | 503)) if attempt < 4 => {
                attempt += 1;
                for l in &states {
                    l.was_throttled.store(true, Relaxed);
                    l.hold_ramp();
                }
                tokio::time::sleep((opts.retry_delay * 2u32.pow(attempt)).min(MAX_BACKOFF)).await;
            }
            other => break other?,
        }
    };
    let ttfb = started.elapsed();
    let winner = probes[win].link;
    // Cancelled unless handed to workers below (single stream, or an early error).
    let mut others = Cancel(others);
    if resp.status() != StatusCode::PARTIAL_CONTENT {
        // One stream on one network: cancel the others' first requests now, not after
        // the download (on a server without ranges each would be a whole-file stream).
        others = Cancel(Vec::new());
    }
    if resp.status() == StatusCode::RANGE_NOT_SATISFIABLE {
        // Nothing at that offset (empty file, or it shrank): fetch it whole, no range.
        drop(resp);
        let _ = std::fs::remove_file(&jpath);
        let resp = states[winner]
            .client
            .get(&urls[states[winner].src])
            .header(header::ACCEPT_ENCODING, "identity")
            .send()
            .await
            .map_err(|e| Error::Unreachable(format!("{}: {}", states[winner].link.name, err_chain(&e))))?;
        if !resp.status().is_success() {
            return Err(Error::Status(resp.status().as_u16()));
        }
        return single_stream(urls, out, states, winner, resp, opts, started, ttfb).await;
    }
    if resp.status() != StatusCode::PARTIAL_CONTENT {
        // No range support (or the file changed since the journal): one stream, one link.
        let _ = std::fs::remove_file(&jpath);
        return single_stream(urls, out, states, winner, resp, opts, started, ttfb).await;
    }

    let Some((a, _b, Some(total))) = parse_content_range(&resp) else {
        return Err(Error::Protocol("206 without a usable Content-Range".into()));
    };
    if a != probes[win].start {
        return Err(Error::Protocol(format!("asked for byte {}, got {a}", probes[win].start)));
    }
    let validator = validator_of(&resp);
    let win_src = states[winner].src;
    let journaled = validator.is_some();
    let had_journal = prev.is_some();
    let resume = prev.filter(|j| j.total == total && j.validators.get(&urls[win_src]) == validator.as_ref());
    if had_journal && resume.is_none() {
        // Starting over: the other first requests carried versions from the journal,
        // which no longer apply: cancel them, fresh ones follow.
        others = Cancel(Vec::new());
    }
    // What each server's version is known to be: from the journal when resuming, and
    // the winner's from its answer.
    let validators: Vec<Mutex<Option<String>>> = urls
        .iter()
        .enumerate()
        .map(|(src, u)| {
            let v = if src == win_src {
                validator.clone()
            } else {
                resume.as_ref().and_then(|j| j.validators.get(u).cloned())
            };
            Mutex::new(v)
        })
        .collect();

    let file = if resume.is_some() {
        OpenOptions::new().read(true).write(true).open(&part)?
    } else {
        let f = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&part)?;
        f.set_len(total)?;
        f
    };

    let n_chunks = total.div_ceil(cs) as usize;
    let mut slots = vec![Slot::Pending; n_chunks];
    let mut resumed_bytes = 0;
    if let Some(j) = &resume {
        for &i in &j.done {
            if let Some(s) = slots.get_mut(i as usize) {
                *s = Slot::Done;
                let start = i as u64 * cs;
                resumed_bytes += (start + cs).min(total) - start;
            }
        }
    }
    // Each answered first request covers its probe's chunk (a lone connection's: a run
    // of chunks); that link's first worker owns them. A crash after every chunk was
    // written leaves nothing to do, so the probe is just dropped.
    let claim = |slots: &mut Vec<Slot>, pr: &Probe| -> Option<Job> {
        if pr.chunk >= n_chunks {
            return None; // past the end of a small file
        }
        let wid = pr.link * conns;
        let end_idx = pr.end.map_or(n_chunks - 1, |e| (e / cs) as usize).min(n_chunks - 1);
        let mut last = None;
        for (i, s) in slots.iter_mut().enumerate().take(end_idx + 1).skip(pr.chunk) {
            if *s != Slot::Pending {
                break;
            }
            *s = Slot::Reserved { wid };
            last = Some(i);
        }
        Some(Job::new(pr.chunk, last?, pr.start))
    };
    let first = claim(&mut slots, &probes[win]).map(|job| (job, resp));
    // The other links' first requests, still on their way, become their first work
    // (a probe past the end of a small file is cancelled when `others` drops).
    let mut ahead: Vec<Option<(Job, InFlight)>> = (0..states.len()).map(|_| None).collect();
    for (p, h) in std::mem::take(&mut others.0) {
        match claim(&mut slots, &probes[p]) {
            Some(job) => ahead[probes[p].link] = Some((Job { verify: resume.is_none(), ..job }, h)),
            None => others.0.push((p, h)),
        }
    }
    drop(others);
    let remaining = slots.iter().filter(|s| **s != Slot::Done).count();

    let sh = Arc::new(Shared {
        urls,
        total: Some(total),
        chunk_size: cs,
        validators,
        ranged: true,
        file: Arc::new(file),
        done_flags: slots.iter().map(|s| AtomicBool::new(*s == Slot::Done)).collect(),
        chunk_progress: (0..n_chunks).map(|_| AtomicU64::new(0)).collect(),
        chunk_recv: (0..n_chunks).map(|_| AtomicU64::new(0)).collect(),
        slots: Mutex::new(slots),
        links: states,
        remaining: AtomicUsize::new(remaining),
        done_bytes: AtomicU64::new(resumed_bytes),
        dirty: AtomicBool::new(true),
        stop: AtomicBool::new(false),
        journal_closed: Mutex::new(false),
        fatal: Mutex::new(None),
        opts: opts.clone(),
        conns,
        single,
        finished: tokio::sync::Notify::new(),
        // The other links' first requests are still waiting for headers.
        asked: Mutex::new(
            (0..ahead.len() * conns)
                .map(|wid| match &ahead[wid / conns] {
                    Some((job, _)) if wid % conns == 0 => Some((probes_sent, job.first, job.last)),
                    _ => None,
                })
                .collect(),
        ),
        started,
        aside: (0..ahead.len() * conns).map(|_| AtomicBool::new(false)).collect(),
        no_copy_logged: Mutex::new(Default::default()),
    });
    // The first requests, sent before there was anyone to give them to.
    if sh.logging() {
        let at = probes_sent.duration_since(started);
        if let Some((job, _)) = &first {
            sh.log_asked(at, winner, winner * conns, job, Ask::First);
        }
        for (li, a) in ahead.iter().enumerate() {
            if let Some((job, _)) = a {
                sh.log_asked(at, li, li * conns, job, Ask::First);
            }
        }
    }
    if journaled {
        sh.save_journal(&jpath);
    }
    // These two are declared before the reporter and the workers, so they drop after
    // them: the last report and the last save see everything the workers did.
    let _final_report = FinalReport(sh.clone());
    let save_journal = journaled.then(|| SaveJournal(sh.clone(), jpath.clone()));

    let reporter = spawn_reporter(sh.clone(), journaled.then(|| jpath.clone()));
    let mut workers = JoinSet::new();
    let mut first = first;
    for (li, link_ahead) in ahead.iter_mut().enumerate() {
        for k in 0..conns {
            let wid = li * conns + k;
            // Each link's first worker gets that link's first request.
            let (pre, on_its_way) = if k == 0 {
                (if li == winner { first.take() } else { None }, link_ahead.take())
            } else {
                (None, None)
            };
            workers.spawn(worker(sh.clone(), li, k, wid, pre, on_its_way));
        }
    }
    // Every chunk done (or a fatal error): stop the workers still waiting on a slow or
    // stalled connection whose chunk a duplicate already finished.
    tokio::select! {
        _ = async { while workers.join_next().await.is_some() {} } => {}
        _ = sh.finished.notified() => {}
    }
    sh.stop.store(true, Release);
    workers.abort_all();
    while workers.join_next().await.is_some() {}
    reporter.stop().await;
    drop(save_journal);
    let elapsed = started.elapsed();
    let link_summary = final_links(&sh, elapsed);
    if let Some(cb) = &opts.progress {
        cb(&sh.snapshot(&link_summary.iter().map(|l| l.bps).collect::<Vec<_>>()));
    }
    if let Some(e) = sh.fatal.lock().unwrap().take() {
        return Err(e);
    }
    if sh.remaining.load(Acquire) > 0 {
        return Err(Error::AllLinksFailed(sh.disabled_reasons()));
    }
    drop(sh);

    finish(&part, out, opts).await?;
    let _ = std::fs::remove_file(&jpath);
    Ok(Summary {
        path: out.to_path_buf(),
        bytes: total,
        resumed_bytes,
        elapsed,
        ttfb,
        ranged: true,
        links: link_summary,
        also: Vec::new(),
        note: None,
    })
}

#[allow(clippy::too_many_arguments)]
async fn single_stream(
    urls: Vec<String>,
    out: &Path,
    states: Vec<LinkState>,
    winner: usize,
    mut resp: Response,
    opts: &Options,
    started: Instant,
    ttfb: Duration,
) -> Result<Summary, Error> {
    let part = part_path(out);
    let total = resp.content_length();
    let file = OpenOptions::new().write(true).create(true).truncate(true).open(&part)?;
    let sh = Arc::new(Shared {
        validators: urls.iter().map(|_| Mutex::new(None)).collect(),
        urls,
        total,
        chunk_size: 0,
        ranged: false,
        file: Arc::new(file),
        links: states,
        slots: Mutex::new(Vec::new()),
        done_flags: Vec::new(),
        chunk_progress: Vec::new(),
        chunk_recv: Vec::new(),
        remaining: AtomicUsize::new(0),
        done_bytes: AtomicU64::new(0),
        dirty: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        journal_closed: Mutex::new(false),
        fatal: Mutex::new(None),
        opts: opts.clone(),
        conns: 1,
        single: true,
        finished: tokio::sync::Notify::new(),
        asked: Mutex::new(Vec::new()),
        started,
        aside: Vec::new(),
        no_copy_logged: Mutex::new(Default::default()),
    });
    let _final_report = FinalReport(sh.clone());
    let reporter = spawn_reporter(sh.clone(), None);
    let result: Result<u64, Error> = async {
        let mut offset = 0u64;
        let mut buf = BytesMut::with_capacity(WRITE_BUF);
        loop {
            let piece = resp
                .chunk()
                .await
                .map_err(|e| Error::AllLinksFailed(format!("{}: {}", sh.links[winner].link.name, err_chain(&e))))?;
            let end = piece.is_none();
            if let Some(p) = piece {
                let l = &sh.links[winner];
                l.count_bytes(p.len() as u64);
                if !l.spend(p.len() as u64) {
                    return Err(Error::AllLinksFailed(format!("{}: {DATA_CAP_REACHED}", l.link.name)));
                }
                for lim in &sh.opts.limits {
                    lim.take(p.len() as u64).await;
                }
                buf.extend_from_slice(&p);
            }
            if buf.len() >= WRITE_BUF || (end && !buf.is_empty()) {
                let data = buf.split().freeze();
                let n = data.len() as u64;
                sh.write(offset, data).await.map_err(|e| match e {
                    ChunkErr::Io(e) => Error::Io(e),
                    _ => Error::Protocol("write failed".into()),
                })?;
                offset += n;
                sh.done_bytes.store(offset, Relaxed);
            }
            if end {
                return Ok(offset);
            }
        }
    }
    .await;
    reporter.stop().await;
    let elapsed = started.elapsed();
    let link_summary = final_links(&sh, elapsed);
    if let Some(cb) = &opts.progress {
        cb(&sh.snapshot(&link_summary.iter().map(|l| l.bps).collect::<Vec<_>>()));
    }
    let bytes = result?;
    if let Some(t) = total
        && t != bytes
    {
        return Err(Error::Protocol(format!("expected {t} bytes, got {bytes}")));
    }
    drop(sh);
    finish(&part, out, opts).await?;
    Ok(Summary { path: out.to_path_buf(), bytes, resumed_bytes: 0, elapsed, ttfb, ranged: false, links: link_summary, also: Vec::new(), note: None })
}

fn final_links(sh: &Shared, elapsed: Duration) -> Vec<LinkProgress> {
    let secs = elapsed.as_secs_f64().max(1e-3);
    sh.links
        .iter()
        .enumerate()
        .map(|(li, l)| {
            let bytes = l.bytes.load(Relaxed);
            LinkProgress {
                name: l.link.name.clone(),
                server: sh.server_label(li),
                bytes,
                bps: bytes as f64 * 8.0 / secs,
                connections: l.cap.load(Relaxed),
                throttled: l.was_throttled.load(Relaxed),
                disabled: l.disabled.lock().unwrap().clone(),
                parked: l.parked.load(Relaxed),
                source: l.src,
                started: bytes > 0,
            }
        })
        .collect()
}

/// Verify the checksum (if requested) and move the part file into place.
pub(crate) async fn finish(part: &Path, out: &Path, opts: &Options) -> Result<(), Error> {
    if let Some(expected) = &opts.expected_sha256 {
        let p = part.to_path_buf();
        let actual = tokio::task::spawn_blocking(move || -> std::io::Result<String> {
            let mut f = File::open(p)?;
            let mut h = Sha256::new();
            let mut buf = vec![0u8; 1 << 20];
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            Ok(hex::encode(h.finalize()))
        })
        .await
        .map_err(std::io::Error::other)??;
        if !actual.eq_ignore_ascii_case(expected.trim()) {
            return Err(Error::Checksum { expected: expected.clone(), actual });
        }
    }
    // `rename` would silently replace an existing file. If one appeared while we were
    // downloading, keep the part file so nothing is lost and report it.
    if !opts.overwrite && out.exists() {
        return Err(Error::Exists(out.to_path_buf()));
    }
    std::fs::rename(part, out)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    fn link(max_conns: usize) -> LinkState {
        install_crypto();
        LinkState::new(&Link::new("t", IpAddr::V4(Ipv4Addr::LOCALHOST)), max_conns, None).unwrap()
    }

    /// Feed `speeds` (bits/s, one per decision window: 1 s in quick mode, 2 s in steady
    /// mode) to a ramp, reporting every second; returns the connection count after each
    /// window and whether ramping stopped.
    fn run(mode: RampMode, speeds: &[f64]) -> (Vec<usize>, bool) {
        let opts = Options { ramp_mode: mode, ramp_interval: Duration::from_secs(1), ..Options::default() };
        let l = link(4);
        let t0 = Instant::now();
        let mut r = Ramp::new(t0);
        let (mut t, mut bytes, mut caps) = (t0, 0u64, Vec::new());
        let secs = if mode == RampMode::Steady { 2 } else { 1 };
        for &s in speeds {
            for _ in 0..secs {
                t += Duration::from_secs(1);
                bytes += (s / 8.0) as u64;
                r.step(&l, bytes, s, t, &opts, true);
            }
            caps.push(l.cap.load(Relaxed));
        }
        (caps, l.ramp_done.load(Relaxed))
    }

    #[test]
    fn quick_ramp_stops_at_first_window_without_gain() {
        // 1 conn: 50, 2 conns: 100, then a noisy dip with 3 conns that would have recovered.
        let (caps, done) = run(RampMode::Quick, &[50e6, 100e6, 90e6, 150e6]);
        assert!(done);
        assert_eq!(caps, vec![2, 3, 3, 3]);
    }

    #[test]
    fn steady_ramp_survives_one_noisy_window() {
        let (caps, done) = run(RampMode::Steady, &[50e6, 100e6, 90e6, 150e6]);
        assert!(!done, "one window without gain must not end ramping: {caps:?}");
        assert_eq!(caps, vec![2, 3, 3, 4]);
    }

    #[test]
    fn steady_ramp_stops_after_two_windows_without_gain() {
        let (caps, done) = run(RampMode::Steady, &[50e6, 100e6, 100e6, 100e6]);
        assert!(done);
        assert_eq!(caps, vec![2, 3, 3, 3]);
    }

    #[test]
    fn hint_sets_starting_connections_and_speed() {
        install_crypto();
        let hint = LinkHint { name: "t".into(), bps: 80e6, connections: 3 };
        let l = LinkState::new(&Link::new("t", IpAddr::V4(Ipv4Addr::LOCALHOST)), 4, Some(&hint)).unwrap();
        assert_eq!(l.cap.load(Relaxed), 3);
        assert_eq!(l.rate(), 80e6);
        let capped = LinkHint { connections: 9, ..hint };
        let l = LinkState::new(&Link::new("t", IpAddr::V4(Ipv4Addr::LOCALHOST)), 4, Some(&capped)).unwrap();
        assert_eq!(l.cap.load(Relaxed), 4, "never more than connections_per_link");
        assert!(l.ramp_done.load(Relaxed));
    }

    /// Two networks near the end of a download of 256 KiB chunks, four connections
    /// each: a "phone" at 1 MB/s per connection over 4, and a "Wi-Fi" at 170 KB/s
    /// per steady connection over 2 (a chunk takes it ~1.5 s). `slots` as given.
    fn near_the_end(slots: Vec<Slot>) -> Shared {
        let cs = 256 * 1024u64;
        let n = slots.len();
        let phone = link(4);
        phone.cap.store(4, Relaxed);
        phone.rate_bits.store((4.0 * 8e6f64).to_bits(), Relaxed);
        phone.steady_bits.store(8e6f64.to_bits(), Relaxed);
        let wifi = link(4);
        wifi.cap.store(2, Relaxed);
        wifi.rate_bits.store((2.0 * 1.36e6f64).to_bits(), Relaxed);
        wifi.steady_bits.store(1.36e6f64.to_bits(), Relaxed);
        // A name of its own per call: tests run at once, and on Windows one creating the
        // file while another removes it fails.
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let path =
            std::env::temp_dir().join(format!("dm-steps-aside-{}-{n}-{}", std::process::id(), CALLS.fetch_add(1, Relaxed)));
        let file = File::create(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        Shared {
            urls: vec!["http://127.0.0.1/".into()],
            total: Some(n as u64 * cs),
            chunk_size: cs,
            validators: vec![Mutex::new(None)],
            ranged: true,
            file: Arc::new(file),
            links: vec![phone, wifi],
            done_flags: slots.iter().map(|s| AtomicBool::new(*s == Slot::Done)).collect(),
            chunk_progress: (0..n).map(|_| AtomicU64::new(0)).collect(),
            chunk_recv: (0..n).map(|_| AtomicU64::new(0)).collect(),
            remaining: AtomicUsize::new(slots.iter().filter(|s| **s != Slot::Done).count()),
            slots: Mutex::new(slots),
            done_bytes: AtomicU64::new(0),
            dirty: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            journal_closed: Mutex::new(false),
            fatal: Mutex::new(None),
            opts: Options { chunk_size: cs, connections_per_link: 4, ..Options::default() },
            conns: 4,
            single: false,
            finished: tokio::sync::Notify::new(),
            asked: Mutex::new(vec![None; 8]),
            started: Instant::now(),
            aside: (0..8).map(|_| AtomicBool::new(false)).collect(),
            no_copy_logged: Mutex::new(Default::default()),
        }
    }

    fn wifi_steps_aside(sh: &Shared) -> bool {
        let slots = sh.slots.lock().unwrap();
        let pending = slots.iter().filter(|s| **s == Slot::Pending).count();
        sh.steps_aside(1, sh.links[1].conn_rate(), &slots, pending)
    }

    /// Two chunks waiting and two on the phone's connections: the phone brings all four
    /// in ~0.25 s, a sixth of what one chunk takes Wi-Fi, so Wi-Fi leaves them. Wi-Fi's
    /// own requests (here 24 chunks it reserved) are no work of the phone's: counted as
    /// such, they made the phone look ~1.6 s from done and Wi-Fi took a last chunk.
    #[test]
    fn a_slow_network_counts_only_the_faster_ones_work() {
        let now = Instant::now();
        let mut slots = vec![Slot::Done; 30];
        slots[0] = Slot::Pending;
        slots[1] = Slot::Pending;
        slots[2] = Slot::Active { copies: 1, owner: 0, since: now };
        slots[3] = Slot::Reserved { wid: 1 };
        for (i, s) in slots.iter_mut().enumerate().skip(4).take(24) {
            *s = Slot::Reserved { wid: 4 + i % 2 };
        }
        let sh = near_the_end(slots);
        assert!(wifi_steps_aside(&sh));
        // With the phone's own requests as long, it would be no sooner: Wi-Fi takes one.
        let mut slots = vec![Slot::Done; 30];
        slots[0] = Slot::Pending;
        slots[1] = Slot::Pending;
        for (i, s) in slots.iter_mut().enumerate().skip(2).take(26) {
            *s = Slot::Reserved { wid: i % 4 };
        }
        assert!(!wifi_steps_aside(&near_the_end(slots)));
    }

    /// A server whose speed collapsed (failing, here) doesn't step aside for a server
    /// parked for being slow, however fast that one was when last measured.
    #[test]
    fn no_one_steps_aside_for_a_parked_server() {
        let mut slots = vec![Slot::Done; 8];
        slots[0..4].fill(Slot::Pending);
        let sh = near_the_end(slots);
        // Wi-Fi (link 1) at a crawl, the phone (link 0) far ahead.
        sh.links[1].steady_bits.store(0.1e6f64.to_bits(), Relaxed);
        sh.links[1].rate_bits.store(0.1e6f64.to_bits(), Relaxed);
        assert!(wifi_steps_aside(&sh));
        sh.links[0].parked.store(true, Relaxed);
        sh.links[0].cap.store(0, Relaxed);
        assert!(!wifi_steps_aside(&sh), "it stepped aside for a parked server");
    }

    /// A mirror just parked still brings its last request in, which can measure fast for
    /// a window: the server in use isn't parked in its favour (in CI it was, then both
    /// were taken back), nor moved to it.
    #[test]
    fn nothing_is_parked_or_moved_for_a_parked_server() {
        let sh = near_the_end(vec![Slot::Pending; 8]);
        let (primary, mirror) = (0, 1);
        sh.links[primary].cap.store(2, Relaxed);
        sh.links[mirror].cap.store(2, Relaxed);
        assert!(matches!(sh.rebalance(0, &[16e6, 1e6]), Some(Rebalanced::Parked { server: 1, to: 0 })));
        assert!(sh.links[mirror].parked.load(Relaxed));
        // The primary slows down 10×; the mirror's last request comes in fast.
        assert!(sh.rebalance(0, &[1.6e6, 16e6]).is_none());
        assert!(!sh.links[primary].parked.load(Relaxed));
        assert_eq!(sh.links[primary].cap.load(Relaxed), 3);
    }

    /// Two servers on one network, four connections between them. A first move goes the
    /// window it is judged; a move back to the server the last move took from needs
    /// `REVERSE_WINDOWS` windows in a row: a burst on the mirror's one connection (as
    /// on the loopback, 12 against 7.9 Mbit/s) doesn't undo the move by itself.
    #[test]
    fn a_move_back_needs_windows_in_a_row() {
        let mut sh = near_the_end(vec![Slot::Pending; 8]);
        sh.opts.extra_connections_per_mirror = 0;
        let (fast, mirror) = (0, 1);
        assert_eq!((sh.links[fast].net, sh.links[mirror].net), (0, 0));
        let caps = |sh: &Shared| (sh.links[fast].cap.load(Relaxed), sh.links[mirror].cap.load(Relaxed));
        let moved = |r: Option<Rebalanced>| match r {
            Some(Rebalanced::Moved { from, to }) => Some((from, to)),
            Some(Rebalanced::Parked { .. }) => panic!("parked"),
            None => None,
        };
        sh.links[fast].cap.store(2, Relaxed);
        sh.links[mirror].cap.store(2, Relaxed);
        // The first move: at once.
        assert_eq!(moved(sh.rebalance(0, &[16e6, 4e6])), Some((mirror, fast)));
        assert_eq!(caps(&sh), (3, 1));
        // A burst on the mirror's connection: not enough alone.
        assert_eq!(moved(sh.rebalance(0, &[7.9e6, 12e6])), None);
        assert_eq!(caps(&sh), (3, 1));
        // The next window says otherwise: the count starts again.
        assert_eq!(moved(sh.rebalance(0, &[16e6, 4e6])), None);
        assert_eq!(moved(sh.rebalance(0, &[7.9e6, 12e6])), None);
        assert_eq!(caps(&sh), (3, 1));
        // A window that measured nothing on the mirror doesn't break the row.
        assert_eq!(moved(sh.rebalance(0, &[7.9e6, 0.0])), None);
        // Two windows judging it: it goes back.
        assert_eq!(moved(sh.rebalance(0, &[7.9e6, 12e6])), Some((fast, mirror)));
        assert_eq!(caps(&sh), (2, 2));
        // And moving it back again is itself a move back, but at 2× or more it goes
        // at once.
        assert_eq!(moved(sh.rebalance(0, &[9e6, 6e6])), None);
        assert_eq!(moved(sh.rebalance(0, &[9e6, 6e6])), Some((mirror, fast)));
        assert_eq!(moved(sh.rebalance(0, &[3e6, 4.5e6])), None, "1.5×: a second window needed");
        assert_eq!(moved(sh.rebalance(0, &[1e6, 4e6])), Some((fast, mirror)), "4×: at once");
    }

    /// A parked server comes back when the fast one has been slow for `UNPARK_WINDOWS`
    /// windows and `UNPARK_AFTER`. Windows in which it moved nothing measured nothing
    /// (its network stepped aside near the end, or a hiccup): they neither count nor
    /// break the row. A window at its speed starts the count again.
    #[test]
    fn a_parked_server_comes_back_only_after_the_fast_one_is_slow_a_while() {
        let sh = near_the_end(vec![Slot::Pending; 8]);
        let (fast, parked) = (0, 1);
        let p = &sh.links[parked];
        p.parked.store(true, Relaxed);
        p.cap.store(0, Relaxed);
        p.parked_bits.store(1e6f64.to_bits(), Relaxed);
        sh.links[fast].cap.store(4, Relaxed);
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let back = |ms: u64, fast_rate: f64| sh.remeasure(0, &[fast_rate, 0.0], at(ms)).len();
        // Nothing at all, for 2 s: not judged.
        assert_eq!((0..25).map(|w| back(w * 80, 0.0)).sum::<usize>(), 0);
        // Slow twice, but within 160 ms; then its usual speed starts again.
        assert_eq!((back(2000, 1.5e6), back(2080, 1.5e6)), (0, 0));
        assert_eq!(back(2160, 20e6), 0);
        // Slow, a window of nothing, slow again 1.6 s after the first: back.
        assert_eq!(back(2240, 1.5e6), 0);
        assert_eq!(back(3000, 0.0), 0);
        assert_eq!(back(3840, 1.5e6), 1);
        assert!(!p.parked.load(Relaxed));
        assert_eq!(p.cap.load(Relaxed), 1);
    }

    /// A burst of data makes the slow network's speed of the moment (what its requests
    /// are sized by) look 3× higher: the step-aside rule goes by its steady speed, so it
    /// still leaves the last chunks to the phone. Without a steady speed yet, the speed
    /// of the moment is all there is.
    #[test]
    fn a_burst_of_data_doesnt_bring_a_slow_network_back() {
        let now = Instant::now();
        let mut slots = vec![Slot::Done; 8];
        slots[0] = Slot::Pending;
        slots[1] = Slot::Pending;
        slots[2] = Slot::Active { copies: 1, owner: 0, since: now };
        slots[3] = Slot::Active { copies: 1, owner: 0, since: now };
        slots[4..8].fill(Slot::Pending);
        let sh = near_the_end(slots);
        // Six chunks pending and two on the phone: ~0.5 s for it, ~1.5 s per chunk for
        // Wi-Fi at its steady speed, ~0.5 s at the burst's.
        sh.links[1].rate_bits.store((2.0 * 4.1e6f64).to_bits(), Relaxed);
        assert!(wifi_steps_aside(&sh), "a burst brought Wi-Fi back");
        sh.links[1].steady_bits.store(0, Relaxed);
        assert!(!wifi_steps_aside(&sh), "with no steady speed, the speed of the moment counts");
    }

    /// Wi-Fi may take one of the last chunks: the phone needs ~1.6 s for the rest, and a
    /// chunk takes Wi-Fi ~1.5 s at its steady speed. After a burst of data its request
    /// would be sized at two (the second brought ~3 s on): it asks for one. With twice
    /// the work left for the phone it may take two, and far from the end, its usual.
    #[test]
    fn a_slow_network_takes_no_more_of_the_last_chunks_than_it_can_bring() {
        let span = |pending: usize| {
            let mut slots = vec![Slot::Done; 210];
            slots[..pending].fill(Slot::Pending);
            let sh = near_the_end(slots);
            sh.links[1].rate_bits.store((2.0 * 4.1e6f64).to_bits(), Relaxed);
            let job = sh.take(1, 4, sh.links[1].conn_rate(), false).expect("not stepping aside");
            (job.last - job.first + 1, sh.span_chunks(1, sh.links[1].conn_rate(), pending))
        };
        assert_eq!(span(25), (1, 2), "a second chunk it would bring 1.4 s after the phone's last");
        assert_eq!(span(50).0, 2);
        assert_eq!(span(200).0, span(200).1, "not near the end: as many as its speed asks");
    }

    /// Near the end the phone's connections wait ~200 ms for each answer, and its speed
    /// of the moment dips to a fifth: what it can still bring is judged by its steady
    /// speed, so Wi-Fi doesn't take a last chunk it would bring 1.5 s later.
    #[test]
    fn a_dip_in_the_fast_network_doesnt_bring_a_slow_one_back() {
        let now = Instant::now();
        let mut slots = vec![Slot::Done; 8];
        slots[0..4].fill(Slot::Pending);
        slots[4] = Slot::Active { copies: 1, owner: 0, since: now };
        let sh = near_the_end(slots);
        assert!(wifi_steps_aside(&sh));
        sh.links[0].rate_bits.store((4.0 * 8e6f64 / 5.0).to_bits(), Relaxed);
        assert!(wifi_steps_aside(&sh), "a dip in the phone's speed brought Wi-Fi back");
    }

    /// The end CI showed: Wi-Fi (worker 4) is 0.6 s from done with chunk 6 and has
    /// chunk 7 reserved behind it, from a request made at the start; nothing else is
    /// left. The idle phone takes chunk 7 (~0.26 s) rather than wait ~2.1 s for it;
    /// a phone no faster than Wi-Fi leaves it.
    #[test]
    fn an_idle_network_takes_a_chunk_reserved_behind_a_slow_ones_last() {
        let take = |phone_bits: f64| {
            let mut slots = vec![Slot::Done; 8];
            slots[6] = Slot::Active { copies: 1, owner: 1, since: Instant::now() };
            slots[7] = Slot::Reserved { wid: 4 };
            let sh = near_the_end(slots);
            let left = (0.6 * sh.links[1].conn_rate() / 8.0) as u64;
            sh.chunk_recv[6].store(sh.chunk_size - left, Relaxed);
            sh.asked.lock().unwrap()[4] = Some((Instant::now(), 6, 7));
            sh.links[0].rate_bits.store((4.0 * phone_bits).to_bits(), Relaxed);
            sh.take(0, 0, sh.links[0].conn_rate(), true).map(|j| (j.first, j.last))
        };
        assert_eq!(take(8e6), Some((7, 7)), "the phone left Wi-Fi's reserved chunk to it");
        assert_eq!(take(1.36e6), None, "a phone no faster than Wi-Fi took its chunk");
    }
}
