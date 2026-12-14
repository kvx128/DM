//! HLS: video and sound that a web page plays from a playlist (`.m3u8`) of short pieces
//! ("segments"). dm fetches the segments over every network at once, as it does a file's
//! chunks, with the same data caps and speed limits, then joins them in order into one
//! file: `.ts` for MPEG-TS segments, `.mp4` for fragmented MP4 ones.
//!
//! A master playlist offers several qualities; the highest bandwidth is taken unless one
//! is picked ([`inspect`] lists them). A quality whose sound is a separate playlist gets
//! it too: the two are joined into one `.mp4` with ffmpeg if it is installed (dm doesn't
//! bring its own), otherwise both files are kept and [`Summary::note`] says so.
//!
//! Segments encrypted with plain AES-128 (the key at an address in the playlist) are
//! decrypted. What dm can't save properly is refused with a reason instead: live streams
//! (the playlist has no end yet), and streams locked with DRM (SAMPLE-AES, or keys in a
//! format other than a plain key).
//!
//! An interrupted download resumes: finished segments are kept in a folder beside the
//! file ([`parts_dir`]) until the end, and only the missing ones are fetched again.

use crate::engine::{build_client_with, err_chain, Budget, Error, LinkProgress, Options, Progress, Summary, DATA_CAP_REACHED};
use crate::links::Link;
use reqwest::{header, Url};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The largest playlist dm reads.
pub(crate) const MAX_PLAYLIST: usize = 8 << 20;

// ---------------------------------------------------------------------------------------
// Playlists

