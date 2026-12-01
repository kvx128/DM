use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use dm_core::{Link, Options, Progress};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Parser)]
#[command(name = "dm", version, about = "Multi-network download manager")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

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
        /// Size of each range request, e.g. 512K, 4M
        #[arg(long, default_value = "4M", value_parser = parse_size)]
        chunk_size: u64,
        /// Verify the finished file against this SHA-256
        #[arg(long)]
        sha256: Option<String>,
        /// Replace the output file if it exists (default: save as "name (1).ext")
        #[arg(long)]
        overwrite: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Ifaces => ifaces(),
        Cmd::Get { url, output, ifaces, connections, chunk_size, sha256, overwrite } => {
            get(url, output, ifaces, connections, chunk_size, sha256, overwrite).await
        }
    }
}

fn ifaces() -> Result<()> {
    println!("{:<30} {:<16} {:<16} {:>13}  STATUS", "NAME", "IPv4", "GATEWAY", "SPEED");
    for l in dm_core::discover() {
        let ip = l.ipv4.map_or("-".into(), |a| a.to_string());
        let gw = l.gateway.map_or("-".into(), |a| a.to_string());
        let speed = l.speed_bps.map_or("-".into(), |s| fmt_bps(s as f64));
        let status = if l.usable { "usable".to_string() } else { l.reason.unwrap_or_default() };
        println!("{:<30} {:<16} {:<16} {:>13}  {status}", truncate(&l.name, 30), ip, gw, speed);
    }
    Ok(())
}

async fn get(
    url: String,
    output: Option<PathBuf>,
    wanted: Vec<String>,
    connections: usize,
    chunk_size: u64,
    sha256: Option<String>,
    overwrite: bool,
) -> Result<()> {
    let links = pick_links(&wanted)?;
    let wanted_out = match output {
        Some(p) => p,
        None => PathBuf::from(file_name_from_url(&url)?),
    };
    let out = if overwrite { wanted_out.clone() } else { free_path(&wanted_out) };
    if out != wanted_out {
        eprintln!("{} already exists; saving as {}", wanted_out.display(), out.display());
    }
    eprintln!(
        "Downloading to {} over: {}",
        out.display(),
        links.iter().map(|l| format!("{} ({})", l.name, l.local_ip)).collect::<Vec<_>>().join(", ")
    );

    let opts = Options {
        chunk_size,
        connections_per_link: connections,
        expected_sha256: sha256,
        overwrite,
        progress: Some(Arc::new(print_progress)),
        ..Options::default()
    };

    let dl = dm_core::download(&url, &out, &links, opts);
    let summary = tokio::select! {
        r = dl => r,
        _ = tokio::signal::ctrl_c() => {
            eprintln!("\nInterrupted. Run the same command again to resume.");
            std::process::exit(130);
        }
    };
    eprintln!();
    let s = summary?;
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
    if !s.ranged {
        println!("  Server does not support range requests: used one network, one connection.");
    }
    let received: u64 = s.links.iter().map(|l| l.bytes).sum::<u64>().max(1);
    for l in &s.links {
        println!(
            "  {:<24} {:>10}  {:>4.0}%  {:>12}  {} conn{}{}",
            l.name,
            fmt_bytes(l.bytes),
            l.bytes as f64 * 100.0 / received as f64,
            fmt_bps(l.bps),
            l.connections,
            if l.throttled { "  (server rate-limited this network)" } else { "" },
            l.disabled.as_ref().map_or(String::new(), |r| format!("  (dropped: {r})"))
        );
    }
    println!("Saved to {}", s.path.display());
    Ok(())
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
fn free_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (1..)
        .map(|n| path.with_file_name(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists())
        .expect("unbounded search")
}

fn file_name_from_url(url: &str) -> Result<String> {
    let u = reqwest_url(url)?;
    let name = u.rsplit('/').find(|s| !s.is_empty()).unwrap_or("download");
    let name: String = name.chars().map(|c| if r#"<>:"/\|?*"#.contains(c) { '_' } else { c }).collect();
    Ok(if name.is_empty() { "download".into() } else { name })
}

/// URL path without scheme, host, query or fragment.
fn reqwest_url(url: &str) -> Result<String> {
    let rest = url.split_once("://").map(|(_, r)| r).context("URL must start with http:// or https://")?;
    let path = rest.split_once('/').map_or("", |(_, p)| p);
    Ok(path.split(['?', '#']).next().unwrap_or("").to_string())
}

fn print_progress(p: &Progress) {
    let pct = p.total.filter(|t| *t > 0).map_or(String::new(), |t| format!("{:5.1}% ", p.done_bytes as f64 * 100.0 / t as f64));
    let total = p.total.map_or("?".into(), fmt_bytes);
    let speed: f64 = p.links.iter().map(|l| l.bps).sum();
    let per_link = p
        .links
        .iter()
        .map(|l| match &l.disabled {
            Some(_) => format!("{} off", l.name),
            None => format!("{} {} ×{}", l.name, fmt_bps(l.bps), l.connections),
        })
        .collect::<Vec<_>>()
        .join(" | ");
    let line = format!("{pct}{} / {total}  {}  [{per_link}]", fmt_bytes(p.done_bytes), fmt_bps(speed));
    let mut err = std::io::stderr().lock();
    let _ = write!(err, "\r{line:<110}");
    let _ = err.flush();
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
    fn free_path_numbers_existing_files() {
        let dir = std::env::temp_dir().join(format!("dm-cli-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("movie.mkv");
        assert_eq!(free_path(&p), p, "free name is kept");

        std::fs::write(&p, b"x").unwrap();
        assert_eq!(free_path(&p), dir.join("movie (1).mkv"));
        std::fs::write(dir.join("movie (1).mkv"), b"x").unwrap();
        assert_eq!(free_path(&p), dir.join("movie (2).mkv"));

        let noext = dir.join("README");
        std::fs::write(&noext, b"x").unwrap();
        assert_eq!(free_path(&noext), dir.join("README (1)"));

        // An interrupted download (only the .dmpart exists) keeps its name, so it resumes.
        let partial = dir.join("big.iso");
        std::fs::write(dir.join("big.iso.dmpart"), b"x").unwrap();
        assert_eq!(free_path(&partial), partial);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
