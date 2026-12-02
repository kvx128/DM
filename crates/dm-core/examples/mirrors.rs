//! Look for mirrors and a checksum of a link, then test each server, over one network.
//!
//!     cargo run -p dm-core --example mirrors -- <url> [network name, default Wi-Fi]
//!
//! Fetches a few small files (metalink, checksums) plus 256 KiB per server tested.

use dm_core::mirrors;

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let url = args.next().expect("usage: mirrors <url> [network]");
    let net = args.next().unwrap_or_else(|| "Wi-Fi".into());
    let link = dm_core::discover()
        .into_iter()
        .find(|l| l.name == net && l.usable)
        .and_then(|l| l.link())
        .unwrap_or_else(|| panic!("network {net:?} isn't usable"));
    println!("over {} ({})", link.name, link.local_ip);

    let t = std::time::Instant::now();
    let found = mirrors::find(&url, &link, &mirrors::default_groups()).await;
    println!("lookup took {:.1} s", t.elapsed().as_secs_f64());
    for n in &found.notes {
        println!("  note: {n}");
    }
    println!("size: {:?}", found.size);
    println!("sha256: {:?} (from {:?})", found.sha256, found.sha256_from);
    let mut urls = vec![url.clone()];
    for m in &found.mirrors {
        println!("  {:?} pri={:?} loc={:?} {}", m.origin, m.priority, m.location, m.url);
        urls.push(m.url.clone());
    }
    let first = mirrors::test(&url, &link, None).await;
    let size = first.size.or(found.size);
    let tests = futures_util::future::join_all(urls[1..].iter().map(|u| mirrors::test(u, &link, size))).await;
    for r in std::iter::once(first).chain(tests) {
        println!(
            "{:<5} ttfb {:>5} ms  {:>7.1} Mbit/s  {}  {}",
            if r.ok { "ok" } else { "no" },
            r.ttfb_ms.map_or("-".into(), |v| v.to_string()),
            r.bps.unwrap_or(0.0) / 1e6,
            r.url,
            r.problem.unwrap_or_default()
        );
    }
}
