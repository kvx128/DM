//! Proxies: downloads through an HTTP proxy and a SOCKS5 proxy, both asking for a
//! login. Each network's connection to the proxy still goes out on that network (the
//! proxies see both 127.0.0.1 and 127.0.0.2), a network without a proxy goes direct,
//! and a wrong password says so instead of looking like a network failure.

use axum::{
    Router,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::Response,
    routing::get,
};
use base64::Engine as _;
use bytes::Bytes;
use dm_core::{Error, Link, Options};
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const USER: &str = "dm user";
/// Characters that mean something in a URL, to check they are sent as they are.
const PASS: &str = "p@ss:w/rd%1";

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

async fn origin(data: Bytes) -> SocketAddr {
    let app = Router::new().route("/file.bin", get(serve)).with_state(data);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// What a test proxy saw: where its clients' connections came from, and how many
/// bytes it passed back to them.
#[derive(Default)]
struct Seen {
    from: Mutex<BTreeSet<IpAddr>>,
    bytes: AtomicU64,
}

impl Seen {
    fn from(&self) -> Vec<IpAddr> {
        self.from.lock().unwrap().iter().copied().collect()
    }
}

/// Pass bytes both ways until either side closes, counting what goes to the client.
async fn relay(client: TcpStream, upstream: TcpStream, seen: Arc<Seen>) {
    let (mut cr, mut cw) = client.into_split();
    let (mut ur, mut uw) = upstream.into_split();
    let up = async move {
        let _ = tokio::io::copy(&mut cr, &mut uw).await;
        let _ = uw.shutdown().await;
    };
    let down = async move {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match ur.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    seen.bytes.fetch_add(n as u64, SeqCst);
                    if cw.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = cw.shutdown().await;
    };
    tokio::join!(up, down);
}

/// An HTTP proxy: CONNECT tunnels, and plain requests in absolute form (passed on as
/// they are: the server accepts that form). It wants `Proxy-Authorization` with the
/// test's user and password.
async fn http_proxy() -> (String, Arc<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Seen::default());
    let s = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut c, peer)) = listener.accept().await else { return };
            s.from.lock().unwrap().insert(peer.ip());
            let s = s.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut b = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if c.read(&mut b).await.unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(b[0]);
                }
                let text = String::from_utf8_lossy(&head).to_string();
                let mut words = text.split_whitespace();
                let (method, target) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
                let want = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{USER}:{PASS}")));
                let authed = text.lines().any(|l| {
                    l.split_once(':').is_some_and(|(k, v)| k.eq_ignore_ascii_case("proxy-authorization") && v.trim() == want)
                });
                if !authed {
                    let _ = c
                        .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"test\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                }
                if method == "CONNECT" {
                    let Ok(up) = TcpStream::connect(target).await else { return };
                    let _ = c.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await;
                    relay(c, up, s).await;
                } else {
                    let host = target.strip_prefix("http://").and_then(|t| t.split('/').next()).unwrap_or("");
                    let Ok(mut up) = TcpStream::connect(host).await else { return };
                    if up.write_all(&head).await.is_err() {
                        return;
                    }
                    relay(c, up, s).await;
                }
            });
        }
    });
    (format!("http://{}:{}@{addr}", enc(USER), enc(PASS)), seen)
}

/// A SOCKS5 proxy that wants the test's user name and password (RFC 1929).
async fn socks_proxy() -> (String, Arc<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Seen::default());
    let s = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut c, peer)) = listener.accept().await else { return };
            s.from.lock().unwrap().insert(peer.ip());
            let s = s.clone();
            tokio::spawn(async move {
                let r: std::io::Result<()> = async {
                    let mut h = [0u8; 2];
                    c.read_exact(&mut h).await?;
                    let mut methods = vec![0u8; h[1] as usize];
                    c.read_exact(&mut methods).await?;
                    if !methods.contains(&2) {
                        c.write_all(&[5, 0xff]).await?;
                        return Ok(());
                    }
                    c.write_all(&[5, 2]).await?;
                    let mut v = [0u8; 2];
                    c.read_exact(&mut v).await?;
                    let mut user = vec![0u8; v[1] as usize];
                    c.read_exact(&mut user).await?;
                    let mut pl = [0u8; 1];
                    c.read_exact(&mut pl).await?;
                    let mut pass = vec![0u8; pl[0] as usize];
                    c.read_exact(&mut pass).await?;
                    if user != USER.as_bytes() || pass != PASS.as_bytes() {
                        c.write_all(&[1, 1]).await?;
                        return Ok(());
                    }
                    c.write_all(&[1, 0]).await?;
                    let mut req = [0u8; 4];
                    c.read_exact(&mut req).await?;
                    let host = match req[3] {
                        1 => {
                            let mut a = [0u8; 4];
                            c.read_exact(&mut a).await?;
                            Ipv4Addr::from(a).to_string()
                        }
                        3 => {
                            let mut l = [0u8; 1];
                            c.read_exact(&mut l).await?;
                            let mut name = vec![0u8; l[0] as usize];
                            c.read_exact(&mut name).await?;
                            String::from_utf8_lossy(&name).to_string()
                        }
                        _ => return Ok(()),
                    };
                    let mut port = [0u8; 2];
                    c.read_exact(&mut port).await?;
                    let up = TcpStream::connect((host.as_str(), u16::from_be_bytes(port))).await?;
                    c.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
                    relay(c, up, s).await;
                    Ok(())
                }
                .await;
                let _ = r;
            });
        }
    });
    (format!("socks5h://{}:{}@{addr}", enc(USER), enc(PASS)), seen)
}

