//! FTP: replies read as RFC 959 says, and files fetched from an FTP server in this
//! process (with a SOCKS5 proxy, for proxied networks and Android's) over two networks
//! (connections bound to 127.0.0.1 and 127.0.0.2), with the server failing in the ways
//! real ones do: turning connections away, dropping a transfer, lacking EPSV or REST,
//! naming another address in PASV, changing the file between runs.

use super::*;
use crate::engine::{Budget, Progress};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicUsize, Ordering::*};
use std::sync::Mutex;
use std::path::PathBuf;
use tokio::net::TcpListener;

const LO: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const LO2: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));

// ---------------------------------------------------------------------------------------
// Pieces

#[test]
fn passive_mode_replies() {
    assert_eq!(epsv_port("Entering Extended Passive Mode (|||6446|)"), Some(6446));
    assert_eq!(epsv_port("Entering Extended Passive Mode (!!!6446!)"), Some(6446));
    assert_eq!(epsv_port("Entering Extended Passive Mode"), None);
    assert_eq!(pasv_port("Entering Passive Mode (192,168,1,2,19,137)."), Some(19 * 256 + 137));
    assert_eq!(pasv_port("Entering Passive Mode 10,0,0,1,4,1"), Some(1025));
    assert_eq!(pasv_port("Entering Passive Mode (10,0,0,1,4)"), None);
    assert_eq!(pasv_port("Entering Passive Mode (10,0,0,1,4,300)"), None);
}

#[test]
fn logins_and_paths_from_the_address() {
    let f = Ftp::new(&Url::parse("ftp://me:p%40ss%20w%3Ard@h.example:2121/pub/a%20b.iso;type=i").unwrap(), &[]).unwrap();
    assert_eq!((f.user.as_str(), f.pass.as_str()), ("me", "p@ss w:rd"));
    assert_eq!((f.host.as_str(), f.port, f.path.as_str()), ("h.example", 2121, "pub/a b.iso"));
    assert!(!f.name.contains("p%40ss") && f.name.contains("me@h.example"), "{}", f.name);
    // %2F: from the server's root, not the login's folder.
    assert_eq!(Ftp::new(&Url::parse("ftp://h/%2Fetc/x").unwrap(), &[]).unwrap().path, "/etc/x");
    let anon = Ftp::new(&Url::parse("ftp://h/x").unwrap(), &[]).unwrap();
    assert_eq!((anon.user.as_str(), anon.port), ("anonymous", 21));
    // A saved login comes as a Basic header ("u:p:q" → "u", "p:q").
    let h = [("Authorization".to_string(), "Basic dTpwOnE=".to_string())];
    let f = Ftp::new(&Url::parse("ftp://h/x").unwrap(), &h).unwrap();
    assert_eq!((f.user.as_str(), f.pass.as_str()), ("u", "p:q"));
    assert!(matches!(Ftp::new(&Url::parse("ftp://h/dir/").unwrap(), &[]), Err(Error::Unsupported(_))));
    assert!(Ftp::new(&Url::parse("ftp://h/a%0D%0ADELE%20b").unwrap(), &[]).is_err(), "no command smuggled in a name");
    assert_eq!(base64_decode("aGVsbG8gd29ybGQ="), Some(b"hello world".to_vec()));
    assert_eq!(base64_decode("a$b"), None);
}

// ---------------------------------------------------------------------------------------
// A server

struct FtpSrv {
    files: Mutex<HashMap<String, Vec<u8>>>,
    modified: Mutex<String>,
    /// A login it requires; anyone may log in without one.
    login: Option<(String, String)>,
    epsv: bool,
    rest: bool,
    /// The address PASV names (not the server's own).
    pasv_ip: &'static str,
    /// Sessions past this many are turned away with 421.
    max_sessions: usize,
    /// Bytes a second, per data connection.
    rate: Option<u64>,
    /// Close one data connection after this many bytes.
    drop_once_after: Mutex<Option<usize>>,
    sessions: AtomicUsize,
    peak: AtomicUsize,
    turned_away: AtomicUsize,
    log: Mutex<Vec<String>>,
    ctl_peers: Mutex<Vec<IpAddr>>,
    data_peers: Mutex<Vec<IpAddr>>,
    /// Where each transfer started.
    rests: Mutex<Vec<u64>>,
}

