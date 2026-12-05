//! `fetch`: a small file (a feed, a .torrent) read whole over one network, with a cap
//! on its size whether or not the server says the size first.

use axum::{Router, body::Body, http::StatusCode, response::Response, routing::get};
use dm_core::{Error, Link, TorrentFile, fetch, fetch_torrent, on_this_computer};
use std::net::Ipv4Addr;

const MAGNET: &str = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=x";

async fn site() -> String {
    let app = Router::new()
        .route("/small", get(|| async { "hello feed" }))
        // Says its size: refused before it is read.
        .route("/big", get(|| async { vec![7u8; 4096] }))
        // Doesn't (streamed): refused once more than the cap has come.
        .route(
            "/stream",
            get(|| async {
                let parts = futures_util::stream::iter((0..8).map(|_| Ok::<_, std::io::Error>(vec![1u8; 1024])));
                Response::builder().body(Body::from_stream(parts)).unwrap()
            }),
        )
        .route("/gone", get(|| async { StatusCode::NOT_FOUND }))
        .route("/moved", get(|| async { Response::builder().status(302).header("location", "/small").body(Body::empty()).unwrap() }))
        // Off this computer (TEST-NET-1: never reached, the redirect is refused first).
        .route("/away", get(|| async { Response::builder().status(302).header("location", "http://192.0.2.1/x").body(Body::empty()).unwrap() }))
        .route(
            "/magnet",
            get(|| async { Response::builder().status(302).header("location", MAGNET).body(Body::empty()).unwrap() }),
        );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
async fn fetch_reads_small_files_and_refuses_large_ones() {
    dm_core::install_tls();
    let base = site().await;
    let link = Link::new("net-a", Ipv4Addr::LOCALHOST.into());
    assert_eq!(fetch(&format!("{base}/small"), &link, 2048).await.unwrap(), b"hello feed");
    for path in ["big", "stream"] {
        match fetch(&format!("{base}/{path}"), &link, 2048).await {
            Err(Error::Protocol(m)) => assert_eq!(m, "larger than 2 KiB", "{path}"),
            r => panic!("{path}: {:?}", r.map(|b| b.len())),
        }
    }
    assert_eq!(fetch(&format!("{base}/stream"), &link, 8192).await.unwrap().len(), 8192);
    assert!(matches!(fetch(&format!("{base}/gone"), &link, 2048).await, Err(Error::Status(404))));
}

/// A .torrent link that redirects to a magnet link gives the magnet link; other
/// redirects are followed.
#[tokio::test]
async fn a_torrent_link_may_redirect_to_a_magnet_link() {
    dm_core::install_tls();
    let base = site().await;
    let link = Link::new("net-a", Ipv4Addr::LOCALHOST.into());
    assert_eq!(fetch_torrent(&format!("{base}/magnet"), &link, 2048).await.unwrap(), TorrentFile::Magnet(MAGNET.into()));
    assert_eq!(fetch_torrent(&format!("{base}/moved"), &link, 2048).await.unwrap(), TorrentFile::Bytes(b"hello feed".to_vec()));
    assert!(fetch(&format!("{base}/magnet"), &link, 2048).await.is_err(), "plain fetch can't follow it");
}

#[test]
fn addresses_on_this_computer() {
    for u in ["http://localhost:9117/api", "http://127.0.0.1/x", "https://127.8.9.10:1/", "http://[::1]:9696/"] {
        assert!(on_this_computer(u), "{u}");
    }
    for u in ["http://10.0.0.5/x", "https://example.org/", "http://localhost.example.org/", "magnet:?xt=urn:btih:00", "not a url"] {
        assert!(!on_this_computer(u), "{u}");
    }
}

/// A server on this computer may not send a fetch elsewhere: that would go out on
/// whatever route the system picks, not the link's network.
#[tokio::test]
async fn a_local_server_cant_redirect_a_fetch_off_this_computer() {
    dm_core::install_tls();
    let base = site().await;
    let link = Link::new("net-a", Ipv4Addr::LOCALHOST.into());
    let e = fetch(&format!("{base}/away"), &link, 2048).await.unwrap_err().to_string();
    assert!(e.contains("redirected off this computer"), "{e}");
}

/// On a real network (local traffic only): an address on this computer is reached
/// though the link is pinned to the network (a pinned connection can't reach it).
/// `cargo test -p dm-core --test fetch -- --ignored`
#[tokio::test]
#[ignore]
async fn a_server_on_this_computer_is_reached_from_a_real_network() {
    dm_core::install_tls();
    let base = site().await;
    let n = dm_core::discover().into_iter().find(|n| n.usable && n.ipv4.is_some_and(|ip| !ip.is_loopback())).expect("a network");
    let link = n.link().expect("its link");
    println!("over {} ({})", n.name, link.local_ip);
    assert_eq!(fetch(&format!("{base}/small"), &link, 2048).await.unwrap(), b"hello feed");
    let local = base.replace("127.0.0.1", "localhost");
    assert_eq!(fetch(&format!("{local}/small"), &link, 2048).await.unwrap(), b"hello feed");
}
