//! Making a .torrent (BitTorrent v1) from a file or a folder. Plain blocking code: run it
//! off the async runtime. It reports the bytes hashed so far and stops when asked.

use librqbit_sha1_wrapper::{ISha1, Sha1};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub const MIN_PIECE: u32 = 16 * 1024;
pub const MAX_PIECE: u32 = 64 * 1024 * 1024;

/// What to make.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CreateOptions {
    /// The file or folder to share.
    pub path: String,
    /// Tracker addresses, each tried in turn (each its own tier).
    #[serde(default)]
    pub trackers: Vec<String>,
    /// Web seeds (BEP 19): addresses that serve the same files over HTTP.
    #[serde(default)]
    pub web_seeds: Vec<String>,
    #[serde(default)]
    pub comment: Option<String>,
    /// For private trackers that ask for it (it changes the info hash).
    #[serde(default)]
    pub source: Option<String>,
    /// Peers only from the trackers: no DHT, no peer exchange, no local discovery.
    #[serde(default)]
    pub private: bool,
    /// Bytes, a power of two; None: chosen from the size.
    #[serde(default)]
    pub piece_length: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Created {
    pub bytes: Vec<u8>,
    pub name: String,
    pub info_hash: String,
    pub magnet: String,
    pub total: u64,
    pub piece_length: u32,
    pub pieces: usize,
    pub single_file: bool,
}

/// A file to share: its path inside the torrent, where it is, its size.
struct Input {
    parts: Vec<String>,
    path: PathBuf,
    len: u64,
}

/// Bencoded values.
enum B {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<B>),
    Dict(BTreeMap<Vec<u8>, B>),
}

impl B {
    fn str(s: &str) -> B {
        B::Bytes(s.as_bytes().to_vec())
    }

    fn encode(&self, out: &mut Vec<u8>) {
        match self {
            B::Int(i) => out.extend(format!("i{i}e").bytes()),
            B::Bytes(b) => {
                out.extend(format!("{}:", b.len()).bytes());
                out.extend(b);
            }
            B::List(l) => {
                out.push(b'l');
                l.iter().for_each(|v| v.encode(out));
                out.push(b'e');
            }
            // Keys sorted as raw bytes, as bencode wants (a BTreeMap of bytes is).
            B::Dict(d) => {
                out.push(b'd');
                for (k, v) in d {
                    B::Bytes(k.clone()).encode(out);
                    v.encode(out);
                }
                out.push(b'e');
            }
        }
    }
}

fn dict(pairs: Vec<(&str, B)>) -> B {
    B::Dict(pairs.into_iter().map(|(k, v)| (k.as_bytes().to_vec(), v)).collect())
}

/// About 1,000 to 2,000 pieces: 16 KiB for small files, at most 16 MiB.
pub fn piece_length_for(total: u64) -> u32 {
    let mut p = MIN_PIECE;
    while p < 16 * 1024 * 1024 && total / u64::from(p) > 2000 {
        p *= 2;
    }
    p
}

fn name_of(p: &Path) -> Result<String, String> {
    p.file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .ok_or_else(|| format!("{}: the name isn't valid text", p.display()))
}

/// The files of `root` (a folder), sorted by path, skipping links.
fn walk(root: &Path, rel: &mut Vec<String>, out: &mut Vec<Input>) -> Result<(), String> {
    let dir = root.join(rel.iter().collect::<PathBuf>());
    let mut entries: Vec<_> = std::fs::read_dir(&dir).map_err(|e| format!("Can't read {}: {e}", dir.display()))?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let p = e.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else { continue };
        if meta.file_type().is_symlink() {
            continue;
        }
        rel.push(name_of(&p)?);
        if meta.is_dir() {
            walk(root, rel, out)?;
        } else if meta.is_file() {
            out.push(Input { parts: rel.clone(), path: p, len: meta.len() });
        }
        rel.pop();
    }
    Ok(())
}

fn check_url(u: &str, schemes: &[&str], what: &str) -> Result<(), String> {
    match url::Url::parse(u) {
        Ok(p) if schemes.contains(&p.scheme()) => Ok(()),
        _ => Err(format!("{what} {u:?} must start with {}", schemes.iter().map(|s| format!("{s}://")).collect::<Vec<_>>().join(" or "))),
    }
}