impl Default for FtpSrv {
    fn default() -> Self {
        Self {
            files: Default::default(),
            modified: Mutex::new("20261205120000".into()),
            login: None,
            epsv: true,
            rest: true,
            pasv_ip: "10,255,255,1",
            max_sessions: 100,
            rate: None,
            drop_once_after: Mutex::new(None),
            sessions: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            turned_away: AtomicUsize::new(0),
            log: Default::default(),
            ctl_peers: Default::default(),
            data_peers: Default::default(),
            rests: Default::default(),
        }
    }
}

impl FtpSrv {
    fn count(&self, cmd: &str) -> usize {
        self.log.lock().unwrap().iter().filter(|l| l.split(' ').next() == Some(cmd)).count()
    }
}

struct Session(Arc<FtpSrv>);

impl Drop for Session {
    fn drop(&mut self) {
        self.0.sessions.fetch_sub(1, AcqRel);
    }
}

async fn start(s: Arc<FtpSrv>) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (c, _) = l.accept().await.unwrap();
            tokio::spawn(session(s.clone(), c));
        }
    });
    port
}

async fn session(s: Arc<FtpSrv>, c: TcpStream) {
    s.ctl_peers.lock().unwrap().push(c.peer_addr().unwrap().ip());
    let n = s.sessions.fetch_add(1, AcqRel) + 1;
    let _g = Session(s.clone());
    let (r, mut w) = c.into_split();
    let mut r = BufReader::new(r);
    if n > s.max_sessions {
        s.turned_away.fetch_add(1, AcqRel);
        let _ = w.write_all(b"421 Too many connections from your address\r\n").await;
        return;
    }
    s.peak.fetch_max(n, AcqRel);
    // A multi-line greeting, as many servers send.
    let _ = w.write_all(b"220-Welcome\r\n220-to the test server\r\n220 Ready\r\n").await;
    let (mut user, mut authed, mut rest, mut pasv) = (String::new(), false, 0u64, None::<TcpListener>);
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        let line = line.trim_end();
        let (cmd, arg) = line.split_once(' ').unwrap_or((line, ""));
        let cmd = cmd.to_ascii_uppercase();
        s.log.lock().unwrap().push(if cmd == "PASS" { "PASS ***".into() } else { line.to_string() });
        let reply = match cmd.as_str() {
            "USER" => {
                user = arg.to_string();
                "331 Password, please".to_string()
            }
            "PASS" => match &s.login {
                Some((u, p)) if *u != user || p != arg => "530 Login incorrect.".into(),
                _ => {
                    authed = true;
                    "230 Logged in".into()
                }
            },
            "QUIT" => {
                let _ = w.write_all(b"221 Bye\r\n").await;
                return;
            }
            "NOOP" => "200 OK".into(),
            _ if !authed => "530 Please log in".into(),
            "TYPE" => "200 Type set".into(),
            "SIZE" => match s.files.lock().unwrap().get(arg) {
                Some(f) => format!("213 {}", f.len()),
                None => "550 No such file".into(),
            },
            "MDTM" if s.files.lock().unwrap().contains_key(arg) => format!("213 {}", s.modified.lock().unwrap()),
            "MDTM" => "550 No such file".into(),
            "REST" if !s.rest => "502 REST not implemented".into(),
            "REST" => {
                rest = arg.parse().unwrap();
                format!("350 Restarting at {rest}")
            }
            "EPSV" if !s.epsv => "500 Unknown command".into(),
            "EPSV" | "PASV" => {
                let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let p = l.local_addr().unwrap().port();
                pasv = Some(l);
                if cmd == "EPSV" {
                    format!("229 Entering Extended Passive Mode (|||{p}|)")
                } else {
                    format!("227 Entering Passive Mode ({},{},{})", s.pasv_ip, p >> 8, p & 255)
                }
            }
            "RETR" => {
                let file = s.files.lock().unwrap().get(arg).cloned();
                match (file, pasv.take()) {
                    (None, _) => "550 No such file".into(),
                    (Some(_), None) => "425 Use PASV first".into(),
                    (Some(f), Some(l)) => {
                        s.rests.lock().unwrap().push(rest);
                        let _ = w.write_all(b"150 Opening BINARY mode data connection\r\n").await;
                        let ok = send_file(&s, l, &f[(rest as usize).min(f.len())..]).await;
                        rest = 0;
                        if ok { "226 Transfer complete".into() } else { "426 Connection closed; transfer aborted".into() }
                    }
                }
            }
            _ => "502 Command not implemented".into(),
        };
        if w.write_all(format!("{reply}\r\n").as_bytes()).await.is_err() {
            return;
        }
    }
}

