//! SFTP: files fetched from an SSH server in this process (russh with russh-sftp's
//! server side) over two networks (connections bound to 127.0.0.1 and 127.0.0.2), with
//! host keys learned and checked, the three ways of logging in, and the server failing
//! the ways real ones do: turning connections away, cutting one off, short reads,
//! changing the file between runs.

use super::*;
use crate::engine::Budget;
use crate::ftp::tests::{data, socks_proxy};
use russh::keys::PrivateKey;
use russh::server::{self, Auth, Msg, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId, Disconnect};
use russh_sftp::protocol::{Attrs, Handle, Status, Version};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::*};
use tokio::net::TcpListener;
use tokio::sync::Notify;

const LO: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const LO2: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));

fn key(a: Algorithm) -> PrivateKey {
    PrivateKey::random(&mut rand::rng(), a).unwrap()
}

fn ed25519() -> PrivateKey {
    key(Algorithm::Ed25519)
}

fn ecdsa() -> PrivateKey {
    key(Algorithm::Ecdsa { curve: russh::keys::EcdsaCurve::NistP256 })
}

// ---------------------------------------------------------------------------------------
// Pieces

#[test]
fn logins_and_paths_from_the_address() {
    let s = Sftp::new(&Url::parse("sftp://me:p%40ss%20w%3Ard@h.example:2222/srv/a%20b.iso").unwrap(), &[], None).unwrap();
    assert_eq!((s.user.as_str(), s.pass.as_deref()), ("me", Some("p@ss w:rd")));
    assert_eq!((s.host.as_str(), s.port, s.path.as_str()), ("h.example", 2222, "/srv/a b.iso"));
    assert!(!s.name.contains("p%40ss") && s.name.contains("me@h.example"), "{}", s.name);
    // ~: the login's home folder (a path SFTP takes relative to it).
    assert_eq!(Sftp::new(&Url::parse("sftp://me@h/~/x/y").unwrap(), &[], None).unwrap().path, "x/y");
    let s = Sftp::new(&Url::parse("sftp://me@h/x").unwrap(), &[], None).unwrap();
    assert_eq!((s.pass, s.port), (None, 22));
    // A saved login comes as a Basic header ("u:p:q" → "u", "p:q").
    let h = [("Authorization".to_string(), "Basic dTpwOnE=".to_string())];
    let s = Sftp::new(&Url::parse("sftp://h/x").unwrap(), &h, None).unwrap();
    assert_eq!((s.user.as_str(), s.pass.as_deref()), ("u", Some("p:q")));
    for folder in ["sftp://h/", "sftp://h/dir/", "sftp://h/~/"] {
        assert!(matches!(Sftp::new(&Url::parse(folder).unwrap(), &[], None), Err(Error::Unsupported(_))), "{folder}");
    }
}

// ---------------------------------------------------------------------------------------
// A server

#[derive(Default)]
struct Srv {
    /// Path → contents and modification time.
    files: Mutex<HashMap<String, (Vec<u8>, u32)>>,
    host_keys: Mutex<Vec<PrivateKey>>,
    /// A login it requires (by password, or by `kbd_only`'s keyboard-interactive).
    login: Option<(String, String)>,
    kbd_only: bool,
    /// A user key it lets in (any user name).
    user_key: Option<PublicKey>,
    /// Connections it takes at once (0: any); more are closed before the handshake.
    max_sessions: usize,
    /// The most a read sends (0: all asked for).
    read_cap: usize,
    /// How long each read takes.
    per_read: Option<Duration>,
    /// Cut a connection off once, after sending this much.
    cut_once_after: Mutex<Option<u64>>,
    live: AtomicUsize,
    peak: AtomicUsize,
    turned_away: AtomicUsize,
    peers: Mutex<Vec<IpAddr>>,
    reads: Mutex<Vec<u64>>,
    sent: AtomicU64,
    passwords: AtomicUsize,
    stats: Mutex<Vec<String>>,
}

impl Srv {
    fn with(self, path: &str, file: &[u8]) -> Arc<Self> {
        self.files.lock().unwrap().insert(path.into(), (file.to_vec(), 1_700_000_000));
        if self.host_keys.lock().unwrap().is_empty() {
            self.host_keys.lock().unwrap().push(ed25519());
        }
        Arc::new(self)
    }

    fn peers(&self) -> Vec<IpAddr> {
        let mut v = self.peers.lock().unwrap().clone();
        v.sort();
        v.dedup();
        v
    }
}

