//! Remote control tests: which commands it answers, who it lets in, and a whole session
//! over HTTP on this computer.

use super::*;
use crate::manager::{Discover, REMOTE_PORT};
use dm_core::{LinkInfo, Options};
use std::path::{Path as FsPath, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::runtime::Handle;

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dm-remote-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn link(name: &str, description: &str, ip: [u8; 4]) -> LinkInfo {
    LinkInfo {
        name: name.into(),
        device: String::new(),
        description: Some(description.into()),
        index: 1,
        kind: "Ethernet".into(),
        ipv4: Some(Ipv4Addr::from(ip)),
        gateway: None,
        speed_bps: None,
        usable: true,
        reason: None,
        metered: None,
        ipv6: None,
    }
}

/// Wi-Fi at 192.168.1.5, and a phone tethered over USB at 192.168.42.129.
fn home() -> Discover {
    Arc::new(|| {
        vec![
            link("Wi-Fi", "Intel(R) Wi-Fi 6 AX201 160MHz", [192, 168, 1, 5]),
            link("Ethernet 2", "Remote NDIS based Internet Sharing Device", [192, 168, 42, 129]),
        ]
    })
}

fn manager(d: &FsPath, discover: Discover) -> Q {
    Manager::new(Handle::current(), discover, Some(d.join("state.json")), d.to_path_buf(), Options::default())
}

fn sa(ip: [u8; 4], port: u16) -> SocketAddr {
    SocketAddr::from((ip, port))
}

/// Every command the page calls is either answered or listed as the window's own, never
/// both; and each answered one is a command of the window's.
#[test]
fn the_page_calls_only_commands_remote_control_knows() {
    let page = include_str!("../../ui/app.js");
    let called: std::collections::BTreeSet<&str> =
        page.split("call(\"").skip(1).filter_map(|s| s.split_once('"').map(|(name, _)| name)).collect();
    assert!(called.len() > 50, "found the page's calls");
    let app = include_str!("../app.rs");
    let window: Vec<&str> = app
        .split_once("generate_handler![")
        .and_then(|(_, rest)| rest.split_once(']'))
        .expect("the window's commands")
        .0
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    for c in &called {
        assert!(COMMANDS.contains(c) != DESKTOP_ONLY.contains(c), "{c}: answered or the window's own, one of them");
    }
    for c in COMMANDS {
        assert!(window.contains(c), "{c} is a command of the window's");
        assert!(!DESKTOP_ONLY.contains(c), "{c} isn't answered");
    }
    for c in &window {
        assert!(COMMANDS.contains(c) || DESKTOP_ONLY.contains(c), "{c}: say whether remote control answers it");
    }
    for c in ["open_file", "reveal", "quit_app", "power_now", "set_remote", "set_autostart"] {
        assert!(!COMMANDS.contains(&c), "{c} never remotely");
    }
}

/// The page served remotely is the window's, so one id used twice would break both.
#[test]
fn the_page_has_no_id_twice() {
    let mut seen = std::collections::BTreeSet::new();
    for id in INDEX.split(" id=\"").skip(1).filter_map(|s| s.split_once('"').map(|(id, _)| id)) {
        assert!(seen.insert(id), "id {id} is used twice");
    }
    assert!(seen.len() > 100);
}

#[test]
fn names_it_answers_to() {
    let names = vec!["mypc".to_string(), "mypc.local".to_string()];
    for ok in ["127.0.0.1:8765", "192.168.1.5:8765", "192.168.1.5", "[::1]:8765", "[::1]", "localhost:8765", "LOCALHOST", "mypc:8765", "MyPC.local:8765", "mypc.local."] {
        assert!(host_ok(ok, &names), "{ok}");
    }
    for bad in ["", "evil.example:8765", "mypc.evil.example:8765", "localhost.evil.example", "[evil]:80", "[::1]x", "1.2.3.4.evil.example"] {
        assert!(!host_ok(bad, &names), "{bad}");
    }
}

#[test]
fn private_peers() {
    for ok in [[127, 0, 0, 1], [10, 1, 2, 3], [172, 16, 0, 9], [192, 168, 1, 9], [169, 254, 3, 4]] {
        assert!(crate::manager::private_peer(IpAddr::from(ok)), "{ok:?}");
    }
    for bad in [[8, 8, 8, 8], [100, 64, 1, 1], [172, 32, 0, 1], [192, 169, 0, 1]] {
        assert!(!crate::manager::private_peer(IpAddr::from(bad)), "{bad:?}");
    }
    assert!(crate::manager::private_peer("::1".parse().unwrap()));
    assert!(crate::manager::private_peer("::ffff:192.168.1.9".parse().unwrap()));
    assert!(!crate::manager::private_peer("fd00::1".parse().unwrap()), "IPv6 peers: only this computer");
    assert!(!crate::manager::private_peer("2001:db8::1".parse().unwrap()));
}

/// This computer always; other devices only when allowed, from private addresses, over a
/// network that isn't a phone's and has data left.
#[tokio::test]
async fn who_may_connect() {
    let d = dir("who");
    let q = manager(&d, home());
    q.set_remote(true, REMOTE_PORT, false, Some("a long password".into())).unwrap();
    let p = REMOTE_PORT;
    assert!(q.remote_allowed(sa([127, 0, 0, 1], p), sa([127, 0, 0, 1], 50000)));
    assert!(q.remote_allowed("[::1]:8765".parse().unwrap(), "[::1]:50000".parse().unwrap()));
    assert!(!q.remote_allowed(sa([192, 168, 1, 5], p), sa([192, 168, 1, 9], 50000)), "only this computer");

    q.set_remote(true, REMOTE_PORT, true, None).unwrap();
    assert!(q.remote_allowed(sa([192, 168, 1, 5], p), sa([192, 168, 1, 9], 50000)), "a device on the Wi-Fi");
    assert!(q.remote_allowed("[::ffff:192.168.1.5]:8765".parse().unwrap(), "[::ffff:192.168.1.9]:50000".parse().unwrap()));
    assert!(!q.remote_allowed(sa([192, 168, 1, 5], p), sa([8, 8, 8, 8], 50000)), "not from the internet");
    assert!(!q.remote_allowed(sa([192, 168, 42, 129], p), sa([192, 168, 42, 1], 50000)), "not over the phone's network");
    assert!(!q.remote_allowed(sa([10, 9, 9, 9], p), sa([10, 9, 9, 1], 50000)), "not over a network dm doesn't know");
    assert!(!q.remote_allowed(sa([127, 0, 0, 1], p), sa([192, 168, 1, 9], 50000)), "a loopback address with a peer elsewhere");

    // A network at its data cap is left alone too.
    q.set_cap("Wi-Fi", Some((1 << 40, crate::caps::Period::Day))).unwrap();
    assert!(q.remote_allowed(sa([192, 168, 1, 5], p), sa([192, 168, 1, 9], 50000)), "under its cap");
    // (Less than a chunk left counts as reached.)
    q.set_cap("Wi-Fi", Some((1, crate::caps::Period::Day))).unwrap();
    assert!(!q.remote_allowed(sa([192, 168, 1, 5], p), sa([192, 168, 1, 9], 50000)), "at its cap");

    let v = q.remote_view();
    assert_eq!(v.addresses, [format!("http://127.0.0.1:{p}/")], "no address on a capped or phone network");
    q.set_cap("Wi-Fi", None).unwrap();
    assert_eq!(q.remote_view().addresses, [format!("http://127.0.0.1:{p}/"), format!("http://192.168.1.5:{p}/")]);
}

/// A Wi-Fi network the system says is metered (a phone's hotspot) is no way in for
/// other devices, as a tethered phone isn't.
#[tokio::test]
async fn nobody_connects_over_a_metered_network() {
    let d = dir("who-metered");
    let nets: Discover = Arc::new(|| {
        vec![
            link("Wi-Fi", "Intel(R) Wi-Fi 6 AX201 160MHz", [192, 168, 1, 5]),
            LinkInfo { metered: Some(true), ..link("Wi-Fi 2", "Intel(R) Wi-Fi 6 AX201 160MHz", [192, 168, 43, 7]) },
        ]
    });
    let q = manager(&d, nets);
    q.set_remote(true, REMOTE_PORT, true, Some("a long password".into())).unwrap();
    let p = REMOTE_PORT;
    assert!(q.remote_allowed(sa([192, 168, 1, 5], p), sa([192, 168, 1, 9], 50000)));
    assert!(!q.remote_allowed(sa([192, 168, 43, 7], p), sa([192, 168, 43, 1], 50000)), "not over the metered one");
    assert_eq!(q.remote_view().addresses, [format!("http://127.0.0.1:{p}/"), format!("http://192.168.1.5:{p}/")]);
}

#[tokio::test]
async fn settings_are_checked_and_kept() {
    let d = dir("settings");
    let q = manager(&d, home());
    assert!(q.remote_bind().borrow().is_none(), "off at first");
    assert!(q.set_remote(true, REMOTE_PORT, false, None).unwrap_err().contains("password"));
    assert!(q.set_remote(true, REMOTE_PORT, false, Some("short".into())).unwrap_err().contains("at least"));
    assert!(q.set_remote(true, 80, false, Some("a long password".into())).is_err());
    q.set_remote(true, 9123, true, Some("a long password".into())).unwrap();
    assert_eq!(*q.remote_bind().borrow(), Some(Bind { port: 9123, others: true }));
    let saved = std::fs::read_to_string(d.join("state.json")).unwrap();
    assert!(!saved.contains("a long password"), "only a verifier is kept");
    drop(q);

    let q = manager(&d, home());
    assert_eq!(*q.remote_bind().borrow(), Some(Bind { port: 9123, others: true }), "kept across a restart");
    assert!(q.remote_login("a long password").is_ok(), "the password still works after a restart");
    q.set_remote(false, 9123, true, None).unwrap();
    assert!(q.remote_bind().borrow().is_none());
    assert_eq!(q.remote_login("a long password"), Err(crate::manager::LoginError::Off));
}

/// A request over HTTP/1.1 to 127.0.0.1: the status, the headers (lower case) and the body.
async fn http(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Option<(u16, String, String)> {
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.ok()?;
    let mut req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        req.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    s.write_all(req.as_bytes()).await.ok()?;
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.ok()?;
    let out = String::from_utf8_lossy(&out).to_string();
    let (head, body) = out.split_once("\r\n\r\n")?;
    let code = head.split(' ').nth(1)?.parse().ok()?;
    Some((code, head.to_lowercase(), body.to_string()))
}

const JSON: (&str, &str) = ("Content-Type", "application/json");

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

async fn login(port: u16, password: &str) -> (u16, String) {
    let body = serde_json::to_string(&json!({ "password": password })).unwrap();
    let (code, _, body) = http(port, "POST", "/api/login", &[JSON], &body).await.expect("an answer");
    (code, serde_json::from_str::<Value>(&body).ok().and_then(|v| v["token"].as_str().map(String::from)).unwrap_or_default())
}

async fn wait_until(what: &str, mut cond: impl AsyncFnMut() -> bool) {
    let t = Instant::now();
    while !cond().await {
        assert!(t.elapsed() < Duration::from_secs(15), "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remote_session() {
    let d = dir("session");
    let q = manager(&d, home());
    let port = free_port();
    q.set_remote(true, port, false, Some("correct horse".into())).unwrap();
    tokio::spawn(run(q.clone()));
    wait_until("listening", async || http(port, "GET", "/", &[], "").await.is_some()).await;
    assert_eq!(q.remote_view().error, None);

    // The page: the window's own, told it is remote, with the browser kept on a short leash.
    let (code, head, page) = http(port, "GET", "/", &[], "").await.unwrap();
    assert_eq!(code, 200);
    assert!(page.contains(&format!("<head>\n  {REMOTE_MARK}")), "marked remote in the page itself");
    assert!(head.contains("content-security-policy: default-src 'self'") && head.contains("x-frame-options: deny"));
    assert_eq!(http(port, "GET", "/app.js", &[], "").await.unwrap().2, APP_JS);
    // In dm's language, even before signing in; and with its catalogues.
    assert!(page.contains(&format!("<meta name=\"dm-lang\" content=\"{}\">", q.lang())), "told the language");
    assert_eq!(http(port, "GET", "/i18n.js", &[], "").await.unwrap().2, I18N_JS);
    for l in crate::i18n::LANGUAGES {
        assert_eq!(http(port, "GET", &format!("/i18n/{}.js", l.code), &[], "").await.unwrap().2, l.catalogue);
    }
    for none in ["/i18n/xx.js", "/i18n/en.js", "/i18n/de", "/i18n/"] {
        assert_eq!(http(port, "GET", none, &[], "").await.unwrap().0, 404, "{none}");
    }

    // Nothing without logging in.
    assert_eq!(http(port, "POST", "/api/state", &[], "").await.unwrap().0, 401);
    assert_eq!(http(port, "POST", "/api/state", &[("Authorization", "Bearer made-up")], "").await.unwrap().0, 401);
    // A wrong password, then even the right one has to wait a moment.
    assert_eq!(login(port, "wrong horse").await.0, 401);
    assert_eq!(login(port, "correct horse").await.0, 429);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let (code, token) = login(port, "correct horse").await;
    assert_eq!(code, 200);
    let auth = format!("Bearer {token}");
    let auth = ("Authorization", auth.as_str());

    let (code, _, body) = http(port, "POST", "/api/state", &[auth], "").await.unwrap();
    assert_eq!(code, 200);
    let view: Value = serde_json::from_str(&body).unwrap();
    assert!(view["jobs"].is_array() && view["remote"]["on"] == json!(true));

    // Commands, with their arguments as the window sends them.
    let (code, _, body) = http(port, "POST", "/api/set_folder", &[auth, JSON], r#"{"folder":null,"byCategory":true}"#).await.unwrap();
    assert_eq!((code, body.as_str()), (200, "null"));
    assert!(q.view().by_category, "done");
    let (code, _, body) = http(port, "POST", "/api/add", &[auth, JSON], r#"{"download":{"url":"not a link"}}"#).await.unwrap();
    assert_eq!(code, 400, "{body}");
    assert!(body.contains("error"));
    assert_eq!(http(port, "POST", "/api/pause", &[auth, JSON], r#"{"nope":1}"#).await.unwrap().0, 400);
    assert_eq!(http(port, "POST", "/api/pause", &[auth, JSON], "{").await.unwrap().0, 400);
    // The window's own commands aren't there.
    for c in DESKTOP_ONLY {
        assert_eq!(http(port, "POST", &format!("/api/{c}"), &[auth, JSON], r#"{"id":1,"on":true}"#).await.unwrap().0, 404, "{c}");
    }

    // Only by this computer's names, and only from dm's own page.
    assert_eq!(http(port, "POST", "/api/state", &[auth, ("Host", "evil.example")], "").await.unwrap().0, 403);
    assert_eq!(http(port, "POST", "/api/state", &[auth, ("Origin", "http://evil.example")], "").await.unwrap().0, 403);
    let origin = format!("http://127.0.0.1:{port}");
    assert_eq!(http(port, "POST", "/api/state", &[auth, ("Origin", &origin)], "").await.unwrap().0, 200);
    assert_eq!(http(port, "POST", "/api/state", &[auth, ("Host", "localhost")], "").await.unwrap().0, 200);

    // Logging out ends the login; a new password ends all of them.
    let (_, other) = login(port, "correct horse").await;
    assert_eq!(http(port, "POST", "/api/logout", &[auth], "").await.unwrap().0, 204);
    assert_eq!(http(port, "POST", "/api/state", &[auth], "").await.unwrap().0, 401);
    let other = format!("Bearer {other}");
    assert_eq!(http(port, "POST", "/api/state", &[("Authorization", &other)], "").await.unwrap().0, 200);
    q.set_remote(true, port, false, Some("battery staple".into())).unwrap();
    assert_eq!(http(port, "POST", "/api/state", &[("Authorization", &other)], "").await.unwrap().0, 401);

    // Another port: the old one closes. Off: nothing listens.
    let port2 = free_port();
    q.set_remote(true, port2, false, None).unwrap();
    wait_until("the new port", async || http(port2, "GET", "/", &[], "").await.is_some()).await;
    wait_until("the old port closed", async || http(port, "GET", "/", &[], "").await.is_none()).await;
    q.set_remote(false, port2, false, None).unwrap();
    wait_until("closed", async || http(port2, "GET", "/", &[], "").await.is_none()).await;
}

/// One request on a connection kept open, as a browser keeps one for a page: the status,
/// or None if dm closed the connection.
async fn on_open(s: &mut tokio::net::TcpStream, port: u16, path: &str, token: &str) -> Option<u16> {
    let req = format!("POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\n\r\n");
    s.write_all(req.as_bytes()).await.ok()?;
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        s.read_exact(&mut b).await.ok()?;
        head.push(b[0]);
    }
    let head = String::from_utf8_lossy(&head).to_lowercase();
    let len: usize = head.lines().find_map(|l| l.strip_prefix("content-length:")).map_or(0, |v| v.trim().parse().unwrap());
    let mut body = vec![0; len];
    s.read_exact(&mut body).await.ok()?;
    head.split(' ').nth(1)?.parse().ok()
}

/// A page left open elsewhere holds a connection open. When remote control moves to another
/// port (or stops taking other devices), that connection is closed (axum closes idle ones
/// when the server stops) or its next request is refused, and its login is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_connection_kept_open_is_refused_after_a_change() {
    let d = dir("kept");
    let q = manager(&d, home());
    let port = free_port();
    q.set_remote(true, port, false, Some("correct horse".into())).unwrap();
    tokio::spawn(run(q.clone()));
    wait_until("listening", async || http(port, "GET", "/", &[], "").await.is_some()).await;
    let (_, token) = login(port, "correct horse").await;
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    assert_eq!(on_open(&mut s, port, "/api/state", &token).await, Some(200));
    assert_eq!(on_open(&mut s, port, "/api/state", &token).await, Some(200), "the same connection again");

    let port2 = free_port();
    q.set_remote(true, port2, false, None).unwrap();
    let after = on_open(&mut s, port, "/api/state", &token).await;
    assert!(matches!(after, None | Some(403)), "refused on the old connection: {after:?}");
    wait_until("the new port", async || http(port2, "GET", "/", &[], "").await.is_some()).await;
    let auth = format!("Bearer {token}");
    assert_eq!(http(port2, "POST", "/api/state", &[("Authorization", &auth)], "").await.unwrap().0, 401, "logged out");
}

/// A port already taken: Settings says so, and another port can be chosen.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_taken_port_is_reported() {
    let d = dir("taken");
    let q = manager(&d, home());
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = held.local_addr().unwrap().port();
    q.set_remote(true, port, false, Some("correct horse".into())).unwrap();
    tokio::spawn(run(q.clone()));
    wait_until("the error", async || q.remote_view().error.is_some()).await;
    assert!(q.remote_view().error.unwrap().contains(&port.to_string()));
    drop(held);
    let port2 = free_port();
    q.set_remote(true, port2, false, None).unwrap();
    wait_until("listening", async || http(port2, "GET", "/", &[], "").await.is_some()).await;
    assert_eq!(q.remote_view().error, None);
}

/// Serves an empty queue for five minutes, to look at the page in a browser:
/// `cargo test -p dm-app --lib a_page_to_look_at -- --ignored` (port in DM_REMOTE_PORT,
/// 8799 if unset; the password is "look at me").
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn a_page_to_look_at() {
    let port = std::env::var("DM_REMOTE_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(8799);
    let d = dir("look");
    let q = manager(&d, home());
    q.set_remote(true, port, false, Some("look at me".into())).unwrap();
    tokio::spawn(run(q.clone()));
    tokio::time::sleep(Duration::from_secs(300)).await;
}
