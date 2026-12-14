//! Engine tests against a local HTTP server. Two "links" both bound to 127.0.0.1 stand
//! in for two networks: that exercises the scheduler, work stealing, endgame, If-Range
//! and resume paths (real multi-network routing is covered by scripts/dev/bind-test.ps1).

use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use bytes::Bytes;
use dm_core::{Error, Link, LinkHint, Options, RampMode};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PIECE: usize = 16 * 1024;

struct Srv {
    data: Mutex<(Bytes, String)>,
    next: Option<(usize, Bytes)>,
    ranges: bool,
    requests: AtomicUsize,
    /// Body bytes actually handed to the network (cancelled responses stop counting).
    served: AtomicU64,
    /// Once this many body bytes have been sent, streams break mid-body and new
    /// requests get 500 (a connection that dies partway through).
    byte_budget: AtomicU64,
    /// Clients from this address get each 16 KiB piece after this delay (a slow network).
    slow: Option<(IpAddr, Duration)>,
    /// Delay before every 16 KiB piece, for every client.
    delay_all: Option<Duration>,
    /// While non-zero, the delay (ms) before every piece, read as each piece is sent (so
    /// responses already under way change speed too), instead of `slow` and `delay_all`:
    /// a server whose speed changes.
    delay_ms_now: AtomicU64,
    /// Delays are deadlines: piece n of a response is due n delays after it began, so
    /// a sleep the system's timer stretches (Windows ticks every ~15.6 ms) is made up by
    /// the next pieces and the speed is what the delays say, on any system.
    paced: bool,
    /// Max requests in flight per client IP; extra ones get 429 (like Hetzner's mirrors).
    per_ip_limit: Option<usize>,
    in_flight: Mutex<std::collections::HashMap<IpAddr, usize>>,
    rejected_429: AtomicUsize,
    release_delay: Option<Duration>,
    /// Responses the client closed before the whole body was sent.
    cut: AtomicUsize,
    /// Clients from this address wait this long for response headers (a network that
    /// accepts the request but then goes silent).
    header_delay: Option<(IpAddr, Duration)>,
    /// When each client address was last sent a body piece.
    last_piece: Mutex<std::collections::HashMap<IpAddr, Instant>>,
    /// The first request (only) waits this long for its response headers.
    first_header_delay: Mutex<Option<Duration>>,
}

/// Lives as long as a response body. Counts responses cut off mid-body, and (with
/// `per_ip_limit`) counts the request as in flight until its body is finished or
/// dropped. A response cut off mid-body is still counted for `release_delay`, like a
/// real server that notices the close late; a completed one is released at once (its
/// keep-alive connection gets reused).
struct InFlight(Arc<Srv>, IpAddr, AtomicBool);
impl Drop for InFlight {
    fn drop(&mut self) {
        let completed = self.2.load(SeqCst);
        if !completed {
            self.0.cut.fetch_add(1, SeqCst);
        }
        if self.0.per_ip_limit.is_none() {
            return;
        }
        let (srv, ip) = (self.0.clone(), self.1);
        let release = move || {
            if let Some(n) = srv.in_flight.lock().unwrap().get_mut(&ip) {
                *n -= 1;
            }
        };
        match (self.0.release_delay.filter(|_| !completed), tokio::runtime::Handle::try_current()) {
            (Some(d), Ok(h)) => {
                h.spawn(async move {
                    tokio::time::sleep(d).await;
                    release();
                });
            }
            _ => release(),
        }
    }
}

impl Srv {
    fn new(data: Bytes, ranges: bool) -> Self {
        Self {
            data: Mutex::new((data, "\"v1\"".into())),
            next: None,
            ranges,
            requests: AtomicUsize::new(0),
            served: AtomicU64::new(0),
            byte_budget: AtomicU64::new(u64::MAX),
            slow: None,
            delay_all: None,
            delay_ms_now: AtomicU64::new(0),
            paced: false,
            per_ip_limit: None,
            in_flight: Mutex::new(Default::default()),
            rejected_429: AtomicUsize::new(0),
            release_delay: None,
            cut: AtomicUsize::new(0),
            header_delay: None,
            last_piece: Mutex::new(Default::default()),
            first_header_delay: Mutex::new(None),
        }
    }
}

fn stream_body(s: Arc<Srv>, data: Bytes, delay: Option<Duration>, guard: Option<InFlight>) -> Body {
    let pieces: Vec<Bytes> = (0..data.len()).step_by(PIECE).map(|i| data.slice(i..(i + PIECE).min(data.len()))).collect();
    let last = pieces.len().saturating_sub(1);
    let ip = guard.as_ref().map(|g| g.1);
    let due = Arc::new(Mutex::new(tokio::time::Instant::now()));
    if pieces.is_empty()
        && let Some(g) = &guard
    {
        g.2.store(true, SeqCst);
    }
    Body::from_stream(futures_util::stream::iter(pieces.into_iter().enumerate()).then(move |(i, p)| {
        let s = s.clone();
        let due = due.clone();
        if i == last
            && let Some(g) = &guard
        {
            g.2.store(true, SeqCst);
        }
        async move {
            let delay = match s.delay_ms_now.load(SeqCst) {
                0 => delay,
                ms => Some(Duration::from_millis(ms)),
            };
            if let Some(d) = delay {
                if s.paced {
                    let at = {
                        let mut due = due.lock().unwrap();
                        *due += d;
                        *due
                    };
                    tokio::time::sleep_until(at).await;
                } else {
                    tokio::time::sleep(d).await;
                }
            }
            if s.served.load(SeqCst) + p.len() as u64 > s.byte_budget.load(SeqCst) {
                return Err(std::io::Error::other("connection dropped (test)"));
            }
            s.served.fetch_add(p.len() as u64, SeqCst);
            if let Some(ip) = ip {
                s.last_piece.lock().unwrap().insert(ip, Instant::now());
            }
            Ok::<_, std::io::Error>(p)
        }
    }))
}

async fn serve_file(
    State(s): State<Arc<Srv>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let delay = match s.delay_ms_now.load(SeqCst) {
        0 => s.slow.filter(|(ip, _)| *ip == peer.ip()).map(|(_, d)| d).or(s.delay_all),
        ms => Some(Duration::from_millis(ms)),
    };
    if let Some((_, d)) = s.header_delay.filter(|(ip, _)| *ip == peer.ip()) {
        tokio::time::sleep(d).await;
    }
    let first_wait = s.first_header_delay.lock().unwrap().take();
    if let Some(d) = first_wait {
        tokio::time::sleep(d).await;
    }
    if let Some(limit) = s.per_ip_limit {
        let mut m = s.in_flight.lock().unwrap();
        let n = m.entry(peer.ip()).or_insert(0);
        if *n >= limit {
            s.rejected_429.fetch_add(1, SeqCst);
            return StatusCode::TOO_MANY_REQUESTS.into_response();
        }
        *n += 1;
    }
    let guard = Some(InFlight(s.clone(), peer.ip(), AtomicBool::new(false)));
    let n = s.requests.fetch_add(1, SeqCst) + 1;
    if s.served.load(SeqCst) >= s.byte_budget.load(SeqCst) {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if let Some((after, new)) = &s.next
        && n > *after
    {
        *s.data.lock().unwrap() = (new.clone(), "\"v2\"".into());
    }
    let (data, etag) = s.data.lock().unwrap().clone();
    let len = data.len() as u64;
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes="))
        .and_then(|v| v.split_once('-'))
        .and_then(|(a, b)| Some((a.parse::<u64>().ok()?, if b.is_empty() { u64::MAX } else { b.parse().ok()? })));
    let if_range_ok = headers.get(header::IF_RANGE).is_none_or(|v| v.to_str().ok() == Some(etag.as_str()));

    if let (true, Some((a, b)), true) = (s.ranges, range, if_range_ok) {
        if a >= len {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                .body(Body::empty())
                .unwrap();
        }
        let b = b.min(len - 1);
        let body = data.slice(a as usize..=b as usize);
        return Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {a}-{b}/{len}"))
            .header(header::CONTENT_LENGTH, body.len())
            .header(header::ETAG, etag)
            .header(header::ACCEPT_RANGES, "bytes")
            .body(stream_body(s.clone(), body, delay, guard))
            .unwrap();
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_LENGTH, len)
        .header(header::ETAG, etag)
        .body(stream_body(s.clone(), data, delay, guard))
        .unwrap()
}

async fn start(srv: Arc<Srv>) -> String {
    let app = Router::new().route("/file.bin", get(serve_file)).with_state(srv);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap()
    });
    format!("http://{addr}/file.bin")
}

