//! Speed limits: downloads keep to a [`RateLimit`], over every network together; two
//! downloads sharing one limit split it; a limit changed mid-download applies at once.
//! Links bound to 127.0.0.1 and 127.0.0.2 stand in for two networks.

use axum::{
    Router,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::Response,
    routing::get,
};
use bytes::Bytes;
use dm_core::{Link, Options, RateLimit};
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

async fn serve(State(data): State<Bytes>, headers: HeaderMap) -> Response {
    let len = data.len() as u64;
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes="))
        .and_then(|v| {
            let (a, b) = v.split_once('-')?;
            Some((a.parse::<u64>().ok()?, if b.is_empty() { len - 1 } else { b.parse::<u64>().ok()?.min(len - 1) }))
        });
    match range {
        Some((a, b)) if a < len => Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {a}-{b}/{len}"))
            .header(header::ETAG, "\"v1\"")
            .body(Body::from(data.slice(a as usize..=b as usize)))
            .unwrap(),
        _ => Response::builder().status(StatusCode::OK).body(Body::from(data.clone())).unwrap(),
    }
}

async fn start(data: Bytes) -> String {
    let app = Router::new().route("/file.bin", get(serve)).with_state(data);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/file.bin")
}

fn data(len: usize) -> Bytes {
    (0..len).map(|i| (i * 7 % 251) as u8).collect::<Vec<u8>>().into()
}

fn out_path(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dm-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("out.bin")
}

fn opts(limits: Vec<Arc<RateLimit>>) -> Options {
    Options {
        chunk_size: 256 * 1024,
        connections_per_link: 2,
        retry_delay: Duration::from_millis(10),
        ramp_interval: Duration::from_millis(20),
        limits,
        ..Options::default()
    }
}

const LO: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const LO2: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
const MIB: u64 = 1024 * 1024;

fn links() -> [Link; 2] {
    [Link::new("net-a", LO), Link::new("net-b", LO2)]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_keeps_to_its_limit_over_both_networks() {
    let body = data(3 * MIB as usize);
    let url = start(body.clone()).await;
    let out = out_path("limit-one");
    let limit = Arc::new(RateLimit::new(MIB));
    let t = Instant::now();
    let s = dm_core::download(&url, &out, &links(), opts(vec![limit])).await.unwrap();
    let secs = t.elapsed().as_secs_f64();
    assert_eq!(std::fs::read(&out).unwrap(), body);
    println!("3 MiB at 1 MiB/s took {secs:.2} s; per network: {:?}", s.links.iter().map(|l| l.bytes).collect::<Vec<_>>());
    // 3 MiB, less the first burst (64 KiB… 256 KiB), at 1 MiB/s: never faster. The
    // upper bound only catches a limiter that is far too slow: a busy CI machine's
    // timers wake late (a Windows runner once took 6.8 s for the 4 s below).
    assert!((2.6..7.0).contains(&secs), "took {secs} s");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_downloads_share_one_limit_and_a_change_applies_at_once() {
    let body = data(2 * MIB as usize);
    let url = start(body.clone()).await;
    let (a, b) = (out_path("limit-share-a"), out_path("limit-share-b"));
    let shared = Arc::new(RateLimit::new(MIB));
    let l = links();
    let t = Instant::now();
    let (ra, rb) = tokio::join!(
        dm_core::download(&url, &a, &l, opts(vec![shared.clone()])),
        dm_core::download(&url, &b, &l, opts(vec![shared.clone()])),
    );
    ra.unwrap();
    rb.unwrap();
    let secs = t.elapsed().as_secs_f64();
    println!("2 × 2 MiB sharing 1 MiB/s took {secs:.2} s");
    // About 4 s; see above for the upper bound.
    assert!((3.4..9.0).contains(&secs), "took {secs} s");
    assert_eq!(std::fs::read(&a).unwrap(), body);
    assert_eq!(std::fs::read(&b).unwrap(), body);

    // A tight limit, lifted a moment into the download: it finishes quickly from then.
    let c = out_path("limit-lifted");
    let tight = Arc::new(RateLimit::new(64 * 1024));
    let lift = tight.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        lift.set_rate(0);
    });
    let t = Instant::now();
    dm_core::download(&url, &c, &links(), opts(vec![tight])).await.unwrap();
    let secs = t.elapsed().as_secs_f64();
    println!("2 MiB with 64 KiB/s lifted after 0.5 s took {secs:.2} s");
    // At 64 KiB/s it would take half a minute; a connection may still sleep off what
    // it owed (at most about a second here).
    assert!(secs < 4.0, "took {secs} s");
    assert_eq!(std::fs::read(&c).unwrap(), body);
}