/// Percent-encode a URL's user name or password.
fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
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

fn opts() -> Options {
    Options {
        chunk_size: 256 * 1024,
        connections_per_link: 2,
        retry_delay: Duration::from_millis(10),
        ramp_interval: Duration::from_millis(20),
        ..Options::default()
    }
}

const LO: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const LO2: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
const MIB: usize = 1024 * 1024;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn both_networks_download_through_an_http_proxy_and_a_socks5_proxy() {
    let body = data(8 * MIB);
    let o = origin(body.clone()).await;
    let url = format!("http://{o}/file.bin");
    for (kind, (proxy, seen)) in [("http", http_proxy().await), ("socks5", socks_proxy().await)] {
        let out = out_path(&format!("proxy-{kind}"));
        let links = [Link::new("net-a", LO).via_proxy(&proxy), Link::new("net-b", LO2).via_proxy(&proxy)];
        let s = dm_core::download(&url, &out, &links, opts()).await.unwrap_or_else(|e| panic!("{kind}: {e}"));
        assert_eq!(std::fs::read(&out).unwrap(), body, "{kind}");
        let per: Vec<u64> = s.links.iter().map(|l| l.bytes).collect();
        println!("{kind}: per network {per:?}; proxy saw {:?}, passed on {} bytes", seen.from(), seen.bytes.load(SeqCst));
        assert_eq!(seen.from(), vec![LO, LO2], "{kind}: each network reaches the proxy over itself");
        assert!(seen.bytes.load(SeqCst) >= body.len() as u64, "{kind}: everything came through the proxy");
    }
}

#[test]
fn proxies_on_this_computer_are_told_apart() {
    for p in ["socks5h://127.0.0.1:9050", "http://localhost:8080", "http://u:p@[::1]:3128", "socks5://127.1.2.3:1"] {
        assert!(dm_core::proxy_on_this_computer(p), "{p}");
    }
    for p in ["http://10.0.0.1:3128", "socks5h://proxy.example.com:1080", "http://[2001:db8::1]:80", "not a url"] {
        assert!(!dm_core::proxy_on_this_computer(p), "{p}");
    }
}

/// A proxy on this computer, used from a real network's link (whose address can't
/// reach 127.0.0.1 when pinned). Only local traffic: the file comes from 127.0.0.1.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_proxy_on_this_computer_is_reached_from_a_real_network() {
    let Some(real) = dm_core::discover().into_iter().filter(|l| l.usable).find_map(|l| l.link()) else {
        println!("skipped: no usable network");
        return;
    };
    let body = data(2 * MIB);
    let o = origin(body.clone()).await;
    let (proxy, seen) = socks_proxy().await;
    let out = out_path("proxy-local");
    let name = real.name.clone();
    dm_core::download(&format!("http://{o}/file.bin"), &out, &[real.via_proxy(&proxy)], opts())
        .await
        .unwrap_or_else(|e| panic!("over {name}: {e}"));
    assert_eq!(std::fs::read(&out).unwrap(), body);
    assert!(seen.bytes.load(SeqCst) >= body.len() as u64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_without_the_proxy_goes_direct() {
    let body = data(4 * MIB);
    let o = origin(body.clone()).await;
    let (proxy, seen) = socks_proxy().await;
    let out = out_path("proxy-one");
    let links = [Link::new("net-a", LO).via_proxy(&proxy), Link::new("net-b", LO2)];
    let s = dm_core::download(&format!("http://{o}/file.bin"), &out, &links, opts()).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), body);
    let per: Vec<u64> = s.links.iter().map(|l| l.bytes).collect();
    println!("per network {per:?}; proxy saw {:?}", seen.from());
    assert_eq!(seen.from(), vec![LO]);
    // What net-a fetched came through the proxy; net-b's didn't.
    let via = seen.bytes.load(SeqCst);
    assert!(via >= per[0], "{via}");
    if per[1] > 64 * 1024 {
        assert!(via < body.len() as u64, "{via}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wrong_password_is_reported_as_such() {
    let o = origin(data(MIB)).await;
    let (http, _) = http_proxy().await;
    let (socks, _) = socks_proxy().await;
    let wrong = |p: &str| p.replace(&enc(PASS), "nope");
    for (what, proxy, url) in [
        ("http proxy, http site", wrong(&http), format!("http://{o}/file.bin")),
        ("http proxy, https site (tunnel)", wrong(&http), format!("https://127.0.0.1:{}/file.bin", o.port())),
        ("socks5 proxy", wrong(&socks), format!("http://{o}/file.bin")),
    ] {
        let out = out_path(&format!("proxy-wrong-{}", what.len()));
        let links = [Link::new("net-a", LO).via_proxy(&proxy)];
        let r = dm_core::download(&url, &out, &links, opts()).await;
        let e = r.err().unwrap_or_else(|| panic!("{what}: downloaded"));
        println!("{what}: {e}");
        assert!(matches!(e, Error::ProxyLogin), "{what}: {e}");
        assert!(!e.to_string().contains("nope"), "{what}: the password must not show");
    }
}