fn data(len: usize, seed: u64) -> Bytes {
    let mut x = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect::<Vec<u8>>()
        .into()
}

fn two_links() -> Vec<Link> {
    let lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
    vec![Link::new("net-a", lo), Link::new("net-b", lo)]
}

fn out_path(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dm-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("out.bin")
}

fn opts() -> Options {
    Options {
        chunk_size: 256 * 1024,
        connections_per_link: 3,
        max_retries: 2,
        retry_delay: Duration::from_millis(10),
        progress_interval: Duration::from_millis(20),
        ramp_interval: Duration::from_millis(20),
        ..Options::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ranged_download_uses_all_links() {
    let body = data(5 * 1024 * 1024 + 123, 1);
    let srv = Arc::new(Srv::new(body.clone(), true));
    let url = start(srv.clone()).await;
    let out = out_path("ranged");

    let s = dm_core::download(&url, &out, &two_links(), opts()).await.unwrap();

    assert_eq!(std::fs::read(&out).unwrap(), body);
    assert!(s.ranged);
    assert_eq!(s.bytes, body.len() as u64);
    assert!(s.links.iter().all(|l| l.bytes > 0), "every link should carry data: {:?}", s.links);
    assert!(!out.with_extension("bin.dmpart").exists());
    assert!(!out.with_extension("bin.dm.json").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn small_file_fits_in_probe() {
    let body = data(1000, 2);
    let srv = Arc::new(Srv::new(body.clone(), true));
    let url = start(srv.clone()).await;
    let out = out_path("small");

    dm_core::download(&url, &out, &two_links(), opts()).await.unwrap();

    assert_eq!(std::fs::read(&out).unwrap(), body);
    // At most one probe per link (a loser may be cancelled before it even reaches the
    // server), and no follow-up requests.
    let reqs = srv.requests.load(SeqCst);
    assert!((1..=2).contains(&reqs), "probe body should be the whole file, got {reqs} requests");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_range_support_falls_back_to_single_stream() {
    let body = data(2 * 1024 * 1024, 3);
    let srv = Arc::new(Srv::new(body.clone(), false));
    let url = start(srv.clone()).await;
    let out = out_path("norange");

    let s = dm_core::download(&url, &out, &two_links(), opts()).await.unwrap();

    assert_eq!(std::fs::read(&out).unwrap(), body);
    assert!(!s.ranged);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resumes_after_failure_without_refetching() {
    let body = data(4 * 1024 * 1024, 4);
    let srv = Arc::new(Srv::new(body.clone(), true));
    srv.byte_budget.store(3 * 1024 * 1024, SeqCst);
    let url = start(srv.clone()).await;
    let out = out_path("resume");

    let first = dm_core::download(&url, &out, &two_links(), opts()).await;
    assert!(matches!(first, Err(Error::AllLinksFailed(_))), "got {first:?}");
    assert!(out.with_extension("bin.dm.json").exists(), "journal should survive the failure");

    srv.byte_budget.store(u64::MAX, SeqCst);
    srv.served.store(0, SeqCst);
    let s = dm_core::download(&url, &out, &two_links(), opts()).await.unwrap();

    assert!(std::fs::read(&out).unwrap() == body);
    assert!(s.resumed_bytes >= 2 * 1024 * 1024, "should resume most of the file, resumed {}", s.resumed_bytes);
    // Measure what the client actually read, not what the server pushed (a cancelled
    // response still fills loopback socket buffers). Allow 1 MiB of waste: when a stolen
    // run cuts a connection, the read that crossed the cut is lost, and loopback reads
    // are large blocks. That is still well under re-fetching the resumed part.
    let received: u64 = s.links.iter().map(|l| l.bytes).sum();
    let missing = body.len() as u64 - s.resumed_bytes;
    assert!(
        received <= missing + 1024 * 1024,
        "second run read {received} bytes for {missing} missing (resumed {})",
        s.resumed_bytes
    );
}

/// An app pauses a download by dropping it. Nothing may keep running afterwards (no
/// progress, no requests, no journal writes racing the next run), and the next run
/// resumes from what was saved.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropped_download_stops_and_resumes() {
    let body = data(8 * 1024 * 1024, 40);
    let srv = Arc::new(Srv { delay_all: Some(Duration::from_millis(5)), ..Srv::new(body.clone(), true) });
    let url = start(srv.clone()).await;
    let out = out_path("dropped");
    let journal = out.with_extension("bin.dm.json");
    let calls = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicU64::new(0));
    let (c, d) = (calls.clone(), done.clone());
    let o = Options {
        progress: Some(Arc::new(move |p: &dm_core::Progress| {
            c.fetch_add(1, SeqCst);
            d.store(p.done_bytes, SeqCst);
        })),
        ..opts()
    };

    // Drop it once at least 1 MiB of whole chunks is on disk.
    let links = two_links();
    let mut dl = Box::pin(dm_core::download(&url, &out, &links, o));
    while done.load(SeqCst) < 1 << 20 {
        tokio::select! {
            r = &mut dl => panic!("finished before it could be dropped: {r:?}"),
            _ = tokio::time::sleep(Duration::from_millis(5)) => {}
        }
    }
    drop(dl);
    // Aborted tasks stop at their next await; give them a moment.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (calls_then, served_then) = (calls.load(SeqCst), srv.served.load(SeqCst));
    let saved = std::fs::read(&journal).expect("the journal should be saved when dropped");
    assert!(served_then > 0 && served_then < body.len() as u64, "served {served_then}");

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(calls.load(SeqCst), calls_then, "progress reported after the download was dropped");
    assert_eq!(srv.served.load(SeqCst), served_then, "requests kept running after the download was dropped");
    assert_eq!(std::fs::read(&journal).unwrap(), saved, "journal written after the download was dropped");

    let s = dm_core::download(&url, &out, &two_links(), opts()).await.unwrap();
    assert!(std::fs::read(&out).unwrap() == body);
    assert!(
        s.resumed_bytes >= 1 << 20,
        "should resume what the first run saved (resumed {}): {}",
        s.resumed_bytes,
        String::from_utf8_lossy(&saved)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn file_changing_mid_download_restarts_cleanly() {
    let v1 = data(3 * 1024 * 1024, 5);
    let v2 = data(3 * 1024 * 1024 + 77, 6);
    let mut srv = Srv::new(v1, true);
    srv.next = Some((3, v2.clone()));
    // Slow enough that connections get added (more requests), so the switch to v2
    // really happens mid-download.
    srv.delay_all = Some(Duration::from_millis(2));
    let srv = Arc::new(srv);
    let url = start(srv.clone()).await;
    let out = out_path("changed");

    dm_core::download(&url, &out, &two_links(), opts()).await.unwrap();

    assert!(srv.requests.load(SeqCst) > 3, "the file should have changed mid-download");
    assert!(std::fs::read(&out).unwrap() == v2, "must be entirely the new version, never a mix");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn checksum_verified() {
    let body = data(1024 * 1024, 7);
    let srv = Arc::new(Srv::new(body.clone(), true));
    let url = start(srv.clone()).await;

    let good = hex::encode(Sha256::digest(&body));
    let out = out_path("sha-ok");
    let o = Options { expected_sha256: Some(good), ..opts() };
    dm_core::download(&url, &out, &two_links(), o).await.unwrap();

    let out = out_path("sha-bad");
    let o = Options { expected_sha256: Some("00".repeat(32)), ..opts() };
    let r = dm_core::download(&url, &out, &two_links(), o).await;
    assert!(matches!(r, Err(Error::Checksum { .. })), "got {r:?}");
    assert!(!out.exists());
}

/// The fix for the idle round trip between chunks: one connection fetches the whole file
/// with a single request, and several connections need far fewer requests than chunks
/// (each request covers ~2 s at its connection's measured speed).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn few_requests_per_download() {
    let body = data(5 * 1024 * 1024, 9);
    let n_chunks = body.len().div_ceil(256 * 1024);

    let srv = Arc::new(Srv::new(body.clone(), true));
    let url = start(srv.clone()).await;
    let one = vec![Link::new("only", IpAddr::V4(Ipv4Addr::LOCALHOST))];
    let o = Options { connections_per_link: 1, ..opts() };
    dm_core::download(&url, &out_path("one-req"), &one, o).await.unwrap();
    assert_eq!(srv.requests.load(SeqCst), 1, "single connection should need a single request");

    // Slow enough (~1 MB/s per connection) for speeds to be measured: until they are,
    // each request covers one chunk.
    let mut srv = Srv::new(body.clone(), true);
    srv.delay_all = Some(Duration::from_millis(1));
    let srv = Arc::new(srv);
    let url = start(srv.clone()).await;
    let out = out_path("few-req");
    dm_core::download(&url, &out, &two_links(), opts()).await.unwrap();
    assert!(std::fs::read(&out).unwrap() == body);
    let reqs = srv.requests.load(SeqCst);
    assert!(reqs < n_chunks, "{reqs} requests for {n_chunks} chunks");
}

/// A fast and a slow network: stealing and endgame should let the fast one carry most
/// of the file instead of waiting on the slow one's share.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_network_does_not_hold_up_download() {
    let body = data(8 * 1024 * 1024, 10);
    let slow_ip = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
    let mut srv = Srv::new(body.clone(), true);
    // 16 KiB per 50 ms ≈ 320 KiB/s per connection; the slow link alone would need ~8 s.
    srv.slow = Some((slow_ip, Duration::from_millis(50)));
    let srv = Arc::new(srv);
    let url = start(srv.clone()).await;
    let links = vec![Link::new("fast", IpAddr::V4(Ipv4Addr::LOCALHOST)), Link::new("slow", slow_ip)];
    let out = out_path("slow-link");

    let t = Instant::now();
    let s = dm_core::download(&url, &out, &links, opts()).await.unwrap();
    let took = t.elapsed();

    assert!(std::fs::read(&out).unwrap() == body);
    let fast = s.links.iter().find(|l| l.name == "fast").unwrap().bytes as f64;
    let total: f64 = s.links.iter().map(|l| l.bytes as f64).sum();
    assert!(took < Duration::from_secs(3), "took {took:?}; links {:?}", s.links);
    assert!(fast / total > 0.75, "fast link carried only {:.0}%: {:?}", fast * 100.0 / total, s.links);
}

/// A server that allows one request at a time per client IP and answers 429 to the
/// rest (what Hetzner's and OVH's test mirrors do). Each network must settle on one
/// connection instead of being dropped, and both networks still share the work.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rate_limited_server_one_connection_per_network() {
    let body = data(3 * 1024 * 1024, 13);
    let mut srv = Srv::new(body.clone(), true);
    srv.per_ip_limit = Some(1);
    srv.delay_all = Some(Duration::from_millis(3)); // long enough for the ramp to try
    let srv = Arc::new(srv);
    let url = start(srv.clone()).await;
    let b = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
    let links = vec![Link::new("net-a", IpAddr::V4(Ipv4Addr::LOCALHOST)), Link::new("net-b", b)];
    let out = out_path("ratelimit");

    let s = dm_core::download(&url, &out, &links, opts()).await.unwrap();

    assert!(std::fs::read(&out).unwrap() == body);
    assert!(s.links.iter().all(|l| l.disabled.is_none()), "no network may be dropped: {:?}", s.links);
    assert!(s.links.iter().all(|l| l.bytes > 0), "both networks should carry data: {:?}", s.links);
    assert!(srv.rejected_429.load(SeqCst) > 0, "test should actually exercise 429s");
    assert!(s.links.iter().all(|l| l.connections == 1), "should settle on 1 connection each: {:?}", s.links);
}

/// Modelled on the real case (phone ~140 Mbit/s + Wi-Fi ~20 Mbit/s against a mirror
/// allowing one request per IP, which counts a cut-off connection for a while): adding
/// a much slower network must not make the download slower than the fast one alone.
/// Note: on loopback this passes with the old "take half" stealing too, so it guards
/// the behaviour but did not reproduce the real-network slowdown.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_second_network_never_slows_download() {
    let body = data(2 * 1024 * 1024, 14);
    let fast = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let slow = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
    let server = || {
        let mut srv = Srv::new(body.clone(), true);
        srv.per_ip_limit = Some(1);
        // Multiples of Windows' ~15.6 ms timer tick, so the 8x ratio survives rounding.
        srv.delay_all = Some(Duration::from_millis(16));
        srv.slow = Some((slow, Duration::from_millis(128)));
        srv.release_delay = Some(Duration::from_millis(300));
        Arc::new(srv)
    };

    // Real back-off timing: the bug was the fast network sitting in 429 back-off.
    let o = || Options { retry_delay: Options::default().retry_delay, ..opts() };

    let url = start(server()).await;
    let t = Instant::now();
    dm_core::download(&url, &out_path("fast-only"), &[Link::new("fast", fast)], o()).await.unwrap();
    let fast_alone = t.elapsed();

    let url = start(server()).await;
    let out = out_path("fast-and-slow");
    let t = Instant::now();
    let s = dm_core::download(&url, &out, &[Link::new("fast", fast), Link::new("slow", slow)], o()).await.unwrap();
    let both = t.elapsed();

    assert!(std::fs::read(&out).unwrap() == body);
    let slow_bytes = s.links.iter().find(|l| l.name == "slow").unwrap().bytes as f64;
    let total: f64 = s.links.iter().map(|l| l.bytes as f64).sum();
    assert!(
        both.as_secs_f64() <= fast_alone.as_secs_f64() * 1.10,
        "both networks took {both:?}, fast alone {fast_alone:?}; links {:?}",
        s.links
    );
    assert!(slow_bytes / total <= 0.30, "slow network took {:.0}% of the file: {:?}", slow_bytes * 100.0 / total, s.links);
}

/// Fix for wasted bytes: requests are sized to each connection's speed and the next one
/// is sent before the current one ends, so on two healthy networks of different speed
/// no request has to be cut off (the bytes in flight used to be lost) and almost
/// nothing is downloaded twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn healthy_networks_waste_almost_nothing() {
    let body = data(4 * 1024 * 1024, 15);
    let slow = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
    let mut srv = Srv::new(body.clone(), true);
    // Multiples of Windows' ~15.6 ms timer tick: ~1 MB/s vs ~0.25 MB/s per connection.
    srv.delay_all = Some(Duration::from_millis(16));
    srv.slow = Some((slow, Duration::from_millis(64)));
    let srv = Arc::new(srv);
    let url = start(srv.clone()).await;
    let links = vec![Link::new("fast", IpAddr::V4(Ipv4Addr::LOCALHOST)), Link::new("slow", slow)];
    let out = out_path("no-waste");

    let s = dm_core::download(&url, &out, &links, opts()).await.unwrap();

    assert!(std::fs::read(&out).unwrap() == body);
    assert!(s.links.iter().all(|l| l.bytes > 0), "both networks should carry data: {:?}", s.links);
    let received: u64 = s.links.iter().map(|l| l.bytes).sum();
    let extra = received - body.len() as u64;
    assert!(extra <= 256 * 1024, "received {extra} bytes more than the file: {:?}", s.links);
    // Every network's first request becomes its first work instead of being cancelled,
    // and splitting work cuts nothing; only an endgame duplicate may still cut one slow
    // request at the very end.
    let cut = srv.cut.load(SeqCst);
    assert!(cut <= 1, "{cut} responses cut off mid-body ({} requests)", srv.requests.load(SeqCst));
}

/// Modelled on the phone + Wi-Fi run that lost to the phone alone: the phone sat idle
/// for the last ~1–1.5 s while Wi-Fi finished its last chunk (4 MiB at ~10 Mbit/s ≈
/// 3.4 s). Whoever holds the last chunk decides when the download ends, so a chunk
/// must take a slow connection well under a second. This test's networks are ~4×
/// slower than the real ones, so it uses a quarter of the default chunk size. With the
/// old 4 MiB default (1 MiB here) the fast network sat idle 0.8–1.8 s, failing 8/8 runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fast_network_not_left_waiting_at_the_end() {
    let body = data(3 * 1024 * 1024, 18);
    let fast = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let slow = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
    let mut srv = Srv::new(body.clone(), true);
    // Multiples of Windows' ~15.6 ms timer tick.
    srv.delay_all = Some(Duration::from_millis(16));
    srv.slow = Some((slow, Duration::from_millis(32)));
    // The phone took ~200–300 ms to answer each request.
    srv.header_delay = Some((fast, Duration::from_millis(200)));
    let srv = Arc::new(srv);
    let url = start(srv.clone()).await;
    let links = vec![Link::new("fast", fast), Link::new("slow", slow)];
    let out = out_path("tail-wait");
    // One connection each keeps the order of events steady. ~1.5× apart per connection,
    // so a duplicate of the slow network's last chunk wouldn't pay off.
    let o = Options { chunk_size: Options::default().chunk_size / 4, connections_per_link: 1, ..opts() };

    let t = Instant::now();
    let s = dm_core::download(&url, &out, &links, o).await.unwrap();
    let end = Instant::now();

    assert!(std::fs::read(&out).unwrap() == body);
    let fast_last = srv.last_piece.lock().unwrap()[&fast];
    let idle = end.duration_since(fast_last);
    // Up to about one slow chunk (~0.75 s here) can be unavoidable: when the fast
    // network still has its own chunk to finish, leaving the last one to it would end
    // no sooner. Before, the wait was 0.8–1.8 s.
    assert!(
        idle < Duration::from_millis(750),
        "fast network idle for the last {idle:?} of {:?}; links {:?}",
        end.duration_since(t),
        s.links
    );
}

/// A network that stops delivering mid-download: the healthy one duplicates its chunk,
/// and the download ends as soon as the file is complete instead of waiting for the
/// stalled connection to time out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stalled_network_is_rescued_without_waiting() {
    let body = data(2 * 1024 * 1024, 16);
    let stalled = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
    let mut srv = Srv::new(body.clone(), true);
    srv.slow = Some((stalled, Duration::from_secs(20)));
    let srv = Arc::new(srv);
    let url = start(srv.clone()).await;
    let links = vec![Link::new("ok", IpAddr::V4(Ipv4Addr::LOCALHOST)), Link::new("stalled", stalled)];
    let out = out_path("stalled");

    let t = Instant::now();
    let s = dm_core::download(&url, &out, &links, opts()).await.unwrap();
    let took = t.elapsed();

    assert!(std::fs::read(&out).unwrap() == body);
    assert!(took < Duration::from_secs(5), "took {took:?}; links {:?}", s.links);
}

