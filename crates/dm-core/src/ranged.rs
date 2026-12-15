//! Files fetched in ranges over every network at once, for protocols other than HTTP
//! (FTP; SFTP next). A [`Source`] opens connections over a link and sends the file from
//! an offset; this module shares the file out and keeps the same promises as the web
//! engine: data caps charged as bytes arrive, speed limits, retries with back-off, a
//! network dropped after too many failures, progress, a resume journal, the checksum,
//! and never replacing a file that exists.
//!
//! The file is tracked in chunks (`Options::chunk_size`). A connection reads on from
//! where it starts, chunk after chunk, for as long as the next chunk is free; an idle
//! connection starts in the middle of the largest free stretch, so the one already
//! reading into it keeps the first half. Each start is a new request, so connections
//! rarely restart. Not here (unlike the web engine): adding connections only while
//! they pay off (every network opens `connections_per_link`, fewer if the server
//! turns some away), mirrors, and a last chunk raced on two networks.

use crate::engine::{finish, Budget, Error, LinkProgress, Options, Progress, Summary, DATA_CAP_REACHED};
use crate::journal::{journal_path, part_path, Journal};
use crate::links::Link;
use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Why a request failed.
#[derive(Debug)]
pub(crate) enum Fail {
    /// The network's data cap ran out.
    Capped,
    /// The server has as many connections from us as it takes: one fewer on this
    /// network from now on.
    Busy(String),
    /// Worth trying again (on a new connection).
    Again(String),
    /// Trying again won't help.
    Fatal(Error),
}

/// What a connection learned about the file.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Meta {
    pub size: Option<u64>,
    /// The file's version (its size and modification time, say): a resume needs one.
    pub validator: Option<String>,
    /// It can be sent from an offset.
    pub ranges: bool,
}

pub(crate) trait Source: Send + Sync + 'static {
    type Conn: Send + 'static;
    /// The file's address, without a password: names the resume journal.
    fn name(&self) -> &str;
    /// A new connection over `link`, ready to send the file.
    fn connect(&self, link: &Link) -> impl Future<Output = Result<(Self::Conn, Meta), Fail>> + Send;
    /// Start sending from `offset`.
    fn start(&self, c: &mut Self::Conn, offset: u64) -> impl Future<Output = Result<(), Fail>> + Send;
    /// Since the last start, nothing at or past `end` is wanted yet: a source that asks
    /// ahead (SFTP's reads in flight) asks no further, as another connection may be
    /// sent that part. A later call moves it on. Without one, the file's end.
    fn limit(&self, _c: &mut Self::Conn, _end: u64) {}
    /// The next bytes sent; 0 at the end of the file.
    fn read(&self, c: &mut Self::Conn, buf: &mut [u8]) -> impl Future<Output = Result<usize, Fail>> + Send;
    /// Stop sending, ready for another start. `at_end`: everything up to the end of the
    /// file was read. An error leaves the connection unusable.
    fn stop(&self, c: &mut Self::Conn, at_end: bool) -> impl Future<Output = Result<(), Fail>> + Send;
}

struct Net {
    link: Link,
    budget: Option<Arc<Budget>>,
    bytes: AtomicU64,
    fails: AtomicU32,
    started: AtomicBool,
    /// Connections this network may have (fewer once the server turns some away).
    cap: AtomicUsize,
    disabled: Mutex<Option<String>>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Slot {
    Free,
    Taken,
    Done,
}

struct Dl {
    /// [`Source::name`].
    name: String,
    nets: Vec<Net>,
    opts: Options,
    meta: Meta,
    size: u64,
    chunk: u64,
    slots: Mutex<Vec<Slot>>,
    /// Chunks not yet written.
    left: AtomicUsize,
    done_bytes: AtomicU64,
    fatal: Mutex<Option<Error>>,
    file: Arc<std::fs::File>,
}

impl Dl {
    fn range(&self, i: usize) -> (u64, u64) {
        let off = i as u64 * self.chunk;
        (off, self.chunk.min(self.size - off))
    }

