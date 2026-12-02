//! Downloads caught in a browser carry its headers (cookies, referer, user agent).
//! They must reach the URL asked for, and nothing else: not mirrors, not another host
//! after a redirect. Links bound to 127.0.0.1 and 127.0.0.2 stand in for two networks.

use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use bytes::Bytes;
use dm_core::{Link, Options};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// (peer, Cookie, Referer, User-Agent) of one request.
type Seen = (IpAddr, Option<String>, Option<String>, Option<String>);

struct Srv {
    data: Bytes,
    /// Answer only requests carrying this cookie (403 otherwise).
    need_cookie: Option<String>,
    /// Requests from this address get 403 (a link tied to the browser's IP).
    forbid: Option<IpAddr>,
    /// Redirect every request here instead of serving.
    redirect: Option<String>,
    /// Every request seen.
    seen: Mutex<Vec<Seen>>,
}

fn srv(data: Bytes) -> Srv {
    Srv { data, need_cookie: None, forbid: None, redirect: None, seen: Mutex::new(Vec::new()) }
}

fn h(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
    headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_string)
}

async fn serve(State(s): State<Arc<Srv>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap) -> Response {
    let cookie = h(&headers, header::COOKIE);
    s.seen.lock().unwrap().push((
        peer.ip(),
        cookie.clone(),
        h(&headers, header::REFERER),
        h(&headers, header::USER_AGENT),
    ));
    if let Some(to) = &s.redirect {
        return Response::builder().status(StatusCode::FOUND).header(header::LOCATION, to).body(Body::empty()).unwrap();
    }
    if s.forbid == Some(peer.ip()) || s.need_cookie.as_ref().is_some_and(|c| cookie.as_deref() != Some(c)) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let len = s.data.len() as u64;
    let range = h(&headers, header::RANGE)
        .and_then(|v| v.strip_prefix("bytes=").map(str::to_string))
        .and_then(|v| {
            let (a, b) = v.split_once('-')?;
            Some((a.parse::<u64>().ok()?, if b.is_empty() { len - 1 } else { b.parse::<u64>().ok()?.min(len - 1) }))
        });
    match range {
        Some((a, b)) if a < len => Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {a}-{b}/{len}"))
            .header(header::ETAG, "\"v1\"")
            .body(Body::from(s.data.slice(a as usize..=b as usize)))
            .unwrap(),
        _ => Response::builder().status(StatusCode::OK).header(header::ETAG, "\"v1\"").body(Body::from(s.data.clone())).unwrap(),
    }
}

async fn start(s: Arc<Srv>) -> String {
    let app = Router::new().route("/file.bin", get(serve)).with_state(s);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap() });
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

fn browser() -> Vec<(String, String)> {
    vec![
        ("Cookie".into(), "session=abc123".into()),
        ("Referer".into(), "https://example.test/page".into()),
        ("User-Agent".into(), "TestBrowser/1.0".into()),
    ]
}

fn opts(headers: Vec<(String, String)>) -> Options {
    Options {
        chunk_size: 256 * 1024,
        connections_per_link: 2,
        max_retries: 1,
        retry_delay: Duration::from_millis(10),
        ramp_interval: Duration::from_millis(20),
        headers,
        ..Options::default()
    }
}

const LO: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const LO2: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn browser_headers_reach_the_url_but_never_a_mirror() {
    let body = data(3 * 1024 * 1024);
    let primary = Arc::new(Srv { need_cookie: Some("session=abc123".into()), ..srv(body.clone()) });
    let mirror = Arc::new(srv(body.clone()));
    let (url, murl) = (start(primary.clone()).await, start(mirror.clone()).await);
    let out = out_path("hdr-mirror");

    let o = Options { mirrors: vec![murl], ..opts(browser()) };
    dm_core::download(&url, &out, &[Link::new("a", LO)], o).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), body);

    let p = primary.seen.lock().unwrap();
    assert!(!p.is_empty());
    for (_, cookie, referer, ua) in p.iter() {
        assert_eq!(cookie.as_deref(), Some("session=abc123"));
        assert_eq!(referer.as_deref(), Some("https://example.test/page"));
        assert_eq!(ua.as_deref(), Some("TestBrowser/1.0"), "the browser's user agent replaces dm's");
    }
    let m = mirror.seen.lock().unwrap();
    assert!(!m.is_empty(), "the mirror should have been used");
    for (_, cookie, referer, ua) in m.iter() {
        assert_eq!((cookie, referer), (&None, &None), "a mirror must not get the browser's cookie or referer");
        assert!(ua.as_deref().is_some_and(|u| u.starts_with("dm/")), "a mirror gets dm's own user agent: {ua:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cookie_is_dropped_when_a_redirect_leaves_the_host() {
    let body = data(600 * 1024);
    let target = Arc::new(srv(body.clone()));
    let turl = start(target.clone()).await;
    // Another port is another origin, as far as cookies go.
    let first = Arc::new(Srv { redirect: Some(turl), ..srv(Bytes::new()) });
    let url = start(first.clone()).await;
    let out = out_path("hdr-redirect");

    dm_core::download(&url, &out, &[Link::new("a", LO)], opts(browser())).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), body);
    assert!(first.seen.lock().unwrap().iter().all(|r| r.1.as_deref() == Some("session=abc123")));
    let t = target.seen.lock().unwrap();
    assert!(!t.is_empty());
    assert!(t.iter().all(|r| r.1.is_none()), "the cookie must not follow a redirect to another host: {t:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_the_server_refuses_is_dropped_not_the_download() {
    // A signed link tied to the browser's address: the server refuses the other network.
    let body = data(3 * 1024 * 1024);
    let s = Arc::new(Srv { forbid: Some(LO2), ..srv(body.clone()) });
    let url = start(s.clone()).await;
    let out = out_path("hdr-403");

    let links = [Link::new("browser-net", LO), Link::new("other-net", LO2)];
    let sum = dm_core::download(&url, &out, &links, opts(browser())).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), body);
    let other = sum.links.iter().find(|l| l.name == "other-net").unwrap();
    assert_eq!(other.bytes, 0);
    assert!(other.disabled.is_some(), "the refused network should be dropped with a reason: {other:?}");
    assert!(s.seen.lock().unwrap().iter().any(|r| r.0 == LO2), "the other network should have been tried");
}
