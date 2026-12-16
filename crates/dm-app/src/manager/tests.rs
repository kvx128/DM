//! Queue tests against a local HTTP server, with two "networks" both on 127.0.0.1.

use super::*;
use axum::{
    Router,
    body::Body,
    extract::State as AxState,
    http::{HeaderMap, StatusCode, header},
    response::Response,
    routing::get,
};
use bytes::Bytes;
use futures_util::StreamExt;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

struct Srv {
    data: Bytes,
    /// Pause before each 16 KiB piece (a slow server), in milliseconds.
    delay_ms: AtomicU64,
    /// Answer only requests with this Cookie header (403 otherwise), like a site
    /// behind a login.
    need_cookie: std::sync::Mutex<Option<String>>,
    /// Answer the next this many requests with `fail_status` (a server in trouble).
    fail_left: AtomicU64,
    fail_status: AtomicU64,
    /// Answer only requests with this Authorization header (401 otherwise).
    need_auth: std::sync::Mutex<Option<String>>,
    /// Requests that came with an Authorization header.
    saw_auth: AtomicU64,
}

async fn serve(AxState(s): AxState<Arc<Srv>>, headers: HeaderMap) -> Response {
    if s.fail_left.load(SeqCst) > 0 {
        s.fail_left.fetch_sub(1, SeqCst);
        let code = StatusCode::from_u16(s.fail_status.load(SeqCst) as u16).unwrap();
        return Response::builder().status(code).body(Body::empty()).unwrap();
    }
    let auth = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok());
    if auth.is_some() {
        s.saw_auth.fetch_add(1, SeqCst);
    }
    let need = s.need_auth.lock().unwrap().clone();
    if need.is_some_and(|n| auth != Some(n.as_str())) {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::WWW_AUTHENTICATE, "Basic realm=\"test\"")
            .body(Body::empty())
            .unwrap();
    }
    let need = s.need_cookie.lock().unwrap().clone();
    if need.is_some_and(|c| headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) != Some(c.as_str())) {
        return Response::builder().status(StatusCode::FORBIDDEN).body(Body::empty()).unwrap();
    }
    let len = s.data.len() as u64;
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes="))
        .and_then(|v| v.split_once('-'))
        .and_then(|(a, b)| Some((a.parse::<u64>().ok()?, if b.is_empty() { len - 1 } else { b.parse().ok()? })));
    let (status, a, b) = match range {
        Some((a, b)) if a < len => (StatusCode::PARTIAL_CONTENT, a, b.min(len - 1)),
        _ => (StatusCode::OK, 0, len - 1),
    };
    let body = s.data.slice(a as usize..=b as usize);
    let pieces: Vec<Bytes> = (0..body.len()).step_by(16 * 1024).map(|i| body.slice(i..(i + 16 * 1024).min(body.len()))).collect();
    let s2 = s.clone();
    let stream = futures_util::stream::iter(pieces).then(move |p| {
        let d = s2.delay_ms.load(SeqCst);
        async move {
            if d > 0 {
                tokio::time::sleep(Duration::from_millis(d)).await;
            }
            Ok::<_, std::io::Error>(p)
        }
    });
    let mut r = Response::builder()
        .status(status)
        .header(header::CONTENT_LENGTH, body.len())
        .header(header::ETAG, "\"v1\"")
        .header(header::ACCEPT_RANGES, "bytes");
    if status == StatusCode::PARTIAL_CONTENT {
        r = r.header(header::CONTENT_RANGE, format!("bytes {a}-{b}/{len}"));
    }
    r.body(Body::from_stream(stream)).unwrap()
}

async fn server(len: usize, delay_ms: u64) -> (String, Arc<Srv>) {
    let data: Bytes = (0..len).map(|i| (i * 31 % 251) as u8).collect::<Vec<u8>>().into();
    let srv = Arc::new(Srv {
        data,
        delay_ms: AtomicU64::new(delay_ms),
        need_cookie: Default::default(),
        fail_left: AtomicU64::new(0),
        fail_status: AtomicU64::new(500),
        need_auth: Default::default(),
        saw_auth: AtomicU64::new(0),
    });
    let app = Router::new().route("/{name}", get(serve)).with_state(srv.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}/file.bin"), srv)
}

fn two_networks() -> Discover {
    Arc::new(|| {
        ["net-a", "net-b"]
            .iter()
            .enumerate()
            .map(|(i, n)| LinkInfo {
                name: n.to_string(),
                // Loopback stand-ins: nothing to pin to.
                device: String::new(),
                description: None,
                index: i as u32,
                kind: "Test".into(),
                ipv4: Some(Ipv4Addr::LOCALHOST),
                gateway: Some(Ipv4Addr::LOCALHOST),
                speed_bps: None,
                usable: true,
                reason: None,
                metered: None,
                ipv6: None,
            })
            .collect()
    })
}