#[derive(Debug, Clone, PartialEq)]
pub enum Playlist {
    /// The qualities a stream comes in.
    Master(Master),
    /// One quality's segments.
    Media(Media),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Master {
    pub variants: Vec<Variant>,
    /// Sound tracks kept apart from the video (`#EXT-X-MEDIA:TYPE=AUDIO`).
    pub audio: Vec<Rendition>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Variant {
    pub uri: Url,
    /// Bits per second, as the playlist gives it (0 if it doesn't).
    pub bandwidth: u64,
    pub resolution: Option<(u32, u32)>,
    pub codecs: Option<String>,
    /// The group of [`Master::audio`] this quality plays its sound from.
    pub audio: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rendition {
    pub group: String,
    pub name: String,
    pub language: Option<String>,
    pub default: bool,
    /// None: the sound is in the video's own segments.
    pub uri: Option<Url>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Media {
    pub segments: Vec<Segment>,
    /// The playlist is complete (`#EXT-X-ENDLIST`, or a VOD playlist). Live streams aren't.
    pub ended: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub uri: Url,
    /// Seconds.
    pub duration: f64,
    /// Only these bytes of `uri` (`#EXT-X-BYTERANGE`).
    pub range: Option<Range>,
    pub key: Option<Key>,
    /// The initialization section that goes before this segment (fragmented MP4).
    pub map: Option<Init>,
    /// Media sequence number: the IV of a key that doesn't give one.
    pub seq: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Range {
    pub offset: u64,
    pub len: u64,
}

/// An AES-128 key (CBC, PKCS#7 padding).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Key {
    pub uri: Url,
    pub iv: Option<[u8; 16]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Init {
    pub uri: Url,
    pub range: Option<Range>,
    pub key: Option<Key>,
}

pub(crate) fn bad(why: impl Into<String>) -> Error {
    Error::Protocol(why.into())
}

pub(crate) fn drm(what: &str) -> Error {
    Error::Unsupported(format!("the stream is protected with DRM ({what}); dm doesn't download protected streams"))
}

/// `NAME=value,NAME="quoted, value"` → pairs (names upper-cased).
fn attrs(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = s.trim();
    while let Some(eq) = rest.find('=') {
        let name = rest[..eq].trim().trim_start_matches(',').trim().to_ascii_uppercase();
        rest = &rest[eq + 1..];
        let value = if let Some(r) = rest.strip_prefix('"') {
            let end = r.find('"').unwrap_or(r.len());
            let v = r[..end].to_string();
            let after = r.get(end + 1..).unwrap_or("");
            rest = after.find(',').map_or("", |i| &after[i + 1..]);
            v
        } else {
            let end = rest.find(',').unwrap_or(rest.len());
            let v = rest[..end].trim().to_string();
            rest = rest.get(end + 1..).unwrap_or("");
            v
        };
        out.push((name, value));
    }
    out
}

fn attr<'a>(a: &'a [(String, String)], k: &str) -> Option<&'a str> {
    a.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
}

/// `len[@offset]`.
fn byterange(v: &str) -> Result<(u64, Option<u64>), Error> {
    let err = || bad(format!("bad byte range {v:?} in the playlist"));
    let (len, off) = match v.trim().split_once('@') {
        Some((l, o)) => (l, Some(o.trim().parse::<u64>().map_err(|_| err())?)),
        None => (v.trim(), None),
    };
    let len = len.trim().parse::<u64>().map_err(|_| err())?;
    if len == 0 {
        return Err(err());
    }
    Ok((len, off))
}

/// `0x…`: up to 32 hex digits, right-aligned in 16 bytes.
fn parse_iv(v: &str) -> Result<[u8; 16], Error> {
    let err = || bad(format!("bad IV {v:?} in the playlist"));
    let h = v.trim().strip_prefix("0x").or_else(|| v.trim().strip_prefix("0X")).ok_or_else(err)?;
    if h.is_empty() || h.len() > 32 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(err());
    }
    let h = format!("{h:0>32}");
    let mut iv = [0u8; 16];
    hex::decode_to_slice(h, &mut iv).map_err(|_| err())?;
    Ok(iv)
}

/// The IV of a key that gives none: the segment's media sequence number, big-endian.
pub fn sequence_iv(seq: u64) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[8..].copy_from_slice(&seq.to_be_bytes());
    iv
}

/// What an `#EXT-X-KEY` (or `#EXT-X-SESSION-KEY`) says: None for no encryption.
fn key_from(a: &[(String, String)], base: &Url) -> Result<Option<Key>, Error> {
    let method = attr(a, "METHOD").unwrap_or("NONE");
    let format = attr(a, "KEYFORMAT").unwrap_or("identity");
    match method {
        "NONE" => Ok(None),
        "AES-128" if format == "identity" => {
            let uri = attr(a, "URI").ok_or_else(|| bad("the playlist has an AES-128 key without an address"))?;
            let iv = attr(a, "IV").map(parse_iv).transpose()?;
            Ok(Some(Key { uri: join(base, uri)?, iv }))
        }
        "AES-128" => Err(drm(&format!("key format {format}"))),
        m => Err(drm(m)),
    }
}

fn join(base: &Url, u: &str) -> Result<Url, Error> {
    base.join(u.trim()).map_err(|_| bad(format!("bad address in the playlist: {u:?}")))
}

/// Read a playlist; addresses in it are taken relative to `base`, the address it came
/// from (after redirects).
pub fn parse(text: &str, base: &Url) -> Result<Playlist, Error> {
    let text = text.trim_start_matches('\u{feff}');
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    if lines.next() != Some("#EXTM3U") {
        return Err(bad("not an HLS playlist (it doesn't start with #EXTM3U)"));
    }
    let mut master = Master::default();
    let mut is_master = false;
    let mut media = Media::default();
    let mut stream_inf: Option<Vec<(String, String)>> = None;
    let (mut seq, mut duration, mut range) = (0u64, None::<f64>, None::<(u64, Option<u64>)>);
    let (mut key, mut map) = (None::<Key>, None::<Init>);
    // Where a byte range without an offset starts: just after the previous one.
    let mut next_offset = 0u64;
    for line in lines {
        if let Some(t) = line.strip_prefix('#') {
            let (tag, val) = t.split_once(':').unwrap_or((t, ""));
            match tag {
                "EXT-X-STREAM-INF" => {
                    is_master = true;
                    stream_inf = Some(attrs(val));
                }
                "EXT-X-MEDIA" => {
                    let a = attrs(val);
                    if attr(&a, "TYPE") == Some("AUDIO") {
                        master.audio.push(Rendition {
                            group: attr(&a, "GROUP-ID").unwrap_or("").to_string(),
                            name: attr(&a, "NAME").unwrap_or("").to_string(),
                            language: attr(&a, "LANGUAGE").map(String::from),
                            default: attr(&a, "DEFAULT") == Some("YES"),
                            uri: attr(&a, "URI").map(|u| join(base, u)).transpose()?,
                        });
                    }
                }
                // Keys the whole stream uses, announced in the master playlist: a DRM
                // system shows here before any segment is fetched.
                "EXT-X-SESSION-KEY" => {
                    key_from(&attrs(val), base)?;
                }
                "EXT-X-MEDIA-SEQUENCE" => {
                    seq = val.trim().parse().map_err(|_| bad(format!("bad media sequence {val:?}")))?;
                }
                "EXTINF" => {
                    let d = val.split(',').next().unwrap_or("").trim();
                    duration = Some(d.parse().map_err(|_| bad(format!("bad segment duration {d:?}")))?);
                }
                "EXT-X-BYTERANGE" => range = Some(byterange(val)?),
                "EXT-X-KEY" => key = key_from(&attrs(val), base)?,
                "EXT-X-MAP" => {
                    let a = attrs(val);
                    let uri = attr(&a, "URI").ok_or_else(|| bad("#EXT-X-MAP without an address"))?;
                    let range = attr(&a, "BYTERANGE")
                        .map(byterange)
                        .transpose()?
                        .map(|(len, off)| Range { offset: off.unwrap_or(0), len });
                    if key.as_ref().is_some_and(|k| k.iv.is_none()) {
                        return Err(bad("the playlist's initialization section is encrypted without an IV"));
                    }
                    map = Some(Init { uri: join(base, uri)?, range, key: key.clone() });
                }
                "EXT-X-ENDLIST" => media.ended = true,
                "EXT-X-PLAYLIST-TYPE" if val.trim() == "VOD" => media.ended = true,
                _ => {}
            }
        } else {
            let uri = join(base, line)?;
            if let Some(a) = stream_inf.take() {
                master.variants.push(Variant {
                    uri,
                    bandwidth: attr(&a, "BANDWIDTH").and_then(|b| b.parse().ok()).unwrap_or(0),
                    resolution: attr(&a, "RESOLUTION").and_then(|r| {
                        let (w, h) = r.split_once(['x', 'X'])?;
                        Some((w.parse().ok()?, h.parse().ok()?))
                    }),
                    codecs: attr(&a, "CODECS").map(String::from),
                    audio: attr(&a, "AUDIO").map(String::from),
                });
            } else if !is_master {
                let range = range.take().map(|(len, off)| {
                    let offset = off.unwrap_or(next_offset);
                    next_offset = offset + len;
                    Range { offset, len }
                });
                media.segments.push(Segment {
                    uri,
                    duration: duration.take().unwrap_or(0.0),
                    range,
                    key: key.clone(),
                    map: map.clone(),
                    seq,
                });
                seq += 1;
            }
        }
    }
    if is_master {
        if master.variants.is_empty() {
            return Err(bad("the master playlist lists no streams"));
        }
        Ok(Playlist::Master(master))
    } else {
        if media.segments.is_empty() {
            return Err(bad("the playlist has no segments"));
        }
        Ok(Playlist::Media(media))
    }
}

/// Undo AES-128-CBC with PKCS#7 padding, in place.
pub fn decrypt(data: &mut Vec<u8>, key: &[u8; 16], iv: &[u8; 16]) -> Result<(), Error> {
    use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
    let n = cbc::Decryptor::<aes::Aes128>::new(key.into(), iv.into())
        .decrypt_padded_mut::<Pkcs7>(data)
        .map_err(|_| bad("a segment didn't decrypt with its key"))?
        .len();
    data.truncate(n);
    Ok(())
}

impl Master {
    /// The quality taken when none is picked: the highest bandwidth (the first such).
    pub fn best(&self) -> usize {
        let mut best = 0;
        for (i, v) in self.variants.iter().enumerate() {
            if v.bandwidth > self.variants[best].bandwidth {
                best = i;
            }
        }
        best
    }

