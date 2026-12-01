//! Segmented, multi-link HTTP(S) download engine.
//!
//! Flow:
//! 1. **Probe race:** every link requests the first needed chunk at once; the first
//!    response wins and its body *is* that chunk, so the fastest link starts writing
//!    immediately (low time-to-first-byte) and no probe round trip is wasted.
//! 2. **Work stealing:** each link runs `connections_per_link` workers. A worker takes
//!    the next pending chunk when it finishes one, so faster links do more work.
//! 3. **Endgame:** when nothing is pending, an idle worker duplicates a chunk another
//!    link is still slowly fetching; whichever copy finishes first wins.
//! 4. **Safe stitching:** every later range request carries `If-Range`; a `200` reply
//!    means the file changed on the server, so the download restarts instead of mixing
//!    versions.
//! 5. **Resume:** finished chunks are recorded in a journal next to the part file.

use crate::fileio::write_all_at;
use crate::journal::{journal_path, part_path, Journal};
use crate::links::Link;
use bytes::{Bytes, BytesMut};
use futures_util::future::{select_ok, BoxFuture, FutureExt};
use reqwest::{header, Client, Response, StatusCode};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

const WRITE_BUF: usize = 256 * 1024;
/// Endgame only duplicates a chunk that has been in flight at least this long...
const ENDGAME_MIN_AGE: Duration = Duration::from_millis(500);
/// ...and whose current copy is estimated to need at least this much longer.
const ENDGAME_MIN_ETA: Duration = Duration::from_secs(1);
/// Another connection is only added if the last one raised the link's speed this much.
const RAMP_MIN_GAIN: f64 = 1.10;
/// Consecutive "slow down" replies (429/503) before a link is given up on (≈ 3 min of
/// exponential back-off).
const MAX_THROTTLES: u32 = 10;
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// After the server pushes back, wait this long before trying another connection again.
const RAMP_HOLD: Duration = Duration::from_secs(10);
const USER_AGENT: &str = concat!("dm/", env!("CARGO_PKG_VERSION"));

pub type ProgressFn = Arc<dyn Fn(&Progress) + Send + Sync>;

#[derive(Clone)]
pub struct Options {
    /// Size of each byte range requested from the server.
    pub chunk_size: u64,
    /// Parallel connections opened on each link.
    pub connections_per_link: usize,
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
}

impl Default for Options {
    fn default() -> Self {
        Self {
            chunk_size: 4 * 1024 * 1024,
            connections_per_link: 4,
            max_retries: 5,
            retry_delay: Duration::from_millis(500),
            expected_sha256: None,
            overwrite: false,
            progress: None,
            progress_interval: Duration::from_millis(500),
            ramp_interval: Duration::from_secs(1),
        }
    }
}

#[derive(Debug, Clone)]
pub struct LinkProgress {
    pub name: String,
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
}

