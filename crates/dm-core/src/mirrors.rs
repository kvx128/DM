//! Finding other servers for the same file, and testing them.
//!
//! Sources, all asked at once over one chosen network (never the default route):
//! - **Metalink** (RFC 5854): `<url>.meta4`, which MirrorBrain-style download sites
//!   publish, listing mirrors, the size and hashes;
//! - **`Link: <...>; rel=duplicate`** headers (RFC 6249) and a `Digest` header, from a
//!   HEAD request to the URL;
//! - a published checksum: `<url>.sha256`, or a `SHA256SUMS` file next to it;
//! - **mirror groups**: base URLs known to serve the same tree (editable by the user),
//!   so a link under one base suggests the same path under the others.
//!
//! A suggestion isn't trusted: [`test`] checks each one has the file at the same size
//! and measures how quickly it answers and how fast it sends; the engine also drops a
//! server whose file differs. A SHA-256, when found, makes the result certain.

use crate::engine::build_client_with;
use crate::links::Link;
use reqwest::{Client, StatusCode, header};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// Base URLs that serve the same tree of files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorGroup {
    pub name: String,
    /// Each ends with `/`.
    pub bases: Vec<String>,
}

/// Where a suggested mirror came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    Metalink,
    Header,
    Group,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Suggestion {
    pub url: String,
    pub origin: Origin,
    /// Metalink/Link priority: lower is preferred.
    pub priority: Option<u32>,
    /// Country code, when the source says.
    pub location: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Found {
    /// Other servers for the file (never the URL asked for), best first.
    pub mirrors: Vec<Suggestion>,
    /// SHA-256 of the file (hex), when published.
    pub sha256: Option<String>,
    /// Where the SHA-256 came from.
    pub sha256_from: Option<String>,
    pub size: Option<u64>,
    /// What was looked at and what came of it, for the user.
    pub notes: Vec<String>,
}

/// Mirror groups dm starts with. Users can edit them; a base that doesn't have a file
/// is found out by [`test`] (and the engine drops it).
pub fn default_groups() -> Vec<MirrorGroup> {
    let g = |name: &str, bases: &[&str]| MirrorGroup { name: name.into(), bases: bases.iter().map(|b| b.to_string()).collect() };
    vec![
        g(
            "Alpine Linux",
            &[
                "https://dl-cdn.alpinelinux.org/alpine/",
                "https://mirrors.edge.kernel.org/alpine/",
                "https://mirrors.tuna.tsinghua.edu.cn/alpine/",
                "https://ftp.halifax.rwth-aachen.de/alpine/",
                "https://mirror.leaseweb.com/alpine/",
            ],
        ),
        g(
            "Debian",
            &[
                "https://deb.debian.org/debian/",
                "https://mirrors.edge.kernel.org/debian/",
                "https://mirrors.tuna.tsinghua.edu.cn/debian/",
                "https://ftp.halifax.rwth-aachen.de/debian/",
            ],
        ),
        g(
            "Ubuntu releases",
            &[
                "https://releases.ubuntu.com/",
                "https://mirrors.edge.kernel.org/ubuntu-releases/",
                "https://mirrors.tuna.tsinghua.edu.cn/ubuntu-releases/",
            ],
        ),
        g("Arch Linux", &["https://geo.mirror.pkgbuild.com/", "https://mirrors.edge.kernel.org/archlinux/", "https://mirrors.tuna.tsinghua.edu.cn/archlinux/"]),
        g("kernel.org", &["https://cdn.kernel.org/pub/", "https://mirrors.edge.kernel.org/pub/"]),
    ]
}

/// The same path under the other bases of every group whose base `url` starts with.
pub fn from_groups(url: &str, groups: &[MirrorGroup]) -> Vec<String> {
    let mut out = Vec::new();
    for g in groups {
        let Some(base) = g.bases.iter().filter(|b| url.starts_with(b.as_str())).max_by_key(|b| b.len()) else { continue };
        let rest = &url[base.len()..];
        for b in &g.bases {
            let candidate = format!("{b}{rest}");
            if b != base && candidate != url && !out.contains(&candidate) {
                out.push(candidate);
            }
        }
    }
    out
}

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(6);
/// Larger answers aren't a metalink or checksum file.
const MAX_SMALL_BODY: usize = 1 << 20;

/// Look for mirrors and a checksum of `url`, over `link` only.
pub async fn find(url: &str, link: &Link, groups: &[MirrorGroup]) -> Found {
    find_with(url, link, groups, &[]).await
}

/// [`find`], sending `headers` (a browser's cookies, say) with every request. They
/// only go to `url`'s own server: the lookups are files next to it.
pub async fn find_with(url: &str, link: &Link, groups: &[MirrorGroup], headers: &[(String, String)]) -> Found {
    crate::engine::install_crypto();
    let mut found = Found::default();
    let client = match build_client_with(link, 4, headers) {
        Ok(c) => c,
        Err(e) => {
            found.notes.push(format!("couldn't set up {}: {e}", link.name));
            return found;
        }
    };
    let (meta_url, sha_url, sums) = (format!("{url}.meta4"), format!("{url}.sha256"), sums_url(url));
    let (head, meta, sha_file, sums) =
        tokio::join!(head_info(&client, url), small_get(&client, &meta_url), small_get(&client, &sha_url), small_get(&client, &sums));

    let add = |found: &mut Found, s: Suggestion| {
        if s.url != url && s.url.starts_with("http") && !found.mirrors.iter().any(|m| m.url == s.url) {
            found.mirrors.push(s);
        }
    };

    match meta {
        Some(body) if body.contains("<metalink") => {
            let m = parse_metalink(&body);
            found.notes.push(format!("Metalink: {} mirror(s)", m.urls.len()));
            for (u, priority, location) in m.urls {
                add(&mut found, Suggestion { url: u, origin: Origin::Metalink, priority, location });
            }
            if found.sha256.is_none()
                && let Some(h) = m.sha256
            {
                found.sha256 = Some(h);
                found.sha256_from = Some("Metalink".into());
            }
            found.size = found.size.or(m.size);
        }
        _ => found.notes.push("no Metalink file".into()),
    }
    match head {
        Ok(h) => {
            if !h.links.is_empty() {
                found.notes.push(format!("Link headers: {} mirror(s)", h.links.len()));
            }
            for (u, priority, location) in h.links {
                add(&mut found, Suggestion { url: u, origin: Origin::Header, priority, location });
            }
            if found.sha256.is_none()
                && let Some(d) = h.sha256
            {
                found.sha256 = Some(d);
                found.sha256_from = Some("the server's Digest header".into());
            }
            found.size = found.size.or(h.size);
        }
        Err(e) => found.notes.push(format!("the link itself: {e}")),
    }
    if found.sha256.is_none()
        && let Some(h) = sha_file.as_deref().and_then(first_sha256)
    {
        found.sha256 = Some(h);
        found.sha256_from = Some(format!("{}.sha256", file_name(url)));
    }
    if found.sha256.is_none()
        && let Some(h) = sums.as_deref().and_then(|s| sha256_for(s, &file_name(url)))
    {
        found.sha256 = Some(h);
        found.sha256_from = Some("SHA256SUMS".into());
    }
    let grouped = from_groups(url, groups);
    if !grouped.is_empty() {
        found.notes.push(format!("mirror list: {} suggestion(s)", grouped.len()));
    }
    for u in grouped {
        add(&mut found, Suggestion { url: u, origin: Origin::Group, priority: None, location: None });
    }
    // Metalink and header suggestions first (by priority), then the mirror list.
    found.mirrors.sort_by_key(|m| (m.origin == Origin::Group, m.priority.unwrap_or(u32::MAX)));
    found
}

struct HeadInfo {
    links: Vec<(String, Option<u32>, Option<String>)>,
    sha256: Option<String>,
    size: Option<u64>,
}

async fn head_info(client: &Client, url: &str) -> Result<HeadInfo, String> {
    let resp = client
        .head(url)
        .header("Want-Digest", "sha-256")
        .header("Want-Repr-Digest", "sha-256")
        .timeout(LOOKUP_TIMEOUT)
        .send()
        .await
        .map_err(|e| crate::engine::err_chain(&e))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    let mut links = Vec::new();
    for v in resp.headers().get_all(header::LINK) {
        if let Ok(v) = v.to_str() {
            links.extend(parse_link_header(v));
        }
    }
    let digest = ["digest", "repr-digest"].iter().find_map(|h| resp.headers().get(*h)?.to_str().ok().and_then(parse_digest));
    let size = resp.headers().get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.parse().ok());
    Ok(HeadInfo { links, sha256: digest, size })
}