async fn start(s: Arc<Srv>) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (c, peer) = l.accept().await.unwrap();
            if s.max_sessions > 0 && s.live.load(Acquire) >= s.max_sessions {
                s.turned_away.fetch_add(1, AcqRel);
                drop(c);
                continue;
            }
            let n = s.live.fetch_add(1, AcqRel) + 1;
            s.peak.fetch_max(n, AcqRel);
            s.peers.lock().unwrap().push(peer.ip());
            let s = s.clone();
            tokio::spawn(async move {
                let config = Arc::new(server::Config {
                    keys: s.host_keys.lock().unwrap().clone(),
                    auth_rejection_time: Duration::ZERO,
                    auth_rejection_time_initial: Some(Duration::ZERO),
                    inactivity_timeout: Some(Duration::from_secs(30)),
                    ..Default::default()
                });
                let cut = Arc::new(Notify::new());
                let h = Ssh { s: s.clone(), channels: HashMap::new(), cut: cut.clone() };
                if let Ok(run) = server::run_stream(config, c, h).await {
                    let handle = run.handle();
                    tokio::select! {
                        _ = run => {}
                        _ = cut.notified() => {
                            let _ = handle.disconnect(Disconnect::ByApplication, "cut".into(), "".into()).await;
                        }
                    }
                }
                s.live.fetch_sub(1, AcqRel);
            });
        }
    });
    port
}

struct Ssh {
    s: Arc<Srv>,
    channels: HashMap<ChannelId, Channel<Msg>>,
    cut: Arc<Notify>,
}

impl Ssh {
    fn is_login(&self, user: &str, pass: &[u8]) -> bool {
        self.s.passwords.fetch_add(1, AcqRel);
        self.s.login.as_ref().is_some_and(|(u, p)| u == user && p.as_bytes() == pass)
    }
}

impl server::Handler for Ssh {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        Ok(if !self.s.kbd_only && self.is_login(user, password.as_bytes()) { Auth::Accept } else { Auth::reject() })
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        user: &str,
        _: &str,
        response: Option<server::Response<'a>>,
    ) -> Result<Auth, Self::Error> {
        if !self.s.kbd_only {
            return Ok(Auth::reject());
        }
        Ok(match response {
            None => Auth::Partial {
                name: "".into(),
                instructions: "".into(),
                prompts: vec![("Password: ".into(), false)].into(),
            },
            Some(r) => {
                let answers: Vec<_> = r.collect();
                if answers.len() == 1 && self.is_login(user, &answers[0]) { Auth::Accept } else { Auth::reject() }
            }
        })
    }

    async fn auth_publickey(&mut self, _: &str, key: VerifiedPublicKey<'_>) -> Result<Auth, Self::Error> {
        Ok(match &self.s.user_key {
            Some(k) if k.key_data() == key.public_key.key_data() => Auth::Accept,
            _ => Auth::reject(),
        })
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn subsystem_request(&mut self, id: ChannelId, name: &str, session: &mut Session) -> Result<(), Self::Error> {
        match (name, self.channels.remove(&id)) {
            ("sftp", Some(ch)) => {
                session.channel_success(id)?;
                russh_sftp::server::run(ch.into_stream(), Files { s: self.s.clone(), cut: self.cut.clone() }).await;
            }
            _ => session.channel_failure(id)?,
        }
        Ok(())
    }
}

struct Files {
    s: Arc<Srv>,
    cut: Arc<Notify>,
}

impl russh_sftp::server::Handler for Files {
    type Error = StatusCode;

    fn unimplemented(&self) -> StatusCode {
        StatusCode::OpUnsupported
    }

