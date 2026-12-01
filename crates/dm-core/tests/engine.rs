//! Engine tests against a local HTTP server. Two "links" both bound to 127.0.0.1 stand
//! in for two networks: that exercises the scheduler, work stealing, endgame, If-Range
//! and resume paths (real multi-network routing is covered by spikes/bind-test.ps1).

use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use bytes::Bytes;
use dm_core::{Error, Link, Options};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::*};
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
    fail_after: AtomicUsize,
    /// Clients from this address get each 16 KiB piece after this delay (a slow network).
    slow: Option<(IpAddr, Duration)>,
}

impl Srv {
    fn new(data: Bytes, ranges: bool) -> Self {
        Self {
            data: Mutex::new((data, "\"v1\"".into())),
            next: None,
            ranges,
            requests: AtomicUsize::new(0),
            served: AtomicU64::new(0),
            fail_after: AtomicUsize::new(usize::MAX),
            slow: None,
        }
    }
}

fn stream_body(s: Arc<Srv>, data: Bytes, delay: Option<Duration>) -> Body {
    let pieces: Vec<Bytes> = (0..data.len()).step_by(PIECE).map(|i| data.slice(i..(i + PIECE).min(data.len()))).collect();
    Body::from_stream(futures_util::stream::iter(pieces).then(move |p| {
        let s = s.clone();
        async move {
            if let Some(d) = delay {
                tokio::time::sleep(d).await;
            }
            s.served.fetch_add(p.len() as u64, SeqCst);
            Ok::<_, std::convert::Infallible>(p)
        }
    }))
}

async fn serve_file(
    State(s): State<Arc<Srv>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let delay = s.slow.filter(|(ip, _)| *ip == peer.ip()).map(|(_, d)| d);
    let n = s.requests.fetch_add(1, SeqCst) + 1;
    if n > s.fail_after.load(SeqCst) {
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
            .body(stream_body(s.clone(), body, delay))
            .unwrap();
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_LENGTH, len)
        .header(header::ETAG, etag)
        .body(stream_body(s.clone(), data, delay))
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
    srv.fail_after.store(6, SeqCst);
    let url = start(srv.clone()).await;
    let out = out_path("resume");

    let first = dm_core::download(&url, &out, &two_links(), opts()).await;
    assert!(matches!(first, Err(Error::AllLinksFailed(_))), "got {first:?}");
    assert!(out.with_extension("bin.dm.json").exists(), "journal should survive the failure");

    srv.fail_after.store(usize::MAX, SeqCst);
    srv.served.store(0, SeqCst);
    let s = dm_core::download(&url, &out, &two_links(), opts()).await.unwrap();

    assert!(std::fs::read(&out).unwrap() == body);
    assert!(s.resumed_bytes > 0, "should resume some bytes");
    // Measure what the client actually read, not what the server pushed (a cancelled
    // response still fills loopback socket buffers). It must be clearly less than a full
    // re-download. Not tighter than that: when a stolen run cuts a connection, the read
    // that crossed the cut is wasted, and loopback reads are large blocks.
    let received: u64 = s.links.iter().map(|l| l.bytes).sum();
    let missing = body.len() as u64 - s.resumed_bytes;
    assert!(
        received < body.len() as u64 - s.resumed_bytes / 2,
        "second run read {received} bytes for {missing} missing (resumed {})",
        s.resumed_bytes
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn file_changing_mid_download_restarts_cleanly() {
    let v1 = data(3 * 1024 * 1024, 5);
    let v2 = data(3 * 1024 * 1024 + 77, 6);
    let mut srv = Srv::new(v1, true);
    srv.next = Some((3, v2.clone()));
    let srv = Arc::new(srv);
    let url = start(srv.clone()).await;
    let out = out_path("changed");

    dm_core::download(&url, &out, &two_links(), opts()).await.unwrap();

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
/// with a single request, and several connections need far fewer requests than chunks.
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

    let srv = Arc::new(Srv::new(body.clone(), true));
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
