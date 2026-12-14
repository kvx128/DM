//! DASH: video and sound a page plays from an MPD manifest (`.mpd`) of segments, kept
//! as separate tracks per quality. dm picks a video quality (the highest bandwidth
//! unless one is chosen) and the best sound, fetches both tracks' segments over every
//! network through [`crate::hls::fetch_and_join`] (the same caps, limits, retries and
//! resume as HLS), and joins each track; video and sound are then joined with ffmpeg
//! if it is installed, else kept as two files.
//!
//! Segments may be addressed by a SegmentTemplate (`$Number$` with a segment duration,
//! or `$Time$`/`$Number$` with a SegmentTimeline), a SegmentList, or a SegmentBase (one
//! file per quality, whose `sidx` index gives the segments' byte ranges); a quality
//! with none of them is one file. A manifest of several periods (ads or chapters
//! stitched together) is fetched period by period, each in the quality and sound
//! language that matches the one taken from the first, and the periods are joined with
//! ffmpeg (without it they are refused: appended they don't play). Refused, with a
//! reason: live manifests (`type="dynamic"`), periods given by a link (`xlink:href`),
//! and protected qualities (ContentProtection).

use crate::engine::{Error, Options, Summary};
use crate::hls::{bad, drm, fetch_and_join, Fail, Fetcher, Piece, Quality, Range, StreamInfo, TrackPlan};
use crate::links::Link;
use reqwest::Url;
use roxmltree::Node;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The most segments one track may have.
const MAX_SEGMENTS: u64 = 200_000;

/// A quality of one track, as the manifest gives it.
#[derive(Debug, Clone, PartialEq)]
pub struct Rep {
    pub id: String,
    pub bandwidth: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub codecs: Option<String>,
    /// `video/mp4`, `audio/webm`…
    pub mime: String,
    pub protected: bool,
    pub segments: Segments,
}

/// How a quality's segments are found.
#[derive(Debug, Clone, PartialEq)]
pub enum Segments {
    /// The initialization section, then the segments, in order.
    Listed { init: Option<(Url, Option<Range>)>, media: Vec<(Url, Option<Range>)> },
    /// One file; its `sidx` box, at `index`, lists the segments.
    Indexed { url: Url, index: Range },
    /// One file, fetched whole.
    Whole(Url),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Manifest {
    pub video: Vec<Rep>,
    /// The sound qualities of the first sound track (adaptation set).
    pub audio: Vec<Rep>,
    /// Every sound track (the first is `audio`): other languages, or commentary.
    pub audio_sets: Vec<AudioSet>,
    /// Seconds (of every period).
    pub duration: Option<f64>,
    /// The periods after the first, each as a manifest of its own (with no `rest`). The
    /// qualities and sound tracks offered are the first period's.
    pub rest: Vec<Manifest>,
}

/// A sound track: an adaptation set of sound, in its qualities.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AudioSet {
    /// Its `lang` (`en`, `pt-BR`).
    pub language: Option<String>,
    /// Its `Label`, if any.
    pub label: Option<String>,
    pub reps: Vec<Rep>,
}

impl Manifest {
    fn best(reps: &[Rep]) -> Option<usize> {
        (0..reps.len()).max_by_key(|&i| (reps[i].bandwidth, std::cmp::Reverse(i)))
    }

    /// The sound qualities to take with the video: the track in `language` if there is
    /// one, else the first.
    fn audio_in(&self, language: Option<&str>) -> &[Rep] {
        language
            .and_then(|l| crate::hls::pick_language(&self.audio_sets, |s| s.language.as_deref(), l))
            .map_or(&self.audio, |i| &self.audio_sets[i].reps)
    }

    /// The sound tracks to choose from (when there is video), one per language.
    fn languages(&self) -> Vec<crate::hls::AudioTrack> {
        let mut out: Vec<crate::hls::AudioTrack> = Vec::new();
        if self.video.is_empty() {
            return out;
        }
        for (k, s) in self.audio_sets.iter().enumerate() {
            let Some(l) = s.language.as_deref().map(str::trim).filter(|l| !l.is_empty()) else { continue };
            if out.iter().any(|t| t.language.eq_ignore_ascii_case(l)) {
                continue;
            }
            out.push(crate::hls::AudioTrack { language: l.to_string(), name: s.label.clone(), default: k == 0 });
        }
        out
    }
}