    async fn init(&mut self, _: u32, _: HashMap<String, String>) -> Result<Version, StatusCode> {
        Ok(Version::new())
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, StatusCode> {
        let path = path.clone();
        self.s.stats.lock().unwrap().push(path.clone());
        if path == "/dir" {
            return Ok(Attrs { id, attrs: FileAttributes { permissions: Some(0o040755), ..Default::default() } });
        }
        let files = self.s.files.lock().unwrap();
        let (d, m) = files.get(&path).ok_or(StatusCode::NoSuchFile)?;
        let attrs = FileAttributes { size: Some(d.len() as u64), mtime: Some(*m), permissions: Some(0o100644), ..Default::default() };
        Ok(Attrs { id, attrs })
    }

    async fn open(
        &mut self,
        id: u32,
        name: String,
        _: OpenFlags,
        _: FileAttributes,
    ) -> Result<Handle, StatusCode> {
        let path = name;
        if !self.s.files.lock().unwrap().contains_key(&path) {
            return Err(StatusCode::NoSuchFile);
        }
        Ok(Handle { id, handle: path.into() })
    }

    async fn read(&mut self, id: u32, handle: SftpHandle, offset: u64, len: u32) -> Result<Data, StatusCode> {
        self.s.reads.lock().unwrap().push(offset);
        if let Some(d) = self.s.per_read {
            tokio::time::sleep(d).await;
        }
        {
            let mut cut = self.s.cut_once_after.lock().unwrap();
            if cut.is_some_and(|at| self.s.sent.load(Acquire) >= at) {
                *cut = None;
                self.cut.notify_one();
                return Err(StatusCode::ConnectionLost);
            }
        }
        let path = String::from_utf8_lossy(handle.as_bytes()).to_string();
        let files = self.s.files.lock().unwrap();
        let (d, _) = files.get(&path).ok_or(StatusCode::NoSuchFile)?;
        if offset >= d.len() as u64 {
            return Err(StatusCode::Eof);
        }
        let mut n = (len as usize).min(d.len() - offset as usize);
        if self.s.read_cap > 0 {
            n = n.min(self.s.read_cap);
        }
        self.s.sent.fetch_add(n as u64, AcqRel);
        Ok(Data { id, data: d[offset as usize..offset as usize + n].to_vec() })
    }

    async fn close(&mut self, id: u32, _: SftpHandle) -> Result<Status, StatusCode> {
        Ok(Status { id, status_code: StatusCode::Ok, error_message: "Ok".into(), language_tag: "en-US".into() })
    }
}

// ---------------------------------------------------------------------------------------
// The client's side

/// A test folder, with an empty `.ssh` in it (for `~/.ssh`) and room for dm's file.
fn dir(name: &str) -> PathBuf {
    let d = crate::test_dir::path(&format!("sftp-{name}"));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join(".ssh")).unwrap();
    d
}

/// The source for `url`, with `d/.ssh` as `~/.ssh` and `d/known_hosts` as dm's file.
fn src(url: &str, d: &Path) -> Arc<Sftp> {
    let mut s = Sftp::new(&Url::parse(url).unwrap(), &[], Some(d.join("known_hosts"))).unwrap();
    s.ssh_dir = Some(d.join(".ssh"));
    Arc::new(s)
}