    /// The separate sound playlist of `variants[i]`, if its sound is apart: the
    /// group's track in `language` if it has one, else its default, else its first.
    /// (A track whose sound is in the video's own segments has no playlist: None.)
    pub fn audio_for(&self, i: usize, language: Option<&str>) -> Option<&Url> {
        let tracks = self.audio_tracks_of(i);
        let chosen = language.and_then(|l| pick_language(&tracks, |r| r.language.as_deref(), l));
        chosen
            .map(|c| tracks[c])
            .or_else(|| tracks.iter().find(|r| r.default).or(tracks.first()).copied())
            .and_then(|r| r.uri.as_ref())
    }

    fn audio_tracks_of(&self, i: usize) -> Vec<&Rendition> {
        let Some(group) = self.variants.get(i).and_then(|v| v.audio.as_deref()) else { return Vec::new() };
        self.audio.iter().filter(|r| r.group == group).collect()
    }

    /// The sound tracks `variants[i]` can play, one per language.
    fn languages_of(&self, i: usize) -> Vec<AudioTrack> {
        let tracks = self.audio_tracks_of(i);
        let default = tracks.iter().position(|r| r.default).unwrap_or(0);
        let mut out: Vec<AudioTrack> = Vec::new();
        for (k, r) in tracks.iter().enumerate() {
            let Some(l) = r.language.as_deref().map(str::trim).filter(|l| !l.is_empty()) else { continue };
            if out.iter().any(|t| t.language.eq_ignore_ascii_case(l)) {
                continue;
            }
            out.push(AudioTrack { language: l.to_string(), name: Some(r.name.clone()).filter(|n| !n.is_empty()), default: k == default });
        }
        out
    }
}

/// Which of `items` is in language `want` (a tag such as `en`, `pt-BR`): the same tag
/// (any case), else the first of the same language (`en` for `en-US`, or the reverse).
pub(crate) fn pick_language<T>(items: &[T], lang: impl Fn(&T) -> Option<&str>, want: &str) -> Option<usize> {
    let want = want.trim();
    let primary = |t: &str| t.split(['-', '_']).next().unwrap_or("").to_ascii_lowercase();
    if want.is_empty() {
        return None;
    }
    items
        .iter()
        .position(|it| lang(it).is_some_and(|l| l.trim().eq_ignore_ascii_case(want)))
        .or_else(|| items.iter().position(|it| lang(it).is_some_and(|l| primary(l) == primary(want))))
}

// ---------------------------------------------------------------------------------------
// Networks

pub(crate) enum Fail {
    /// The network's data cap ran out.
    Capped,
    /// Worth trying again (on this network or another).
    Again(String),
    /// The download can't go on.
    Fatal(Error),
}

struct Net {
    link: Link,
    client: Option<reqwest::Client>,
    budget: Option<Arc<Budget>>,
    bytes: AtomicU64,
    fails: AtomicU32,
    throttled: AtomicBool,
    started: AtomicBool,
    disabled: Mutex<Option<String>>,
}

pub(crate) struct Fetcher {
    nets: Vec<Net>,
    opts: Options,
    /// Cookie and Authorization from `opts.headers`: sent only to the playlist's own
    /// server (scheme, host and port), not to the servers its segments are on.
    private: Vec<(header::HeaderName, header::HeaderValue)>,
    origin: Url,
    keys: tokio::sync::Mutex<HashMap<Url, [u8; 16]>>,
    /// Bytes of segments, as they arrive (a failed segment's are taken off again).
    done_bytes: AtomicU64,
}

impl Fetcher {
    pub(crate) fn new(url: &Url, links: &[Link], opts: Options) -> Result<Self, Error> {
        if links.is_empty() {
            return Err(Error::NoLinks);
        }
        let private_name = |k: &str| k.trim().eq_ignore_ascii_case("cookie") || k.trim().eq_ignore_ascii_case("authorization");
        let public: Vec<(String, String)> = opts.headers.iter().filter(|(k, _)| !private_name(k)).cloned().collect();
        let private = crate::engine::header_map(
            &opts.headers.iter().filter(|(k, _)| private_name(k)).cloned().collect::<Vec<_>>(),
        )?
        .into_iter()
        .filter_map(|(k, v)| Some((k?, v)))
        .collect();
        let nets = links
            .iter()
            .map(|l| {
                let (client, disabled) = match build_client_with(l, opts.connections_per_link.max(1), &public) {
                    Ok(c) => (Some(c), None),
                    Err(e) => (None, Some(e.to_string())),
                };
                let budget = opts.budgets.iter().find(|(n, _)| *n == l.name).map(|(_, b)| b.clone());
                let disabled = disabled.or_else(|| budget.as_ref().filter(|b| b.exhausted()).map(|_| DATA_CAP_REACHED.to_string()));
                Net {
                    link: l.clone(),
                    client,
                    budget,
                    bytes: AtomicU64::new(0),
                    fails: AtomicU32::new(0),
                    throttled: AtomicBool::new(false),
                    started: AtomicBool::new(false),
                    disabled: Mutex::new(disabled),
                }
            })
            .collect();
        Ok(Self { nets, opts, private, origin: url.clone(), keys: Default::default(), done_bytes: AtomicU64::new(0) })
    }

    pub(crate) fn usable(&self) -> Vec<usize> {
        (0..self.nets.len()).filter(|&i| self.nets[i].disabled.lock().unwrap().is_none()).collect()
    }

    pub(crate) fn disable(&self, ni: usize, why: String) {
        self.nets[ni].disabled.lock().unwrap().get_or_insert(why);
    }