/// An MPD manifest, by its look.
pub fn looks_like(text: &str) -> bool {
    let t = text.trim_start_matches('\u{feff}').trim_start();
    t.starts_with('<') && t.contains("<MPD")
}

fn live() -> Error {
    Error::Unsupported("this is a live stream (its manifest is dynamic); dm downloads only finished videos".into())
}

/// `PnDTnHnMn.nS` (ISO 8601) in seconds. Years and months aren't used for media.
pub fn parse_duration(s: &str) -> Option<f64> {
    let s = s.trim().strip_prefix('P')?;
    let (date, time) = s.split_once('T').unwrap_or((s, ""));
    let mut secs = 0.0;
    let mut num = String::new();
    for c in date.chars() {
        match c {
            'D' => secs += num.parse::<f64>().ok()? * 86400.0,
            '0'..='9' | '.' => {
                num.push(c);
                continue;
            }
            _ => return None,
        }
        num.clear();
    }
    if !num.is_empty() {
        return None;
    }
    for c in time.chars() {
        let unit = match c {
            'H' => 3600.0,
            'M' => 60.0,
            'S' => 1.0,
            '0'..='9' | '.' => {
                num.push(c);
                continue;
            }
            _ => return None,
        };
        secs += num.parse::<f64>().ok()? * unit;
        num.clear();
    }
    num.is_empty().then_some(secs)
}

fn child<'a, 'i>(n: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    n.children().find(|c| c.is_element() && c.tag_name().name() == name)
}

fn children<'a, 'i>(n: Node<'a, 'i>, name: &'a str) -> impl Iterator<Item = Node<'a, 'i>> + 'a {
    n.children().filter(move |c| c.is_element() && c.tag_name().name() == name)
}

/// `a-b` (inclusive), as in `mediaRange`.
fn byte_range(v: &str) -> Result<Range, Error> {
    let err = || bad(format!("bad byte range {v:?} in the manifest"));
    let (a, b) = v.trim().split_once('-').ok_or_else(err)?;
    let (a, b) = (a.trim().parse::<u64>().map_err(|_| err())?, b.trim().parse::<u64>().map_err(|_| err())?);
    if b < a {
        return Err(err());
    }
    Ok(Range { offset: a, len: b - a + 1 })
}

/// A URL template's `$RepresentationID$`, `$Bandwidth$`, `$Number$` and `$Time$`
/// (each with an optional `%0Nd` width), and `$$`.
pub fn expand(template: &str, id: &str, bandwidth: u64, number: u64, time: u64) -> Result<String, Error> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let j = after.find('$').ok_or_else(|| bad(format!("unclosed $ in the template {template:?}")))?;
        let token = &after[..j];
        rest = &after[j + 1..];
        if token.is_empty() {
            out.push('$');
            continue;
        }
        let (name, fmt) = token.split_once('%').unwrap_or((token, ""));
        let value = match name {
            "RepresentationID" => {
                out.push_str(id);
                continue;
            }
            "Bandwidth" => bandwidth,
            "Number" => number,
            "Time" => time,
            _ => return Err(bad(format!("unknown ${name}$ in the template {template:?}"))),
        };
        let width = match fmt {
            "" => 0,
            f => f
                .strip_prefix('0')
                .and_then(|f| f.strip_suffix('d'))
                .and_then(|w| w.parse::<usize>().ok())
                .ok_or_else(|| bad(format!("bad format %{fmt} in the template {template:?}")))?,
        };
        out.push_str(&format!("{value:0width$}"));
    }
    out.push_str(rest);
    Ok(out)
}

/// An attribute from the innermost of several elements (a Representation's
/// SegmentTemplate, then its AdaptationSet's, then its Period's) that has it.
fn inherited<'a>(levels: &[Option<Node<'a, '_>>], name: &str) -> Option<&'a str> {
    levels.iter().flatten().find_map(|n| n.attribute(name))
}

fn base_of(n: Node, base: &Url) -> Result<Url, Error> {
    match child(n, "BaseURL").and_then(|b| b.text()) {
        Some(t) => base.join(t.trim()).map_err(|_| bad(format!("bad BaseURL {t:?} in the manifest"))),
        None => Ok(base.clone()),
    }
}