async fn get(url: &str, d: &Path, links: &[Link], o: Options) -> Result<Summary, Error> {
    let out = d.join("file.bin");
    crate::ranged::download(src(url, d), &out, links, o).await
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

fn one() -> Vec<Link> {
    vec![Link::new("one", LO)]
}

fn read(d: &Path) -> Vec<u8> {
    std::fs::read(d.join("file.bin")).unwrap()
}

// ---------------------------------------------------------------------------------------
// Downloading

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_over_two_networks_in_ranges() {
    let file = data(3 << 20, 1);
    let s = Srv { login: Some(("me".into(), "pw".into())), per_read: Some(Duration::from_millis(2)), ..Default::default() }
        .with("/srv/big.bin", &file);
    let port = start(s.clone()).await;
    let d = dir("two");
    let links = [Link::new("one", LO), Link::new("two", LO2)];
    let sum = get(&format!("sftp://me:pw@127.0.0.1:{port}/srv/big.bin"), &d, &links, opts()).await.unwrap();
    assert_eq!(read(&d), file);
    assert!(sum.ranged);
    for l in &sum.links {
        assert!(l.bytes > 0, "{} carried nothing", l.name);
    }
    assert_eq!(s.peers(), [LO, LO2], "connections on both networks");
    let reads = s.reads.lock().unwrap().clone();
    // Every 32 KiB read exactly once: no connection asks ahead past the chunks it holds.
    let blocks: Vec<u64> = (0..file.len() as u64 / READ_LEN as u64).map(|b| b * READ_LEN as u64).collect();
    let mut sorted = reads.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, blocks, "each block once");
    assert!(!crate::part_path(&d.join("file.bin")).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_keys_learned_then_checked() {
    let file = data(300_000, 2);
    let first = ed25519();
    let s = Srv { login: Some(("me".into(), "pw".into())), host_keys: Mutex::new(vec![first.clone()]), ..Default::default() }
        .with("/f", &file);
    let port = start(s.clone()).await;
    let url = format!("sftp://me:pw@127.0.0.1:{port}/f");
    let d = dir("keys");
    let o = || Options { overwrite: true, ..opts() };

    // Unknown: trusted and saved in dm's file, not ~/.ssh's.
    get(&url, &d, &one(), o()).await.unwrap();
    assert_eq!(read(&d), file);
    let saved = std::fs::read_to_string(d.join("known_hosts")).unwrap();
    assert!(saved.starts_with(&format!("[127.0.0.1]:{port} ssh-ed25519 ")), "{saved}");
    assert_eq!(saved.lines().count(), 1, "saved once, though several connections were made: {saved}");
    assert!(!d.join(".ssh/known_hosts").exists());

    // The same key again: fine, and nothing more saved.
    get(&url, &d, &one(), o()).await.unwrap();
    assert_eq!(std::fs::read_to_string(d.join("known_hosts")).unwrap(), saved);

    // Another key: refused, nothing read, nothing saved, no retries.
    *s.host_keys.lock().unwrap() = vec![ed25519()];
    let (peers, stats) = (s.peers.lock().unwrap().len(), s.stats.lock().unwrap().len());
    let e = get(&url, &d, &one(), o()).await.unwrap_err();
    assert!(matches!(&e, Error::Remote(m) if m.contains("isn't the one recorded") && m.contains("line 1")), "{e:?}");
    assert_eq!(std::fs::read_to_string(d.join("known_hosts")).unwrap(), saved);
    assert_eq!(s.stats.lock().unwrap().len(), stats, "no request sent to a server that isn't the one");
    assert_eq!(s.peers.lock().unwrap().len() - peers, 1, "not tried again");

    // Without dm's file, an unknown server is refused; one in ~/.ssh/known_hosts isn't.
    let d2 = dir("keys-system");
    let mut no_store = Sftp::new(&Url::parse(&url).unwrap(), &[], None).unwrap();
    no_store.ssh_dir = Some(d2.join(".ssh"));
    let no_store = Arc::new(no_store);
    let e = crate::ranged::download(no_store.clone(), &d2.join("file.bin"), &one(), o()).await.unwrap_err();
    assert!(matches!(&e, Error::Remote(m) if m.contains("isn't known")), "{e:?}");
    *s.host_keys.lock().unwrap() = vec![first.clone()];
    std::fs::write(d2.join(".ssh/known_hosts"), &saved).unwrap();
    crate::ranged::download(no_store, &d2.join("file.bin"), &one(), o()).await.unwrap();
    assert_eq!(read(&d2), file);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_recorded_key_type_is_asked_for() {
    // The server has an Ed25519 key (which clients prefer) and the ECDSA one recorded.
    let file = data(200_000, 3);
    let recorded = ecdsa();
    let s = Srv { login: Some(("me".into(), "pw".into())), ..Default::default() }.with("/f", &file);
    *s.host_keys.lock().unwrap() = vec![ed25519(), recorded.clone()];
    let port = start(s.clone()).await;
    let d = dir("key-type");
    learn("127.0.0.1", port, recorded.public_key(), &d.join("known_hosts")).unwrap();
    get(&format!("sftp://me:pw@127.0.0.1:{port}/f"), &d, &one(), opts()).await.unwrap();
    assert_eq!(read(&d), file);
    // A server that hasn't the recorded type any more is refused.
    *s.host_keys.lock().unwrap() = vec![ed25519()];
    let e = get(&format!("sftp://me:pw@127.0.0.1:{port}/f"), &d, &one(), Options { overwrite: true, ..opts() }).await.unwrap_err();
    assert!(!matches!(e, Error::Remote(ref m) if m.contains("isn't known")), "{e:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn logins_by_password_keyboard_or_key_and_refused() {
    let file = data(150_000, 4);
    let s = Srv { login: Some(("me".into(), "p@ss w:rd".into())), ..Default::default() }.with("/f", &file);
    let port = start(s.clone()).await;
    let d = dir("login");
    get(&format!("sftp://me:p%40ss%20w%3Ard@127.0.0.1:{port}/f"), &d, &one(), opts()).await.unwrap();
    assert_eq!(read(&d), file);

    // A saved login (the app's), as a Basic header: "me:p@ss w:rd", through the engine.
    let d = dir("login-saved");
    let o = Options {
        headers: vec![("Authorization".into(), "Basic bWU6cEBzcyB3OnJk".into())],
        known_hosts: Some(d.join("known_hosts")),
        ..opts()
    };
    crate::download(&format!("sftp://127.0.0.1:{port}/f"), &d.join("file.bin"), &one(), o).await.unwrap();
    assert_eq!(read(&d), file);

    // A wrong password: refused once, not tried again on any network.
    let before = s.passwords.load(Acquire);
    let links = [Link::new("one", LO), Link::new("two", LO2)];
    let e = get(&format!("sftp://me:wrong-secret@127.0.0.1:{port}/f"), &dir("login-bad"), &links, opts()).await.unwrap_err();
    assert!(matches!(&e, Error::Remote(m) if m.contains("refused the login")), "{e:?}");
    assert!(!e.to_string().contains("wrong-secret"));
    assert!(s.passwords.load(Acquire) - before <= 2, "{} tries", s.passwords.load(Acquire) - before);

    // Keyboard-interactive only (PAM): the password answers its prompt.
    let k = Srv { login: Some(("me".into(), "pw".into())), kbd_only: true, ..Default::default() }.with("/f", &file);
    let kport = start(k).await;
    let d = dir("login-kbd");
    get(&format!("sftp://me:pw@127.0.0.1:{kport}/f"), &d, &one(), opts()).await.unwrap();
    assert_eq!(read(&d), file);

    // No password: the key in ~/.ssh.
    let user_key = ed25519();
    let p = Srv { user_key: Some(user_key.public_key().clone()), ..Default::default() }.with("/f", &file);
    let pport = start(p).await;
    let d = dir("login-key");
    let e = get(&format!("sftp://me@127.0.0.1:{pport}/f"), &d, &one(), opts()).await.unwrap_err();
    assert!(matches!(&e, Error::Remote(m) if m.contains("refused the login") && m.contains("~/.ssh")), "{e:?}");
    user_key.write_openssh_file(d.join(".ssh/id_ed25519"), russh::keys::ssh_key::LineEnding::LF).unwrap();
    get(&format!("sftp://me@127.0.0.1:{pport}/f"), &d, &one(), opts()).await.unwrap();
    assert_eq!(read(&d), file);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_limits_connections() {
    let file = data(2 << 20, 5);
    let s = Srv {
        login: Some(("me".into(), "pw".into())),
        max_sessions: 2,
        per_read: Some(Duration::from_millis(1)),
        ..Default::default()
    }
    .with("/f", &file);
    let port = start(s.clone()).await;
    let d = dir("busy");
    let o = Options { connections_per_link: 4, max_retries: 1, ..opts() };
    let sum = get(&format!("sftp://me:pw@127.0.0.1:{port}/f"), &d, &one(), o).await.unwrap();
    assert_eq!(read(&d), file);
    assert!(s.turned_away.load(Acquire) > 0, "the test should have hit the limit");
    assert!(s.peak.load(Acquire) <= 2);
    assert!(sum.links[0].disabled.is_none(), "turned-away connections aren't failures: {:?}", sum.links[0].disabled);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cut_off_and_short_reads() {
    let file = data(1 << 20, 6);
    let s = Srv {
        login: Some(("me".into(), "pw".into())),
        cut_once_after: Mutex::new(Some(300_000)),
        ..Default::default()
    }
    .with("/f", &file);
    let port = start(s.clone()).await;
    let d = dir("cut");
    get(&format!("sftp://me:pw@127.0.0.1:{port}/f"), &d, &one(), opts()).await.unwrap();
    assert_eq!(read(&d), file);
    assert!(s.cut_once_after.lock().unwrap().is_none(), "the cut happened");

    // A server that sends less than asked (as some do near their packet limit).
    let s = Srv { login: Some(("me".into(), "pw".into())), read_cap: 10_000, ..Default::default() }.with("/f", &file);
    let port = start(s.clone()).await;
    let d = dir("short");
    get(&format!("sftp://me:pw@127.0.0.1:{port}/f"), &d, &one(), opts()).await.unwrap();
    assert_eq!(read(&d), file);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resumed_after_a_data_cap_and_started_over_when_the_file_changed() {
    let file = data(3 << 20, 7);
    let s = Srv { login: Some(("me".into(), "hunter2".into())), per_read: Some(Duration::from_millis(1)), ..Default::default() }
        .with("/f", &file);
    let port = start(s.clone()).await;
    let url = format!("sftp://me:hunter2@127.0.0.1:{port}/f");
    let d = dir("resume");
    let out = d.join("file.bin");
    let capped = || Options { budgets: vec![("one".into(), Arc::new(Budget::new(1 << 20, 0)))], ..opts() };
    let e = get(&url, &d, &one(), capped()).await.unwrap_err();
    assert!(e.to_string().contains(crate::DATA_CAP_REACHED), "{e}");
    let journal = std::fs::read_to_string(crate::journal_path(&out)).unwrap();
    assert!(!journal.contains("hunter2"), "no password in the journal: {journal}");
    let reads = s.reads.lock().unwrap().len();

    let sum = get(&url, &d, &one(), opts()).await.unwrap();
    assert_eq!(read(&d), file);
    assert!(sum.resumed_bytes >= 512 * 1024, "resumed {}", sum.resumed_bytes);
    let fetched: u64 = sum.links.iter().map(|l| l.bytes).sum();
    assert!(fetched <= file.len() as u64 - sum.resumed_bytes + 4 * 128 * 1024, "fetched {fetched}");
    // Exactly what was missing is asked for, each read once: a connection asks ahead
    // only within the chunks it holds, never into one another connection is sent, nor
    // past where it stops. (A chunk the cap cut short is fetched again from its start,
    // the first one too: it isn't counted as resumed.)
    let asked: Vec<u64> = s.reads.lock().unwrap()[reads..].to_vec();
    let once: std::collections::BTreeSet<u64> = asked.iter().copied().collect();
    assert_eq!(once.len(), asked.len(), "a read asked for twice: {asked:?}");
    assert_eq!(asked.len() as u64 * READ_LEN as u64, file.len() as u64 - sum.resumed_bytes, "bytes asked for");

    // Interrupted again; then the file changes on the server (same size, new time).
    std::fs::remove_file(&out).unwrap();
    get(&url, &d, &one(), capped()).await.unwrap_err();
    let changed = data(3 << 20, 8);
    s.files.lock().unwrap().insert("/f".into(), (changed.clone(), 1_800_000_000));
    let sum = get(&url, &d, &one(), opts()).await.unwrap();
    assert_eq!(sum.resumed_bytes, 0);
    assert_eq!(read(&d), changed, "none of the old file's chunks kept");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_files_folders_and_home_paths() {
    let file = data(100_000, 9);
    let s = Srv { login: Some(("me".into(), "pw".into())), ..Default::default() }.with("f", &file);
    let port = start(s.clone()).await;
    let e = get(&format!("sftp://me:pw@127.0.0.1:{port}/nope"), &dir("nope"), &one(), opts()).await.unwrap_err();
    assert!(matches!(&e, Error::Remote(m) if m.contains("no file /nope")), "{e:?}");
    assert_eq!(s.stats.lock().unwrap().len(), 1, "not tried again");
    let e = get(&format!("sftp://me:pw@127.0.0.1:{port}/dir"), &dir("dir"), &one(), opts()).await.unwrap_err();
    assert!(matches!(&e, Error::Unsupported(m) if m.contains("folder")), "{e:?}");
    // ~/f is the home folder's f, asked for as "f".
    let d = dir("home");
    get(&format!("sftp://me:pw@127.0.0.1:{port}/~/f"), &d, &one(), opts()).await.unwrap();
    assert_eq!(read(&d), file);
    let o = Options { mirrors: vec![format!("sftp://127.0.0.1:{port}/f")], ..opts() };
    assert!(matches!(get(&format!("sftp://me:pw@127.0.0.1:{port}/~/f"), &dir("mirrors"), &one(), o).await, Err(Error::Unsupported(_))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn through_a_socks5_proxy() {
    let file = data(400_000, 10);
    let s = Srv { login: Some(("me".into(), "pw".into())), ..Default::default() }.with("/f", &file);
    let port = start(s.clone()).await;
    let (pport, made) = socks_proxy("dm", "s3cret").await;
    let link = Link::new("one", LO).via_proxy(format!("socks5h://dm:s3cret@127.0.0.1:{pport}"));
    let d = dir("socks");
    get(&format!("sftp://me:pw@localhost:{port}/f"), &d, &[link], opts()).await.unwrap();
    assert_eq!(read(&d), file);
    assert_eq!(made.load(Acquire), s.peers.lock().unwrap().len(), "every connection through the proxy");
    // Saved under the name asked for.
    let saved = std::fs::read_to_string(d.join("known_hosts")).unwrap();
    assert!(saved.starts_with(&format!("[localhost]:{port} ")), "{saved}");
}