/// A small text file (metalink, checksum), or None if it isn't there or is too big.
async fn small_get(client: &Client, url: &str) -> Option<String> {
    let mut resp = client.get(url).timeout(LOOKUP_TIMEOUT).send().await.ok()?;
    if resp.status() != StatusCode::OK || resp.content_length().is_some_and(|n| n as usize > MAX_SMALL_BODY) {
        return None;
    }
    let mut body = Vec::new();
    while let Some(c) = resp.chunk().await.ok()? {
        body.extend_from_slice(&c);
        if body.len() > MAX_SMALL_BODY {
            return None;
        }
    }
    String::from_utf8(body).ok()
}

fn file_name(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    path.rsplit('/').next().unwrap_or("").to_string()
}

fn sums_url(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    match path.rfind('/') {
        Some(i) => format!("{}SHA256SUMS", &path[..=i]),
        None => format!("{path}/SHA256SUMS"),
    }
}

fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn first_sha256(text: &str) -> Option<String> {
    text.split_whitespace().find(|w| is_sha256(w)).map(|w| w.to_ascii_lowercase())
}

/// The hash for `name` in a `sha256sum`-style listing ("<hash>  name" or "<hash> *name").
fn sha256_for(text: &str, name: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let mut parts = l.split_whitespace();
        let h = parts.next()?;
        let n = parts.next()?.trim_start_matches('*');
        (is_sha256(h) && (n == name || n.ends_with(&format!("/{name}")))).then(|| h.to_ascii_lowercase())
    })
}

