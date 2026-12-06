//! The site grabber: the files a web page links to.
//!
//! A page is read with a small, forgiving scan of its tags rather than an HTML parser
//! (pages are seldom well formed, and only their links matter): `<a>` and `<area>`
//! href; `<img>` src, srcset and the lazy-loading data-src, data-srcset and
//! data-original; `<video>` src and poster; `<audio>`, `<source>`, `<track>` and
//! `<embed>` src (and `<source>` srcset); `<object>` data; `<iframe>` and `<frame>` src.
//! `<base href>` changes where relative links point. Comments and the contents of
//! `<script>` and `<style>` are skipped, and character references (`&amp;`, `&#47;`)
//! in values are decoded.
//!
//! Each link is resolved against the page, its `#fragment` dropped, and kept once, in
//! the page's order: http, https, ftp and sftp addresses only (not mailto:,
//! javascript:, data: or magnet:). A link is a web page rather than a file when its
//! path ends in `/`, has no file type, or one of a page's (`.html`, `.php` and so on).
//!
//! [`grab`] reads one page, and optionally ("deeper") up to [`MAX_DEEPER`] of the pages
//! it links to on the same site (scheme, host and port), taking only files from those.

use crate::engine::{get_small, read_capped};
use crate::links::Link;
use crate::naming::{category, download_file_name, percent_decode};
use crate::Error;
use futures_util::StreamExt;
use reqwest::{header, Url};
use serde::Serialize;
use std::collections::HashSet;
use std::time::Duration;

/// A page larger than this is refused.
pub const MAX_PAGE: usize = 4 << 20;
/// At most this many links are kept, from all pages read together.
pub const MAX_LINKS: usize = 5000;
/// "Deeper" reads at most this many of the pages the first one links to.
pub const MAX_DEEPER: usize = 30;
/// Each page must have come within this.
pub const PAGE_TIME: Duration = Duration::from_secs(20);
/// Deeper pages read at the same time (a site isn't asked for all of them at once).
const DEEPER_AT_ONCE: usize = 4;

/// The category of links that are web pages, not files.
pub const PAGES: &str = "Web pages";

/// Path endings of web pages (generated or not) rather than files.
const PAGE_TYPES: &[&str] = &["html", "htm", "xhtml", "shtml", "php", "asp", "aspx", "jsp", "jspx", "cgi", "pl", "cfm"];

/// A link found on a page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Found {
    pub url: String,
    /// The file name its address gives, `%xx` decoded, for showing.
    pub name: String,
    /// The kind of file by its type ([`category`]), or [`PAGES`] for a web page.
    pub category: String,
    /// A web page rather than a file (see the module's notes).
    pub page: bool,
}

/// What [`grab`] found.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Grabbed {
    /// The page's address in the end (after redirects): relative links count from it.
    pub page: String,
    /// Every link, in the order found: the first page's (files and pages), then the
    /// files of the deeper pages not already found.
    pub found: Vec<Found>,
    /// Deeper pages read.
    pub deeper: usize,
    /// Deeper pages that couldn't be read, and why.
    pub failed: Vec<(String, String)>,
    /// More than [`MAX_LINKS`] links: the rest were left out.
    pub cut: bool,
}

/// Whether `u` is a web page rather than a file.
pub fn is_page(u: &Url) -> bool {
    let last = u.path_segments().and_then(|mut s| s.next_back()).unwrap_or("");
    match last.rsplit_once('.') {
        _ if last.is_empty() => true,
        None => true,
        Some((_, ext)) => PAGE_TYPES.contains(&ext.to_ascii_lowercase().as_str()),
    }
}

