//! HLS: playlists read as the spec (RFC 8216) says, and streams served by a local
//! server downloaded, decrypted and joined byte for byte. The tests marked `ignore` use
//! streams ffmpeg makes and check the result with ffprobe (CI runs them on Linux).

use super::*;
use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
    Router,
};
use std::net::{IpAddr, Ipv4Addr};

pub(crate) const LO: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
pub(crate) const LO2: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));

pub(crate) fn u(s: &str) -> Url {
    Url::parse(s).unwrap()
}

// ---------------------------------------------------------------------------------------
// Reading playlists

#[test]
fn reads_a_master_playlist() {
    let text = "\u{feff}#EXTM3U
#EXT-X-VERSION:6
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=NO,URI=\"a/en.m3u8\"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Deutsch\",LANGUAGE=\"de\",DEFAULT=YES,URI=\"a/de.m3u8\"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",URI=\"s/en.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360
low/index.m3u8
#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=90000,URI=\"iframes.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720,CODECS=\"avc1.4d401f,mp4a.40.2\",AUDIO=\"aud\"
/abs/hi.m3u8?token=1
#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720
https://cdn.example/same.m3u8
";
    // The address it was read from, after a redirect: addresses in it are relative to that.
    let Playlist::Master(m) = parse(text, &u("http://h.example/real/master.m3u8")).unwrap() else { panic!() };
    assert_eq!(m.variants.len(), 3);
    assert_eq!(m.variants[0].uri.as_str(), "http://h.example/real/low/index.m3u8");
    assert_eq!(m.variants[0].resolution, Some((640, 360)));
    assert_eq!(m.variants[1].uri.as_str(), "http://h.example/abs/hi.m3u8?token=1");
    assert_eq!(m.variants[1].codecs.as_deref(), Some("avc1.4d401f,mp4a.40.2"), "a comma inside quotes");
    assert_eq!(m.variants[1].audio.as_deref(), Some("aud"));
    assert_eq!(m.audio.len(), 2, "sound tracks only, not subtitles");
    // The highest bandwidth, the first of equals.
    assert_eq!(m.best(), 1);
    assert_eq!(m.audio_for(1, None).map(Url::as_str), Some("http://h.example/real/a/de.m3u8"), "the default track");
    assert_eq!(m.audio_for(0, None), None);
    assert_eq!(m.audio_for(2, None), None);
    // A language chosen: its track; the same tag in any case, or the same language;
    // a language it hasn't: the default.
    let en = Some("http://h.example/real/a/en.m3u8");
    assert_eq!(m.audio_for(1, Some("en")).map(Url::as_str), en);
    assert_eq!(m.audio_for(1, Some("EN-us")).map(Url::as_str), en);
    assert_eq!(m.audio_for(1, Some("fr")).map(Url::as_str), Some("http://h.example/real/a/de.m3u8"));
    assert_eq!(m.audio_for(0, Some("en")), None, "a quality with its sound in the video");
    let langs: Vec<(String, Option<String>, bool)> = m.languages_of(1).into_iter().map(|t| (t.language, t.name, t.default)).collect();
    assert_eq!(langs, [("en".into(), Some("English".into()), false), ("de".into(), Some("Deutsch".into()), true)]);
    assert!(m.languages_of(0).is_empty());
}

#[test]
fn a_language_is_matched_by_its_tag_then_its_language() {
    let tags = [Some("pt-BR"), None, Some("pt-PT"), Some("en")];
    let pick = |want: &str| pick_language(&tags, |t| *t, want);
    assert_eq!(pick("pt-PT"), Some(2), "the same tag first");
    assert_eq!(pick("PT-pt"), Some(2), "any case");
    assert_eq!(pick("pt"), Some(0), "else the first of the language");
    assert_eq!(pick("en-GB"), Some(3));
    assert_eq!(pick("fr"), None);
    assert_eq!(pick(" "), None);
}