/// The same stall with the healthy network metered: a chunk that has had nothing at all
/// is still rescued (the connection may be dead), so the download doesn't wait for it
/// to time out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_metered_network_still_rescues_a_stalled_chunk() {
    let body = data(2 * 1024 * 1024, 16);
    let stalled = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
    let mut srv = Srv::new(body.clone(), true);
    srv.slow = Some((stalled, Duration::from_secs(20)));
    let srv = Arc::new(srv);
    let url = start(srv.clone()).await;
    let links = vec![Link::new("phone", IpAddr::V4(Ipv4Addr::LOCALHOST)).metered(true), Link::new("stalled", stalled)];
    let out = out_path("stalled-metered");

    let t = Instant::now();
    let s = dm_core::download(&url, &out, &links, opts()).await.unwrap();
    let took = t.elapsed();

    assert!(std::fs::read(&out).unwrap() == body);
    assert!(took < Duration::from_secs(5), "took {took:?}; links {:?}", s.links);
}

/// At the end, a fast network that is idle copies the slow network's last chunk
/// (endgame): unless it is metered, when it waits instead. Both runs alike but for
/// that, so the first shows the copy happens here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_metered_network_sends_no_endgame_copies() {
    let body = data(2 * 1024 * 1024, 23);
    let fast = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let slow = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
    let mut received = Vec::new();
    for metered in [false, true] {
        let mut srv = Srv::new(body.clone(), true);
        // ~160 KB/s: a 256 KiB chunk takes the slow network ~1.6 s.
        srv.slow = Some((slow, Duration::from_millis(100)));
        srv.paced = true;
        let srv = Arc::new(srv);
        let url = start(srv.clone()).await;
        let links = vec![Link::new("fast", fast).metered(metered), Link::new("slow", slow)];
        let out = out_path(&format!("endgame-metered-{metered}"));
        let o = Options { connections_per_link: 1, ..opts() };

        let s = dm_core::download(&url, &out, &links, o).await.unwrap();

        assert!(std::fs::read(&out).unwrap() == body);
        let extra = s.links.iter().map(|l| l.bytes).sum::<u64>() - body.len() as u64;
        received.push((metered, extra, s.links.clone()));
    }
    let (_, copied, links) = &received[0];
    assert!(*copied >= 16 * 1024, "the unmetered run should copy the slow chunk's rest: {copied} extra bytes; {links:?}");
    let (_, copied, links) = &received[1];
    assert_eq!(*copied, 0, "a metered network copied {copied} bytes; {links:?}");
}

