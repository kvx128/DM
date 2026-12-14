use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use dm_core::naming::free_path;
use dm_core::{Event, Link, LinkHint, LinkProgress, Options, Progress, RampMode, Unpark};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Parser)]
#[command(name = "dm", version, about = "Multi-network download manager")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

// Parsed once per run: its size doesn't matter.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Cmd {
    /// List network interfaces and whether dm can download over them
    Ifaces,
    /// Download a URL over all usable networks at once
    Get {
        url: String,
        /// Output file (default: name from the URL)
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Only use these networks (repeatable), e.g. -i Wi-Fi -i Ethernet
        #[arg(short = 'i', long = "iface")]
        ifaces: Vec<String>,
        /// Parallel connections per network
        #[arg(short = 'c', long, default_value_t = 4)]
        connections: usize,
        /// Unit of work shared between networks, e.g. 512K, 4M (requests cover several)
        #[arg(long, default_value = "1M", value_parser = parse_size)]
        chunk_size: u64,
        /// Verify the finished file against this SHA-256
        #[arg(long, value_parser = parse_sha256)]
        sha256: Option<String>,
        /// Replace the output file if it exists (default: save as "name (1).ext")
        #[arg(long)]
        overwrite: bool,
        /// Start each network at the speed and connection count it had last time
        /// (remembered after every download made with this flag)
        #[arg(long)]
        remember_speeds: bool,
        /// Add connections more cautiously: judge each over 2 s and stop only after two
        /// tries without a gain (steadier on mobile data, slower to ramp up)
        #[arg(long)]
        steady_ramp: bool,
        /// Another URL serving the same file (repeatable). Every network downloads from
        /// every server at once. Only the size is compared between servers: add
        /// --sha256 to be sure the bytes match.
        #[arg(short = 'm', long = "mirror", value_name = "URL")]
        mirrors: Vec<String>,
        /// Also print the engine's decisions as they happen (with mirrors: each server's
        /// speed per connection every ~2 s, and connections moved between servers)
        #[arg(short, long)]
        verbose: bool,
        /// Write every chunk's story to this file (CSV: who asked for it, when its bytes
        /// began and when it was done, steps aside and endgame copies), and say at the
        /// end who brought the last chunk and how long each network had nothing to do
        #[arg(long, value_name = "FILE")]
        timeline: Option<PathBuf>,
        /// At most this speed, over all networks together, in bytes per second: 500K, 2M
        #[arg(long, value_name = "SPEED", value_parser = parse_size)]
        limit: Option<u64>,
        /// Go through a proxy on every network: http://, https://, socks5:// or socks5h://
        /// (the proxy looks names up), with user:password@ if it needs a login. Each
        /// network still reaches the proxy over itself.
        #[arg(long, value_name = "URL")]
        proxy: Option<String>,
        /// For a video stream (an HLS .m3u8 playlist or a DASH .mpd manifest): which of its
        /// video qualities, by place in the playlist or manifest from 0 (default: the
        /// highest bandwidth)
        #[arg(long, value_name = "N")]
        quality: Option<usize>,
        /// For a video stream whose sound is kept apart in several languages: the
        /// language of the sound track to take, as a tag such as en or pt-BR (default:
        /// the stream's own default track)
        #[arg(long, value_name = "LANG")]
        audio: Option<String>,
    },
    /// List the files a web page links to (links, images, video and audio), one
    /// address per line, to download with `dm get` or paste into dm's "Add many links"
    Grab {
        /// The web page (http:// or https://)
        page: String,
        /// Read the page over this network (default: the first usable one)
        #[arg(short = 'i', long = "iface")]
        iface: Option<String>,
        /// Also read the pages it links to on the same site (at most 30), for their files
        #[arg(long)]
        deeper: bool,
        /// Only files of these kinds (repeatable): video, music, documents, compressed,
        /// programs, "disk images", pictures, other
        #[arg(short = 't', long = "type", value_name = "KIND")]
        kinds: Vec<String>,
        /// Also list links to web pages (and links with no file type)
        #[arg(long)]
        pages: bool,
        /// Go through a proxy: http://, https://, socks5:// or socks5h://
        #[arg(long, value_name = "URL")]
        proxy: Option<String>,
    },
}