#[test]
fn reads_segments_byte_ranges_keys_and_maps() {
    let text = "#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-KEY:METHOD=AES-128,URI=\"k1.key\"
#EXTINF:4.0,
s0.ts
#EXT-X-KEY:METHOD=AES-128,URI=\"https://keys.example/k2\",IV=0x000102030405060708090a0b0c0d0e0f
#EXTINF:3.5,title, with a comma
#EXT-X-BYTERANGE:1000@500
all.ts
#EXTINF:4,
#EXT-X-BYTERANGE:700
all.ts
#EXT-X-KEY:METHOD=NONE
#EXTINF:4,
#EXT-X-BYTERANGE:300
all.ts
#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"720@0\"
#EXTINF:2,
s4.m4s
#EXT-X-ENDLIST
";
    let Playlist::Media(m) = parse(text, &u("http://h.example/v/index.m3u8")).unwrap() else { panic!() };
    assert!(m.ended);
    let s = &m.segments;
    assert_eq!(s.len(), 5);
    assert_eq!(s.iter().map(|s| s.seq).collect::<Vec<_>>(), [7, 8, 9, 10, 11]);
    assert_eq!(s[0].key, Some(Key { uri: u("http://h.example/v/k1.key"), iv: None }));
    let iv: [u8; 16] = core::array::from_fn(|i| i as u8);
    assert_eq!(s[1].key, Some(Key { uri: u("https://keys.example/k2"), iv: Some(iv) }));
    assert_eq!(s[1].duration, 3.5);
    // A range without an offset carries on from the previous one.
    assert_eq!(s[1].range, Some(Range { offset: 500, len: 1000 }));
    assert_eq!(s[2].range, Some(Range { offset: 1500, len: 700 }));
    assert_eq!(s[3].range, Some(Range { offset: 2200, len: 300 }));
    assert_eq!(s[3].key, None, "METHOD=NONE ends encryption");
    assert_eq!(s[3].map, None);
    assert_eq!(s[4].map, Some(Init { uri: u("http://h.example/v/init.mp4"), range: Some(Range { offset: 0, len: 720 }), key: None }));
    assert_eq!(sequence_iv(7), [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 7]);
    assert_eq!(parse_iv("0x1").unwrap()[15], 1, "short IVs are right-aligned");
    assert!(parse_iv("0x").is_err() && parse_iv("123").is_err() && parse_iv(&format!("0x{}", "0".repeat(33))).is_err());
}

#[test]
fn a_playlist_without_an_end_is_live() {
    let text = "#EXTM3U\n#EXTINF:4,\na.ts\n";
    let Playlist::Media(m) = parse(text, &u("http://h/x.m3u8")).unwrap() else { panic!() };
    assert!(!m.ended);
    let vod = "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:4,\na.ts\n";
    let Playlist::Media(m) = parse(vod, &u("http://h/x.m3u8")).unwrap() else { panic!() };
    assert!(m.ended, "a VOD playlist can't change");
}

#[test]
fn protected_streams_are_refused() {
    let base = u("http://h/x.m3u8");
    for (what, text) in [
        ("SAMPLE-AES", "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://k\",KEYFORMAT=\"com.apple.streamingkeydelivery\"\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n"),
        ("key format", "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\",KEYFORMAT=\"urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed\"\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n"),
        ("SAMPLE-AES-CTR", "#EXTM3U\n#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES-CTR,URI=\"data:x\",KEYFORMAT=\"com.widevine\"\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n"),
    ] {
        let e = parse(text, &base).unwrap_err().to_string();
        assert!(e.contains("DRM") && e.contains(what), "{what}: {e}");
    }
    for text in ["", "not a playlist", "#EXTM3U\n#EXT-X-ENDLIST\n", "#EXTM3U\n#EXTINF:x,\na.ts\n"] {
        assert!(parse(text, &base).is_err(), "{text:?}");
    }
}

fn encrypt(data: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> Vec<u8> {
    use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};
    let mut buf = data.to_vec();
    buf.resize(data.len() + 16, 0);
    let n = cbc::Encryptor::<aes::Aes128>::new(key.into(), iv.into()).encrypt_padded_mut::<Pkcs7>(&mut buf, data.len()).unwrap().len();
    buf.truncate(n);
    buf
}

#[test]
fn aes_128_cbc_matches_the_standard() {
    // NIST SP 800-38A, F.2.1 (CBC-AES128), first block.
    let h = |s: &str| -> [u8; 16] { hex::decode(s).unwrap().try_into().unwrap() };
    let (key, iv) = (h("2b7e151628aed2a6abf7158809cf4f3c"), h("000102030405060708090a0b0c0d0e0f"));
    let pt = h("6bc1bee22e409f96e93d7e117393172a");
    let ct = encrypt(&pt, &key, &iv);
    assert_eq!(hex::encode(&ct[..16]), "7649abac8119b246cee98e9b12e9197d");
    let mut back = ct.clone();
    decrypt(&mut back, &key, &iv).unwrap();
    assert_eq!(back, pt);
    let mut wrong = ct;
    let r = decrypt(&mut wrong, &key, &sequence_iv(1));
    assert!(r.is_err() || wrong != pt, "the wrong IV doesn't give the plain text");
}

