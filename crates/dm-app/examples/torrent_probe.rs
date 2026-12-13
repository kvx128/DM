//! Runs one torrent in the app's kind of session (bound to one interface; DHT, UPnP and
//! trackers on) and prints what it reaches every few seconds.
//!
//!     cargo run -p dm-app --example torrent_probe -- <ifIndex> <ipv4> <magnet or .torrent path> <seconds> <out folder> [file index,...]
//!
//! Bound to an interface with no way out (e.g. a host-only adapter), it must reach
//! nothing: no DHT nodes, no peers, no data. That shows nothing gets around the binding.
//!
//! With `DM_ALSO=<ifIndex>:<ipv4>[:up]`, peers are also reached over that interface (a
//! network that only downloads, unless `:up`), and each network's share is printed. One
//! with no way out must carry no peer and no data. `DM_ALSO_ROOM=<bytes>` is the most
//! that may be asked for over it (as a cap's room).

use dm_app_lib::torrents::{self, Net, TorrentOptions};
use librqbit::{AddTorrent, AddTorrentOptions};
use std::time::{Duration, Instant};

#[tokio::main]
async fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    assert!(a.len() >= 5, "usage: <ifIndex> <ipv4> <magnet|.torrent> <seconds> <out folder> [files]");
    let net = Net { name: format!("ifIndex {}", a[0]), index: a[0].parse().unwrap(), ip: a[1].parse().unwrap(), device: a[0].clone(), gateway: None };
    let secs: u64 = a[3].parse().unwrap();
    let out = std::path::PathBuf::from(&a[4]);
    let only: Option<Vec<usize>> = a.get(5).map(|s| s.split(',').map(|x| x.parse().unwrap()).collect());
    std::fs::create_dir_all(&out).unwrap();

    let session = match torrents::new_session(&net, &TorrentOptions::default(), Default::default(), Default::default(), None, out.clone(), None).await {
        Ok(s) => s,
        Err(e) => {
            println!("session didn't start: {e}");
            return;
        }
    };
    println!("session listening on {:?}", session.listen_addr());
    if let Ok(also) = std::env::var("DM_ALSO") {
        let p: Vec<&str> = also.split(':').collect();
        let path = librqbit::DmPath {
            name: format!("ifIndex {}", p[0]),
            bind_device_name: Some(p[0].to_string()),
            local_ip: Some(p[1].parse().unwrap()),
            upload: p.get(2) == Some(&"up"),
            ipv6: false,
        };
        println!("peers also over {path:?}");
        let name = path.name.clone();
        session.dm_set_paths(vec![path]).unwrap();
        if let Ok(room) = std::env::var("DM_ALSO_ROOM") {
            let room: u64 = room.parse().unwrap();
            println!("at most {room} bytes asked for over it");
            session.dm_set_room(Some(&name), Some(room));
        }
    }
    if !a[2].starts_with("magnet:") {
        let info = torrents::parse_meta(&std::fs::read(&a[2]).unwrap()).unwrap();
        println!("{:?}, {:?} bytes", info.name, info.total);
        for f in &info.files {
            println!("  file {:>2}: {:>11} {}", f.index, f.size, f.path);
        }
    }
    let add = if a[2].starts_with("magnet:") {
        AddTorrent::from_url(a[2].clone())
    } else {
        AddTorrent::from_bytes(std::fs::read(&a[2]).unwrap())
    };
    let opts = AddTorrentOptions {
        output_folder: Some(out.display().to_string()),
        only_files: only,
        overwrite: true,
        ..Default::default()
    };
    // Adding a magnet waits for its metadata, so it gets the whole time limit.
    let t0 = Instant::now();
    let added = tokio::time::timeout(Duration::from_secs(secs), session.add_torrent(add, Some(opts))).await;
    let handle = match added {
        Ok(Ok(r)) => r.into_handle().unwrap(),
        Ok(Err(e)) => {
            println!("add failed: {e:#}");
            dht_line(&session);
            return;
        }
        Err(_) => {
            println!("no metadata after {secs} s (magnet): reached nobody");
            dht_line(&session);
            return;
        }
    };
    let mut meter = torrents::Meter::default();
    loop {
        let s = torrents::snapshot(&handle, &mut meter, &net.name);
        println!(
            "{:>4.0} s  done {:>9} / {:>9}  fetched {:>9}  uploaded {:>7}  peers {} (known {})  {}",
            t0.elapsed().as_secs_f64(),
            s.done,
            s.total,
            s.fetched,
            s.uploaded,
            s.connected,
            s.seen,
            s.error.clone().unwrap_or_default()
        );
        for n in &s.nets {
            println!("      {}: {} peers, {} bytes in, {} out", n.name, n.connections, n.down, n.up);
        }
        dht_line(&session);
        if s.finished || t0.elapsed() > Duration::from_secs(secs) {
            break;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    session.stop().await;
}

fn dht_line(session: &librqbit::Session) {
    match session.get_dht() {
        Some(d) => println!("      DHT: {}", serde_json::to_string(&d.stats()).unwrap_or_default()),
        None => println!("      DHT: off"),
    }
}