struct GetArgs {
    url: String,
    output: Option<PathBuf>,
    ifaces: Vec<String>,
    connections: usize,
    chunk_size: u64,
    sha256: Option<String>,
    overwrite: bool,
    remember_speeds: bool,
    steady_ramp: bool,
    mirrors: Vec<String>,
    verbose: bool,
    timeline: Option<PathBuf>,
    limit: Option<u64>,
    proxy: Option<String>,
    quality: Option<usize>,
    audio: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Ifaces => ifaces(),
        Cmd::Get {
            url,
            output,
            ifaces,
            connections,
            chunk_size,
            sha256,
            overwrite,
            remember_speeds,
            steady_ramp,
            mirrors,
            verbose,
            timeline,
            limit,
            proxy,
            quality,
            audio,
        } => {
            get(GetArgs {
                url,
                output,
                ifaces,
                connections,
                chunk_size,
                sha256,
                overwrite,
                remember_speeds,
                steady_ramp,
                mirrors,
                verbose,
                timeline,
                limit,
                proxy,
                quality,
                audio,
            })
            .await
        }
        Cmd::Grab { page, iface, deeper, kinds, pages, proxy } => grab(&page, iface, deeper, &kinds, pages, proxy).await,
    }
}

/// `dm grab`: the page's links on stdout, what was read on stderr.
async fn grab(page: &str, iface: Option<String>, deeper: bool, kinds: &[String], pages: bool, proxy: Option<String>) -> Result<()> {
    const KINDS: &[&str] = &["video", "music", "documents", "compressed", "programs", "disk images", "pictures", "other"];
    if let Some(k) = kinds.iter().find(|k| !KINDS.contains(&k.to_ascii_lowercase().as_str())) {
        bail!("no kind of file called {k:?}: {}", KINDS.join(", "));
    }
    let mut link = pick_links(&iface.into_iter().collect::<Vec<_>>())?.remove(0);
    if let Some(p) = proxy {
        if !["http://", "https://", "socks5://", "socks5h://"].iter().any(|s| p.starts_with(s)) {
            bail!("--proxy must start with http://, https://, socks5:// or socks5h://");
        }
        link = link.via_proxy(p);
    }
    let g = dm_core::grab::grab(page, &link, &[], deeper).await?;
    let wanted = |f: &dm_core::grab::Found| {
        if f.page {
            return pages;
        }
        kinds.is_empty() || kinds.iter().any(|k| k.eq_ignore_ascii_case(&f.category))
    };
    let mut out = std::io::stdout().lock();
    let mut listed = 0;
    for f in g.found.iter().filter(|f| wanted(f)) {
        writeln!(out, "{}", f.url)?;
        listed += 1;
    }
    let files = g.found.iter().filter(|f| !f.page).count();
    eprintln!("{}: {files} file{} found over {}, {listed} listed", g.page, if files == 1 { "" } else { "s" }, link.name);
    if deeper {
        eprintln!("{} more page{} read", g.deeper, if g.deeper == 1 { "" } else { "s" });
    }
    for (u, e) in &g.failed {
        eprintln!("couldn't read {u}: {e}");
    }
    if g.cut {
        eprintln!("more than {} links: the rest were left out", dm_core::grab::MAX_LINKS);
    }
    Ok(())
}

fn ifaces() -> Result<()> {
    println!("{:<30} {:<16} {:<16} {:>13}  STATUS", "NAME", "IPv4", "GATEWAY", "SPEED");
    for l in dm_core::discover() {
        let ip = l.ipv4.map_or("-".into(), |a| a.to_string());
        let gw = l.gateway.map_or("-".into(), |a| a.to_string());
        let speed = l.speed_bps.map_or("-".into(), |s| fmt_bps(s as f64));
        let mut status = if l.usable { "usable".to_string() } else { l.reason.unwrap_or_default() };
        match l.metered {
            Some(true) => status.push_str(", metered"),
            Some(false) => status.push_str(", not metered"),
            None => {}
        }
        if let Some(v6) = l.ipv6 {
            status.push_str(&format!(", IPv6 {v6}"));
        }
        println!("{:<30} {:<16} {:<16} {:>13}  {status}", truncate(&l.name, 30), ip, gw, speed);
    }
    Ok(())
}