fn join(base: &Url, u: &str) -> Result<Url, Error> {
    base.join(u.trim()).map_err(|_| bad(format!("bad address in the manifest: {u:?}")))
}

/// Read a manifest; addresses are relative to `base`, where it came from (after
/// redirects).
pub fn parse(text: &str, base: &Url) -> Result<Manifest, Error> {
    let doc = roxmltree::Document::parse(text).map_err(|e| bad(format!("the manifest isn't valid XML: {e}")))?;
    let mpd = doc.root_element();
    if mpd.tag_name().name() != "MPD" {
        return Err(bad("not a DASH manifest (no MPD element)"));
    }
    if mpd.attribute("type") == Some("dynamic") {
        return Err(live());
    }
    let periods: Vec<Node> = children(mpd, "Period").collect();
    if periods.is_empty() {
        return Err(bad("the manifest has no period"));
    }
    if periods.iter().any(|p| p.attributes().any(|a| a.name() == "href")) {
        return Err(Error::Unsupported("the manifest's periods are given by links (xlink)".into()));
    }
    let mpd_base = base_of(mpd, base)?;
    let total = mpd.attribute("mediaPresentationDuration").and_then(parse_duration);
    // Each period's start: as given, else where the one before ended.
    let mut starts: Vec<Option<f64>> = Vec::new();
    let mut ends_at: Option<f64> = Some(0.0);
    for p in &periods {
        let start = p.attribute("start").and_then(parse_duration).or(ends_at);
        starts.push(start);
        ends_at = start.zip(p.attribute("duration").and_then(parse_duration)).map(|(s, d)| s + d);
    }
    let mut parts = Vec::new();
    for (k, p) in periods.iter().enumerate() {
        // Its own duration, else until the next one starts, else the manifest's end.
        let next = if k + 1 < periods.len() { starts[k + 1] } else { total };
        let duration = p.attribute("duration").and_then(parse_duration).or_else(|| next.zip(starts[k]).map(|(n, s)| n - s));
        let m = parse_period(*p, &mpd_base, duration)?;
        if m.video.is_empty() && m.audio.is_empty() {
            // An empty period (a placeholder, as some packagers leave) holds nothing to
            // fetch; one that lasts holds something dm can't take.
            if duration.is_some_and(|d| d > 0.5) || periods.len() == 1 {
                return Err(bad(if periods.len() == 1 {
                    "the manifest has no video or sound".to_string()
                } else {
                    format!("part {} of the stream has no video or sound", k + 1)
                }));
            }
            continue;
        }
        parts.push(m);
    }
    let mut parts = parts.into_iter();
    let mut m = parts.next().ok_or_else(|| bad("the manifest has no video or sound"))?;
    m.rest = parts.collect();
    for (k, p) in m.rest.iter().enumerate() {
        if p.video.is_empty() != m.video.is_empty() || p.audio.is_empty() != m.audio.is_empty() {
            return Err(Error::Unsupported(format!(
                "part {} of the stream has {} where the first has {}",
                k + 2,
                what(p),
                what(&m)
            )));
        }
    }
    if !m.rest.is_empty() {
        m.duration = std::iter::once(m.duration).chain(m.rest.iter().map(|p| p.duration)).sum::<Option<f64>>();
    }
    Ok(m)
}

fn what(m: &Manifest) -> &'static str {
    match (m.video.is_empty(), m.audio.is_empty()) {
        (false, false) => "video and sound",
        (false, true) => "video alone",
        _ => "sound alone",
    }
}