/// `Digest: SHA-256=<base64>` (RFC 3230) or `Repr-Digest: sha-256=:<base64>:` (RFC 9530).
fn parse_digest(v: &str) -> Option<String> {
    v.split(',').find_map(|part| {
        let (alg, val) = part.trim().split_once('=')?;
        if !alg.trim().eq_ignore_ascii_case("sha-256") {
            return None;
        }
        let bytes = base64_decode(val.trim().trim_matches(':'))?;
        (bytes.len() == 32).then(|| hex::encode(bytes))
    })
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        } as u32)
    };
    let s = s.trim_end_matches('=');
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        acc = (acc << 6) | val(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// `Link` header entries with `rel=duplicate`: (url, pri, geo).
pub fn parse_link_header(v: &str) -> Vec<(String, Option<u32>, Option<String>)> {
    let mut out = Vec::new();
    // Entries are separated by commas outside <...>.
    let mut rest = v;
    while let Some(start) = rest.find('<') {
        let Some(end) = rest[start..].find('>') else { break };
        let url = rest[start + 1..start + end].trim().to_string();
        let after = &rest[start + end + 1..];
        let params_end = after.find('<').unwrap_or(after.len());
        let params = &after[..params_end];
        let mut rel_dup = false;
        let (mut pri, mut geo) = (None, None);
        for p in params.split(';') {
            let Some((k, val)) = p.trim().trim_end_matches(',').split_once('=') else { continue };
            let val = val.trim().trim_end_matches(',').trim().trim_matches('"');
            match k.trim().to_ascii_lowercase().as_str() {
                "rel" => rel_dup = val.split_whitespace().any(|r| r.eq_ignore_ascii_case("duplicate")),
                "pri" => pri = val.parse().ok(),
                "geo" => geo = Some(val.to_ascii_uppercase()),
                _ => {}
            }
        }
        if rel_dup {
            out.push((url, pri, geo));
        }
        rest = &after[params_end..];
    }
    out
}

pub struct Metalink {
    pub urls: Vec<(String, Option<u32>, Option<String>)>,
    pub sha256: Option<String>,
    pub size: Option<u64>,
}

/// The first `<file>` of a Metalink 4 (or 3) document. A small hand parser: the
/// elements needed are flat and simple.
pub fn parse_metalink(xml: &str) -> Metalink {
    let file = match xml.find("<file") {
        Some(i) => &xml[i..xml[i..].find("</file>").map_or(xml.len(), |j| i + j)],
        None => xml,
    };
    let mut urls = Vec::new();
    for (attrs, text) in elements(file, "url") {
        let u = unescape(text.trim());
        if !u.starts_with("http") {
            continue;
        }
        let pri = attr(attrs, "priority").or_else(|| attr(attrs, "preference")).and_then(|p| p.parse().ok());
        let loc = attr(attrs, "location").map(|l| l.to_ascii_uppercase());
        urls.push((u, pri, loc));
    }
    let sha256 = elements(file, "hash").into_iter().find_map(|(attrs, text)| {
        let t = attr(attrs, "type")?.to_ascii_lowercase();
        (t == "sha-256" || t == "sha256").then(|| text.trim().to_ascii_lowercase()).filter(|h| is_sha256(h))
    });
    let size = elements(file, "size").first().and_then(|(_, t)| t.trim().parse().ok());
    Metalink { urls, sha256, size }
}

/// (attributes, text) of each `<tag ...>text</tag>` in `xml` (not nested).
fn elements<'a>(xml: &'a str, tag: &str) -> Vec<(&'a str, &'a str)> {
    let (open, close) = (format!("<{tag}"), format!("</{tag}>"));
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find(&open) {
        let after = &rest[i + open.len()..];
        // `<hash` must not match `<hashes`.
        if !after.starts_with([' ', '>', '\t', '\n', '\r']) {
            rest = after;
            continue;
        }
        let Some(gt) = after.find('>') else { break };
        let attrs = &after[..gt];
        let body = &after[gt + 1..];
        let Some(end) = body.find(&close) else { break };
        out.push((attrs, &body[..end]));
        rest = &body[end + close.len()..];
    }
    out
}