#[derive(Debug, Clone)]
pub struct Progress {
    pub total: Option<u64>,
    pub done_bytes: u64,
    pub ranged: bool,
    pub links: Vec<LinkProgress>,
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
    #[error("{} already exists", .0.display())]
    Exists(PathBuf),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Download `url` to `out` over all given links.
///
/// Re-running with the same `url` and `out` after an interruption resumes from the
/// journal. If the file changes on the server mid-download, it restarts once.
pub async fn download(url: &str, out: &Path, links: &[Link], opts: Options) -> Result<Summary, Error> {
    if links.is_empty() {
        return Err(Error::NoLinks);
    }
    // Fail before downloading anything; `finish` checks again before the rename.
    if !opts.overwrite && out.exists() {
        return Err(Error::Exists(out.to_path_buf()));
    }
    install_crypto();
    match download_once(url, out, links, &opts).await {
        Err(Error::RemoteChanged) => {
            let _ = std::fs::remove_file(journal_path(out));
            let _ = std::fs::remove_file(part_path(out));
            download_once(url, out, links, &opts).await
        }
        r => r,
    }
}

fn install_crypto() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

// ---------------------------------------------------------------------------
// Per-link HTTP client
// ---------------------------------------------------------------------------

/// Resolves only addresses of the link's own IP family. Without this, an IPv4-bound
/// client could connect to an IPv6 address unbound, i.e. over the default route.
/// Also the hook for per-link DNS servers later.
struct FamilyResolver {
    v4: bool,
}

impl reqwest::dns::Resolve for FamilyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let v4 = self.v4;
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|a| a.is_ipv4() == v4)
                .collect();
            if addrs.is_empty() {
                let fam = if v4 { "IPv4" } else { "IPv6" };
                return Err(format!("{host} has no {fam} address").into());
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

fn build_client(link: &Link, conns: usize) -> Result<Client, Error> {
    Client::builder()
        .local_address(link.local_ip)
        .dns_resolver(Arc::new(FamilyResolver { v4: link.local_ip.is_ipv4() }))
        // Separate TCP connections (not HTTP/2 streams on one connection), because
        // servers and middleboxes commonly limit throughput per connection.
        .http1_only()
        .no_proxy()
        .tcp_nodelay(true)
        .pool_max_idle_per_host(conns)
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .user_agent(USER_AGENT)
        .build()
        .map_err(|e| Error::Client(err_chain(&e)))
}

fn err_chain(e: &dyn std::error::Error) -> String {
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

struct LinkState {
    link: Link,
    client: Client,
    bytes: AtomicU64,
    failures: AtomicU32,
    disabled: Mutex<Option<String>>,
    /// Workers allowed to run on this link right now (1..=max_conns).
    cap: AtomicUsize,
    max_conns: usize,
    /// Stop adding connections for good (the last one added no speed).
    ramp_done: AtomicBool,
    /// Don't add connections before this (set when the server pushed back).
    ramp_hold: Mutex<Option<Instant>>,
    /// Consecutive 429/503 replies; reset by any finished chunk.
    throttles: AtomicU32,
    was_throttled: AtomicBool,
    /// Smoothed link speed in bits/s (f64 bits), updated by the reporter.
    rate_bits: AtomicU64,
}

impl LinkState {
    fn new(link: &Link, max_conns: usize) -> Result<Self, Error> {
        Ok(Self {
            link: link.clone(),
            client: build_client(link, max_conns)?,
            bytes: AtomicU64::new(0),
            failures: AtomicU32::new(0),
            disabled: Mutex::new(None),
            cap: AtomicUsize::new(1),
            max_conns,
            ramp_done: AtomicBool::new(max_conns <= 1),
            ramp_hold: Mutex::new(None),
            throttles: AtomicU32::new(0),
            was_throttled: AtomicBool::new(false),
            rate_bits: AtomicU64::new(0f64.to_bits()),
        })
    }

    /// Measured speed per connection (bits/s); 0 until something was measured.
    fn conn_rate(&self) -> f64 {
        f64::from_bits(self.rate_bits.load(Relaxed)) / self.cap.load(Relaxed).max(1) as f64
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
    /// Covered by worker `wid`'s in-flight range request, not reached yet. Another
    /// worker may steal it; `wid` then stops its request when it gets there.
    Reserved { wid: usize },
    Done,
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
    Io(std::io::Error),
}

struct Shared {
    url: String,
    total: Option<u64>,
    chunk_size: u64,
    validator: Option<String>,
    ranged: bool,
    file: Arc<File>,
    links: Vec<LinkState>,
    slots: Mutex<Vec<Slot>>,
    done_flags: Vec<AtomicBool>,
    /// Bytes received so far for the furthest-along copy of each chunk.
    chunk_progress: Vec<AtomicU64>,
    remaining: AtomicUsize,
    done_bytes: AtomicU64,
    dirty: AtomicBool,
    stop: AtomicBool,
    fatal: Mutex<Option<Error>>,
    opts: Options,
    /// Workers per link; worker `wid` belongs to link `wid / conns`.
    conns: usize,
}

/// Runs of consecutive chunks reserved by one worker other than `me`: (first, last, wid).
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

    /// Next span of chunks `(first, last)` for worker `wid` on link `li`, fetched with a
    /// single range request so there is no idle round trip between chunks:
    /// 1. a run of pending chunks, a fair share of what is left;
    /// 2. otherwise a speed-proportional share of the run that will finish last;
    /// 3. otherwise (endgame) a duplicate of a chunk another link is fetching too slowly.
    fn take(&self, li: usize, wid: usize) -> Option<(usize, usize)> {
        let mut slots = self.slots.lock().unwrap();
        let now = Instant::now();
        let claim = |slots: &mut Vec<Slot>, first: usize, last: usize| {
            slots[first] = Slot::Active { copies: 1, owner: li, since: now };
            for s in &mut slots[first + 1..=last] {
                *s = Slot::Reserved { wid };
            }
            Some((first, last))
        };

        let pending = slots.iter().filter(|s| **s == Slot::Pending).count();
        if pending > 0 {
            let workers: usize = self.links.iter().map(|l| l.cap.load(Relaxed)).sum::<usize>().max(1);
            let share = pending.div_ceil(workers).max(1);
            let first = slots.iter().position(|s| *s == Slot::Pending)?;
            let mut last = first;
            while last + 1 < slots.len() && last + 1 - first < share && slots[last + 1] == Slot::Pending {
                last += 1;
            }
            return claim(&mut slots, first, last);
        }
        // Take over the end of the run that will finish last, sized so both sides finish
        // together: a share t/(t+v) of it, where t and v are the per-connection speeds of
        // this link and the run's owner. A slow network therefore takes only a little from
        // a fast one (taking half used to leave the fast one idle while the slow one
        // crawled). With no speed measured yet for this link, take a single chunk.
        let me = self.links[li].conn_rate();
        let mut best: Option<(usize, usize, f64, f64)> = None; // (first, last, owner rate, eta)
        for (s, e, owner) in foreign_runs(&slots, wid) {
            let v = self.links[owner / self.conns].conn_rate();
            let bytes = (e - s + 1) as f64 * self.chunk_size as f64;
            let eta = if v > 0.0 { bytes * 8.0 / v } else { f64::INFINITY };
            if best.is_none_or(|b| eta > b.3) {
                best = Some((s, e, v, eta));
            }
        }
        if let Some((s, e, v, _)) = best {
            let len = e - s + 1;
            let n = match (me > 0.0, v > 0.0) {
                (true, true) => (len as f64 * me / (me + v)).floor() as usize,
                (true, false) => len.div_ceil(2),
                (false, _) => 1,
            };
            if n >= 1 {
                return claim(&mut slots, e + 1 - n.min(len), e);
            }
        }
        if self.links.len() < 2 {
            return None;
        }
        // Duplicate the chunk whose current copy is expected to finish last, but only
        // if that is far enough away to be worth the duplicate bytes.
        let mut best: Option<(usize, f64)> = None;
        for (i, slot) in slots.iter().enumerate() {
            if let Slot::Active { copies: 1, owner, since } = *slot
                && owner != li
            {
                let age = now.duration_since(since).as_secs_f64();
                if age < ENDGAME_MIN_AGE.as_secs_f64() {
                    continue;
                }
                let got = self.chunk_progress[i].load(Relaxed) as f64;
                let left = self.chunk_len(i) as f64 - got;
                let eta = if got == 0.0 { f64::INFINITY } else { left / (got / age) };
                if eta >= ENDGAME_MIN_ETA.as_secs_f64() && best.is_none_or(|(_, b)| eta > b) {
                    best = Some((i, eta));
                }
            }
        }
        let (i, _) = best?;
        if let Slot::Active { owner, since, .. } = slots[i] {
            slots[i] = Slot::Active { copies: 2, owner, since };
        }
        Some((i, i))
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

    /// Return chunks `wid` reserved but never reached to the pending pool.
    fn unreserve(&self, wid: usize) {
        for s in self.slots.lock().unwrap().iter_mut() {
            if *s == (Slot::Reserved { wid }) {
                *s = Slot::Pending;
            }
        }
    }

    fn release(&self, idx: usize, success: bool) {
        let mut slots = self.slots.lock().unwrap();
        match slots[idx] {
            Slot::Active { .. } if success => {
                slots[idx] = Slot::Done;
                self.done_flags[idx].store(true, Release);
                self.remaining.fetch_sub(1, AcqRel);
                self.done_bytes.fetch_add(self.chunk_len(idx), Relaxed);
                self.dirty.store(true, Relaxed);
            }
            Slot::Active { copies, owner, since } if copies > 1 => {
                slots[idx] = Slot::Active { copies: copies - 1, owner, since };
            }
            Slot::Active { .. } => {
                slots[idx] = Slot::Pending;
                self.chunk_progress[idx].store(0, Relaxed);
            }
            Slot::Pending | Slot::Reserved { .. } | Slot::Done => {}
        }
    }

    fn set_fatal(&self, e: Error) {
        let mut f = self.fatal.lock().unwrap();
        if f.is_none() {
            *f = Some(e);
        }
        self.stop.store(true, Release);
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

    async fn fetch(&self, li: usize, wid: usize, span: (usize, usize), cur: &mut usize) -> Result<(), ChunkErr> {
        let (start, end) = (self.chunk_range(span.0).0, self.chunk_range(span.1).1);
        let mut req = self.links[li]
            .client
            .get(&self.url)
            .header(header::RANGE, format!("bytes={start}-{end}"))
            .header(header::ACCEPT_ENCODING, "identity");
        if let Some(v) = &self.validator {
            req = req.header(header::IF_RANGE, v);
        }
        let resp = req.send().await.map_err(|e| ChunkErr::Transient(err_chain(&e)))?;
        self.consume(li, wid, span, resp, cur).await
    }

    /// Stream a range response covering chunks `span.0..=span.1` into the file, marking
    /// each chunk done as its last byte lands. Returns early (Ok) when the next chunk was
    /// stolen or the current one was finished by an endgame duplicate. `cur` is left on
    /// the chunk being worked on, for the caller to release if it is unfinished.
    async fn consume(
        &self,
        li: usize,
        wid: usize,
        span: (usize, usize),
        mut resp: Response,
        cur: &mut usize,
    ) -> Result<(), ChunkErr> {
        let (start, end) = (self.chunk_range(span.0).0, self.chunk_range(span.1).1);
        *cur = span.0;
        match resp.status() {
            StatusCode::PARTIAL_CONTENT => {}
            StatusCode::OK | StatusCode::RANGE_NOT_SATISFIABLE => return Err(ChunkErr::Changed),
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
            Some((_, _, Some(t))) if t != self.total() => return Err(ChunkErr::Changed),
            other => return Err(ChunkErr::Transient(format!("bad Content-Range {other:?}"))),
        }

        let link = &self.links[li];
        let (mut cstart, mut cend) = self.chunk_range(*cur);
        let mut offset = start;
        let mut buf = BytesMut::with_capacity(WRITE_BUF);
        loop {
            if self.done_flags[*cur].load(Acquire) || self.stop.load(Acquire) {
                return Ok(());
            }
            let piece = match resp.chunk().await {
                Ok(Some(p)) => p,
                Ok(None) => break,
                Err(e) => return Err(ChunkErr::Transient(err_chain(&e))),
            };
            link.bytes.fetch_add(piece.len() as u64, Relaxed);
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
                    self.chunk_progress[*cur].fetch_max(offset - cstart, Relaxed);
                }
                if chunk_full {
                    self.release(*cur, true);
                    link.failures.store(0, Relaxed);
                    link.throttles.store(0, Relaxed);
                    if *cur == span.1 || !self.advance(li, wid, *cur + 1) {
                        // Span finished, or the rest was stolen: dropping `resp`
                        // closes this connection.
                        return Ok(());
                    }
                    *cur += 1;
                    (cstart, cend) = self.chunk_range(*cur);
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
        Journal::new(&self.url, self.total(), self.chunk_size, self.validator.clone(), done)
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
                    bytes: l.bytes.load(Relaxed),
                    bps: bps.get(i).copied().unwrap_or(0.0),
                    connections: l.cap.load(Relaxed),
                    throttled: l.was_throttled.load(Relaxed),
                    disabled: l.disabled.lock().unwrap().clone(),
                })
                .collect(),
        }
    }
}

type Span = (usize, usize);

/// Worker `k` (0-based within its link) only runs while `k < cap` for that link.
async fn worker(sh: Arc<Shared>, li: usize, k: usize, wid: usize, mut first: Option<(Span, Response)>) {
    loop {
        if sh.stop.load(Acquire) || sh.is_disabled(li) {
            return;
        }
        if first.is_none() && k >= sh.links[li].cap.load(Acquire) {
            if sh.remaining.load(Acquire) == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        }
        let (span, pre) = match first.take() {
            Some((s, r)) => (s, Some(r)),
            None => match sh.take(li, wid) {
                Some(s) => (s, None),
                None => {
                    if sh.remaining.load(Acquire) == 0 {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    continue;
                }
            },
        };
        let mut cur = span.0;
        let res = match pre {
            Some(r) => sh.consume(li, wid, span, r, &mut cur).await,
            None => sh.fetch(li, wid, span, &mut cur).await,
        };
        // Hand back whatever this request didn't finish (no-ops for finished chunks).
        sh.release(cur, false);
        sh.unreserve(wid);
        if let Err(e) = res {
            sh.handle_err(li, e).await;
        }
    }
}

/// Periodically reports progress (with smoothed per-link speed) and saves the journal.
fn spawn_reporter(sh: Arc<Shared>, journal: Option<PathBuf>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let n = sh.links.len();
        let mut last = vec![0u64; n];
        let mut bps = vec![0f64; n];
        let mut last_ramp = vec![Instant::now(); n];
        let mut bps_at_ramp = vec![0f64; n];
        let mut t = Instant::now();
        let mut tick = tokio::time::interval(sh.opts.progress_interval);
        tick.tick().await;
        loop {
            tick.tick().await;
            let dt = t.elapsed().as_secs_f64().max(1e-3);
            t = Instant::now();
            for (i, l) in sh.links.iter().enumerate() {
                let b = l.bytes.load(Relaxed);
                let inst = (b - last[i]) as f64 * 8.0 / dt;
                bps[i] = if bps[i] == 0.0 { inst } else { 0.6 * bps[i] + 0.4 * inst };
                l.rate_bits.store(bps[i].to_bits(), Relaxed);
                last[i] = b;

                // Adaptive connections: add one while it still pays off.
                let cap = l.cap.load(Acquire);
                if l.ramp_done.load(Relaxed) || cap >= l.max_conns || bps[i] <= 0.0 {
                    continue;
                }
                if l.ramp_held(t) {
                    // Retry once the hold ends, judged afresh (old baseline is stale).
                    bps_at_ramp[i] = 0.0;
                    continue;
                }
                if t.duration_since(last_ramp[i]) < sh.opts.ramp_interval {
                    continue;
                }
                if cap == 1 || bps[i] > bps_at_ramp[i] * RAMP_MIN_GAIN {
                    l.cap.store(cap + 1, Release);
                    bps_at_ramp[i] = bps[i];
                    last_ramp[i] = t;
                } else {
                    l.ramp_done.store(true, Relaxed);
                }
            }
            if let Some(cb) = &sh.opts.progress {
                cb(&sh.snapshot(&bps));
            }
            if let Some(p) = &journal
                && sh.dirty.swap(false, Relaxed)
            {
                let _ = sh.journal().save(p);
            }
        }
    })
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

enum ProbeErr {
    Status(u16),
    Net(String),
}

/// Send the same request on every link; the first successful response wins and the
/// rest are cancelled.
async fn probe_race(
    links: &[LinkState],
    url: &str,
    start: u64,
    end: Option<u64>,
    if_range: Option<&str>,
) -> Result<(usize, Response), Error> {
    let range = match end {
        Some(e) => format!("bytes={start}-{e}"),
        None => format!("bytes={start}-"),
    };
    let futs: Vec<BoxFuture<'static, Result<(usize, Response), ProbeErr>>> = links
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let mut req = l
                .client
                .get(url)
                // Open-ended on a fresh download: the winner streams to the end of the
                // file in one request; other workers split work off it by stealing.
                .header(header::RANGE, range.clone())
                .header(header::ACCEPT_ENCODING, "identity");
            if let Some(v) = if_range {
                req = req.header(header::IF_RANGE, v);
            }
            let name = l.link.name.clone();
            async move {
                let r = req.send().await.map_err(|e| ProbeErr::Net(format!("{name}: {}", err_chain(&e))))?;
                // 416 is an answer too: an empty file, or one that shrank since the
                // journal was written. The caller falls back to a plain GET.
                if r.status().is_success() || r.status() == StatusCode::RANGE_NOT_SATISFIABLE {
                    Ok((i, r))
                } else {
                    Err(ProbeErr::Status(r.status().as_u16()))
                }
            }
            .boxed()
        })
        .collect();
    match select_ok(futs).await {
        Ok((win, _rest)) => Ok(win),
        Err(ProbeErr::Status(s)) => Err(Error::Status(s)),
        Err(ProbeErr::Net(m)) => Err(Error::Unreachable(m)),
    }
}