    /// A chunk to start at: the start of the largest free stretch, or its middle if a
    /// connection is reading into it.
    fn take(&self) -> Option<usize> {
        let mut s = self.slots.lock().unwrap();
        let (mut best, mut i) = (None::<(usize, usize)>, 0);
        while i < s.len() {
            if s[i] != Slot::Free {
                i += 1;
                continue;
            }
            let a = i;
            while i < s.len() && s[i] == Slot::Free {
                i += 1;
            }
            if best.is_none_or(|(_, len)| i - a > len) {
                best = Some((a, i - a));
            }
        }
        let (a, len) = best?;
        let start = if a > 0 && s[a - 1] == Slot::Taken && len >= 2 { a + len / 2 } else { a };
        s[start] = Slot::Taken;
        Some(start)
    }

    /// Take chunk `i` if it's free (to read on into it).
    fn claim(&self, i: usize) -> bool {
        let mut s = self.slots.lock().unwrap();
        let free = s.get(i) == Some(&Slot::Free);
        if free {
            s[i] = Slot::Taken;
        }
        free
    }

    fn release(&self, i: usize) {
        let mut s = self.slots.lock().unwrap();
        if s[i] == Slot::Taken {
            s[i] = Slot::Free;
        }
    }

    fn finished(&self, i: usize) {
        self.slots.lock().unwrap()[i] = Slot::Done;
        self.left.fetch_sub(1, AcqRel);
    }

    fn disable(&self, ni: usize, why: String) {
        self.nets[ni].disabled.lock().unwrap().get_or_insert(why);
    }

    fn usable(&self) -> Vec<usize> {
        (0..self.nets.len()).filter(|&i| self.nets[i].disabled.lock().unwrap().is_none()).collect()
    }

    fn disabled_reasons(&self) -> String {
        reasons(&self.nets)
    }

    fn journal(&self) -> Journal {
        let s = self.slots.lock().unwrap();
        let done = (0..s.len()).filter(|&i| s[i] == Slot::Done).map(|i| i as u32).collect();
        let validators: BTreeMap<String, String> =
            self.meta.validator.iter().map(|v| (self.name.clone(), v.clone())).collect();
        Journal::new(&self.name, self.size, self.chunk, validators, done)
    }