/// The links of `html`, a page that was at `page`, in order, each once, the page
/// itself left out (see the module's notes). At most [`MAX_LINKS`].
pub fn links_in(html: &str, page: &Url) -> Vec<Found> {
    let mut raw: Vec<String> = Vec::new();
    let mut base: Option<String> = None;
    for (name, attrs) in tags(html) {
        let get = |a: &str| attrs.iter().find(|(n, _)| n == a).map(|(_, v)| v.as_str());
        let (plain, sets): (&[&str], &[&str]) = match name.as_str() {
            "base" => {
                if base.is_none() {
                    base = get("href").map(String::from);
                }
                continue;
            }
            "a" | "area" => (&["href"], &[]),
            "iframe" | "frame" => (&["src"], &[]),
            "img" => (&["src", "data-src", "data-original"], &["srcset", "data-srcset"]),
            "video" => (&["src", "poster"], &[]),
            "audio" | "track" | "embed" => (&["src"], &[]),
            "source" => (&["src"], &["srcset"]),
            "object" => (&["data"], &[]),
            _ => continue,
        };
        raw.extend(plain.iter().filter_map(|a| get(a)).map(String::from));
        for v in sets.iter().filter_map(|a| get(a)) {
            // A data: address has commas of its own: not a list of addresses.
            if !v.trim_start().get(..5).is_some_and(|p| p.eq_ignore_ascii_case("data:")) {
                raw.extend(v.split(',').filter_map(|c| c.split_whitespace().next()).map(String::from));
            }
        }
    }
    let base = base.and_then(|b| page.join(&b).ok()).unwrap_or_else(|| page.clone());
    let mut here = page.clone();
    here.set_fragment(None);
    let mut seen = HashSet::from([here.to_string()]);
    let mut out = Vec::new();
    for r in raw {
        let Ok(mut u) = base.join(&r) else { continue };
        if !matches!(u.scheme(), "http" | "https" | "ftp" | "sftp") || u.host_str().is_none_or(str::is_empty) {
            continue;
        }
        u.set_fragment(None);
        let url = u.to_string();
        if !seen.insert(url.clone()) {
            continue;
        }
        if out.len() == MAX_LINKS {
            break;
        }
        let page = is_page(&u);
        let name = download_file_name(&url).map(|n| percent_decode(&n)).unwrap_or_else(|| url.clone());
        let category = if page { PAGES } else { category(&name) }.to_string();
        out.push(Found { url, name, category, page });
    }
    out
}

/// Read the page at `url` over `link` (with `headers`, such as the site's login), and
/// with `deeper` also the pages on the same site that it links to (see the module's
/// notes). Only the first page's failure is an error.
pub async fn grab(url: &str, link: &Link, headers: &[(String, String)], deeper: bool) -> Result<Grabbed, Error> {
    let first = Url::parse(url.trim()).map_err(|e| Error::Unsupported(format!("Not a web address: {e}")))?;
    if !matches!(first.scheme(), "http" | "https") {
        return Err(Error::Unsupported("A web page's address starts with http:// or https://".into()));
    }
    let (page, html) = read_page(first.as_str(), link, headers).await?;
    let mut found = links_in(&html, &page);
    let mut g = Grabbed { page: page.to_string(), cut: found.len() == MAX_LINKS, ..Default::default() };
    if deeper {
        // Only the site first asked for: the headers (its login) are that site's.
        let site = first.origin();
        let next: Vec<String> = found
            .iter()
            .filter(|f| f.page)
            .filter(|f| Url::parse(&f.url).is_ok_and(|u| u.origin() == site))
            .take(MAX_DEEPER)
            .map(|f| f.url.clone())
            .collect();
        let read: Vec<(String, PageRead)> = futures_util::stream::iter(next)
            .map(|u| async move {
                let r = read_page(&u, link, headers).await;
                (u, r)
            })
            .buffered(DEEPER_AT_ONCE)
            .collect()
            .await;
        let mut seen: HashSet<String> = found.iter().map(|f| f.url.clone()).collect();
        for (u, r) in read {
            match r {
                Ok((p, html)) => {
                    g.deeper += 1;
                    for f in links_in(&html, &p) {
                        if f.page || seen.contains(&f.url) {
                            continue;
                        }
                        if found.len() == MAX_LINKS {
                            g.cut = true;
                            break;
                        }
                        seen.insert(f.url.clone());
                        found.push(f);
                    }
                }
                Err(e) => g.failed.push((u, e.to_string())),
            }
        }
    }
    g.found = found;
    Ok(g)
}

/// A page's address in the end and its text, or why it couldn't be read.
type PageRead = Result<(Url, String), Error>;

