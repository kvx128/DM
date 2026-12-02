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
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

struct Srv {
    data: Bytes,
    /// Pause before each 16 KiB piece (a slow server), in milliseconds.
    delay_ms: AtomicU64,
}

async fn serve(AxState(s): AxState<Arc<Srv>>, headers: HeaderMap) -> Response {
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
    let srv = Arc::new(Srv { data, delay_ms: AtomicU64::new(delay_ms) });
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
                description: None,
                index: i as u32,
                kind: "Test".into(),
                ipv4: Some(Ipv4Addr::LOCALHOST),
                gateway: Some(Ipv4Addr::LOCALHOST),
                speed_bps: None,
                usable: true,
                reason: None,
            })
            .collect()
    })
}

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dm-app-test-{}-{name}", std::process::id()));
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
    assert!(job(&m, id).finished.unwrap().resumed >= 1 << 20, "resumed from the journal");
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

    m.set_network("net-b", false);
    assert!(!m.view().networks.iter().find(|n| n.name == "net-b").unwrap().on);
    wait_for("restarted on net-a alone", || {
        let j = job(&m, id);
        j.state == State::Running && j.nets.len() == 1 && j.nets[0].name == "net-a" && j.nets[0].bytes > 0
    })
    .await;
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
    assert!(bad(NewDownload { url: "ftp://x/y".into(), ..Default::default() }).contains("http"));
    assert!(
        bad(NewDownload { url: "https://x/y".into(), mirrors: vec!["nope".into()], ..Default::default() })
            .contains("Mirror")
    );
    assert!(bad(NewDownload { url: "https://x/y".into(), sha256: Some("abc".into()), ..Default::default() })
        .contains("SHA-256"));
    assert!(m.view().jobs.is_empty());
}