    fn links(&self, bps: &[f64]) -> Vec<LinkProgress> {
        links(&self.nets, bps)
    }
}

fn reasons(nets: &[Net]) -> String {
    nets.iter()
        .filter_map(|n| n.disabled.lock().unwrap().as_ref().map(|r| format!("{}: {r}", n.link.name)))
        .collect::<Vec<_>>()
        .join("; ")
}

fn links(nets: &[Net], bps: &[f64]) -> Vec<LinkProgress> {
    nets.iter()
        .enumerate()
        .map(|(i, n)| LinkProgress {
            name: n.link.name.clone(),
            server: None,
            bytes: n.bytes.load(Relaxed),
            bps: bps.get(i).copied().unwrap_or(0.0),
            connections: if n.disabled.lock().unwrap().is_some() { 0 } else { n.cap.load(Relaxed) },
            throttled: false,
            disabled: n.disabled.lock().unwrap().clone(),
            parked: false,
            source: 0,
            started: n.started.load(Relaxed),
        })
        .collect()
}

/// Download `src` to `out` over `links`.
pub(crate) async fn download<S: Source>(src: Arc<S>, out: &Path, links: &[Link], opts: Options) -> Result<Summary, Error> {
    if links.is_empty() {
        return Err(Error::NoLinks);
    }
    if !opts.overwrite && out.exists() {
        return Err(Error::Exists(out.to_path_buf()));
    }
    if !opts.mirrors.is_empty() {
        return Err(Error::Unsupported("mirrors are for web (http/https) addresses only".into()));
    }
    crate::engine::install_crypto();
    match once(src.clone(), out, links, opts.clone()).await {
        Err(Error::RemoteChanged) => {
            let _ = std::fs::remove_file(journal_path(out));
            let _ = std::fs::remove_file(part_path(out));
            once(src, out, links, opts).await
        }
        r => r,
    }
}

fn nets_for(links: &[Link], opts: &Options) -> Vec<Net> {
    links
        .iter()
        .map(|l| {
            let budget = opts.budgets.iter().find(|(n, _)| *n == l.name).map(|(_, b)| b.clone());
            let disabled = budget.as_ref().filter(|b| b.exhausted()).map(|_| DATA_CAP_REACHED.to_string());
            Net {
                link: l.clone(),
                budget,
                bytes: AtomicU64::new(0),
                fails: AtomicU32::new(0),
                started: AtomicBool::new(false),
                cap: AtomicUsize::new(opts.connections_per_link.max(1)),
                disabled: Mutex::new(disabled),
            }
        })
        .collect()
}

async fn once<S: Source>(src: Arc<S>, out: &Path, links: &[Link], opts: Options) -> Result<Summary, Error> {
    let started = Instant::now();
    let nets = nets_for(links, &opts);
    // The first network that answers says what the file is.
    let mut first = None;
    let mut last = None;
    for (ni, n) in nets.iter().enumerate() {
        if n.disabled.lock().unwrap().is_some() {
            continue;
        }
        match src.connect(&n.link).await {
            Ok((c, meta)) => {
                first = Some((ni, c, meta));
                break;
            }
            Err(Fail::Fatal(e)) => return Err(e),
            Err(Fail::Capped) => {
                n.disabled.lock().unwrap().get_or_insert(DATA_CAP_REACHED.into());
            }
            Err(Fail::Busy(why) | Fail::Again(why)) => last = Some(format!("{}: {why}", n.link.name)),
        }
    }
    let Some((first_net, conn, meta)) = first else {
        return Err(match last {
            Some(why) => Error::Unreachable(why),
            None => Error::AllLinksFailed(reasons(&nets)),
        });
    };
    let ttfb = started.elapsed();
    let part = part_path(out);
    let jpath = journal_path(out);
    let (size, ranged) = match meta.size {
        Some(s) if meta.ranges && s > 0 => (s, true),
        Some(s) => (s, false),
        None => (0, false),
    };
    if !ranged {
        return whole(src, out, nets, opts, (first_net, conn, meta), started, ttfb).await;
    }

    let chunk = opts.chunk_size.max(4096);
    let count = size.div_ceil(chunk) as usize;
    // Resume: the same file (address, size, version), the same chunks, and its part file.
    let resumed = Journal::load(&jpath).filter(|j| {
        j.url == src.name()
            && j.total == size
            && j.chunk_size == chunk
            && meta.validator.is_some()
            && j.validators.get(src.name()) == meta.validator.as_ref()
            && std::fs::metadata(&part).is_ok_and(|m| m.len() == size)
    });
    let file = std::fs::OpenOptions::new().create(true).write(true).truncate(resumed.is_none()).open(&part)?;
    file.set_len(size)?;
    let mut slots = vec![Slot::Free; count];
    if let Some(j) = &resumed {
        for &i in &j.done {
            if let Some(s) = slots.get_mut(i as usize) {
                *s = Slot::Done;
            }
        }
    }
    let left = slots.iter().filter(|s| **s != Slot::Done).count();
    let d = Arc::new(Dl {
        nets,
        meta,
        size,
        chunk,
        left: AtomicUsize::new(left),
        done_bytes: AtomicU64::new(0),
        fatal: Mutex::new(None),
        file: Arc::new(file),
        slots: Mutex::new(slots),
        name: src.name().to_string(),
        opts,
    });
    let resumed_bytes: u64 = (0..count)
        .filter(|&i| d.slots.lock().unwrap()[i] == Slot::Done)
        .map(|i| d.range(i).1)
        .sum();
    d.done_bytes.store(resumed_bytes, Relaxed);

    let reporter = spawn_reporter(d.clone(), jpath.clone());
    let mut workers = Vec::new();
    let mut conn = Some(conn);
    for ni in d.usable() {
        for k in 0..d.nets[ni].cap.load(Relaxed) {
            let c = if ni == first_net && k == 0 { conn.take() } else { None };
            workers.push(tokio::spawn(worker(src.clone(), d.clone(), ni, k, c)));
        }
    }
    for w in workers {
        let _ = w.await;
    }
    reporter.abort();
    let _ = reporter.await;
    let _ = d.journal().save(&jpath);
    if let Some(e) = d.fatal.lock().unwrap().take() {
        return Err(e);
    }
    if d.left.load(Acquire) > 0 {
        return Err(Error::AllLinksFailed(d.disabled_reasons()));
    }
    d.file.sync_all()?;
    finish(&part, out, &d.opts).await?;
    let _ = std::fs::remove_file(&jpath);
    Ok(Summary {
        path: out.to_path_buf(),
        bytes: size,
        resumed_bytes,
        elapsed: started.elapsed(),
        ttfb,
        ranged: true,
        links: d.links(&[]),
        also: vec![],
        note: None,
    })
}

/// Progress, and the journal saved, every `progress_interval`.
fn spawn_reporter(d: Arc<Dl>, jpath: std::path::PathBuf) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last: Vec<u64> = d.nets.iter().map(|n| n.bytes.load(Relaxed)).collect();
        let mut bps = vec![0.0f64; d.nets.len()];
        let mut t = Instant::now();
        loop {
            tokio::time::sleep(d.opts.progress_interval).await;
            let dt = t.elapsed().as_secs_f64().max(1e-3);
            t = Instant::now();
            for (i, n) in d.nets.iter().enumerate() {
                let b = n.bytes.load(Relaxed);
                let now = (b - last[i]) as f64 * 8.0 / dt;
                bps[i] = if bps[i] == 0.0 { now } else { 0.5 * bps[i] + 0.5 * now };
                last[i] = b;
            }
            let _ = d.journal().save(&jpath);
            if let Some(cb) = &d.opts.progress {
                cb(&Progress {
                    total: Some(d.size),
                    done_bytes: d.done_bytes.load(Relaxed),
                    ranged: true,
                    links: d.links(&bps),
                    parts: None,
                });
            }
        }
    })
}