async fn get(a: GetArgs) -> Result<()> {
    let GetArgs {
        url,
        output,
        ifaces: wanted,
        connections,
        chunk_size,
        sha256,
        overwrite,
        remember_speeds,
        steady_ramp,
        mirrors,
        verbose,
        timeline,
        limit,
        proxy,
        quality,
        audio,
    } = a;
    let stream = dm_core::stream::is_stream_url(&url) || quality.is_some() || audio.is_some();
    if stream && (!mirrors.is_empty() || sha256.is_some() || timeline.is_some()) {
        bail!("--mirror, --sha256 and --timeline don't apply to video streams (.m3u8, .mpd)");
    }
    // The timeline file, and its events kept to say how the download ended.
    let timeline = match timeline {
        Some(p) => {
            let mut f = std::io::BufWriter::new(
                std::fs::File::create(&p).with_context(|| format!("can't write the timeline to {}", p.display()))?,
            );
            writeln!(f, "{}", dm_core::timeline::CSV_HEADER)?;
            Some((p, Arc::new(std::sync::Mutex::new((f, Vec::<Event>::new())))))
        }
        None => None,
    };
    for m in &mirrors {
        file_name_from_url(m).with_context(|| format!("bad mirror {m:?}"))?;
    }
    let mut links = pick_links(&wanted)?;
    if let Some(p) = &proxy {
        let scheme = p.split_once("://").map(|(s, _)| s.to_ascii_lowercase()).unwrap_or_default();
        if !["http", "https", "socks5", "socks5h"].contains(&scheme.as_str()) {
            bail!("--proxy must start with http://, https://, socks5:// or socks5h://");
        }
        links = links.into_iter().map(|l| l.via_proxy(p.clone())).collect();
    }
    let wanted_out = match output {
        Some(p) => p,
        None => PathBuf::from(file_name_from_url(&url)?),
    };
    let out = if overwrite { wanted_out.clone() } else { free_path(&wanted_out) };
    let speeds_file = remember_speeds.then(speeds_path).flatten();
    let hints = speeds_file.as_deref().map(load_speeds).unwrap_or_default();
    if out != wanted_out {
        eprintln!("{} already exists; saving as {}", wanted_out.display(), out.display());
    }
    eprintln!(
        "Downloading to {} over: {}",
        out.display(),
        links.iter().map(|l| format!("{} ({})", l.name, l.local_ip)).collect::<Vec<_>>().join(", ")
    );
    if !mirrors.is_empty() {
        let all: Vec<&str> = std::iter::once(&url).chain(&mirrors).map(String::as_str).collect();
        eprintln!("From {} servers: {}", all.len(), all.join(", "));
    }

    let opts = Options {
        chunk_size,
        connections_per_link: connections,
        expected_sha256: sha256,
        overwrite,
        progress: Some(Arc::new(print_progress)),
        ramp_mode: if steady_ramp { RampMode::Steady } else { RampMode::Quick },
        link_hints: hints.clone(),
        mirrors,
        // SFTP: a server's host key is learned the first time, checked after.
        known_hosts: dm_dir().map(|d| d.join("known_hosts")),
        limits: limit.map(|l| Arc::new(dm_core::RateLimit::new(l))).into_iter().collect(),
        events: (verbose || timeline.is_some()).then(|| {
            let t0 = std::time::Instant::now();
            let tl = timeline.as_ref().map(|(_, t)| t.clone());
            Arc::new(move |e: &Event| {
                if verbose {
                    print_event(t0.elapsed(), e);
                }
                if let (Some(tl), Some(line)) = (&tl, dm_core::timeline::csv_line(e)) {
                    let mut tl = tl.lock().unwrap();
                    let _ = writeln!(tl.0, "{line}");
                    tl.1.push(e.clone());
                }
            }) as dm_core::EventFn
        }),
        ..Options::default()
    };

    let summary = tokio::select! {
        r = async {
            if stream {
                dm_core::stream::download(&url, &out, &links, opts, quality, audio.as_deref()).await
            } else {
                dm_core::download(&url, &out, &links, opts).await
            }
        } => r,
        _ = tokio::signal::ctrl_c() => {
            eprintln!("\nInterrupted. Run the same command again to resume.");
            std::process::exit(130);
        }
    };
    eprintln!();
    let s = summary?;
    let ending = match &timeline {
        Some((p, tl)) => {
            let mut tl = tl.lock().unwrap();
            tl.0.flush().with_context(|| format!("can't write the timeline to {}", p.display()))?;
            Some((p.clone(), dm_core::timeline::ending(&tl.1)))
        }
        None => None,
    };
    let secs = s.elapsed.as_secs_f64().max(1e-3);
    let fresh = s.bytes - s.resumed_bytes;
    println!(
        "Done: {} in {:.1} s, {} average, first byte after {} ms{}",
        fmt_bytes(s.bytes),
        secs,
        fmt_bps(fresh as f64 * 8.0 / secs),
        s.ttfb.as_millis(),
        if s.resumed_bytes > 0 { format!(" ({} resumed)", fmt_bytes(s.resumed_bytes)) } else { String::new() }
    );
    if !s.ranged && !stream {
        println!("  Server does not support range requests: used one network, one connection.");
    }
    let received: u64 = s.links.iter().map(|l| l.bytes).sum::<u64>().max(1);
    if received > fresh {
        let extra = received - fresh;
        println!(
            "  Received {} more than needed ({:.1}%): duplicate pieces near the end, or requests cut short",
            fmt_bytes(extra),
            extra as f64 * 100.0 / fresh.max(1) as f64
        );
    }
    let width = s.links.iter().map(|l| label(l).chars().count()).max().unwrap_or(0).max(24);
    for l in &s.links {
        println!(
            "  {:<width$} {:>10}  {:>4.0}%  {:>12}  {} conn{}{}{}",
            label(l),
            fmt_bytes(l.bytes),
            l.bytes as f64 * 100.0 / received as f64,
            fmt_bps(l.bps),
            l.connections,
            if l.throttled { "  (server rate-limited this network)" } else { "" },
            if l.parked { "  (parked: far slower than another server on this network)" } else { "" },
            l.disabled.as_ref().map_or(String::new(), |r| format!("  (dropped: {r})"))
        );
    }
    println!("Saved to {}", s.path.display());
    for p in &s.also {
        println!("Also saved {}", p.display());
    }
    if let Some(n) = &s.note {
        println!("{n}");
    }
    if let Some((p, ending)) = ending {
        if let Some(e) = ending {
            print!("{e}");
        }
        println!("Timeline written to {}", p.display());
    }
    if let Some(p) = &speeds_file {
        let mut speeds = hints;
        for h in network_speeds(&s.links) {
            speeds.retain(|old| old.name != h.name);
            speeds.push(h);
        }
        if let Err(e) = save_speeds(p, &speeds) {
            eprintln!("Could not remember network speeds in {}: {e}", p.display());
        }
    }
    Ok(())
}