/// Make the torrent. `hashed` counts the bytes read so far; setting `cancel` stops it.
pub fn create(o: &CreateOptions, hashed: &AtomicU64, cancel: &AtomicBool) -> Result<Created, String> {
    let root = PathBuf::from(o.path.trim());
    if !root.is_absolute() {
        return Err("Choose the file or folder to share".into());
    }
    let trackers: Vec<&str> = o.trackers.iter().map(|t| t.trim()).filter(|t| !t.is_empty()).collect();
    for t in &trackers {
        check_url(t, &["http", "https", "udp"], "Tracker")?;
    }
    let seeds: Vec<&str> = o.web_seeds.iter().map(|t| t.trim()).filter(|t| !t.is_empty()).collect();
    for s in &seeds {
        check_url(s, &["http", "https"], "Web seed")?;
    }
    if let Some(p) = o.piece_length
        && (!p.is_power_of_two() || !(MIN_PIECE..=MAX_PIECE).contains(&p))
    {
        return Err("The piece size must be a power of two from 16 KiB to 64 MiB".into());
    }
    let meta = std::fs::metadata(&root).map_err(|e| format!("Can't use {}: {e}", root.display()))?;
    let name = name_of(&root)?;
    let single_file = meta.is_file();
    let inputs = if single_file {
        vec![Input { parts: vec![name.clone()], path: root.clone(), len: meta.len() }]
    } else {
        let mut v = Vec::new();
        walk(&root, &mut Vec::new(), &mut v)?;
        v
    };
    let total: u64 = inputs.iter().map(|i| i.len).sum();
    if total == 0 {
        return Err("There's nothing to share: no file there has any data".into());
    }
    let piece_length = o.piece_length.unwrap_or_else(|| piece_length_for(total));

    // Hash the files as one stream, in pieces.
    let mut pieces = Vec::new();
    let mut piece = Sha1::new();
    let mut in_piece = 0u32;
    let mut buf = vec![0u8; 1 << 20];
    for i in &inputs {
        let mut f = std::fs::File::open(&i.path).map_err(|e| format!("Can't read {}: {e}", i.path.display()))?;
        let mut read = 0u64;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            let want = buf.len().min((piece_length - in_piece) as usize);
            let n = f.read(&mut buf[..want]).map_err(|e| format!("Can't read {}: {e}", i.path.display()))?;
            if n == 0 {
                break;
            }
            piece.update(&buf[..n]);
            read += n as u64;
            in_piece += n as u32;
            hashed.fetch_add(n as u64, Ordering::Relaxed);
            if in_piece == piece_length {
                pieces.extend(std::mem::replace(&mut piece, Sha1::new()).finish());
                in_piece = 0;
            }
        }
        if read != i.len {
            return Err(format!("{} changed while it was read", i.path.display()));
        }
    }
    if in_piece > 0 {
        pieces.extend(piece.finish());
    }

    let mut info = vec![
        ("name", B::str(&name)),
        ("piece length", B::Int(i64::from(piece_length))),
        ("pieces", B::Bytes(pieces.clone())),
    ];
    if single_file {
        info.push(("length", B::Int(total as i64)));
    } else {
        info.push((
            "files",
            B::List(
                inputs
                    .iter()
                    .map(|i| dict(vec![("length", B::Int(i.len as i64)), ("path", B::List(i.parts.iter().map(|p| B::str(p)).collect()))]))
                    .collect(),
            ),
        ));
    }
    if o.private {
        info.push(("private", B::Int(1)));
    }
    if let Some(s) = o.source.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        info.push(("source", B::str(s)));
    }
    let mut info_bytes = Vec::new();
    dict(info).encode(&mut info_bytes);
    let mut h = Sha1::new();
    h.update(&info_bytes);
    let info_hash: String = h.finish().iter().map(|b| format!("{b:02x}")).collect();

    // The whole file, with the info dictionary as it was hashed.
    let mut top: Vec<(&str, B)> = vec![("created by", B::str(concat!("dm ", env!("CARGO_PKG_VERSION"))))];
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    top.push(("creation date", B::Int(now as i64)));
    top.push(("encoding", B::str("UTF-8")));
    if let Some(first) = trackers.first() {
        top.push(("announce", B::str(first)));
        top.push(("announce-list", B::List(trackers.iter().map(|t| B::List(vec![B::str(t)])).collect())));
    }
    if let Some(c) = o.comment.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        top.push(("comment", B::str(c)));
    }
    if !seeds.is_empty() {
        top.push(("url-list", B::List(seeds.iter().map(|s| B::str(s)).collect())));
    }
    let mut bytes = Vec::new();
    bytes.push(b'd');
    let mut keys: Vec<(&str, Option<B>)> = top.into_iter().map(|(k, v)| (k, Some(v))).collect();
    keys.push(("info", None));
    keys.sort_by_key(|(k, _)| k.as_bytes().to_vec());
    for (k, v) in keys {
        B::str(k).encode(&mut bytes);
        match v {
            Some(v) => v.encode(&mut bytes),
            None => bytes.extend(&info_bytes),
        }
    }
    bytes.push(b'e');

    let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    let mut magnet = format!("magnet:?xt=urn:btih:{info_hash}&dn={}", enc(&name));
    for t in &trackers {
        magnet.push_str(&format!("&tr={}", enc(t)));
    }
    for s in &seeds {
        magnet.push_str(&format!("&ws={}", enc(s)));
    }
    Ok(Created { bytes, name, info_hash, magnet, total, piece_length, pieces: pieces.len() / 20, single_file })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dm-make-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn data(n: usize, k: usize) -> Vec<u8> {
        (0..n).map(|i| (i * k % 251) as u8).collect()
    }

    #[test]
    fn piece_lengths_grow_with_the_size() {
        assert_eq!(piece_length_for(1), 16 * 1024);
        assert_eq!(piece_length_for(100 << 20), 64 * 1024);
        assert_eq!(piece_length_for(4 << 30), 4 << 20);
        assert_eq!(piece_length_for(1 << 50), 16 << 20);
    }

    /// A folder: files in name order (nested, one empty), links skipped; what librqbit
    /// reads back agrees, info hash included.
    #[test]
    fn a_folder_becomes_a_torrent_librqbit_reads() {
        let d = dir("folder");
        let root = d.join("Album");
        std::fs::create_dir_all(root.join("b sub")).unwrap();
        std::fs::write(root.join("b sub").join("z.bin"), data(70_000, 7)).unwrap();
        std::fs::write(root.join("a.txt"), data(1000, 3)).unwrap();
        std::fs::write(root.join("empty"), b"").unwrap();
        let o = CreateOptions {
            path: root.display().to_string(),
            trackers: vec!["udp://tracker.example:1337/announce".into(), " ".into(), "https://t2.example/announce".into()],
            web_seeds: vec!["https://files.example/album/".into()],
            comment: Some("made by a test".into()),
            source: Some("SRC".into()),
            private: true,
            piece_length: Some(32 * 1024),
        };
        let hashed = AtomicU64::new(0);
        let c = create(&o, &hashed, &AtomicBool::new(false)).unwrap();
        assert_eq!(hashed.load(Ordering::Relaxed), 71_000);
        assert_eq!((c.total, c.pieces, c.single_file, c.name.as_str()), (71_000, 3, false, "Album"));
        let info = crate::torrents::parse_meta(&c.bytes).unwrap();
        assert_eq!(info.info_hash, c.info_hash);
        let files: Vec<(String, u64)> = info.files.iter().map(|f| (f.path.clone(), f.size)).collect();
        let sep = std::path::MAIN_SEPARATOR;
        assert_eq!(files, [("a.txt".into(), 1000), (format!("b sub{sep}z.bin"), 70_000), ("empty".into(), 0)]);
        assert_eq!(info.trackers, ["udp://tracker.example:1337/announce", "https://t2.example/announce"]);
        let t = librqbit::torrent_from_bytes(&c.bytes).unwrap();
        assert!(t.info.data.private);
        let has = |s: &[u8]| c.bytes.windows(s.len()).any(|w| w == s);
        assert!(has(b"7:comment14:made by a test") && has(b"6:source3:SRC") && has(b"8:url-listl28:https://files.example/album/e"));
        assert!(c.magnet.starts_with(&format!("magnet:?xt=urn:btih:{}&dn=Album&tr=udp%3A%2F%2F", c.info_hash)));
        // Piece hashes, by hand: the files as one stream, in 32 KiB pieces.
        let mut all = data(1000, 3);
        all.extend(data(70_000, 7));
        let want: Vec<u8> = all
            .chunks(32 * 1024)
            .flat_map(|p| {
                let mut h = Sha1::new();
                h.update(p);
                h.finish()
            })
            .collect();
        assert_eq!(t.info.data.pieces.as_ref(), &want[..]);
    }

    /// One file, as librqbit makes it: the same info hash.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_file_gives_the_info_hash_librqbit_gives() {
        let d = dir("file");
        let f = d.join("movie.mkv");
        std::fs::write(&f, data(300_000, 13)).unwrap();
        let o = CreateOptions { path: f.display().to_string(), piece_length: Some(64 * 1024), ..Default::default() };
        let c = create(&o, &AtomicU64::new(0), &AtomicBool::new(false)).unwrap();
        let theirs = librqbit::create_torrent(
            &f,
            librqbit::CreateTorrentOptions { name: None, trackers: vec![], piece_length: Some(64 * 1024) },
            &librqbit::spawn_utils::BlockingSpawner::new(1),
        )
        .await
        .unwrap();
        assert_eq!(c.info_hash, theirs.info_hash().as_string());
        assert!(c.single_file);
    }

    #[test]
    fn bad_input_is_refused() {
        let d = dir("bad");
        std::fs::create_dir_all(d.join("nothing")).unwrap();
        std::fs::write(d.join("nothing").join("zero"), b"").unwrap();
        std::fs::write(d.join("one"), b"x").unwrap();
        let run = |o: CreateOptions| create(&o, &AtomicU64::new(0), &AtomicBool::new(false)).unwrap_err();
        let at = |p: &str| CreateOptions { path: d.join(p).display().to_string(), ..Default::default() };
        assert!(run(at("nothing")).contains("nothing to share"));
        assert!(run(at("missing")).starts_with("Can't use"));
        assert!(run(CreateOptions { path: "relative".into(), ..Default::default() }).contains("Choose"));
        assert!(run(CreateOptions { trackers: vec!["ftp://t.example".into()], ..at("one") }).starts_with("Tracker"));
        assert!(run(CreateOptions { web_seeds: vec!["udp://t.example".into()], ..at("one") }).starts_with("Web seed"));
        assert!(run(CreateOptions { piece_length: Some(100_000), ..at("one") }).contains("power of two"));
        let cancel = AtomicBool::new(true);
        assert_eq!(create(&at("one"), &AtomicU64::new(0), &cancel).unwrap_err(), "Cancelled");
    }
}