    fn disabled_reasons(&self) -> String {
        self.nets
            .iter()
            .filter_map(|n| n.disabled.lock().unwrap().as_ref().map(|r| format!("{}: {r}", n.link.name)))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// GET `url` (only `range` of it) on network `ni`. `segment`: the bytes are part of
    /// the result (counted in the progress); playlists and keys aren't. Every byte
    /// counts against the network's data cap and goes through the speed limits.
    pub(crate) async fn get(&self, ni: usize, url: &Url, range: Option<Range>, max: usize, segment: bool) -> Result<(Vec<u8>, Url), Fail> {
        use futures_util::StreamExt;
        let net = &self.nets[ni];
        let client = net.client.as_ref().ok_or_else(|| Fail::Again("no connection".into()))?;
        let mut req = client.get(url.clone());
        if same_origin(url, &self.origin) {
            for (k, v) in &self.private {
                req = req.header(k, v);
            }
        }
        if let Some(r) = range {
            req = req.header(header::RANGE, format!("bytes={}-{}", r.offset, r.offset + r.len - 1));
        }
        let resp = req.send().await.map_err(|e| Fail::Again(err_chain(&e)))?;
        let st = resp.status();
        if st.as_u16() == 429 || st.as_u16() == 503 {
            net.throttled.store(true, Relaxed);
            return Err(Fail::Again(format!("the server asked to slow down (HTTP {})", st.as_u16())));
        }
        if st.is_server_error() || st.as_u16() == 408 {
            return Err(Fail::Again(format!("HTTP {}", st.as_u16())));
        }
        if !st.is_success() {
            return Err(Fail::Fatal(Error::Status(st.as_u16())));
        }
        if range.is_some() && st.as_u16() != 206 {
            return Err(Fail::Fatal(Error::Unsupported("the server sends whole files only, and this stream needs parts of one".into())));
        }
        let final_url = resp.url().clone();
        let mut body = Vec::new();
        let mut stream = resp.bytes_stream();
        let undo = |n: u64| {
            if segment {
                self.done_bytes.fetch_sub(n, Relaxed);
            }
        };
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(c) => c,
                Err(e) => {
                    undo(body.len() as u64);
                    return Err(Fail::Again(err_chain(&e)));
                }
            };
            let n = chunk.len() as u64;
            net.bytes.fetch_add(n, Relaxed);
            net.started.store(true, Relaxed);
            if segment {
                self.done_bytes.fetch_add(n, Relaxed);
            }
            body.extend_from_slice(&chunk);
            if net.budget.as_ref().is_some_and(|b| !b.spend(n)) {
                undo(body.len() as u64);
                return Err(Fail::Capped);
            }
            if body.len() > max {
                undo(body.len() as u64);
                return Err(Fail::Fatal(bad(format!("{url} is larger than {} MiB", max >> 20))));
            }
            for l in &self.opts.limits {
                l.take(n).await;
            }
        }
        if let Some(r) = range
            && body.len() as u64 != r.len
        {
            undo(body.len() as u64);
            return Err(Fail::Again(format!("the server sent {} bytes of a {}-byte part", body.len(), r.len)));
        }
        Ok((body, final_url))
    }

    /// A playlist (or key), from the first network that gets it.
    pub(crate) async fn get_any(&self, url: &Url, max: usize) -> Result<(Vec<u8>, Url), Error> {
        let mut last = None;
        for ni in self.usable() {
            match self.get(ni, url, None, max, false).await {
                Ok(r) => return Ok(r),
                Err(Fail::Fatal(e)) => return Err(e),
                Err(Fail::Capped) => self.disable(ni, DATA_CAP_REACHED.into()),
                Err(Fail::Again(why)) => last = Some(format!("{}: {why}", self.nets[ni].link.name)),
            }
        }
        Err(match last {
            Some(why) => Error::Unreachable(why),
            None => Error::AllLinksFailed(self.disabled_reasons()),
        })
    }

    async fn playlist(&self, url: &Url) -> Result<(Playlist, Url), Error> {
        let (body, at) = self.get_any(url, MAX_PLAYLIST).await?;
        let text = String::from_utf8(body).map_err(|_| bad("the playlist isn't text"))?;
        Ok((parse(&text, &at)?, at))
    }

    async fn key(&self, ni: usize, uri: &Url) -> Result<[u8; 16], Fail> {
        let mut keys = self.keys.lock().await;
        if let Some(k) = keys.get(uri) {
            return Ok(*k);
        }
        let (body, _) = self.get(ni, uri, None, 1024, false).await?;
        let k: [u8; 16] = body
            .try_into()
            .map_err(|b: Vec<u8>| Fail::Fatal(bad(format!("the stream's key is {} bytes, not 16", b.len()))))?;
        keys.insert(uri.clone(), k);
        Ok(k)
    }

    fn links(&self, bps: &[f64]) -> Vec<LinkProgress> {
        self.nets
            .iter()
            .enumerate()
            .map(|(i, n)| LinkProgress {
                name: n.link.name.clone(),
                server: None,
                bytes: n.bytes.load(Relaxed),
                bps: bps.get(i).copied().unwrap_or(0.0),
                connections: if n.disabled.lock().unwrap().is_some() { 0 } else { self.opts.connections_per_link.max(1) },
                throttled: n.throttled.load(Relaxed),
                disabled: n.disabled.lock().unwrap().clone(),
                parked: false,
                source: 0,
                started: n.started.load(Relaxed),
            })
            .collect()
    }
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme() && a.host_str() == b.host_str() && a.port_or_known_default() == b.port_or_known_default()
}

// ---------------------------------------------------------------------------------------
// Choosing

/// A quality a stream comes in, for the user to choose from.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Quality {
    pub bandwidth: u64,
    pub resolution: Option<(u32, u32)>,
    pub codecs: Option<String>,
    /// Its sound is a playlist of its own (joined with ffmpeg, if installed).
    pub separate_audio: bool,
}

/// What to download of a stream: quality `quality` of [`StreamInfo::qualities`] (None:
/// the best), with its sound in `language` if it has a track in it (else the default).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Choice<'a> {
    pub quality: Option<usize>,
    pub language: Option<&'a str>,
}

/// A sound track kept apart from the video, in a language of its own.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AudioTrack {
    /// As the playlist or manifest gives it (`en`, `pt-BR`).
    pub language: String,
    /// What the playlist or manifest calls it, if anything ("English (commentary)").
    pub name: Option<String>,
    /// The one taken when none is chosen.
    pub default: bool,
}

/// What a stream's playlist offers.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct StreamInfo {
    /// In the master playlist's order (empty for a playlist of one quality).
    pub qualities: Vec<Quality>,
    /// The index taken when none is picked.
    pub best: Option<usize>,
    /// Seconds, of the quality taken when none is picked.
    pub duration: f64,
    pub segments: usize,
    /// The segments are encrypted (with a plain key, which dm can undo).
    pub encrypted: bool,
    /// ffmpeg is installed, to join sound kept apart from the video.
    pub ffmpeg: bool,
    /// The sound tracks to choose from by language (of the quality taken when none is
    /// picked), if the sound is kept apart and they say their language.
    pub audio_tracks: Vec<AudioTrack>,
}