/// A network's name, and with mirrors the server it downloads from.
fn label(l: &LinkProgress) -> String {
    match &l.server {
        Some(s) => format!("{} via {s}", l.name),
        None => l.name.clone(),
    }
}

/// Each network's speed and connections over all its servers (with mirrors a network
/// has one entry per server), for networks that moved at least 1 MiB.
fn network_speeds(links: &[LinkProgress]) -> Vec<LinkHint> {
    let mut out: Vec<(LinkHint, u64)> = Vec::new();
    for l in links.iter().filter(|l| l.disabled.is_none()) {
        match out.iter_mut().find(|(h, _)| h.name == l.name) {
            Some((h, bytes)) => {
                h.bps += l.bps;
                h.connections += l.connections;
                *bytes += l.bytes;
            }
            None => out.push((LinkHint { name: l.name.clone(), bps: l.bps, connections: l.connections }, l.bytes)),
        }
    }
    out.into_iter().filter(|(_, bytes)| *bytes >= 1 << 20).map(|(h, _)| h).collect()
}

/// dm's own folder (for the speeds it remembers and SFTP servers' host keys).
fn dm_dir() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("XDG_CACHE_HOME"))
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("dm"))
}

/// Where `--remember-speeds` keeps each network's last speed.
fn speeds_path() -> Option<PathBuf> {
    Some(dm_dir()?.join("link-speeds.tsv"))
}

