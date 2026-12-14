//! DASH: manifests read as the spec (ISO/IEC 23009-1) says, segment indexes (`sidx`)
//! decoded, and streams served by a local server downloaded and joined byte for byte.
//! The tests marked `ignore` use streams ffmpeg makes and check the pictures against
//! the file they were cut from (CI runs them on Linux).

use super::*;
use crate::hls::tests::{about, data, link, opts, probe, run, serve_dir, start, u, video_md5, Srv, FFMPEG_TESTS};
use crate::hls::{Range, FFMPEG};
use std::path::PathBuf;

const HEAD: &str = r#"<?xml version="1.0" encoding="utf-8"?>"#;

fn mpd(attrs: &str, body: &str) -> String {
    format!(r#"{HEAD}<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" {attrs}>{body}</MPD>"#)
}

fn urls(s: &Segments) -> (Option<String>, Vec<String>) {
    match s {
        Segments::Listed { init, media } => {
            (init.as_ref().map(|(u, _)| u.to_string()), media.iter().map(|(u, _)| u.to_string()).collect())
        }
        other => panic!("{other:?}"),
    }
}

// ---------------------------------------------------------------------------------------
// Reading manifests

#[test]
fn durations_are_read() {
    assert_eq!(parse_duration("PT1H2M3.5S"), Some(3723.5));
    assert_eq!(parse_duration("P1DT1S"), Some(86401.0));
    assert_eq!(parse_duration("PT0S"), Some(0.0));
    assert_eq!(parse_duration("PT4.0S"), Some(4.0));
    assert_eq!(parse_duration("1H"), None);
    assert_eq!(parse_duration("PT1X"), None);
    assert_eq!(parse_duration("P1Y"), None);
    assert_eq!(parse_duration("PT5"), None);
}

#[test]
fn templates_fill_in_their_fields() {
    assert_eq!(expand("$RepresentationID$/s-$Number%05d$-$Bandwidth$.m4s", "v1", 800, 42, 0).unwrap(), "v1/s-00042-800.m4s");
    assert_eq!(expand("t$Time$.m4s", "a", 1, 1, 90000).unwrap(), "t90000.m4s");
    assert_eq!(expand("cost$$1-$Number$", "a", 1, 7, 0).unwrap(), "cost$1-7");
    assert!(expand("$Nope$", "a", 1, 1, 0).is_err());
    assert!(expand("$Number", "a", 1, 1, 0).is_err());
    assert!(expand("$Number%5x$", "a", 1, 1, 0).is_err());
}

#[test]
fn a_template_with_a_segment_duration() {
    let text = mpd(
        r#"mediaPresentationDuration="PT10S""#,
        r#"<BaseURL>https://cdn.example/root/</BaseURL>
        <Period><BaseURL>p/</BaseURL>
          <AdaptationSet contentType="video" mimeType="video/mp4">
            <SegmentTemplate timescale="1000" duration="4000" startNumber="3"
              initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/s-$Number%05d$-$Bandwidth$.m4s"/>
            <Representation id="lo" bandwidth="100" width="640" height="360" codecs="avc1.4d401e"/>
            <Representation id="hi" bandwidth="200" width="1280" height="720"/>
          </AdaptationSet>
        </Period>"#,
    );
    let m = parse(&text, &u("https://site.example/watch/a.mpd")).unwrap();
    assert_eq!(m.duration, Some(10.0));
    assert!(m.audio.is_empty());
    assert_eq!(m.video.len(), 2);
    let lo = &m.video[0];
    assert_eq!((lo.id.as_str(), lo.bandwidth, lo.width, lo.height), ("lo", 100, Some(640), Some(360)));
    assert_eq!(lo.codecs.as_deref(), Some("avc1.4d401e"));
    assert_eq!(lo.mime, "video/mp4");
    let (init, media) = urls(&m.video[1].segments);
    assert_eq!(init.as_deref(), Some("https://cdn.example/root/p/hi/init.mp4"));
    // 10 s in 4 s segments: three, numbered from 3.
    assert_eq!(
        media,
        [
            "https://cdn.example/root/p/hi/s-00003-200.m4s",
            "https://cdn.example/root/p/hi/s-00004-200.m4s",
            "https://cdn.example/root/p/hi/s-00005-200.m4s"
        ]
    );
    assert_eq!(Manifest::best(&m.video), Some(1));

    // endNumber stops it sooner.
    let ended = text.replace(r#"startNumber="3""#, r#"startNumber="3" endNumber="4""#);
    assert_eq!(urls(&parse(&ended, &u("https://site.example/a.mpd")).unwrap().video[0].segments).1.len(), 2);
    // Without a length or a timeline, the segments can't be counted.
    let open = text.replace(r#"mediaPresentationDuration="PT10S""#, "");
    assert!(parse(&open, &u("https://site.example/a.mpd")).is_err());
}

#[test]
fn a_template_with_a_timeline() {
    // Times in tenths of a second: 5, 15, 25; then 20-long ones until the next entry's
    // time (85); then 10-long ones until the period's end (10 s = 100).
    let text = mpd(
        r#"mediaPresentationDuration="PT10S""#,
        r#"<Period><AdaptationSet mimeType="audio/mp4">
          <Representation id="a" bandwidth="64000">
            <SegmentTemplate timescale="10" initialization="a-init.mp4" media="a-$Time$-$Number$.m4s">
              <SegmentTimeline><S t="5" d="10" r="2"/><S d="20" r="-1"/><S t="85" d="10" r="-1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet></Period>"#,
    );
    let m = parse(&text, &u("https://site.example/v/a.mpd")).unwrap();
    assert!(m.video.is_empty());
    let (init, media) = urls(&m.audio[0].segments);
    assert_eq!(init.as_deref(), Some("https://site.example/v/a-init.mp4"));
    let names: Vec<&str> = media.iter().map(|m| m.rsplit('/').next().unwrap()).collect();
    assert_eq!(
        names,
        ["a-5-1.m4s", "a-15-2.m4s", "a-25-3.m4s", "a-35-4.m4s", "a-55-5.m4s", "a-75-6.m4s", "a-85-7.m4s", "a-95-8.m4s"]
    );
}

#[test]
fn a_segment_list_with_byte_ranges_and_every_sound_track() {
    let text = mpd(
        r#"mediaPresentationDuration="PT2S""#,
        r#"<Period>
          <AdaptationSet contentType="video">
            <Representation id="v" mimeType="video/mp4" bandwidth="5">
              <BaseURL>media/v.mp4</BaseURL>
              <SegmentList><Initialization range="0-99"/>
                <SegmentURL mediaRange="100-199"/><SegmentURL mediaRange="200-349"/></SegmentList>
            </Representation>
          </AdaptationSet>
          <AdaptationSet contentType="audio" lang="en" mimeType="audio/mp4">
            <Representation id="en-lo" bandwidth="1"><SegmentList><Initialization sourceURL="en/i.mp4"/><SegmentURL media="en/1.m4s"/></SegmentList></Representation>
            <Representation id="en-hi" bandwidth="2"><SegmentList><SegmentURL media="en/1.m4s"/></SegmentList></Representation>
          </AdaptationSet>
          <AdaptationSet contentType="audio" lang="fr" mimeType="audio/mp4">
            <Representation id="fr" bandwidth="9"><SegmentList><SegmentURL media="fr/1.m4s"/></SegmentList></Representation>
          </AdaptationSet>
          <AdaptationSet contentType="text" mimeType="text/vtt">
            <Representation id="sub" bandwidth="1"><BaseURL>sub.vtt</BaseURL></Representation>
          </AdaptationSet>
        </Period>"#,
    );
    let m = parse(&text, &u("https://site.example/x/a.mpd")).unwrap();
    let v = u("https://site.example/x/media/v.mp4");
    assert_eq!(
        m.video[0].segments,
        Segments::Listed {
            init: Some((v.clone(), Some(Range { offset: 0, len: 100 }))),
            media: vec![(v.clone(), Some(Range { offset: 100, len: 100 })), (v, Some(Range { offset: 200, len: 150 }))],
        }
    );
    let ids: Vec<&str> = m.audio.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["en-lo", "en-hi"], "the first sound track's qualities, not the other language's");
    assert_eq!(Manifest::best(&m.audio), Some(1));
    assert_eq!(urls(&m.audio[0].segments).0.as_deref(), Some("https://site.example/x/en/i.mp4"));
    // Every sound track is kept, to be chosen by its language.
    let ids = |reps: &[Rep]| reps.iter().map(|r| r.id.clone()).collect::<Vec<_>>();
    assert_eq!(m.audio_sets.len(), 2);
    assert_eq!(ids(m.audio_in(Some("fr"))), ["fr"]);
    assert_eq!(ids(m.audio_in(Some("FR-ca"))), ["fr"]);
    assert_eq!(ids(m.audio_in(Some("de"))), ["en-lo", "en-hi"], "none in it: the first");
    assert_eq!(ids(m.audio_in(None)), ["en-lo", "en-hi"]);
    let langs: Vec<(String, bool)> = m.languages().into_iter().map(|t| (t.language, t.default)).collect();
    assert_eq!(langs, [("en".to_string(), true), ("fr".to_string(), false)]);
}

#[test]
fn an_indexed_file_and_a_whole_file() {
    let text = mpd(
        r#"mediaPresentationDuration="PT2S""#,
        r#"<Period><AdaptationSet mimeType="video/webm">
          <Representation id="1" bandwidth="1"><BaseURL>one.webm</BaseURL><SegmentBase indexRange="700-799"><Initialization range="0-699"/></SegmentBase></Representation>
          <Representation id="2" bandwidth="2"><BaseURL>two.webm</BaseURL></Representation>
        </AdaptationSet></Period>"#,
    );
    let m = parse(&text, &u("https://site.example/a.mpd")).unwrap();
    assert_eq!(
        m.video[0].segments,
        Segments::Indexed { url: u("https://site.example/one.webm"), index: Range { offset: 700, len: 100 } }
    );
    assert_eq!(m.video[1].segments, Segments::Whole(u("https://site.example/two.webm")));
}

#[test]
fn live_stitched_and_protected_manifests() {
    let at = u("https://site.example/a.mpd");
    let one = r#"<Period><AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1"><BaseURL>v.mp4</BaseURL></Representation></AdaptationSet></Period>"#;
    assert!(parse(&mpd("", one), &at).is_ok());
    let live = mpd("", one).replace(r#"type="static""#, r#"type="dynamic""#);
    assert!(matches!(parse(&live, &at), Err(Error::Unsupported(m)) if m.contains("live")));
    let two = mpd("", &format!("{one}{one}"));
    assert_eq!(parse(&two, &at).unwrap().rest.len(), 1, "two periods: the second follows");
    assert!(parse(&mpd("", ""), &at).is_err());
    assert!(parse("<html/>", &at).is_err());
    assert!(parse("<MPD", &at).is_err());
    let locked = one.replace("<Representation", r#"<ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"/><Representation"#);
    let m = parse(&mpd("", &locked), &at).unwrap();
    assert!(m.video[0].protected);
    assert!(!parse(&mpd("", one), &at).unwrap().video[0].protected);
}

/// Three periods and an empty one between them (as packagers leave): each period's
/// address and length are its own (a start given, or following the one before; a
/// length given, or until the next starts, or the manifest's end), and a later period's
/// quality is the one with the same id, else the nearest height, then bandwidth.
#[test]
fn periods_are_read_and_their_qualities_matched() {
    let at = u("https://site.example/show/a.mpd");
    let set = |video: &str, sound: &[&str]| {
        let mut s = format!(
            r#"<AdaptationSet contentType="video" mimeType="video/mp4"><SegmentTemplate media="$RepresentationID$-$Number$.m4s" initialization="$RepresentationID$-init.mp4" duration="5"/>{video}</AdaptationSet>"#
        );
        for l in sound {
            s += &format!(
                r#"<AdaptationSet contentType="audio" mimeType="audio/mp4" lang="{l}"><SegmentTemplate media="$RepresentationID$-$Number$.m4s" duration="5"/><Representation id="snd-{l}" bandwidth="128000"/></AdaptationSet>"#
            );
        }
        s
    };
    let rep = |id: &str, h: u32, bw: u64| format!(r#"<Representation id="{id}" bandwidth="{bw}" width="{}" height="{h}"/>"#, h * 16 / 9);
    let body = format!(
        r#"<Period id="one"><BaseURL>one/</BaseURL>{}</Period>
           <Period id="placeholder" start="PT10S" duration="PT0S"/>
           <Period id="two" start="PT10S" duration="PT15S"><BaseURL>two/</BaseURL>{}</Period>
           <Period id="three"><BaseURL>/three/</BaseURL>{}</Period>"#,
        set(&(rep("hi", 720, 3_000_000) + &rep("lo", 360, 1_000_000)), &["en", "fr"]),
        set(&(rep("x360", 360, 800_000) + &rep("x720", 720, 2_500_000)), &["fr", "en"]),
        set(&(rep("other", 720, 3_000_000) + &rep("hi", 480, 1_500_000)), &["en"]),
    );
    // The first lasts until the second starts; the last starts where the second ends
    // (10 s + 15 s) and lasts until the manifest's end.
    let m = parse(&mpd(r#"mediaPresentationDuration="PT30S""#, &body), &at).unwrap();
    assert_eq!(m.rest.len(), 2, "the empty period is left out");
    assert_eq!((m.duration, m.rest[0].duration, m.rest[1].duration), (Some(30.0), Some(15.0), Some(5.0)));
    let (init, media) = urls(&m.video[0].segments);
    assert_eq!(init.as_deref(), Some("https://site.example/show/one/hi-init.mp4"));
    assert_eq!(media, ["https://site.example/show/one/hi-1.m4s", "https://site.example/show/one/hi-2.m4s"]);
    let (_, media) = urls(&m.rest[0].video[1].segments);
    assert_eq!(media.len(), 3, "15 s in 5 s segments");
    assert!(media[0].starts_with("https://site.example/show/two/x720-1"), "{media:?}");
    assert_eq!(urls(&m.rest[1].video[1].segments).1, ["https://site.example/three/hi-1.m4s"]);
    // The qualities offered are the first period's; the others follow them.
    let info = info(&m, true);
    assert_eq!(info.qualities.len(), 2);
    assert_eq!(info.duration, 30.0);
    assert_eq!(info.segments, 2 + 3 + 1, "the best quality's segments in every period");
    assert_eq!(matching(&m.rest[0].video, &m.video[0]).unwrap().id, "x720", "the same height");
    assert_eq!(matching(&m.rest[0].video, &m.video[1]).unwrap().id, "x360");
    assert_eq!(matching(&m.rest[1].video, &m.video[0]).unwrap().id, "hi", "the same id, though not the same height");
    assert_eq!(matching(&m.rest[1].video, &m.video[1]).unwrap().id, "hi", "the nearer height");
    // Sound by language in each period, whatever its order there.
    assert_eq!(m.rest[0].audio_in(Some("en"))[0].id, "snd-en");
    assert_eq!(m.rest[0].audio_in(Some("fr"))[0].id, "snd-fr");
    assert_eq!(m.rest[1].audio_in(Some("fr"))[0].id, "snd-en", "a period without it: its own default");
}

#[test]
fn periods_that_cant_be_joined_are_refused() {
    let at = u("https://site.example/a.mpd");
    let v = r#"<AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1"><BaseURL>v.mp4</BaseURL></Representation></AdaptationSet>"#;
    let a = r#"<AdaptationSet mimeType="audio/mp4"><Representation id="a" bandwidth="1"><BaseURL>a.mp4</BaseURL></Representation></AdaptationSet>"#;
    let p = |body: &str, attrs: &str| format!("<Period {attrs}>{body}</Period>");
    let both = format!("{v}{a}");
    for (body, why) in [
        (p(&both, "") + &p(v, ""), "part 2 of the stream has video alone where the first has video and sound"),
        (p(v, "") + &p(&both, ""), "part 2 of the stream has video and sound where the first has video alone"),
        (p(a, "") + &p(v, ""), "part 2 of the stream has video alone where the first has sound alone"),
        (p(&both, "") + r#"<Period xlink:href="https://ads.example/p.xml" xmlns:xlink="http://www.w3.org/1999/xlink"/>"#, "given by links"),
    ] {
        let r = parse(&mpd("", &body), &at);
        assert!(matches!(&r, Err(Error::Unsupported(m)) if m.contains(why)), "{why}: {r:?}");
    }
    // A period with nothing in it, lasting: there's something there dm can't take.
    let r = parse(&mpd("", &(p(&both, r#"duration="PT5S""#) + &p("", r#"duration="PT10S""#))), &at);
    assert!(matches!(&r, Err(e) if e.to_string().contains("part 2 of the stream has no video or sound")), "{r:?}");
    let r = parse(&mpd("", &(p("", r#"duration="PT0S""#) + &p("", ""))), &at);
    assert!(r.is_err(), "{r:?}");
}

#[test]
fn manifests_are_told_from_playlists() {
    assert!(looks_like("\u{feff}<?xml version=\"1.0\"?>\n<MPD type=\"static\">"));
    assert!(looks_like("  <MPD>"));
    assert!(!looks_like("#EXTM3U\n"));
    assert!(!looks_like("<html><body>MPD</body></html>"));
    assert!(crate::stream::is_stream_url("https://a.example/v/manifest.MPD?sig=1"));
    assert!(crate::stream::is_stream_url("https://a.example/v/index.m3u8"));
    assert!(!crate::stream::is_stream_url("https://a.example/v/clip.mp4"));
    assert!(crate::stream::is_stream_mime("application/dash+xml"));
    assert!(crate::stream::is_stream_mime("application/vnd.apple.mpegurl"));
    assert!(!crate::stream::is_stream_mime("video/mp4"));
}

/// A `sidx` box: `refs` sizes, `first` bytes after the box before the first.
fn sidx(version: u8, first: u64, refs: &[u32]) -> Vec<u8> {
    let mut b = vec![version, 0, 0, 0];
    b.extend(1u32.to_be_bytes()); // reference ID
    b.extend(90000u32.to_be_bytes()); // timescale
    if version == 0 {
        b.extend(0u32.to_be_bytes());
        b.extend((first as u32).to_be_bytes());
    } else {
        b.extend(0u64.to_be_bytes());
        b.extend(first.to_be_bytes());
    }
    b.extend(0u16.to_be_bytes());
    b.extend((refs.len() as u16).to_be_bytes());
    for r in refs {
        b.extend(r.to_be_bytes());
        b.extend(90000u32.to_be_bytes());
        b.extend(0x9000_0000u32.to_be_bytes());
    }
    let mut out = ((b.len() + 8) as u32).to_be_bytes().to_vec();
    out.extend(b"sidx");
    out.extend(b);
    out
}

#[test]
fn segment_indexes_are_read() {
    for version in [0, 1] {
        // A 16-byte box before it, as an index range may start with.
        let mut data = 16u32.to_be_bytes().to_vec();
        data.extend(b"free");
        data.extend([0; 8]);
        let b = sidx(version, 10, &[100, 200, 300]);
        let end = 1000 + 16 + b.len() as u64;
        data.extend(&b);
        let r = parse_sidx(&data, 1000).unwrap();
        assert_eq!(
            r,
            [
                Range { offset: end + 10, len: 100 },
                Range { offset: end + 110, len: 200 },
                Range { offset: end + 310, len: 300 }
            ],
            "version {version}"
        );
    }
    let mut nested = sidx(0, 0, &[100]);
    let n = nested.len();
    nested[n - 12] |= 0x80; // points to another index
    assert!(matches!(parse_sidx(&nested, 0), Err(Error::Unsupported(_))));
    let full = sidx(0, 0, &[100, 200]);
    assert!(parse_sidx(&full[..full.len() - 4], 0).is_err(), "cut short");
    assert!(parse_sidx(&sidx(0, 0, &[]), 0).is_err(), "empty");
    assert!(parse_sidx(b"\0\0\0\x08free", 0).is_err(), "missing");
    assert!(parse_sidx(b"\0\0\0\x02sidx", 0).is_err(), "damaged");
}

// ---------------------------------------------------------------------------------------
// Downloading

fn out_path(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dm-dash-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("video.mpd")
}

/// A manifest of two video qualities (three segments each) and one sound track (two),
/// with every file put on `s`. Returns (low video, high video, sound) as joined.
fn two_tracks(s: &Srv) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    s.put(
        "/v/manifest",
        mpd(
            r#"mediaPresentationDuration="PT6S""#,
            r#"<Period>
              <AdaptationSet contentType="video" mimeType="video/mp4">
                <SegmentTemplate timescale="1" duration="2" initialization="$RepresentationID$-init.mp4" media="$RepresentationID$-$Number$.m4s"/>
                <Representation id="lo" bandwidth="100" width="640" height="360"/>
                <Representation id="hi" bandwidth="900" width="1280" height="720"/>
              </AdaptationSet>
              <AdaptationSet contentType="audio" mimeType="audio/mp4">
                <Representation id="snd" bandwidth="64">
                  <SegmentTemplate timescale="1"  initialization="snd-init.mp4" media="snd-$Time$.m4s">
                    <SegmentTimeline><S t="0" d="3" r="1"/></SegmentTimeline>
                  </SegmentTemplate>
                </Representation>
              </AdaptationSet>
            </Period>"#,
        ),
    );
    let mut joined = [Vec::new(), Vec::new(), Vec::new()];
    let files = [
        (0, vec!["lo-init.mp4", "lo-1.m4s", "lo-2.m4s", "lo-3.m4s"]),
        (1, vec!["hi-init.mp4", "hi-1.m4s", "hi-2.m4s", "hi-3.m4s"]),
        (2, vec!["snd-init.mp4", "snd-0.m4s", "snd-3.m4s"]),
    ];
    let mut seed = 1;
    for (k, names) in files {
        for n in names {
            let d = data(seed, 700 + seed as usize * 13);
            seed += 1;
            joined[k].extend(&d);
            s.put(&format!("/v/{n}"), d);
        }
    }
    let [a, b, c] = joined;
    (a, b, c)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn video_and_sound_tracks_without_ffmpeg_are_two_files() {
    let _g = FFMPEG_TESTS.lock().await;
    let s = Arc::new(Srv::default());
    let (lo, hi, snd) = two_tracks(&s);
    // No .mpd in the address: what it sends says what it is.
    let url = format!("{}/v/manifest", start(s.clone()).await);
    *FFMPEG.lock().unwrap() = "dm-test-no-such-ffmpeg";
    let info = crate::stream::inspect(&url, &link(), opts()).await;
    let best = crate::stream::download(&url, &out_path("two"), &link(), opts(), None, None).await;
    let low = crate::stream::download(&url, &out_path("two-lo"), &link(), opts(), Some(0), None).await;
    *FFMPEG.lock().unwrap() = "ffmpeg";

    let info = info.unwrap();
    assert_eq!(info.qualities.len(), 2);
    assert_eq!(info.best, Some(1));
    assert_eq!(info.qualities[1].resolution, Some((1280, 720)));
    assert!(info.qualities.iter().all(|q| q.separate_audio));
    assert_eq!((info.duration, info.segments, info.encrypted, info.ffmpeg), (6.0, 3, false, false));

    let sum = best.unwrap();
    assert_eq!(sum.path.file_name().unwrap(), "video.mp4");
    assert_eq!(std::fs::read(&sum.path).unwrap(), hi, "the highest quality, joined in order");
    assert_eq!(sum.also.len(), 1);
    assert_eq!(sum.also[0].file_name().unwrap(), "video.audio.m4a");
    assert_eq!(std::fs::read(&sum.also[0]).unwrap(), snd);
    assert!(sum.note.as_deref().unwrap().contains("ffmpeg"));
    assert_eq!(s.requests("/v/hi-2.m4s"), 1);

    let sum = low.unwrap();
    assert_eq!(std::fs::read(&sum.path).unwrap(), lo, "the quality chosen");
    assert_eq!(s.requests("/v/hi-2.m4s"), 1, "not the other quality's segments");
    assert_eq!(s.requests("/v/snd-3.m4s"), 2, "the sound, both times");
}

/// A manifest of one video quality and two sound tracks, English and French, each in two
/// segments, all put on `s`. Returns (video, English, French) as joined.
fn two_languages(s: &Srv) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    s.put(
        "/l/manifest",
        mpd(
            r#"mediaPresentationDuration="PT4S""#,
            r#"<Period>
              <SegmentTemplate timescale="1" duration="2" initialization="$RepresentationID$-init.mp4" media="$RepresentationID$-$Number$.m4s"/>
              <AdaptationSet contentType="video" mimeType="video/mp4">
                <Representation id="v" bandwidth="900" width="1280" height="720"/>
              </AdaptationSet>
              <AdaptationSet contentType="audio" mimeType="audio/mp4" lang="en">
                <Representation id="en" bandwidth="64"/>
              </AdaptationSet>
              <AdaptationSet contentType="audio" mimeType="audio/mp4" lang="fr">
                <Label>Français</Label>
                <Representation id="fr" bandwidth="64"/>
              </AdaptationSet>
            </Period>"#,
        ),
    );
    let mut joined = [Vec::new(), Vec::new(), Vec::new()];
    let mut seed = 40;
    for (k, id) in ["v", "en", "fr"].into_iter().enumerate() {
        for n in ["init.mp4", "1.m4s", "2.m4s"] {
            let d = data(seed, 600 + seed as usize * 7);
            seed += 1;
            joined[k].extend(&d);
            s.put(&format!("/l/{id}-{n}"), d);
        }
    }
    let [v, en, fr] = joined;
    (v, en, fr)
}

/// The sound tracks are listed by language; the one chosen is fetched (the same tag, or
/// the same language), else the first. Choosing another between runs starts the
/// segments afresh rather than taking the other track's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sound_track_is_chosen_by_language() {
    let _g = FFMPEG_TESTS.lock().await;
    let s = Arc::new(Srv::default());
    let (video, en, fr) = two_languages(&s);
    let url = format!("{}/l/manifest", start(s.clone()).await);
    *FFMPEG.lock().unwrap() = "dm-test-no-such-ffmpeg";
    let info = crate::stream::inspect(&url, &link(), opts()).await;
    let (vref, uref) = (&video, &url);
    let sound = |lang: Option<&'static str>, name: &'static str| {
        let (url, video) = (uref.clone(), vref);
        async move {
            let sum = crate::stream::download(&url, &out_path(name), &link(), opts(), None, lang).await.unwrap();
            assert_eq!(&std::fs::read(&sum.path).unwrap(), video);
            std::fs::read(&sum.also[0]).unwrap()
        }
    };
    let none = sound(None, "lang-none").await;
    let chosen = sound(Some("fr"), "lang-fr").await;
    let region = sound(Some("fr-CA"), "lang-fr-ca").await;
    let missing = sound(Some("de"), "lang-de").await;

    // Switched between runs: the first, in English, fails on a video segment.
    let out = out_path("lang-switch");
    s.fail.lock().unwrap().insert("/l/v-2.m4s".into(), 404);
    let first = crate::stream::download(&url, &out, &link(), opts(), None, Some("en")).await;
    s.fail.lock().unwrap().clear();
    let before = s.requests("/l/v-1.m4s");
    let second = crate::stream::download(&url, &out, &link(), opts(), None, Some("fr")).await;
    *FFMPEG.lock().unwrap() = "ffmpeg";

    let tracks: Vec<(String, Option<String>, bool)> =
        info.unwrap().audio_tracks.into_iter().map(|t| (t.language, t.name, t.default)).collect();
    assert_eq!(tracks, [("en".into(), None, true), ("fr".into(), Some("Français".into()), false)]);
    assert_eq!(none, en, "none chosen: the first track");
    assert_eq!(chosen, fr);
    assert_eq!(region, fr, "the same language");
    assert_eq!(missing, en, "a language it hasn't: the first track");
    assert!(first.is_err());
    let sum = second.unwrap();
    assert_eq!(std::fs::read(&sum.also[0]).unwrap(), fr, "the French track, not the English segments kept");
    assert_eq!(s.requests("/l/v-1.m4s"), before + 1, "the segments fetched afresh");
}

/// A file with a header, a `sidx` index listing its segments, the segments, and a box
/// after them that isn't any segment's.
fn indexed_file() -> (Vec<u8>, Range, usize) {
    let header = data(40, 300);
    let segs = [data(41, 1000), data(42, 1500), data(43, 800)];
    let index = sidx(1, 0, &segs.iter().map(|s| s.len() as u32).collect::<Vec<_>>());
    let range = Range { offset: header.len() as u64, len: index.len() as u64 };
    let mut file = header;
    file.extend(&index);
    for s in &segs {
        file.extend(s);
    }
    let end = file.len();
    file.extend(data(44, 50));
    (file, range, end)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_indexed_file_is_fetched_in_its_segments() {
    let (file, index, end) = indexed_file();
    let s = Arc::new(Srv::default());
    s.put(
        "/a.mpd",
        mpd(
            r#"mediaPresentationDuration="PT9S""#,
            &format!(
                r#"<Period><AdaptationSet contentType="video" mimeType="video/webm"><Representation id="v" bandwidth="1">
                  <BaseURL>v.webm</BaseURL><SegmentBase indexRange="{}-{}"/></Representation></AdaptationSet></Period>"#,
                index.offset,
                index.offset + index.len - 1
            ),
        ),
    );
    s.put("/v.webm", file.clone());
    let url = format!("{}/a.mpd", start(s.clone()).await);
    let sum = download(&url, &out_path("indexed"), &link(), opts(), None).await.unwrap();
    assert_eq!(sum.path.file_name().unwrap(), "video.webm");
    assert_eq!(std::fs::read(&sum.path).unwrap(), file[..end], "the header, index and segments, as in the file");
    assert!(sum.also.is_empty() && sum.note.is_none());
    // The index once, then the header and each segment.
    assert_eq!(s.requests("/v.webm"), 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_and_protected_manifests_are_refused_before_any_segment() {
    let s = Arc::new(Srv::default());
    let (_, _, _) = two_tracks(&s);
    let text = String::from_utf8(s.files.lock().unwrap()["/v/manifest"].clone()).unwrap();
    s.put("/live.mpd", text.replace(r#"type="static""#, r#"type="dynamic""#));
    s.put("/locked.mpd", text.replace(r#"<Representation id="hi""#, r#"<ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011" value="cenc"/><Representation id="hi""#));
    // The sound is protected; the video isn't.
    s.put("/v/locked-sound.mpd", text.replace(r#"<Representation id="snd""#, r#"<ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011" value="cenc"/><Representation id="snd""#));
    let base = start(s.clone()).await;
    for (path, why) in [("/live.mpd", "live"), ("/locked.mpd", "protected"), ("/v/locked-sound.mpd", "protected")] {
        let r = crate::stream::download(&format!("{base}{path}"), &out_path("refused"), &link(), opts(), None, None).await;
        assert!(matches!(&r, Err(Error::Unsupported(m)) if m.contains(why)), "{path}: {r:?}");
    }
    for path in ["/locked.mpd", "/v/locked-sound.mpd"] {
        let r = crate::stream::inspect(&format!("{base}{path}"), &link(), opts()).await;
        assert!(matches!(&r, Err(Error::Unsupported(m)) if m.contains("protected")), "{path}: {r:?}");
    }
    let segments = s.log.lock().unwrap().iter().filter(|r| r.path.ends_with(".m4s") || r.path.ends_with(".mp4")).count();
    assert_eq!(segments, 0);
}

/// Without ffmpeg, a manifest of several periods can't be made one file (appended they
/// don't play): refused, when looked at and when downloaded, before any segment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn periods_without_ffmpeg_are_refused_before_any_segment() {
    let _g = FFMPEG_TESTS.lock().await;
    let s = Arc::new(Srv::default());
    let period = r#"<Period duration="PT2S"><AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
        <SegmentList duration="2"><Initialization sourceURL="i.mp4"/><SegmentURL media="1.m4s"/></SegmentList></Representation></AdaptationSet></Period>"#;
    s.put("/a.mpd", mpd("", &format!("{period}{period}{period}")));
    s.put("/i.mp4", data(1, 100));
    s.put("/1.m4s", data(2, 100));
    let url = format!("{}/a.mpd", start(s.clone()).await);
    *FFMPEG.lock().unwrap() = "dm-test-no-such-ffmpeg";
    let looked = crate::stream::inspect(&url, &link(), opts()).await;
    let got = download(&url, &out_path("periods-no-ffmpeg"), &link(), opts(), None).await;
    *FFMPEG.lock().unwrap() = "ffmpeg";
    for r in [looked.map(|_| ()), got.map(|_| ())] {
        assert!(matches!(&r, Err(Error::Unsupported(m)) if m.contains("made of 3 parts") && m.contains("install ffmpeg")), "{r:?}");
    }
    let segments = s.log.lock().unwrap().iter().filter(|r| r.path.ends_with(".m4s") || r.path.ends_with(".mp4")).count();
    assert_eq!(segments, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sound_only_manifest_is_a_sound_file() {
    let s = Arc::new(Srv::default());
    s.put(
        "/a.mpd",
        mpd(
            r#"mediaPresentationDuration="PT4S""#,
            r#"<Period><AdaptationSet mimeType="audio/mp4"><Representation id="a" bandwidth="1">
              <SegmentList duration="2"><Initialization sourceURL="i.mp4"/><SegmentURL media="1.m4s"/><SegmentURL media="2.m4s"/></SegmentList>
            </Representation></AdaptationSet></Period>"#,
        ),
    );
    let mut want = Vec::new();
    for (p, n) in [("/i.mp4", 1), ("/1.m4s", 2), ("/2.m4s", 3)] {
        want.extend(data(n, 500));
        s.put(p, data(n, 500));
    }
    let url = format!("{}/a.mpd", start(s).await);
    let sum = download(&url, &out_path("sound"), &link(), opts(), None).await.unwrap();
    assert_eq!(sum.path.file_name().unwrap(), "video.m4a");
    assert_eq!(std::fs::read(&sum.path).unwrap(), want);
}

// ---------------------------------------------------------------------------------------
// Streams ffmpeg makes (CI installs ffmpeg on Linux and runs these)

/// 4 seconds of test picture and tone encoded into `source` (outside the served folder),
/// then cut into DASH with `dash` options, unchanged (`-c copy`). Returns (served
/// folder, source file).
fn make_dash(name: &str, codecs: &[&str], source: &str, dash: &[&str]) -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("dm-dash-src-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("served");
    std::fs::create_dir_all(&dir).unwrap();
    let src = root.join(source);
    let mut args = vec![
        "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=duration=4:size=320x240:rate=25", "-f", "lavfi", "-i",
        "sine=frequency=440:duration=4", "-g", "25",
    ];
    args.extend_from_slice(codecs);
    let s = src.to_string_lossy().into_owned();
    args.push(&s);
    run("ffmpeg", &args, &root);
    let mut args = vec!["-hide_banner", "-loglevel", "error", "-i", &s, "-map", "0", "-c", "copy", "-f", "dash", "-seg_duration", "1"];
    args.extend_from_slice(dash);
    args.push("a.mpd");
    run("ffmpeg", &args, &dir);
    (dir, src)
}

const MP4: &[&str] = &["-c:v", "libx264", "-c:a", "aac"];

async fn check(name: &str, codecs: &[&str], source: &str, dash: &[&str], expect: &str, ext: &str) {
    let _g = FFMPEG_TESTS.lock().await;
    let (dir, src) = make_dash(name, codecs, source, dash);
    let text = std::fs::read_to_string(dir.join("a.mpd")).unwrap();
    assert!(text.contains(expect), "{text}");
    let (_s, base) = serve_dir(&dir).await;
    let info = crate::stream::inspect(&format!("{base}/a.mpd"), &link(), opts()).await.unwrap();
    assert!(info.ffmpeg && info.qualities.len() == 1 && info.qualities[0].separate_audio, "{info:?}");
    let sum = download(&format!("{base}/a.mpd"), &out_path(&format!("ff-{name}")), &link(), opts(), None).await.unwrap();
    assert_eq!(video_md5(&sum.path), video_md5(&src), "the same pictures as the file the stream was cut from");
    assert_eq!(sum.path.extension().unwrap(), ext);
    assert!(sum.also.is_empty() && sum.note.is_none(), "{:?}", sum.note);
    let (secs, kinds) = probe(&sum.path);
    println!("{}: {secs} s, {kinds:?}", sum.path.display());
    assert!(about(secs, 4.0), "{secs}");
    assert_eq!(kinds, ["video", "audio"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ffmpeg"]
async fn ffmpeg_dash_template_and_timeline() {
    check("timeline", MP4, "src.mp4", &["-use_template", "1", "-use_timeline", "1"], "<SegmentTimeline>", "mp4").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ffmpeg"]
async fn ffmpeg_dash_template_and_segment_duration() {
    check("number", MP4, "src.mp4", &["-use_template", "1", "-use_timeline", "0"], r#"duration="1000000""#, "mp4").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ffmpeg"]
async fn ffmpeg_dash_segment_list() {
    check("list", MP4, "src.mp4", &["-use_template", "0"], "<SegmentURL media=", "mp4").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ffmpeg"]
async fn ffmpeg_dash_one_file_in_byte_ranges() {
    check("single", MP4, "src.mp4", &["-single_file", "1"], "mediaRange=", "mp4").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ffmpeg"]
async fn ffmpeg_dash_webm() {
    check("webm", &["-c:v", "libvpx-vp9", "-deadline", "realtime", "-c:a", "libopus"], "src.webm", &["-dash_segment_type", "webm"], "video/webm", "webm")
        .await;
}

/// An MP4 file of fragments with an index at its start, described by a hand-written
/// manifest (`SegmentBase`), as on-demand sites serve them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ffmpeg"]
async fn ffmpeg_indexed_mp4() {
    let root = std::env::temp_dir().join(format!("dm-dash-src-{}-sidx", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    run(
        "ffmpeg",
        &[
            "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=duration=4:size=320x240:rate=25", "-c:v", "libx264", "-g",
            "25", "-movflags", "+frag_keyframe+empty_moov+default_base_moof+global_sidx", "v.mp4",
        ],
        &root,
    );
    let file = std::fs::read(root.join("v.mp4")).unwrap();
    // Find the index among the file's top-level boxes.
    let mut at = 0;
    let index = loop {
        let size = u32::from_be_bytes(file[at..at + 4].try_into().unwrap()) as usize;
        if &file[at + 4..at + 8] == b"sidx" {
            break Range { offset: at as u64, len: size as u64 };
        }
        at += size;
    };
    let ranges = parse_sidx(&file[at..at + index.len as usize], index.offset).unwrap();
    assert_eq!(ranges.len(), 4, "one fragment a second");
    let s = Arc::new(Srv::default());
    s.put("/v.mp4", file.clone());
    s.put(
        "/a.mpd",
        mpd(
            r#"mediaPresentationDuration="PT4S""#,
            &format!(
                r#"<Period><AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="v" bandwidth="1" codecs="avc1.f4000d">
                  <BaseURL>v.mp4</BaseURL><SegmentBase indexRange="{}-{}"><Initialization range="0-{}"/></SegmentBase></Representation></AdaptationSet></Period>"#,
                index.offset,
                index.offset + index.len - 1,
                index.offset - 1
            ),
        ),
    );
    let url = format!("{}/a.mpd", start(s.clone()).await);
    let sum = download(&url, &out_path("ff-sidx"), &link(), opts(), None).await.unwrap();
    let end = ranges.last().map(|r| (r.offset + r.len) as usize).unwrap();
    assert_eq!(std::fs::read(&sum.path).unwrap(), file[..end], "the file up to its last fragment");
    assert_eq!(video_md5(&sum.path), video_md5(&root.join("v.mp4")));
    let (secs, kinds) = probe(&sum.path);
    println!("{}: {secs} s, {kinds:?}", sum.path.display());
    assert!(about(secs, 4.0), "{secs}");
    assert_eq!(kinds, ["video"]);
}

/// The hash of each decoded picture of `files`, one after another (as yuv420p, the
/// format the clips are made in).
fn frame_hashes(files: &[&Path]) -> Vec<String> {
    let mut out = Vec::new();
    for f in files {
        let text = run("ffmpeg", &["-v", "error", "-i", &f.to_string_lossy(), "-map", "0:v", "-pix_fmt", "yuv420p", "-f", "framemd5", "-"], Path::new("."));
        out.extend(text.lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.rsplit(',').next()).map(|h| h.trim().to_string()));
    }
    out
}

/// Two clips, each cut into DASH by ffmpeg, served as one manifest of two periods (as a
/// programme and an ad): every picture of both, in order, and their full length, with
/// sound. Appended piece after piece instead, the second clip's pictures are decoded
/// with the first's settings and the file lasts 3 s of 5.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ffmpeg"]
async fn ffmpeg_dash_periods() {
    let _g = FFMPEG_TESTS.lock().await;
    let root = std::env::temp_dir().join(format!("dm-dash-src-{}-periods", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let served = root.join("served");
    let mut periods = String::new();
    let mut sources = Vec::new();
    for (k, (picture, secs, tone)) in [("testsrc", 2, 440), ("smptebars", 3, 880)].into_iter().enumerate() {
        let dir = served.join(format!("p{k}"));
        std::fs::create_dir_all(&dir).unwrap();
        let src = root.join(format!("s{k}.mp4"));
        let s = src.to_string_lossy().into_owned();
        let (v, a) = (format!("{picture}=duration={secs}:size=320x240:rate=25"), format!("sine=frequency={tone}:duration={secs}"));
        run(
            "ffmpeg",
            &["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", &v, "-f", "lavfi", "-i", &a, "-g", "25", "-pix_fmt", "yuv420p", "-c:v", "libx264", "-c:a", "aac", &s],
            &root,
        );
        run(
            "ffmpeg",
            &["-hide_banner", "-loglevel", "error", "-i", &s, "-map", "0", "-c", "copy", "-f", "dash", "-seg_duration", "1", "-use_template", "1", "-use_timeline", "1", "a.mpd"],
            &dir,
        );
        let text = std::fs::read_to_string(dir.join("a.mpd")).unwrap();
        let (from, to) = (text.find("<Period").unwrap(), text.find("</Period>").unwrap() + "</Period>".len());
        let open = from + text[from..].find('>').unwrap() + 1;
        periods += &format!(r#"<Period id="p{k}" start="PT{}S"><BaseURL>p{k}/</BaseURL>{}"#, if k == 0 { 0 } else { 2 }, &text[open..to]);
        sources.push(src);
    }
    std::fs::write(served.join("a.mpd"), mpd(r#"mediaPresentationDuration="PT5S""#, &periods)).unwrap();
    let (_s, base) = serve_dir(&served).await;
    let url = format!("{base}/a.mpd");
    let info = crate::stream::inspect(&url, &link(), opts()).await.unwrap();
    assert!(about(info.duration, 5.0) && info.qualities.len() == 1 && info.qualities[0].separate_audio, "{info:?}");
    let sum = download(&url, &out_path("ff-periods"), &link(), opts(), None).await.unwrap();
    assert_eq!(sum.path.extension().unwrap(), "mp4");
    assert!(sum.also.is_empty() && sum.note.is_none(), "{:?}", sum.note);
    let want = frame_hashes(&sources.iter().map(PathBuf::as_path).collect::<Vec<_>>());
    assert_eq!(want.len(), 125);
    assert_eq!(frame_hashes(&[&sum.path]), want, "every picture of both clips, in order");
    let (secs, kinds) = probe(&sum.path);
    println!("{}: {secs} s, {kinds:?}", sum.path.display());
    assert!(about(secs, 5.0), "{secs}");
    assert_eq!(kinds, ["video", "audio"]);
    assert!(!crate::hls::parts_dir(&out_path("ff-periods")).exists(), "the parts are cleared away");
}

/// Two periods of made-up segments, with two qualities and two languages each, listed in
/// another order and under other ids in the second: the quality and language chosen are
/// the ones fetched in both, and nothing else. (ffmpeg then can't join made-up data: that
/// is said, and nothing is left as the file.) A later period's protected video is
/// refused when looked at.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ffmpeg"]
async fn each_period_is_fetched_in_the_quality_and_language_chosen() {
    let _g = FFMPEG_TESTS.lock().await;
    let s = Arc::new(Srv::default());
    let list = |dir: &str, id: &str| {
        for (k, name) in ["i", "1", "2"].iter().enumerate() {
            s.put(&format!("/{dir}/{id}-{name}.m4s"), data(k as u8 + 1, 300));
        }
        format!(r#"<SegmentList duration="2"><Initialization sourceURL="{id}-i.m4s"/><SegmentURL media="{id}-1.m4s"/><SegmentURL media="{id}-2.m4s"/></SegmentList>"#)
    };
    let video = |dir: &str, reps: &[(&str, u32, u64)]| {
        let mut v = String::from(r#"<AdaptationSet contentType="video" mimeType="video/mp4">"#);
        for (id, h, bw) in reps {
            v += &format!(r#"<Representation id="{id}" bandwidth="{bw}" height="{h}">{}</Representation>"#, list(dir, id));
        }
        v + "</AdaptationSet>"
    };
    let sound = |dir: &str, lang: &str, id: &str| {
        format!(r#"<AdaptationSet contentType="audio" mimeType="audio/mp4" lang="{lang}"><Representation id="{id}" bandwidth="1">{}</Representation></AdaptationSet>"#, list(dir, id))
    };
    let body = format!(
        r#"<Period duration="PT4S"><BaseURL>p1/</BaseURL>{}{}{}</Period><Period duration="PT4S"><BaseURL>p2/</BaseURL>{}{}{}</Period>"#,
        video("p1", &[("hi", 720, 3_000_000), ("lo", 360, 1_000_000)]),
        sound("p1", "en", "en"),
        sound("p1", "fr", "fr"),
        video("p2", &[("ad-lo", 360, 900_000), ("ad-hi", 720, 2_800_000)]),
        sound("p2", "fr", "ad-fr"),
        sound("p2", "en", "ad-en"),
    );
    s.put("/a.mpd", mpd("", &body));
    s.put("/locked.mpd", mpd("", &body.replace(r#"<Representation id="ad-hi""#, r#"<ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011" value="cenc"/><Representation id="ad-hi""#)));
    let base = start(s.clone()).await;
    let r = crate::stream::inspect(&format!("{base}/locked.mpd"), &link(), opts()).await;
    assert!(matches!(&r, Err(Error::Unsupported(m)) if m.contains("protected")), "{r:?}");
    let info = crate::stream::inspect(&format!("{base}/a.mpd"), &link(), opts()).await.unwrap();
    assert_eq!((info.qualities.len(), info.best, info.duration, info.segments), (2, Some(0), 8.0, 4));
    let out = out_path("periods-chosen");
    let r = crate::stream::download(&format!("{base}/a.mpd"), &out, &link(), opts(), Some(1), Some("fr")).await;
    assert!(matches!(&r, Err(e) if e.to_string().contains("ffmpeg couldn't join the stream's parts")), "{r:?}");
    let mut fetched: Vec<String> = s.log.lock().unwrap().iter().filter(|r| r.path.ends_with(".m4s")).map(|r| r.path.clone()).collect();
    fetched.sort();
    fetched.dedup();
    let want: Vec<String> = ["p1/lo", "p1/fr", "p2/ad-lo", "p2/ad-fr"]
        .iter()
        .flat_map(|p| ["i", "1", "2"].map(|n| format!("/{p}-{n}.m4s")))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    assert_eq!(fetched, want);
    assert!(!out.with_extension("mp4").exists());
    // The default sound, with none chosen, is the first period's default in both.
    s.log.lock().unwrap().clear();
    let _ = crate::stream::download(&format!("{base}/a.mpd"), &out_path("periods-default"), &link(), opts(), None, None).await;
    let sound: std::collections::BTreeSet<String> =
        s.log.lock().unwrap().iter().filter(|r| r.path.contains("en-") || r.path.contains("fr-")).map(|r| r.path.clone()).collect();
    assert!(sound.iter().all(|p| p.contains("/en-") || p.contains("/ad-en-")) && sound.len() == 6, "{sound:?}");
}