/// A network that accepts requests but never answers them (e.g. a phone that lost
/// signal): the chunks it asked for are taken over once it has been silent for a
/// while, instead of waiting for the connection to time out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn silent_network_is_rescued_without_waiting() {
    let body = data(2 * 1024 * 1024, 19);
    let silent = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
    let mut srv = Srv::new(body.clone(), true);
    srv.header_delay = Some((silent, Duration::from_secs(20)));
    let srv = Arc::new(srv);
    let url = start(srv).await;
    let links = vec![Link::new("ok", IpAddr::V4(Ipv4Addr::LOCALHOST)), Link::new("silent", silent)];
    let out = out_path("silent");

    let t = Instant::now();
    let s = dm_core::download(&url, &out, &links, opts()).await.unwrap();
    let took = t.elapsed();

    assert!(std::fs::read(&out).unwrap() == body);
    assert!(took < Duration::from_secs(5), "took {took:?}; links {:?}", s.links);
}

/// Remembered speeds: a hinted network starts with the connections it settled on last
/// time instead of ramping up from one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn speed_hints_set_starting_connections() {
    let body = data(1024 * 1024, 17);
    let mut srv = Srv::new(body.clone(), true);
    srv.delay_all = Some(Duration::from_millis(1));
    let srv = Arc::new(srv);
    let url = start(srv).await;
    let out = out_path("hints");
    let o = Options {
        // No ramping during the test: connection counts come from the hints alone.
        ramp_interval: Duration::from_secs(60),
        link_hints: vec![LinkHint { name: "net-a".into(), bps: 50e6, connections: 3 }],
        ..opts()
    };

    let s = dm_core::download(&url, &out, &two_links(), o).await.unwrap();

    assert!(std::fs::read(&out).unwrap() == body);
    let conns: Vec<usize> = s.links.iter().map(|l| l.connections).collect();
    assert_eq!(conns, vec![3, 1], "{:?}", s.links);
}

/// Steady ramping is an option: the download works the same with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn steady_ramp_downloads() {
    let body = data(3 * 1024 * 1024, 18);
    let mut srv = Srv::new(body.clone(), true);
    srv.delay_all = Some(Duration::from_millis(1));
    let srv = Arc::new(srv);
    let url = start(srv).await;
    let out = out_path("steady");
    let o = Options { ramp_mode: RampMode::Steady, ..opts() };

    dm_core::download(&url, &out, &two_links(), o).await.unwrap();

    assert!(std::fs::read(&out).unwrap() == body);
}

/// `bytes=0-` on an empty file is unsatisfiable (416); that must not be an error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn empty_file_downloads() {
    let srv = Arc::new(Srv::new(Bytes::new(), true));
    let url = start(srv).await;
    let out = out_path("empty");

    let s = dm_core::download(&url, &out, &two_links(), opts()).await.unwrap();

    assert_eq!(s.bytes, 0);
    assert_eq!(std::fs::metadata(&out).unwrap().len(), 0);
    assert!(!out.with_extension("bin.dmpart").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn never_overwrites_unless_asked() {
    let body = data(300 * 1024, 11);
    let srv = Arc::new(Srv::new(body.clone(), true));
    let url = start(srv.clone()).await;
    let out = out_path("exists");
    std::fs::write(&out, b"keep me").unwrap();

    let r = dm_core::download(&url, &out, &two_links(), opts()).await;
    assert!(matches!(r, Err(Error::Exists(_))), "got {r:?}");
    assert_eq!(std::fs::read(&out).unwrap(), b"keep me");
    assert_eq!(srv.requests.load(SeqCst), 0, "should refuse before downloading");

    let o = Options { overwrite: true, ..opts() };
    dm_core::download(&url, &out, &two_links(), o).await.unwrap();
    assert!(std::fs::read(&out).unwrap() == body);
}

/// A file that appears at the destination *during* the download is not replaced; the
/// finished data stays in the .dmpart file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn file_appearing_mid_download_is_kept() {
    let body = data(2 * 1024 * 1024, 12);
    let mut srv = Srv::new(body.clone(), true);
    srv.slow = Some((IpAddr::V4(Ipv4Addr::LOCALHOST), Duration::from_millis(5)));
    let srv = Arc::new(srv);
    let url = start(srv).await;
    let out = out_path("appears");
    let o2 = out.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        std::fs::write(&o2, b"someone else's file").unwrap();
    });

    let r = dm_core::download(&url, &out, &two_links(), opts()).await;

    assert!(matches!(r, Err(Error::Exists(_))), "got {r:?}");
    assert_eq!(std::fs::read(&out).unwrap(), b"someone else's file");
    assert!(std::fs::read(out.with_extension("bin.dmpart")).unwrap() == body, "download kept in .dmpart");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_file_reports_status() {
    let srv = Arc::new(Srv::new(data(10, 8), true));
    let url = start(srv).await.replace("file.bin", "nope.bin");
    let r = dm_core::download(&url, &out_path("404"), &two_links(), opts()).await;
    assert!(matches!(r, Err(Error::Status(404))), "got {r:?}");
}