/// One network per line: name, bits per second, connections (tab-separated).
fn load_speeds(path: &Path) -> Vec<LinkHint> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let mut f = line.split('\t');
            let name = f.next()?.to_string();
            let bps = f.next()?.parse::<f64>().ok().filter(|b| b.is_finite() && *b > 0.0)?;
            let connections = f.next()?.parse::<usize>().ok().filter(|c| *c > 0)?;
            Some(LinkHint { name, bps, connections })
        })
        .collect()
}

fn save_speeds(path: &Path, speeds: &[LinkHint]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let body: String = speeds.iter().map(|h| format!("{}\t{:.0}\t{}\n", h.name, h.bps, h.connections)).collect();
    std::fs::write(path, body)
}

fn pick_links(wanted: &[String]) -> Result<Vec<Link>> {
    let all = dm_core::discover();
    if wanted.is_empty() {
        let links: Vec<Link> = all.iter().filter(|l| l.usable).filter_map(|l| l.link()).collect();
        if links.is_empty() {
            bail!("no usable network found (run `dm ifaces` to see why)");
        }
        return Ok(links);
    }
    wanted
        .iter()
        .map(|w| {
            let info = all
                .iter()
                .find(|l| l.name.eq_ignore_ascii_case(w))
                .with_context(|| format!("no network named {w:?} (run `dm ifaces`)"))?;
            info.link().with_context(|| format!("{w:?} has no IPv4 address"))
        })
        .collect()
}

/// `path` if nothing is there, else the first free "stem (n).ext", the way browsers do.
/// A path whose download was interrupted doesn't exist yet (only its .dmpart does), so
/// re-running the same command still picks it and resumes.
fn file_name_from_url(url: &str) -> Result<String> {
    dm_core::naming::download_file_name(url).context("URL must start with http://, https://, ftp:// or sftp://")
}

fn print_progress(p: &Progress) {
    let pct = match (p.total.filter(|t| *t > 0), p.parts) {
        (Some(t), _) => format!("{:5.1}% ", p.done_bytes as f64 * 100.0 / t as f64),
        // A stream: its size is known only at the end; count its segments.
        (None, Some((done, of))) if of > 0 => format!("{:5.1}% ({done}/{of} segments) ", done as f64 * 100.0 / of as f64),
        _ => String::new(),
    };
    let total = p.total.map_or("?".into(), fmt_bytes);
    let speed: f64 = p.links.iter().map(|l| l.bps).sum();
    // One entry per network: with mirrors, its servers added up (the final summary
    // lists each server).
    let mut nets: Vec<(&str, f64, usize, bool)> = Vec::new(); // name, speed, conns, any on
    for l in &p.links {
        let on = l.disabled.is_none();
        let (bps, conns) = if on { (l.bps, l.connections) } else { (0.0, 0) };
        match nets.iter_mut().find(|n| n.0 == l.name) {
            Some(n) => {
                n.1 += bps;
                n.2 += conns;
                n.3 |= on;
            }
            None => nets.push((&l.name, bps, conns, on)),
        }
    }
    let per_link = nets
        .iter()
        .map(|&(name, bps, conns, on)| if on { format!("{name} {} ×{conns}", fmt_bps(bps)) } else { format!("{name} off") })
        .collect::<Vec<_>>()
        .join(" | ");
    let line = format!("{pct}{} / {total}  {}  [{per_link}]", fmt_bytes(p.done_bytes), fmt_bps(speed));
    let mut err = std::io::stderr().lock();
    let _ = write!(err, "\r{line:<110}");
    let _ = err.flush();
}

/// One line per engine decision, above the progress line.
fn print_event(at: std::time::Duration, e: &Event) {
    let what = match e {
        Event::Speeds { network, servers } => {
            let each: Vec<String> = servers
                .iter()
                .map(|s| format!("{} {} per conn ×{}", s.server, fmt_bps(s.conn_bps), s.connections))
                .collect();
            format!("{network}: {}", each.join(", "))
        }
        Event::ConnectionMoved { network, from, to } => format!("{network}: moved a connection {from} → {to}"),
        Event::Parked { network, server, to } => {
            format!("{network}: parked {server} (far slower), its connection goes to {to}")
        }
        Event::Unparked { network, server, why: Unpark::Alone } => {
            format!("{network}: {server} back in use (no other server left)")
        }
        Event::Unparked { network, server, why: Unpark::Slowed { parked_at, fastest } } => format!(
            "{network}: {server} back in use, to be measured again: the fastest here moves {} per conn, it moved {} when parked",
            fmt_bps(*fastest),
            fmt_bps(*parked_at)
        ),
        // The chunk timeline goes to --timeline's file, not here.
        _ => return,
    };
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "\r{:<110}", format!("[{:6.1}s] {what}", at.as_secs_f64()));
    let _ = err.flush();
}

