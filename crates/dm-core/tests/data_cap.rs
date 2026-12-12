//! Data caps: a network with a [`Budget`] stops bringing data in the moment the budget
//! runs out; the download carries on over the other networks, and a network already
//! out is never used. Links bound to 127.0.0.1 and 127.0.0.2 stand in for two networks.

use axum::{
    Router,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::Response,
    routing::get,
};
use bytes::Bytes;
use dm_core::{Budget, DATA_CAP_REACHED, Link, Options};
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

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
    (0..len).map(|i| (i * 13 % 251) as u8).collect::<Vec<u8>>().into()
}

fn out_path(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dm-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("out.bin")
}

const CONNS: usize = 2;

fn opts(budgets: Vec<(String, Arc<Budget>)>) -> Options {
    Options {
        chunk_size: 256 * 1024,
        connections_per_link: CONNS,
        max_retries: 1,
        retry_delay: Duration::from_millis(10),
        ramp_interval: Duration::from_millis(20),
        budgets,
        ..Options::default()
    }
}

const LO: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const LO2: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
const MIB: u64 = 1024 * 1024;

/// What a cap may be overshot by: the read that crossed it, on each connection.
fn slack() -> u64 {
    CONNS as u64 * 512 * 1024
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_capped_network_stops_at_its_cap_and_the_download_finishes_over_another() {
    // Big enough that the capped network surely reaches its cap before the other one
    // finishes alone (with 8 MiB, a macOS runner once gave the phone only 512 KiB).
    let body = data(32 * MIB as usize);
    let url = start(body.clone()).await;
    let out = out_path("cap-split");
    let cap = Arc::new(Budget::new(MIB, 0));

    let links = [Link::new("phone", LO), Link::new("wifi", LO2)];
    let sum = dm_core::download(&url, &out, &links, opts(vec![("phone".into(), cap.clone())])).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), body);

    let phone = sum.links.iter().find(|l| l.name == "phone").unwrap();
    println!("phone brought {} bytes, budget spent {} of {}", phone.bytes, cap.spent(), cap.limit());
    assert_eq!(cap.spent(), phone.bytes, "every byte the phone brought is charged to its cap");
    assert!(phone.bytes > 0, "the phone should have been used up to its cap");
    assert!(phone.bytes <= MIB + slack(), "phone went {} bytes over its cap", phone.bytes.saturating_sub(MIB));
    assert_eq!(phone.disabled.as_deref(), Some(DATA_CAP_REACHED));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_already_out_of_data_is_not_used_at_all() {
    let body = data(2 * MIB as usize);
    let url = start(body.clone()).await;
    let out = out_path("cap-out");
    let cap = Arc::new(Budget::new(MIB, MIB));

    let links = [Link::new("phone", LO), Link::new("wifi", LO2)];
    let sum = dm_core::download(&url, &out, &links, opts(vec![("phone".into(), cap.clone())])).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), body);
    let phone = sum.links.iter().find(|l| l.name == "phone").unwrap();
    assert_eq!(phone.bytes, 0, "not even a first request on a network that is out of data");
    assert_eq!(cap.spent(), MIB);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_only_capped_networks_the_download_stops_and_says_why() {
    let body = data(4 * MIB as usize);
    let url = start(body.clone()).await;
    let out = out_path("cap-only");
    let cap = Arc::new(Budget::new(MIB, 0));

    let e = dm_core::download(&url, &out, &[Link::new("phone", LO)], opts(vec![("phone".into(), cap.clone())]))
        .await
        .unwrap_err();
    assert!(e.to_string().contains(DATA_CAP_REACHED), "{e}");
    println!("spent {} of {}", cap.spent(), cap.limit());
    assert!(cap.spent() <= MIB + slack(), "went {} bytes over the cap", cap.spent().saturating_sub(MIB));

    // Out already: fails at once, without a request.
    let e = dm_core::download(&url, &out, &[Link::new("phone", LO)], opts(vec![("phone".into(), cap.clone())]))
        .await
        .unwrap_err();
    assert!(e.to_string().contains(DATA_CAP_REACHED), "{e}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_running_together_share_one_cap() {
    let body = data(6 * MIB as usize);
    let url = start(body.clone()).await;
    let cap = Arc::new(Budget::new(2 * MIB, 0));
    let links = [Link::new("phone", LO), Link::new("wifi", LO2)];
    let (a, b) = (out_path("cap-share-a"), out_path("cap-share-b"));

    let (ra, rb) = tokio::join!(
        dm_core::download(&url, &a, &links, opts(vec![("phone".into(), cap.clone())])),
        dm_core::download(&url, &b, &links, opts(vec![("phone".into(), cap.clone())])),
    );
    let (ra, rb) = (ra.unwrap(), rb.unwrap());
    assert_eq!(std::fs::read(&a).unwrap(), body);
    assert_eq!(std::fs::read(&b).unwrap(), body);
    let phone = |s: &dm_core::Summary| s.links.iter().find(|l| l.name == "phone").unwrap().bytes;
    let both = phone(&ra) + phone(&rb);
    println!("phone brought {both} bytes over both downloads, cap {}", cap.limit());
    assert_eq!(cap.spent(), both);
    assert!(both <= 2 * MIB + 2 * slack(), "went {} bytes over the shared cap", both.saturating_sub(2 * MIB));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_overhead_charged_with_the_data_is_left_room_for() {
    // The carrier counts more than the file data (headers, acknowledgements): with the
    // overhead set, requests are sized so data and overhead together end at the cap,
    // instead of running into it and being cut off.
    let body = data(16 * MIB as usize);
    let url = start(body.clone()).await;
    let out = out_path("cap-overhead");
    // After 2 MiB (8 chunks) of data, 300 KiB is left: room for another 256 KiB chunk
    // by the limit alone, but not with its overhead.
    let cap = Arc::new(Budget::new(4 * MIB + 300 * 1024, 0));
    cap.set_overhead(1000); // twice the data: easy to tell apart

    let e = dm_core::download(&url, &out, &[Link::new("phone", LO)], opts(vec![("phone".into(), cap.clone())]))
        .await
        .unwrap_err();
    assert!(e.to_string().contains(DATA_CAP_REACHED), "{e}");
    println!("phone brought {} bytes, budget spent {} of {}", cap.data(), cap.spent(), cap.limit());
    assert_eq!(cap.spent(), 2 * cap.data(), "each byte is charged with its overhead");
    assert!(cap.spent() <= cap.limit(), "went {} bytes over the cap", cap.spent() - cap.limit());
    assert!(cap.data() >= 2 * MIB, "the phone should have been used up to its cap");
}
