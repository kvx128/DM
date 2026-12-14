//! Video streams of either kind: an HLS playlist or a DASH manifest, told apart by
//! what the address sends (whatever its name).

use crate::engine::{Error, Options, Summary};
use crate::hls::{self, bad, Fetcher, MAX_PLAYLIST};
pub use crate::hls::{AudioTrack, Quality, StreamInfo};
use crate::links::Link;
use reqwest::Url;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

/// Whether `url` looks like a stream: its path ends in `.m3u8`, `.m3u` or `.mpd`.
pub fn is_stream_url(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| {
        let p = u.path().to_ascii_lowercase();
        p.ends_with(".m3u8") || p.ends_with(".m3u") || p.ends_with(".mpd")
    })
}

/// Whether a content type is a stream's: an HLS playlist's or a DASH manifest's
/// (`application/dash+xml`).
pub fn is_stream_mime(mime: &str) -> bool {
    hls::is_playlist_mime(mime) || mime.to_ascii_lowercase().contains("dash+xml")
}

enum Top {
    Hls(hls::Playlist),
    Dash(String),
}

async fn top(f: &Fetcher, url: &Url) -> Result<(Top, Url), Error> {
    let (body, at) = f.get_any(url, MAX_PLAYLIST).await?;
    let text = String::from_utf8(body).map_err(|_| bad("the stream's playlist isn't text"))?;
    if crate::dash::looks_like(&text) {
        Ok((Top::Dash(text), at))
    } else {
        Ok((Top::Hls(hls::parse(&text, &at)?), at))
    }
}

/// Read a stream's playlist or manifest without downloading it: its qualities, and
/// whether dm can download it at all.
pub async fn inspect(url: &str, links: &[Link], opts: Options) -> Result<StreamInfo, Error> {
    let url = Url::parse(url).map_err(|_| bad("not a web address"))?;
    let f = Fetcher::new(&url, links, opts)?;
    match top(&f, &url).await? {
        (Top::Hls(p), _) => hls::inspect_from(&f, p).await,
        (Top::Dash(text), at) => crate::dash::inspect_from(&text, &at).await,
    }
}

/// Download a stream (see [`crate::hls::download`] and [`crate::dash`]): quality
/// `quality` of [`StreamInfo::qualities`] (None: the best), with its sound in
/// `language` if it has a track in it (None, or none in it: the default track).
pub async fn download(
    url: &str,
    out: &Path,
    links: &[Link],
    opts: Options,
    quality: Option<usize>,
    language: Option<&str>,
) -> Result<Summary, Error> {
    let started = Instant::now();
    let url = Url::parse(url).map_err(|_| bad("not a web address"))?;
    let f = Arc::new(Fetcher::new(&url, links, opts)?);
    let (t, at) = top(&f, &url).await?;
    let ttfb = started.elapsed();
    match t {
        Top::Hls(p) => hls::download_from(f, p, out, hls::Choice { quality, language }, started, ttfb).await,
        Top::Dash(text) => crate::dash::download_from(f, &text, &at, out, hls::Choice { quality, language }, started, ttfb).await,
    }
}
