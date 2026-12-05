//! `fetch`: a small file (a feed, a .torrent) read whole over one network, with a cap
//! on its size whether or not the server says the size first.

use axum::{Router, body::Body, http::StatusCode, response::Response, routing::get};
use dm_core::{Error, Link, TorrentFile, fetch, fetch_torrent};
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