/// One period's tracks, as a manifest of its own.
fn parse_period(period: Node, mpd_base: &Url, duration: Option<f64>) -> Result<Manifest, Error> {
    let base = base_of(period, mpd_base)?;
    let mut m = Manifest { duration, ..Default::default() };
    // Every sound track is kept; with none chosen, the first is taken.
    let mut audio_set = None;
    for (set_index, set) in children(period, "AdaptationSet").enumerate() {
        let set_base = base_of(set, &base)?;
        let set_protected = child(set, "ContentProtection").is_some();
        for r in children(set, "Representation") {
            let mime = r.attribute("mimeType").or(set.attribute("mimeType")).unwrap_or("").to_string();
            let kind = set.attribute("contentType").map(String::from).unwrap_or_else(|| mime.split('/').next().unwrap_or("").to_string());
            if kind != "video" && kind != "audio" {
                continue;
            }
            if kind == "audio" && audio_set != Some(set_index) {
                audio_set = Some(set_index);
                m.audio_sets.push(AudioSet {
                    language: set.attribute("lang").map(String::from),
                    label: child(set, "Label").and_then(|l| l.text()).or(set.attribute("label")).map(|l| l.trim().to_string()),
                    reps: Vec::new(),
                });
            }
            let id = r.attribute("id").unwrap_or("").to_string();
            let bandwidth = r.attribute("bandwidth").and_then(|b| b.parse().ok()).unwrap_or(0);
            let rep_base = base_of(r, &set_base)?;
            let levels = [child(r, "SegmentTemplate"), child(set, "SegmentTemplate"), child(period, "SegmentTemplate")];
            let lists = [child(r, "SegmentList"), child(set, "SegmentList"), child(period, "SegmentList")];
            let bases = [child(r, "SegmentBase"), child(set, "SegmentBase"), child(period, "SegmentBase")];
            let segments = if levels.iter().any(Option::is_some) {
                template(&levels, &rep_base, &id, bandwidth, duration)?
            } else if let Some(list) = lists.iter().flatten().next() {
                let init = match child(*list, "Initialization") {
                    Some(i) => Some((
                        i.attribute("sourceURL").map(|u| join(&rep_base, u)).transpose()?.unwrap_or_else(|| rep_base.clone()),
                        i.attribute("range").map(byte_range).transpose()?,
                    )),
                    None => None,
                };
                let media = children(*list, "SegmentURL")
                    .map(|s| {
                        Ok((
                            s.attribute("media").map(|u| join(&rep_base, u)).transpose()?.unwrap_or_else(|| rep_base.clone()),
                            s.attribute("mediaRange").map(byte_range).transpose()?,
                        ))
                    })
                    .collect::<Result<Vec<_>, Error>>()?;
                Segments::Listed { init, media }
            } else if let Some(index) = inherited(&bases, "indexRange") {
                Segments::Indexed { url: rep_base, index: byte_range(index)? }
            } else {
                Segments::Whole(rep_base)
            };
            let rep = Rep {
                id,
                bandwidth,
                width: r.attribute("width").or(set.attribute("width")).and_then(|w| w.parse().ok()),
                height: r.attribute("height").or(set.attribute("height")).and_then(|h| h.parse().ok()),
                codecs: r.attribute("codecs").or(set.attribute("codecs")).map(String::from),
                mime,
                protected: set_protected || child(r, "ContentProtection").is_some(),
                segments,
            };
            if kind == "video" {
                m.video.push(rep);
            } else {
                m.audio_sets.last_mut().expect("its set").reps.push(rep);
            }
        }
    }
    m.audio = m.audio_sets.first().map(|s| s.reps.clone()).unwrap_or_default();
    Ok(m)
}

/// The quality in `reps` (a later period's) that stands for `chosen` (the first's): the
/// one with its id, else the nearest in height, then in bandwidth.
fn matching<'a>(reps: &'a [Rep], chosen: &Rep) -> Option<&'a Rep> {
    reps.iter().find(|r| !chosen.id.is_empty() && r.id == chosen.id).or_else(|| {
        reps.iter().min_by_key(|r| {
            let h = |r: &Rep| r.height.unwrap_or(0) as i64;
            ((h(r) - h(chosen)).abs(), (r.bandwidth as i64 - chosen.bandwidth as i64).abs())
        })
    })
}