/// Read a stream's playlists without downloading it: its qualities, and whether dm can
/// download it at all (a live or protected stream is an error here, as it would be).
pub async fn inspect(url: &str, links: &[Link], opts: Options) -> Result<StreamInfo, Error> {
    let url = Url::parse(url).map_err(|_| bad("not a web address"))?;
    let f = Fetcher::new(&url, links, opts)?;
    let (top, _) = f.playlist(&url).await?;
    inspect_from(&f, top).await
}

pub(crate) async fn inspect_from(f: &Fetcher, top: Playlist) -> Result<StreamInfo, Error> {
    let (qualities, best, media, audio_tracks) = match top {
        Playlist::Media(m) => (Vec::new(), None, m, Vec::new()),
        Playlist::Master(m) => {
            let best = m.best();
            let media = match f.playlist(&m.variants[best].uri).await? {
                (Playlist::Media(media), _) => media,
                _ => return Err(bad("a quality's playlist is another master playlist")),
            };
            let q = m
                .variants
                .iter()
                .enumerate()
                .map(|(i, v)| Quality {
                    bandwidth: v.bandwidth,
                    resolution: v.resolution,
                    codecs: v.codecs.clone(),
                    separate_audio: m.audio_for(i, None).is_some(),
                })
                .collect();
            (q, Some(best), media, m.languages_of(best))
        }
    };
    if !media.ended {
        return Err(live());
    }
    Ok(StreamInfo {
        qualities,
        best,
        duration: media.segments.iter().map(|s| s.duration).sum(),
        segments: media.segments.len(),
        encrypted: media.segments.iter().any(|s| s.key.is_some()),
        ffmpeg: has_ffmpeg().await,
        audio_tracks,
    })
}

pub(crate) fn live() -> Error {
    Error::Unsupported("this is a live stream (its playlist has no end yet); dm downloads only finished videos".into())
}

/// Whether a content type is an HLS playlist's (`application/vnd.apple.mpegurl`,
/// `application/x-mpegURL`, `audio/mpegurl`…).
pub fn is_playlist_mime(mime: &str) -> bool {
    mime.to_ascii_lowercase().contains("mpegurl")
}

/// Whether `url` looks like an HLS playlist (its path ends in `.m3u8`).
pub fn is_playlist_url(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| {
        let p = u.path().to_ascii_lowercase();
        p.ends_with(".m3u8") || p.ends_with(".m3u")
    })
}

// ---------------------------------------------------------------------------------------
// Downloading

/// Where an unfinished download of `out` keeps its segments.
pub fn parts_dir(out: &Path) -> PathBuf {
    let mut s = out.as_os_str().to_owned();
    s.push(".dm-hls");
    PathBuf::from(s)
}

/// One thing to fetch: a segment, or an initialization section.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Piece {
    pub uri: Url,
    pub range: Option<Range>,
    pub key: Option<Key>,
    /// A segment's media sequence number (an HLS key's IV when it gives none).
    pub seq: u64,
}

/// A track (the video, or sound kept apart): what is joined, in order (an
/// initialization section appears again wherever it is needed again).
pub(crate) struct TrackPlan {
    pub pieces: Vec<Piece>,
    /// The joined file's extension.
    pub ext: &'static str,
}

struct Item {
    piece: Piece,
    file: PathBuf,
}

/// A track's pieces as items, each fetched once however often it is joined.
struct Track {
    order: Vec<usize>,
    ext: &'static str,
}

fn add_track(items: &mut Vec<Item>, seen: &mut HashMap<Piece, usize>, dir: &Path, plan: TrackPlan) -> Track {
    let mut order = Vec::new();
    for p in plan.pieces {
        let i = *seen.entry(p.clone()).or_insert_with(|| {
            let i = items.len();
            items.push(Item { piece: p, file: dir.join(format!("{i}.seg")) });
            i
        });
        order.push(i);
    }
    Track { order, ext: plan.ext }
}

/// An HLS playlist's segments, with each initialization section before the segments
/// that use it.
fn plan(media: &Media, audio: bool) -> TrackPlan {
    let mut pieces = Vec::new();
    let mut last_map = None;
    for s in &media.segments {
        if s.map != last_map {
            if let Some(m) = &s.map {
                pieces.push(Piece { uri: m.uri.clone(), range: m.range, key: m.key.clone(), seq: 0 });
            }
            last_map = s.map.clone();
        }
        pieces.push(Piece { uri: s.uri.clone(), range: s.range, key: s.key.clone(), seq: s.seq });
    }
    let fmp4 = media.segments[0].map.is_some();
    let seg_ext = media.segments[0].uri.path().rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    let ext = match (fmp4, audio, seg_ext.as_str()) {
        (true, false, _) => "mp4",
        (true, true, _) => "m4a",
        (false, _, "aac") => "aac",
        (false, _, "mp3") => "mp3",
        (false, _, "ac3") => "ac3",
        (false, _, "ec3") => "ec3",
        _ => "ts",
    };
    TrackPlan { pieces, ext }
}

/// The extension of a video joined with its sound: WebM stays WebM, MP4 and MPEG-TS
/// make MP4, anything else Matroska (which takes any codec).
fn muxed_ext(video: &str, audio: &str) -> &'static str {
    let mp4ish = |e: &str| ["mp4", "m4a", "ts", "aac", "mp3", "ac3", "ec3"].contains(&e);
    match (video, audio) {
        ("webm", "webm") => "webm",
        (v, a) if mp4ish(v) && mp4ish(a) => "mp4",
        _ => "mkv",
    }
}

/// `out` with `ext`: an extension a stream's file could have (or the playlist's) is
/// replaced, any other kept, as part of the name.
fn with_ext(out: &Path, ext: &str, suffix: &str) -> PathBuf {
    let replace = out
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| ["m3u8", "m3u", "mpd", "ts", "mp4", "m4a", "m4v", "aac", "mp3", "ac3", "ec3"].contains(&e.to_ascii_lowercase().as_str()));
    let stem = if replace { out.with_extension("") } else { out.to_path_buf() };
    let mut s = stem.into_os_string();
    s.push(format!("{suffix}.{ext}"));
    PathBuf::from(s)
}