/// One connection on network `ni` (its `k`th): reads chunks until none are left.
async fn worker<S: Source>(src: Arc<S>, d: Arc<Dl>, ni: usize, k: usize, mut conn: Option<S::Conn>) {
    let net = &d.nets[ni];
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if d.fatal.lock().unwrap().is_some() || net.disabled.lock().unwrap().is_some() || k >= net.cap.load(Acquire) {
            return;
        }
        let Some(i) = d.take() else {
            if d.left.load(Acquire) == 0 {
                return;
            }
            // The last chunks are being read elsewhere; one may fail and come back.
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let (mut cur, mut ahead) = (Some(i), None);
        let r = run(&*src, &d, ni, &mut conn, &mut cur, &mut ahead, &mut buf).await;
        for c in [cur, ahead].into_iter().flatten() {
            d.release(c);
        }
        let e = match r {
            Ok(()) => {
                net.fails.store(0, Relaxed);
                continue;
            }
            Err(e) => e,
        };
        // A connection that failed is in an unknown state.
        conn = None;
        match e {
            Fail::Capped => {
                d.disable(ni, DATA_CAP_REACHED.into());
                return;
            }
            Fail::Fatal(e) => {
                d.fatal.lock().unwrap().get_or_insert(e);
                return;
            }
            // The server takes no more connections from this network: this one stops
            // (the network's first keeps trying).
            Fail::Busy(_) if k > 0 => {
                net.cap.fetch_min(k, AcqRel);
                return;
            }
            Fail::Busy(why) | Fail::Again(why) => {
                let n = net.fails.fetch_add(1, AcqRel) + 1;
                if n > d.opts.max_retries {
                    d.disable(ni, why);
                    return;
                }
                tokio::time::sleep(d.opts.retry_delay * n).await;
            }
        }
    }
}