/// A SegmentTemplate's segments.
fn template(levels: &[Option<Node>], base: &Url, id: &str, bandwidth: u64, duration: Option<f64>) -> Result<Segments, Error> {
    let num = |name: &str, default: u64| -> Result<u64, Error> {
        match inherited(levels, name) {
            Some(v) => v.trim().parse().map_err(|_| bad(format!("bad {name} {v:?} in the manifest"))),
            None => Ok(default),
        }
    };
    let timescale = num("timescale", 1)?.max(1);
    let start = num("startNumber", 1)?;
    let offset = num("presentationTimeOffset", 0)?;
    let media = inherited(levels, "media").ok_or_else(|| bad("a SegmentTemplate without a media address"))?;
    let init = inherited(levels, "initialization")
        .map(|t| expand(t, id, bandwidth, start, 0).and_then(|u| join(base, &u)))
        .transpose()?
        .map(|u| (u, None));
    // The period's end, in the template's time units.
    let end = duration.map(|d| offset + (d * timescale as f64).round() as u64);
    let mut out = Vec::new();
    let mut push = |number: u64, time: u64| -> Result<(), Error> {
        if out.len() as u64 >= MAX_SEGMENTS {
            return Err(bad("the manifest lists too many segments"));
        }
        out.push((join(base, &expand(media, id, bandwidth, number, time)?)?, None));
        Ok(())
    };
    if let Some(timeline) = levels.iter().flatten().find_map(|n| child(*n, "SegmentTimeline")) {
        let ss: Vec<Node> = children(timeline, "S").collect();
        let (mut t, mut number) = (offset, start);
        for (k, s) in ss.iter().enumerate() {
            let get = |a: &str| s.attribute(a).map(|v| v.trim().parse::<i64>().map_err(|_| bad(format!("bad S@{a} {v:?}"))));
            if let Some(st) = get("t").transpose()? {
                t = st.max(0) as u64;
            }
            let d = get("d").transpose()?.filter(|&d| d > 0).ok_or_else(|| bad("a timeline entry without a duration"))? as u64;
            let r = get("r").transpose()?.unwrap_or(0);
            let count = if r >= 0 {
                r as u64 + 1
            } else {
                // Until the next entry's time, or the period's end.
                let until = match ss.get(k + 1).and_then(|n| n.attribute("t")) {
                    Some(nt) => nt.trim().parse::<u64>().map_err(|_| bad("bad S@t"))?,
                    None => end.ok_or_else(|| bad("a repeating timeline entry, and no duration to end it"))?,
                };
                until.saturating_sub(t).div_ceil(d)
            };
            for _ in 0..count {
                push(number, t)?;
                t += d;
                number += 1;
            }
        }
    } else {
        let d = num("duration", 0)?;
        if d == 0 {
            return Err(bad("a SegmentTemplate with neither a duration nor a timeline"));
        }
        let total = end.ok_or_else(|| bad("the manifest doesn't say how long it is"))? - offset;
        let mut count = total.div_ceil(d);
        if let Some(last) = inherited(levels, "endNumber").and_then(|e| e.trim().parse::<u64>().ok()) {
            count = count.min((last + 1).saturating_sub(start));
        }
        for k in 0..count {
            push(start + k, offset + k * d)?;
        }
    }
    Ok(Segments::Listed { init, media: out })
}

/// The media ranges a `sidx` box lists. `data` was read from `at` in the file.
pub fn parse_sidx(data: &[u8], at: u64) -> Result<Vec<Range>, Error> {
    let err = |why: &str| bad(format!("the stream's segment index (sidx) is {why}"));
    let be32 = |b: &[u8], i: usize| b.get(i..i + 4).map(|s| u32::from_be_bytes(s.try_into().unwrap()));
    let be64 = |b: &[u8], i: usize| b.get(i..i + 8).map(|s| u64::from_be_bytes(s.try_into().unwrap()));
    // Find the box (the index range may start with others).
    let mut pos = 0usize;
    let (start, size) = loop {
        let size = be32(data, pos).ok_or_else(|| err("missing"))? as usize;
        let kind = data.get(pos + 4..pos + 8).ok_or_else(|| err("missing"))?;
        if size < 8 {
            return Err(err("damaged"));
        }
        if kind == b"sidx" {
            break (pos, size);
        }
        pos += size;
    };
    let b = data.get(start..start + size).ok_or_else(|| err("cut short"))?;
    // size, type, version and flags, reference ID, timescale; then the earliest
    // presentation time and the first segment's offset (32 bits each in version 0, 64 in
    // version 1); then 16 reserved bits and the count.
    let version = b.get(8).copied().ok_or_else(|| err("cut short"))?;
    let (first_offset, mut i) = if version == 0 {
        (be32(b, 24).ok_or_else(|| err("cut short"))? as u64, 28)
    } else {
        (be64(b, 28).ok_or_else(|| err("cut short"))?, 36)
    };
    let count = b.get(i + 2..i + 4).map(|s| u16::from_be_bytes([s[0], s[1]])).ok_or_else(|| err("cut short"))?;
    i += 4;
    let mut offset = at + start as u64 + size as u64 + first_offset;
    let mut out = Vec::new();
    for _ in 0..count {
        let word = be32(b, i).ok_or_else(|| err("cut short"))?;
        if word & 0x8000_0000 != 0 {
            return Err(Error::Unsupported("the stream's segment index points to further indexes, which dm doesn't read".into()));
        }
        let len = (word & 0x7fff_ffff) as u64;
        out.push(Range { offset, len });
        offset += len;
        i += 12;
    }
    if out.is_empty() {
        return Err(err("empty"));
    }
    Ok(out)
}