/// Download the stream at `url` (an `.m3u8` playlist) into a file named after `out`,
/// its extension set by what the stream holds; [`Summary::path`] says where it went.
/// `quality`: an index into the master playlist's qualities ([`inspect`]), or None for
/// the highest bandwidth. Uses `opts`' networks, connections per network, retries, data
/// caps, speed limits, headers and progress; not its mirrors, chunk size or checksum.
pub async fn download(url: &str, out: &Path, links: &[Link], opts: Options, quality: Option<usize>) -> Result<Summary, Error> {
    let started = Instant::now();
    let url = Url::parse(url).map_err(|_| bad("not a web address"))?;
    let f = Arc::new(Fetcher::new(&url, links, opts)?);
    let (top, _) = f.playlist(&url).await?;
    let ttfb = started.elapsed();
    download_from(f, top, out, Choice { quality, language: None }, started, ttfb).await
}

pub(crate) async fn download_from(
    f: Arc<Fetcher>,
    top: Playlist,
    out: &Path,
    choice: Choice<'_>,
    started: Instant,
    ttfb: Duration,
) -> Result<Summary, Error> {
    let Choice { quality, language } = choice;
    // The quality's segments, and its sound if that is apart.
    let (video, audio) = match top {
        Playlist::Media(m) => (m, None),
        Playlist::Master(m) => {
            let i = quality.unwrap_or_else(|| m.best());
            let v = m.variants.get(i).ok_or_else(|| bad(format!("the stream has no quality {i}")))?;
            let media = |p| match p {
                (Playlist::Media(media), _) => Ok(media),
                _ => Err(bad("a quality's playlist is another master playlist")),
            };
            let video = media(f.playlist(&v.uri).await?)?;
            let audio = match m.audio_for(i, language) {
                Some(a) => Some(media(f.playlist(a).await?)?),
                None => None,
            };
            (video, audio)
        }
    };
    if !video.ended || audio.as_ref().is_some_and(|a| !a.ended) {
        return Err(live());
    }
    fetch_and_join(f, out, vec![(plan(&video, false), audio.as_ref().map(|a| plan(a, true)))], started, ttfb).await
}