/// Read from chunk `cur` on, for as long as the next chunk is free. `cur`: the chunk
/// being read (None once the last one read is written); `ahead`: the next one, taken
/// as `cur` is begun, so the source may ask for it ahead (and for nothing past it).
async fn run<S: Source>(
    src: &S,
    d: &Dl,
    ni: usize,
    conn: &mut Option<S::Conn>,
    cur: &mut Option<usize>,
    ahead: &mut Option<usize>,
    buf: &mut [u8],
) -> Result<(), Fail> {
    let net = &d.nets[ni];
    if conn.is_none() {
        let (c, meta) = src.connect(&net.link).await?;
        if meta.size != d.meta.size || (d.meta.validator.is_some() && meta.validator != d.meta.validator) {
            return Err(Fail::Fatal(Error::RemoteChanged));
        }
        *conn = Some(c);
    }
    let c = conn.as_mut().expect("connected");
    let Some(mut i) = *cur else { return Ok(()) };
    src.start(c, d.range(i).0).await?;
    let held = |i: usize, ahead: Option<usize>| {
        let (off, len) = d.range(ahead.unwrap_or(i));
        off + len
    };
    *ahead = d.claim(i + 1).then_some(i + 1);
    src.limit(c, held(i, *ahead));
    loop {
        let (off, len) = d.range(i);
        let mut data = Vec::with_capacity(len as usize);
        let undo = |n: usize| {
            d.done_bytes.fetch_sub(n as u64, Relaxed);
        };
        while (data.len() as u64) < len {
            let want = buf.len().min((len - data.len() as u64) as usize);
            let n = match src.read(c, &mut buf[..want]).await {
                Ok(0) => {
                    undo(data.len());
                    return Err(Fail::Again("the server ended the file early".into()));
                }
                Ok(n) => n,
                Err(e) => {
                    undo(data.len());
                    return Err(e);
                }
            };
            net.bytes.fetch_add(n as u64, Relaxed);
            net.started.store(true, Relaxed);
            d.done_bytes.fetch_add(n as u64, Relaxed);
            data.extend_from_slice(&buf[..n]);
            if net.budget.as_ref().is_some_and(|b| !b.spend(n as u64)) {
                undo(data.len());
                return Err(Fail::Capped);
            }
            for l in &d.opts.limits {
                l.take(n as u64).await;
            }
        }
        let file = d.file.clone();
        tokio::task::spawn_blocking(move || crate::fileio::write_all_at(&file, &data, off))
            .await
            .map_err(|e| Fail::Fatal(Error::Io(std::io::Error::other(e.to_string()))))?
            .map_err(|e| Fail::Fatal(Error::Io(e)))?;
        d.finished(i);
        *cur = None;
        if let Some(next) = ahead.take() {
            i = next;
            *cur = Some(i);
            *ahead = d.claim(i + 1).then_some(i + 1);
            src.limit(c, held(i, *ahead));
            continue;
        }
        let at_end = i + 1 == d.slots.lock().unwrap().len();
        // The chunks read are written: a connection that won't stop cleanly is just
        // replaced, not counted as a failure.
        if src.stop(c, at_end).await.is_err() {
            *conn = None;
        }
        return Ok(());
    }
}