fn ext(rep: &Rep, audio: bool) -> &'static str {
    match (rep.mime.contains("webm"), audio) {
        (true, _) => "webm",
        (false, false) => "mp4",
        (false, true) => "m4a",
    }
}

/// A quality's pieces, fetching its segment index first if it has one.
async fn track(f: &Fetcher, rep: &Rep, audio: bool) -> Result<TrackPlan, Error> {
    if rep.protected {
        return Err(drm("ContentProtection"));
    }
    let piece = |uri: &Url, range, seq| Piece { uri: uri.clone(), range, key: None, seq };
    let pieces = match &rep.segments {
        Segments::Listed { init, media } => {
            let mut p: Vec<Piece> = init.iter().map(|(u, r)| piece(u, *r, 0)).collect();
            p.extend(media.iter().enumerate().map(|(i, (u, r))| piece(u, *r, i as u64 + 1)));
            p
        }
        Segments::Indexed { url, index } => {
            let data = get_range(f, url, *index).await?;
            let ranges = parse_sidx(&data, index.offset)?;
            // Everything before the first segment: the file's header, with the index. The
            // segments follow it as in the original file, so the index stays true.
            let init = Range { offset: 0, len: ranges[0].offset };
            std::iter::once(piece(url, Some(init), 0))
                .chain(ranges.iter().enumerate().map(|(i, r)| piece(url, Some(*r), i as u64 + 1)))
                .collect()
        }
        Segments::Whole(url) => vec![piece(url, None, 0)],
    };
    Ok(TrackPlan { pieces, ext: ext(rep, audio) })
}

async fn get_range(f: &Fetcher, url: &Url, range: Range) -> Result<Vec<u8>, Error> {
    let mut last = None;
    for ni in f.usable() {
        match f.get(ni, url, Some(range), 1 << 20, false).await {
            Ok((b, _)) => return Ok(b),
            Err(Fail::Fatal(e)) => return Err(e),
            Err(Fail::Capped) => f.disable(ni, crate::DATA_CAP_REACHED.into()),
            Err(Fail::Again(why)) => last = Some(why),
        }
    }
    Err(Error::Unreachable(last.unwrap_or_else(|| "no network left".into())))
}

pub(crate) fn info(m: &Manifest, ffmpeg: bool) -> StreamInfo {
    let audio = !m.audio.is_empty();
    let reps = if m.video.is_empty() { &m.audio } else { &m.video };
    let best = Manifest::best(reps);
    StreamInfo {
        qualities: reps
            .iter()
            .map(|r| Quality {
                bandwidth: r.bandwidth,
                resolution: r.width.zip(r.height),
                codecs: r.codecs.clone(),
                separate_audio: audio && !m.video.is_empty(),
            })
            .collect(),
        best,
        duration: m.duration.unwrap_or(0.0),
        // Every period's, in the quality that matches.
        segments: best
            .map(|b| {
                let count = |r: &Rep| match &r.segments {
                    Segments::Listed { media, .. } => media.len(),
                    _ => 0,
                };
                count(&reps[b])
                    + m.rest
                        .iter()
                        .filter_map(|p| matching(if m.video.is_empty() { &p.audio } else { &p.video }, &reps[b]))
                        .map(count)
                        .sum::<usize>()
            })
            .unwrap_or(0),
        encrypted: false,
        ffmpeg,
        audio_tracks: m.languages(),
    }
}