/// Fetch a stream's tracks over the networks into [`parts_dir`]`(out)` (keeping what an
/// earlier run fetched) and join them into the finished file(s).
/// Fetch the pieces of `parts` and join them into one file. A part is a video track (or
/// sound alone) and the sound kept apart from it, if any. A stream of one part is joined
/// by appending its pieces (and its sound then joined with ffmpeg, if installed, else
/// kept beside it). Several parts (a DASH manifest's periods) need ffmpeg: each part is
/// joined into a file of its own, then those are joined, as each starts afresh (its own
/// initialization, timestamps from zero) and appending them makes a broken file.
pub(crate) async fn fetch_and_join(
    f: Arc<Fetcher>,
    out: &Path,
    parts: Vec<(TrackPlan, Option<TrackPlan>)>,
    started: Instant,
    ttfb: Duration,
) -> Result<Summary, Error> {
    if parts.is_empty() {
        return Err(bad("the stream has nothing to fetch"));
    }
    let several = parts.len() > 1;
    if several && !has_ffmpeg().await {
        return Err(Error::Unsupported(needs_ffmpeg(parts.len())));
    }
    let progress = f.opts.progress.clone();
    let interval = f.opts.progress_interval.max(Duration::from_millis(50));
    let (overwrite, max_retries, retry_delay, conns) =
        (f.opts.overwrite, f.opts.max_retries, f.opts.retry_delay, f.opts.connections_per_link.max(1));

    // Where the segments wait, and what was already fetched before.
    let dir = parts_dir(out);
    let (mut items, mut seen) = (Vec::new(), HashMap::new());
    let mut tracks: Vec<(Track, Option<Track>)> = parts
        .into_iter()
        .map(|(v, a)| (add_track(&mut items, &mut seen, &dir, v), a.map(|a| add_track(&mut items, &mut seen, &dir, a))))
        .collect();
    let rest = tracks.split_off(1);
    let (vt, at) = tracks.pop().expect("one part");
    let ffmpeg = several || (at.is_some() && has_ffmpeg().await);
    let joined = at.as_ref().map_or(vt.ext, |a| muxed_ext(vt.ext, a.ext));
    let finals: Vec<PathBuf> = match &at {
        _ if several => vec![with_ext(out, joined, "")],
        None => vec![with_ext(out, vt.ext, "")],
        Some(_) if ffmpeg => vec![with_ext(out, joined, "")],
        Some(a) => vec![with_ext(out, vt.ext, ""), with_ext(out, a.ext, ".audio")],
    };
    if let Some(p) = finals.iter().find(|p| !overwrite && p.exists()) {
        return Err(Error::Exists(p.clone()));
    }
    let manifest = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        for it in &items {
            // Not the query: signed addresses change from one visit to the next.
            let p = &it.piece;
            h.update(format!("{}{}|{:?}|{}\n", p.uri.host_str().unwrap_or(""), p.uri.path(), p.range, p.seq));
        }
        hex::encode(h.finalize())
    };
    let mf = dir.join("manifest");
    if std::fs::read_to_string(&mf).ok().as_deref() != Some(manifest.as_str()) {
        // Another stream (or quality) was here: start over.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(&mf, &manifest)?;
    }
    let mut queue = VecDeque::new();
    let mut resumed = 0u64;
    for (i, it) in items.iter().enumerate() {
        match std::fs::metadata(&it.file) {
            Ok(m) => resumed += m.len(),
            Err(_) => queue.push_back(i),
        }
    }
    let total_items = items.len() as u64;
    let w = Arc::new(Work {
        items,
        left: AtomicUsize::new(queue.len()),
        queue: Mutex::new(queue),
        fatal: Mutex::new(None),
        done: AtomicU64::new(0),
    });
    w.done.store(total_items - w.left.load(Relaxed) as u64, Relaxed);
    f.done_bytes.store(resumed, Relaxed);

    // Progress, every `interval`.
    let reporter = progress.map(|cb| {
        let (f, w) = (f.clone(), w.clone());
        tokio::spawn(async move {
            let mut last: Vec<u64> = f.nets.iter().map(|n| n.bytes.load(Relaxed)).collect();
            let mut bps = vec![0.0f64; f.nets.len()];
            let mut t = Instant::now();
            loop {
                tokio::time::sleep(interval).await;
                let dt = t.elapsed().as_secs_f64().max(1e-3);
                t = Instant::now();
                for (i, n) in f.nets.iter().enumerate() {
                    let b = n.bytes.load(Relaxed);
                    let now = (b - last[i]) as f64 * 8.0 / dt;
                    bps[i] = if bps[i] == 0.0 { now } else { 0.5 * bps[i] + 0.5 * now };
                    last[i] = b;
                }
                cb(&Progress {
                    total: None,
                    done_bytes: f.done_bytes.load(Relaxed),
                    ranged: false,
                    links: f.links(&bps),
                    parts: Some((w.done.load(Relaxed), total_items)),
                });
            }
        })
    });

    let mut workers = Vec::new();
    for ni in f.usable() {
        for _ in 0..conns {
            workers.push(tokio::spawn(worker(f.clone(), w.clone(), ni, max_retries, retry_delay)));
        }
    }
    for t in workers {
        let _ = t.await;
    }
    if let Some(r) = reporter {
        r.abort();
    }
    if let Some(e) = w.fatal.lock().unwrap().take() {
        return Err(e);
    }
    if w.left.load(Relaxed) > 0 {
        return Err(Error::AllLinksFailed(f.disabled_reasons()));
    }

    // Join the segments, in order.
    let files = |t: &Track| t.order.iter().map(|&i| w.items[i].file.clone()).collect::<Vec<_>>();
    let vfiles = files(&vt);
    let afiles = at.as_ref().map(files);
    // Every part: its video (or sound alone), its sound apart, and their extensions.
    type Joinable = (Vec<PathBuf>, &'static str, Option<(Vec<PathBuf>, &'static str)>);
    let all: Vec<Joinable> = std::iter::once((vfiles.clone(), vt.ext, at.as_ref().map(|a| (files(a), a.ext))))
        .chain(rest.iter().map(|(v, a)| (files(v), v.ext, a.as_ref().map(|a| (files(a), a.ext)))))
        .collect();
    let (path, also, note) = {
        let (finals, dir) = (finals.clone(), dir.clone());
        let audio_ext = at.as_ref().map(|a| a.ext);
        tokio::task::spawn_blocking(move || -> Result<(PathBuf, Vec<PathBuf>, Option<String>), Error> {
            if several {
                // Each part into a file of its own, then those joined.
                let mut joined = Vec::new();
                for (k, (v, vext, a)) in all.iter().enumerate() {
                    let vf = dir.join(format!("part{k}.v.{vext}"));
                    concat(v, &vf, true)?;
                    let file = match a {
                        None => vf,
                        Some((a, aext)) => {
                            let af = dir.join(format!("part{k}.a.{aext}"));
                            concat(a, &af, true)?;
                            let to = dir.join(format!("part{k}.{}", muxed_ext(vext, aext)));
                            mux(&vf, &af, &to).map_err(|why| join_failed(format!("part {} and its sound: {why}", k + 1)))?;
                            to
                        }
                    };
                    joined.push(file);
                }
                join_parts(&dir, &joined, &finals[0]).map_err(join_failed)?;
                return Ok((finals[0].clone(), vec![], None));
            }
            match afiles {
                None => {
                    concat(&vfiles, &finals[0], overwrite)?;
                    Ok((finals[0].clone(), vec![], None))
                }
                Some(afiles) if ffmpeg => {
                    let v = dir.join(format!("video.{}", vt.ext));
                    let a = dir.join(format!("audio.{}", audio_ext.unwrap_or("m4a")));
                    concat(&vfiles, &v, true)?;
                    concat(&afiles, &a, true)?;
                    match mux(&v, &a, &finals[0]) {
                        Ok(()) => Ok((finals[0].clone(), vec![], None)),
                        Err(why) => {
                            // Kept as two files rather than lost.
                            let vf = with_ext(&finals[0], vt.ext, "");
                            let af = with_ext(&finals[0], audio_ext.unwrap_or("m4a"), ".audio");
                            move_into(&v, &vf, overwrite)?;
                            move_into(&a, &af, overwrite)?;
                            Ok((vf, vec![af], Some(format!("ffmpeg couldn't join the video and its sound ({why}): they are two files"))))
                        }
                    }
                }
                Some(afiles) => {
                    concat(&vfiles, &finals[0], overwrite)?;
                    concat(&afiles, &finals[1], overwrite)?;
                    Ok((
                        finals[0].clone(),
                        vec![finals[1].clone()],
                        Some("The video's sound is a separate file: install ffmpeg for dm to join them".into()),
                    ))
                }
            }
        })
        .await
        .map_err(|e| Error::Io(std::io::Error::other(e.to_string())))??
    };
    let _ = std::fs::remove_dir_all(&dir);
    let bytes = std::fs::metadata(&path)?.len() + also.iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum::<u64>();
    Ok(Summary {
        path,
        bytes,
        resumed_bytes: resumed.min(bytes),
        elapsed: started.elapsed(),
        ttfb,
        ranged: false,
        links: f.links(&[]),
        also,
        note,
    })
}

struct Work {
    items: Vec<Item>,
    queue: Mutex<VecDeque<usize>>,
    /// Items not yet saved (queued or being fetched).
    left: AtomicUsize,
    /// Items saved, this run or before.
    done: AtomicU64,
    fatal: Mutex<Option<Error>>,
}