fn attr<'a>(attrs: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = attrs;
    while let Some(i) = rest.find(name) {
        let before_ok = i == 0 || rest.as_bytes()[i - 1].is_ascii_whitespace();
        let after = rest[i + name.len()..].trim_start();
        if before_ok && let Some(v) = after.strip_prefix('=') {
            let v = v.trim_start();
            let q = v.chars().next()?;
            if q == '"' || q == '\'' {
                return v[1..].find(q).map(|j| &v[1..1 + j]);
            }
        }
        rest = &rest[i + name.len()..];
    }
    None
}

fn unescape(s: &str) -> String {
    s.replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'")
}

/// The result of trying one server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tested {
    pub url: String,
    /// Has the file at the expected size and serves byte ranges.
    pub ok: bool,
    /// Why not, when not.
    pub problem: Option<String>,
    pub size: Option<u64>,
    /// Time to the response headers.
    pub ttfb_ms: Option<u64>,
    /// Speed over the sample, bits/s (one connection).
    pub bps: Option<f64>,
}

/// How much of the file a test fetches.
pub const TEST_BYTES: u64 = 256 * 1024;

/// Fetch the first [`TEST_BYTES`] of `url` over `link`: does it have the file (same size
/// as `expected_size`, when given), serve ranges, and how fast is it?
pub async fn test(url: &str, link: &Link, expected_size: Option<u64>) -> Tested {
    test_with(url, link, expected_size, &[]).await
}