async fn download_once(url: &str, out: &Path, links: &[Link], opts: &Options) -> Result<Summary, Error> {
    let started = Instant::now();
    let part = part_path(out);
    let jpath = journal_path(out);
    let conns = opts.connections_per_link.max(1);

    let states = links.iter().map(|l| LinkState::new(l, conns)).collect::<Result<Vec<_>, Error>>()?;

    // A previous run's journal is only trusted if it has a validator to check against.
    let prev = Journal::load(&jpath).filter(|j| j.url == url && j.validator.is_some() && part.exists());
    let cs = prev.as_ref().map_or(opts.chunk_size, |j| j.chunk_size).max(1);
    let first_idx = prev
        .as_ref()
        .and_then(|j| {
            let n = j.total.div_ceil(cs) as u32;
            (0..n).find(|i| !j.done.contains(i))
        })
        .unwrap_or(0) as usize;
    let probe_start = first_idx as u64 * cs;
    // When resuming, ask only for the first run of missing chunks, so the probe doesn't
    // stream parts already on disk; a fresh download asks for the rest of the file.
    let probe_last_idx = prev.as_ref().map(|j| {
        let n = j.total.div_ceil(cs) as u32;
        let mut last = first_idx as u32;
        while last + 1 < n && !j.done.contains(&(last + 1)) {
            last += 1;
        }
        last as usize
    });
    let probe_end = prev.as_ref().zip(probe_last_idx).map(|(j, last)| ((last as u64 + 1) * cs).min(j.total) - 1);

    // If every link is told to slow down (429/503) on the very first request, wait and
    // try again a few times rather than failing outright.
    let mut attempt = 0u32;
    let (winner, resp) = loop {
        let r = probe_race(&states, url, probe_start, probe_end, prev.as_ref().and_then(|j| j.validator.as_deref())).await;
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

    if resp.status() == StatusCode::RANGE_NOT_SATISFIABLE {
        // Nothing at that offset (empty file, or it shrank): fetch it whole, no range.
        drop(resp);
        let _ = std::fs::remove_file(&jpath);
        let resp = states[winner]
            .client
            .get(url)
            .header(header::ACCEPT_ENCODING, "identity")
            .send()
            .await
            .map_err(|e| Error::Unreachable(format!("{}: {}", states[winner].link.name, err_chain(&e))))?;
        if !resp.status().is_success() {
            return Err(Error::Status(resp.status().as_u16()));
        }
        return single_stream(url, out, states, winner, resp, opts, started, ttfb).await;
    }
    if resp.status() != StatusCode::PARTIAL_CONTENT {
        // No range support (or the file changed since the journal): one stream, one link.
        let _ = std::fs::remove_file(&jpath);
        return single_stream(url, out, states, winner, resp, opts, started, ttfb).await;
    }

    let Some((a, _b, Some(total))) = parse_content_range(&resp) else {
        return Err(Error::Protocol("206 without a usable Content-Range".into()));
    };
    if a != probe_start {
        return Err(Error::Protocol(format!("asked for byte {probe_start}, got {a}")));
    }
    let validator = validator_of(&resp);
    let resume = prev.filter(|j| j.total == total && j.validator == validator);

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
    // The probe response covers first_idx..end of file. The winner's first worker owns
    // the run of pending chunks after it (stealable); a crash after every chunk was
    // written leaves nothing to do, so the probe is just dropped.
    let winner_wid = winner * conns;
    let first_idx = first_idx.min(n_chunks.saturating_sub(1));
    let span_last = probe_last_idx.unwrap_or(n_chunks - 1).clamp(first_idx, n_chunks - 1);
    let first = if slots[first_idx] == Slot::Done {
        None
    } else {
        slots[first_idx] = Slot::Active { copies: 1, owner: winner, since: Instant::now() };
        for s in slots[first_idx + 1..=span_last].iter_mut().take_while(|s| **s == Slot::Pending) {
            *s = Slot::Reserved { wid: winner_wid };
        }
        Some(((first_idx, span_last), resp))
    };
    let remaining = slots.iter().filter(|s| **s != Slot::Done).count();

    let sh = Arc::new(Shared {
        url: url.to_string(),
        total: Some(total),
        chunk_size: cs,
        validator,
        ranged: true,
        file: Arc::new(file),
        done_flags: slots.iter().map(|s| AtomicBool::new(*s == Slot::Done)).collect(),
        chunk_progress: (0..n_chunks).map(|_| AtomicU64::new(0)).collect(),
        slots: Mutex::new(slots),
        links: states,
        remaining: AtomicUsize::new(remaining),
        done_bytes: AtomicU64::new(resumed_bytes),
        dirty: AtomicBool::new(true),
        stop: AtomicBool::new(false),
        fatal: Mutex::new(None),
        opts: opts.clone(),
        conns,
    });
    if sh.validator.is_some() {
        let _ = sh.journal().save(&jpath);
    }

    let reporter = spawn_reporter(sh.clone(), sh.validator.is_some().then(|| jpath.clone()));
    let mut workers = JoinSet::new();
    let mut first = first;
    for li in 0..sh.links.len() {
        for k in 0..conns {
            let wid = li * conns + k;
            let pre = if wid == winner_wid { first.take() } else { None };
            workers.spawn(worker(sh.clone(), li, k, wid, pre));
        }
    }
    while workers.join_next().await.is_some() {}
    reporter.abort();
    let _ = reporter.await;

    if sh.validator.is_some() {
        let _ = sh.journal().save(&jpath);
    }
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
    })
}