pub(crate) async fn inspect_from(text: &str, at: &Url) -> Result<StreamInfo, Error> {
    let m = parse(text, at)?;
    // What a download with no quality chosen would fetch: the best video and the best
    // sound (either may be protected alone).
    let best = |reps: &[Rep]| Manifest::best(reps).map(|b| reps[b].protected);
    if best(&m.video) == Some(true) || best(&m.audio) == Some(true) {
        return Err(drm("ContentProtection"));
    }
    // And in every later period, what stands for them.
    let main = if m.video.is_empty() { &m.audio } else { &m.video };
    if let Some(b) = Manifest::best(main) {
        for p in &m.rest {
            let theirs = if m.video.is_empty() { &p.audio } else { &p.video };
            if matching(theirs, &main[b]).is_some_and(|r| r.protected) || best(&p.audio) == Some(true) {
                return Err(drm("ContentProtection"));
            }
        }
    }
    let ffmpeg = crate::hls::has_ffmpeg().await;
    if !m.rest.is_empty() && !ffmpeg {
        return Err(Error::Unsupported(crate::hls::needs_ffmpeg(m.rest.len() + 1)));
    }
    Ok(info(&m, ffmpeg))
}

pub(crate) async fn download_from(
    f: Arc<Fetcher>,
    text: &str,
    at: &Url,
    out: &Path,
    choice: crate::hls::Choice<'_>,
    started: Instant,
    ttfb: Duration,
) -> Result<Summary, Error> {
    let crate::hls::Choice { quality, language } = choice;
    let m = parse(text, at)?;
    if !m.rest.is_empty() && !crate::hls::has_ffmpeg().await {
        return Err(Error::Unsupported(crate::hls::needs_ffmpeg(m.rest.len() + 1)));
    }
    // What is taken from the first period; each later one takes its match.
    let (first, sound_language) = if m.video.is_empty() {
        let i = quality.or_else(|| Manifest::best(&m.audio)).unwrap_or(0);
        (m.audio.get(i).ok_or_else(|| bad(format!("the stream has no quality {i}")))?, None)
    } else {
        let i = quality.or_else(|| Manifest::best(&m.video)).unwrap_or(0);
        let lang = language
            .and_then(|l| crate::hls::pick_language(&m.audio_sets, |s| s.language.as_deref(), l))
            .and_then(|k| m.audio_sets[k].language.clone());
        (m.video.get(i).ok_or_else(|| bad(format!("the stream has no quality {i}")))?, lang)
    };
    // Which language the sound is taken in for later periods: the one chosen and
    // found, else the first period's default track's.
    let sound_language = sound_language.or_else(|| m.audio_sets.first().and_then(|s| s.language.clone()));
    let mut parts = Vec::new();
    for p in std::iter::once(&m).chain(&m.rest) {
        let part = if p.video.is_empty() {
            let rep = if std::ptr::eq(p, &m) { first } else { matching(&p.audio, first).expect("sound in every part") };
            (track(&f, rep, true).await?, None)
        } else {
            let rep = if std::ptr::eq(p, &m) { first } else { matching(&p.video, first).expect("video in every part") };
            let v = track(&f, rep, false).await?;
            // Sound only (no video): its qualities are the first track's, as listed.
            let sound = if std::ptr::eq(p, &m) { m.audio_in(language) } else { p.audio_in(sound_language.as_deref()) };
            let a = match Manifest::best(sound) {
                Some(b) if sound[b].protected => return Err(drm("ContentProtection")),
                Some(b) => Some(track(&f, &sound[b], true).await?),
                None => None,
            };
            (v, a)
        };
        parts.push(part);
    }
    fetch_and_join(f, out, parts, started, ttfb).await
}

/// Download the stream at `url` (an `.mpd` manifest), as [`crate::hls::download`] does a
/// playlist. `quality`: an index into its video qualities ([`crate::stream::inspect`]).
pub async fn download(url: &str, out: &Path, links: &[Link], opts: Options, quality: Option<usize>) -> Result<Summary, Error> {
    crate::stream::download(url, out, links, opts, quality, None).await
}

#[cfg(test)]
#[path = "dash_tests.rs"]
mod tests;