fn dir(name: &str) -> PathBuf {
    let d = dm_core::test_dir::path(&format!("app-{name}"));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn base() -> Options {
    Options {
        chunk_size: 256 * 1024,
        connections_per_link: 2,
        retry_delay: Duration::from_millis(10),
        progress_interval: Duration::from_millis(20),
        ramp_interval: Duration::from_millis(20),
        ..Options::default()
    }
}

fn manager(d: &Path) -> Arc<Manager> {
    Manager::new(Handle::current(), two_networks(), Some(d.join("state.json")), d.to_path_buf(), base())
}

fn job(m: &Manager, id: u64) -> JobView {
    m.view().jobs.into_iter().find(|j| j.id == id).expect("job listed")
}

async fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let t = Instant::now();
    while !cond() {
        assert!(t.elapsed() < Duration::from_secs(15), "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn add(m: &Manager, url: &str) -> u64 {
    m.add(NewDownload { url: url.into(), ..Default::default() }).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_and_counts_data_per_network() {
    let (url, srv) = server(3 * 1024 * 1024, 0).await;
    let d = dir("basic");
    let m = manager(&d);
    let id = add(&m, &url);

    wait_for("done", || job(&m, id).state == State::Done).await;
    let j = job(&m, id);
    assert_eq!(std::fs::read(&j.out).unwrap(), srv.data);
    assert!(j.finished.is_some());
    let v = m.view();
    let used: u64 = v.networks.iter().map(|n| n.used).sum();
    assert!(used >= srv.data.len() as u64, "data use counted: {used}");
    assert!(v.networks.iter().all(|n| n.used > 0), "both networks carried data: {:?}", v.networks);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pause_stops_and_resume_continues() {
    let (url, srv) = server(8 * 1024 * 1024, 4).await;
    let d = dir("pause");
    let m = manager(&d);
    let id = add(&m, &url);

    wait_for("1 MiB done", || job(&m, id).done >= 1 << 20).await;
    m.pause(id);
    assert_eq!(job(&m, id).state, State::Paused);
    tokio::time::sleep(Duration::from_millis(150)).await;
    let done = job(&m, id).done;
    let out = PathBuf::from(job(&m, id).out);
    assert!(dm_core::journal_path(&out).exists(), "journal kept for resuming");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(job(&m, id).done, done, "no progress while paused");
    assert_eq!(job(&m, id).bps, 0.0);

    srv.delay_ms.store(0, SeqCst);
    m.resume(id);
    wait_for("done", || job(&m, id).state == State::Done).await;
    assert_eq!(std::fs::read(&out).unwrap(), srv.data);
    // Counted over both runs: had the second started over, the networks would have
    // carried the first run's megabyte twice.
    let j = job(&m, id);
    let carried: u64 = j.nets.iter().map(|n| n.bytes).sum();
    let total = srv.data.len() as u64;
    assert!(carried >= total && carried < total + (1 << 20), "resumed from the journal: {carried} bytes for {total}");
    let f = j.finished.unwrap();
    assert!(f.secs > 0.0 && f.resumed == 0, "{f:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn runs_one_at_a_time_by_default() {
    let (url, _srv) = server(2 * 1024 * 1024, 1).await;
    let d = dir("queue");
    let m = manager(&d);
    let a = add(&m, &url);
    let b = add(&m, &url);
    assert_ne!(job(&m, a).out, job(&m, b).out, "same URL twice gets two file names");
    assert_eq!(job(&m, a).state, State::Running);
    assert_eq!(job(&m, b).state, State::Queued);

    wait_for("both done", || job(&m, b).state == State::Done).await;
    assert_eq!(job(&m, a).state, State::Done);

    m.set_max_active(2);
    let c = add(&m, &url);
    let e = add(&m, &url);
    assert_eq!((job(&m, c).state, job(&m, e).state), (State::Running, State::Running));
    wait_for("done", || job(&m, e).state == State::Done && job(&m, c).state == State::Done).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turning_a_network_off_moves_the_download_to_the_others() {
    let (url, srv) = server(8 * 1024 * 1024, 3).await;
    let d = dir("netoff");
    let m = manager(&d);
    let id = add(&m, &url);
    wait_for("both networks busy", || job(&m, id).nets.iter().filter(|n| n.bytes > 0).count() == 2).await;

    let net = |j: &JobView, name: &str| j.nets.iter().find(|n| n.name == name).cloned();
    m.set_network("net-b", false);
    assert!(!m.view().networks.iter().find(|n| n.name == "net-b").unwrap().on);
    let a_before = net(&job(&m, id), "net-a").unwrap().bytes;
    let b_before = net(&job(&m, id), "net-b").unwrap().bytes;
    wait_for("restarted on net-a alone", || {
        let j = job(&m, id);
        let (a, b) = (net(&j, "net-a").unwrap(), net(&j, "net-b").unwrap());
        j.state == State::Running && a.bytes > a_before + (256 << 10) && b.connections == 0
    })
    .await;
    // net-b keeps what it carried (totals over runs, its last report included), and
    // carries no more while net-a goes on.
    let b_total = net(&job(&m, id), "net-b").unwrap().bytes;
    assert!(b_total >= b_before);
    let a_now = net(&job(&m, id), "net-a").unwrap().bytes;
    wait_for("net-a goes on", || net(&job(&m, id), "net-a").unwrap().bytes > a_now + (256 << 10)).await;
    assert_eq!(net(&job(&m, id), "net-b").unwrap().bytes, b_total, "net-b carried more after it was turned off");
    srv.delay_ms.store(0, SeqCst);
    wait_for("done", || job(&m, id).state == State::Done).await;
    assert_eq!(std::fs::read(&job(&m, id).out).unwrap(), srv.data);

    m.set_network("net-a", false);
    let w = add(&m, &url);
    assert_eq!(job(&m, w).state, State::Queued, "nothing to download over");
    assert!(job(&m, w).error.is_some());
    m.set_network("net-a", true);
    wait_for("starts once a network is back", || job(&m, w).state == State::Done).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_an_unfinished_download_deletes_its_partial_files() {
    let (url, _srv) = server(8 * 1024 * 1024, 4).await;
    let d = dir("remove");
    let m = manager(&d);
    let id = add(&m, &url);
    wait_for("some progress", || job(&m, id).done > 0).await;
    let out = PathBuf::from(job(&m, id).out);
    m.remove(id);
    assert!(m.view().jobs.is_empty());
    wait_for("partial files gone", || !dm_core::part_path(&out).exists() && !dm_core::journal_path(&out).exists()).await;
    // And nothing writes them back afterwards.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!dm_core::part_path(&out).exists() && !dm_core::journal_path(&out).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queue_survives_a_restart_paused() {
    let (url, srv) = server(8 * 1024 * 1024, 4).await;
    let d = dir("restart");
    let m = manager(&d);
    let id = add(&m, &url);
    m.set_network("net-b", false);
    wait_for("1 MiB done", || job(&m, id).done >= 1 << 20).await;
    m.pause(id);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let used = m.view().networks.iter().find(|n| n.name == "net-a").unwrap().used;
    drop(m);

    let m = manager(&d);
    let j = job(&m, id);
    assert_eq!(j.state, State::Paused);
    assert!(j.done >= 1 << 20);
    let v = m.view();
    assert!(!v.networks.iter().find(|n| n.name == "net-b").unwrap().on, "network choice kept");
    assert_eq!(v.networks.iter().find(|n| n.name == "net-a").unwrap().used, used, "data use kept");
    let next = add(&m, &url);
    assert!(next > id, "ids keep counting up");
    m.pause(next);

    srv.delay_ms.store(0, SeqCst);
    m.resume(id);
    wait_for("done", || job(&m, id).state == State::Done).await;
    assert_eq!(std::fs::read(&j.out).unwrap(), srv.data);
}

/// The app calls `shutdown` from its main thread (outside the runtime) when it closes.
#[test]
fn shutdown_stops_downloads_and_they_come_back_paused() {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap();
    let (url, _srv) = rt.block_on(server(8 * 1024 * 1024, 4));
    let d = dir("shutdown");
    let m = Manager::new(rt.handle().clone(), two_networks(), Some(d.join("state.json")), d.clone(), base());
    let id = m.add(NewDownload { url, ..Default::default() }).unwrap();
    let t = Instant::now();
    while job(&m, id).done < 1 << 20 {
        assert!(t.elapsed() < Duration::from_secs(15), "no progress");
        std::thread::sleep(Duration::from_millis(10));
    }
    let out = PathBuf::from(job(&m, id).out);

    m.shutdown();
    let journal = std::fs::read(dm_core::journal_path(&out)).expect("journal saved");
    let done = job(&m, id).done;
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(job(&m, id).done, done, "still downloading after shutdown");
    assert_eq!(std::fs::read(dm_core::journal_path(&out)).unwrap(), journal, "journal written after shutdown");
    drop(m);

    let m = Manager::new(rt.handle().clone(), two_networks(), Some(d.join("state.json")), d.clone(), base());
    assert_eq!(job(&m, id).state, State::Paused);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bad_input_is_refused() {
    let d = dir("bad");
    let m = manager(&d);
    let bad = |n: NewDownload| m.add(n).unwrap_err();
    assert!(bad(NewDownload { url: "gopher://x/y".into(), ..Default::default() }).contains("http"));
    assert!(
        bad(NewDownload { url: "https://x/y".into(), mirrors: vec!["nope".into()], ..Default::default() })
            .contains("Mirror")
    );
    assert!(bad(NewDownload { url: "https://x/y".into(), sha256: Some("abc".into()), ..Default::default() })
        .contains("SHA-256"));
    assert!(m.view().jobs.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_added_mid_download_joins_in_and_totals_survive_the_restart() {
    let (url, srv) = server(8 * 1024 * 1024, 4).await;
    let (mirror, _m) = server(8 * 1024 * 1024, 4).await;
    let d = dir("add-mirror");
    let m = manager(&d);
    let id = add(&m, &url);
    wait_for("1 MiB done", || job(&m, id).done >= 1 << 20).await;
    let before: u64 = job(&m, id).nets.iter().map(|n| n.bytes).sum();

    m.add_mirrors(id, &[mirror.clone(), url.clone(), " ".into()]).unwrap();
    let j = job(&m, id);
    assert_eq!(j.mirrors, vec![mirror.clone()], "the link itself and blanks aren't added");
    assert_eq!(j.sources.len(), 2);
    assert!(j.sources[0].primary && !j.sources[1].primary);
    wait_for("the new server sends data", || job(&m, id).sources[1].bytes > 0).await;
    let during: u64 = job(&m, id).nets.iter().map(|n| n.bytes).sum();
    assert!(during >= before, "data counted before the restart is kept: {during} < {before}");

    srv.delay_ms.store(0, SeqCst);
    wait_for("done", || job(&m, id).state == State::Done).await;
    let j = job(&m, id);
    assert_eq!(std::fs::read(&j.out).unwrap(), srv.data);
    let by_server: u64 = j.sources.iter().map(|s| s.bytes).sum();
    let by_net: u64 = j.nets.iter().map(|n| n.bytes).sum();
    assert!(by_server >= srv.data.len() as u64 && by_net >= srv.data.len() as u64, "{by_server} / {by_net}");
    assert!(j.sources.iter().all(|s| s.state == "idle" && s.bps == 0.0), "{:?}", j.sources);

    m.remove_mirror(id, &mirror);
    m.remove_mirror(id, &url);
    assert_eq!(job(&m, id).sources.len(), 1, "a mirror can be removed, the link itself can't");
}

/// A server that lists a mirror in a `Link` header, sends a `Digest`, and publishes
/// `<file>.sha256`.
async fn described_server(data: Bytes, mirror: String) -> String {
    use sha2::Digest as _;
    let hex = hex::encode(sha2::Sha256::digest(&data));
    let app = Router::new()
        .route(
            "/file.bin",
            get(move || async move {
                Response::builder()
                    .header(header::CONTENT_LENGTH, data.len())
                    .header(header::LINK, format!("<{mirror}>; rel=duplicate; pri=1; geo=nl"))
                    .body(Body::from(data))
                    .unwrap()
            }),
        )
        .route("/file.bin.sha256", get(move || async move { format!("{hex}  file.bin\n") }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/file.bin")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finds_and_tests_mirrors() {
    use sha2::Digest as _;
    let (mirror, msrv) = server(300 * 1024, 0).await;
    let url = described_server(msrv.data.clone(), mirror.clone()).await;
    let d = dir("find");
    let m = manager(&d);

    let (network, found) = m.find_mirrors(&url, None).await.unwrap();
    assert_eq!(network, "net-a");
    assert_eq!(found.mirrors.len(), 1, "{found:?}");
    assert_eq!(found.mirrors[0].url, mirror);
    assert_eq!(found.mirrors[0].location.as_deref(), Some("NL"));
    assert_eq!(found.sha256.as_deref(), Some(hex::encode(sha2::Sha256::digest(&msrv.data)).as_str()));
    assert_eq!(found.size, Some(msrv.data.len() as u64));

    let gone = mirror.replace("file.bin", "missing/file.bin");
    let (_, tested) = m.test_mirrors(&[mirror.clone(), gone], Some(msrv.data.len() as u64), None).await.unwrap();
    assert!(tested[0].ok && tested[0].size == Some(msrv.data.len() as u64) && tested[0].bps.is_some(), "{:?}", tested[0]);
    assert!(!tested[1].ok && tested[1].problem.is_some(), "{:?}", tested[1]);
    let (_, wrong_size) = m.test_mirrors(&[mirror], Some(5), None).await.unwrap();
    assert!(!wrong_size[0].ok && wrong_size[0].problem.as_deref().unwrap().contains("different"), "{:?}", wrong_size[0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mirror_lists_and_the_lookup_network_are_kept() {
    let d = dir("groups");
    let m = manager(&d);
    assert!(!m.groups().is_empty(), "dm's own list to start with");
    let mine = MirrorGroup { name: "Mine".into(), bases: vec!["https://a.example/pub".into(), "https://b.example/pub/".into()] };
    assert!(m.set_groups(vec![MirrorGroup { bases: vec!["ftp://x".into(), "https://y/".into()], ..mine.clone() }]).is_err());
    m.set_groups(vec![mine]).unwrap();
    m.set_lookup_network(Some("net-b".into()));
    drop(m);

    let m = manager(&d);
    let g = m.groups();
    assert_eq!(g.len(), 1);
    assert_eq!(g[0].bases, vec!["https://a.example/pub/", "https://b.example/pub/"], "bases end with /");
    assert_eq!(m.view().lookup_network.as_deref(), Some("net-b"));
    m.set_groups(Vec::new()).unwrap();
    assert!(m.groups().len() > 1, "an empty list brings dm's own back");
}

#[test]
fn categories_by_extension() {
    assert_eq!(category("a.ISO"), "Disk images");
    assert_eq!(category("movie.mkv"), "Video");
    assert_eq!(category("x.tar.gz"), "Compressed");
    assert_eq!(category("README"), "Other");
}

// ---------------------------------------------------------------------------
// Torrents, over loopback: a librqbit seeder on 127.0.0.1 and the queue's session
// (unbound, no DHT or trackers) told about it.
// ---------------------------------------------------------------------------

use crate::torrents::{NewTorrent, Source};
use librqbit::{ListenerOptions, ManagedTorrent, SessionOptions};

fn local_session_opts() -> SessionOptions {
    SessionOptions {
        dht: None,
        disable_trackers: true,
        disable_local_service_discovery: true,
        ipv4_only: true,
        listen: Some(ListenerOptions {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            ipv4_only: true,
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// A two-file torrent "movie" (3 MiB + 1 MiB) and a session seeding it.
async fn seeder(d: &Path) -> (Vec<u8>, Arc<Session>, SocketAddr, Vec<u8>, Vec<u8>) {
    dm_core::install_tls();
    let src = d.join("seed").join("movie");
    std::fs::create_dir_all(&src).unwrap();
    let a: Vec<u8> = (0..3 * 1024 * 1024).map(|i| (i * 7 % 253) as u8).collect();
    let b: Vec<u8> = (0..1024 * 1024).map(|i| (i * 13 % 241) as u8).collect();
    std::fs::write(src.join("a.bin"), &a).unwrap();
    std::fs::write(src.join("b.bin"), &b).unwrap();
    let made = librqbit::create_torrent(
        &src,
        librqbit::CreateTorrentOptions { name: None, trackers: vec![], piece_length: Some(256 * 1024) },
        &librqbit::spawn_utils::BlockingSpawner::new(2),
    )
    .await
    .unwrap();
    let bytes = made.as_bytes().unwrap().to_vec();
    let s = Session::new_with_opts(d.join("seed"), local_session_opts()).await.unwrap();
    let h = s
        .add_torrent(
            AddTorrent::from_bytes(bytes.clone()),
            Some(AddTorrentOptions { output_folder: Some(src.display().to_string()), overwrite: true, ..Default::default() }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    let t = Instant::now();
    while !h.stats().finished {
        assert!(t.elapsed() < Duration::from_secs(15), "seeder checked its files");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let addr = s.listen_addr().expect("seeder listens");
    (bytes, s, addr, a, b)
}

fn local_torrents(peers: Vec<SocketAddr>) -> TorrentOptions {
    TorrentOptions {
        bind: false,
        dht: false,
        trackers: false,
        listen_ip: Some("127.0.0.1".parse().unwrap()),
        listen_ip6: None,
        natpmp: None,
        initial_peers: peers,
        peer_limit: None,
    }
}

fn add_t(m: &Manager, bytes: &[u8], folder: &Path, only: Option<Vec<usize>>, ratio: f64) -> u64 {
    m.add_torrent(NewTorrent {
        source: Source { bytes: Some(bytes.to_vec()), ..Default::default() },
        folder: Some(folder.display().to_string()),
        only_files: only,
        seed_ratio: ratio,
        seed_time: None,
        paused: false,
    })
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reads_torrent_files_and_magnets() {
    let d = dir("t-info");
    let (bytes, s, ..) = seeder(&d).await;
    let info = torrents::inspect(&Source { bytes: Some(bytes.clone()), ..Default::default() }).unwrap();
    assert_eq!(info.name.as_deref(), Some("movie"));
    assert_eq!(info.total, Some(4 * 1024 * 1024));
    assert!(!info.single_file);
    let mut names: Vec<(String, u64)> = info.files.iter().map(|f| (f.path.clone(), f.size)).collect();
    names.sort();
    assert_eq!(names, vec![("a.bin".into(), 3 * 1024 * 1024), ("b.bin".into(), 1024 * 1024)]);

    let mg = format!("magnet:?xt=urn:btih:{}&dn=Some%20Name&tr=udp%3A%2F%2Ftracker.example%3A1337", info.info_hash);
    let mi = torrents::inspect(&Source { magnet: Some(mg), ..Default::default() }).unwrap();
    assert_eq!(mi.info_hash, info.info_hash);
    assert_eq!(mi.name.as_deref(), Some("Some Name"));
    assert_eq!(mi.trackers, vec!["udp://tracker.example:1337".to_string()]);
    assert!(torrents::inspect(&Source { bytes: Some(b"not a torrent".to_vec()), ..Default::default() }).is_err());
    assert!(torrents::inspect(&Source { magnet: Some("magnet:?dn=x".into()), ..Default::default() }).is_err());
    assert_eq!(torrents::safe_name("..\\evil/name:"), "_evil_name_");
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn torrent_downloads_shares_to_its_ratio_and_is_kept() {
    let d = dir("t-run");
    let (bytes, seed, seed_addr, a, b) = seeder(&d).await;
    let m = manager(&d);
    m.set_torrent_options(local_torrents(vec![seed_addr]));
    let dl = d.join("dl");
    let id = add_t(&m, &bytes, &dl, None, 1.0);

    wait_for("torrent downloaded", || job(&m, id).state == State::Done).await;
    assert_eq!(std::fs::read(dl.join("movie").join("a.bin")).unwrap(), a);
    assert_eq!(std::fs::read(dl.join("movie").join("b.bin")).unwrap(), b);
    let j = job(&m, id);
    assert_eq!(j.kind, "torrent");
    assert_eq!(j.total, Some(4 * 1024 * 1024));
    assert!(j.finished.is_some());
    let t = j.torrent.clone().unwrap();
    assert!(t.seeding, "below ratio 1.0, it keeps sharing");
    assert_eq!(t.network.as_deref(), Some("net-a"), "the torrents' own network");
    assert!(t.files.iter().all(|f| f.done == f.size), "{:?}", t.files);
    let v = m.view();
    assert!(v.networks.iter().find(|n| n.name == "net-a").unwrap().used >= 4 * 1024 * 1024);
    assert_eq!(v.networks.iter().find(|n| n.name == "net-b").unwrap().used, 0);

    // The first seeder leaves; a new peer can only get the data from dm, which uploads
    // it all, reaches ratio 1.0 and stops sharing.
    seed.stop().await;
    let dm_addr = m.swarm.lock().await.as_ref().unwrap().1.listen_addr().unwrap();
    let leech = Session::new_with_opts(d.join("leech"), local_session_opts()).await.unwrap();
    let lh = leech
        .add_torrent(
            AddTorrent::from_bytes(bytes.clone()),
            Some(AddTorrentOptions {
                output_folder: Some(d.join("leech").display().to_string()),
                initial_peers: Some(vec![dm_addr]),
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    wait_for("dm stops sharing at ratio 1.0", || {
        let t = job(&m, id).torrent.unwrap();
        !t.seeding && t.ratio >= 1.0
    })
    .await;
    assert!(lh.stats().finished, "the new peer got everything from dm");
    leech.stop().await;

    // Kept across a restart, with its upload count and a copy of the .torrent.
    let up = job(&m, id).torrent.unwrap().uploaded;
    drop(m);
    let m2 = manager(&d);
    let j = job(&m2, id);
    assert_eq!(j.kind, "torrent");
    assert_eq!(j.state, State::Done);
    assert_eq!(j.torrent.unwrap().uploaded, up);
    assert_eq!(d.join("torrents").read_dir().unwrap().count(), 1, "a copy of the .torrent is kept");
}

/// The pieces (of 256 KiB) a file of the seeder's torrent spans. The files' order in
/// the torrent follows the folder listing, which isn't by name everywhere.
fn pieces_of(bytes: &[u8], path: &str) -> std::ops::Range<usize> {
    let info = torrents::parse_meta(bytes).unwrap();
    let mut files = info.files.clone();
    files.sort_by_key(|f| f.index);
    let start: u64 = files.iter().take_while(|f| f.path != path).map(|f| f.size).sum();
    let size = files.iter().find(|f| f.path == path).unwrap().size;
    let p = 256 * 1024;
    (start / p) as usize..(start + size).div_ceil(p) as usize
}

fn running(m: &Manager, id: u64) -> bool {
    m.lock().jobs.iter().any(|j| j.id == id && j.task.is_some())
}

/// Sharing stops at a time limit, the rules can change after adding (a finished
/// torrent shares again when they allow more), and they are kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sharing_stops_at_its_time_limit_and_the_rules_can_change() {
    let d = dir("t-seedtime");
    let (bytes, seed, seed_addr, ..) = seeder(&d).await;
    let m = manager(&d);
    assert_eq!(m.view().seed_default, SeedRule { ratio: 1.0, time: None });
    assert!(m.set_seed_default(SeedRule { ratio: -1.0, time: None }).is_err());
    assert!(m.set_seed_default(SeedRule { ratio: 1.0, time: Some(0) }).is_err());
    m.set_seed_default(SeedRule { ratio: 2.0, time: Some(3600) }).unwrap();
    m.set_torrent_options(local_torrents(vec![seed_addr]));
    let id = m
        .add_torrent(NewTorrent {
            source: Source { bytes: Some(bytes.clone()), ..Default::default() },
            folder: Some(d.join("dl").display().to_string()),
            only_files: None,
            // Nobody downloads from dm here, so only the time limit can end the sharing.
            seed_ratio: 1.0,
            seed_time: Some(2),
            paused: false,
        })
        .unwrap();
    wait_for("finished and sharing", || job(&m, id).torrent.unwrap().seeding).await;
    let t0 = Instant::now();
    wait_for("sharing stopped at its time limit", || job(&m, id).state == State::Done && !running(&m, id)).await;
    let took = t0.elapsed();
    let t = job(&m, id).torrent.unwrap();
    assert!(!t.seeding && t.seeded_secs >= 2.0, "{t:?}");
    assert!(took < Duration::from_secs(8), "stopped {took:?} after it began sharing");

    // A longer limit: it shares again, and the time shared so far counts.
    m.set_seeding(id, SeedRule { ratio: 1.0, time: Some(3600) }).unwrap();
    wait_for("sharing again", || job(&m, id).torrent.unwrap().seeding).await;
    // Sharing for longer than the limit allows: it stops.
    m.set_seeding(id, SeedRule { ratio: 1.0, time: Some(1) }).unwrap();
    wait_for("sharing stopped again", || !job(&m, id).torrent.unwrap().seeding && !running(&m, id)).await;
    assert!(m.set_seeding(id, SeedRule { ratio: f64::NAN, time: None }).is_err());
    let seeded = job(&m, id).torrent.unwrap().seeded_secs;
    drop(m);
    let m = manager(&d);
    let t = job(&m, id).torrent.unwrap();
    assert_eq!((t.seed_ratio, t.seed_time), (1.0, Some(1)), "kept");
    assert!((t.seeded_secs - seeded).abs() < 0.5, "time shared is kept: {} vs {seeded}", t.seeded_secs);
    assert_eq!(m.view().seed_default, SeedRule { ratio: 2.0, time: Some(3600) }, "default kept");
    seed.stop().await;
}

/// Fast resume: a torrent started again (after dm restarts, here to share again)
/// trusts the pieces it noted, checking a sample, instead of reading all its files.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_started_again_trusts_the_pieces_it_noted() {
    let d = dir("t-resume");
    let (bytes, seed, seed_addr, ..) = seeder(&d).await;
    let m = manager(&d);
    m.set_torrent_options(local_torrents(vec![seed_addr]));
    let id = add_t(&m, &bytes, &d.join("dl"), None, 1.0);
    wait_for("torrent downloaded", || job(&m, id).state == State::Done).await;
    let hash = job(&m, id).torrent.unwrap().info_hash;
    // 16 pieces of 256 KiB: two bytes, all set.
    let noted = torrents::pieces_file(&d, &hash).unwrap();
    wait_for("pieces noted", || std::fs::read(&noted).is_ok_and(|b| b == [0xff, 0xff])).await;
    m.pause(id);
    wait_for("session stopped", || m.swarm.try_lock().is_ok_and(|s| s.is_none())).await;
    drop(m);
    // The only peer leaves. The note now says b.bin's last piece is missing, though
    // it is on disk: only a torrent that trusts its note thinks so.
    seed.stop().await;
    let last = pieces_of(&bytes, "b.bin").end - 1;
    let mut note = [0xffu8, 0xff];
    note[last / 8] &= !(0x80 >> (last % 8));
    // A new file renamed over the note: the old one's last flush (librqbit writes it
    // out when the torrent is dropped, perhaps after this) goes to the file replaced.
    let edited = noted.with_extension("edited");
    std::fs::write(&edited, note).unwrap();
    std::fs::rename(&edited, &noted).unwrap();
    let b_done = |m: &Manager| {
        let t = job(m, id).torrent.unwrap();
        (t.checking, t.files.iter().find(|f| f.path == "b.bin").unwrap().done)
    };

    let m = manager(&d);
    m.set_torrent_options(local_torrents(vec![]));
    m.resume(id);
    wait_for("the note loaded: b.bin lacks its last piece", || b_done(&m) == (false, 768 * 1024)).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(b_done(&m), (false, 768 * 1024), "the files weren't all checked again");

    // Without the note, it checks every file, finds every piece and notes them again.
    m.pause(id);
    wait_for("session stopped", || m.swarm.try_lock().is_ok_and(|s| s.is_none())).await;
    std::fs::remove_file(&noted).unwrap();
    m.resume(id);
    wait_for("every piece found", || b_done(&m) == (false, 1024 * 1024)).await;
    wait_for("pieces noted after a full check", || std::fs::read(&noted).is_ok_and(|b| b == [0xff, 0xff])).await;

    // Removing the torrent removes what was noted.
    m.remove(id);
    wait_for("noted pieces removed", || !noted.exists()).await;
}

/// Force re-check: a damaged piece is found (the quick check of fast resume might
/// miss it), fetched again, and the torrent is finished once more. With nothing wrong,
/// it is finished as it was, without a second notice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_recheck_finds_a_damaged_piece_and_fetches_it_again() {
    let d = dir("t-recheck");
    let (bytes, seed, seed_addr, _, b) = seeder(&d).await;
    let m = manager(&d);
    let seen: Arc<std::sync::Mutex<Vec<Notice>>> = Default::default();
    let s2 = seen.clone();
    m.on_notice(Arc::new(move |n| s2.lock().unwrap().push(n)));
    m.set_torrent_options(local_torrents(vec![seed_addr]));
    let id = add_t(&m, &bytes, &d.join("dl"), None, 0.0);
    wait_for("torrent downloaded", || job(&m, id).state == State::Done && !running(&m, id)).await;
    let first = job(&m, id).finished.clone();

    // Nothing wrong: checked, and finished as before.
    m.recheck(id).unwrap();
    wait_for("checked", || running(&m, id)).await;
    wait_for("finished again", || job(&m, id).state == State::Done && !running(&m, id)).await;
    assert_eq!(job(&m, id).finished, first, "its download figures stay");
    assert_eq!(seen.lock().unwrap().len(), 1, "one notice: {:?}", seen.lock().unwrap());

    // Damage the middle of b.bin (a piece fast resume would most likely not sample).
    let f = d.join("dl").join("movie").join("b.bin");
    let mut damaged = b.clone();
    damaged[600 * 1024..601 * 1024].fill(0);
    std::fs::write(&f, &damaged).unwrap();
    m.recheck(id).unwrap();
    wait_for("downloading the damaged piece again, then finished", || {
        job(&m, id).state == State::Done && !running(&m, id) && std::fs::read(&f).is_ok_and(|x| x == b)
    })
    .await;
    assert_eq!(seen.lock().unwrap().len(), 2, "finished again after fetching: {:?}", seen.lock().unwrap());
    assert!(m.recheck(999).is_err());
    seed.stop().await;
}

/// Files chosen again after adding: a finished torrent fetches the new ones.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_can_be_chosen_again_after_adding() {
    let d = dir("t-files");
    let (bytes, seed, seed_addr, a, b) = seeder(&d).await;
    let info = torrents::parse_meta(&bytes).unwrap();
    let idx = |p: &str| info.files.iter().find(|f| f.path == p).unwrap().index;
    let m = manager(&d);
    m.set_torrent_options(local_torrents(vec![seed_addr]));
    let id = add_t(&m, &bytes, &d.join("dl"), Some(vec![idx("a.bin")]), 0.0);
    wait_for("a.bin downloaded", || job(&m, id).state == State::Done && !running(&m, id)).await;
    assert!(m.set_files(id, vec![]).is_err());
    assert!(m.set_files(id, vec![99]).is_err());

    m.set_files(id, vec![idx("a.bin"), idx("b.bin")]).unwrap();
    assert_eq!(job(&m, id).total, Some(4 * 1024 * 1024));
    wait_for("b.bin downloaded too", || job(&m, id).state == State::Done && !running(&m, id)).await;
    let dl = d.join("dl").join("movie");
    assert_eq!(std::fs::read(dl.join("a.bin")).unwrap(), a);
    assert_eq!(std::fs::read(dl.join("b.bin")).unwrap(), b);
    assert!(job(&m, id).torrent.unwrap().files.iter().all(|f| f.wanted));

    // Leaving a file out keeps it on disk.
    m.set_files(id, vec![idx("b.bin")]).unwrap();
    assert_eq!(job(&m, id).total, Some(1024 * 1024));
    assert_eq!(job(&m, id).state, State::Done);
    assert!(dl.join("a.bin").exists());
    seed.stop().await;
}

/// Moving a web download: a finished file moves at once, and a move onto a file already
/// there is refused with the file left where it was; a paused one's partial file and
/// journal move with it, so it goes on from where it was; a running one stops, moves
/// and finishes at the new place.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn web_downloads_move_to_another_folder() {
    let d = dir("w-move");
    let m = manager(&d);
    let used = |m: &Manager| m.view().networks.iter().map(|n| n.used).sum::<u64>();

    // Finished.
    let (url, srv) = server(3 * 1024 * 1024, 0).await;
    let id = add(&m, &url);
    wait_for("done", || job(&m, id).state == State::Done).await;
    let old = PathBuf::from(job(&m, id).out);
    let name = old.file_name().unwrap().to_owned();
    assert!(m.move_download(id, "relative").is_err());
    m.move_download(id, &d.join("moved").display().to_string()).unwrap();
    wait_for("moved", || !job(&m, id).moving).await;
    let j = job(&m, id);
    assert_eq!((j.state, PathBuf::from(&j.out), j.move_error), (State::Done, d.join("moved").join(&name), None));
    assert_eq!(std::fs::read(d.join("moved").join(&name)).unwrap(), srv.data);
    assert!(!old.exists(), "the file left its old folder");
    // Onto a file of that name: refused, nothing moves.
    std::fs::create_dir_all(d.join("full")).unwrap();
    std::fs::write(d.join("full").join(&name), b"other").unwrap();
    let err = m.move_download(id, &d.join("full").display().to_string()).unwrap_err();
    assert!(err.contains("already there"), "{err}");
    assert!(!job(&m, id).moving);
    assert_eq!(std::fs::read(d.join("moved").join(&name)).unwrap(), srv.data);
    assert_eq!(std::fs::read(d.join("full").join(&name)).unwrap(), b"other");
    assert_eq!(PathBuf::from(job(&m, id).out), d.join("moved").join(&name));
    m.remove(id);

    // Paused halfway: its partial file and journal move, and it goes on from there.
    let (url, srv) = server(8 * 1024 * 1024, 4).await;
    let id = add(&m, &url);
    wait_for("half done", || job(&m, id).done >= 4 << 20).await;
    m.pause(id);
    tokio::time::sleep(Duration::from_millis(150)).await;
    let old = PathBuf::from(job(&m, id).out);
    let name = old.file_name().unwrap().to_owned();
    // The name it will finish as is taken there (by a file, or another download's):
    // refused now rather than failing at the end; its files stay.
    std::fs::write(d.join("full").join(&name), b"other").unwrap();
    let err = m.move_download(id, &d.join("full").display().to_string()).unwrap_err();
    assert!(err.contains("already there"), "{err}");
    std::fs::remove_file(d.join("full").join(&name)).unwrap();
    let other = m.add(NewDownload { url: url.clone(), folder: Some(d.join("full").display().to_string()), ..Default::default() }).unwrap();
    m.pause(other);
    assert_eq!(PathBuf::from(job(&m, other).out), d.join("full").join(&name));
    let err = m.move_download(id, &d.join("full").display().to_string()).unwrap_err();
    assert!(err.contains("already there"), "{err}");
    m.remove(other);
    assert!(dm_core::part_path(&old).exists() && dm_core::journal_path(&old).exists());
    let before = used(&m);
    m.move_download(id, &d.join("moved2").display().to_string()).unwrap();
    wait_for("moved", || !job(&m, id).moving).await;
    let new = d.join("moved2").join(&name);
    assert_eq!(PathBuf::from(job(&m, id).out), new);
    assert!(dm_core::part_path(&new).exists() && dm_core::journal_path(&new).exists(), "partial file and journal moved");
    assert!(!dm_core::part_path(&old).exists() && !dm_core::journal_path(&old).exists(), "and left the old folder");
    srv.delay_ms.store(0, SeqCst);
    m.resume(id);
    wait_for("done", || job(&m, id).state == State::Done).await;
    assert_eq!(std::fs::read(&new).unwrap(), srv.data);
    let again = used(&m) - before;
    assert!(again < 6 << 20, "it went on from where it was: fetched {again} bytes of 8 MiB after the move");
    assert!(!old.exists());
    m.remove(id);

    // Running: it stops, moves, and finishes at the new place.
    let (url, srv) = server(8 * 1024 * 1024, 4).await;
    let id = add(&m, &url);
    wait_for("started", || job(&m, id).done >= 1 << 20).await;
    let old = PathBuf::from(job(&m, id).out);
    let name = old.file_name().unwrap().to_owned();
    m.move_download(id, &d.join("moved3").display().to_string()).unwrap();
    assert!(job(&m, id).moving);
    srv.delay_ms.store(0, SeqCst);
    wait_for("finished at the new place", || job(&m, id).state == State::Done).await;
    let new = d.join("moved3").join(&name);
    assert_eq!(PathBuf::from(job(&m, id).out), new);
    assert_eq!(std::fs::read(&new).unwrap(), srv.data);
    assert!(!old.exists() && !dm_core::part_path(&old).exists() && !dm_core::journal_path(&old).exists());
}

/// A web download's files are moved together, a stream's folder of segments included,
/// or not at all.
#[test]
fn files_and_folders_move_into_a_folder_all_or_none() {
    let d = dir("w-move-files");
    let (a, seg) = (d.join("a.mp4.dmpart"), d.join("a.mp4.dm-hls"));
    std::fs::write(&a, b"part").unwrap();
    std::fs::create_dir_all(seg.join("inner")).unwrap();
    std::fs::write(seg.join("0.seg"), b"zero").unwrap();
    std::fs::write(seg.join("inner").join("1.seg"), b"one").unwrap();
    let to = d.join("to");
    std::fs::create_dir_all(&to).unwrap();
    // The folder's name is already there: neither moves.
    std::fs::create_dir_all(to.join("a.mp4.dm-hls")).unwrap();
    let err = move_into_folder(&[a.clone(), seg.clone()], &to).unwrap_err();
    assert!(err.contains("already there"), "{err}");
    assert!(a.exists() && seg.join("0.seg").exists() && !to.join("a.mp4.dmpart").exists());
    std::fs::remove_dir(to.join("a.mp4.dm-hls")).unwrap();
    move_into_folder(&[a.clone(), seg.clone()], &to).unwrap();
    assert_eq!(std::fs::read(to.join("a.mp4.dmpart")).unwrap(), b"part");
    assert_eq!(std::fs::read(to.join("a.mp4.dm-hls").join("inner").join("1.seg")).unwrap(), b"one");
    assert!(!a.exists() && !seg.exists());
}

/// Moving a torrent's files: a finished one moves at once; a running one stops, moves
/// and finishes at the new place; a move that would overwrite a file is refused, and
/// everything stays where it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn torrents_move_to_another_folder() {
    let d = dir("t-move");
    let (bytes, seed, seed_addr, a, b) = seeder(&d).await;
    let m = manager(&d);
    m.set_torrent_options(local_torrents(vec![seed_addr]));
    let moving = |m: &Manager, id: u64| job(m, id).moving;

    let id = add_t(&m, &bytes, &d.join("dl"), None, 0.0);
    wait_for("downloaded", || job(&m, id).state == State::Done && !running(&m, id)).await;
    assert!(m.move_download(id, "relative").is_err());
    m.move_download(id, &d.join("moved").display().to_string()).unwrap();
    wait_for("moved", || !moving(&m, id)).await;
    let to = d.join("moved").join("movie");
    assert_eq!(std::fs::read(to.join("a.bin")).unwrap(), a);
    assert_eq!(std::fs::read(to.join("b.bin")).unwrap(), b);
    assert!(!d.join("dl").join("movie").exists(), "the old folder, left empty, goes");
    let j = job(&m, id);
    assert_eq!((j.state, PathBuf::from(&j.out)), (State::Done, to.clone()));
    assert_eq!(j.move_error, None);

    // b.bin is already at the new place: nothing moves.
    let full = d.join("full").join("movie");
    std::fs::create_dir_all(&full).unwrap();
    std::fs::write(full.join("b.bin"), b"other").unwrap();
    m.move_download(id, &d.join("full").display().to_string()).unwrap();
    wait_for("refused", || !moving(&m, id)).await;
    let err = job(&m, id).move_error.expect("an error");
    assert!(err.contains("already there"), "{err}");
    assert_eq!(std::fs::read(to.join("a.bin")).unwrap(), a);
    assert!(!full.join("a.bin").exists());
    assert_eq!(PathBuf::from(job(&m, id).out), to);
    m.remove(id);
    wait_for("removed", || m.swarm.try_lock().is_ok_and(|s| s.is_none())).await;

    // Moved while it downloads (slowly, so it is still running).
    m.set_torrent_limits(SpeedLimits { down: Some(1024 * 1024), up: None }).unwrap();
    let id = add_t(&m, &bytes, &d.join("dl2"), None, 0.0);
    wait_for("started", || job(&m, id).done >= 512 * 1024).await;
    m.move_download(id, &d.join("moved2").display().to_string()).unwrap();
    assert!(moving(&m, id));
    wait_for("finished at the new place", || job(&m, id).state == State::Done && !running(&m, id)).await;
    let to = d.join("moved2").join("movie");
    assert_eq!(std::fs::read(to.join("a.bin")).unwrap(), a);
    assert_eq!(std::fs::read(to.join("b.bin")).unwrap(), b);
    assert!(!d.join("dl2").join("movie").exists());
    seed.stop().await;
}

/// A torrent's own speed limit holds it back, and lifting it while it runs takes effect
/// at once (librqbit patch: it had no way to change a running torrent's limits).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_has_its_own_speed_limits() {
    let d = dir("t-limit");
    let (bytes, seed, seed_addr, a, b) = seeder(&d).await;
    let m = manager(&d);
    m.set_torrent_options(local_torrents(vec![seed_addr]));
    let id = add_t(&m, &bytes, &d.join("dl"), None, 0.0);
    m.pause(id);
    let slow = SpeedLimits { down: Some(128 * 1024), up: Some(64 * 1024) };
    assert!(m.set_torrent_limit(id, SpeedLimits { down: Some(1024), up: None }).is_err(), "below 16 KiB/s");
    assert!(m.set_limit(id, Some(64 * 1024)).is_err(), "not the web downloads' limit");
    m.set_torrent_limit(id, slow).unwrap();
    assert_eq!(job(&m, id).torrent.unwrap().limits, slow);

    m.resume(id);
    wait_for("started", || job(&m, id).done > 0).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    // 128 KiB/s for 3 s, and a second's worth that the limiter lets through at once.
    let done = job(&m, id).done;
    assert!(done <= 640 * 1024, "held back: {done} bytes after 3 s");

    // At 128 KiB/s the rest would take over 25 s: longer than wait_for waits.
    m.set_torrent_limit(id, SpeedLimits::default()).unwrap();
    wait_for("finished once the limit is lifted", || job(&m, id).state == State::Done).await;
    let dl = d.join("dl").join("movie");
    assert_eq!(std::fs::read(dl.join("a.bin")).unwrap(), a);
    assert_eq!(std::fs::read(dl.join("b.bin")).unwrap(), b);

    // Kept with the queue.
    m.set_torrent_limit(id, slow).unwrap();
    drop(m);
    let m = manager(&d);
    assert_eq!(job(&m, id).torrent.unwrap().limits, slow);
    seed.stop().await;
}

/// The watch folder: .torrent files saved there are added (and renamed .added); one
/// that isn't a torrent is renamed .invalid and said why; other files stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn torrents_saved_in_the_watch_folder_are_added() {
    let d = dir("t-watch");
    let (bytes, seed, seed_addr, a, _) = seeder(&d).await;
    let m = manager(&d);
    m.set_torrent_options(local_torrents(vec![seed_addr]));
    m.set_folder(Some(d.join("dl").display().to_string()), false).unwrap();
    m.set_seed_default(SeedRule { ratio: 0.0, time: None }).unwrap();
    assert!(m.set_watch_folder(Some("relative".into())).is_err());
    let w = d.join("watch");
    m.set_watch_folder(Some(w.display().to_string())).unwrap();
    assert!(w.is_dir(), "made if missing");
    std::fs::write(w.join("movie.torrent"), &bytes).unwrap();
    std::fs::write(w.join("bad.torrent"), b"not a torrent").unwrap();
    std::fs::write(w.join("notes.txt"), b"left alone").unwrap();

    wait_for("added", || m.view().jobs.len() == 1).await;
    wait_for("renamed", || w.join("movie.torrent.added").exists() && w.join("bad.torrent.invalid").exists()).await;
    assert!(!w.join("movie.torrent").exists() && w.join("notes.txt").exists());
    let err = m.view().watch_error.expect("why bad.torrent wasn't added");
    assert!(err.starts_with("bad.torrent: "), "{err}");
    let id = m.view().jobs[0].id;
    wait_for("downloaded", || job(&m, id).state == State::Done && !running(&m, id)).await;
    assert_eq!(std::fs::read(d.join("dl").join("movie").join("a.bin")).unwrap(), a);
    assert_eq!(job(&m, id).torrent.unwrap().seed_ratio, 0.0, "the default sharing rule");

    // The same torrent again: not added twice, but taken out of the way.
    std::fs::write(w.join("again.torrent"), &bytes).unwrap();
    wait_for("taken", || w.join("again.torrent.added").exists()).await;
    assert_eq!(m.view().jobs.len(), 1);

    drop(m);
    let m = manager(&d);
    assert_eq!(m.view().watch, Some(w.display().to_string()), "kept");
    m.set_watch_folder(None).unwrap();
    assert_eq!(m.view().watch, None);
    seed.stop().await;
}

/// A session of librqbit's own on [::1] for the "movie" torrent: seeding the files in
/// `seed/movie` if `folder` is None, else downloading into it from `peers`.
async fn v6_session(d: &Path, bytes: &[u8], folder: Option<PathBuf>, peers: Vec<SocketAddr>) -> (Arc<Session>, Arc<ManagedTorrent>) {
    let so = SessionOptions {
        ipv4_only: false,
        listen: Some(ListenerOptions { listen_addr: "[::1]:0".parse().unwrap(), ipv4_only: false, ..Default::default() }),
        ..local_session_opts()
    };
    let s = Session::new_with_opts(d.join("v6"), so).await.unwrap();
    let out = folder.clone().unwrap_or_else(|| d.join("seed").join("movie"));
    let opts = AddTorrentOptions {
        output_folder: Some(out.display().to_string()),
        overwrite: true,
        initial_peers: (!peers.is_empty()).then_some(peers),
        ..Default::default()
    };
    let h = s.add_torrent(AddTorrent::from_bytes(bytes.to_vec()), Some(opts)).await.unwrap().into_handle().unwrap();
    if folder.is_none() {
        wait_for("the IPv6 seeder checked its files", || h.stats().finished).await;
    }
    (s, h)
}

/// IPv6 peers: with IPv6 on, dm downloads from a peer at an IPv6 address and takes
/// peers that connect over IPv6; a connection sent to an address that isn't the
/// network's own is dropped. (All over [::1].)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn torrents_reach_ipv6_peers_both_ways() {
    let d = dir("t-ipv6");
    let (bytes, seed, ..) = seeder(&d).await;
    seed.stop().await;
    let (s6, _) = v6_session(&d, &bytes, None, vec![]).await;
    let s6_addr = s6.listen_addr().unwrap();
    assert!(s6_addr.is_ipv6(), "{s6_addr}");
    let m = manager(&d);
    let opts = |v6: Option<&str>| TorrentOptions { listen_ip6: v6.map(|a| a.parse().unwrap()), ..local_torrents(vec![s6_addr]) };

    // IPv6 off: the only peer is never tried.
    m.set_torrent_options(opts(None));
    let id = add_t(&m, &bytes, &d.join("dl"), None, 1.0);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(job(&m, id).done, 0, "no IPv6 peer while IPv6 is off");
    m.pause(id);
    wait_for("stopped", || m.swarm.try_lock().is_ok_and(|s| s.is_none())).await;

    // On: it downloads from it, then shares (ratio 1).
    m.set_torrent_options(opts(Some("::1")));
    m.resume(id);
    wait_for("downloaded over IPv6", || job(&m, id).state == State::Done && running(&m, id)).await;
    s6.stop().await;

    // A peer connecting to dm over IPv6 gets the files.
    let port = m.view().listening.expect("dm listens");
    let (l1, h1) = v6_session(&d, &bytes, Some(d.join("leech1")), vec![SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port))]).await;
    wait_for("the IPv6 peer downloaded from dm", || h1.stats().finished).await;
    l1.stop().await;

    // Allowed only on another address: the same connection is dropped. (It shared its
    // ratio with that peer: a higher one starts it again.)
    m.pause(id);
    wait_for("stopped", || m.swarm.try_lock().is_ok_and(|s| s.is_none())).await;
    m.set_torrent_options(opts(Some("2001:db8::1")));
    m.set_seeding(id, SeedRule { ratio: 10.0, time: None }).unwrap();
    wait_for("sharing again", || running(&m, id) && m.view().listening.is_some()).await;
    let port = m.view().listening.unwrap();
    let (l2, h2) = v6_session(&d, &bytes, Some(d.join("leech2")), vec![SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port))]).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(h2.stats().progress_bytes, 0, "a connection to an address not allowed got data");
    l2.stop().await;
}

/// A NAT-PMP router on 127.0.0.1 (PCP gets "unsupported version", as RFC 6886 says, so
/// dm falls back to NAT-PMP): answers with result `code`, public address
/// 203.0.113.5 and public ports 1000 above those asked for. Keeps each mapping request
/// as (op, inside port, lifetime).
async fn natpmp_router(code: Arc<AtomicU64>) -> (SocketAddr, Arc<std::sync::Mutex<Vec<(u8, u16, u32)>>>) {
    let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = sock.local_addr().unwrap();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 64];
        while let Ok((n, from)) = sock.recv_from(&mut buf).await {
            if buf[0] != 0 {
                let _ = sock.send_to(&[0, buf[1] | 0x80, 0, 1, 0, 0, 0, 7], from).await;
                continue;
            }
            let c = (code.load(SeqCst) as u16).to_be_bytes();
            let mut r = vec![0, buf[1] | 0x80, c[0], c[1], 0, 0, 0, 7];
            match buf[1] {
                0 if n >= 2 => r.extend([203, 0, 113, 5]),
                1 | 2 if n >= 12 => {
                    let inside = u16::from_be_bytes([buf[4], buf[5]]);
                    let life = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
                    seen2.lock().unwrap().push((buf[1], inside, life));
                    let outside = if life == 0 { 0 } else { inside.wrapping_add(1000) };
                    r.extend(inside.to_be_bytes());
                    r.extend(outside.to_be_bytes());
                    r.extend(life.to_be_bytes());
                }
                _ => continue,
            }
            let _ = sock.send_to(&r, from).await;
        }
    });
    (addr, seen)
}

/// The torrents' port is forwarded by NAT-PMP while torrents run (TCP and UDP, for an
/// hour at a time), and the router is told when they stop. Settings shows what it said.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_router_is_asked_by_natpmp_to_forward_the_port() {
    let d = dir("t-natpmp");
    let (bytes, seed, seed_addr, ..) = seeder(&d).await;
    let code = Arc::new(AtomicU64::new(0));
    let (router, seen) = natpmp_router(code.clone()).await;
    let m = manager(&d);
    m.set_torrent_options(TorrentOptions { natpmp: Some(router), ..local_torrents(vec![seed_addr]) });
    let id = add_t(&m, &bytes, &d.join("dl"), None, 1.0);
    wait_for("listening", || m.view().listening.is_some()).await;
    let port = m.view().listening.unwrap();
    let want = format!("the router forwards 203.0.113.5:{} (NAT-PMP)", port.wrapping_add(1000));
    wait_for("forwarded", || m.view().forwarded.as_deref() == Some(want.as_str())).await;
    assert_eq!(*seen.lock().unwrap(), [(2, port, 3600), (1, port, 3600)]);

    // Torrents stop: the mappings are deleted.
    m.remove(id);
    wait_for("deleted", || seen.lock().unwrap().len() == 4).await;
    assert_eq!(seen.lock().unwrap()[2..], [(2, port, 0), (1, port, 0)]);
    wait_for("cleared", || m.view().forwarded.is_none()).await;

    // A router that refuses says why.
    code.store(2, SeqCst);
    let id = add_t(&m, &bytes, &d.join("dl2"), None, 1.0);
    wait_for("refused", || m.view().forwarded.is_some_and(|f| f.contains("refused NAT-PMP: not allowed"))).await;
    m.remove(id);
    wait_for("stopped", || m.swarm.try_lock().is_ok_and(|s| s.is_none())).await;

    // Forwarding off: the router isn't asked.
    seen.lock().unwrap().clear();
    m.set_listen(Listen { port: None, upnp: false }).unwrap();
    let id = add_t(&m, &bytes, &d.join("dl3"), None, 1.0);
    wait_for("listening", || m.view().listening.is_some()).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(seen.lock().unwrap().is_empty() && m.view().forwarded.is_none());
    m.remove(id);
    seed.stop().await;
}

/// Priorities: files of high priority download first, set before starting or while
/// running. (librqbit takes files one after another, so the order shows.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn high_priority_files_download_first() {
    let d = dir("t-prio");
    let (bytes, seed, seed_addr, ..) = seeder(&d).await;
    let info = torrents::parse_meta(&bytes).unwrap();
    let idx = |p: &str| info.files.iter().find(|f| f.path == p).unwrap().index;
    let m = manager(&d);
    m.set_torrent_options(local_torrents(vec![seed_addr]));
    // Slow enough that the order shows: a.bin (3 MiB) takes 6 s, b.bin (1 MiB) 2 s.
    m.set_torrent_limits(SpeedLimits { down: Some(512 * 1024), up: None }).unwrap();
    let done = |m: &Manager, id: u64, p: &str| {
        let f = job(m, id).torrent.unwrap().files.into_iter().find(|f| f.path == p).unwrap();
        (f.done, f.size)
    };

    // Set before it starts: b.bin (after a.bin by name) comes first.
    let id = m
        .add_torrent(NewTorrent {
            source: Source { bytes: Some(bytes.clone()), ..Default::default() },
            folder: Some(d.join("dl").display().to_string()),
            only_files: None,
            seed_ratio: 0.0,
            seed_time: None,
            paused: true,
        })
        .unwrap();
    m.set_priority(id, vec![idx("b.bin")], Priority::High).unwrap();
    assert!(m.set_priority(id, vec![99], Priority::High).is_err());
    assert_eq!(job(&m, id).torrent.unwrap().files.iter().find(|f| f.path == "b.bin").unwrap().priority, Priority::High);
    m.resume(id);
    wait_for("b.bin first", || { let (d, s) = done(&m, id, "b.bin"); d == s }).await;
    let (a_done, a_size) = done(&m, id, "a.bin");
    assert!(a_done < a_size, "a.bin waits: {a_done} of {a_size}");
    m.remove(id);
    wait_for("removed", || m.swarm.try_lock().is_ok_and(|s| s.is_none())).await;

    // Changed while it runs: a.bin goes last, so b.bin comes next.
    let id = add_t(&m, &bytes, &d.join("dl2"), None, 0.0);
    wait_for("a.bin started", || done(&m, id, "a.bin").0 >= 512 * 1024).await;
    m.set_priority(id, vec![idx("a.bin")], Priority::Low).unwrap();
    wait_for("b.bin next", || { let (d, s) = done(&m, id, "b.bin"); d == s }).await;
    let (a_done, a_size) = done(&m, id, "a.bin");
    assert!(a_done < a_size, "a.bin waits: {a_done} of {a_size}");
    seed.stop().await;
}

/// A tracker that counts announces and knows no peers.
async fn counting_tracker() -> (String, Arc<AtomicU64>) {
    let (addr, n) = counting_tracker_on("127.0.0.1:0").await;
    (format!("http://{addr}/announce"), n)
}

async fn counting_tracker_on(bind: &str) -> (SocketAddr, Arc<AtomicU64>) {
    let n = Arc::new(AtomicU64::new(0));
    let n2 = n.clone();
    let app = Router::new().route(
        "/announce",
        get(move || {
            let n = n2.clone();
            async move {
                n.fetch_add(1, SeqCst);
                Bytes::from_static(b"d8:intervali1800e5:peers0:e")
            }
        }),
    );
    let l = tokio::net::TcpListener::bind(bind).await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (addr, n)
}

/// Windows: a session bound to an IPv4 address reaches HTTP trackers over IPv4 only.
/// There the client is pinned by its source address alone (Windows has no `interface()`
/// in reqwest), so a tracker's IPv6 address would be reached unbound, over the default
/// route (perhaps a phone's). hyper-util drops the other family's addresses when a
/// source address is set; this keeps that true. "localhost" has both addresses, and a
/// tracker listening on [::1] alone is never asked.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ipv4_bound_session_asks_trackers_over_ipv4_only() {
    let d = dir("t-family");
    let (bytes, seed, ..) = seeder(&d).await;
    seed.stop().await;
    let both: Vec<SocketAddr> = tokio::net::lookup_host(("localhost", 0)).await.unwrap().collect();
    assert!(both.iter().any(|a| a.is_ipv4()) && both.iter().any(|a| a.is_ipv6()), "localhost is {both:?}");
    let (v6, on_v6) = counting_tracker_on("[::1]:0").await;
    let (v4, on_v4) = counting_tracker_on("127.0.0.1:0").await;
    let session = |dl: PathBuf| {
        Session::new_with_opts(
            dl,
            SessionOptions {
                bind_local_ip: Some(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST)),
                listen: None,
                dht: None,
                disable_local_service_discovery: true,
                fastresume: false,
                persistence: None,
                ..Default::default()
            },
        )
    };
    let add = |port: u16| librqbit::AddTorrentOptions {
        dm_trackers: Some(vec![format!("http://localhost:{port}/announce")]),
        overwrite: true,
        ..Default::default()
    };
    let s = session(d.join("dl")).await.unwrap();
    s.add_torrent(librqbit::AddTorrent::from_bytes(bytes.clone()), Some(add(v6.port()))).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(on_v6.load(SeqCst), 0, "the IPv6-only tracker was reached");
    s.stop().await;

    // The same with the tracker on 127.0.0.1: it is asked (so the test can tell).
    let s = session(d.join("dl2")).await.unwrap();
    s.add_torrent(librqbit::AddTorrent::from_bytes(bytes.clone()), Some(add(v4.port()))).await.unwrap();
    wait_for("the IPv4 tracker asked", || on_v4.load(SeqCst) > 0).await;
    s.stop().await;
}

/// Trackers can be added to and removed from a torrent, and are kept; the pieces it
/// has are shown.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trackers_can_be_changed_and_the_pieces_are_shown() {
    let d = dir("t-trackers");
    let (bytes, seed, seed_addr, ..) = seeder(&d).await;
    let (tracker, announces) = counting_tracker().await;
    let info = torrents::parse_meta(&bytes).unwrap();
    let ib = info.files.iter().find(|f| f.path == "b.bin").unwrap().index;
    let m = manager(&d);
    m.set_torrent_options(TorrentOptions { trackers: true, ..local_torrents(vec![seed_addr]) });
    // Only b.bin, 4 of the 16 pieces; ratio 1 keeps it running.
    let id = add_t(&m, &bytes, &d.join("dl"), Some(vec![ib]), 1.0);
    wait_for("b.bin downloaded and sharing", || job(&m, id).torrent.unwrap().seeding).await;
    let t = job(&m, id).torrent.unwrap();
    assert_eq!(t.piece_count, 16);
    let b_pieces = pieces_of(&bytes, "b.bin");
    let want: Vec<u8> = (0..16).map(|i| if b_pieces.contains(&i) { 255 } else { 0 }).collect();
    assert_eq!(t.pieces, want, "the pieces of b.bin only");
    assert!(t.trackers.is_empty());
    assert_eq!(announces.load(SeqCst), 0);

    assert!(m.set_trackers(id, vec!["ftp://x/announce".into()]).is_err());
    assert!(m.set_trackers(id, vec!["not a url".into()]).is_err());
    m.set_trackers(id, vec![tracker.clone(), format!(" {tracker} "), String::new()]).unwrap();
    assert_eq!(job(&m, id).torrent.unwrap().trackers.iter().map(|t| t.url.clone()).collect::<Vec<_>>(), vec![tracker.clone()]);
    wait_for("the added tracker is told about it", || announces.load(SeqCst) > 0).await;
    wait_for("sharing again", || job(&m, id).torrent.unwrap().seeding).await;

    m.set_trackers(id, vec![]).unwrap();
    assert!(job(&m, id).torrent.unwrap().trackers.is_empty());
    wait_for("sharing without trackers", || job(&m, id).torrent.unwrap().seeding).await;
    // Removed: even asked to announce, it doesn't reach that tracker.
    let mut n = announces.load(SeqCst);
    loop {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let now = announces.load(SeqCst);
        if now == n {
            break;
        }
        n = now;
    }
    m.reannounce(id).unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(announces.load(SeqCst), n, "a removed tracker isn't asked");
    m.set_trackers(id, vec!["udp://tracker.example:1337/announce".into()]).unwrap();
    m.pause(id);
    wait_for("stopped", || !running(&m, id)).await;
    drop(m);
    let m = manager(&d);
    let t = job(&m, id).torrent.unwrap();
    assert_eq!(t.trackers.iter().map(|t| t.url.clone()).collect::<Vec<_>>(), vec!["udp://tracker.example:1337/announce"], "kept");
    seed.stop().await;
}

#[test]
fn piece_maps_show_the_share_of_each_cell() {
    // 10 pieces: 1111 0000 01.
    let bits = [0b1111_0000, 0b0100_0000];
    assert_eq!(torrents::piece_map(&bits, 10, 160), vec![255, 255, 255, 255, 0, 0, 0, 0, 0, 255]);
    assert_eq!(torrents::piece_map(&bits, 10, 5), vec![255, 255, 0, 0, 128]);
    assert_eq!(torrents::piece_map(&[], 0, 160), Vec::<u8>::new());
}

/// Force re-announce: the trackers are asked again now, not at their next interval.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reannounce_asks_the_trackers_again() {
    let d = dir("t-announce");
    let (bytes, seed, seed_addr, ..) = seeder(&d).await;
    let (tracker, announces) = counting_tracker().await;
    let hash = torrents::parse_meta(&bytes).unwrap().info_hash;
    let m = manager(&d);
    m.set_torrent_options(TorrentOptions { trackers: true, ..local_torrents(vec![seed_addr]) });
    let id = m
        .add_torrent(NewTorrent {
            source: Source { magnet: Some(format!("magnet:?xt=urn:btih:{hash}&tr={tracker}")), ..Default::default() },
            folder: Some(d.join("dl").display().to_string()),
            only_files: None,
            seed_ratio: 1.0,
            seed_time: None,
            paused: false,
        })
        .unwrap();
    wait_for("downloaded and sharing", || job(&m, id).torrent.unwrap().seeding).await;
    wait_for("announced", || announces.load(SeqCst) > 0).await;
    // Until no more come (the tracker asks for one every 30 minutes).
    let mut n = announces.load(SeqCst);
    loop {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let now = announces.load(SeqCst);
        if now == n {
            break;
        }
        n = now;
    }
    m.reannounce(id).unwrap();
    wait_for("announced again", || announces.load(SeqCst) > n).await;
    m.pause(id);
    wait_for("stopped", || !running(&m, id)).await;
    assert!(m.reannounce(id).is_err(), "only a running torrent announces");
    seed.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn torrents_listen_on_the_port_chosen_and_it_is_kept() {
    let d = dir("t-port");
    let (bytes, seed, seed_addr, ..) = seeder(&d).await;
    let free = || std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let m = manager(&d);
    assert_eq!(m.view().listen, Listen { port: None, upnp: true });
    assert!(m.set_listen(Listen { port: Some(80), upnp: false }).is_err(), "below 1024 is refused");
    let port = free();
    m.set_listen(Listen { port: Some(port), upnp: false }).unwrap();
    m.set_torrent_options(local_torrents(vec![seed_addr]));
    let id = add_t(&m, &bytes, &d.join("dl"), None, 0.0);
    wait_for("torrent downloaded", || job(&m, id).state == State::Done).await;
    assert_eq!(m.view().listening, Some(port));
    wait_for("session stopped", || m.swarm.try_lock().is_ok_and(|s| s.is_none())).await;
    assert_eq!(m.view().listening, None, "no session, no port");
    drop(m);
    let m = manager(&d);
    assert_eq!(m.view().listen, Listen { port: Some(port), upnp: false }, "kept");

    // A port another program holds: the torrent says so, and which setting to change.
    m.remove(id);
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    m.set_listen(Listen { port: Some(held.local_addr().unwrap().port()), upnp: false }).unwrap();
    m.set_torrent_options(local_torrents(vec![seed_addr]));
    let id = add_t(&m, &bytes, &d.join("dl2"), None, 0.0);
    wait_for("torrent failed", || job(&m, id).state == State::Failed).await;
    let e = job(&m, id).error.unwrap();
    assert!(e.starts_with(&format!("Port {} can't be used", held.local_addr().unwrap().port())), "{e}");
    seed.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn torrent_file_choice_and_removal() {
    let d = dir("t-pick");
    let (bytes, seed, seed_addr, a, _) = seeder(&d).await;
    let info = torrents::parse_meta(&bytes).unwrap();
    let ia = info.files.iter().find(|f| f.path == "a.bin").unwrap().index;
    let m = manager(&d);
    m.set_torrent_options(local_torrents(vec![seed_addr]));
    let dl = d.join("dl");
    let id = add_t(&m, &bytes, &dl, Some(vec![ia]), 0.0);
    wait_for("chosen file downloaded", || job(&m, id).state == State::Done).await;
    assert_eq!(std::fs::read(dl.join("movie").join("a.bin")).unwrap(), a);
    let j = job(&m, id);
    assert_eq!(j.total, Some(3 * 1024 * 1024), "size counts the chosen file only");
    assert!(!j.torrent.unwrap().seeding, "ratio 0: stops once finished");
    // Nothing else running: the session stops, and the files aren't held open.
    wait_for("session stopped", || m.swarm.try_lock().is_ok_and(|s| s.is_none())).await;
    let f = dl.join("movie").join("a.bin");
    std::fs::rename(&f, f.with_extension("moved")).expect("file not locked");
    std::fs::rename(f.with_extension("moved"), &f).unwrap();
    let twice = m.add_torrent(NewTorrent {
        source: Source { bytes: Some(bytes.clone()), ..Default::default() },
        folder: None,
        only_files: None,
        seed_ratio: 1.0,
        seed_time: None,
        paused: false,
    });
    assert!(twice.is_err(), "the same torrent twice is refused");

    // Removing a finished torrent keeps its files.
    m.remove(id);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(dl.join("movie").join("a.bin").exists());

    // An unfinished one (no peers) is removed with its files, and only its files.
    seed.stop().await;
    m.set_torrent_options(local_torrents(vec![]));
    let other = d.join("dl2");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("keep.txt"), b"mine").unwrap();
    let id2 = add_t(&m, &bytes, &other, None, 0.0);
    wait_for("started", || job(&m, id2).state == State::Running).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    m.remove(id2);
    wait_for("its files deleted", || !other.join("movie").exists()).await;
    assert!(other.join("keep.txt").exists(), "other files stay");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn torrents_never_use_a_mobile_network() {
    let d = dir("t-mobile");
    let phone_only: Discover = Arc::new(|| {
        vec![LinkInfo {
            name: "Ethernet 2".into(),
            device: String::new(),
            description: Some("Remote NDIS based Internet Sharing Device".into()),
            index: 7,
            kind: "Ethernet".into(),
            ipv4: Some(Ipv4Addr::LOCALHOST),
            gateway: Some(Ipv4Addr::LOCALHOST),
            speed_bps: None,
            usable: true,
            reason: None,
            metered: None,
            ipv6: None,
        }]
    });
    let m = Manager::new(Handle::current(), phone_only, Some(d.join("state.json")), d.clone(), base());
    m.set_torrent_options(local_torrents(vec![]));
    let mg = format!("magnet:?xt=urn:btih:{}", "ab".repeat(20));
    let id = m
        .add_torrent(NewTorrent {
            source: Source { magnet: Some(mg), ..Default::default() },
            folder: None,
            only_files: None,
            seed_ratio: 1.0,
            seed_time: None,
            paused: false,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let j = job(&m, id);
    assert_eq!(j.state, State::Queued);
    assert!(j.error.unwrap().contains("mobile"));
    assert!(m.swarm.lock().await.is_none(), "no BitTorrent session was started");
    assert_eq!(m.view().torrent_network, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn added_paused_starts_nothing() {
    let d = dir("t-paused");
    let m = manager(&d);
    m.set_torrent_options(local_torrents(vec![]));
    let mg = format!("magnet:?xt=urn:btih:{}", "cd".repeat(20));
    let id = m
        .add_torrent(NewTorrent {
            source: Source { magnet: Some(mg), ..Default::default() },
            folder: None,
            only_files: None,
            seed_ratio: 1.0,
            seed_time: None,
            paused: true,
        })
        .unwrap();
    let (url, _srv) = server(64 * 1024, 0).await;
    let web = m.add(NewDownload { url, paused: true, ..Default::default() }).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(job(&m, id).state, State::Paused);
    assert_eq!(job(&m, web).state, State::Paused);
    assert!(m.swarm.lock().await.is_none(), "no BitTorrent session was started");
    assert!(m.view().networks.iter().all(|n| n.used == 0), "no data used");
}

/// The real thing on this machine: a session bound to the first network that isn't a
/// phone, with DHT, trackers and UPnP off (so it sends nothing). It must start, and listen on
/// that network's address. `cargo test -p dm-app -- --ignored bound_session`
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a real network interface"]
async fn bound_session_starts_on_a_real_network() {
    let net = dm_core::discover()
        .into_iter()
        .filter(|n| n.usable && !looks_mobile(n))
        .find_map(|n| Some(torrents::Net { name: n.name.clone(), index: n.index, ip: n.ipv4?, device: n.device.clone(), gateway: n.gateway }))
        .expect("a non-mobile network");
    let opts = TorrentOptions { dht: false, trackers: false, ..TorrentOptions::default() };
    let s = torrents::new_session(&net, &opts, SpeedLimits::default(), Listen { port: None, upnp: false }, None, dir("t-bound"), None).await.expect("bound session starts");
    let addr = s.listen_addr().expect("listens");
    assert_eq!(addr.ip(), std::net::IpAddr::V4(net.ip), "listens on {} only", net.name);
    s.stop().await;
}

/// On the real network (local traffic only: no DHT, trackers or UPnP): two sessions
/// bound to it find each other by local peer discovery alone, and the IPv6 listener
/// keeps a connection sent to the network's own global address but drops one sent to
/// [::1]. Needs a network with IPv6: `cargo test -p dm-app -- --ignored lsd_and_ipv6`
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a real network with IPv6"]
async fn lsd_and_ipv6_on_a_real_network() {
    use tokio::io::AsyncReadExt;
    let d = dir("t-lsd");
    let (bytes, seed, ..) = seeder(&d).await;
    seed.stop().await;
    let net = dm_core::discover()
        .into_iter()
        .filter(|n| n.usable && !looks_mobile(n))
        .find_map(|n| Some(torrents::Net { name: n.name.clone(), index: n.index, ip: n.ipv4?, device: n.device.clone(), gateway: n.gateway }))
        .expect("a non-mobile network");
    let global = *dm_core::global_ipv6(net.index).first().expect("the network has IPv6");
    let opts = TorrentOptions { dht: false, trackers: false, ..TorrentOptions::default() };
    let off = Listen { port: None, upnp: false };
    let a = torrents::new_session(&net, &opts, SpeedLimits::default(), off, None, d.join("a"), None).await.unwrap();
    let add = |folder: PathBuf| AddTorrentOptions { output_folder: Some(folder.display().to_string()), overwrite: true, ..Default::default() };
    a.add_torrent(AddTorrent::from_bytes(bytes.clone()), Some(add(d.join("seed").join("movie")))).await.unwrap();
    let port = a.listen_addr().unwrap().port();

    // IPv6: kept when sent to the network's address (it waits for a handshake), dropped
    // when sent to [::1].
    let mut buf = [0u8; 1];
    let mut kept = tokio::net::TcpStream::connect((global, port)).await.expect("connects over IPv6");
    let r = tokio::time::timeout(Duration::from_secs(2), kept.read(&mut buf)).await;
    assert!(r.is_err(), "the connection to {global} was dropped: {r:?}");
    let mut other = tokio::net::TcpStream::connect((std::net::Ipv6Addr::LOCALHOST, port)).await.expect("the system accepts it");
    let r = tokio::time::timeout(Duration::from_secs(2), other.read(&mut buf)).await;
    assert!(matches!(r, Ok(Ok(0)) | Ok(Err(_))), "the connection to [::1] wasn't dropped: {r:?}");

    // LSD: the second session knows no peer, yet finds the first.
    let b = torrents::new_session(&net, &opts, SpeedLimits::default(), off, None, d.join("b"), None).await.unwrap();
    let h = b.add_torrent(AddTorrent::from_bytes(bytes.clone()), Some(add(d.join("b").join("movie")))).await.unwrap().into_handle().unwrap();
    let t = Instant::now();
    while !h.stats().finished {
        assert!(t.elapsed() < Duration::from_secs(60), "no peer found by LSD");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    println!("found by LSD and downloaded in {:?}", t.elapsed());
    a.stop().await;
    b.stop().await;
}

/// The DHT's nodes are saved (every minute) on the real network, so the next start
/// doesn't begin from the bootstrap servers alone. Uses the internet for a minute (DHT
/// only): `cargo test -p dm-app -- --ignored dht_nodes`
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs the internet"]
async fn dht_nodes_are_kept_on_a_real_network() {
    let net = dm_core::discover()
        .into_iter()
        .filter(|n| n.usable && !looks_mobile(n) && n.gateway.is_some())
        .find_map(|n| Some(torrents::Net { name: n.name.clone(), index: n.index, ip: n.ipv4?, device: n.device.clone(), gateway: n.gateway }))
        .expect("a non-mobile network with a way out");
    let keep = dir("t-dht");
    let opts = TorrentOptions { trackers: false, ..TorrentOptions::default() };
    let off = Listen { port: None, upnp: false };
    let s = torrents::new_session(&net, &opts, SpeedLimits::default(), off, None, keep.join("dl"), Some(&keep)).await.unwrap();
    let file = torrents::dht_file(&keep);
    let t = Instant::now();
    while !file.exists() {
        assert!(t.elapsed() < Duration::from_secs(90), "DHT saved within 90 s");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let nodes = saved.to_string().matches("\"addr\"").count();
    eprintln!("{} on {}: {nodes} addresses saved", file.display(), net.name);
    assert!(nodes > 1, "nodes saved: {saved}");
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn caught_link_sends_the_browsers_cookie_and_keeps_it_sealed() {
    let (url, srv) = server(700 * 1024, 0).await;
    *srv.need_cookie.lock().unwrap() = Some("session=abc123".into());
    let d = dir("caught");
    let m = manager(&d);

    // Without the cookie the site refuses it.
    let plain = m.add(NewDownload { url: url.clone(), file_name: Some("plain.bin".into()), ..Default::default() }).unwrap();
    wait_for("plain download fails", || job(&m, plain).state == State::Failed).await;

    let caught = dm_host::Caught {
        url: url.clone(),
        file_name: Some(r"C:\Users\x\Downloads\Report: 2026.bin".into()),
        referrer: Some("https://example.test/page".into()),
        cookies: Some("session=abc123".into()),
        user_agent: Some("TestBrowser/1.0".into()),
        size: Some(700 * 1024),
        mime: Some("application/octet-stream".into()),
        origin: Some("https://example.test".into()),
    };
    let v = m.catch(&caught).unwrap();
    assert!(v.cookies);
    assert_eq!(v.file_name.as_deref(), Some("Report_ 2026.bin"));

    // Its headers belong to that link only: typed into the dialog instead, another link
    // doesn't get them (and the token is used up).
    let other = m.catch(&caught).unwrap();
    let wrong = m
        .add(NewDownload { url: format!("{url}?other"), browser: Some(other.token), paused: true, ..Default::default() })
        .unwrap();
    assert!(job(&m, wrong).sends.is_empty());

    let id = m
        .add(NewDownload { url: url.clone(), browser: Some(v.token), file_name: v.file_name.clone(), ..Default::default() })
        .unwrap();
    let j = job(&m, id);
    assert!(j.out.ends_with("Report_ 2026.bin"), "{}", j.out);
    assert_eq!(j.sends, ["Cookie", "Referer", "Origin", "User-Agent"]);
    wait_for("caught download finishes", || job(&m, id).state == State::Done).await;
    assert_eq!(std::fs::read(&j.out).unwrap(), srv.data);
    // A token works once.
    let again = m.add(NewDownload { url: url.clone(), browser: Some(v.token), paused: true, ..Default::default() }).unwrap();
    assert!(job(&m, again).sends.is_empty());

    // The cookie is sealed on disk; the referer isn't secret.
    m.shutdown();
    let saved = std::fs::read_to_string(d.join("state.json")).unwrap();
    assert!(!saved.contains("abc123"), "the cookie must not be saved in the clear");
    assert!(saved.contains("https://example.test/page"));
    drop(m);

    // After a restart it still has it (to resume, say). Only Windows seals secrets
    // (DPAPI) for now; elsewhere the cookie isn't saved, and lasts until dm closes.
    let m = manager(&d);
    if cfg!(windows) {
        assert!(saved.contains("\"sealed\""));
        assert_eq!(job(&m, id).sends, ["Referer", "Origin", "User-Agent", "Cookie"]);
    } else {
        assert_eq!(job(&m, id).sends, ["Referer", "Origin", "User-Agent"]);
    }
    m.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn browser_and_tray_settings_are_kept() {
    let d = dir("bsettings");
    let m = manager(&d);
    assert!(m.browser_ask() && m.close_to_tray(), "ask, and close to the tray, by default");
    m.set_browser_ask(false);
    m.set_close_to_tray(false);
    drop(m);
    let m = manager(&d);
    assert!(!m.browser_ask() && !m.close_to_tray());
    assert!(m.catch(&dm_host::Caught { url: "blob:https://x/1".into(), ..Default::default() }).is_err());
}

fn net(m: &Manager, name: &str) -> NetView {
    m.view().networks.into_iter().find(|n| n.name == name).expect("network listed")
}

/// What a cap may be overshot by: the 16 KiB piece that crossed it, per connection,
/// with room for reads that join pieces.
const CAP_SLACK: u64 = 4 * 64 * 1024;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_out_of_data_drops_out_and_the_download_finishes_on_the_other() {
    let (url, srv) = server(4 * 1024 * 1024, 1).await;
    let d = dir("cap-split");
    let m = manager(&d);
    m.set_cap("net-a", Some((1024 * 1024, Period::Never))).unwrap();
    let id = add(&m, &url);

    wait_for("done", || job(&m, id).state == State::Done).await;
    assert_eq!(std::fs::read(d.join("file.bin")).unwrap(), srv.data);
    let cap = net(&m, "net-a").cap.expect("cap shown");
    println!("net-a used {} of its cap, dm stops at {}", cap.used, cap.stop_at);
    assert_eq!(cap.stop_at, 1024 * 1024 * 94 / 100);
    assert!(cap.reached);
    assert!(cap.used <= cap.stop_at + CAP_SLACK, "went {} bytes over", cap.used - cap.stop_at);
    assert!(net(&m, "net-b").cap.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_every_network_out_of_data_downloads_wait_until_a_cap_is_raised() {
    let (url, srv) = server(3 * 1024 * 1024, 1).await;
    let d = dir("cap-wait");
    let m = manager(&d);
    for n in ["net-a", "net-b"] {
        m.set_cap(n, Some((512 * 1024, Period::Month { from_day: 1 }))).unwrap();
    }
    let id = add(&m, &url);
    wait_for("waiting for data", || job(&m, id).error.as_deref().is_some_and(|e| e.contains("data cap"))).await;
    let j = job(&m, id);
    assert_eq!(j.state, State::Queued, "out of data is a wait, not a failure: {:?}", j.error);
    assert_eq!(j.error.as_deref(), Some("Waiting: the data cap is reached on net-a, net-b"));
    let used_a = net(&m, "net-a").cap.unwrap().used;
    assert!(used_a <= 512 * 1024 * 94 / 100 + CAP_SLACK);

    // The caps and what was used are kept across a restart.
    m.shutdown();
    drop(m);
    let m = manager(&d);
    let cap = net(&m, "net-a").cap.expect("cap kept");
    assert_eq!((cap.limit, cap.used, cap.period), (512 * 1024, used_a, Period::Month { from_day: 1 }));
    assert!(cap.reached);
    m.resume(id);
    wait_for("waiting again", || job(&m, id).error.as_deref().is_some_and(|e| e.contains("data cap"))).await;

    m.set_cap("net-a", Some((64 * 1024 * 1024, Period::Month { from_day: 1 }))).unwrap();
    wait_for("done", || job(&m, id).state == State::Done).await;
    assert_eq!(std::fs::read(d.join("file.bin")).unwrap(), srv.data);
    assert_eq!(net(&m, "net-b").cap.unwrap().used, cap_used(&m, "net-b"), "net-b had nothing left");
}

#[tokio::test]
async fn a_capped_network_counts_what_its_adapter_counts() {
    const MIB: u64 = 1024 * 1024;
    let d = dir("cap-counter");
    // net-a's adapter has a counter (device "usb0"); net-b's has none.
    let discover: Discover = Arc::new(|| {
        let mut nets = (two_networks())();
        nets[0].device = "usb0".into();
        nets
    });
    let m = Manager::new(Handle::current(), discover, Some(d.join("state.json")), d.clone(), base());
    let counter = Arc::new(AtomicU64::new(7 * MIB));
    let c = counter.clone();
    m.set_counters(Arc::new(move || HashMap::from([("usb0".to_string(), c.load(SeqCst)), ("other".to_string(), 1)])), false);
    for n in ["net-a", "net-b"] {
        m.set_cap(n, Some((100 * MIB, Period::Never))).unwrap();
    }
    m.meter_caps();
    let a = net(&m, "net-a").cap.unwrap();
    assert!(a.counted && a.stop_percent == 98 && a.stop_at == 98 * MIB, "{a:?}");
    let b = net(&m, "net-b").cap.unwrap();
    assert!(!b.counted && b.stop_percent == 94, "{b:?}");

    // A second of dm bringing in 2 MiB, which the adapter counted 5% more of.
    for n in ["net-a", "net-b"] {
        m.lock().caps[n].budget.spend(2 * MIB);
    }
    counter.fetch_add(2 * MIB * 105 / 100, SeqCst);
    m.meter_caps();
    assert_eq!(cap_used(&m, "net-a"), 2 * MIB * 105 / 100);
    assert_eq!(net(&m, "net-a").cap.unwrap().overhead, 50);
    assert_eq!(cap_used(&m, "net-b"), 2 * MIB, "no counter: the data alone");

    // The overhead learnt is kept across a restart.
    m.shutdown();
    drop(m);
    let m = manager(&d);
    assert_eq!(net(&m, "net-a").cap.unwrap().overhead, 50);
}

#[tokio::test]
async fn a_network_out_of_data_at_94_percent_comes_back_when_its_counter_is_read() {
    const MIB: u64 = 1024 * 1024;
    let d = dir("cap-counter-freed");
    let discover: Discover = Arc::new(|| {
        let mut nets = (two_networks())();
        nets[0].device = "usb0".into();
        nets
    });
    let m = Manager::new(Handle::current(), discover, Some(d.join("state.json")), d.clone(), base());
    let on = Arc::new(AtomicU64::new(0));
    let o = on.clone();
    m.set_counters(Arc::new(move || if o.load(SeqCst) == 1 { HashMap::from([("usb0".to_string(), 0)]) } else { HashMap::new() }), false);
    m.set_cap("net-a", Some((100 * MIB, Period::Never))).unwrap();
    m.lock().caps["net-a"].budget.spend(95 * MIB);
    m.meter_caps();
    assert!(net(&m, "net-a").cap.unwrap().reached, "past 94% with no counter");
    on.store(1, SeqCst);
    m.meter_caps();
    let a = net(&m, "net-a").cap.unwrap();
    assert!(a.counted && !a.reached, "{a:?}");
}

fn cap_used(m: &Manager, name: &str) -> u64 {
    net(m, name).cap.map_or(0, |c| c.used)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_daily_cap_starts_again_the_next_day() {
    let (url, srv) = server(1280 * 1024, 1).await;
    let d = dir("cap-daily");
    // Small chunks: a cap that stops a network throws away the chunk each of its
    // connections was part-way through.
    let opts = Options { chunk_size: 64 * 1024, ..base() };
    let m = Manager::new(Handle::current(), two_networks(), Some(d.join("state.json")), d.clone(), opts);
    m.pretend_today(NaiveDate::from_ymd_opt(2026, 12, 3));
    for n in ["net-a", "net-b"] {
        m.set_cap(n, Some((512 * 1024, Period::Day))).unwrap();
    }
    assert_eq!(net(&m, "net-a").cap.unwrap().resets.as_deref(), Some("2026-12-04"));
    let id = add(&m, &url);
    wait_for("out of data today", || job(&m, id).error.as_deref().is_some_and(|e| e.contains("data cap"))).await;
    assert_ne!(job(&m, id).state, State::Done);

    m.pretend_today(NaiveDate::from_ymd_opt(2026, 12, 4));
    wait_for("done the next day", || {
        let j = job(&m, id);
        j.state == State::Done || { println!("{:?} {:?} {}/{:?}", j.state, j.error, j.done, j.total); false }
    })
    .await;
    assert_eq!(std::fs::read(d.join("file.bin")).unwrap(), srv.data);
    let a = net(&m, "net-a").cap.unwrap();
    assert_eq!(a.resets.as_deref(), Some("2026-12-05"));
    assert!(a.used <= a.stop_at + CAP_SLACK, "today's count only: {}", a.used);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn caps_can_be_reset_and_removed() {
    let d = dir("cap-edit");
    let m = manager(&d);
    assert!(m.set_cap("net-a", Some((0, Period::Never))).is_err());
    assert!(m.set_cap("net-a", Some((1000, Period::Month { from_day: 31 }))).is_err());
    m.set_cap("net-a", Some((1000, Period::Never))).unwrap();
    m.reset_cap("net-a");
    assert_eq!(net(&m, "net-a").cap.unwrap().used, 0);
    m.set_cap("net-a", None).unwrap();
    assert!(net(&m, "net-a").cap.is_none());
}

/// 2026-12-07 is a Monday.
fn at(day: u32, h: u32, m: u32) -> Option<NaiveDateTime> {
    NaiveDate::from_ymd_opt(2026, 12, day)?.and_hms_opt(h, m, 0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_wait_for_the_schedule_and_go_back_to_the_queue_when_it_closes() {
    let (url, srv) = server(8 * 1024 * 1024, 4).await;
    let d = dir("schedule");
    let m = manager(&d);
    m.pretend_now(at(7, 12, 0));
    // Every night, 23:00 to 06:00.
    m.set_schedule(Schedule { on: true, days: 0x7f, start: 23 * 60, stop: 6 * 60 }).unwrap();
    let v = m.view();
    assert!(!v.schedule_open);
    assert_eq!(v.schedule_next.as_deref(), Some("23:00"));

    let id = add(&m, &url);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let j = job(&m, id);
    assert_eq!(j.state, State::Queued);
    assert_eq!(j.error.as_deref(), Some("Waiting for the schedule: downloads start at 23:00"));
    assert_eq!(j.done, 0);

    m.pretend_now(at(7, 23, 0));
    wait_for("running at 23:00", || job(&m, id).done >= 1 << 20).await;
    m.pretend_now(at(8, 6, 0));
    let j = job(&m, id);
    assert_eq!(j.state, State::Queued, "back in the queue at 06:00");
    assert_eq!(j.error.as_deref(), Some("Waiting for the schedule: downloads start at 23:00"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let done = job(&m, id).done;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(job(&m, id).done, done, "nothing downloads outside the window");
    assert!(done < srv.data.len() as u64);

    // Kept across a restart.
    drop(m);
    let m = manager(&d);
    assert_eq!(m.view().schedule.start, 23 * 60);
    m.pretend_now(at(8, 12, 0));
    m.resume(id);
    assert_eq!(job(&m, id).state, State::Queued, "resuming outside the window waits");
    srv.delay_ms.store(0, SeqCst);
    m.pretend_now(at(8, 23, 30));
    wait_for("done the next night", || job(&m, id).state == State::Done).await;
    assert_eq!(std::fs::read(d.join("file.bin")).unwrap(), srv.data);

    assert!(m.set_schedule(Schedule { on: true, days: 0, start: 0, stop: 0 }).is_err());
    m.set_schedule(Schedule::default()).unwrap();
    assert!(m.view().schedule_open, "off: always open");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn does_what_was_asked_once_when_the_queue_is_done() {
    let (url, _srv) = server(512 * 1024, 0).await;
    let d = dir("when-done");
    let m = manager(&d);
    let quits = Arc::new(AtomicU64::new(0));
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (q, a2) = (quits.clone(), asked.clone());
    m.on_done(Arc::new(move |w| {
        a2.lock().unwrap().push(w);
        q.fetch_add(1, SeqCst);
    }));
    m.set_when_done(WhenDone::ShutDown);
    assert_eq!(m.view().when_done, WhenDone::ShutDown);
    let a = add(&m, &url);
    let b = m.add(NewDownload { url: url.replace("file.bin", "other.bin"), ..Default::default() }).unwrap();
    wait_for("both done", || job(&m, a).state == State::Done && job(&m, b).state == State::Done).await;
    wait_for("quit", || quits.load(SeqCst) == 1).await;
    assert_eq!(*asked.lock().unwrap(), [WhenDone::ShutDown]);
    assert_eq!(m.view().when_done, WhenDone::Nothing, "once only");

    // Without it, finishing doesn't quit.
    let c = m.add(NewDownload { url: url.replace("file.bin", "third.bin"), ..Default::default() }).unwrap();
    wait_for("third done", || job(&m, c).state == State::Done).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(quits.load(SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn torrent_speed_limits_hold_and_lift() {
    let d = dir("t-limits");
    let (bytes, seed, seed_addr, a, _) = seeder(&d).await;
    let m = manager(&d);
    m.set_torrent_options(local_torrents(vec![seed_addr]));
    assert!(m.set_torrent_limits(SpeedLimits { down: Some(1000), up: None }).is_err(), "below 16 KiB/s");
    const LIMIT: u64 = 512 * 1024;
    m.set_torrent_limits(SpeedLimits { down: Some(LIMIT as u32), up: Some(LIMIT as u32) }).unwrap();
    let dl = d.join("dl");
    let id = add_t(&m, &bytes, &dl, None, 1.0);
    wait_for("data arriving", || job(&m, id).done > 0).await;
    let t = Instant::now();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let done = job(&m, id).done;
    // A second's burst, then the limit; plus a piece in flight.
    let most = LIMIT * (2 + 1) + 256 * 1024;
    assert!(done <= most, "{done} bytes in {:?} at 512 KiB/s", t.elapsed());
    assert!(done >= LIMIT, "{done}: still moving");

    // Lifted while running: the rest comes at once.
    m.set_torrent_limits(SpeedLimits::default()).unwrap();
    wait_for("done once lifted", || job(&m, id).state == State::Done).await;
    assert_eq!(std::fs::read(dl.join("movie").join("a.bin")).unwrap(), a);
    seed.stop().await;

    // The upload limit: a new peer gets the data from dm no faster than allowed.
    m.set_torrent_limits(SpeedLimits { down: None, up: Some(LIMIT as u32) }).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let dm_addr = m.swarm.lock().await.as_ref().unwrap().1.listen_addr().unwrap();
    let leech = Session::new_with_opts(d.join("leech"), local_session_opts()).await.unwrap();
    let lh = leech
        .add_torrent(
            AddTorrent::from_bytes(bytes.clone()),
            Some(AddTorrentOptions {
                output_folder: Some(d.join("leech").display().to_string()),
                initial_peers: Some(vec![dm_addr]),
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    wait_for("upload starts", || lh.stats().progress_bytes > 0).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let got = lh.stats().progress_bytes;
    assert!(got <= most, "{got} bytes uploaded in 2 s at 512 KiB/s");
    leech.stop().await;

    drop(m);
    let m = manager(&d);
    assert_eq!(m.view().torrent_limits, SpeedLimits { down: None, up: Some(LIMIT as u32) }, "kept");
}

/// A network the system says is metered (a Wi-Fi network marked so, a phone's hotspot)
/// is treated as a phone's: no torrents, no lookups while another network is there, and
/// its downloads' links are metered (no endgame copies).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_the_system_calls_metered_gets_no_extra_work() {
    let d = dir("metered");
    let net = |name: &str, index: u32, metered: Option<bool>| LinkInfo {
        name: name.into(),
        device: String::new(),
        description: Some("Intel(R) Wi-Fi 6 AX201 160MHz".into()),
        index,
        kind: "Wireless80211".into(),
        ipv4: Some(Ipv4Addr::LOCALHOST),
        gateway: Some(Ipv4Addr::LOCALHOST),
        speed_bps: None,
        usable: true,
        reason: None,
        metered,
        ipv6: None,
    };
    let hotspot: Discover = Arc::new(move || vec![net("Hotspot", 1, Some(true))]);
    let m = Manager::new(Handle::current(), hotspot, Some(d.join("state.json")), d.clone(), base());
    let v = m.view();
    assert!(v.networks[0].metered && !v.networks[0].mobile, "{:?}", v.networks);
    assert_eq!(v.torrent_network, None, "torrents don't use it");
    // Lookups do when it's the only one (asked for), but servers aren't tested unasked.
    assert_eq!(v.lookup_network.as_deref(), Some("Hotspot"));
    assert!(v.lookup_metered);
    {
        let mut g = m.lock();
        let n = m.networks(&mut g);
        assert!(g.link(&n[0]).unwrap().metered, "its links are metered");
    }

    // Beside an unmetered one, which takes the extra work.
    let d = dir("metered-2");
    let both: Discover = Arc::new(move || vec![net("Hotspot", 1, Some(true)), net("Home", 2, Some(false))]);
    let m = Manager::new(Handle::current(), both, Some(d.join("state.json")), d.clone(), base());
    let v = m.view();
    assert_eq!(v.torrent_network.as_deref(), Some("Home"));
    assert_eq!(v.lookup_network.as_deref(), Some("Home"));
    assert!(!v.lookup_metered);
    let mut g = m.lock();
    let n = m.networks(&mut g);
    assert!(!g.link(&n[1]).unwrap().metered);
    // Unmarked, a network that looks like a phone's is still metered.
    let phone = LinkInfo { description: Some("Remote NDIS based Internet Sharing Device".into()), ..net("Phone", 3, None) };
    assert!(g.link(&phone).unwrap().metered && metered(&phone));
    assert!(!metered(&net("Home", 2, None)));
}

#[test]
fn lookups_take_wifi_before_mobile_data_when_both_are_metered() {
    let net = |name: &str, description: &str, metered: Option<bool>| LinkInfo {
        name: name.into(),
        device: name.into(),
        description: Some(description.into()),
        index: 1,
        kind: if cfg!(target_os = "android") && name == "Mobile data" { "cellular" } else { "Ethernet" }.into(),
        ipv4: Some(Ipv4Addr::LOCALHOST),
        gateway: None,
        speed_bps: None,
        usable: true,
        reason: None,
        metered,
        ipv6: None,
    };
    let mobile = net("Mobile data", "Remote NDIS based Internet Sharing Device", None);
    let hotspot = net("Wi-Fi", "Intel(R) Wi-Fi 6 AX201 160MHz", Some(true));
    let wired = net("Ethernet", "Realtek PCIe GbE Family Controller", Some(false));
    let pick = |l: &[&LinkInfo]| lookup_pick(l).map(|n| n.name.clone());
    // A phone on a metered Wi-Fi: its Wi-Fi, though mobile data comes first in the list.
    assert_eq!(pick(&[&mobile, &hotspot]).as_deref(), Some("Wi-Fi"));
    // A network not metered beats both, wherever it is in the list.
    assert_eq!(pick(&[&mobile, &hotspot, &wired]).as_deref(), Some("Ethernet"));
    // Mobile data when it's all there is; nothing when nothing is.
    assert_eq!(pick(&[&mobile]).as_deref(), Some("Mobile data"));
    assert_eq!(pick(&[]), None);
    // Equals keep the list's order.
    let other = net("Wi-Fi 2", "Intel(R) Wi-Fi 6 AX201 160MHz", Some(true));
    assert_eq!(pick(&[&other, &hotspot]).as_deref(), Some("Wi-Fi 2"));
}

#[test]
fn phone_tethers_are_recognised_on_every_system() {
    let info = |name: &str, device: &str, description: Option<&str>| LinkInfo {
        name: name.into(),
        device: device.into(),
        description: description.map(Into::into),
        index: 1,
        kind: "Ethernet".into(),
        ipv4: Some(Ipv4Addr::LOCALHOST),
        gateway: None,
        speed_bps: None,
        usable: true,
        reason: None,
        metered: None,
        ipv6: None,
    };
    // Windows, Linux (by driver, or by name), macOS.
    assert!(looks_mobile(&info("Ethernet 2", "{GUID}", Some("Remote NDIS based Internet Sharing Device"))));
    assert!(looks_mobile(&info("enx0a1b2c3d4e5f", "enx0a1b2c3d4e5f", Some("driver cdc_ncm"))));
    assert!(looks_mobile(&info("eth1", "eth1", Some("driver ipheth"))));
    assert!(looks_mobile(&info("usb0", "usb0", None)));
    assert!(looks_mobile(&info("wwan0", "wwan0", None)));
    assert!(looks_mobile(&info("iPhone USB", "en7", None)));
    assert!(!looks_mobile(&info("Wi-Fi", "{GUID}", Some("Intel(R) Wi-Fi 6 AX201 160MHz"))));
    assert!(!looks_mobile(&info("wlp2s0", "wlp2s0", Some("driver iwlwifi"))));
    assert!(!looks_mobile(&info("Wi-Fi", "en0", None)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_in_trouble_is_tried_again_until_the_download_finishes() {
    let d = dir("retry");
    let (url, srv) = server(300 * 1024, 0).await;
    srv.fail_left.store(2, SeqCst);
    let m = manager(&d);
    m.set_retry_waits(vec![Duration::from_millis(300); 3]);
    let id = add(&m, &url);
    wait_for("the first failure", || job(&m, id).state == State::Failed).await;
    let j = job(&m, id);
    let r = j.retry.expect("a retry is planned");
    assert_eq!((r.next, r.of), (2, 4));
    assert!(j.error.unwrap().contains("500"));
    wait_for("the download to finish by itself", || job(&m, id).state == State::Done).await;
    assert!(job(&m, id).retry.is_none());
    assert_eq!(std::fs::read(d.join("file.bin")).unwrap().len(), 300 * 1024);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tries_run_out_and_a_missing_file_is_not_tried_again() {
    let d = dir("retry-out");
    let (url, srv) = server(64 * 1024, 0).await;
    let m = manager(&d);
    m.set_retry_waits(vec![Duration::from_millis(100); 2]);
    // The server stays in trouble: the first try and both retries fail.
    srv.fail_left.store(u64::MAX / 2, SeqCst);
    let id = add(&m, &url);
    wait_for("the second retry", || job(&m, id).retry.is_some_and(|r| r.next == 3)).await;
    wait_for("the tries to run out", || {
        let j = job(&m, id);
        j.state == State::Failed && j.retry.is_none()
    })
    .await;
    let asked = srv.fail_left.load(SeqCst);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(srv.fail_left.load(SeqCst), asked, "no fourth try");
    // Resuming by hand starts over.
    srv.fail_left.store(0, SeqCst);
    m.resume(id);
    wait_for("the download to finish once resumed", || job(&m, id).state == State::Done).await;

    // 404: nothing to wait for.
    let (url, srv) = server(64 * 1024, 0).await;
    srv.fail_status.store(404, SeqCst);
    srv.fail_left.store(u64::MAX / 2, SeqCst);
    let id = m.add(NewDownload { url, file_name: Some("missing.bin".into()), ..Default::default() }).unwrap();
    wait_for("the 404", || job(&m, id).state == State::Failed).await;
    assert!(job(&m, id).retry.is_none());

    // Pausing a download that waits for its next try cancels the try.
    let (url, srv) = server(64 * 1024, 0).await;
    srv.fail_left.store(u64::MAX / 2, SeqCst);
    m.set_retry_waits(vec![Duration::from_millis(300)]);
    let id = m.add(NewDownload { url, file_name: Some("paused.bin".into()), ..Default::default() }).unwrap();
    wait_for("the failure", || job(&m, id).retry.is_some()).await;
    let asked = srv.fail_left.load(SeqCst);
    m.pause(id);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(job(&m, id).state, State::Paused);
    assert_eq!(srv.fail_left.load(SeqCst), asked, "no try after pausing");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn speed_limits_slow_web_downloads_and_are_kept() {
    let d = dir("limits");
    let (url, _srv) = server(512 * 1024, 0).await;
    let m = manager(&d);
    assert!(m.set_web_limit(Some(1024)).is_err(), "too low");
    m.set_web_limit(Some(256 * 1024)).unwrap();
    let t = Instant::now();
    let id = add(&m, &url);
    wait_for("the limited download", || job(&m, id).state == State::Done).await;
    let secs = t.elapsed().as_secs_f64();
    // 512 KiB at 256 KiB/s, less the first burst.
    assert!(secs > 1.4, "the shared limit wasn't kept: {secs} s");

    // A download's own limit, lower than the shared one, wins.
    m.set_web_limit(None).unwrap();
    let id2 = m.add(NewDownload { url: url.clone(), paused: true, file_name: Some("own.bin".into()), ..Default::default() }).unwrap();
    m.set_limit(id2, Some(128 * 1024)).unwrap();
    let t = Instant::now();
    m.resume(id2);
    wait_for("the download with its own limit", || job(&m, id2).state == State::Done).await;
    assert!(t.elapsed().as_secs_f64() > 3.0, "its own limit wasn't kept");
    assert_eq!(job(&m, id2).limit, Some(128 * 1024));

    m.set_web_limit(Some(300 * 1024)).unwrap();
    drop(m);
    let m = manager(&d);
    assert_eq!(m.view().web_limit, Some(300 * 1024));
    assert_eq!(job(&m, id2).limit, Some(128 * 1024));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_chosen_folder_and_category_folders_are_used_and_kept() {
    let d = dir("folders");
    let (url, _srv) = server(32 * 1024, 0).await;
    let base = url.trim_end_matches("file.bin").to_string();
    let m = manager(&d);
    assert!(m.set_folder(Some("relative/path".into()), false).is_err());
    let chosen = d.join("chosen");
    m.set_folder(Some(chosen.display().to_string()), true).unwrap();
    let video = add(&m, &format!("{base}clip.mp4"));
    let other = add(&m, &format!("{base}data.bin"));
    // A folder given in the add dialog wins.
    let given = m
        .add(NewDownload { url: format!("{base}song.mp3"), folder: Some(d.join("given").display().to_string()), ..Default::default() })
        .unwrap();
    wait_for("all three", || [video, other, given].iter().all(|&id| job(&m, id).state == State::Done)).await;
    assert_eq!(PathBuf::from(job(&m, video).out), chosen.join("Video").join("clip.mp4"));
    assert_eq!(PathBuf::from(job(&m, other).out), chosen.join("data.bin"));
    assert_eq!(PathBuf::from(job(&m, given).out), d.join("given").join("song.mp3"));
    assert!(chosen.join("Video").join("clip.mp4").is_file());

    drop(m);
    let m = manager(&d);
    let v = m.view();
    assert_eq!(PathBuf::from(&v.folder), chosen);
    assert!(v.by_category);
    // Back to the system's folder.
    m.set_folder(None, false).unwrap();
    assert_eq!(m.view().folder, m.view().system_folder);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finished_and_failed_downloads_are_announced_once() {
    let d = dir("notices");
    let (url, srv) = server(64 * 1024, 0).await;
    let m = manager(&d);
    let seen: Arc<std::sync::Mutex<Vec<Notice>>> = Default::default();
    let s2 = seen.clone();
    m.on_notice(Arc::new(move |n| s2.lock().unwrap().push(n)));
    m.set_retry_waits(vec![Duration::from_millis(100)]);

    let ok = add(&m, &url);
    wait_for("the download", || job(&m, ok).state == State::Done).await;
    // Fails, waits (no notice), fails again for good (one notice).
    srv.fail_left.store(u64::MAX / 2, SeqCst);
    let bad = m.add(NewDownload { url: url.clone(), file_name: Some("bad.bin".into()), ..Default::default() }).unwrap();
    wait_for("the failure for good", || {
        let j = job(&m, bad);
        j.state == State::Failed && j.retry.is_none()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let got = seen.lock().unwrap().clone();
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got[0], Notice::Finished { id: ok, name: "file.bin".into() });
    assert!(matches!(&got[1], Notice::Failed { id, name, error } if *id == bad && name == "bad.bin" && error.contains("500")));

    // Turned off: nothing more.
    m.set_notify(false);
    srv.fail_left.store(0, SeqCst);
    m.resume(bad);
    wait_for("the retried download", || job(&m, bad).state == State::Done).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert!(!m.view().notify);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_language_is_chosen_and_kept() {
    let d = dir("language");
    let m = manager(&d);
    let v = m.view().language;
    assert_eq!(v.setting, "", "the system's, to start with");
    assert_eq!(v.languages[0], ("en".to_string(), "English".to_string()));
    assert_eq!(v.languages.len(), crate::i18n::LANGUAGES.len() + 1);
    assert!(v.languages.iter().any(|(c, _)| c == &v.lang));
    assert!(m.set_language("xx").is_err());
    assert!(m.set_language("en-US").is_err(), "a code as dm has it");
    assert_eq!(m.view().language.setting, "");
    let v = m.set_language("en").unwrap();
    assert_eq!((v.setting.as_str(), v.lang.as_str()), ("en", "en"));
    // English chosen: whatever the page's browser says.
    assert_eq!(m.page_language(vec!["de-DE".into(), "fr".into()]).lang, "en");
    assert_eq!(m.lang(), "en");
    drop(m);

    let m = manager(&d);
    assert_eq!(m.view().language.setting, "en", "kept");
    m.set_language("").unwrap();
    // The system's again: the first of the user's languages dm has, else English.
    let mut wanted = crate::i18n::system_languages().to_vec();
    wanted.push("zz".into());
    let lang = m.page_language(vec!["zz".into()]).lang;
    assert_eq!(lang, crate::i18n::resolve("", &wanted));
    // A browser saying far too much is cut short: names too long dropped (first), at most
    // 20 kept.
    m.page_language(vec!["x".repeat(36); 3]);
    assert!(m.lock().page_languages.is_empty());
    m.page_language(vec!["x".repeat(35)]);
    assert_eq!(m.lock().page_languages.len(), 1);
    let mut many = vec!["x".repeat(36); 30];
    many.extend((0..30).map(|i| format!("de-{i}")));
    m.page_language(many);
    assert_eq!(m.lock().page_languages, (0..20).map(|i| format!("de-{i}")).collect::<Vec<_>>());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_move_in_the_queue_and_the_first_starts_first() {
    let d = dir("order");
    let (url, _srv) = server(64 * 1024, 0).await;
    let m = manager(&d);
    let ids: Vec<u64> = ["a", "b", "c", "d"]
        .iter()
        .map(|n| m.add(NewDownload { url: url.clone(), file_name: Some(format!("{n}.bin")), paused: true, ..Default::default() }).unwrap())
        .collect();
    let (a, b, c, dd) = (ids[0], ids[1], ids[2], ids[3]);
    let order = |m: &Manager| {
        let mut v: Vec<(usize, u64)> = m.view().jobs.iter().filter_map(|j| j.queue.map(|q| (q, j.id))).collect();
        v.sort();
        v.into_iter().map(|(_, id)| id).collect::<Vec<_>>()
    };
    assert_eq!(order(&m), [a, b, c, dd]);
    m.move_jobs(&[c], Move::Top);
    assert_eq!(order(&m), [c, a, b, dd]);
    m.move_jobs(&[c], Move::Down);
    assert_eq!(order(&m), [a, c, b, dd]);
    m.move_jobs(&[a, dd], Move::Bottom);
    assert_eq!(order(&m), [c, b, a, dd]);
    m.move_jobs(&[dd], Move::Up);
    assert_eq!(order(&m), [c, b, dd, a]);
    m.move_jobs(&[c], Move::Up);
    assert_eq!(order(&m), [c, b, dd, a], "already first");

    // One at a time: the first in the queue starts first.
    m.move_jobs(&[a], Move::Top);
    m.resume_all();
    assert_eq!(job(&m, a).state, State::Running);
    assert_eq!(job(&m, b).state, State::Queued);
    wait_for("all four", || ids.iter().all(|&id| job(&m, id).state == State::Done)).await;
    assert!(job(&m, a).queue.is_none(), "finished ones have no place");

    drop(m);
    let m = manager(&d);
    assert_eq!(m.view().jobs.iter().map(|j| j.id).collect::<Vec<_>>(), [a, c, b, dd], "the order is kept");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_changed_address_keeps_what_was_downloaded_and_duplicates_are_found() {
    let d = dir("new-address");
    const SIZE: usize = 2 * 1024 * 1024;
    // Slow enough that it can't finish between reaching half and the pause: 100 ms a
    // 16 KiB block, so a second or more for the second half even over several
    // connections (10 ms wasn't, on Linux and macOS).
    let (url, srv) = server(SIZE, 100).await;
    let m = manager(&d);
    let id = add(&m, &url);
    assert_eq!(m.duplicate(&url).map(|j| j.id), Some(id));
    assert!(m.duplicate(&format!("{url}?other")).is_none());
    wait_for("half the file", || job(&m, id).done >= SIZE as u64 / 2).await;
    assert_eq!(m.set_url(id, &format!("{url}?token=new")), Err("Pause it first".into()));
    m.pause(id);
    wait_for("the pause", || m.lock().jobs.iter().all(|j| !j.stopping)).await;
    let had = job(&m, id).done;
    let before: u64 = job(&m, id).nets.iter().map(|n| n.bytes).sum();
    // The same file under a fresh address (same version tag).
    let fresh = url.replace("file.bin", "file.bin?token=fresh");
    m.set_url(id, &fresh).unwrap();
    assert_eq!(job(&m, id).url, fresh);
    srv.delay_ms.store(0, SeqCst);
    m.resume(id);
    wait_for("the download", || job(&m, id).state == State::Done).await;
    let after: u64 = job(&m, id).nets.iter().map(|n| n.bytes).sum::<u64>() - before;
    println!("had {had} of {SIZE}, fetched {after} after the change");
    assert!(after < SIZE as u64 * 3 / 4, "started over: fetched {after}");
    assert_eq!(std::fs::read(d.join("file.bin")).unwrap().len(), SIZE);
    assert!(m.set_url(id, &url).is_err(), "finished");
}

/// An HTTP proxy for plain http:// requests (absolute form, passed on as they are),
/// wanting user "me" and password "p@ss:1". Counts the bytes it passes back.
async fn http_proxy() -> (u16, Arc<AtomicU64>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let bytes = Arc::new(AtomicU64::new(0));
    let counted = bytes.clone();
    tokio::spawn(async move {
        while let Ok((mut c, _)) = listener.accept().await {
            let counted = counted.clone();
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
                // base64("me:p@ss:1")
                if !text.lines().any(|l| l.eq_ignore_ascii_case("proxy-authorization: Basic bWU6cEBzczox")) {
                    let _ = c.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    return;
                }
                let target = text.split_whitespace().nth(1).unwrap_or("");
                let host = target.strip_prefix("http://").and_then(|t| t.split('/').next()).unwrap_or("").to_string();
                let Ok(mut up) = TcpStream::connect(host).await else { return };
                if up.write_all(&head).await.is_err() {
                    return;
                }
                let (mut cr, mut cw) = c.into_split();
                let (mut ur, mut uw) = up.into_split();
                let to_server = async move {
                    let _ = tokio::io::copy(&mut cr, &mut uw).await;
                    let _ = uw.shutdown().await;
                };
                let to_client = async move {
                    let mut buf = vec![0u8; 64 * 1024];
                    while let Ok(n) = ur.read(&mut buf).await {
                        if n == 0 || cw.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                        counted.fetch_add(n as u64, SeqCst);
                    }
                    let _ = cw.shutdown().await;
                };
                tokio::join!(to_server, to_client);
            });
        }
    });
    (port, bytes)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_go_through_the_proxy_set_and_it_is_kept() {
    let (url, srv) = server(2 * 1024 * 1024, 0).await;
    let (port, via) = http_proxy().await;
    let d = dir("proxy");
    let m = manager(&d);
    let proxy = |password: Option<&str>| ProxyInput {
        kind: "http".into(),
        host: "127.0.0.1".into(),
        port,
        user: "me".into(),
        password: password.map(String::from),
    };
    assert!(m.set_proxy(Some(ProxyInput { kind: "ftp".into(), ..proxy(None) }), vec![]).is_err());
    assert!(m.set_proxy(Some(ProxyInput { host: "a b".into(), ..proxy(None) }), vec![]).is_err());
    assert!(m.set_proxy(Some(ProxyInput { port: 0, ..proxy(None) }), vec![]).is_err());

    // A wrong password: it fails at once, says why, isn't tried again, and doesn't
    // show the password.
    m.set_proxy(Some(proxy(Some("wrong-secret"))), vec![]).unwrap();
    let bad = add(&m, &url);
    wait_for("refused", || job(&m, bad).state == State::Failed).await;
    let j = job(&m, bad);
    let e = j.error.unwrap_or_default();
    assert!(e.contains("proxy refused the login"), "{e}");
    assert!(!e.contains("wrong-secret"), "{e}");
    assert!(j.retry.is_none(), "a refused login isn't tried again");

    // The right one: everything comes through the proxy.
    m.set_proxy(Some(proxy(Some("p@ss:1"))), vec![]).unwrap();
    let v = m.view().proxy.unwrap();
    assert!(v.has_password && v.user == "me" && v.port == port);
    let id = add(&m, &url.replace("file.bin", "through.bin"));
    wait_for("done through the proxy", || job(&m, id).state == State::Done).await;
    assert_eq!(std::fs::read(d.join("through.bin")).unwrap(), srv.data);
    let through = via.load(SeqCst);
    assert!(through >= srv.data.len() as u64, "{through}");

    // Kept across a restart; the password only where it can be sealed. A form saved
    // without a password keeps the one there is.
    m.set_proxy(Some(proxy(None)), vec!["net-a".into(), "net-b".into()]).unwrap();
    m.shutdown();
    drop(m);
    let m = manager(&d);
    let v = m.view();
    let p = v.proxy.unwrap();
    assert_eq!((p.kind.as_str(), p.host.as_str(), p.port, p.user.as_str()), ("http", "127.0.0.1", port, "me"));
    assert_eq!(p.has_password, cfg!(windows));
    assert_eq!(v.proxy_skip, vec!["net-a".to_string(), "net-b".to_string()]);
    let state = std::fs::read_to_string(d.join("state.json")).unwrap();
    assert!(!state.contains("p@ss") && !state.contains("cEBzczox"), "the password is never saved as it is");

    // Both networks skip it: nothing more goes through the proxy.
    let direct = add(&m, &url.replace("file.bin", "direct.bin"));
    wait_for("done directly", || job(&m, direct).state == State::Done).await;
    assert_eq!(via.load(SeqCst), through);

    m.set_proxy(None, vec![]).unwrap();
    assert!(m.view().proxy.is_none());
}

#[test]
fn sites_are_told_apart_by_host_and_port() {
    for (s, want) in [
        ("https://User:pw@Files.Example.com/a/b.zip?x=1", Some("files.example.com")),
        ("files.example.com", Some("files.example.com")),
        ("http://files.example.com:80/x", Some("files.example.com")),
        ("https://files.example.com:443", Some("files.example.com")),
        ("http://10.0.0.5:8080/x", Some("10.0.0.5:8080")),
        ("http://[::1]:8080/x", Some("[::1]:8080")),
        ("example.com.", Some("example.com")),
        ("", None),
        ("http://", None),
        ("http://a b/", None),
        ("http://host:99999/", None),
    ] {
        assert_eq!(site_of(s).as_deref(), want, "{s}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_site_login_is_sent_to_that_site_only_and_kept() {
    use base64::Engine as _;
    let (url, srv) = server(1024 * 1024, 0).await;
    let (mirror, msrv) = server(1024 * 1024, 0).await;
    let basic = |u: &str, p: &str| format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}")));
    *srv.need_auth.lock().unwrap() = Some(basic("me", "pw:1"));
    let d = dir("login");
    let m = manager(&d);

    // No login: it fails at once and says what it needs.
    let id = add(&m, &url);
    wait_for("refused", || job(&m, id).state == State::Failed).await;
    let j = job(&m, id);
    assert!(j.error.as_deref().unwrap_or("").contains("wants a user name and password"), "{:?}", j.error);
    assert!(j.retry.is_none());

    // A wrong password: it says the login was turned down.
    let site = m.set_login(&url, "me", Some("nope".into())).unwrap();
    assert_eq!(site, site_of(&url).unwrap());
    assert!(site.starts_with("127.0.0.1:"), "{site}");
    m.resume(id);
    wait_for("refused again", || job(&m, id).state == State::Failed && job(&m, id).error.as_deref().unwrap_or("").contains("turned the login down")).await;

    // The right one, with a mirror on another port of the same host: the file comes,
    // and the mirror never sees the login.
    assert!(m.set_login("", "me", Some("x".into())).is_err());
    assert!(m.set_login(&site, "", Some("x".into())).is_err());
    m.set_login(&site, "me", Some("pw:1".into())).unwrap();
    m.resume(id);
    wait_for("done with the login", || job(&m, id).state == State::Done).await;
    assert_eq!(std::fs::read(d.join("file.bin")).unwrap(), srv.data);
    let with = m
        .add(NewDownload {
            url: url.replace("file.bin", "with.bin"),
            mirrors: vec![mirror.replace("file.bin", "with.bin")],
            ..Default::default()
        })
        .unwrap();
    wait_for("done with a mirror", || job(&m, with).state == State::Done).await;
    assert_eq!(std::fs::read(d.join("with.bin")).unwrap(), srv.data);
    let sources = job(&m, with).sources;
    println!("{:?}", sources.iter().map(|s| (s.primary, s.bytes)).collect::<Vec<_>>());
    assert!(sources.iter().any(|s| !s.primary && s.bytes > 0), "the mirror sent part of the file");
    assert_eq!(msrv.saw_auth.load(SeqCst), 0, "the mirror got the login");
    assert!(srv.saw_auth.load(SeqCst) > 0);

    // Listed without the password; a form saved without one keeps it.
    let v = m.view();
    assert_eq!(v.logins.len(), 1);
    assert_eq!((v.logins[0].site.as_str(), v.logins[0].user.as_str()), (site.as_str(), "me"));
    m.set_login(&site, "me", None).unwrap();
    assert!(m.set_login("other.example", "me", None).is_err(), "a new login needs a password");

    // Kept across a restart where it can be sealed, and never saved as it is.
    m.shutdown();
    drop(m);
    let state = std::fs::read_to_string(d.join("state.json")).unwrap();
    assert!(!state.contains("pw:1") && !state.contains(&basic("me", "pw:1")[6..]), "the password is saved as it is");
    let m = manager(&d);
    assert_eq!(m.view().logins.len(), usize::from(cfg!(windows)));
    m.remove_login(&url);
    assert!(m.view().logins.is_empty());
}

/// A feed site: the feed (changeable), the seeder's .torrent at /movie.torrent and
/// /other.torrent, nothing (404) elsewhere. Counts the requests for each.
struct FeedSrv {
    feed: std::sync::Mutex<String>,
    torrent: Vec<u8>,
    hits: std::sync::Mutex<BTreeMap<String, u64>>,
}

impl FeedSrv {
    fn hits(&self, path: &str) -> u64 {
        self.hits.lock().unwrap().get(path).copied().unwrap_or(0)
    }
}

async fn feed_server(torrent: Vec<u8>) -> (String, Arc<FeedSrv>) {
    let srv = Arc::new(FeedSrv { feed: Default::default(), torrent, hits: Default::default() });
    async fn serve_feed(AxState(s): AxState<Arc<FeedSrv>>, uri: axum::http::Uri) -> Response {
        let path = uri.path().to_string();
        *s.hits.lock().unwrap().entry(path.clone()).or_default() += 1;
        let body = match path.as_str() {
            "/feed.xml" => Some(s.feed.lock().unwrap().clone().into_bytes()),
            "/movie.torrent" | "/other.torrent" => Some(s.torrent.clone()),
            _ => None,
        };
        match body {
            Some(b) => Response::builder().status(StatusCode::OK).body(Body::from(b)).unwrap(),
            None => Response::builder().status(StatusCode::NOT_FOUND).body(Body::empty()).unwrap(),
        }
    }
    let app = Router::new().route("/{name}", get(serve_feed)).with_state(srv.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), srv)
}

/// An RSS feed of (guid, title, torrent) entries.
fn rss_of(items: &[(&str, &str, &str)]) -> String {
    let mut s = String::from(r#"<?xml version="1.0"?><rss version="2.0"><channel><title>Test feed</title>"#);
    for (id, title, t) in items {
        s += &format!(
            r#"<item><title>{title}</title><guid>{id}</guid><enclosure url="{}" type="application/x-bittorrent"/></item>"#,
            t.replace('&', "&amp;")
        );
    }
    s + "</channel></rss>"
}

const CAM: &str = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=cam";

/// Feeds: entries a rule matches are added once (also across a restart, and not again
/// once removed); a broken one is tried a few times then left; a feed is fetched once
/// per check, and not at all without a network torrents may use.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn feeds_add_what_the_rules_match_once() {
    use crate::rss::Rule;
    let d = dir("t-feeds");
    let (bytes, seed, seed_addr, a, _) = seeder(&d).await;
    let (base, srv) = feed_server(bytes.clone()).await;
    let url = format!("{base}/feed.xml");
    let entries = [
        // Relative to the feed's address.
        ("m1", "Movie 1080p", "movie.torrent"),
        ("m2", "Movie 1080p CAM", CAM),
        ("o1", "Other 720p", "/other.torrent"),
        ("x1", "Movie 1080p broken", "/missing.torrent"),
    ];
    *srv.feed.lock().unwrap() = rss_of(&entries);
    let m = manager(&d);
    m.set_torrent_options(local_torrents(vec![seed_addr]));
    m.set_folder(Some(d.join("dl").display().to_string()), false).unwrap();
    m.set_seed_default(SeedRule { ratio: 0.0, time: None }).unwrap();
    assert!(m.add_feed("ftp://example.org/feed").is_err());
    m.add_feed(&url).unwrap();
    assert!(m.add_feed(&url).is_err(), "not twice");

    // No rules yet: fetched, nothing added.
    m.check_feeds().await;
    assert_eq!(srv.hits("/feed.xml"), 1);
    let v = m.feeds();
    assert_eq!(v.feeds[0].title.as_deref(), Some("Test feed"));
    assert_eq!(v.feeds[0].items.iter().map(|i| i.state).collect::<Vec<_>>(), ["new"; 4]);
    assert!(m.view().jobs.is_empty());

    let movies = Rule { name: "movies".into(), enabled: true, must: "MOVIE 1080p".into(), not: "cam".into(), feeds: vec![], folder: None };
    let preview: Vec<String> = m.preview_rule(&movies).into_iter().map(|p| p.title).collect();
    assert_eq!(preview, ["Movie 1080p", "Movie 1080p broken"]);
    assert!(m.set_feed_rules(vec![Rule { must: " ".into(), ..movies.clone() }]).is_err(), "a rule needs words");
    m.set_feed_rules(vec![movies.clone()]).unwrap();

    // The rule applies to what the feed already lists, without fetching it again.
    m.check_feeds().await;
    assert_eq!((srv.hits("/feed.xml"), srv.hits("/movie.torrent"), srv.hits("/missing.torrent")), (1, 1, 1));
    let jobs = m.view().jobs;
    assert_eq!(jobs.len(), 1);
    let id = jobs[0].id;
    wait_for("downloaded", || job(&m, id).state == State::Done && !running(&m, id)).await;
    assert_eq!(std::fs::read(d.join("dl").join("movie").join("a.bin")).unwrap(), a);
    let states = |m: &Manager| m.feeds().feeds[0].items.iter().map(|i| (i.id.clone(), i.state)).collect::<Vec<_>>();
    let st = |v: [&'static str; 4]| ["m1", "m2", "o1", "x1"].iter().map(|s| s.to_string()).zip(v).collect::<Vec<_>>();
    assert_eq!(states(&m), st(["added", "new", "new", "retrying"]));
    assert!(m.feeds().feeds[0].items[3].error.as_deref().unwrap().contains("404"), "{:?}", m.feeds().feeds[0].items[3].error);

    // Each check fetches the feed once and adds nothing twice; the broken entry is
    // tried at each check until it has had its tries.
    for check in 2..=4u64 {
        m.refresh_feeds();
        m.check_feeds().await;
        assert_eq!(srv.hits("/feed.xml"), check);
        assert_eq!(srv.hits("/movie.torrent"), 1);
        assert_eq!(srv.hits("/missing.torrent"), check.min(u64::from(feeds::FEED_TRIES)));
        assert_eq!(m.view().jobs.len(), 1);
    }
    assert_eq!(states(&m), st(["added", "new", "new", "failed"]));

    // Removed by the user: not added again.
    m.remove(id);
    wait_for("removed", || m.view().jobs.is_empty()).await;
    m.refresh_feeds();
    m.check_feeds().await;
    assert!(m.view().jobs.is_empty(), "a removed torrent isn't added again");
    assert_eq!(srv.hits("/movie.torrent"), 1);

    // ...nor after a restart (the feed is fetched again at start).
    drop(m);
    let m = manager(&d);
    m.set_torrent_options(local_torrents(vec![seed_addr]));
    assert_eq!(m.feeds().rules, std::slice::from_ref(&movies));
    m.check_feeds().await;
    assert_eq!(srv.hits("/feed.xml"), 6);
    assert!(m.view().jobs.is_empty());
    assert_eq!((srv.hits("/movie.torrent"), srv.hits("/missing.torrent")), (1, 3));

    // Ids the feed no longer lists are forgotten, those it does are kept.
    *srv.feed.lock().unwrap() = rss_of(&entries[1..]);
    m.refresh_feeds();
    m.check_feeds().await;
    let handled = m.lock().feeds.list[0].s.handled.clone();
    assert_eq!(handled.into_iter().collect::<Vec<_>>(), ["x1"]);

    // A magnet entry, by its own rule.
    let cam = Rule { name: "cam".into(), must: "cam".into(), not: String::new(), ..movies.clone() };
    m.set_feed_rules(vec![movies, cam]).unwrap();
    m.check_feeds().await;
    let jobs = m.view().jobs;
    assert_eq!(jobs.iter().map(|j| j.url.as_str()).collect::<Vec<_>>(), [CAM]);
    m.remove(jobs[0].id);
    wait_for("removed", || m.view().jobs.is_empty()).await;

    // An entry no rule picks, by hand.
    m.add_feed_item(&url, "o1").await.unwrap();
    assert_eq!(m.view().jobs.len(), 1);
    assert_eq!(srv.hits("/other.torrent"), 1);
    assert!(m.add_feed_item(&url, "m1").await.is_err(), "the feed no longer lists it");

    // No network torrents may use: nothing is fetched, and the feed says why.
    m.set_network("net-a", false);
    m.set_network("net-b", false);
    let before = srv.hits("/feed.xml");
    m.refresh_feeds();
    m.check_feeds().await;
    assert_eq!(srv.hits("/feed.xml"), before);
    assert!(m.feeds().feeds[0].error.as_deref().unwrap().starts_with("Waiting for a network"));

    m.remove_feed(&url);
    assert!(m.feeds().feeds.is_empty());
    seed.stop().await;
}

/// The requests a test site got: path and query.
type Asks = Arc<std::sync::Mutex<Vec<(String, BTreeMap<String, String>)>>>;

/// A search site: an RSS search at /rss, a Torznab one at /torznab (needs apikey
/// "s3 cret&"), a .torrent at /dl/a.torrent and a redirect to a magnet link at /dl/m.
/// Keeps each request's path and query.
async fn search_server() -> (String, Asks) {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    async fn answer(AxState(seen): AxState<Asks>, uri: axum::http::Uri) -> Response {
        let q: BTreeMap<String, String> = url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()).into_owned().collect();
        seen.lock().unwrap().push((uri.path().to_string(), q.clone()));
        let ok = |b: Vec<u8>| Response::builder().status(StatusCode::OK).body(Body::from(b)).unwrap();
        match uri.path() {
            "/rss" => ok(format!(
                r#"<rss version="2.0" xmlns:nyaa="https://nyaa.si/xmlns/nyaa"><channel><title>Site</title>
<item><title>{0} one</title><link>/dl/a.torrent</link><nyaa:seeders>20</nyaa:seeders><nyaa:size>1 GiB</nyaa:size></item>
<item><title>{0} two</title><link>magnet:?xt=urn:btih:{1}</link></item></channel></rss>"#,
                q["q"].replace('&', "&amp;"),
                "1".repeat(40)
            )
            .into_bytes()),
            "/torznab" if q.get("apikey").map(String::as_str) == Some("s3 cret&") => ok(br#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
<item><title>Idx low</title><link>http://idx.example/dl/low</link><torznab:attr name="seeders" value="5"/></item>
<item><title>Idx high</title><link>http://idx.example/dl/high</link><torznab:attr name="seeders" value="50"/><torznab:attr name="peers" value="60"/></item>
</channel></rss>"#
                .to_vec()),
            "/torznab" => Response::builder().status(StatusCode::UNAUTHORIZED).body(Body::empty()).unwrap(),
            "/dl/a.torrent" => ok(b"d4:infod4:name1:xee".to_vec()),
            "/dl/m" => Response::builder().status(StatusCode::FOUND).header(header::LOCATION, CAM).body(Body::empty()).unwrap(),
            _ => Response::builder().status(StatusCode::NOT_FOUND).body(Body::empty()).unwrap(),
        }
    }
    let app = Router::new().fallback(answer).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), seen)
}

/// Torrent search: every turned-on source is asked once, with the words (and key) put
/// in its address; results come most seeders first; a source that fails says why
/// without its key; sources are kept; nothing is asked without a network torrents may use.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn search_asks_every_source_once() {
    dm_core::install_tls();
    let d = dir("t-search");
    let (base, seen) = search_server().await;
    let m = manager(&d);
    let torznab = format!("{base}/torznab?apikey={{key}}&t=search&q={{query}}");
    assert!(m.search("distro").await.is_err(), "no sources yet");
    assert!(m.set_search_source(None, "site", &format!("{base}/rss"), None).is_err(), "no {{query}}");
    assert!(m.set_search_source(None, "site", "ftp://example.org/{query}", None).is_err());
    assert!(m.set_search_source(None, "idx", &torznab, None).is_err(), "no key");
    m.set_search_source(None, "site", &format!("{base}/rss?q={{query}}"), None).unwrap();
    m.set_search_source(None, "idx", &torznab, Some("s3 cret&".into())).unwrap();
    assert!(m.set_search_source(None, "site", &format!("{base}/rss?q={{query}}"), None).is_err(), "same name");
    // Nothing listens on port 1: the error names the address, which has the key.
    m.set_search_source(None, "down", "http://127.0.0.1:1/s?k={key}&q={query}", Some("s3 cret&".into())).unwrap();

    let r = m.search(" distro a&b ").await.unwrap();
    let asked: Vec<_> = seen.lock().unwrap().drain(..).collect();
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(asked.iter().any(|(p, q)| p == "/rss" && q["q"] == "distro a&b"));
    assert!(asked.iter().any(|(p, q)| p == "/torznab" && q["q"] == "distro a&b" && q["apikey"] == "s3 cret&"));
    let got: Vec<_> = r.results.iter().map(|f| (f.title.as_str(), f.seeders, f.source.as_str())).collect();
    assert_eq!(
        got,
        [("Idx high", Some(50), "idx"), ("distro a&b one", Some(20), "site"), ("Idx low", Some(5), "idx"), ("distro a&b two", None, "site")]
    );
    assert_eq!(r.results[0].leechers, Some(10));
    assert_eq!(r.results[1].torrent, format!("{base}/dl/a.torrent"), "relative to the source's address");
    assert_eq!(r.results[1].size, Some(1 << 30));
    assert_eq!(r.network, "net-a");
    let down = r.sources.iter().find(|s| s.name == "down").unwrap();
    let e = down.error.as_deref().expect("why it failed");
    assert!(!e.contains("s3") && !e.contains("cret"), "{e}");
    assert_eq!(r.sources.iter().map(|s| (s.name.as_str(), s.found)).collect::<Vec<_>>(), [("site", 2), ("idx", 2), ("down", 0)]);

    // A turned-off source isn't asked.
    m.enable_search_source("idx", false);
    m.enable_search_source("down", false);
    m.search("x").await.unwrap();
    assert_eq!(seen.lock().unwrap().drain(..).map(|(p, _)| p).collect::<Vec<_>>(), ["/rss"]);

    // A result's torrent: the file, or the magnet link its address leads to.
    let f = m.fetch_result(&format!("{base}/dl/a.torrent")).await.unwrap();
    assert_eq!(f.bytes.as_deref(), Some(&b"d4:infod4:name1:xee"[..]));
    assert_eq!(m.fetch_result(&format!("{base}/dl/m")).await.unwrap().magnet.as_deref(), Some(CAM));
    // A torrent address with a key in it that fails: the message hasn't the key.
    let e = m.fetch_result("http://127.0.0.1:1/dl?jackett_apikey=s3%20cret%26").await.unwrap_err();
    assert!(e.starts_with("Couldn't get the torrent") && !e.contains("s3"), "{e}");

    // Kept across a restart; the key too where it can be sealed.
    drop(m);
    let m = manager(&d);
    let v = m.search_sources();
    assert_eq!(v.iter().map(|s| (s.name.as_str(), s.enabled, s.needs_key)).collect::<Vec<_>>(), [("site", true, false), ("idx", false, true), ("down", false, true)]);
    assert_eq!(v[1].has_key, cfg!(windows));
    // Changing the address keeps the key unless a new one is given.
    m.set_search_source(Some("idx"), "indexer", &torznab, Some("s3 cret&".into())).unwrap();
    m.set_search_source(Some("indexer"), "indexer", &format!("{torznab}&cat=1"), None).unwrap();
    assert!(m.search_sources()[1].has_key);
    m.remove_search_source("down");
    assert_eq!(m.search_sources().len(), 2);

    // No network torrents may use: nothing is asked.
    seen.lock().unwrap().clear();
    m.set_network("net-a", false);
    m.set_network("net-b", false);
    let e = m.search("x").await.unwrap_err();
    assert!(e.starts_with("Waiting for a network"), "{e}");
    assert!(m.fetch_result(&format!("{base}/dl/a.torrent")).await.is_err());
    assert!(seen.lock().unwrap().is_empty());
}

/// A caller that goes away (a remote client hanging up) doesn't leave a torrent "being
/// made" for ever.
#[tokio::test(flavor = "multi_thread")]
async fn a_torrent_given_up_on_can_be_made_again() {
    use crate::maketorrent::CreateOptions;
    let d = dir("t-create-drop");
    let big = d.join("big.bin");
    std::fs::write(&big, vec![7u8; 96 << 20]).unwrap();
    let m = manager(&d);
    let new = |save: &str| NewCreate {
        options: CreateOptions { path: big.display().to_string(), ..Default::default() },
        save_to: d.join(save).display().to_string(),
        seed: false,
        seed_ratio: 1.0,
        seed_time: None,
    };
    let gone = tokio::time::timeout(Duration::from_millis(20), m.create_torrent(new("a.torrent"))).await;
    assert!(gone.is_err(), "still reading when given up on");
    assert!(m.creating().is_none(), "not left being made");
    assert!(!d.join("a.torrent").exists());
    let c = m.create_torrent(new("b.torrent")).await.unwrap();
    assert_eq!(c.total, 96 << 20);
}

/// A torrent made of the user's files is saved, shared at once from where the files
/// are (nothing copied or changed), and a peer gets the files from dm.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_made_here_is_shared_from_its_files() {
    use crate::maketorrent::CreateOptions;
    dm_core::install_tls();
    let d = dir("t-create");
    let src = d.join("mine").join("Holiday");
    std::fs::create_dir_all(src.join("sub")).unwrap();
    let a: Vec<u8> = (0..2 * 1024 * 1024).map(|i| (i * 11 % 241) as u8).collect();
    let b: Vec<u8> = (0..300 * 1024).map(|i| (i * 5 % 239) as u8).collect();
    std::fs::write(src.join("a.bin"), &a).unwrap();
    std::fs::write(src.join("sub").join("b.bin"), &b).unwrap();
    let m = manager(&d);
    m.set_torrent_options(local_torrents(vec![]));
    let save = d.join("out").join("Holiday.torrent");
    let new = |save: &Path| NewCreate {
        options: CreateOptions { path: src.display().to_string(), ..Default::default() },
        save_to: save.display().to_string(),
        seed: true,
        seed_ratio: 1.0,
        seed_time: None,
    };
    assert!(m.create_torrent(new(Path::new("relative.torrent"))).await.is_err());
    let c = m.create_torrent(new(&save)).await.unwrap();
    let bytes = std::fs::read(&save).unwrap();
    assert_eq!(torrents::parse_meta(&bytes).unwrap().info_hash, c.info_hash);
    assert_eq!(c.total, (a.len() + b.len()) as u64);
    assert!(m.create_torrent(new(&save)).await.unwrap_err().contains("already exists"));
    assert!(m.creating().is_none());

    let id = c.id.expect("shared");
    wait_for("sharing", || job(&m, id).torrent.unwrap().seeding).await;
    assert_eq!(job(&m, id).done, c.total, "its files were all there");
    let names: Vec<_> = std::fs::read_dir(d.join("mine")).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(names, ["Holiday"], "nothing new beside it");
    assert_eq!(std::fs::read(src.join("a.bin")).unwrap(), a);

    // A peer downloads it from dm.
    let port = m.view().listening.expect("listening");
    let s = Session::new_with_opts(d.join("peer"), local_session_opts()).await.unwrap();
    let got = d.join("got");
    let h = s
        .add_torrent(
            AddTorrent::from_bytes(bytes),
            Some(AddTorrentOptions {
                output_folder: Some(got.display().to_string()),
                overwrite: true,
                initial_peers: Some(vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))]),
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    wait_for("the peer got it", || h.stats().finished).await;
    assert_eq!(std::fs::read(got.join("a.bin")).unwrap(), a);
    assert_eq!(std::fs::read(got.join("sub").join("b.bin")).unwrap(), b);
    wait_for("dm counted the upload", || job(&m, id).torrent.unwrap().uploaded > 0).await;
    s.stop().await;
}

/// Block lists as sites give them: P2P lines, eMule .dat (leading zeros; a level above
/// 127 means allowed), CIDR, bare ranges and single addresses; comments and junk skipped.
#[tokio::test]
async fn block_lists_in_every_format() {
    let list = b"# a comment
// another
Some ISP, Inc:1.2.3.0-1.2.3.255
localv6:2001:db8::1-2001:db8::ffff
010.000.000.000 - 010.000.000.255 , 000 , Bogon
010.000.001.000 - 010.000.001.255 , 200 , Allowed
172.20.0.0/16
2001:db9::/32
5.6.7.8
9.9.9.0 - 9.9.9.9
this is not an address
1.1.1.1-1.1.1.0
";
    let l = librqbit::IpRanges::dm_from_bytes(list).await.unwrap();
    let has = |a: &str| l.has(a.parse().unwrap());
    for yes in ["1.2.3.0", "1.2.3.200", "2001:db8::5", "10.0.0.7", "172.20.255.1", "2001:db9:ffff::1", "5.6.7.8", "9.9.9.5"] {
        assert!(has(yes), "{yes} blocked");
    }
    for no in ["1.2.4.0", "10.0.1.7", "172.21.0.1", "2001:dba::1", "5.6.7.9", "9.9.9.10", "1.1.1.1", "8.8.8.8"] {
        assert!(!has(no), "{no} not blocked");
    }
    assert_eq!(l.len(), 7, "the allowed .dat line and the backwards range are left out");
}

/// A peer on the block list is never reached; once the list changes (while torrents run)
/// it is, after the torrent starts again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blocked_peers_are_left_alone() {
    let d = dir("t-block");
    let (bytes, _seed, addr, ..) = seeder(&d).await;
    let m = manager(&d);
    m.set_torrent_options(local_torrents(vec![addr]));
    let file = d.join("list.txt");
    std::fs::write(&file, "me:127.0.0.1-127.0.0.1\n").unwrap();
    assert!(m.set_blocklist(Some("list.txt".into())).is_err(), "a full path");
    assert!(m.set_blocklist(Some(d.join("none.txt").display().to_string())).is_err());
    m.set_blocklist(Some(file.display().to_string())).unwrap();
    wait_for("the list", || m.view().blocklist.ranges == 1).await;

    let id = add_t(&m, &bytes, &d.join("got"), None, 0.0);
    wait_for("refused peers", || m.view().blocklist.blocked > 0).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(job(&m, id).done, 0, "nothing from a blocked peer");

    std::fs::write(&file, "elsewhere:10.9.9.9-10.9.9.9\n").unwrap();
    m.update_blocklist().await.unwrap();
    m.pause(id);
    m.resume(id);
    wait_for("done", || job(&m, id).state == State::Done).await;

    // No list: none in use, and none kept.
    m.set_blocklist(None).unwrap();
    assert_eq!(m.view().blocklist.ranges, 0);
    let saved = std::fs::read_to_string(d.join("state.json")).unwrap();
    assert!(saved.contains("\"blocklist\": null"));
}

/// A list from the web is fetched over the torrents' network, kept, and read from the
/// copy at the next start (not fetched again within the week).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_list_from_the_web_is_kept() {
    let asked = Arc::new(AtomicU64::new(0));
    let app = Router::new()
        .route(
            "/list.p2p",
            get(|AxState(n): AxState<Arc<AtomicU64>>| async move {
                n.fetch_add(1, SeqCst);
                "a:203.0.113.0-203.0.113.255\nb:198.51.100.7-198.51.100.7\n"
            }),
        )
        .route("/empty", get(|| async { "nothing here\n" }))
        .with_state(asked.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let d = dir("t-block-web");
    let m = manager(&d);
    m.set_blocklist(Some(format!("{base}/empty"))).unwrap();
    wait_for("the error", || m.view().blocklist.error.is_some()).await;
    assert!(m.view().blocklist.error.unwrap().contains("No addresses"));
    m.set_blocklist(Some(format!("{base}/list.p2p"))).unwrap();
    wait_for("the list", || m.view().blocklist.ranges == 2).await;
    let v = m.view().blocklist;
    assert!(v.updated.is_some() && v.error.is_none());
    assert_eq!(asked.load(SeqCst), 1);
    drop(m);

    let m = manager(&d);
    wait_for("the kept copy", || m.view().blocklist.ranges == 2).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(asked.load(SeqCst), 1, "not fetched again");
    m.update_blocklist().await.unwrap();
    assert_eq!(asked.load(SeqCst), 2, "fetched when asked");
}

/// A peer that speaks the wire protocol itself: connected to dm for `hash`, with nothing.
async fn bare_peer(port: u16, hash: &str) -> tokio::net::TcpStream {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut hs = vec![19u8];
    hs.extend_from_slice(b"BitTorrent protocol");
    hs.extend_from_slice(&[0; 8]);
    hs.extend_from_slice(&hex::decode(hash).unwrap());
    hs.extend_from_slice(b"-DT0001-bare-peer-01");
    s.write_all(&hs).await.unwrap();
    let mut back = [0u8; 68];
    s.read_exact(&mut back).await.unwrap();
    assert_eq!(&back[28..48], &hs[28..48], "the same torrent");
    // Interested (and no bitfield: it has nothing).
    s.write_all(&[0, 0, 0, 1, 2]).await.unwrap();
    s
}

/// The messages that come within `wait` (id and payload; keep-alives left out).
async fn messages(s: &mut tokio::net::TcpStream, wait: Duration) -> Vec<(u8, Vec<u8>)> {
    use tokio::io::AsyncReadExt;
    let mut out = Vec::new();
    loop {
        let mut len = [0u8; 4];
        match tokio::time::timeout(wait, s.read_exact(&mut len)).await {
            Ok(Ok(_)) => {}
            _ => return out,
        }
        let len = u32::from_be_bytes(len) as usize;
        if len == 0 {
            continue;
        }
        let mut m = vec![0u8; len];
        s.read_exact(&mut m).await.unwrap();
        out.push((m[0], m[1..].to_vec()));
    }
}

fn haves(ms: &[(u8, Vec<u8>)]) -> Vec<u32> {
    ms.iter().filter(|(id, _)| *id == 4).map(|(_, p)| u32::from_be_bytes(p[..4].try_into().unwrap())).collect()
}

/// Super-seeding as a peer sees it: dm says it has nothing, then offers one piece, and the
/// next once the peer has that one; off, it says it has everything.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn super_seeding_offers_one_piece_at_a_time() {
    use tokio::io::AsyncWriteExt;
    let d = dir("t-super");
    let (bytes, _seed, ..) = seeder(&d).await;
    let hash = torrents::parse_meta(&bytes).unwrap().info_hash;
    let m = manager(&d);
    m.set_torrent_options(local_torrents(vec![]));
    let id = add_t(&m, &bytes, &d.join("seed"), None, 10.0);
    wait_for("sharing", || job(&m, id).torrent.unwrap().seeding).await;
    let port = m.view().listening.expect("listening");
    m.set_super_seed(id, true).unwrap();
    wait_for("on", || job(&m, id).torrent.unwrap().super_seed).await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    let mut p = bare_peer(port, &hash).await;
    let first = messages(&mut p, Duration::from_millis(1500)).await;
    let bitfield = first.iter().find(|(id, _)| *id == 5).map(|(_, b)| b.clone());
    assert!(bitfield.is_none_or(|b| b.iter().all(|&x| x == 0)), "says it has nothing: {first:?}");
    let offered = haves(&first);
    assert_eq!(offered.len(), 1, "one piece offered: {first:?}");
    // Not yet had: nothing more.
    assert!(haves(&messages(&mut p, Duration::from_millis(800)).await).is_empty());
    // "I have it now": the next one.
    let mut have = vec![0, 0, 0, 5, 4];
    have.extend_from_slice(&offered[0].to_be_bytes());
    p.write_all(&have).await.unwrap();
    let next = haves(&messages(&mut p, Duration::from_millis(1500)).await);
    assert_eq!(next.len(), 1, "one more");
    assert_ne!(next[0], offered[0]);

    // A second peer is offered another piece first (the one offered least).
    let mut q = bare_peer(port, &hash).await;
    let other = haves(&messages(&mut q, Duration::from_millis(1500)).await);
    assert_eq!(other.len(), 1);
    assert!(!offered.contains(&other[0]) && !next.contains(&other[0]), "{other:?} was offered before");

    // Off: a new peer hears of every piece at once.
    m.set_super_seed(id, false).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut r = bare_peer(port, &hash).await;
    let all = messages(&mut r, Duration::from_millis(1500)).await;
    let bitfield = all.iter().find(|(id, _)| *id == 5).map(|(_, b)| b.clone()).expect("a bitfield");
    assert_eq!(bitfield, [0xff, 0xff], "16 pieces");
    assert!(haves(&all).is_empty());
    let saved = std::fs::read_to_string(d.join("state.json")).unwrap();
    assert!(saved.contains("\"super_seed\": false"));
}

/// RC4 as MSE uses it, against the published test vectors.
#[test]
fn rc4_matches_the_test_vectors() {
    for (key, text, want) in [
        ("Key", "Plaintext", "bbf316e8d940af0ad3"),
        ("Wiki", "pedia", "1021bf0420"),
        ("Secret", "Attack at dawn", "45a01f645fc35b383552544b9bf5"),
    ] {
        let mut b = text.as_bytes().to_vec();
        librqbit::dm_mse::Rc4::raw(key.as_bytes()).apply(&mut b);
        assert_eq!(hex::encode(&b), want, "{key}");
    }
}

/// Encrypted connections (MSE) between dm and a seeder, as each side is set: a seeder
/// that requires encryption gives only to an encrypting dm, and a dm that requires it
/// takes only from an encrypting seeder; "prefer" falls back to plain; "allow" still
/// takes plain peers. The seeder has other torrents too: the encrypted handshake names
/// the right one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn encrypted_connections_as_each_side_is_set() {
    use librqbit::dm_mse::DmEncryption::*;
    let d = dir("t-enc");
    let (bytes, seed, addr, ..) = seeder(&d).await;
    for n in 0..3 {
        let src = d.join(format!("other{n}"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("x.bin"), vec![n as u8; 40_000]).unwrap();
        let made = librqbit::create_torrent(
            &src,
            librqbit::CreateTorrentOptions { name: None, trackers: vec![], piece_length: Some(16 * 1024) },
            &librqbit::spawn_utils::BlockingSpawner::new(2),
        )
        .await
        .unwrap();
        seed.add_torrent(
            AddTorrent::from_bytes(made.as_bytes().unwrap().to_vec()),
            Some(AddTorrentOptions { output_folder: Some(src.display().to_string()), overwrite: true, ..Default::default() }),
        )
        .await
        .unwrap();
    }

    let try_with = |name: &str, theirs, mine| {
        seed.dm_set_encryption(theirs);
        let m = manager(&d.join(name));
        m.set_torrent_options(local_torrents(vec![addr]));
        m.set_encryption(mine);
        let id = add_t(&m, &bytes, &d.join(name).join("got"), None, 0.0);
        (m, id)
    };
    for (name, theirs, mine) in [("rr", Require, Require), ("op", Off, Prefer), ("ao", Allow, Off), ("ra", Prefer, Require)] {
        let (m, id) = try_with(name, theirs, mine);
        wait_for(&format!("{name}: done"), || job(&m, id).state == State::Done).await;
        m.remove(id);
    }
    for (name, theirs, mine) in [("ra2", Require, Allow), ("or", Off, Require)] {
        let (m, id) = try_with(name, theirs, mine);
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert_eq!(job(&m, id).done, 0, "{name}: nothing comes");
        m.remove(id);
    }

    let m = manager(&d.join("rr"));
    assert_eq!(m.view().encryption, Require, "kept");
    assert_eq!(manager(&d.join("fresh")).view().encryption, Allow, "taken by default");
}

/// A child process, ended when this goes (a failed test leaves none behind).
struct Ends(std::process::Child);

impl Drop for Ends {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A libtorrent peer (tests/libtorrent_peer.py) and the lines it prints, once it listens.
fn libtorrent_peer(args: &[&str]) -> (Ends, std::io::Lines<std::io::BufReader<std::process::ChildStdout>>, u16) {
    use std::io::BufRead;
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("libtorrent_peer.py");
    let py = std::env::var("PYTHON").unwrap_or_else(|_| "python3".into());
    let mut child = Ends(
        std::process::Command::new(py)
            .arg(script)
            .args(args)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("python with libtorrent's bindings"),
    );
    let mut lines = std::io::BufReader::new(child.0.stdout.take().unwrap()).lines();
    loop {
        let line = lines.next().expect("the peer starts").unwrap();
        println!("libtorrent peer: {line}");
        if let Some(p) = line.strip_prefix("port ") {
            return (child, lines, p.trim().parse().unwrap());
        }
    }
}

/// Encrypted connections with libtorrent, which implements MSE independently: it is set
/// to encrypt (RC4) or refuse. dm takes a torrent from it, and gives one to it. Needs
/// python3 with libtorrent's bindings (CI installs python3-libtorrent on Linux).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn libtorrent_peers_encrypted() {
    use librqbit::dm_mse::DmEncryption::*;
    let d = dir("t-lt");
    let (bytes, seed, ..) = seeder(&d).await;
    seed.stop().await;
    let tfile = d.join("movie.torrent");
    std::fs::write(&tfile, &bytes).unwrap();

    let (lt, _, port) = libtorrent_peer(&["seed", &tfile.display().to_string(), &d.join("seed").display().to_string()]);
    let lt_addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let plain = manager(&d.join("plain"));
    plain.set_torrent_options(local_torrents(vec![lt_addr]));
    plain.set_encryption(Off);
    let pid = add_t(&plain, &bytes, &d.join("plain").join("got"), None, 0.0);
    let m = manager(&d.join("enc"));
    m.set_torrent_options(local_torrents(vec![lt_addr]));
    m.set_encryption(Require);
    let id = add_t(&m, &bytes, &d.join("enc").join("got"), None, 100.0);
    // (A slow machine: longer than wait_for's 15 s.)
    let t = Instant::now();
    while job(&m, id).state != State::Done {
        assert!(t.elapsed() < Duration::from_secs(60), "from libtorrent: {:?}", job(&m, id).done);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(job(&plain, pid).done, 0, "libtorrent refuses plain connections");
    drop(lt);

    let port = m.view().listening.expect("dm listens");
    let to = d.join("lt-got");
    let (lt, mut lines, _) = libtorrent_peer(&["get", &tfile.display().to_string(), &to.display().to_string(), &port.to_string()]);
    let done = tokio::task::spawn_blocking(move || {
        lines.any(|l| {
            let l = l.unwrap();
            println!("libtorrent peer: {l}");
            l == "done"
        })
    })
    .await
    .unwrap();
    drop(lt);
    assert!(done, "libtorrent took the torrent from dm");
    assert_eq!(std::fs::read(to.join("movie").join("a.bin")).unwrap(), std::fs::read(d.join("seed").join("movie").join("a.bin")).unwrap());
}

/// The torrent session's limits in force (down, up), once `want`; else what they are.
async fn torrent_bps(m: &Manager, want: (Option<u32>, Option<u32>)) -> (Option<u32>, Option<u32>) {
    let t = Instant::now();
    loop {
        let got = {
            let sw = m.swarm.lock().await;
            let s = &sw.as_ref().expect("torrents started").1;
            (s.ratelimits.get_download_bps().map(|v| v.get()), s.ratelimits.get_upload_bps().map(|v| v.get()))
        };
        if got == want || t.elapsed() > Duration::from_secs(5) {
            return got;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Slow mode: while it is on, its limits stand in for the usual ones, for web downloads
/// and torrents; its set times switch it at their edges, a switch by hand holds until
/// the next edge, and it is kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_mode_switches_the_limits() {
    let d = dir("t-slow");
    let (bytes, _seed, addr, ..) = seeder(&d).await;
    let m = manager(&d);
    m.set_torrent_options(local_torrents(vec![addr]));
    m.pretend_now(at(7, 12, 0));
    m.set_web_limit(Some(1 << 20)).unwrap();
    m.set_torrent_limits(SpeedLimits { down: Some(2 << 20), up: None }).unwrap();
    // Sharing on afterwards, so torrents keep running.
    add_t(&m, &bytes, &d.join("got"), None, 100.0);
    wait_for("torrents started", || m.swarm.try_lock().is_ok_and(|s| s.is_some())).await;
    let usual = (Some(2 << 20), None);
    let slow = (Some(128 << 10), Some(32 << 10));
    assert_eq!(m.web_limiter.rate(), 1 << 20);
    assert_eq!(torrent_bps(&m, usual).await, usual);

    let limits = SlowLimits { web: Some(64 << 10), down: slow.0, up: slow.1 };
    assert!(m.set_slow_settings(SlowLimits { web: Some(1000), ..limits }, Schedule::default()).is_err(), "below 16 KiB/s");
    assert!(m.set_slow_settings(SlowLimits { up: Some(1000), ..limits }, Schedule::default()).is_err());
    m.set_slow_settings(limits, Schedule::default()).unwrap();
    assert!(!m.view().slow.on, "no set times: still off");
    m.set_slow(true);
    assert!(m.view().slow.on);
    assert_eq!(m.web_limiter.rate(), 64 << 10);
    assert_eq!(torrent_bps(&m, slow).await, slow);
    // The usual limits change meanwhile: slow mode's stay in force.
    m.set_web_limit(Some(512 << 10)).unwrap();
    m.set_torrent_limits(SpeedLimits { down: Some(4 << 20), up: None }).unwrap();
    assert_eq!(m.web_limiter.rate(), 64 << 10);
    assert_eq!(torrent_bps(&m, slow).await, slow);
    m.set_slow(false);
    let usual = (Some(4 << 20), None);
    assert_eq!(m.web_limiter.rate(), 512 << 10);
    assert_eq!(torrent_bps(&m, usual).await, usual);

    // Every night, 23:00 to 06:00.
    let nightly = Schedule { on: true, days: 0x7f, start: 23 * 60, stop: 6 * 60 };
    m.set_slow(true);
    m.set_slow_settings(limits, nightly).unwrap();
    let v = m.view().slow;
    assert!(!v.on, "set times that don't hold turn it off");
    assert_eq!(v.next.as_deref(), Some("23:00"));
    m.pretend_now(at(7, 23, 0));
    assert!(m.view().slow.on, "on when they open");
    assert_eq!(m.view().slow.next.as_deref(), Some("Tue 06:00"));
    assert_eq!(torrent_bps(&m, slow).await, slow);
    m.set_slow(false);
    m.pretend_now(at(8, 1, 0));
    assert!(!m.view().slow.on, "off by hand holds");
    m.pretend_now(at(8, 6, 0));
    m.set_slow(true);
    m.pretend_now(at(8, 12, 0));
    assert!(m.view().slow.on, "on by hand holds");
    assert_eq!(m.web_limiter.rate(), 64 << 10);
    m.pretend_now(at(8, 23, 0));
    assert!(m.view().slow.on);
    m.pretend_now(at(9, 6, 0));
    assert!(!m.view().slow.on, "off when they close");
    assert_eq!(m.web_limiter.rate(), 512 << 10);
    assert_eq!(torrent_bps(&m, usual).await, usual);

    // A whole day (the same time twice) changes at midnight.
    let sundays = Schedule { on: true, days: 1 << 6, start: 10 * 60, stop: 10 * 60 };
    m.set_slow_settings(limits, sundays).unwrap();
    assert_eq!(m.view().slow.next.as_deref(), Some("Sun 00:00"));
    drop(m);

    let m = manager(&d);
    let v = m.view().slow;
    assert_eq!((v.limits, v.schedule), (limits, sundays), "kept");
}

/// A torrent made from files has one hash per piece: none extra when the files fill
/// whole pieces (libtorrent refuses such a torrent), and the last partial piece's even
/// when an empty file comes last.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn made_torrents_have_one_hash_per_piece() {
    const PIECE: usize = 256 * 1024;
    let d = dir("t-hashes");
    for (name, files, pieces) in [
        ("whole", vec![("a.bin", 3 * PIECE), ("b.bin", PIECE)], 4),
        ("part", vec![("a.bin", 3 * PIECE), ("b.bin", 100)], 4),
        ("empty-last", vec![("a.bin", PIECE + 5), ("z.bin", 0)], 2),
        ("one-whole", vec![("only.bin", 2 * PIECE)], 2),
    ] {
        let src = d.join(name);
        std::fs::create_dir_all(&src).unwrap();
        for (f, len) in &files {
            std::fs::write(src.join(f), vec![7u8; *len]).unwrap();
        }
        let from = if files.len() == 1 { src.join(files[0].0) } else { src.clone() };
        let made = librqbit::create_torrent(
            &from,
            librqbit::CreateTorrentOptions { name: None, trackers: vec![], piece_length: Some(PIECE as u32) },
            &librqbit::spawn_utils::BlockingSpawner::new(2),
        )
        .await
        .unwrap();
        let bytes = made.as_bytes().unwrap();
        let t = librqbit_core::torrent_metainfo::torrent_from_bytes(&bytes).unwrap();
        assert_eq!(t.info.data.pieces.as_ref().len(), pieces * 20, "{name}");
    }
}

/// Tags: put on and taken off several downloads at once; the same tag in any case (the
/// spelling in use kept); cleaned and checked; renamed, merged and removed everywhere;
/// kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tags_on_downloads() {
    let d = dir("tags");
    let m = manager(&d);
    let ids: Vec<u64> = (0..3).map(|i| add(&m, &format!("http://127.0.0.1:9/f{i}.bin"))).collect();
    for &id in &ids {
        m.pause(id);
    }
    let tags = |m: &Manager, id| job(m, id).tags;

    m.set_tags(&ids[..2], vec!["  Work   files ".into(), "big".into()], vec![]).unwrap();
    assert_eq!(tags(&m, ids[0]), vec!["big", "Work files"], "cleaned, in order");
    assert!(tags(&m, ids[2]).is_empty(), "only those asked");
    m.set_tags(&ids[1..], vec!["WORK FILES".into()], vec!["BIG".into()]).unwrap();
    assert_eq!(tags(&m, ids[1]), vec!["Work files"], "any case: the same tag, its spelling kept");
    assert_eq!(tags(&m, ids[2]), vec!["Work files"]);
    assert_eq!(tags(&m, ids[0]), vec!["big", "Work files"], "not asked: unchanged");

    assert!(m.set_tags(&ids, vec!["   ".into()], vec![]).is_err(), "empty");
    assert!(m.set_tags(&ids, vec!["x".repeat(41)], vec![]).is_err(), "too long");
    assert!(m.set_tags(&ids, vec!["a\tb\u{7}".into()], vec![]).is_err(), "control characters");
    let many: Vec<String> = (0..19).map(|i| format!("t{i}")).collect();
    assert!(m.set_tags(&ids, many, vec![]).is_err(), "more than 20 on one");
    assert_eq!(tags(&m, ids[1]), vec!["Work files"], "nothing changed when refused");

    m.rename_tag("work FILES", Some("Office".into())).unwrap();
    assert_eq!(tags(&m, ids[0]), vec!["big", "Office"]);
    m.rename_tag("office", Some("BIG".into())).unwrap();
    assert_eq!(tags(&m, ids[0]), vec!["big"], "merged, in the spelling in use");
    assert_eq!(tags(&m, ids[2]), vec!["big"]);
    m.rename_tag("Big", None).unwrap();
    assert!(ids.iter().all(|&id| tags(&m, id).is_empty()), "removed everywhere");

    m.set_tags(&[ids[1]], vec!["keep me".into()], vec![]).unwrap();
    drop(m);
    let m = manager(&d);
    assert_eq!(tags(&m, ids[1]), vec!["keep me"], "kept");
}

/// A local server of fixed files (an HLS stream's playlists and segments).
async fn files_server(files: Vec<(String, Vec<u8>)>) -> String {
    let files: Arc<HashMap<String, Vec<u8>>> = Arc::new(files.into_iter().collect());
    let app = Router::new().fallback(move |uri: axum::http::Uri| {
        let files = files.clone();
        async move {
            match files.get(uri.path()) {
                Some(b) => Response::new(Body::from(b.clone())),
                None => Response::builder().status(StatusCode::NOT_FOUND).body(Body::empty()).unwrap(),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// A stream's sound track chosen by language: the download takes that track, the choice
/// is kept with the queue and in an exported list, and a malformed tag is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_streams_sound_track_is_chosen_by_language() {
    let seg = |tag: u8, n: u8| vec![tag; 30_000 + n as usize];
    let media = |dir: &str, ext: &str| {
        (0..3).map(|n| format!("#EXTINF:2,\n{dir}/{n}.{ext}\n")).collect::<String>() + "#EXT-X-ENDLIST\n"
    };
    let mut files = vec![
        (
            "/s/master.m3u8".to_string(),
            "#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"en.m3u8\"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Français\",LANGUAGE=\"fr\",URI=\"fr.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=900000,AUDIO=\"a\"
v.m3u8
"
            .into(),
        ),
        ("/s/v.m3u8".into(), format!("#EXTM3U\n#EXT-X-TARGETDURATION:2\n{}", media("v", "ts")).into_bytes()),
        ("/s/en.m3u8".into(), format!("#EXTM3U\n#EXT-X-TARGETDURATION:2\n{}", media("en", "aac")).into_bytes()),
        ("/s/fr.m3u8".into(), format!("#EXTM3U\n#EXT-X-TARGETDURATION:2\n{}", media("fr", "aac")).into_bytes()),
    ];
    for (dir, tag) in [("v", 1u8), ("en", 2), ("fr", 3)] {
        for n in 0..3u8 {
            let ext = if dir == "v" { "ts" } else { "aac" };
            files.push((format!("/s/{dir}/{n}.{ext}"), seg(tag, n)));
        }
    }
    let fr: Vec<u8> = (0..3).flat_map(|n| seg(3, n)).collect();
    let base_url = files_server(files).await;
    let d = dir("stream-lang");
    let m = manager(&d);
    let url = format!("{base_url}/s/master.m3u8");
    let bad = m.add(NewDownload { url: url.clone(), audio: Some("fr; rm".into()), ..Default::default() });
    assert!(bad.is_err(), "a malformed tag is refused");

    let id = m.add(NewDownload { url: url.clone(), audio: Some("fr".into()), ..Default::default() }).unwrap();
    wait_for("done", || job(&m, id).state == State::Done).await;
    let also = m.lock().jobs.iter().find(|j| j.id == id).unwrap().also.clone();
    assert_eq!(also.len(), 1, "the sound kept beside the video (no ffmpeg, or it can't join these bytes)");
    assert_eq!(std::fs::read(&also[0]).unwrap(), fr, "the French track");

    // Kept with the queue, and in an exported list.
    let waiting = m.add(NewDownload { url: url.clone(), audio: Some("fr".into()), paused: true, ..Default::default() }).unwrap();
    let text = m.export_text();
    drop(m);
    let m = manager(&d);
    let audio = |m: &Manager, id: u64| m.lock().jobs.iter().find(|j| j.id == id).unwrap().stream.as_ref().unwrap().audio.clone();
    assert_eq!(audio(&m, waiting).as_deref(), Some("fr"));
    let m2 = manager(&dir("stream-lang-import"));
    m2.import_list(&text).unwrap();
    let imported = m2.view().jobs.iter().find(|j| j.kind == "stream").unwrap().id;
    assert_eq!(audio(&m2, imported).as_deref(), Some("fr"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn video_streams_are_joined_into_one_file_named_for_what_it_holds() {
    let segs: Vec<Vec<u8>> = (0..6u8).map(|n| vec![n; 40_000 + n as usize]).collect();
    let mut pl = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
    let mut files = Vec::new();
    for (n, s) in segs.iter().enumerate() {
        pl += &format!("#EXTINF:2,\ns{n}.ts\n");
        files.push((format!("/show/s{n}.ts"), s.clone()));
    }
    files.push(("/live/index.m3u8".into(), pl.clone().into_bytes()));
    files.push(("/show/index.m3u8".into(), (pl + "#EXT-X-ENDLIST\n").into_bytes()));
    // The same segments as one DASH quality, in a manifest.
    let list: String = (0..segs.len()).map(|n| format!(r#"<SegmentURL media="../show/s{n}.ts"/>"#)).collect();
    let mpd = format!(
        r#"<?xml version="1.0"?><MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT12S"><Period>
        <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1"><SegmentList duration="2">{list}</SegmentList></Representation></AdaptationSet>
        </Period></MPD>"#
    );
    files.push(("/dash/movie.mpd".into(), mpd.into_bytes()));
    let base_url = files_server(files).await;
    let d = dir("stream");
    let m = manager(&d);

    let id = add(&m, &format!("{base_url}/show/index.m3u8"));
    let j = job(&m, id);
    assert_eq!((j.kind, j.name.as_str(), j.category), ("stream", "index.mp4", "Video"), "named as a video from the start");
    wait_for("done", || job(&m, id).state == State::Done).await;
    let j = job(&m, id);
    assert!(j.out.ends_with("index.ts"), "{}: MPEG-TS segments make a .ts", j.out);
    assert_eq!(std::fs::read(&j.out).unwrap(), segs.concat());
    assert_eq!((j.total, j.done), (Some(segs.concat().len() as u64), segs.concat().len() as u64));
    assert!(j.parts.is_none() && j.note.is_none());
    assert!(!dm_core::hls::parts_dir(&d.join("index.mp4")).exists(), "no segments left behind");
    let used: u64 = m.view().networks.iter().map(|n| n.used).sum();
    assert!(used >= segs.concat().len() as u64, "data use counted: {used}");

    // A DASH manifest, likewise.
    let dash = add(&m, &format!("{base_url}/dash/movie.mpd"));
    let j = job(&m, dash);
    assert_eq!((j.kind, j.name.as_str(), j.category), ("stream", "movie.mp4", "Video"));
    wait_for("done", || job(&m, dash).state == State::Done).await;
    let j = job(&m, dash);
    assert!(j.out.ends_with("movie.mp4"), "{}", j.out);
    assert_eq!(std::fs::read(&j.out).unwrap(), segs.concat());

    // A live stream fails at once and isn't tried again: it would never finish.
    let live = add(&m, &format!("{base_url}/live/index.m3u8"));
    wait_for("refused", || job(&m, live).state == State::Failed).await;
    let j = job(&m, live);
    assert!(j.error.as_deref().unwrap().contains("live stream"), "{:?}", j.error);
    assert!(j.retry.is_none(), "not retried");

    // Mirrors and checksums are for files.
    let e = m
        .add(NewDownload { url: format!("{base_url}/show/index.m3u8"), sha256: Some("a".repeat(64)), ..Default::default() })
        .unwrap_err();
    assert!(e.contains("streams"), "{e}");
    // Another address, marked a stream by the add dialog.
    let marked = m.add(NewDownload { url: format!("{base_url}/show/index.m3u8?x"), stream: true, ..Default::default() }).unwrap();
    assert_eq!(job(&m, marked).kind, "stream");
    m.remove(marked);
    drop(m);

    // Kept across a restart: still a stream, at its real name.
    let m = manager(&d);
    let j = job(&m, id);
    assert_eq!(j.kind, "stream");
    assert!(j.out.ends_with("index.ts"));
}

/// A small FTP server with one file and one login: enough for the app's side of FTP
/// (dm-core's tests try FTP itself).
async fn ftp_server(path: &'static str, file: Vec<u8>, user: &'static str, pass: &'static str) -> u16 {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let file = Arc::new(file);
    tokio::spawn(async move {
        loop {
            let (c, _) = l.accept().await.unwrap();
            let file = file.clone();
            tokio::spawn(async move {
                let (r, mut w) = c.into_split();
                let mut r = BufReader::new(r);
                let (mut u, mut ok, mut rest, mut pasv) = (String::new(), false, 0usize, None);
                w.write_all(b"220 ready\r\n").await?;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).await? == 0 {
                        return Ok::<_, std::io::Error>(());
                    }
                    let line = line.trim_end().to_string();
                    let (cmd, arg) = line.split_once(' ').unwrap_or((&line, ""));
                    let reply = match cmd {
                        "USER" => {
                            u = arg.to_string();
                            "331 password".to_string()
                        }
                        "PASS" if u == user && arg == pass => {
                            ok = true;
                            "230 logged in".into()
                        }
                        "PASS" => "530 Login incorrect.".into(),
                        _ if !ok => "530 log in first".into(),
                        "TYPE" | "NOOP" => "200 ok".into(),
                        "SIZE" if arg == path => format!("213 {}", file.len()),
                        "MDTM" if arg == path => "213 20261205000000".into(),
                        "REST" => {
                            rest = arg.parse().unwrap();
                            "350 ok".into()
                        }
                        "EPSV" => {
                            let d = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
                            let p = d.local_addr()?.port();
                            pasv = Some(d);
                            format!("229 Extended Passive Mode (|||{p}|)")
                        }
                        "RETR" if arg == path => {
                            w.write_all(b"150 sending\r\n").await?;
                            let (mut d, _) = pasv.take().expect("EPSV first").accept().await?;
                            let sent = d.write_all(&file[rest..]).await.is_ok();
                            drop(d);
                            rest = 0;
                            if sent { "226 done".into() } else { "426 aborted".into() }
                        }
                        _ => "550 no such file".into(),
                    };
                    w.write_all(format!("{reply}\r\n").as_bytes()).await?;
                }
            });
        }
    });
    port
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ftp_downloads_keep_their_login_apart() {
    let file: Vec<u8> = (0..900_000u32).map(|i| (i.wrapping_mul(7) ^ (i >> 5)) as u8).collect();
    let port = ftp_server("pub/os.iso", file.clone(), "me", "hunter2").await;
    let d = dir("ftp");
    let m = manager(&d);
    let id = add(&m, &format!("ftp://me:hunter2@127.0.0.1:{port}/pub/os.iso"));
    let j = job(&m, id);
    assert_eq!(j.name, "os.iso");
    assert_eq!(j.url, format!("ftp://127.0.0.1:{port}/pub/os.iso"), "no login in the address shown");
    wait_for("done", || job(&m, id).state == State::Done).await;
    assert_eq!(std::fs::read(&job(&m, id).out).unwrap(), file);
    let saved = std::fs::read_to_string(d.join("state.json")).unwrap();
    // "me:hunter2" in Base64 is bWU6aHVudGVyMg==.
    assert!(!saved.contains("hunter2") && !saved.contains("bWU6aHVudGVyMg"), "no password saved in the clear");

    let e = m
        .add(NewDownload {
            url: format!("ftp://127.0.0.1:{port}/pub/os.iso"),
            mirrors: vec!["https://mirror.example/os.iso".into()],
            ..Default::default()
        })
        .unwrap_err();
    assert!(e.contains("Mirrors"), "{e}");

    // A wrong password fails at once and isn't tried again; the message doesn't hold it.
    let bad = add(&m, &format!("ftp://me:wrong-pw@127.0.0.1:{port}/pub/os.iso"));
    wait_for("refused", || job(&m, bad).state == State::Failed).await;
    let j = job(&m, bad);
    let why = j.error.clone().unwrap();
    assert!(why.contains("refused the login"), "{why}");
    assert!(!why.contains("wrong-pw"));
    assert!(j.retry.is_none(), "not retried");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sftp_downloads_keep_their_login_apart() {
    let d = dir("sftp");
    let m = manager(&d);
    // Nothing listens on port 1: only what's kept matters here.
    let id = add(&m, "sftp://me:hunter2@127.0.0.1:1/~/pub/os.iso");
    let j = job(&m, id);
    assert_eq!(j.name, "os.iso");
    assert_eq!(j.url, "sftp://127.0.0.1:1/~/pub/os.iso", "no login in the address shown");
    m.pause(id);
    let saved = std::fs::read_to_string(d.join("state.json")).unwrap();
    assert!(saved.contains("sftp://127.0.0.1:1/~/pub/os.iso"));
    assert!(!saved.contains("hunter2") && !saved.contains("bWU6aHVudGVyMg"), "no password saved in the clear");
    // Not a stream, whatever its name; no mirrors.
    let s = add(&m, "sftp://me@127.0.0.1:1/live.m3u8");
    assert_eq!(job(&m, s).name, "live.m3u8");
    let e = m
        .add(NewDownload { url: "sftp://127.0.0.1:1/os.iso".into(), mirrors: vec!["https://mirror.example/os.iso".into()], ..Default::default() })
        .unwrap_err();
    assert!(e.contains("Mirrors"), "{e}");
}

/// A small two-file torrent's file, made here (nothing shares it).
async fn small_torrent(d: &Path) -> Vec<u8> {
    let src = d.join("made").join("album");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("one.bin"), vec![1u8; 300_000]).unwrap();
    std::fs::write(src.join("two.bin"), vec![2u8; 200_000]).unwrap();
    let made = librqbit::create_torrent(
        &src,
        librqbit::CreateTorrentOptions { name: None, trackers: vec!["udp://tracker.example:1337".into()], piece_length: Some(64 * 1024) },
        &librqbit::spawn_utils::BlockingSpawner::new(2),
    )
    .await
    .unwrap();
    made.as_bytes().unwrap().to_vec()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_list_is_exported_without_secrets_and_imported_paused() {
    let (url, _srv) = server(300_000, 0).await;
    let d = dir("export");
    let m = manager(&d);
    // One finished, one waiting with servers, a checksum and tags, an FTP one with a
    // login, a browser's with cookies, and a torrent with one of its files picked.
    let done = add(&m, &url);
    wait_for("done", || job(&m, done).state == State::Done).await;
    let web = m
        .add(NewDownload {
            url: "http://127.0.0.1:1/big.iso".into(),
            mirrors: vec!["http://127.0.0.1:2/big.iso".into()],
            sha256: Some("ab".repeat(32)),
            paused: true,
            ..Default::default()
        })
        .unwrap();
    m.set_tags(&[web], vec!["work".into()], vec![]).unwrap();
    m.add(NewDownload { url: "ftp://me:hunter2@127.0.0.1:1/pub/os.iso".into(), paused: true, ..Default::default() }).unwrap();
    let token = m
        .catch(&dm_host::Caught {
            url: "http://127.0.0.1:1/private.zip".into(),
            cookies: Some("session=s3cr3t-cookie".into()),
            ..Default::default()
        })
        .unwrap()
        .token;
    m.add(NewDownload { url: "http://127.0.0.1:1/private.zip".into(), browser: Some(token), paused: true, ..Default::default() })
        .unwrap();
    let tbytes = small_torrent(&d).await;
    let t = m
        .add_torrent(NewTorrent {
            source: Source { bytes: Some(tbytes.clone()), ..Default::default() },
            folder: None,
            only_files: Some(vec![1]),
            seed_ratio: 2.5,
            seed_time: None,
            paused: true,
        })
        .unwrap();

    let text = m.export_text();
    for secret in ["hunter2", "bWU6aHVudGVyMg", "s3cr3t-cookie", "Cookie"] {
        assert!(!text.contains(secret), "{secret} exported: {text}");
    }
    assert!(!text.contains(&*d.display().to_string().replace('\\', "\\\\")), "no paths of this computer: {text}");
    let path = m.export_list().unwrap();
    assert!(path.starts_with(&*d.display().to_string()) && path.contains("dm-list-"), "{path}");
    let written: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(written["dm_list"], 1);
    assert_eq!(written["downloads"].as_array().unwrap().len(), 5);
    let second = m.export_list().unwrap();
    assert_ne!(path, second, "an earlier export isn't replaced");

    // Another computer: everything but the finished one, paused, in its own folder.
    let d2 = dir("import");
    let m2 = manager(&d2);
    let r = m2.import_list(&text).unwrap();
    assert_eq!(r, ImportReport { added: 4, skipped: 0, finished: 1, failed: vec![] });
    let jobs = m2.view().jobs;
    assert!(jobs.iter().all(|j| j.state == State::Paused), "nothing started");
    assert!(jobs.iter().all(|j| j.out.starts_with(&*d2.display().to_string())), "saved here");
    let w = jobs.iter().find(|j| j.name == "big.iso").unwrap();
    assert_eq!(w.mirrors, vec!["http://127.0.0.1:2/big.iso".to_string()]);
    assert_eq!(w.sha256.as_deref(), Some(&*"ab".repeat(32)));
    assert_eq!(w.tags, vec!["work".to_string()]);
    let f = jobs.iter().find(|j| j.name == "os.iso").unwrap();
    assert_eq!(f.url, "ftp://127.0.0.1:1/pub/os.iso", "the login stays behind");
    let tv = jobs.iter().find(|j| j.kind == "torrent").unwrap();
    let orig = job(&m, t);
    assert_eq!(tv.name, orig.name);
    assert_eq!(tv.total, orig.total, "the same file picked (from the .torrent file)");
    // Again: all already there.
    let r = m2.import_list(&text).unwrap();
    assert_eq!((r.added, r.skipped, r.finished), (0, 4, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn imported_lists_are_checked() {
    let d = dir("import-bad");
    let m = manager(&d);
    // A name aiming outside the download folder lands in it.
    let evil = r#"{"dm_list":1,"downloads":[{"url":"http://127.0.0.1:1/x.exe","name":"..\\..\\..\\Windows\\evil.exe"},
        {"url":"http://127.0.0.1:1/y.bin","name":"/etc/cron.d/y"}]}"#;
    let r = m.import_list(evil).unwrap();
    assert_eq!(r.added, 2, "{r:?}");
    for j in m.view().jobs {
        let out = PathBuf::from(&j.out);
        assert_eq!(out.parent().map(|p| p.starts_with(&d)), Some(true), "{}", j.out);
        assert!(!j.out.contains(".."), "{}", j.out);
    }
    // Links one per line (a magnet among them, a line that isn't a link, a comment).
    let text = "\u{feff}# from another manager\r\nhttps://127.0.0.1:1/a.zip\r\n\r\nmagnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=thing\r\nnot a link\r\nsftp://me@127.0.0.1:1/~/b.tar\r\n";
    let r = m.import_list(text).unwrap();
    assert_eq!((r.added, r.skipped, r.finished), (3, 0, 0), "{r:?}");
    assert_eq!(r.failed, vec!["line 5: not a link".to_string()]);
    assert!(m.view().jobs.iter().all(|j| j.state == State::Paused));

    for (bad, why) in [
        ("{\"dm_list\": 1, \"downloads\": [", "Not a dm download list"),
        ("{\"dm_list\": 7, \"downloads\": []}", "newer dm"),
        ("hello\nworld", "Not a download list"),
    ] {
        let e = m.import_list(bad).unwrap_err();
        assert!(e.contains(why), "{bad}: {e}");
    }
    let big = "x".repeat(listio::IMPORT_MAX_BYTES + 1);
    assert!(m.import_list(&big).unwrap_err().contains("too big"));
    let many = format!("{{\"dm_list\":1,\"downloads\":[{}]}}", vec!["{}"; listio::IMPORT_MAX_ENTRIES + 1].join(","));
    assert!(m.import_list(&many).unwrap_err().contains("at most"));
    let damaged = r#"{"dm_list":1,"downloads":[{"name":"t","torrent":"%%%"},{"name":"nothing"}]}"#;
    let r = m.import_list(damaged).unwrap();
    assert_eq!(r.added, 0);
    assert_eq!(r.failed.len(), 2, "{r:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removed_downloads_are_remembered() {
    let (url, _srv) = server(200_000, 0).await;
    let d = dir("history");
    let m = manager(&d);
    let a = m.add(NewDownload { url: "ftp://me:hunter2@127.0.0.1:1/pub/a.iso".into(), paused: true, ..Default::default() }).unwrap();
    let b = add(&m, &url);
    wait_for("done", || job(&m, b).state == State::Done).await;
    m.remove(a);
    m.clear_done();
    assert!(m.view().jobs.is_empty());
    let h = m.history();
    assert_eq!(h.len(), 2);
    assert_eq!((h[0].name.as_str(), h[0].finished, h[0].size), ("file.bin", true, Some(200_000)), "the latest first");
    assert_eq!((h[1].name.as_str(), h[1].finished, h[1].kind.as_str()), ("a.iso", false, "http"));
    assert_eq!(h[1].link, "ftp://127.0.0.1:1/pub/a.iso", "no login kept");
    assert!(h[0].removed >= h[0].added && h[0].completed.is_some());
    let saved = std::fs::read_to_string(d.join("history.json")).unwrap();
    assert!(!saved.contains("hunter2") && !saved.contains("bWU6aHVudGVyMg"));

    // Kept across a restart; a torrent's is a magnet link.
    drop(m);
    let m = manager(&d);
    assert_eq!(m.history(), h);
    let tbytes = small_torrent(&d).await;
    let t = m
        .add_torrent(NewTorrent {
            source: Source { bytes: Some(tbytes), ..Default::default() },
            folder: None,
            only_files: None,
            seed_ratio: 1.0,
            seed_time: None,
            paused: true,
        })
        .unwrap();
    m.remove(t);
    let h = m.history();
    assert!(h[0].link.starts_with("magnet:?xt=urn:btih:") && h[0].link.contains("tr=udp"), "{}", h[0].link);
    assert_eq!(h[0].kind, "torrent");

    // Forgotten one by one or all at once.
    m.forget_removed(Some(h[1].id));
    assert_eq!(m.history().len(), 2);
    assert!(!m.history().iter().any(|r| r.id == h[1].id));
    m.forget_removed(None);
    assert!(m.history().is_empty());
    assert_eq!(manager(&d).history(), vec![]);

    // At most HISTORY_MAX, the oldest dropped.
    let old: Vec<Removed> = (1..=listio::HISTORY_MAX as u64)
        .map(|i| Removed {
            id: i,
            kind: "http".into(),
            name: format!("f{i}"),
            link: format!("http://x/f{i}"),
            size: None,
            finished: true,
            out: String::new(),
            added: 0,
            completed: None,
            removed: 0,
        })
        .collect();
    std::fs::write(d.join("history.json"), serde_json::to_vec(&old).unwrap()).unwrap();
    let m = manager(&d);
    let c = m.add(NewDownload { url: "http://127.0.0.1:1/c.bin".into(), paused: true, ..Default::default() }).unwrap();
    m.remove(c);
    let h = m.history();
    assert_eq!(h.len(), listio::HISTORY_MAX);
    assert_eq!(h[0].name, "c.bin");
    assert!(!h.iter().any(|r| r.name == "f1"), "the oldest went");
    assert!(h.iter().all(|r| r.id != 0) && h[0].id == listio::HISTORY_MAX as u64 + 1, "ids stay unique");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_grabber_reads_a_page_over_the_lookup_network_with_its_login() {
    use axum::response::IntoResponse;
    use base64::Engine as _;
    let want = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode("me:pw"));
    let app = Router::new().route(
        "/files/",
        get(move |h: HeaderMap| async move {
            if h.get("authorization").and_then(|v| v.to_str().ok()) != Some(want.as_str()) {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            ([("content-type", "text/html")], r#"<a href="a.iso">a</a><a href="b.pdf">b</a><a href="next/">more</a>"#).into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let page = format!("http://{addr}/files/");
    let d = dir("grab");
    let m = manager(&d);

    let e = m.grab_page(&page, false).await.unwrap_err();
    assert!(e.contains("401"), "{e}");
    m.set_login(&page, "me", Some("pw".into())).unwrap();
    let (network, g) = m.grab_page(&format!("  {page} "), false).await.unwrap();
    assert_eq!(network, "net-a");
    let found: Vec<(&str, &str)> = g.found.iter().map(|f| (f.name.as_str(), f.category.as_str())).collect();
    assert_eq!(found, [("a.iso", "Disk images"), ("b.pdf", "Documents"), ("next", "Web pages")]);
}

/// A zip of `files`, made in memory.
fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write as _;
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (n, data) in files {
        z.start_file(*n, zip::write::SimpleFileOptions::default()).unwrap();
        z.write_all(data).unwrap();
    }
    z.finish().unwrap().into_inner()
}

/// A server for one file's bytes, at any name: its base address.
async fn file_server(body: Vec<u8>) -> String {
    let body = Bytes::from(body);
    let app = Router::new().route("/{name}", get(move || async move { body.clone() }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// A stand-in virus scanner that ends with `code` (the file is passed after it).
fn fake_scanner(code: i32) -> ScanWith {
    if cfg!(windows) {
        ScanWith::Custom { program: "cmd".into(), args: format!("/c exit {code}") }
    } else {
        ScanWith::Custom { program: "sh".into(), args: format!("-c \"exit {code}\"") }
    }
}

fn after_of(m: &Manager, id: u64) -> after::After {
    job(m, id).after.unwrap_or_default()
}

fn settled(m: &Manager, id: u64) -> bool {
    let j = job(m, id);
    j.state == State::Done && j.after.as_ref().is_some_and(|a| a.step.is_none())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finished_archives_are_scanned_then_unpacked() {
    let d = dir("after-ok");
    let base = file_server(zip_of(&[("a.txt", b"alpha"), ("sub/b.txt", b"beta")])).await;
    let m = manager(&d);
    let settings = AfterSettings { unpack: true, delete_archive: false, scan: fake_scanner(0) };
    m.set_after(settings.clone()).unwrap();
    assert_eq!(m.view().after.settings, settings);

    let id = add(&m, &format!("{base}/pack.zip"));
    wait_for("scanned and unpacked", || settled(&m, id)).await;
    let a = after_of(&m, id);
    let scan = a.scan.as_ref().unwrap();
    assert!(scan.clean && scan.by == if cfg!(windows) { "cmd" } else { "sh" }, "{a:?}");
    let u = a.unpacked.as_ref().unwrap();
    assert_eq!(u.path, d.join("pack").to_string_lossy());
    // Two files and the folder "sub".
    assert_eq!((u.files, u.bytes, u.deleted), (3, 9, false));
    assert_eq!(std::fs::read_to_string(d.join("pack").join("sub").join("b.txt")).unwrap(), "beta");
    assert!(d.join("pack.zip").is_file());
    assert!(a.error.is_none(), "{a:?}");

    // Not an archive: scanned only.
    let plain = add(&m, &format!("{base}/notes.bin"));
    wait_for("scanned", || settled(&m, plain)).await;
    let a = after_of(&m, plain);
    assert!(a.scan.is_some_and(|s| s.clean) && a.unpacked.is_none(), "{:?}", after_of(&m, plain));

    // Kept with the queue.
    drop(m);
    let m = manager(&d);
    assert_eq!(after_of(&m, id).unpacked.unwrap().files, 3);
    assert_eq!(m.view().after.settings, settings);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flagged_file_is_not_unpacked_and_is_announced() {
    let d = dir("after-threat");
    let base = file_server(zip_of(&[("x.exe", b"MZ")])).await;
    let m = manager(&d);
    let seen: Arc<std::sync::Mutex<Vec<Notice>>> = Default::default();
    let s2 = seen.clone();
    m.on_notice(Arc::new(move |n| s2.lock().unwrap().push(n)));
    m.set_after(AfterSettings { unpack: true, delete_archive: true, scan: fake_scanner(1) }).unwrap();
    let id = add(&m, &format!("{base}/bad.zip"));
    wait_for("flagged", || settled(&m, id)).await;
    let a = after_of(&m, id);
    assert!(a.scan.as_ref().is_some_and(|s| !s.clean), "{a:?}");
    assert!(a.unpacked.is_none() && a.error.as_deref().unwrap_or("").contains("flagged"), "{a:?}");
    assert!(!d.join("x.exe").exists() && d.join("bad.zip").is_file());
    wait_for("the notice", || seen.lock().unwrap().iter().any(|n| matches!(n, Notice::Threat { name, .. } if name == "bad.zip"))).await;

    // Unpack anyway, from the menu: the archive is then deleted, as set.
    m.unpack_now(id).unwrap();
    wait_for("unpacked", || after_of(&m, id).unpacked.is_some()).await;
    let a = after_of(&m, id);
    assert!(a.unpacked.as_ref().unwrap().deleted && !d.join("bad.zip").exists(), "{a:?}");
    assert!(d.join("x.exe").is_file());
    // The scan's finding stays on record.
    assert!(a.scan.is_some_and(|s| !s.clean));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scans_and_unpacking_say_what_went_wrong() {
    let d = dir("after-bad");
    let base = file_server(b"plain bytes".to_vec()).await;
    let m = manager(&d);
    // Nothing set: nothing runs.
    let id = add(&m, &format!("{base}/file.zip"));
    wait_for("done", || job(&m, id).state == State::Done).await;
    assert!(job(&m, id).after.is_none());
    assert_eq!(m.scan_now(id).unwrap_err(), "Choose a virus scanner in Settings first");

    // A program that isn't there, and one that can't be run.
    let e = m.set_after(AfterSettings { scan: ScanWith::Custom { program: "no-such-scanner-dm".into(), args: String::new() }, ..Default::default() }).unwrap_err();
    assert!(e.contains("no program"), "{e}");
    std::fs::write(d.join("not-a-program.txt"), "text").unwrap();
    let not_run = ScanWith::Custom { program: d.join("not-a-program.txt").to_string_lossy().into_owned(), args: String::new() };
    m.set_after(AfterSettings { scan: not_run, ..Default::default() }).unwrap();
    m.scan_now(id).unwrap();
    wait_for("the scan's failure", || settled(&m, id)).await;
    let a = after_of(&m, id);
    assert!(a.scan.is_none() && a.error.as_deref().unwrap_or("").contains("Couldn't run"), "{a:?}");

    // A scan that fails doesn't let the archive be unpacked unchecked.
    let zips = file_server(zip_of(&[("a.txt", b"alpha")])).await;
    m.set_after(AfterSettings { unpack: true, scan: ScanWith::Custom { program: d.join("not-a-program.txt").to_string_lossy().into_owned(), args: String::new() }, ..Default::default() }).unwrap();
    let packed = add(&m, &format!("{zips}/unchecked.zip"));
    wait_for("the scan's failure", || settled(&m, packed)).await;
    let a = after_of(&m, packed);
    assert!(a.unpacked.is_none() && a.error.as_deref().unwrap_or("").contains("Not unpacked: right-click"), "{a:?}");
    assert!(!d.join("unchecked").exists() && d.join("unchecked.zip").is_file());
    m.set_after(AfterSettings { scan: ScanWith::Custom { program: d.join("not-a-program.txt").to_string_lossy().into_owned(), args: String::new() }, ..Default::default() }).unwrap();

    // It isn't a zip at all.
    m.unpack_now(id).unwrap();
    wait_for("the unpack's failure", || after_of(&m, id).error.as_deref().is_some_and(|e| e.contains("Not unpacked"))).await;
    assert!(after_of(&m, id).error.unwrap().contains("Not a zip"));
    assert_eq!(std::fs::read_dir(&d).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(".dmunpack")).count(), 0);

    // Not an archive by name; not finished; gone.
    let other = add(&m, &format!("{base}/movie.mkv"));
    // (The scanner set above scans it as it finishes: wait for that, or it's busy.)
    wait_for("its scan to end", || settled(&m, other)).await;
    assert!(m.unpack_now(other).unwrap_err().contains("isn't an archive"));
    std::fs::remove_file(d.join("movie.mkv")).unwrap();
    m.set_after(AfterSettings { scan: fake_scanner(0), ..Default::default() }).unwrap();
    assert!(m.scan_now(other).unwrap_err().contains("isn't there any more"));
    assert!(m.scan_now(9999).is_err());

    // What a restart finds of work that was running: an unpack's work folder is cleared.
    std::fs::create_dir_all(d.join("cut.dmunpack").join("in")).unwrap();
    std::fs::write(d.join("cut.dmunpack").join("in").join("a.txt"), "part").unwrap();
    let a = after::After { step: Some(after::Step::Unpacking), progress: Some(0.5), ..Default::default() }.interrupted(&d.join("cut.zip"));
    assert!(a.step.is_none() && a.progress.is_none() && a.error.unwrap().contains("right-click → Unpack"));
    assert!(!d.join("cut.dmunpack").exists());
    // A scan cut short leaves nothing to clear, and touches nothing.
    std::fs::create_dir(d.join("scan.dmunpack")).unwrap();
    let a = after::After { step: Some(after::Step::Scanning), ..Default::default() }.interrupted(&d.join("scan.zip"));
    assert!(a.error.unwrap().contains("Scan for viruses") && d.join("scan.dmunpack").exists());
}

/// The queue's When-done action waits for a scan, and still comes when the scan's
/// download is cleared from the list (the scan then stops).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clearing_a_download_being_scanned_lets_when_done_go_on() {
    let d = dir("after-clear");
    let base = file_server(b"bytes".to_vec()).await;
    let m = manager(&d);
    let quits = Arc::new(AtomicU64::new(0));
    let q = quits.clone();
    m.on_done(Arc::new(move |_| {
        q.fetch_add(1, SeqCst);
    }));
    // Half a minute, the file named where it's ignored.
    let slow = if cfg!(windows) {
        ScanWith::Custom { program: "cmd".into(), args: "/c ping -n 30 127.0.0.1 >nul & rem {file}".into() }
    } else {
        ScanWith::Custom { program: "sh".into(), args: "-c \"sleep 30\" {file}".into() }
    };
    m.set_after(AfterSettings { scan: slow, ..Default::default() }).unwrap();
    m.set_when_done(WhenDone::ShutDown);
    let id = add(&m, &format!("{base}/file.bin"));
    wait_for("scanning", || after_of(&m, id).step == Some(after::Step::Scanning)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(quits.load(SeqCst), 0, "the scan holds it back: {:?}", after_of(&m, id));
    m.clear_done();
    wait_for("when done", || quits.load(SeqCst) == 1).await;
}

/// "Then delete the archive" keeps it when something in it wasn't unpacked (a link):
/// the archive is all that has it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_archive_with_entries_left_out_is_kept() {
    let d = dir("after-keep");
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    z.start_file("pack/a.txt", zip::write::SimpleFileOptions::default()).unwrap();
    std::io::Write::write_all(&mut z, b"a").unwrap();
    z.add_symlink("pack/link", "a.txt", zip::write::SimpleFileOptions::default()).unwrap();
    let base = file_server(z.finish().unwrap().into_inner()).await;
    let m = manager(&d);
    m.set_after(AfterSettings { unpack: true, delete_archive: true, scan: ScanWith::Off }).unwrap();
    let id = add(&m, &format!("{base}/pack.zip"));
    wait_for("unpacked", || settled(&m, id)).await;
    let a = after_of(&m, id);
    let u = a.unpacked.as_ref().unwrap();
    assert!(u.skipped == 1 && !u.deleted && a.error.as_deref().unwrap_or("").contains("archive was kept"), "{a:?}");
    assert!(d.join("pack.zip").is_file() && d.join("pack").join("a.txt").is_file());
}

#[test]
fn scanner_arguments_split_like_a_command_line() {
    assert_eq!(after::split_args(r#"--a "two words" {file}  x"#), ["--a", "two words", "{file}", "x"]);
    assert_eq!(after::split_args(r#""" a"#), ["", "a"]);
    assert!(after::split_args("   ").is_empty());
}

/// A scanner that prints `say` and ends with `code`, read as Windows Defender is.
fn defender_like(say: &str, code: i32) -> after::Scanner {
    let (program, args) = if cfg!(windows) {
        ("cmd", vec!["/c".to_string(), format!("echo {say}& exit {code}")])
    } else {
        ("sh", vec!["-c".to_string(), format!("echo '{say}'; exit {code}")])
    };
    let mut s = after::custom_scanner(program, "").unwrap();
    s.args = args;
    s.threat = &[2];
    s.failed = &["[Failed]", "Failed with hr"];
    s.hint = Some("may be turned off");
    s
}

#[test]
fn defenders_output_tells_a_threat_from_a_failure() {
    let f = dm_core::test_dir::path("scan-target.txt");
    std::fs::write(&f, "x").unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let run = |say: &str, code| after::run_scan(&defender_like(say, code), &f, &stop);
    let clean = run("Scanning the file found no threats.", 0).unwrap();
    assert!(clean.clean && clean.detail.is_none());
    let threat = run("Threat                  : Virus:DOS/EICAR_Test_File", 2).unwrap();
    assert!(!threat.clean && threat.detail.as_deref() == Some("Threat                  : Virus:DOS/EICAR_Test_File"), "{threat:?}");
    // Exit 2 as well, but it didn't scan: not a threat.
    let e = run("CmdTool: Failed with hr = 0x80004005.", 2).unwrap_err();
    assert!(e.contains("couldn't scan it") && e.contains("0x80004005") && e.ends_with("may be turned off"), "{e}");
    // The threat's own line, not the report's heading above it.
    let report = if cfg!(windows) {
        "----- Threat information -----& echo Threat                  : Virus:DOS/EICAR_Test_File"
    } else {
        "----- Threat information -----'; echo 'Threat                  : Virus:DOS/EICAR_Test_File"
    };
    assert_eq!(run(report, 2).unwrap().detail.as_deref(), Some("Threat                  : Virus:DOS/EICAR_Test_File"));
    // Output that isn't UTF-8 (cmd writes "é" in the console's code page) is still
    // read: a failure, not a threat.
    let e = run("CmdTool: Failed with hr = 0x80004005. See C:\\Users\\José\\MpCmdRun.log", 2).unwrap_err();
    assert!(e.contains("couldn't scan it"), "{e}");
    // A helper it leaves running with its output open doesn't hold the scan up.
    let helper = if cfg!(windows) { "x& start /b ping -n 25 127.0.0.1" } else { "x'; sleep 25 & echo '" };
    let t = Instant::now();
    assert!(run(helper, 0).unwrap().clean);
    assert!(t.elapsed() < Duration::from_secs(12), "{:?}", t.elapsed());
    // Some other code: a failure too.
    assert!(run("odd", 5).unwrap_err().contains("exit 5"));
    // Stopped.
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let slow = if cfg!(windows) { "ping -n 30 127.0.0.1 >nul" } else { "sleep 30" };
    let t = Instant::now();
    assert_eq!(run(slow, 0).unwrap_err(), "Stopped");
    assert!(t.elapsed() < Duration::from_secs(10));
}

// Torrents over several networks. On loopback, two networks are told apart by the
// address connections come from: 127.0.0.1 and 127.0.0.2.

fn nets_by_address(second: &'static str, metered: Option<bool>) -> Discover {
    Arc::new(move || {
        [("net-a", Ipv4Addr::new(127, 0, 0, 1), None), (second, Ipv4Addr::new(127, 0, 0, 2), metered)]
            .into_iter()
            .enumerate()
            .map(|(i, (n, ip, metered))| LinkInfo {
                name: n.into(),
                device: String::new(),
                description: None,
                index: i as u32,
                kind: "Test".into(),
                ipv4: Some(ip),
                gateway: Some(ip),
                speed_bps: None,
                usable: true,
                reason: None,
                metered,
                ipv6: None,
            })
            .collect()
    })
}

/// A second seeder of the seeder's files (at its own port).
async fn second_seeder(d: &Path, bytes: &[u8]) -> (Arc<Session>, SocketAddr) {
    let s = Session::new_with_opts(d.join("seed2"), local_session_opts()).await.unwrap();
    let h = s
        .add_torrent(
            AddTorrent::from_bytes(bytes.to_vec()),
            Some(AddTorrentOptions {
                output_folder: Some(d.join("seed").join("movie").display().to_string()),
                overwrite: true,
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    let t = Instant::now();
    while !h.stats().finished {
        assert!(t.elapsed() < Duration::from_secs(15), "second seeder checked its files");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let addr = s.listen_addr().unwrap();
    (s, addr)
}

/// What a peer that only asks saw of one connection dm made to it: where it came from,
/// the ids of the messages dm sent (1 unchoke, 5 bitfield, 7 a piece …), and whether
/// dm closed it, and when.
#[derive(Debug)]
struct Asked {
    from: std::net::IpAddr,
    ids: Vec<u8>,
    closed_after: Option<Duration>,
}

/// A peer with nothing that, once dm connects, says it's interested and asks for the
/// first 16 KiB of piece 0, then notes what dm sends for `watch`.
async fn asking_peer(info_hash: [u8; 20], watch: Duration) -> (SocketAddr, tokio::sync::mpsc::UnboundedReceiver<Asked>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut s, from)) = l.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                let start = tokio::time::Instant::now();
                let mut hs = [0u8; 68];
                if s.read_exact(&mut hs).await.is_err() {
                    return;
                }
                let mut out = vec![19u8];
                out.extend_from_slice(b"BitTorrent protocol");
                out.extend_from_slice(&[0; 8]);
                out.extend_from_slice(&info_hash);
                out.extend_from_slice(b"-XX0001-asking-peer!");
                out.extend_from_slice(&[0, 0, 0, 1, 2]);
                out.extend_from_slice(&[0, 0, 0, 13, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0]);
                if s.write_all(&out).await.is_err() {
                    return;
                }
                let mut seen = Asked { from: from.ip(), ids: Vec::new(), closed_after: None };
                let end = start + watch;
                loop {
                    let mut len = [0u8; 4];
                    match tokio::time::timeout_at(end, s.read_exact(&mut len)).await {
                        Err(_) => break,
                        Ok(Err(_)) => {
                            seen.closed_after = Some(start.elapsed());
                            break;
                        }
                        Ok(Ok(_)) => {}
                    }
                    let n = u32::from_be_bytes(len) as usize;
                    if n == 0 {
                        continue;
                    }
                    let mut body = vec![0u8; n];
                    match tokio::time::timeout_at(end, s.read_exact(&mut body)).await {
                        Err(_) => break,
                        Ok(Err(_)) => {
                            seen.closed_after = Some(start.elapsed());
                            break;
                        }
                        Ok(Ok(_)) => seen.ids.push(body[0]),
                    }
                }
                let _ = tx.send(seen);
            });
        }
    });
    (addr, rx)
}

fn hash_bytes(hex: &str) -> [u8; 20] {
    let mut h = [0u8; 20];
    for (i, b) in h.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
    }
    h
}

/// dm with the seeder's files already in its download folder, sharing them to two
/// asking peers, on `nets`; the torrent's id.
async fn sharing_dm(name: &str, nets: Discover, metered_too: bool, watch: Duration) -> (Arc<Manager>, u64, Vec<tokio::sync::mpsc::UnboundedReceiver<Asked>>, PathBuf) {
    sharing_dm_with(name, nets, metered_too, watch, 2, None).await
}

/// As [`sharing_dm`], with `peers` asking peers and a torrent's peer limit of `limit`.
async fn sharing_dm_with(
    name: &str,
    nets: Discover,
    metered_too: bool,
    watch: Duration,
    peers: usize,
    limit: Option<usize>,
) -> (Arc<Manager>, u64, Vec<tokio::sync::mpsc::UnboundedReceiver<Asked>>, PathBuf) {
    sharing_dm_super(name, nets, metered_too, watch, peers, limit, false).await
}

/// As [`sharing_dm_with`], super-seeding from the start if `super_seed` (the torrent is
/// added paused, turned on, then resumed, so no peer is reached before).
async fn sharing_dm_super(
    name: &str,
    nets: Discover,
    metered_too: bool,
    watch: Duration,
    peers: usize,
    limit: Option<usize>,
    super_seed: bool,
) -> (Arc<Manager>, u64, Vec<tokio::sync::mpsc::UnboundedReceiver<Asked>>, PathBuf) {
    let d = dir(name);
    let (bytes, seed, _, a, b) = seeder(&d).await;
    seed.stop().await;
    let info = torrents::inspect(&Source { bytes: Some(bytes.clone()), ..Default::default() }).unwrap();
    let (mut addrs, mut rx) = (Vec::new(), Vec::new());
    for _ in 0..peers {
        let (p, r) = asking_peer(hash_bytes(&info.info_hash), watch).await;
        addrs.push(p);
        rx.push(r);
    }
    let dl = d.join("dl");
    std::fs::create_dir_all(dl.join("movie")).unwrap();
    std::fs::write(dl.join("movie").join("a.bin"), &a).unwrap();
    std::fs::write(dl.join("movie").join("b.bin"), &b).unwrap();
    let m = Manager::new(Handle::current(), nets, Some(d.join("state.json")), d.clone(), base());
    m.set_torrent_metered(metered_too);
    m.set_torrent_options(TorrentOptions { peer_limit: limit, ..local_torrents(addrs) });
    if !super_seed {
        let id = add_t(&m, &bytes, &dl, None, 1.0);
        return (m, id, rx, d);
    }
    let id = m
        .add_torrent(NewTorrent {
            source: Source { bytes: Some(bytes.to_vec()), ..Default::default() },
            folder: Some(dl.display().to_string()),
            only_files: None,
            seed_ratio: 1.0,
            seed_time: None,
            paused: true,
        })
        .unwrap();
    m.set_super_seed(id, true).unwrap();
    m.resume(id);
    (m, id, rx, d)
}

async fn both(rx: &mut [tokio::sync::mpsc::UnboundedReceiver<Asked>]) -> Vec<Asked> {
    let mut v = Vec::new();
    for r in rx.iter_mut() {
        v.push(tokio::time::timeout(Duration::from_secs(30), r.recv()).await.expect("dm connected to the peer").unwrap());
    }
    v.sort_by_key(|a| a.from);
    v
}

/// With two networks that aren't metered, a torrent's peers are spread over both, and
/// what each brings counts toward that network.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_reaches_peers_over_every_network_that_isnt_metered() {
    let d = dir("t-spread");
    let (bytes, seed, seed_addr, a, b) = seeder(&d).await;
    let (seed2, seed2_addr) = second_seeder(&d, &bytes).await;
    // On loopback one peer could send all 4 MiB before the other sent anything (1 run in
    // 60): at 1 MiB/s each, the download takes long enough for both to bring some.
    for s in [&seed, &seed2] {
        s.ratelimits.set_upload_bps(std::num::NonZeroU32::new(1024 * 1024));
    }
    let m = Manager::new(Handle::current(), nets_by_address("net-b", None), Some(d.join("state.json")), d.clone(), base());
    m.set_torrent_options(local_torrents(vec![seed_addr, seed2_addr]));
    let v = m.view();
    assert_eq!(v.torrent_network.as_deref(), Some("net-a"));
    assert_eq!(v.torrent_also, vec![TorrentAlso { name: "net-b".into(), upload: true }]);
    let dl = d.join("dl");
    let id = add_t(&m, &bytes, &dl, None, 0.0);
    wait_for("torrent downloaded", || job(&m, id).state == State::Done).await;
    assert_eq!(std::fs::read(dl.join("movie").join("a.bin")).unwrap(), a);
    assert_eq!(std::fs::read(dl.join("movie").join("b.bin")).unwrap(), b);
    let v = m.view();
    let used = |n: &str| v.networks.iter().find(|x| x.name == n).unwrap().used;
    assert!(used("net-a") > 0 && used("net-b") > 0, "both networks brought data: {} and {}", used("net-a"), used("net-b"));
    assert!(used("net-a") + used("net-b") >= 4 * 1024 * 1024);
    seed.stop().await;
    seed2.stop().await;
}

/// A metered network (here, allowed for torrents) only downloads: a peer reached over
/// it is never unchoked, and what it asks for isn't sent; a peer reached over the
/// network that isn't metered is unchoked and sent what it asks for. (A limit of one
/// peer, so the second is one the metered network may reach beyond it.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peers_over_a_metered_network_are_never_uploaded_to() {
    let (m, id, mut rx, _d) =
        sharing_dm_with("t-metered", nets_by_address("Phone", Some(true)), true, Duration::from_secs(4), 2, Some(1)).await;
    assert_eq!(m.view().torrent_also, vec![TorrentAlso { name: "Phone".into(), upload: false }]);
    let seen = both(&mut rx).await;
    let home: std::net::IpAddr = "127.0.0.1".parse().unwrap();
    let phone: std::net::IpAddr = "127.0.0.2".parse().unwrap();
    assert_eq!(seen.iter().map(|a| a.from).collect::<Vec<_>>(), vec![home, phone], "one peer over each network");
    assert!(seen[0].ids.contains(&1) && seen[0].ids.contains(&7), "over net-a: unchoked and sent the block: {:?}", seen[0]);
    assert!(!seen[1].ids.contains(&1) && !seen[1].ids.contains(&7), "over the phone: neither: {:?}", seen[1]);
    assert_eq!(seen[1].closed_after, None, "the connection stays (it may still bring data)");
    let up = job(&m, id).torrent.unwrap().uploaded;
    assert!(up >= 16 * 1024, "the block sent over net-a counts: {up}");
}

/// Super-seeding's offers ("have" messages, one piece at a time) invite a peer to
/// download from dm, so a peer over a download-only network gets none: the one over
/// net-a is offered a piece, the one over the phone hears of nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn super_seeding_offers_nothing_over_a_download_only_network() {
    let (m, id, mut rx, _d) =
        sharing_dm_super("t-super-metered", nets_by_address("Phone", Some(true)), true, Duration::from_secs(4), 2, Some(1), true).await;
    assert!(job(&m, id).torrent.unwrap().super_seed);
    let seen = both(&mut rx).await;
    let home: std::net::IpAddr = "127.0.0.1".parse().unwrap();
    let phone: std::net::IpAddr = "127.0.0.2".parse().unwrap();
    assert_eq!(seen.iter().map(|a| a.from).collect::<Vec<_>>(), vec![home, phone], "one peer over each network");
    assert_eq!(seen[0].ids.iter().filter(|&&i| i == 4).count(), 1, "over net-a: one piece offered: {:?}", seen[0]);
    assert!(!seen[1].ids.contains(&4), "over the phone: nothing offered: {:?}", seen[1]);
}

/// A metered network gets no peer the networks that upload have room for: with the
/// usual limit, both peers are reached over net-a, though the phone has none (before,
/// each new connection went out of the network with the fewest, so the phone took
/// about half a swarm's peers, ones net-a would have had).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_metered_network_gets_no_peer_the_others_have_room_for() {
    let (m, id, mut rx, _d) = sharing_dm("t-metered-room", nets_by_address("Phone", Some(true)), true, Duration::from_secs(3)).await;
    assert_eq!(m.view().torrent_also, vec![TorrentAlso { name: "Phone".into(), upload: false }]);
    let seen = both(&mut rx).await;
    let home: std::net::IpAddr = "127.0.0.1".parse().unwrap();
    assert!(seen.iter().all(|a| a.from == home), "both over net-a: {seen:?}");
    let nets: Vec<String> = job(&m, id).nets.iter().map(|n| n.name.clone()).collect();
    assert_eq!(nets, ["net-a"], "no connection over the phone");
}

/// Beyond the limit, download-only networks reach half as many peers again (here one,
/// with a limit of one), and only they: a third peer waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn beyond_the_limit_only_a_metered_network_reaches_more_peers() {
    let (m, id, _rx, _d) =
        sharing_dm_with("t-extra", nets_by_address("Phone", Some(true)), true, Duration::from_secs(10), 3, Some(1)).await;
    let conns = || -> Vec<(String, usize)> { job(&m, id).nets.iter().map(|n| (n.name.clone(), n.connections)).collect() };
    let want = vec![("Phone".to_string(), 1), ("net-a".to_string(), 1)];
    wait_for("a peer over each network", || conns() == want).await;
    // The peers stay connected for 10 s; the third isn't reached meanwhile.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(conns(), want, "the third peer waits");
}

/// A second network that uploads gets no extra peers: at the limit, a peer waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_that_uploads_gets_no_peers_beyond_the_limit() {
    let (m, id, _rx, _d) =
        sharing_dm_with("t-no-extra", nets_by_address("net-b", None), false, Duration::from_secs(10), 2, Some(1)).await;
    let conns = || -> usize { job(&m, id).nets.iter().map(|n| n.connections).sum() };
    wait_for("a peer", || conns() == 1).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(conns(), 1, "the second peer waits");
}

/// Off (the default), a metered network carries no torrent connection at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_the_setting_no_peer_is_reached_over_a_metered_network() {
    let (m, _id, mut rx, _d) = sharing_dm("t-metered-off", nets_by_address("Phone", Some(true)), false, Duration::from_secs(2)).await;
    assert!(m.view().torrent_also.is_empty());
    assert!(!m.view().torrent_metered);
    let seen = both(&mut rx).await;
    assert!(seen.iter().all(|a| a.from == "127.0.0.1".parse::<std::net::IpAddr>().unwrap()), "{seen:?}");
}

/// A network turned off has its peers dropped at once; the others keep theirs. The
/// peer list says which network each peer is on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_turned_off_drops_its_torrent_peers() {
    let (m, id, mut rx, _d) =
        sharing_dm_with("t-net-off", nets_by_address("Phone", Some(true)), true, Duration::from_secs(8), 2, Some(1)).await;
    wait_for("a peer on each network", || {
        let j = job(&m, id);
        let mut n: Vec<String> = j.torrent.map(|t| t.peer_list.into_iter().map(|p| p.network).collect()).unwrap_or_default();
        n.sort();
        let nets: Vec<(String, usize)> = j.nets.iter().map(|n| (n.name.clone(), n.connections)).collect();
        n == ["Phone", "net-a"] && nets == [("Phone".to_string(), 1), ("net-a".to_string(), 1)]
    })
    .await;
    let off_at = Instant::now();
    m.set_network("Phone", false);
    let seen = both(&mut rx).await;
    assert_eq!(seen[0].closed_after, None, "net-a's peer stays: {:?}", seen[0]);
    assert!(seen[1].closed_after.is_some(), "the phone's peer is dropped: {:?}", seen[1]);
    assert!(off_at.elapsed() < Duration::from_secs(8));
    assert!(m.view().torrent_also.is_empty());
}

/// A torrent can leave a network out while it runs: its peers there are dropped at
/// once and those on the torrents' own network stay. The network stays on for other
/// torrents, and the choice is kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_can_leave_a_network_out_while_it_runs() {
    let (m, id, mut rx, d) = sharing_dm("t-leave-out", nets_by_address("net-b", None), false, Duration::from_secs(8)).await;
    wait_for("a peer on each network", || {
        let nets: Vec<(String, usize)> = job(&m, id).nets.iter().map(|n| (n.name.clone(), n.connections)).collect();
        nets == [("net-a".to_string(), 1), ("net-b".to_string(), 1)]
    })
    .await;
    let at = Instant::now();
    m.set_torrent_nets(&[id], vec!["net-b".into(), " ".into(), "net-b".into()]).unwrap();
    assert_eq!(job(&m, id).torrent.unwrap().nets_off, vec!["net-b".to_string()]);
    let seen = both(&mut rx).await;
    assert_eq!(seen[0].closed_after, None, "net-a's peer stays: {:?}", seen[0]);
    assert!(seen[1].closed_after.is_some(), "net-b's peer is dropped: {:?}", seen[1]);
    assert!(at.elapsed() < Duration::from_secs(8));
    assert_eq!(m.view().torrent_also.len(), 1, "net-b is still on for torrents");
    let saved = std::fs::read_to_string(d.join("state.json")).unwrap();
    let saved: serde_json::Value = serde_json::from_str(&saved).unwrap();
    assert!(saved.to_string().contains(r#""nets_off":["net-b"]"#), "kept");
    assert!(m.set_torrent_nets(&[id + 1000], vec![]).is_err());
}

/// Left out from the start (chosen while paused), a network brings the torrent
/// nothing: every byte comes over the torrents' own network.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_left_out_brings_a_torrent_nothing() {
    let d = dir("t-left-out");
    let (bytes, seed, seed_addr, a, b) = seeder(&d).await;
    let (seed2, seed2_addr) = second_seeder(&d, &bytes).await;
    let m = Manager::new(Handle::current(), nets_by_address("net-b", None), Some(d.join("state.json")), d.clone(), base());
    m.set_torrent_options(local_torrents(vec![seed_addr, seed2_addr]));
    let dl = d.join("dl");
    let id = m
        .add_torrent(NewTorrent {
            source: Source { bytes: Some(bytes.to_vec()), ..Default::default() },
            folder: Some(dl.display().to_string()),
            only_files: None,
            seed_ratio: 0.0,
            seed_time: None,
            paused: true,
        })
        .unwrap();
    m.set_torrent_nets(&[id], vec!["net-b".into()]).unwrap();
    m.resume(id);
    wait_for("torrent downloaded", || job(&m, id).state == State::Done).await;
    assert_eq!(std::fs::read(dl.join("movie").join("a.bin")).unwrap(), a);
    assert_eq!(std::fs::read(dl.join("movie").join("b.bin")).unwrap(), b);
    let v = m.view();
    let used = |n: &str| v.networks.iter().find(|x| x.name == n).unwrap().used;
    assert_eq!(used("net-b"), 0, "nothing over the network left out");
    assert!(used("net-a") >= 4 * 1024 * 1024);
    // Not even a connection: a network is listed for a torrent from its first one.
    let nets: Vec<String> = job(&m, id).nets.iter().map(|n| n.name.clone()).collect();
    assert_eq!(nets, ["net-a"], "no peer was reached over net-b");
    seed.stop().await;
    seed2.stop().await;
}

/// Over a capped network torrents ask for no more than its cap has room for: requests
/// in flight included, so the cap isn't overshot; the rest comes over the other one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_capped_network_brings_a_torrent_no_more_than_its_room() {
    let d = dir("t-cap");
    let (bytes, seed, seed_addr, a, _) = seeder(&d).await;
    let (seed2, seed2_addr) = second_seeder(&d, &bytes).await;
    let m = Manager::new(Handle::current(), nets_by_address("Phone", Some(true)), Some(d.join("state.json")), d.clone(), base());
    m.set_torrent_metered(true);
    const CAP: u64 = 1024 * 1024;
    m.set_cap("Phone", Some((CAP, Period::Never))).unwrap();
    // One peer under the limit, so the phone reaches the other.
    m.set_torrent_options(TorrentOptions { peer_limit: Some(1), ..local_torrents(vec![seed_addr, seed2_addr]) });
    let dl = d.join("dl");
    let id = add_t(&m, &bytes, &dl, None, 0.0);
    wait_for("torrent downloaded", || job(&m, id).state == State::Done).await;
    assert_eq!(std::fs::read(dl.join("movie").join("a.bin")).unwrap(), a);
    let v = m.view();
    let n = v.networks.iter().find(|x| x.name == "Phone").unwrap();
    let (phone, stop) = (n.used, n.cap.as_ref().unwrap().stop_at);
    assert!(phone > 0, "the phone brought some");
    assert!(n.cap.as_ref().unwrap().used >= phone, "its cap was charged for it: {:?}", n.cap);
    assert!(phone <= stop, "no more than the cap's room: {phone} > {stop}");
    seed.stop().await;
    seed2.stop().await;
}

/// What came over a network and wasn't yet charged to its cap counts against the room
/// the session is given: the room is worked out from a count taken a little earlier,
/// and blocks arriving in between would otherwise be in neither (once, 13.7 KB past a
/// cap). Here nothing is ever charged, so all of it counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bytes_not_yet_charged_count_against_a_caps_room() {
    let d = dir("t-uncharged");
    let (bytes, seed, seed_addr, _, _) = seeder(&d).await;
    let s = Session::new_with_opts(d.join("dl"), local_session_opts()).await.unwrap();
    const FIRST: u64 = 1024 * 1024;
    const ROOM: u64 = FIRST + 512 * 1024;
    s.dm_set_room(None, Some(FIRST));
    let h = s
        .add_torrent(
            AddTorrent::from_bytes(bytes),
            Some(AddTorrentOptions {
                output_folder: Some(d.join("dl").display().to_string()),
                initial_peers: Some(vec![seed_addr]),
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    let fetched = || h.live().map_or(0, |l| l.stats_snapshot().fetched_bytes);
    // Until it stops (no more room), and stays stopped.
    let settled = async |most: u64| {
        let (mut last, mut since) = (u64::MAX, Instant::now());
        let t = Instant::now();
        loop {
            let f = fetched();
            assert!(f <= most, "no more than the room: {f} > {most}");
            if f != last {
                (last, since) = (f, Instant::now());
            } else if f > 0 && since.elapsed() > Duration::from_millis(1500) {
                return f;
            }
            assert!(t.elapsed() < Duration::from_secs(20), "it settled");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let first = settled(FIRST).await;
    assert!(first > FIRST / 2, "it used the room: {first}");
    // A bigger room, worked out as if what came hadn't: what came still counts.
    s.dm_set_room(None, Some(ROOM));
    let second = settled(ROOM).await;
    assert!(second > first, "the room grew: {second}");
    // The session's count is what a cap is charged, once.
    let got = |v: Vec<(Option<String>, u64)>| v.into_iter().find(|(n, _)| n.is_none()).unwrap().1;
    assert_eq!(got(s.dm_take_received()), second);
    assert_eq!(got(s.dm_take_received()), 0);
    s.stop().await;
    seed.stop().await;
}

/// A network whose connections fail at once (here, from an address that isn't this
/// computer's) gets five tries, then rests, and the torrents' own network takes the
/// rest: otherwise, having the fewest connections open, it would be picked for nearly
/// every new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_network_whose_connections_fail_rests() {
    dm_core::install_tls();
    let d = dir("t-dead-net");
    let s = Session::new_with_opts(d.clone(), local_session_opts()).await.unwrap();
    s.dm_set_paths(vec![librqbit::DmPath {
        name: "dead".into(),
        bind_device_name: None,
        local_ip: Some("192.0.2.1".parse().unwrap()),
        upload: true,
        ipv6: false,
    }])
    .unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { while l.accept().await.is_ok() {} });
    let (mut dead, mut own, mut open) = (0, 0, Vec::new());
    for _ in 0..20 {
        let (net, ok, held) = s.dm_test_connect(addr).await;
        match net.as_deref() {
            Some("dead") => {
                assert!(!ok);
                dead += 1;
            }
            None => {
                assert!(ok);
                own += 1;
                open.push(held);
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!((dead, own), (5, 15));
    s.stop().await;
}