/// One connection on network `ni`: takes items off the queue until there are none.
async fn worker(f: Arc<Fetcher>, w: Arc<Work>, ni: usize, max_retries: u32, retry_delay: Duration) {
    let net = &f.nets[ni];
    loop {
        if w.fatal.lock().unwrap().is_some() || net.disabled.lock().unwrap().is_some() {
            return;
        }
        let next = w.queue.lock().unwrap().pop_front();
        let Some(i) = next else {
            if w.left.load(Acquire) == 0 {
                return;
            }
            // The last ones are being fetched elsewhere; one may fail and come back.
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        match fetch_item(&f, &w.items[i], ni).await {
            Ok(()) => {
                net.fails.store(0, Relaxed);
                w.done.fetch_add(1, Relaxed);
                w.left.fetch_sub(1, AcqRel);
            }
            Err(Fail::Capped) => {
                w.queue.lock().unwrap().push_front(i);
                f.disable(ni, DATA_CAP_REACHED.into());
                return;
            }
            Err(Fail::Fatal(e)) => {
                w.fatal.lock().unwrap().get_or_insert(e);
                w.queue.lock().unwrap().push_front(i);
                return;
            }
            Err(Fail::Again(why)) => {
                w.queue.lock().unwrap().push_front(i);
                let n = net.fails.fetch_add(1, AcqRel) + 1;
                if n > max_retries {
                    f.disable(ni, why);
                    return;
                }
                tokio::time::sleep(retry_delay * n).await;
            }
        }
    }
}

async fn fetch_item(f: &Fetcher, it: &Item, ni: usize) -> Result<(), Fail> {
    let p = &it.piece;
    let (mut data, _) = f.get(ni, &p.uri, p.range, usize::MAX, true).await?;
    if let Some(k) = &p.key {
        let key = f.key(ni, &k.uri).await?;
        decrypt(&mut data, &key, &k.iv.unwrap_or_else(|| sequence_iv(p.seq))).map_err(Fail::Fatal)?;
    }
    // Whole or not at all: a file there is a finished item.
    let mut tmp = it.file.clone().into_os_string();
    tmp.push(".part");
    let io = |e: std::io::Error| Fail::Fatal(Error::Io(e));
    tokio::fs::write(&tmp, &data).await.map_err(io)?;
    tokio::fs::rename(&tmp, &it.file).await.map_err(io)?;
    Ok(())
}

fn concat(files: &[PathBuf], to: &Path, overwrite: bool) -> Result<(), Error> {
    use std::io::Write;
    let mut tmp = to.as_os_str().to_owned();
    tmp.push(".dm-join");
    let tmp = PathBuf::from(tmp);
    {
        let mut o = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
        for p in files {
            std::io::copy(&mut std::fs::File::open(p)?, &mut o)?;
        }
        o.flush()?;
    }
    move_into(&tmp, to, overwrite)
}

fn move_into(from: &Path, to: &Path, overwrite: bool) -> Result<(), Error> {
    if to.exists() {
        if !overwrite {
            let _ = std::fs::remove_file(from);
            return Err(Error::Exists(to.to_path_buf()));
        }
        std::fs::remove_file(to)?;
    }
    std::fs::rename(from, to)?;
    Ok(())
}

/// Tests run as if ffmpeg had another name (one that isn't installed, say).
#[cfg(test)]
pub(crate) static FFMPEG: Mutex<&str> = Mutex::new("ffmpeg");

fn ffmpeg_cmd() -> std::process::Command {
    #[cfg(test)]
    let name = *FFMPEG.lock().unwrap();
    #[cfg(not(test))]
    let name = "ffmpeg";
    #[allow(unused_mut)]
    let mut c = std::process::Command::new(name);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // No console window flashing up.
        c.creation_flags(0x0800_0000);
    }
    c.stdin(std::process::Stdio::null());
    c
}

/// ffmpeg is installed (on the PATH).
pub async fn has_ffmpeg() -> bool {
    tokio::task::spawn_blocking(|| {
        ffmpeg_cmd().arg("-version").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success())
    })
    .await
    .unwrap_or(false)
}

/// Why a stream of `parts` parts can't be had without ffmpeg.
pub(crate) fn needs_ffmpeg(parts: usize) -> String {
    format!("the stream is made of {parts} parts (such as ads or chapters): install ffmpeg for dm to join them into one file")
}

fn join_failed(why: String) -> Error {
    Error::Io(std::io::Error::other(format!("ffmpeg couldn't join the stream's parts ({why})")))
}

/// Join whole media files, one after another, into `to` with ffmpeg (its concat
/// demuxer, streams copied): their timestamps follow on. The files are in `dir`, where
/// the list goes.
fn join_parts(dir: &Path, files: &[PathBuf], to: &Path) -> Result<(), String> {
    let list = dir.join("parts.txt");
    let names: Vec<String> = files
        .iter()
        .map(|f| f.strip_prefix(dir).ok().and_then(|n| n.to_str()).map(|n| format!("file '{}'\n", n.replace('\'', "'\\''"))))
        .collect::<Option<_>>()
        .ok_or("a part outside the stream's folder")?;
    std::fs::write(&list, names.concat()).map_err(|e| e.to_string())?;
    let mut tmp = to.as_os_str().to_owned();
    tmp.push(format!(".dm-join.{}", to.extension().and_then(|e| e.to_str()).unwrap_or("mp4")));
    let tmp = PathBuf::from(tmp);
    let out = ffmpeg_cmd()
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i"])
        .arg(&list)
        .args(["-map", "0", "-c", "copy"])
        .arg(&tmp)
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&tmp);
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(err.lines().last().unwrap_or("it failed").trim().to_string());
    }
    let _ = std::fs::remove_file(to);
    std::fs::rename(&tmp, to).map_err(|e| e.to_string())
}

/// Join a video and its separate sound into `to` (`.mp4`, `.webm` or `.mkv`), copying the streams as
/// they are (nothing is re-encoded).
fn mux(video: &Path, audio: &Path, to: &Path) -> Result<(), String> {
    let mut tmp = to.as_os_str().to_owned();
    // ffmpeg picks the container by the extension.
    tmp.push(format!(".dm-join.{}", to.extension().and_then(|e| e.to_str()).unwrap_or("mp4")));
    let tmp = PathBuf::from(tmp);
    let out = ffmpeg_cmd()
        .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(video)
        .arg("-i")
        .arg(audio)
        .args(["-map", "0:v:0", "-map", "1:a:0", "-c", "copy"])
        .arg(&tmp)
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&tmp);
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(err.lines().last().unwrap_or("it failed").trim().to_string());
    }
    let _ = std::fs::remove_file(to);
    std::fs::rename(&tmp, to).map_err(|e| e.to_string())
}

#[cfg(test)]
#[path = "hls_tests.rs"]
pub(crate) mod tests;