/// Send `data` on the next data connection; false if it was cut short.
async fn send_file(s: &FtpSrv, l: TcpListener, data: &[u8]) -> bool {
    let Ok(Ok((mut d, peer))) = tokio::time::timeout(Duration::from_secs(5), l.accept()).await else { return false };
    s.data_peers.lock().unwrap().push(peer.ip());
    let cut = s.drop_once_after.lock().unwrap().take();
    let piece = 16 * 1024;
    for (k, p) in data.chunks(piece).enumerate() {
        if cut.is_some_and(|c| k * piece >= c) {
            return false;
        }
        if d.write_all(p).await.is_err() {
            return false;
        }
        if let Some(rate) = s.rate {
            tokio::time::sleep(Duration::from_secs_f64(p.len() as f64 / rate as f64)).await;
        }
    }
    true
}

pub(crate) fn data(len: usize, seed: u32) -> Vec<u8> {
    (0..len as u32).map(|i| (i.wrapping_mul(2654435761).wrapping_add(seed) >> 13) as u8).collect()
}

fn out_path(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dm-ftp-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("file.bin")
}

fn opts() -> Options {
    Options {
        chunk_size: 128 * 1024,
        connections_per_link: 2,
        max_retries: 3,
        retry_delay: Duration::from_millis(20),
        progress_interval: Duration::from_millis(50),
        ..Options::default()
    }
}

fn two_nets() -> Vec<Link> {
    vec![Link::new("one", LO), Link::new("two", LO2)]
}