/// A SHA-256 as 64 hexadecimal characters (case ignored), checked before anything is
/// downloaded rather than found wrong at the end.
fn parse_sha256(s: &str) -> Result<String, String> {
    let s = s.trim();
    if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(s.to_ascii_lowercase())
    } else {
        Err("a SHA-256 is 64 hexadecimal characters".into())
    }
}

fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim().to_ascii_uppercase();
    let (num, mult) = match s.chars().last() {
        Some('K') => (&s[..s.len() - 1], 1024),
        Some('M') => (&s[..s.len() - 1], 1024 * 1024),
        Some('G') => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        _ => (s.as_str(), 1),
    };
    let n: u64 = num.parse().map_err(|_| format!("invalid size {s:?}"))?;
    if n == 0 {
        return Err("size must be greater than 0".into());
    }
    Ok(n * mult)
}

fn fmt_bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{b} B") } else { format!("{v:.1} {}", U[i]) }
}

fn fmt_bps<T: Into<f64>>(bps: T) -> String {
    let v: f64 = bps.into();
    if v >= 1e9 {
        format!("{:.2} Gbit/s", v / 1e9)
    } else if v >= 1e6 {
        format!("{:.1} Mbit/s", v / 1e6)
    } else {
        format!("{:.0} kbit/s", v / 1e3)
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n { s.to_string() } else { s.chars().take(n - 1).collect::<String>() + "…" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sha256_is_checked_before_downloading() {
        let h = "AB".repeat(32);
        assert_eq!(parse_sha256(&format!(" {h} ")).unwrap(), "ab".repeat(32));
        for bad in ["xyz", "", &"a".repeat(63), &"a".repeat(65), &"g".repeat(64)] {
            assert!(parse_sha256(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn remembered_speeds_round_trip() {
        let dir = std::env::temp_dir().join(format!("dm-cli-speeds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("sub").join("link-speeds.tsv");
        assert!(load_speeds(&p).is_empty(), "missing file = nothing remembered");

        let speeds = vec![
            LinkHint { name: "Wi-Fi".into(), bps: 23_800_000.0, connections: 4 },
            LinkHint { name: "Ethernet 2".into(), bps: 119_600_000.0, connections: 2 },
        ];
        save_speeds(&p, &speeds).unwrap();
        assert_eq!(load_speeds(&p), speeds);

        // Damaged lines are skipped, not fatal.
        std::fs::write(&p, "Wi-Fi\tfast\t4\nEthernet 2\t1000\t2\nbroken\n").unwrap();
        assert_eq!(load_speeds(&p), vec![LinkHint { name: "Ethernet 2".into(), bps: 1000.0, connections: 2 }]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mirrors_remember_each_network_as_a_whole() {
        let entry = |name: &str, server: &str, bps: f64, conns: usize, mib: u64, dropped: bool| LinkProgress {
            name: name.into(),
            server: Some(server.into()),
            bytes: mib << 20,
            bps,
            connections: conns,
            throttled: false,
            disabled: dropped.then(|| "gone".to_string()),
            parked: false,
            source: 0,
            started: true,
        };
        let links = vec![
            entry("Wi-Fi", "a.example", 10e6, 2, 5, false),
            entry("Phone", "a.example", 50e6, 3, 30, false),
            entry("Wi-Fi", "b.example", 12e6, 2, 6, false),
            entry("Phone", "b.example", 1e6, 1, 0, true),
        ];
        assert_eq!(
            network_speeds(&links),
            vec![
                LinkHint { name: "Wi-Fi".into(), bps: 22e6, connections: 4 },
                LinkHint { name: "Phone".into(), bps: 50e6, connections: 3 },
            ],
            "a network's servers add up; a dropped server doesn't count"
        );
        assert_eq!(label(&links[0]), "Wi-Fi via a.example");
    }
}