/// One page: where it was in the end, and its text. Refused if the answer isn't HTML
/// (a file, say), over [`MAX_PAGE`], or slower than [`PAGE_TIME`].
async fn read_page(url: &str, link: &Link, headers: &[(String, String)]) -> PageRead {
    let read = async {
        let resp = get_small(url, link, headers).await?;
        if !resp.status().is_success() {
            return Err(Error::Status(resp.status().as_u16()));
        }
        let ct = resp.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
        if !ct.is_empty() && !ct.contains("html") {
            let ct = ct.split(';').next().unwrap_or("").trim().to_string();
            return Err(Error::Unsupported(format!("That address is a file ({ct}), not a web page: add it as a download")));
        }
        let page = resp.url().clone();
        let body = read_capped(resp, MAX_PAGE).await?;
        Ok((page, String::from_utf8_lossy(&body).into_owned()))
    };
    match tokio::time::timeout(PAGE_TIME, read).await {
        Ok(r) => r,
        Err(_) => Err(Error::Unreachable(format!("no answer within {} s", PAGE_TIME.as_secs()))),
    }
}

/// The start tags of `html`: each name and its attributes (names lowercase, values
/// with character references decoded), in order.
fn tags(html: &str) -> Vec<(String, Vec<(String, String)>)> {
    // Lowercasing ASCII keeps every byte where it was, so positions carry over.
    let lower = html.to_ascii_lowercase();
    let b = html.as_bytes();
    let n = b.len();
    let ws = |c: u8| c.is_ascii_whitespace();
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(off) = html[i..].find('<') {
        i += off + 1;
        if lower[i..].starts_with("!--") {
            i = lower[i + 3..].find("-->").map_or(n, |e| i + 3 + e + 3);
            continue;
        }
        if i < n && matches!(b[i], b'!' | b'?' | b'/') {
            i = html[i..].find('>').map_or(n, |e| i + e + 1);
            continue;
        }
        let start = i;
        while i < n && (b[i].is_ascii_alphanumeric() || b[i] == b'-') {
            i += 1;
        }
        if i == start {
            continue;
        }
        let name = lower[start..i].to_string();
        let mut attrs = Vec::new();
        loop {
            while i < n && (ws(b[i]) || b[i] == b'/') {
                i += 1;
            }
            if i >= n {
                break;
            }
            if b[i] == b'>' {
                i += 1;
                break;
            }
            let s = i;
            while i < n && !ws(b[i]) && !matches!(b[i], b'=' | b'>' | b'/') {
                i += 1;
            }
            if i == s {
                i += 1;
                continue;
            }
            let an = lower[s..i].to_string();
            while i < n && ws(b[i]) {
                i += 1;
            }
            let mut val = "";
            if i < n && b[i] == b'=' {
                i += 1;
                while i < n && ws(b[i]) {
                    i += 1;
                }
                if i < n && matches!(b[i], b'"' | b'\'') {
                    let q = b[i] as char;
                    let s = i + 1;
                    let e = html[s..].find(q).map_or(n, |e| s + e);
                    val = &html[s..e];
                    i = (e + 1).min(n);
                } else {
                    let s = i;
                    while i < n && !ws(b[i]) && b[i] != b'>' {
                        i += 1;
                    }
                    val = &html[s..i];
                }
            }
            attrs.push((an, decode(val)));
        }
        // Their contents are code, not tags.
        if name == "script" || name == "style" {
            let end = format!("</{name}");
            i = lower[i..].find(&end).map_or(n, |e| i + e);
        }
        out.push((name, attrs));
    }
    out
}

/// `value` with its character references (`&amp;`, `&#38;`, `&#x26;`) decoded.
fn decode(value: &str) -> String {
    let value = value.trim();
    if !value.contains('&') {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(p) = rest.find('&') {
        out.push_str(&rest[..p]);
        rest = &rest[p..];
        let end = rest[1..].find(|c: char| !c.is_ascii_alphanumeric() && c != '#').map(|e| e + 1);
        let ch = end.filter(|&e| rest[e..].starts_with(';')).and_then(|e| {
            let r = &rest[1..e];
            let c = match r {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{a0}'),
                _ => r
                    .strip_prefix("#x")
                    .or_else(|| r.strip_prefix("#X"))
                    .map(|h| u32::from_str_radix(h, 16))
                    .or_else(|| r.strip_prefix('#').map(str::parse::<u32>))
                    .and_then(Result::ok)
                    .and_then(char::from_u32),
            };
            c.map(|c| (c, e + 1))
        });
        match ch {
            Some((c, len)) => {
                out.push(c);
                rest = &rest[len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
#[path = "grab_tests.rs"]
mod tests;