/// [`test`], sending `headers` with the request.
pub async fn test_with(url: &str, link: &Link, expected_size: Option<u64>, headers: &[(String, String)]) -> Tested {
    crate::engine::install_crypto();
    let mut t = Tested { url: url.to_string(), ok: false, problem: None, size: None, ttfb_ms: None, bps: None };
    let client = match build_client_with(link, 1, headers) {
        Ok(c) => c,
        Err(e) => {
            t.problem = Some(e.to_string());
            return t;
        }
    };
    let started = Instant::now();
    let resp = client
        .get(url)
        .header(header::RANGE, format!("bytes=0-{}", TEST_BYTES - 1))
        .timeout(Duration::from_secs(15))
        .send()
        .await;
    let mut resp = match resp {
        Ok(r) => r,
        Err(e) => {
            t.problem = Some(crate::engine::err_chain(&e));
            return t;
        }
    };
    t.ttfb_ms = Some(started.elapsed().as_millis() as u64);
    if resp.status() != StatusCode::PARTIAL_CONTENT {
        t.problem = Some(match resp.status() {
            StatusCode::OK => "doesn't serve byte ranges".to_string(),
            s => format!("HTTP {}", s.as_u16()),
        });
        return t;
    }
    t.size = resp
        .headers()
        .get(header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok()?.rsplit('/').next()?.parse().ok());
    let body_start = Instant::now();
    let mut got = 0u64;
    loop {
        match resp.chunk().await {
            Ok(Some(c)) => got += c.len() as u64,
            Ok(None) => break,
            Err(e) => {
                t.problem = Some(crate::engine::err_chain(&e));
                return t;
            }
        }
    }
    let secs = body_start.elapsed().as_secs_f64().max(1e-3);
    t.bps = Some(got as f64 * 8.0 / secs);
    match (expected_size, t.size) {
        (Some(want), Some(have)) if want != have => t.problem = Some(format!("different file: {have} bytes, not {want}")),
        (_, None) => t.problem = Some("no file size in its answer".into()),
        _ => t.ok = true,
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_suggest_the_same_path_elsewhere() {
        let groups = default_groups();
        let m = from_groups("https://dl-cdn.alpinelinux.org/alpine/v3.24/releases/x86_64/a.iso", &groups);
        assert!(m.contains(&"https://mirrors.edge.kernel.org/alpine/v3.24/releases/x86_64/a.iso".to_string()), "{m:?}");
        assert!(!m.iter().any(|u| u.contains("dl-cdn")), "{m:?}");
        assert!(from_groups("https://example.com/a.iso", &groups).is_empty());
    }

    #[test]
    fn reads_link_headers() {
        let v = r#"<https://a.example/f.iso>; rel=duplicate; pri=1; geo=de, <https://b.example/f.iso>; rel="duplicate"; pri=2, <https://c.example/f.iso.meta4>; rel=describedby; type="application/metalink4+xml""#;
        let l = parse_link_header(v);
        assert_eq!(
            l,
            vec![
                ("https://a.example/f.iso".into(), Some(1), Some("DE".into())),
                ("https://b.example/f.iso".into(), Some(2), None)
            ]
        );
    }

    #[test]
    fn reads_metalink() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<metalink xmlns="urn:ietf:params:xml:ns:metalink">
  <file name="f.iso">
    <size>70254592</size>
    <hash type="md5">0123</hash>
    <hash type="sha-256">157D353F8E54252CAD2D9812A0D56BB7FA2231FC154A110E1D180D7480EF8B4F</hash>
    <pieces length="262144" type="sha-1"><hash>abc</hash></pieces>
    <url location="de" priority="1">https://a.example/f.iso?x=1&amp;y=2</url>
    <url priority="2">https://b.example/f.iso</url>
    <url priority="3">ftp://c.example/f.iso</url>
  </file>
</metalink>"#;
        let m = parse_metalink(xml);
        assert_eq!(m.size, Some(70254592));
        assert_eq!(m.sha256.as_deref(), Some("157d353f8e54252cad2d9812a0d56bb7fa2231fc154a110e1d180d7480ef8b4f"));
        assert_eq!(
            m.urls,
            vec![
                ("https://a.example/f.iso?x=1&y=2".into(), Some(1), Some("DE".into())),
                ("https://b.example/f.iso".into(), Some(2), None)
            ]
        );
    }

    #[test]
    fn reads_checksums() {
        // sha-256 of "" in base64 and hex.
        let hex_empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        assert_eq!(parse_digest("MD5=abc, SHA-256=47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=").as_deref(), Some(hex_empty));
        assert_eq!(parse_digest("sha-256=:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=:").as_deref(), Some(hex_empty));
        let sums = format!("{hex_empty}  other.iso\n{}  *f.iso\n", "A".repeat(64));
        assert_eq!(sha256_for(&sums, "f.iso").as_deref(), Some("a".repeat(64).as_str()));
        assert_eq!(first_sha256(&format!("{hex_empty}  f.iso\n")).as_deref(), Some(hex_empty));
        assert_eq!(sums_url("https://x.example/a/b/f.iso?q=1"), "https://x.example/a/b/SHA256SUMS");
    }
}