// ---------------------------------------------------------------------------------------
// Downloading

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_over_two_networks_in_ranges() {
    let file = data(3 << 20, 1);
    let s = Arc::new(FtpSrv { rate: Some(2 << 20), ..Default::default() });
    s.files.lock().unwrap().insert("pub/big.bin".into(), file.clone());
    let port = start(s.clone()).await;
    let out = out_path("two");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let o = Options {
        progress: Some({
            let seen = seen.clone();
            Arc::new(move |p: &Progress| seen.lock().unwrap().push((p.total, p.done_bytes)))
        }),
        ..opts()
    };
    let sum = crate::download(&format!("ftp://127.0.0.1:{port}/pub/big.bin"), &out, &two_nets(), o).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), file);
    assert!(sum.ranged);
    assert_eq!(sum.bytes, file.len() as u64);
    for l in &sum.links {
        assert!(l.bytes > 0, "{} carried nothing", l.name);
    }
    let peers = |v: &Mutex<Vec<IpAddr>>| {
        let mut v = v.lock().unwrap().clone();
        v.sort();
        v.dedup();
        v
    };
    assert_eq!(peers(&s.data_peers), [LO, LO2], "data connections on both networks");
    assert_eq!(peers(&s.ctl_peers), [LO, LO2]);
    assert!(s.rests.lock().unwrap().iter().any(|&r| r > 0), "ranges asked for");
    assert!(s.rests.lock().unwrap().contains(&0));
    assert!(s.count("RETR") < 3 * 4, "connections read on rather than asking for each chunk: {} RETRs", s.count("RETR"));
    let seen = seen.lock().unwrap();
    assert!(seen.iter().all(|(t, _)| *t == Some(file.len() as u64)) && !seen.is_empty());
    assert!(!crate::part_path(&out).exists() && !crate::journal_path(&out).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn passive_mode_naming_another_address() {
    let file = data(700_000, 2);
    // No EPSV: PASV names 10.255.255.1, which isn't the server.
    let s = Arc::new(FtpSrv { epsv: false, ..Default::default() });
    s.files.lock().unwrap().insert("f".into(), file.clone());
    let port = start(s.clone()).await;
    let out = out_path("pasv");
    crate::download(&format!("ftp://127.0.0.1:{port}/f"), &out, &[Link::new("one", LO)], opts()).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), file);
    assert!(s.count("PASV") > 0);
    // EPSV asked once per connection at most, then not again.
    let conns = s.ctl_peers.lock().unwrap().len();
    assert!(s.count("EPSV") <= conns, "{} EPSV for {conns} connections", s.count("EPSV"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn logins_from_the_address_or_saved_and_refused() {
    let file = data(300_000, 3);
    let s = Arc::new(FtpSrv { login: Some(("me".into(), "p@ss w:rd".into())), ..Default::default() });
    s.files.lock().unwrap().insert("f".into(), file.clone());
    let port = start(s.clone()).await;
    let one = [Link::new("one", LO)];
    let out = out_path("login");
    crate::download(&format!("ftp://me:p%40ss%20w%3Ard@127.0.0.1:{port}/f"), &out, &one, opts()).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), file);
    // A saved login (the app's), as a Basic header: "me:p@ss w:rd".
    let o = Options { headers: vec![("Authorization".into(), "Basic bWU6cEBzcyB3OnJk".into())], ..opts() };
    let out = out_path("login-saved");
    crate::download(&format!("ftp://127.0.0.1:{port}/f"), &out, &one, o).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), file);

    let before = s.count("PASS");
    let r = crate::download(&format!("ftp://me:wrong-secret@127.0.0.1:{port}/f"), &out_path("login-bad"), &two_nets(), opts()).await;
    let e = r.unwrap_err();
    assert!(matches!(&e, Error::Remote(m) if m.contains("refused the login")), "{e:?}");
    assert!(!e.to_string().contains("wrong-secret"));
    assert_eq!(s.count("PASS") - before, 1, "a refused login isn't tried again, nor on the other network");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_limits_connections() {
    let file = data(2 << 20, 4);
    let s = Arc::new(FtpSrv { max_sessions: 2, rate: Some(4 << 20), ..Default::default() });
    s.files.lock().unwrap().insert("f".into(), file.clone());
    let port = start(s.clone()).await;
    let out = out_path("busy");
    let o = Options { connections_per_link: 4, max_retries: 1, ..opts() };
    let sum = crate::download(&format!("ftp://127.0.0.1:{port}/f"), &out, &[Link::new("one", LO)], o).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), file);
    assert!(s.turned_away.load(Acquire) > 0, "the test should have hit the limit");
    assert!(s.peak.load(Acquire) <= 2);
    assert!(sum.links[0].disabled.is_none(), "turned-away connections aren't failures");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_transfer_cut_off_is_fetched_again() {
    let file = data(1 << 20, 5);
    let s = Arc::new(FtpSrv { drop_once_after: Mutex::new(Some(200_000)), ..Default::default() });
    s.files.lock().unwrap().insert("f".into(), file.clone());
    let port = start(s.clone()).await;
    let out = out_path("cut");
    crate::download(&format!("ftp://127.0.0.1:{port}/f"), &out, &[Link::new("one", LO)], opts()).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), file);
    assert!(s.drop_once_after.lock().unwrap().is_none(), "the cut happened");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resumed_after_a_data_cap_and_started_over_when_the_file_changed() {
    let file = data(3 << 20, 6);
    let s = Arc::new(FtpSrv { login: Some(("me".into(), "hunter2".into())), rate: Some(8 << 20), ..Default::default() });
    s.files.lock().unwrap().insert("f".into(), file.clone());
    let port = start(s.clone()).await;
    let url = format!("ftp://me:hunter2@127.0.0.1:{port}/f");
    let out = out_path("resume");
    let one = [Link::new("one", LO)];
    let capped = Options { budgets: vec![("one".into(), Arc::new(Budget::new(1 << 20, 0)))], ..opts() };
    let e = crate::download(&url, &out, &one, capped).await.unwrap_err();
    assert!(e.to_string().contains(crate::DATA_CAP_REACHED), "{e}");
    let journal = std::fs::read_to_string(crate::journal_path(&out)).unwrap();
    assert!(!journal.contains("hunter2"), "no password in the journal: {journal}");
    let rests = s.rests.lock().unwrap().len();

    let sum = crate::download(&url, &out, &one, opts()).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), file);
    assert!(sum.resumed_bytes >= 512 * 1024, "resumed {}", sum.resumed_bytes);
    let fetched: u64 = sum.links.iter().map(|l| l.bytes).sum();
    assert!(fetched <= file.len() as u64 - sum.resumed_bytes + 4 * 128 * 1024, "fetched {fetched}");
    assert!(s.rests.lock().unwrap()[rests..].iter().all(|&r| r > 0), "nothing fetched from the start again");

    // Interrupted again; then the file changes on the server (same size, new time).
    std::fs::remove_file(&out).unwrap();
    let capped = Options { budgets: vec![("one".into(), Arc::new(Budget::new(1 << 20, 0)))], ..opts() };
    crate::download(&url, &out, &one, capped).await.unwrap_err();
    let changed = data(3 << 20, 7);
    s.files.lock().unwrap().insert("f".into(), changed.clone());
    *s.modified.lock().unwrap() = "20261206000000".into();
    let sum = crate::download(&url, &out, &one, opts()).await.unwrap();
    assert_eq!(sum.resumed_bytes, 0);
    assert_eq!(std::fs::read(&out).unwrap(), changed, "none of the old file's chunks kept");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_without_ranges_sends_the_whole_file_once() {
    let file = data(900_000, 8);
    let s = Arc::new(FtpSrv { rest: false, ..Default::default() });
    s.files.lock().unwrap().insert("f".into(), file.clone());
    let port = start(s.clone()).await;
    let out = out_path("whole");
    let sum = crate::download(&format!("ftp://127.0.0.1:{port}/f"), &out, &two_nets(), opts()).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), file);
    assert!(!sum.ranged);
    assert_eq!(s.count("RETR"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_files_checksums_and_existing_files() {
    let file = data(200_000, 9);
    let s = Arc::new(FtpSrv::default());
    s.files.lock().unwrap().insert("f".into(), file.clone());
    let port = start(s.clone()).await;
    let one = [Link::new("one", LO)];
    let e = crate::download(&format!("ftp://127.0.0.1:{port}/nope"), &out_path("nope"), &one, opts()).await.unwrap_err();
    assert!(matches!(&e, Error::Remote(m) if m.contains("no file")), "{e:?}");
    assert_eq!(s.count("SIZE"), 1, "not tried again");

    use sha2::Digest;
    let good = hex::encode(sha2::Sha256::digest(&file));
    let out = out_path("sha");
    let o = Options { expected_sha256: Some("0".repeat(64)), ..opts() };
    let e = crate::download(&format!("ftp://127.0.0.1:{port}/f"), &out, &one, o).await.unwrap_err();
    assert!(matches!(e, Error::Checksum { .. }), "{e:?}");
    let o = Options { expected_sha256: Some(good), ..opts() };
    crate::download(&format!("ftp://127.0.0.1:{port}/f"), &out, &one, o).await.unwrap();
    let e = crate::download(&format!("ftp://127.0.0.1:{port}/f"), &out, &one, opts()).await.unwrap_err();
    assert!(matches!(e, Error::Exists(_)));
    let o = Options { mirrors: vec![format!("ftp://127.0.0.1:{port}/f")], overwrite: true, ..opts() };
    assert!(matches!(crate::download(&format!("ftp://127.0.0.1:{port}/f"), &out, &one, o).await, Err(Error::Unsupported(_))));
    assert!(matches!(crate::download("ftps://127.0.0.1/f", &out_path("ftps"), &one, opts()).await, Err(Error::Unsupported(_))));
}

/// A SOCKS5 proxy that wants a login; counts the connections it made.
pub(crate) async fn socks_proxy(user: &'static str, pass: &'static str) -> (u16, Arc<AtomicUsize>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let made = Arc::new(AtomicUsize::new(0));
    let m = made.clone();
    tokio::spawn(async move {
        loop {
            let (mut c, _) = l.accept().await.unwrap();
            let m = m.clone();
            tokio::spawn(async move {
                let mut b = [0u8; 2];
                c.read_exact(&mut b).await?;
                let mut methods = vec![0u8; b[1] as usize];
                c.read_exact(&mut methods).await?;
                if !methods.contains(&2) {
                    return c.write_all(&[5, 0xff]).await;
                }
                c.write_all(&[5, 2]).await?;
                let mut v = [0u8; 2];
                c.read_exact(&mut v).await?;
                let mut u = vec![0u8; v[1] as usize];
                c.read_exact(&mut u).await?;
                let mut n = [0u8; 1];
                c.read_exact(&mut n).await?;
                let mut p = vec![0u8; n[0] as usize];
                c.read_exact(&mut p).await?;
                if u != user.as_bytes() || p != pass.as_bytes() {
                    return c.write_all(&[1, 1]).await;
                }
                c.write_all(&[1, 0]).await?;
                let mut head = [0u8; 4];
                c.read_exact(&mut head).await?;
                let host = match head[3] {
                    1 => {
                        let mut a = [0u8; 4];
                        c.read_exact(&mut a).await?;
                        Ipv4Addr::from(a).to_string()
                    }
                    3 => {
                        c.read_exact(&mut n).await?;
                        let mut h = vec![0u8; n[0] as usize];
                        c.read_exact(&mut h).await?;
                        String::from_utf8(h).unwrap()
                    }
                    _ => return Ok(()),
                };
                let mut pb = [0u8; 2];
                c.read_exact(&mut pb).await?;
                let mut up = TcpStream::connect((host.as_str(), u16::from_be_bytes(pb))).await?;
                m.fetch_add(1, AcqRel);
                c.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]).await?;
                tokio::io::copy_bidirectional(&mut c, &mut up).await.map(|_| ())
            });
        }
    });
    (port, made)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn through_a_socks5_proxy() {
    let file = data(600_000, 10);
    let s = Arc::new(FtpSrv::default());
    s.files.lock().unwrap().insert("f".into(), file.clone());
    let port = start(s.clone()).await;
    let (pport, made) = socks_proxy("dm", "s3cret").await;
    let via = |p: &str| vec![Link::new("one", LO).via_proxy(p)];
    let out = out_path("socks");
    let o = Options { connections_per_link: 1, ..opts() };
    crate::download(&format!("ftp://localhost:{port}/f"), &out, &via(&format!("socks5h://dm:s3cret@127.0.0.1:{pport}")), o.clone())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), file);
    assert!(made.load(Acquire) >= 2, "control and data through the proxy: {}", made.load(Acquire));
    assert_eq!(s.ctl_peers.lock().unwrap().len() + s.data_peers.lock().unwrap().len(), made.load(Acquire));

    let e = crate::download(&format!("ftp://localhost:{port}/f"), &out_path("socks-bad"), &via(&format!("socks5://dm:nope@127.0.0.1:{pport}")), o.clone())
        .await
        .unwrap_err();
    assert!(matches!(e, Error::ProxyLogin), "{e:?}");
    let e = crate::download(&format!("ftp://localhost:{port}/f"), &out_path("http-proxy"), &via("http://127.0.0.1:3128"), o).await.unwrap_err();
    assert!(matches!(&e, Error::Unsupported(m) if m.contains("SOCKS5")), "{e:?}");
}