#[test]
fn file_names_follow_what_the_stream_holds() {
    let p = |s: &str| PathBuf::from(s);
    assert_eq!(with_ext(&p("d/video.m3u8"), "ts", ""), p("d/video.ts"));
    assert_eq!(with_ext(&p("d/video.mp4"), "ts", ""), p("d/video.ts"));
    assert_eq!(with_ext(&p("d/show.m3u8"), "m4a", ".audio"), p("d/show.audio.m4a"));
    assert_eq!(with_ext(&p("d/ep.1"), "mp4", ""), p("d/ep.1.mp4"), "a dot in the name isn't an extension to replace");
    assert!(is_playlist_url("https://h/a/index.M3U8?t=1") && !is_playlist_url("https://h/a.mp4?x=.m3u8"));
}

// ---------------------------------------------------------------------------------------
// A local server

pub(crate) struct Req {
    pub(crate) path: String,
    pub(crate) cookie: Option<String>,
    pub(crate) referer: Option<String>,
}

#[derive(Default)]
pub(crate) struct Srv {
    pub(crate) files: Mutex<HashMap<String, Vec<u8>>>,
    redirects: HashMap<String, String>,
    /// Paths answered with this status instead.
    pub(crate) fail: Mutex<HashMap<String, u16>>,
    pub(crate) log: Mutex<Vec<Req>>,
}

impl Srv {
    pub(crate) fn put(&self, path: &str, data: impl Into<Vec<u8>>) {
        self.files.lock().unwrap().insert(path.into(), data.into());
    }

    pub(crate) fn requests(&self, path: &str) -> usize {
        self.log.lock().unwrap().iter().filter(|r| r.path == path).count()
    }
}

async fn handle(State(s): State<Arc<Srv>>, uri: Uri, headers: HeaderMap) -> Response {
    let path = uri.path().to_string();
    let h = |k: header::HeaderName| headers.get(k).and_then(|v| v.to_str().ok()).map(String::from);
    s.log.lock().unwrap().push(Req { path: path.clone(), cookie: h(header::COOKIE), referer: h(header::REFERER) });
    if let Some(to) = s.redirects.get(&path) {
        return Response::builder().status(302).header(header::LOCATION, to).body(Body::empty()).unwrap();
    }
    if let Some(&code) = s.fail.lock().unwrap().get(&path) {
        return Response::builder().status(code).body(Body::empty()).unwrap();
    }
    let Some(data) = s.files.lock().unwrap().get(&path).cloned() else {
        return Response::builder().status(404).body(Body::empty()).unwrap();
    };
    let len = data.len() as u64;
    let range = h(header::RANGE).and_then(|v| {
        let (a, b) = v.strip_prefix("bytes=")?.split_once('-')?;
        Some((a.parse::<u64>().ok()?, b.parse::<u64>().ok()?.min(len - 1)))
    });
    match range {
        Some((a, b)) if a <= b => Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {a}-{b}/{len}"))
            .body(Body::from(data[a as usize..=b as usize].to_vec()))
            .unwrap(),
        _ => Response::builder().body(Body::from(data)).unwrap(),
    }
}

/// The server's address (`http://127.0.0.1:port`).
pub(crate) async fn start(s: Arc<Srv>) -> String {
    let app = Router::new().fallback(handle).with_state(s);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://127.0.0.1:{port}")
}

/// Bytes that differ for every `seed`.
pub(crate) fn data(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u32 * 31 + seed as u32 * 97) as u8 ^ seed).collect()
}

fn out_path(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dm-hls-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("video.m3u8")
}

pub(crate) fn opts() -> Options {
    Options { connections_per_link: 3, max_retries: 2, retry_delay: Duration::from_millis(10), ..Options::default() }
}

pub(crate) fn link() -> Vec<Link> {
    install();
    vec![Link::new("net", LO)]
}

fn install() {
    crate::engine::install_crypto();
}