// ---------------------------------------------------------------------------
// Mirrors: the same file on several servers
// ---------------------------------------------------------------------------

/// A server for `body` whose version tag (ETag) differs from the primary's, as real
/// mirrors' do: sending the primary's tag in If-Range would get the whole file back.
fn mirror(body: Bytes, ranges: bool) -> Srv {
    let s = Srv::new(body.clone(), ranges);
    *s.data.lock().unwrap() = (body, "\"mirror-v1\"".into());
    s
}

/// "host:port" of a test URL, as the summary names a server.
fn server_of(url: &str) -> String {
    url.trim_start_matches("http://").split('/').next().unwrap().to_string()
}

fn with_mirrors(mirrors: &[&str]) -> Options {
    Options { mirrors: mirrors.iter().map(|m| m.to_string()).collect(), ..opts() }
}

/// The summary entries (one per network) that download from `url`'s server.
fn entries<'a>(s: &'a dm_core::Summary, url: &str) -> Vec<&'a dm_core::LinkProgress> {
    let name = server_of(url);
    s.links.iter().filter(|l| l.server.as_deref() == Some(name.as_str())).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mirrors_share_the_download() {
    let body = data(4 * 1024 * 1024, 40);
    let mut a = Srv::new(body.clone(), true);
    let mut b = mirror(body.clone(), true);
    // Each server is the limit (as when mirrors help): ~16 KiB per 2 ms per connection.
    a.delay_all = Some(Duration::from_millis(2));
    b.delay_all = Some(Duration::from_millis(2));
    let (a, b) = (Arc::new(a), Arc::new(b));
    let (ua, ub) = (start(a.clone()).await, start(b.clone()).await);
    let out = out_path("mirrors");

    // Track the most connections each network had open at once.
    let peak = Arc::new(Mutex::new(std::collections::HashMap::<String, usize>::new()));
    let p2 = peak.clone();
    let o = Options {
        progress: Some(Arc::new(move |p: &dm_core::Progress| {
            let mut per_net = std::collections::HashMap::<String, usize>::new();
            for l in p.links.iter().filter(|l| l.disabled.is_none()) {
                *per_net.entry(l.name.clone()).or_default() += l.connections;
            }
            let mut peak = p2.lock().unwrap();
            for (n, c) in per_net {
                let e = peak.entry(n).or_default();
                *e = (*e).max(c);
            }
        })),
        ..with_mirrors(&[&ub])
    };

    let s = dm_core::download(&ua, &out, &two_links(), o.clone()).await.unwrap();

    assert!(std::fs::read(&out).unwrap() == body);
    let peak = peak.lock().unwrap().clone();
    // Two servers: each network's budget is connections_per_link plus one mirror's extra.
    let budget = o.connections_per_link + o.extra_connections_per_mirror;
    assert!(peak.values().all(|&c| c <= budget), "a network's servers share its {budget} connections: peaks {peak:?}");
    // Each server is the limit here, so the extra connections raise the network's
    // speed and get used.
    assert!(
        peak.values().any(|&c| c > o.connections_per_link),
        "servers that are the limit should get the extra connections: {peak:?}"
    );
    assert_eq!(s.links.len(), 4, "two networks x two servers: {:?}", s.links);
    assert!(s.links.iter().all(|l| l.disabled.is_none()), "no server dropped: {:?}", s.links);
    let (sa, sb) = (a.served.load(SeqCst), b.served.load(SeqCst));
    assert!(sa >= 512 * 1024 && sb >= 512 * 1024, "both servers should carry a real share: {sa} / {sb}");
    assert_eq!(entries(&s, &ua).len(), 2);
    assert_eq!(entries(&s, &ub).len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mirror_with_different_size_is_dropped() {
    let body = data(2 * 1024 * 1024, 41);
    let mut a = Srv::new(body.clone(), true);
    // The wrong mirror answers first: the URL asked for must still define the file.
    a.header_delay = Some((IpAddr::V4(Ipv4Addr::LOCALHOST), Duration::from_millis(150)));
    let b = mirror(data(2 * 1024 * 1024 + 5, 42), true);
    let (a, b) = (Arc::new(a), Arc::new(b));
    let (ua, ub) = (start(a).await, start(b).await);
    let out = out_path("mirror-size");

    let s = dm_core::download(&ua, &out, &two_links(), with_mirrors(&[&ub])).await.unwrap();

    assert!(std::fs::read(&out).unwrap() == body, "must be the primary's file");
    let dropped = entries(&s, &ub);
    assert!(dropped.iter().all(|l| l.disabled.as_deref().is_some_and(|r| r.contains("bytes"))), "{dropped:?}");
    assert!(entries(&s, &ua).iter().all(|l| l.disabled.is_none()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connections_move_to_the_faster_server() {
    let body = data(8 * 1024 * 1024, 53);
    let mut a = Srv::new(body.clone(), true);
    let mut b = mirror(body.clone(), true);
    // Per connection, the mirror moves a sixth of what the primary does. (Windows'
    // timers tick every ~15.6 ms: 4 and 16 ms could both come out as one tick there,
    // leaving no faster server. 24 ms keeps it at least twice as slow, and under the
    // 8x that parks a server.)
    a.delay_all = Some(Duration::from_millis(4));
    b.delay_all = Some(Duration::from_millis(24));
    let (a, b) = (Arc::new(a), Arc::new(b));
    let (ua, ub) = (start(a).await, start(b).await);
    let out = out_path("mirror-rebalance");
    // Every progress report: each network's (primary, mirror) connections.
    let splits = Arc::new(Mutex::new(Vec::<(usize, usize)>::new()));
    let (sp, pa, pb) = (splits.clone(), server_of(&ua), server_of(&ub));
    let events = Arc::new(Mutex::new(Vec::<dm_core::Event>::new()));
    let o = Options {
        connections_per_link: 4,
        // A fixed budget, so connections have to move rather than be added.
        extra_connections_per_mirror: 0,
        progress: Some(Arc::new(move |p: &dm_core::Progress| {
            for net in ["net-a", "net-b"] {
                let conns = |server: &str| {
                    p.links.iter().find(|l| l.name == net && l.server.as_deref() == Some(server)).map(|l| l.connections)
                };
                if let (Some(a), Some(b)) = (conns(&pa), conns(&pb)) {
                    sp.lock().unwrap().push((a, b));
                }
            }
        })),
        events: Some(Arc::new({
            let ev = events.clone();
            move |e: &dm_core::Event| ev.lock().unwrap().push(e.clone())
        })),
        ..with_mirrors(&[&ub])
    };

    dm_core::download(&ua, &out, &two_links(), o).await.unwrap();

    assert!(std::fs::read(&out).unwrap() == body);
    // Every logged move is backed by the speeds logged just before it on that network.
    let events = events.lock().unwrap().clone();
    let mut last_speeds = std::collections::HashMap::new();
    let (mut moves_to_fast, mut moves_away) = (0, 0);
    for e in &events {
        match e {
            dm_core::Event::Speeds { network, servers } => {
                last_speeds.insert(network.clone(), servers.clone());
            }
            dm_core::Event::ConnectionMoved { network, from, to } => {
                let speeds = &last_speeds[network];
                let of = |s: &str| speeds.iter().find(|x| x.server == s).unwrap().conn_bps;
                assert!(of(to) >= of(from) * 1.3, "move {from} -> {to} not backed by {speeds:?}");
                if *to == server_of(&ua) {
                    moves_to_fast += 1;
                } else {
                    moves_away += 1;
                }
            }
            dm_core::Event::Parked { network, server, to } => {
                let speeds = &last_speeds[network];
                let of = |s: &str| speeds.iter().find(|x| x.server == s).unwrap().conn_bps;
                assert!(of(to) >= of(server) * 8.0, "parking {server} not backed by {speeds:?}");
            }
            _ => {}
        }
    }
    assert!(!last_speeds.is_empty(), "each network's server speeds should be logged");
    // (When ramping happened to give the faster server most connections, nothing moves.)
    assert!(moves_to_fast >= moves_away, "{moves_away} moves away from the faster server, {moves_to_fast} to it");
    let splits = splits.lock().unwrap().clone();
    assert!(splits.iter().all(|(a, b)| a + b <= 4), "over budget: {splits:?}");
    // Skip the start (both servers ramping up), then the faster one should hold most of
    // the budget most of the time.
    let later = &splits[splits.len() / 4..];
    let ahead = later.iter().filter(|(a, b)| a > b).count();
    assert!(
        ahead * 10 >= later.len() * 6,
        "the faster server should hold most connections: ahead in {ahead} of {} reports: {splits:?}\nmoves: {moves_to_fast} to it, {moves_away} away; speeds: {:?}",
        later.len(),
        events.iter().filter(|e| matches!(e, dm_core::Event::Speeds { .. })).collect::<Vec<_>>()
    );
}

/// Collects the engine's events.
fn event_log() -> (Arc<Mutex<Vec<dm_core::Event>>>, dm_core::EventFn) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let l2 = log.clone();
    (log, Arc::new(move |e: &dm_core::Event| l2.lock().unwrap().push(e.clone())))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn far_slower_mirror_is_parked() {
    // Big enough that the fast server is still busy for many rebalancing windows
    // after the slow one has sent its first data (those first windows aren't judged).
    let body = data(64 * 1024 * 1024, 54);
    let (mut a, mut b) = (Srv::new(body.clone(), true), mirror(body.clone(), true));
    // The primary at ~26 Mbit/s a connection (~5 s for the file), the mirror at ~0.5.
    // The engine counts a slow server's bytes in bursts, so in a window where the
    // mirror shows at all it reads ~1-1.6 Mbit/s however slow it is: the primary has to
    // be well over 8 times that (the parking ratio). Paced, so that Windows' timer
    // (~15.6 ms ticks) doesn't hold it to ~8 Mbit/s, as it did on CI.
    (a.paced, b.paced) = (true, true);
    a.delay_all = Some(Duration::from_millis(5));
    b.delay_all = Some(Duration::from_millis(250));
    let (a, b) = (Arc::new(a), Arc::new(b));
    let (ua, ub) = (start(a).await, start(b.clone()).await);
    let out = out_path("mirror-park");
    let (log, events) = event_log();
    let o = Options { connections_per_link: 3, events: Some(events), ..with_mirrors(&[&ub]) };

    let s = dm_core::download(&ua, &out, &two_links(), o).await.unwrap();

    assert!(std::fs::read(&out).unwrap() == body);
    let log = log.lock().unwrap().clone();
    let parked: Vec<&String> =
        log.iter().filter_map(|e| if let dm_core::Event::Parked { network, .. } = e { Some(network) } else { None }).collect();
    assert_eq!(parked.len(), 2, "the slow mirror should be parked on both networks: {log:?}");
    assert!(!log.iter().any(|e| matches!(e, dm_core::Event::Unparked { .. })), "{log:?}");
    let slow = entries(&s, &ub);
    assert!(slow.iter().all(|l| l.parked && l.connections == 0 && l.disabled.is_none()), "{slow:?}");
    // The primary got the whole budget.
    assert!(entries(&s, &ua).iter().all(|l| l.connections == 3), "{:?}", s.links);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parked_mirror_takes_over_when_the_fast_server_fails() {
    // Big enough for many half-second windows in which to judge the mirror (24 MiB
    // was done in ~1.5 s on an idle CI runner, before any window judged it).
    let body = data(64 * 1024 * 1024, 55);
    let (mut a, mut b) = (Srv::new(body.clone(), true), mirror(body.clone(), true));
    // As in far_slower_mirror_is_parked: the primary paced at ~26 Mbit/s a connection,
    // the mirror at ~0.5 while the primary lives (it reads ~1-1.6 when it shows at all:
    // the engine counts its bytes in bursts). Unpaced, Windows' timer held the primary
    // to ~8 Mbit/s on CI, only ~7x the mirror, and it was never parked.
    (a.paced, b.paced) = (true, true);
    a.delay_all = Some(Duration::from_millis(5));
    b.delay_ms_now.store(250, SeqCst);
    let (a, b) = (Arc::new(a), Arc::new(b));
    let (ua, ub) = (start(a.clone()).await, start(b.clone()).await);
    let out = out_path("mirror-unpark");
    let (log, record) = event_log();
    // The fast server dies as soon as the mirror is parked, whenever that is: a fixed
    // byte budget raced the parking, and on a slow machine the mirror carried enough
    // before being parked that the fast server finished without reaching its budget.
    // Once back, the mirror speeds up so that it finishes the file in seconds (sooner,
    // it could finish it on the other network before this one took it back).
    let events: dm_core::EventFn = Arc::new(move |e: &dm_core::Event| {
        match e {
            dm_core::Event::Parked { .. } => a.byte_budget.store(a.served.load(SeqCst), SeqCst),
            dm_core::Event::Unparked { .. } => b.delay_ms_now.store(2, SeqCst),
            _ => {}
        }
        record(e);
    });
    let o = Options { connections_per_link: 3, extra_connections_per_mirror: 0, events: Some(events), ..with_mirrors(&[&ub]) };

    // Without unparking the download would wait forever on the parked mirror.
    let s = tokio::time::timeout(Duration::from_secs(60), dm_core::download(&ua, &out, &two_links(), o))
        .await
        .unwrap_or_else(|_| panic!("stalled: the parked mirror never came back: {:?}", log.lock().unwrap()))
        .unwrap();

    assert!(std::fs::read(&out).unwrap() == body);
    let log = log.lock().unwrap().clone();
    let count = |f: fn(&dm_core::Event) -> bool| log.iter().filter(|e| f(e)).count();
    assert!(count(|e| matches!(e, dm_core::Event::Parked { .. })) >= 1, "{log:?}");
    assert!(count(|e| matches!(e, dm_core::Event::Unparked { .. })) >= 1, "the parked mirror must come back: {log:?}");
    assert!(entries(&s, &ua).iter().all(|l| l.disabled.is_some()), "{:?}", s.links);
}

/// A parked mirror is measured again once the fast server slows down a lot, without
/// it failing: before, it waited for every other server on its network to fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parked_mirror_is_measured_again_when_the_fast_server_slows_down() {
    let body = data(64 * 1024 * 1024, 57);
    let (mut a, mut b) = (Srv::new(body.clone(), true), mirror(body.clone(), true));
    // As in far_slower_mirror_is_parked: the primary at ~26 Mbit/s a connection, the
    // mirror at ~0.5 (it reads ~1-1.6 in the windows it shows in), both paced.
    (a.paced, b.paced) = (true, true);
    a.delay_ms_now.store(5, SeqCst);
    b.delay_ms_now.store(250, SeqCst);
    let (a, b) = (Arc::new(a), Arc::new(b));
    let (ua, ub) = (start(a.clone()).await, start(b.clone()).await);
    let out = out_path("mirror-remeasure");
    let (log, record) = event_log();
    // Once the mirror is parked, the primary slows to ~0.13 Mbit/s a connection (and
    // stays up), and the mirror becomes fast: only measuring it again finds that out.
    let events: dm_core::EventFn = Arc::new(move |e: &dm_core::Event| {
        if let dm_core::Event::Parked { .. } = e {
            a.delay_ms_now.store(1000, SeqCst);
            b.delay_ms_now.store(2, SeqCst);
        }
        record(e);
    });
    let o = Options { connections_per_link: 3, extra_connections_per_mirror: 0, events: Some(events), ..with_mirrors(&[&ub]) };

    // Left parked, the mirror would leave the file to the slowed primary: ~10 minutes.
    let s = tokio::time::timeout(Duration::from_secs(60), dm_core::download(&ua, &out, &two_links(), o))
        .await
        .unwrap_or_else(|_| panic!("stalled: the parked mirror was never measured again: {:?}", log.lock().unwrap()))
        .unwrap();

    assert!(std::fs::read(&out).unwrap() == body);
    let log = log.lock().unwrap().clone();
    assert!(log.iter().any(|e| matches!(e, dm_core::Event::Parked { .. })), "{log:?}");
    let slowed: Vec<(f64, f64)> = log
        .iter()
        .filter_map(|e| match e {
            dm_core::Event::Unparked { why: dm_core::Unpark::Slowed { parked_at, fastest }, .. } => {
                Some((*parked_at, *fastest))
            }
            _ => None,
        })
        .collect();
    assert!(!slowed.is_empty(), "measured again because the primary slowed: {log:?}");
    assert!(slowed.iter().all(|&(at, fastest)| at > 0.0 && fastest < at * 2.0), "{slowed:?}");
    assert!(
        !log.iter().any(|e| matches!(e, dm_core::Event::Unparked { why: dm_core::Unpark::Alone, .. })),
        "the primary never failed: {log:?}"
    );
    assert!(entries(&s, &ua).iter().all(|l| l.disabled.is_none()), "{:?}", s.links);
    // The mirror, once back, brought most of the file.
    let mirror_bytes: u64 = entries(&s, &ub).iter().map(|l| l.bytes).sum();
    assert!(mirror_bytes > body.len() as u64 / 2, "the mirror brought {mirror_bytes}: {:?}", s.links);
}

/// A server still waiting for its first data looks slow but hasn't started: on the
/// phone one lost a connection 2.6 s in and then turned out to be the faster server.
/// Here the mirror's first data arrives just before the end of a rebalancing window, so
/// in that window it moved ~20x less per connection than the primary: judged on it, the
/// mirror would be parked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn server_waiting_for_its_first_data_is_not_judged() {
    let body = data(6 * 1024 * 1024, 56);
    let mut a = Srv::new(body.clone(), true);
    let mut b = mirror(body.clone(), true);
    // The same speed per connection, but the mirror's first answer comes late. 16 ms
    // a piece: Windows' timer turns a 4 ms sleep into ~15.6 ms, Linux's doesn't, and
    // at 4 ms the primary could finish before the mirror ever answered.
    a.delay_all = Some(Duration::from_millis(16));
    b.delay_all = Some(Duration::from_millis(16));
    *b.first_header_delay.lock().unwrap() = Some(Duration::from_millis(1180));
    let (a, b) = (Arc::new(a), Arc::new(b));
    let (ua, ub) = (start(a).await, start(b.clone()).await);
    let out = out_path("mirror-first-byte");
    let (log, events) = event_log();
    // One network and a fixed budget, which the primary fills while the mirror waits.
    // Windows of 400 ms (2 x ramp_interval).
    let lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let o = Options {
        connections_per_link: 4,
        extra_connections_per_mirror: 0,
        ramp_interval: Duration::from_millis(200),
        events: Some(events),
        ..with_mirrors(&[&ub])
    };

    let s = dm_core::download(&ua, &out, &[Link::new("net", lo)], o).await.unwrap();

    assert!(std::fs::read(&out).unwrap() == body);
    let log = log.lock().unwrap().clone();
    let mirror = server_of(&ub);
    let parked = log.iter().filter(|e| matches!(e, dm_core::Event::Parked { server, .. } if *server == mirror));
    assert_eq!(parked.count(), 0, "the mirror is as fast once started: {log:?}");
    assert!(entries(&s, &ub).iter().all(|l| !l.parked && l.started), "{:?}", s.links);
    assert!(b.served.load(SeqCst) >= 512 * 1024, "the mirror should carry a real share");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropped_mirror_gives_its_connection_back() {
    let body = data(3 * 1024 * 1024, 51);
    let mut a = Srv::new(body.clone(), true);
    a.delay_all = Some(Duration::from_millis(4));
    let (a, b) = (Arc::new(a), Arc::new(mirror(data(1024 * 1024, 52), true)));
    let (ua, ub) = (start(a).await, start(b).await);
    let out = out_path("mirror-budget");
    // Two connections per network: one per server to start, so the primary can only get
    // a second one once the wrong mirror is dropped and frees its share.
    let o = Options { connections_per_link: 2, extra_connections_per_mirror: 0, ..with_mirrors(&[&ub]) };

    let s = dm_core::download(&ua, &out, &two_links(), o).await.unwrap();

    assert!(std::fs::read(&out).unwrap() == body);
    assert!(entries(&s, &ub).iter().all(|l| l.disabled.is_some()));
    let primary = entries(&s, &ua);
    assert!(primary.iter().any(|l| l.connections == 2), "the freed connection should be used: {primary:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mirror_without_the_file_is_dropped() {
    let body = data(2 * 1024 * 1024, 43);
    let mut a = Srv::new(body.clone(), true);
    a.delay_all = Some(Duration::from_millis(2));
    let a = Arc::new(a);
    let ua = start(a).await;
    let ub = start(Arc::new(mirror(body.clone(), true))).await.replace("file.bin", "missing.bin");
    let out = out_path("mirror-404");

    let s = dm_core::download(&ua, &out, &two_links(), with_mirrors(&[&ub])).await.unwrap();

    assert!(std::fs::read(&out).unwrap() == body);
    let dropped = entries(&s, &ub);
    assert!(dropped.iter().all(|l| l.disabled.as_deref().is_some_and(|r| r.contains("404"))), "{dropped:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mirror_without_ranges_is_dropped() {
    let body = data(2 * 1024 * 1024, 44);
    let mut a = Srv::new(body.clone(), true);
    a.delay_all = Some(Duration::from_millis(2));
    let (a, b) = (Arc::new(a), Arc::new(mirror(body.clone(), false)));
    let (ua, ub) = (start(a).await, start(b).await);
    let out = out_path("mirror-norange");

    let s = dm_core::download(&ua, &out, &two_links(), with_mirrors(&[&ub])).await.unwrap();

    assert!(std::fs::read(&out).unwrap() == body);
    assert!(s.ranged, "the primary supports ranges: still a multi-network download");
    let dropped = entries(&s, &ub);
    assert!(dropped.iter().all(|l| l.disabled.as_deref().is_some_and(|r| r.contains("ranges"))), "{dropped:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn primary_changing_restarts_and_drops_stale_mirror() {
    let v1 = data(3 * 1024 * 1024, 47);
    let v2 = data(3 * 1024 * 1024 + 77, 48);
    let mut a = Srv::new(v1.clone(), true);
    a.next = Some((3, v2.clone()));
    a.delay_all = Some(Duration::from_millis(2));
    let mut b = mirror(v1, true); // still has the old version
    b.delay_all = Some(Duration::from_millis(2));
    let (a, b) = (Arc::new(a), Arc::new(b));
    let (ua, ub) = (start(a.clone()).await, start(b).await);
    let out = out_path("mirror-changed");

    let s = dm_core::download(&ua, &out, &two_links(), with_mirrors(&[&ub])).await.unwrap();

    assert!(a.requests.load(SeqCst) > 3, "the file should have changed mid-download");
    assert!(std::fs::read(&out).unwrap() == v2, "must be entirely the new version, never a mix");
    let dropped = entries(&s, &ub);
    assert!(dropped.iter().all(|l| l.disabled.is_some()), "the stale mirror must be dropped: {dropped:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn primary_without_ranges_still_defines_the_file() {
    let body = data(2 * 1024 * 1024, 49);
    let a = Arc::new(Srv::new(body.clone(), false));
    let ub = start(Arc::new(mirror(data(2 * 1024 * 1024 + 9, 50), true))).await;
    let ua = start(a).await;
    let out = out_path("mirror-primary-norange");

    let s = dm_core::download(&ua, &out, &two_links(), with_mirrors(&[&ub])).await.unwrap();

    assert!(std::fs::read(&out).unwrap() == body, "must be the primary's file, not the mirror's");
    assert!(!s.ranged);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unreachable_primary_falls_back_to_mirror() {
    let body = data(2 * 1024 * 1024, 45);
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let ua = format!("http://{closed}/file.bin"); // nothing listens there any more
    let ub = start(Arc::new(mirror(body.clone(), true))).await;
    let out = out_path("mirror-primary-down");

    let s = dm_core::download(&ua, &out, &two_links(), with_mirrors(&[&ub])).await.unwrap();

    assert!(std::fs::read(&out).unwrap() == body);
    assert!(entries(&s, &ua).iter().all(|l| l.bytes == 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resumes_from_mirror_when_primary_is_down() {
    let body = data(4 * 1024 * 1024, 46);
    let (a, b) = (Arc::new(Srv::new(body.clone(), true)), Arc::new(mirror(body.clone(), true)));
    // Together they serve 3 MiB of 4, then every request fails.
    a.byte_budget.store(1536 * 1024, SeqCst);
    b.byte_budget.store(1536 * 1024, SeqCst);
    let (ua, ub) = (start(a.clone()).await, start(b.clone()).await);
    let out = out_path("mirror-resume");

    let first = dm_core::download(&ua, &out, &two_links(), with_mirrors(&[&ub])).await;
    assert!(matches!(first, Err(Error::AllLinksFailed(_))), "got {first:?}");
    let journal = std::fs::read_to_string(out.with_extension("bin.dm.json")).unwrap();
    assert!(journal.contains("mirror-v1"), "the journal should know the mirror's version: {journal}");

    // The primary stays down (500); only the mirror answers, with its own version.
    b.byte_budget.store(u64::MAX, SeqCst);
    b.served.store(0, SeqCst);
    let s = dm_core::download(&ua, &out, &two_links(), with_mirrors(&[&ub])).await.unwrap();

    assert!(std::fs::read(&out).unwrap() == body);
    assert!(s.resumed_bytes >= 1024 * 1024, "should resume, resumed {}", s.resumed_bytes);
    assert!(b.served.load(SeqCst) <= body.len() as u64 - s.resumed_bytes + 1024 * 1024, "re-fetched resumed data");
}
/// Linux and macOS pin connections to an interface by name (SO_BINDTODEVICE,
/// IP_BOUND_IF). This runs as an ordinary user in CI, so it also shows the pinning
/// needs no special permission there.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn links_pinned_to_an_interface_by_name() {
    let lo = if cfg!(target_os = "macos") { "lo0" } else { "lo" };
    let body = data(2 * 1024 * 1024, 9);
    let srv = Arc::new(Srv::new(body.clone(), true));
    let url = start(srv.clone()).await;
    let out = out_path("pinned");
    let links = vec![Link::new("loopback", IpAddr::V4(Ipv4Addr::LOCALHOST)).on_device(lo)];

    dm_core::download(&url, &out, &links, opts()).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), body);

    // Pinned to an interface that can't reach the server, it must fail rather than
    // quietly use another route.
    let none = vec![Link::new("nowhere", IpAddr::V4(Ipv4Addr::UNSPECIFIED)).on_device("dm-no-such-if0")];
    let o = Options { max_retries: 0, ..opts() };
    let r = tokio::time::timeout(Duration::from_secs(60), dm_core::download(&url, &out_path("pinned-nowhere"), &none, o)).await;
    assert!(!matches!(r, Ok(Ok(_))), "a download pinned to a missing interface must not succeed");
}

/// The chunk timeline (`Options::events`): every chunk of a download on two networks is
/// asked for, begun and done exactly once in it, on the connection that asked for it,
/// and what each network finished adds up to the file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_timeline_accounts_for_every_chunk() {
    use dm_core::Event;
    let body = data(6 * 1024 * 1024 + 4321, 31);
    let slow = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
    let mut srv = Srv::new(body.clone(), true);
    srv.delay_all = Some(Duration::from_millis(16));
    srv.slow = Some((slow, Duration::from_millis(48)));
    srv.paced = true;
    let srv = Arc::new(srv);
    let url = start(srv.clone()).await;
    let links = vec![Link::new("fast", IpAddr::V4(Ipv4Addr::LOCALHOST)), Link::new("slow", slow)];
    let (log, events) = event_log();
    let o = Options { events: Some(events), ..opts() };
    let cs = o.chunk_size;

    let s = dm_core::download(&url, &out_path("timeline"), &links, o).await.unwrap();

    let log = log.lock().unwrap().clone();
    let n = body.len().div_ceil(cs as usize);
    let mut done = vec![0; n];
    let mut by_net: std::collections::HashMap<String, u64> = Default::default();
    // Per connection: the chunks it asked for and hasn't settled, and its last time.
    let mut asked: std::collections::HashMap<usize, Vec<usize>> = Default::default();
    let mut started: std::collections::HashSet<(usize, usize)> = Default::default();
    let mut last_at: std::collections::HashMap<usize, Duration> = Default::default();
    let mut tick = |w: usize, at: Duration| {
        let prev = last_at.insert(w, at).unwrap_or_default();
        assert!(at >= prev, "connection {w}'s times went back: {prev:?} then {at:?}");
    };
    for e in &log {
        match e {
            Event::Asked { at, worker, first, last, .. } => {
                tick(*worker, *at);
                asked.entry(*worker).or_default().extend(*first..=*last);
            }
            Event::ChunkStarted { at, worker, chunk, .. } => {
                tick(*worker, *at);
                assert!(asked.get(worker).is_some_and(|a| a.contains(chunk)), "chunk {chunk} begun on {worker} unasked");
                started.insert((*worker, *chunk));
            }
            Event::ChunkDone { at, network, worker, chunk, .. } => {
                tick(*worker, *at);
                assert!(started.contains(&(*worker, *chunk)), "chunk {chunk} done on {worker} without a start");
                done[*chunk] += 1;
                let len = (body.len() as u64 - *chunk as u64 * cs).min(cs);
                *by_net.entry(network.clone()).or_default() += len;
            }
            Event::ChunkLeft { at, worker, .. } | Event::SteppedAside { at, worker, .. } => tick(*worker, *at),
            _ => {}
        }
    }
    assert!(done.iter().all(|&d| d == 1), "chunks done other than once: {done:?}");
    assert_eq!(by_net.values().sum::<u64>(), body.len() as u64);
    for l in &s.links {
        let finished = by_net.get(&l.name).copied().unwrap_or(0);
        assert!(finished <= l.bytes, "{} finished {finished} bytes but received {}", l.name, l.bytes);
    }
    assert!(by_net.len() == 2, "both networks should finish chunks: {by_net:?}");
    let ending = dm_core::timeline::ending(&log).unwrap();
    assert_eq!(ending.networks.iter().map(|n| n.chunks).sum::<usize>(), n);
    assert!(log.iter().all(|e| !matches!(e, Event::Asked { .. }) || dm_core::timeline::csv_line(e).is_some()));
}

/// The real case behind this (phone ~150 Mbit/s over 4 connections, Wi-Fi ~6 Mbit/s per
/// connection, 1 MiB chunks): the phone sat idle for the last ~1 s while Wi-Fi brought
/// the last chunk. Scaled down here, the phone metered (so it makes no endgame copies)
/// and answering after 200 ms. The chunk timeline showed two causes: one burst of data
/// made Wi-Fi, which had stepped aside, look ~3× faster for a moment, and the step-aside
/// rule counted Wi-Fi's own requests as work the phone had to clear. Either way Wi-Fi
/// took one of the last chunks and the phone waited 0.8–1.3 s for it, in about half the
/// runs. Wi-Fi may still take a chunk it will finish with the phone's last.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_much_slower_network_leaves_the_last_chunks_alone() {
    let body = data(10 * 1024 * 1024, 32);
    let phone = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let wifi = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
    // Three downloads, as either cause showed in about half the runs.
    let mut endings = Vec::new();
    for round in 0..3 {
        let mut srv = Srv::new(body.clone(), true);
        // ~1 MB/s per connection, and ~6× slower over Wi-Fi: a chunk takes it ~1.5 s.
        srv.delay_all = Some(Duration::from_millis(16));
        srv.slow = Some((wifi, Duration::from_millis(96)));
        srv.header_delay = Some((phone, Duration::from_millis(200)));
        srv.paced = true;
        let srv = Arc::new(srv);
        let url = start(srv.clone()).await;
        let links = vec![Link::new("phone", phone).metered(true), Link::new("wifi", wifi)];
        let (log, events) = event_log();
        // A ramp tick longer than the phone's answer, as for real (1 s against 200 ms),
        // so it gets its four connections.
        let o = Options {
            events: Some(events),
            connections_per_link: 4,
            ramp_interval: Duration::from_millis(400),
            ..opts()
        };

        let out = out_path(&format!("slow-leaves-the-end-{round}"));
        dm_core::download(&url, &out, &links, o).await.unwrap();

        assert!(std::fs::read(&out).unwrap() == body);
        let ending = dm_core::timeline::ending(&log.lock().unwrap()).unwrap();
        endings.push(ending);
    }
    for (round, e) in endings.iter().enumerate() {
        let phone = e.networks.iter().find(|n| n.network == "phone").unwrap();
        assert!(
            phone.idle < Duration::from_millis(400),
            "round {round}: the phone waited {:?} for Wi-Fi at the end:\n{e}",
            phone.idle
        );
    }
}