/// A file that can't be fetched in ranges (or of unknown size): one connection, from
/// the start, again from the start after a failure.
async fn whole<S: Source>(
    src: Arc<S>,
    out: &Path,
    nets: Vec<Net>,
    opts: Options,
    first: (usize, S::Conn, Meta),
    started: Instant,
    ttfb: Duration,
) -> Result<Summary, Error> {
    let part = part_path(out);
    let _ = std::fs::remove_file(journal_path(out));
    let (first_net, conn, meta) = first;
    let mut conn = Some(conn);
    let mut buf = vec![0u8; 64 * 1024];
    let done = AtomicU64::new(0);
    for ni in std::iter::once(first_net).chain((0..nets.len()).filter(|&n| n != first_net)) {
        let net = &nets[ni];
        if net.disabled.lock().unwrap().is_some() {
            continue;
        }
        loop {
            let r = async {
                if conn.is_none() {
                    let (c, m) = src.connect(&net.link).await?;
                    if m.size != meta.size || (meta.validator.is_some() && m.validator != meta.validator) {
                        return Err(Fail::Fatal(Error::RemoteChanged));
                    }
                    conn = Some(c);
                }
                let c = conn.as_mut().expect("connected");
                let mut file = std::fs::File::create(&part).map_err(|e| Fail::Fatal(e.into()))?;
                done.store(0, Relaxed);
                src.start(c, 0).await?;
                let mut last_report = Instant::now();
                loop {
                    let n = src.read(c, &mut buf).await?;
                    if n == 0 {
                        break;
                    }
                    net.bytes.fetch_add(n as u64, Relaxed);
                    net.started.store(true, Relaxed);
                    done.fetch_add(n as u64, Relaxed);
                    std::io::Write::write_all(&mut file, &buf[..n]).map_err(|e| Fail::Fatal(e.into()))?;
                    if net.budget.as_ref().is_some_and(|b| !b.spend(n as u64)) {
                        return Err(Fail::Capped);
                    }
                    for l in &opts.limits {
                        l.take(n as u64).await;
                    }
                    if let Some(cb) = &opts.progress
                        && last_report.elapsed() >= opts.progress_interval
                    {
                        last_report = Instant::now();
                        cb(&Progress { total: meta.size, done_bytes: done.load(Relaxed), ranged: false, links: links(&nets, &[]), parts: None });
                    }
                }
                if meta.size.is_some_and(|s| s != done.load(Relaxed)) {
                    return Err(Fail::Again(format!("the server sent {} bytes of {}", done.load(Relaxed), meta.size.unwrap_or(0))));
                }
                // With the size known and every byte here, a messy end doesn't matter.
                let stopped = src.stop(c, true).await;
                if meta.size.is_none() {
                    stopped?;
                }
                file.sync_all().map_err(|e| Fail::Fatal(e.into()))?;
                Ok(())
            }
            .await;
            match r {
                Ok(()) => {
                    finish(&part, out, &opts).await?;
                    let bytes = done.load(Relaxed);
                    return Ok(Summary {
                        path: out.to_path_buf(),
                        bytes,
                        resumed_bytes: 0,
                        elapsed: started.elapsed(),
                        ttfb,
                        ranged: false,
                        links: links(&nets, &[]),
                        also: vec![],
                        note: None,
                    });
                }
                Err(e) => {
                    conn = None;
                    match e {
                        Fail::Fatal(e) => return Err(e),
                        Fail::Capped => {
                            net.disabled.lock().unwrap().get_or_insert(DATA_CAP_REACHED.into());
                            break;
                        }
                        Fail::Busy(why) | Fail::Again(why) => {
                            let n = net.fails.fetch_add(1, AcqRel) + 1;
                            if n > opts.max_retries {
                                net.disabled.lock().unwrap().get_or_insert(why);
                                break;
                            }
                            tokio::time::sleep(opts.retry_delay * n).await;
                        }
                    }
                }
            }
        }
    }
    Err(Error::AllLinksFailed(reasons(&nets)))
}