// ---------------------------------------------------------------------------------------
// Downloading

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_encrypted_stream_through_a_master_playlist() {
    let s = Arc::new(Srv {
        redirects: [("/go".to_string(), "/real/master.m3u8".to_string())].into(),
        ..Default::default()
    });
    let (k1, k2) = ([1u8; 16], [2u8; 16]);
    let iv2: [u8; 16] = core::array::from_fn(|i| 0xa0 + i as u8);
    s.put("/real/k1.key", k1);
    s.put("/keys/k2", k2);
    // Media sequence 7: the first key has no IV, so segment n's is 7 + n.
    let mut want = Vec::new();
    let mut pl = String::from("#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-KEY:METHOD=AES-128,URI=\"../k1.key\"\n");
    for n in 0..8u8 {
        let plain = data(n + 1, 3000 + n as usize * 101);
        let body = match n {
            0..3 => encrypt(&plain, &k1, &sequence_iv(7 + n as u64)),
            3..6 => encrypt(&plain, &k2, &iv2),
            _ => plain.clone(),
        };
        if n == 3 {
            pl += &format!("#EXT-X-KEY:METHOD=AES-128,URI=\"/keys/k2\",IV=0x{}\n", hex::encode(iv2));
        }
        if n == 6 {
            pl += "#EXT-X-KEY:METHOD=NONE\n";
        }
        pl += &format!("#EXTINF:2,\nseg{n}.ts\n");
        s.put(&format!("/real/hi/seg{n}.ts"), body);
        want.extend(plain);
    }
    pl += "#EXT-X-ENDLIST\n";
    s.put("/real/hi/index.m3u8", pl);
    s.put("/real/low/index.m3u8", "#EXTM3U\n#EXTINF:2,\nonly.ts\n#EXT-X-ENDLIST\n");
    s.put("/real/low/only.ts", data(99, 500));
    s.put(
        "/real/master.m3u8",
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=300000\nlow/index.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=900000\nhi/index.m3u8\n",
    );
    let url = format!("{}/go", start(s.clone()).await);

    let info = inspect(&url, &link(), opts()).await.unwrap();
    assert_eq!(info.qualities.len(), 2);
    assert_eq!(info.best, Some(1));
    assert_eq!((info.segments, info.duration, info.encrypted), (8, 16.0, true));

    let out = out_path("aes");
    let sum = download(&url, &out, &link(), opts(), None).await.unwrap();
    assert_eq!(sum.path, out.with_extension("ts"));
    assert_eq!(std::fs::read(&sum.path).unwrap(), want, "decrypted and in order");
    assert_eq!(sum.bytes, want.len() as u64);
    assert!(!parts_dir(&out).exists(), "the segments are cleaned up");
    assert_eq!(s.requests("/real/k1.key"), 1, "a key is fetched once, not per segment (inspect reads playlists only)");

    // Another quality, picked.
    let out = out_path("aes-low");
    let sum = download(&url, &out, &link(), opts(), Some(0)).await.unwrap();
    assert_eq!(std::fs::read(&sum.path).unwrap(), data(99, 500));
    let e = download(&url, &out_path("aes-none"), &link(), opts(), Some(5)).await.unwrap_err();
    assert!(e.to_string().contains("no quality 5"), "{e}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn byte_ranges_and_fragmented_mp4() {
    let s = Arc::new(Srv::default());
    // One file holds two initialization sections and three segments.
    let (i1, a, b, i2, c) = (data(1, 700), data(2, 4000), data(3, 3500), data(4, 650), data(5, 2000));
    let file = [i1.clone(), a.clone(), b.clone(), i2.clone(), c.clone()].concat();
    s.put("/v/all.mp4", file);
    let pl =
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MAP:URI=\"all.mp4\",BYTERANGE=\"700@0\"\n\
         #EXTINF:2,\n#EXT-X-BYTERANGE:4000@700\nall.mp4\n#EXTINF:2,\n#EXT-X-BYTERANGE:3500\nall.mp4\n\
         #EXT-X-MAP:URI=\"all.mp4\",BYTERANGE=\"650@8200\"\n#EXTINF:2,\n#EXT-X-BYTERANGE:2000@8850\nall.mp4\n#EXT-X-ENDLIST\n";
    s.put("/v/index.m3u8", pl);
    let url = format!("{}/v/index.m3u8", start(s.clone()).await);
    let out = out_path("ranges");
    let sum = download(&url, &out, &link(), opts(), None).await.unwrap();
    assert_eq!(sum.path, out.with_extension("mp4"));
    // Each initialization section goes in before the segments that use it.
    assert_eq!(std::fs::read(&sum.path).unwrap(), [i1, a, b, i2, c].concat());

    // A server that sends whole files when asked for a part can't serve this stream.
    let whole = Arc::new(Srv::default());
    whole.put("/v/index.m3u8", "#EXTM3U\n#EXTINF:2,\n#EXT-X-BYTERANGE:10@0\nall.ts\n#EXT-X-ENDLIST\n");
    whole.put("/v/all.ts", data(1, 100));
    let ignore_ranges = Router::new()
        .fallback(|State(s): State<Arc<Srv>>, uri: Uri| async move {
            Response::builder().body(Body::from(s.files.lock().unwrap().get(uri.path()).cloned().unwrap_or_default())).unwrap()
        })
        .with_state(whole);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(l, ignore_ranges).await.unwrap() });
    let e = download(&format!("http://127.0.0.1:{port}/v/index.m3u8"), &out_path("noranges"), &link(), opts(), None)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("parts of one"), "{e}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_and_protected_streams_are_refused_before_any_segment() {
    let s = Arc::new(Srv::default());
    s.put("/live.m3u8", "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:2,\na.ts\n#EXTINF:2,\nb.ts\n");
    s.put("/drm.m3u8", "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\"\n#EXTINF:2,\na.ts\n#EXT-X-ENDLIST\n");
    s.put("/a.ts", data(1, 10));
    let base = start(s.clone()).await;
    for (p, want) in [("/live.m3u8", "live stream"), ("/drm.m3u8", "DRM")] {
        let e = inspect(&format!("{base}{p}"), &link(), opts()).await.unwrap_err();
        assert!(e.to_string().contains(want), "{e}");
        let e = download(&format!("{base}{p}"), &out_path("refused"), &link(), opts(), None).await.unwrap_err();
        assert!(e.to_string().contains(want), "{e}");
    }
    assert_eq!(s.requests("/a.ts"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupted_download_resumes_with_the_segments_it_has() {
    let s = Arc::new(Srv::default());
    let mut pl = String::from("#EXTM3U\n");
    let mut want = Vec::new();
    for n in 0..10u8 {
        pl += &format!("#EXTINF:2,\ns{n}.ts?sig=first\n");
        s.put(&format!("/s{n}.ts"), data(n, 2000));
        want.extend(data(n, 2000));
    }
    s.put("/index.m3u8", pl.clone() + "#EXT-X-ENDLIST\n");
    s.fail.lock().unwrap().insert("/s6.ts".into(), 403);
    let url = format!("{}/index.m3u8", start(s.clone()).await);
    let one = Options { connections_per_link: 1, ..opts() };
    let out = out_path("resume");
    let e = download(&url, &out, &link(), one.clone(), None).await.unwrap_err();
    assert!(matches!(e, Error::Status(403)), "{e}");
    assert!(parts_dir(&out).join("5.seg").exists() && !parts_dir(&out).join("6.seg").exists());

    // The playlist again, with fresh signatures on the addresses: still the same stream.
    s.put("/index.m3u8", pl.replace("sig=first", "sig=second") + "#EXT-X-ENDLIST\n");
    s.fail.lock().unwrap().clear();
    let sum = download(&url, &out, &link(), one.clone(), None).await.unwrap();
    assert_eq!(std::fs::read(&sum.path).unwrap(), want);
    assert_eq!(sum.resumed_bytes, 6 * 2000);
    for n in 0..10 {
        // Only the one that failed is asked for twice.
        assert_eq!(s.requests(&format!("/s{n}.ts")), if n == 6 { 2 } else { 1 }, "s{n}");
    }

    // A different stream at the same place starts over rather than mixing them.
    let out2 = out_path("resume-other");
    std::fs::create_dir_all(parts_dir(&out2)).unwrap();
    std::fs::write(parts_dir(&out2).join("manifest"), "another stream").unwrap();
    std::fs::write(parts_dir(&out2).join("0.seg"), b"stale").unwrap();
    let sum = download(&url, &out2, &link(), one, None).await.unwrap();
    assert_eq!(std::fs::read(&sum.path).unwrap(), want);
    assert_eq!(sum.resumed_bytes, 0);

    // A finished file isn't replaced unless asked.
    let e = download(&url, &out, &link(), opts(), None).await.unwrap_err();
    assert!(matches!(e, Error::Exists(_)), "{e}");
    download(&url, &out, &link(), Options { overwrite: true, ..opts() }, None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cookies_go_only_to_the_playlists_server() {
    let (page, cdn) = (Arc::new(Srv::default()), Arc::new(Srv::default()));
    let (page_url, cdn_url) = (start(page.clone()).await, start(cdn.clone()).await);
    page.put("/key", [7u8; 16]);
    let mut pl = String::from("#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"/key\",IV=0x01\n");
    let mut want = Vec::new();
    for n in 0..4u8 {
        let srv = if n % 2 == 0 { &page } else { &cdn };
        let host = if n % 2 == 0 { "" } else { cdn_url.as_str() };
        pl += &format!("#EXTINF:2,\n{host}/s{n}.ts\n");
        srv.put(&format!("/s{n}.ts"), encrypt(&data(n, 999), &[7u8; 16], &sequence_iv(1)));
        want.extend(data(n, 999));
    }
    page.put("/index.m3u8", pl + "#EXT-X-ENDLIST\n");
    let headers = vec![
        ("Cookie".to_string(), "session=abc".to_string()),
        ("Referer".to_string(), "https://site.example/watch".to_string()),
    ];
    let o = Options { headers, ..opts() };
    let sum = download(&format!("{page_url}/index.m3u8"), &out_path("cookies"), &link(), o, None).await.unwrap();
    assert_eq!(std::fs::read(&sum.path).unwrap(), want);
    for r in page.log.lock().unwrap().iter() {
        assert_eq!(r.cookie.as_deref(), Some("session=abc"), "{}", r.path);
        assert_eq!(r.referer.as_deref(), Some("https://site.example/watch"));
    }
    let cdn_log = cdn.log.lock().unwrap();
    assert_eq!(cdn_log.len(), 2);
    for r in cdn_log.iter() {
        assert_eq!(r.cookie, None, "{}: another server gets no cookie", r.path);
        assert_eq!(r.referer.as_deref(), Some("https://site.example/watch"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn data_caps_and_speed_limits_hold() {
    let s = Arc::new(Srv::default());
    let mut pl = String::from("#EXTM3U\n");
    let mut want = Vec::new();
    for n in 0..40u8 {
        pl += &format!("#EXTINF:1,\ns{n}.ts\n");
        s.put(&format!("/s{n}.ts"), data(n, 20_000));
        want.extend(data(n, 20_000));
    }
    s.put("/index.m3u8", pl + "#EXT-X-ENDLIST\n");
    let url = format!("{}/index.m3u8", start(s.clone()).await);
    install();
    let links = [Link::new("phone", LO), Link::new("wifi", LO2)];

    // The capped network stops; the other finishes.
    let cap = Arc::new(Budget::new(100_000, 0));
    let o = Options { budgets: vec![("phone".into(), cap.clone())], ..opts() };
    let sum = download(&url, &out_path("cap"), &links, o, None).await.unwrap();
    assert_eq!(std::fs::read(&sum.path).unwrap(), want);
    let phone = sum.links.iter().find(|l| l.name == "phone").unwrap();
    assert_eq!(phone.disabled.as_deref(), Some(DATA_CAP_REACHED));
    assert_eq!(cap.spent(), phone.bytes, "every byte the phone brought was charged");
    assert!(phone.bytes >= 100_000 && phone.bytes < 100_000 + 3 * 20_000, "{}", phone.bytes);

    // Only a capped network: it stops, and says why.
    let cap = Arc::new(Budget::new(50_000, 0));
    let o = Options { budgets: vec![("phone".into(), cap.clone())], ..opts() };
    let e = download(&url, &out_path("cap-only"), &links[..1], o, None).await.unwrap_err();
    assert!(e.to_string().ends_with(DATA_CAP_REACHED), "{e}");

    // 800 kB at 400 kB/s: two seconds (the limiter starts empty).
    let limit = Arc::new(crate::RateLimit::new(400_000));
    let t = Instant::now();
    let o = Options { limits: vec![limit], ..opts() };
    download(&url, &out_path("limit"), &links, o, None).await.unwrap();
    let secs = t.elapsed().as_secs_f64();
    assert!(secs > 1.5, "{secs} s");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn separate_sound_without_ffmpeg_is_kept_as_its_own_file() {
    let _g = FFMPEG_TESTS.lock().await;
    let s = Arc::new(Srv::default());
    s.put(
        "/master.m3u8",
        "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\",DEFAULT=YES,URI=\"audio.m3u8\"\n\
         #EXT-X-STREAM-INF:BANDWIDTH=1,AUDIO=\"a\"\nvideo.m3u8\n",
    );
    s.put("/video.m3u8", "#EXTM3U\n#EXTINF:2,\nv0.ts\n#EXTINF:2,\nv1.ts\n#EXT-X-ENDLIST\n");
    s.put("/audio.m3u8", "#EXTM3U\n#EXTINF:2,\na0.aac\n#EXTINF:2,\na1.aac\n#EXT-X-ENDLIST\n");
    for (p, n) in [("/v0.ts", 1), ("/v1.ts", 2), ("/a0.aac", 3), ("/a1.aac", 4)] {
        s.put(p, data(n, 1234));
    }
    let url = format!("{}/master.m3u8", start(s).await);
    *FFMPEG.lock().unwrap() = "dm-test-no-such-ffmpeg";
    let r = download(&url, &out_path("apart"), &link(), opts(), None).await;
    *FFMPEG.lock().unwrap() = "ffmpeg";
    let sum = r.unwrap();
    assert_eq!(sum.path.file_name().unwrap(), "video.ts");
    assert_eq!(sum.also.len(), 1);
    assert_eq!(sum.also[0].file_name().unwrap(), "video.audio.aac");
    assert!(sum.note.as_deref().unwrap().contains("ffmpeg"));
}

/// Tests that depend on whether ffmpeg is found take turns.
pub(crate) static FFMPEG_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ---------------------------------------------------------------------------------------
// Streams ffmpeg makes (CI installs ffmpeg on Linux and runs these)

/// Serve the files of `dir`, and of its folders, at `/`.
pub(crate) async fn serve_dir(dir: &Path) -> (Arc<Srv>, String) {
    fn put_all(s: &Srv, dir: &Path, at: &str) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            let path = format!("{at}/{}", p.file_name().unwrap().to_string_lossy());
            if p.is_dir() {
                put_all(s, &p, &path);
            } else {
                s.put(&path, std::fs::read(&p).unwrap());
            }
        }
    }
    let s = Arc::new(Srv::default());
    put_all(&s, dir, "");
    let base = start(s.clone()).await;
    (s, base)
}

pub(crate) fn run(cmd: &str, args: &[&str], dir: &Path) -> String {
    let o = std::process::Command::new(cmd).args(args).current_dir(dir).output().expect(cmd);
    assert!(o.status.success(), "{cmd} {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// 4 seconds of test picture and tone, as HLS, with `extra` ffmpeg options.
fn make_stream(name: &str, extra: &[&str]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dm-hls-src-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut args = vec![
        "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=duration=4:size=320x240:rate=25", "-f", "lavfi", "-i",
        "sine=frequency=440:duration=4", "-c:v", "libx264", "-g", "25", "-c:a", "aac", "-f", "hls", "-hls_time", "1",
        "-hls_playlist_type", "vod",
    ];
    args.extend_from_slice(extra);
    run("ffmpeg", &args, &dir);
    dir
}

/// (seconds, stream kinds) of a file, by ffprobe.
pub(crate) fn probe(p: &Path) -> (f64, Vec<String>) {
    let out = run(
        "ffprobe",
        &["-v", "error", "-show_entries", "format=duration:stream=codec_type", "-of", "json", &p.to_string_lossy()],
        Path::new("."),
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let secs = v["format"]["duration"].as_str().unwrap().parse().unwrap();
    let kinds = v["streams"].as_array().unwrap().iter().map(|s| s["codec_type"].as_str().unwrap().to_string()).collect();
    (secs, kinds)
}

/// MD5 of every decoded video frame (`input`: a file, or the source playlist, which
/// ffmpeg reads itself).
pub(crate) fn video_md5(input: &Path) -> String {
    let input = input.to_string_lossy();
    let mut args = vec!["-v", "error"];
    if input.ends_with(".m3u8") {
        args.extend(["-allowed_extensions", "ALL"]);
    }
    args.extend(["-i", &input, "-map", "0:v", "-f", "md5", "-"]);
    let out = run("ffmpeg", &args, Path::new("."));
    assert!(out.starts_with("MD5="), "{out}");
    out.trim().to_string()
}

pub(crate) fn about(secs: f64, want: f64) -> bool {
    (secs - want).abs() < 0.3
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ffmpeg"]
async fn ffmpeg_ts_stream_encrypted() {
    let dir = std::env::temp_dir().join(format!("dm-hls-key-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("k.key"), [9u8; 16]).unwrap();
    // No IV given: ffmpeg then uses the segment's sequence number, as the spec says.
    let info = format!("k.key\n{}\n", dir.join("k.key").display());
    std::fs::write(dir.join("keyinfo"), info).unwrap();
    let src = make_stream("ts", &["-hls_key_info_file", &dir.join("keyinfo").to_string_lossy(), "-start_number", "5", "index.m3u8"]);
    std::fs::copy(dir.join("k.key"), src.join("k.key")).unwrap();
    let text = std::fs::read_to_string(src.join("index.m3u8")).unwrap();
    assert!(text.contains("METHOD=AES-128") && text.contains("MEDIA-SEQUENCE:5"), "{text}");
    let (_s, base) = serve_dir(&src).await;
    let sum = download(&format!("{base}/index.m3u8"), &out_path("ff-ts"), &link(), opts(), None).await.unwrap();
    assert_eq!(video_md5(&sum.path), video_md5(&src.join("index.m3u8")), "the same pictures as ffmpeg decodes from the source");
    assert_eq!(sum.path.extension().unwrap(), "ts");
    let (secs, kinds) = probe(&sum.path);
    println!("{}: {secs} s, {kinds:?}", sum.path.display());
    assert!(about(secs, 4.0), "{secs}");
    assert_eq!(kinds, ["video", "audio"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ffmpeg"]
async fn ffmpeg_fmp4_stream() {
    let src = make_stream("fmp4", &["-hls_segment_type", "fmp4", "index.m3u8"]);
    assert!(std::fs::read_to_string(src.join("index.m3u8")).unwrap().contains("#EXT-X-MAP"));
    let (_s, base) = serve_dir(&src).await;
    let sum = download(&format!("{base}/index.m3u8"), &out_path("ff-fmp4"), &link(), opts(), None).await.unwrap();
    assert_eq!(video_md5(&sum.path), video_md5(&src.join("index.m3u8")));
    assert_eq!(sum.path.extension().unwrap(), "mp4");
    let (secs, kinds) = probe(&sum.path);
    println!("{}: {secs} s, {kinds:?}", sum.path.display());
    assert!(about(secs, 4.0), "{secs}");
    assert_eq!(kinds, ["video", "audio"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ffmpeg"]
async fn ffmpeg_single_file_byte_ranges() {
    let src = make_stream("single", &["-hls_flags", "single_file", "index.m3u8"]);
    assert!(std::fs::read_to_string(src.join("index.m3u8")).unwrap().contains("#EXT-X-BYTERANGE"));
    let (_s, base) = serve_dir(&src).await;
    let sum = download(&format!("{base}/index.m3u8"), &out_path("ff-single"), &link(), opts(), None).await.unwrap();
    assert_eq!(video_md5(&sum.path), video_md5(&src.join("index.m3u8")));
    let (secs, kinds) = probe(&sum.path);
    println!("{}: {secs} s, {kinds:?}", sum.path.display());
    assert!(about(secs, 4.0), "{secs}");
    assert_eq!(kinds, ["video", "audio"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ffmpeg"]
async fn ffmpeg_separate_sound_is_joined() {
    let _g = FFMPEG_TESTS.lock().await;
    let src = make_stream(
        "apart",
        &[
            "-map", "0:v", "-map", "1:a", "-var_stream_map", "v:0,agroup:aud a:0,agroup:aud,default:yes", "-master_pl_name",
            "master.m3u8", "-hls_segment_filename", "s%v_%03d.ts", "p%v.m3u8",
        ],
    );
    let master = std::fs::read_to_string(src.join("master.m3u8")).unwrap();
    assert!(master.contains("TYPE=AUDIO") && master.contains("AUDIO=\"group_aud\""), "{master}");
    let (_s, base) = serve_dir(&src).await;
    let info = inspect(&format!("{base}/master.m3u8"), &link(), opts()).await.unwrap();
    assert!(info.ffmpeg && info.qualities.iter().any(|q| q.separate_audio), "{info:?}");
    let sum = download(&format!("{base}/master.m3u8"), &out_path("ff-apart"), &link(), opts(), None).await.unwrap();
    assert_eq!(video_md5(&sum.path), video_md5(&src.join("p0.m3u8")));
    assert_eq!(sum.path.extension().unwrap(), "mp4");
    assert!(sum.also.is_empty() && sum.note.is_none(), "{:?}", sum.note);
    let (secs, kinds) = probe(&sum.path);
    println!("{}: {secs} s, {kinds:?}", sum.path.display());
    assert!(about(secs, 4.0), "{secs}");
    assert_eq!(kinds, ["video", "audio"]);
}