#[allow(clippy::too_many_arguments)]
async fn single_stream(
    url: &str,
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
        url: url.to_string(),
        total,
        chunk_size: 0,
        validator: None,
        ranged: false,
        file: Arc::new(file),
        links: states,
        slots: Mutex::new(Vec::new()),
        done_flags: Vec::new(),
        chunk_progress: Vec::new(),
        remaining: AtomicUsize::new(0),
        done_bytes: AtomicU64::new(0),
        dirty: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        fatal: Mutex::new(None),
        opts: opts.clone(),
        conns: 1,
    });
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
                sh.links[winner].bytes.fetch_add(p.len() as u64, Relaxed);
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
    reporter.abort();
    let _ = reporter.await;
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
    Ok(Summary { path: out.to_path_buf(), bytes, resumed_bytes: 0, elapsed, ttfb, ranged: false, links: link_summary })
}

fn final_links(sh: &Shared, elapsed: Duration) -> Vec<LinkProgress> {
    let secs = elapsed.as_secs_f64().max(1e-3);
    sh.links
        .iter()
        .map(|l| {
            let bytes = l.bytes.load(Relaxed);
            LinkProgress {
                name: l.link.name.clone(),
                bytes,
                bps: bytes as f64 * 8.0 / secs,
                connections: l.cap.load(Relaxed),
                throttled: l.was_throttled.load(Relaxed),
                disabled: l.disabled.lock().unwrap().clone(),
            }
        })
        .collect()
}

/// Verify the checksum (if requested) and move the part file into place.
async fn finish(part: &Path, out: &Path, opts: &Options) -> Result<(), Error> {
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
