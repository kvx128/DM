//! Unpacking finished archives.
//!
//! What can be unpacked is told by the file's name ([`kind_of`]): `.zip`, `.7z`, `.tar`
//! and `.tar.gz`/`.tgz`, `.tar.bz2`/`.tbz2`, `.tar.xz`/`.txz`, `.tar.zst`/`.tzst`, a
//! single compressed file (`.gz`, `.bz2`, `.xz`, `.zst`), and `.rar` through 7-Zip or
//! unrar when one is installed (RAR's own decoder has a licence that doesn't allow
//! building it in). Parts of a split archive other than the first are left alone.
//!
//! Everything else is done here, in pure Rust: the archive is unpacked into a new
//! folder beside it (`name.dmunpack` while it works), then renamed to the archive's
//! name, or, when everything in it is one folder or one file, that one moved up
//! instead. Nothing is ever overwritten: a name already taken gets " (1)" and so on.
//! A failed or stopped unpack leaves nothing behind (and [`remove_leftovers`] clears
//! what one cut short by dm closing left).
//!
//! An archive can't reach outside its folder: each path is cleaned part by part (no
//! `..`, no drive or root; characters Windows can't take become `_`), and links,
//! devices and other special entries are skipped. An archive that would unpack to more
//! than [`RATIO`] times its size (at least [`MIN_CAP`]), or into more than
//! [`MAX_FILES`] files and folders, is stopped: an archive bomb. So is one whose 7z
//! headers or decoders would need more than [`SEVEN_MEMORY`], or whose tar notes (long
//! names, PAX headers, read whole into memory) are longer than [`TAR_NOTE`]. RAR
//! files, unpacked by another program, are watched as it works, and it is stopped at
//! the same limits. Archives with a password are refused, saying so.

use crate::naming::{free_path, free_path_avoiding, safe_file_name};
use std::cell::{Cell, RefCell};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Unpacking may write at most this many times the archive's size…
pub const RATIO: u64 = 1000;
/// …or this much, whichever is more.
pub const MIN_CAP: u64 = 1 << 30;
/// And at most this many files and folders.
pub const MAX_FILES: u64 = 200_000;
/// The memory 7z's headers and decoders may take, in KiB: room for the largest
/// dictionary 7-Zip makes (1536 MiB, at its slowest setting on a 64-bit computer) and
/// the headers. An archive that needs more is refused.
pub const SEVEN_MEMORY: usize = (1536 + 64) * 1024;
/// The longest a tar's note (a long name, a PAX header) may be.
pub const TAR_NOTE: u64 = 1 << 20;

/// How a stream (a tar, or a single file) is compressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Comp {
    Plain,
    Gz,
    Bz2,
    Xz,
    Zst,
}

/// The kinds of archive dm unpacks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Zip,
    SevenZ,
    /// With 7-Zip or unrar, if installed.
    Rar,
    Tar(Comp),
    /// One compressed file, not an archive of several.
    Single(Comp),
}

/// The archive's kind, and its name without the archive's endings ("x.tar.gz" → "x").
pub fn kind_of(name: &str) -> Option<(Kind, String)> {
    let lower = name.to_ascii_lowercase();
    const ENDINGS: &[(&str, Kind)] = &[
        (".tar.gz", Kind::Tar(Comp::Gz)),
        (".tgz", Kind::Tar(Comp::Gz)),
        (".tar.bz2", Kind::Tar(Comp::Bz2)),
        (".tbz2", Kind::Tar(Comp::Bz2)),
        (".tbz", Kind::Tar(Comp::Bz2)),
        (".tar.xz", Kind::Tar(Comp::Xz)),
        (".txz", Kind::Tar(Comp::Xz)),
        (".tar.zst", Kind::Tar(Comp::Zst)),
        (".tzst", Kind::Tar(Comp::Zst)),
        (".tar", Kind::Tar(Comp::Plain)),
        (".zip", Kind::Zip),
        (".7z", Kind::SevenZ),
        (".rar", Kind::Rar),
        (".gz", Kind::Single(Comp::Gz)),
        (".bz2", Kind::Single(Comp::Bz2)),
        (".xz", Kind::Single(Comp::Xz)),
        (".zst", Kind::Single(Comp::Zst)),
    ];
    let (end, kind) = ENDINGS.iter().find(|(e, _)| lower.ends_with(e))?;
    let mut stem = name[..name.len() - end.len()].to_string();
    if *kind == Kind::Rar {
        // "x.part2.rar": a later part of a split archive (the first part unpacks it all).
        let l = stem.to_ascii_lowercase();
        if let Some(p) = l.rfind(".part") {
            let n = &l[p + 5..];
            if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) {
                if n.trim_start_matches('0') != "1" {
                    return None;
                }
                stem.truncate(p);
            }
        }
    }
    let stem = if stem.trim().is_empty() { "unpacked".to_string() } else { stem };
    Some((*kind, stem))
}

/// What [`unpack`] made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unpacked {
    /// The folder (or, for a single file or an archive of one thing, the file or
    /// folder) beside the archive.
    pub path: PathBuf,
    /// Files written.
    pub files: u64,
    pub bytes: u64,
    /// Entries left out: links, devices, names that would leave the folder.
    pub skipped: u64,
}

/// Unpack `archive` beside it (see the module's notes). `progress` is told how far
/// through the archive it has read (0 to 1), now and then; setting `stop` stops it.
/// `taken` says which names beside it are spoken for (downloads that haven't made their
/// file yet): what is unpacked doesn't take them. Blocking: run it on a thread of its own.
pub fn unpack(archive: &Path, stop: &AtomicBool, progress: &dyn Fn(f32), taken: &dyn Fn(&Path) -> bool) -> Result<Unpacked, String> {
    unpack_with(archive, stop, progress, taken, Limits { ratio: RATIO, min_cap: MIN_CAP, files: MAX_FILES })
}

/// The archive-bomb limits (smaller in tests).
pub(crate) struct Limits {
    pub ratio: u64,
    pub min_cap: u64,
    pub files: u64,
}

const STOPPED: &str = "Stopped";

fn bomb() -> String {
    format!("It unpacks to more than {RATIO} times its size: stopped, as it may be an archive bomb")
}

pub(crate) fn unpack_with(archive: &Path, stop: &AtomicBool, progress: &dyn Fn(f32), taken: &dyn Fn(&Path) -> bool, limits: Limits) -> Result<Unpacked, String> {
    let name = archive.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let (kind, stem) = kind_of(&name).ok_or_else(|| format!("{name} isn't an archive dm can unpack"))?;
    let size = fs::metadata(archive).map_err(|e| format!("Couldn't read {name}: {e}"))?.len();
    let parent = archive.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let stem = safe_file_name(&stem).unwrap_or_else(|| "unpacked".into());
    let mut out = Out {
        cap: size.saturating_mul(limits.ratio).max(limits.min_cap),
        max_files: limits.files,
        written: 0,
        files: 0,
        skipped: 0,
        made: None,
        stop,
        progress,
        size: size.max(1),
        last: 0.0,
    };
    let place = |name: &str| free_path_avoiding(&parent.join(name), taken);
    let stopped = |r: Result<(), String>| if stop.load(Ordering::Relaxed) { Err(STOPPED.to_string()) } else { r };
    if let Kind::Single(c) = kind {
        let work = parent.join(format!("{stem}.dmunpack"));
        let r = (|| {
            let mut src = decompress(c, Counted::open(archive, stop)?)?;
            out.file(&work, &mut src)
        })();
        // The file it made: another unpack may have taken `work` first.
        let made = out.made.take();
        return match stopped(r).and_then(|_| {
            let to = place(&stem);
            fs::rename(made.as_ref().ok_or("Nothing was unpacked")?, &to).map_err(|e| e.to_string())?;
            Ok(to)
        }) {
            Ok(path) => Ok(Unpacked { path, files: 1, bytes: out.written, skipped: 0 }),
            Err(e) => {
                if let Some(m) = &made {
                    let _ = fs::remove_file(m);
                }
                Err(e)
            }
        };
    }
    let work = new_dir(parent, &format!("{stem}.dmunpack"))?;
    let r = match kind {
        Kind::Zip => unzip(archive, &work, &mut out),
        Kind::SevenZ => un7z(archive, &work, &mut out),
        Kind::Tar(c) => untar(archive, c, &work, &mut out),
        Kind::Rar => unrar(archive, &work, &mut out),
        Kind::Single(_) => unreachable!(),
    };
    match stopped(r).and_then(|_| finish(&work, &stem, &place)) {
        Ok(path) => Ok(Unpacked { path, files: out.files, bytes: out.written, skipped: out.skipped }),
        Err(e) => {
            let _ = fs::remove_dir_all(&work);
            Err(e)
        }
    }
}

/// A new folder in `parent` named `name`, or "name (1)" and so on if that's taken
/// (another unpack may make the same one at the same moment).
fn new_dir(parent: &Path, name: &str) -> Result<PathBuf, String> {
    for _ in 0..100 {
        let p = free_path(&parent.join(name));
        match fs::create_dir(&p) {
            Ok(()) => return Ok(p),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Couldn't make a folder beside it: {e}")),
        }
    }
    Err("Couldn't make a folder beside it".into())
}

/// Move what was unpacked into `work` to its place beside the archive: one folder or
/// file alone is moved up; else `work` becomes the archive's name.
fn finish(work: &Path, stem: &str, place: &dyn Fn(&str) -> PathBuf) -> Result<PathBuf, String> {
    let entries: Vec<fs::DirEntry> = fs::read_dir(work).map_err(|e| e.to_string())?.collect::<Result<_, _>>().map_err(|e| e.to_string())?;
    if let [one] = entries.as_slice() {
        let to = place(&one.file_name().to_string_lossy());
        fs::rename(one.path(), &to).map_err(|e| e.to_string())?;
        fs::remove_dir(work).map_err(|e| e.to_string())?;
        return Ok(to);
    }
    let to = place(stem);
    fs::rename(work, &to).map_err(|e| e.to_string())?;
    Ok(to)
}

/// Clear what an unpack of `archive` cut short (dm closed, or the computer went off)
/// left beside it: its `.dmunpack` work folders or files. Returns how many.
pub fn remove_leftovers(archive: &Path) -> usize {
    let Some((_, stem)) = archive.file_name().and_then(|n| kind_of(&n.to_string_lossy())) else { return 0 };
    let stem = safe_file_name(&stem).unwrap_or_else(|| "unpacked".into());
    let parent = archive.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let Ok(dir) = fs::read_dir(parent) else { return 0 };
    let ours = |n: &str| {
        let Some(rest) = n.strip_suffix(".dmunpack").and_then(|n| n.strip_prefix(stem.as_str())) else { return false };
        // "x.dmunpack", or "x (3).dmunpack" as `free_path` numbers them.
        rest.is_empty() || rest.strip_prefix(" (").and_then(|r| r.strip_suffix(')')).is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
    };
    dir.filter_map(|e| e.ok())
        .filter(|e| ours(&e.file_name().to_string_lossy()))
        .filter(|e| {
            let p = e.path();
            let dir = e.file_type().is_ok_and(|t| t.is_dir());
            if dir { fs::remove_dir_all(&p) } else { fs::remove_file(&p) }.is_ok()
        })
        .count()
}

/// Where unpacked files go, and the limits they're kept to.
struct Out<'a> {
    cap: u64,
    max_files: u64,
    written: u64,
    /// Files and folders made, and entries skipped.
    files: u64,
    skipped: u64,
    /// The last file made.
    made: Option<PathBuf>,
    stop: &'a AtomicBool,
    progress: &'a dyn Fn(f32),
    /// The archive's size, to tell progress by.
    size: u64,
    last: f32,
}

impl Out<'_> {
    fn count(&mut self) -> Result<(), String> {
        self.files += 1;
        if self.files > self.max_files {
            return Err(format!("It holds more than {} files: stopped, as it may be an archive bomb", self.max_files));
        }
        Ok(())
    }

    /// Make `dir` and the folders above it that are missing, each one counted.
    fn dir(&mut self, dir: &Path) -> Result<(), String> {
        let missing: Vec<&Path> = dir.ancestors().take_while(|a| !a.exists()).collect();
        for d in missing.into_iter().rev() {
            self.count()?;
            fs::create_dir(d).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Write `src` to `path` (a new file; a name already taken gets a number).
    fn file(&mut self, path: &Path, src: &mut dyn Read) -> Result<(), String> {
        self.count()?;
        if let Some(p) = path.parent() {
            self.dir(p)?;
        }
        let path = free_path(path);
        let mut f = File::create_new(&path).map_err(|e| format!("Couldn't write {}: {e}", path.display()))?;
        self.made = Some(path.clone());
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = self.read(src, &mut buf)?;
            if n == 0 {
                break;
            }
            f.write_all(&buf[..n]).map_err(|e| format!("Couldn't write {}: {e}", path.display()))?;
        }
        Ok(())
    }

    /// An entry left out (a link, a name that would leave the folder): its data read
    /// through all the same, within the limits, so it can't be a bomb of its own.
    fn skip(&mut self, src: &mut dyn Read) -> Result<(), String> {
        self.skipped += 1;
        self.count()?;
        self.drain(src)
    }

    /// Read `src` through, within the limits, keeping nothing.
    fn drain(&mut self, src: &mut dyn Read) -> Result<(), String> {
        let mut buf = vec![0u8; 64 * 1024];
        while self.read(src, &mut buf)? > 0 {}
        Ok(())
    }

    /// Read some of an entry's data, within the limits.
    fn read(&mut self, src: &mut dyn Read, buf: &mut [u8]) -> Result<usize, String> {
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return Err(STOPPED.into());
            }
            match src.read(buf) {
                Ok(n) => {
                    self.written += n as u64;
                    if self.written > self.cap {
                        return Err(bomb());
                    }
                    return Ok(n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(read_error(e)),
            }
        }
    }

    /// How far it got, from 0 to 1.
    fn tell(&mut self, p: f32) {
        let p = p.clamp(0.0, 1.0);
        if p - self.last >= 0.01 {
            self.last = p;
            (self.progress)(p);
        }
    }
}

fn read_error(e: io::Error) -> String {
    format!("The archive is damaged or incomplete: {e}")
}

/// `raw` (a path in an archive) made safe to join to the folder, or None if it would
/// leave it (`..`) or has no name left.
pub fn clean_path(raw: &str) -> Option<PathBuf> {
    let mut p = PathBuf::new();
    for part in raw.split(['/', '\\']) {
        match part {
            "" | "." => continue,
            ".." => return None,
            _ => p.push(safe_file_name(part)?),
        }
    }
    (!p.as_os_str().is_empty()).then_some(p)
}

/// A path that names the archive's own top folder ("./", "/"): nothing to make.
fn is_root(raw: &str) -> bool {
    raw.split(['/', '\\']).all(|p| p.is_empty() || p == ".")
}

/// The archive, read through a buffer; reading fails once `stop` is set, so that a
/// library busy with its headers stops too.
struct Counted<'a> {
    f: BufReader<File>,
    stop: &'a AtomicBool,
}

impl<'a> Counted<'a> {
    fn open(p: &Path, stop: &'a AtomicBool) -> Result<Self, String> {
        Ok(Counted { f: BufReader::with_capacity(256 * 1024, File::open(p).map_err(|e| e.to_string())?), stop })
    }
}

impl Read for Counted<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(io::Error::other(STOPPED));
        }
        self.f.read(buf)
    }
}

impl Seek for Counted<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.f.seek(to)
    }
}

/// How far into the archive a reader is, shared with the code writing files.
struct Pos<R>(R, Rc<Cell<u64>>);

impl<R: Read> Read for Pos<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(buf)?;
        self.1.set(self.1.get() + n as u64);
        Ok(n)
    }
}

fn decompress<'a, R: Read + 'a>(c: Comp, r: R) -> Result<Box<dyn Read + 'a>, String> {
    Ok(match c {
        Comp::Plain => Box::new(r),
        Comp::Gz => Box::new(flate2::read::MultiGzDecoder::new(r)),
        Comp::Bz2 => Box::new(bzip2::read::MultiBzDecoder::new(r)),
        Comp::Xz => Box::new(lzma_rust2::XzReader::new(r, true)),
        Comp::Zst => Box::new(ruzstd::decoding::StreamingDecoder::new(r).map_err(|e| format!("Not a zstd file: {e}"))?),
    })
}

const PASSWORD: &str = "It's protected by a password: dm can't unpack it";

fn unzip(archive: &Path, work: &Path, out: &mut Out) -> Result<(), String> {
    let mut z = zip::ZipArchive::new(Counted::open(archive, out.stop)?).map_err(|e| format!("Not a zip file dm can read: {e}"))?;
    for i in 0..z.len() {
        let mut f = z.by_index(i).map_err(|e| match e {
            zip::result::ZipError::UnsupportedArchive(m) if m.to_ascii_lowercase().contains("password") || m.contains("AES") => PASSWORD.into(),
            e => format!("The zip file is damaged or uses something dm can't read: {e}"),
        })?;
        if f.encrypted() {
            return Err(PASSWORD.into());
        }
        let name = f.name().map(|n| n.into_owned()).unwrap_or_default();
        match clean_path(&name) {
            None if f.is_dir() && is_root(&name) => {}
            Some(rel) if f.is_dir() => out.dir(&work.join(rel))?,
            // A link's data is only where it points.
            Some(_) if f.is_symlink() => {
                out.skipped += 1;
                out.count()?;
            }
            Some(rel) => out.file(&work.join(rel), &mut f)?,
            // Zip finds each entry by its offset: no need to read through this one.
            None => {
                out.skipped += 1;
                out.count()?;
            }
        }
        drop(f);
        out.tell((i + 1) as f32 / z.len() as f32);
    }
    Ok(())
}

fn un7z(archive: &Path, work: &Path, out: &mut Out) -> Result<(), String> {
    let pos = Rc::new(Cell::new(0u64));
    let mut r = sevenz_rust2::ArchiveReader::new_with_memory_limit(Counted::open(archive, out.stop)?, sevenz_rust2::Password::empty(), SEVEN_MEMORY)
        .map_err(seven_error)?;
    // Progress by what has been unpacked, of all its files' sizes.
    let total = r.archive().files.iter().map(|f| f.size).sum::<u64>().max(1);
    let mut failed: Option<String> = None;
    let read = r.for_each_entries(|e, src| {
        let mut src = Pos(src, pos.clone());
        let done = match clean_path(e.name()) {
            // A note that a file was deleted (in an update): nothing to make, nothing left
            // out. Read through, in the limits, rather than left to the library to skip.
            _ if e.is_anti_item => out.drain(&mut src),
            None if e.is_directory() && is_root(e.name()) => Ok(()),
            None => out.skip(&mut src),
            Some(rel) if e.is_directory() => out.dir(&work.join(rel)),
            Some(rel) => out.file(&work.join(rel), &mut src),
        };
        out.tell(pos.get() as f32 / total as f32);
        match done {
            Ok(()) => Ok(true),
            Err(m) => {
                failed = Some(m.clone());
                Err(sevenz_rust2::Error::from(io::Error::other(m)))
            }
        }
    });
    match (failed, read) {
        (Some(m), _) => Err(m),
        (None, Err(e)) => Err(seven_error(e)),
        (None, Ok(())) => Ok(()),
    }
}

fn seven_error(e: sevenz_rust2::Error) -> String {
    match e {
        sevenz_rust2::Error::PasswordRequired | sevenz_rust2::Error::MaybeBadPassword(_) => PASSWORD.into(),
        sevenz_rust2::Error::BadSignature(_) => "Not a 7z file".into(),
        sevenz_rust2::Error::MaxMemLimited { .. } => {
            format!("It needs more than {} MiB of memory to unpack: dm doesn't go beyond that", SEVEN_MEMORY / 1024)
        }
        e => format!("The 7z file is damaged or uses something dm can't read: {e}"),
    }
}

fn untar(archive: &Path, c: Comp, work: &Path, out: &mut Out) -> Result<(), String> {
    let pos = Rc::new(Cell::new(0u64));
    let why = Rc::new(RefCell::new(None));
    let src = decompress(c, Pos(Counted::open(archive, out.stop)?, pos.clone()))?;
    // Room for the headers and padding around the files' data.
    let cap = out.cap.saturating_add(out.max_files.saturating_mul(2048));
    let mut t = tar::Archive::new(TarGuard::new(src, out.stop, cap, why.clone()));
    let fail = |e: io::Error| why.borrow_mut().take().unwrap_or_else(|| read_error(e));
    for e in t.entries().map_err(fail)? {
        let mut e = e.map_err(fail)?;
        let kind = e.header().entry_type();
        let name = String::from_utf8_lossy(&e.path_bytes()).into_owned();
        match clean_path(&name) {
            None if kind.is_dir() && is_root(&name) => {}
            Some(rel) if kind.is_dir() => out.dir(&work.join(rel))?,
            Some(rel) if kind.is_file() || kind == tar::EntryType::Continuous => out.file(&work.join(rel), &mut e)?,
            // A git archive's note of its commit: nothing left out.
            _ if kind == tar::EntryType::XGlobalHeader => {}
            // Links, devices: not files. Whatever data they claim is read through.
            _ => out.skip(&mut e)?,
        }
        out.tell(pos.get() as f32 / out.size as f32);
    }
    Ok(())
}

/// A tar stream on its way to the tar crate, watched: it stops when asked, at the size
/// cap, and at a note (long name, long link, PAX header) longer than [`TAR_NOTE`],
/// which the crate would read whole into memory before dm saw the entry. To know where
/// each note is it follows the headers as they pass, read as the crate reads them (its
/// numbers, its checksum, a PAX `size` overriding the next entry's, a GNU sparse file's
/// extension headers); a header it can't read, the crate couldn't either, so that ends
/// the reading rather than leaving the notes after it unwatched.
struct TarGuard<'a, R> {
    r: R,
    stop: &'a AtomicBool,
    cap: u64,
    /// Bytes passed.
    at: u64,
    /// Where the next thing to read starts, and what it is.
    next: u64,
    want: Want,
    /// What has passed of it, and how long it is.
    got: Vec<u8>,
    need: usize,
    /// A PAX header's records, for the entry it describes.
    pax: Option<Vec<u8>>,
    /// A sparse file's data, after its extension headers.
    sparse: u64,
    why: Rc<RefCell<Option<String>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Want {
    Header,
    /// A GNU sparse file's extension header.
    Sparse,
    /// A PAX header's records.
    Pax,
    /// The archive has ended (a block of zeros).
    End,
}

const BLOCK: u64 = 512;

impl<'a, R: Read> TarGuard<'a, R> {
    fn new(r: R, stop: &'a AtomicBool, cap: u64, why: Rc<RefCell<Option<String>>>) -> Self {
        TarGuard { r, stop, cap, at: 0, next: 0, want: Want::Header, got: Vec::new(), need: 512, pax: None, sparse: 0, why }
    }

    fn fail(&self, m: String) -> io::Error {
        *self.why.borrow_mut() = Some(m.clone());
        io::Error::other(m)
    }

    /// Follow the headers through `buf`, which starts at `self.at`.
    fn follow(&mut self, mut buf: &[u8]) -> io::Result<()> {
        let mut at = self.at;
        while self.want != Want::End {
            if at < self.next {
                if buf.is_empty() {
                    break;
                }
                let n = (self.next - at).min(buf.len() as u64) as usize;
                at += n as u64;
                buf = &buf[n..];
                continue;
            }
            if self.got.len() == self.need {
                let was = at;
                self.step()?;
                // Each step moves on: what comes next is never behind what has passed.
                if self.want != Want::End && self.next < was {
                    return Err(io::Error::other("tar headers out of order"));
                }
                continue;
            }
            if buf.is_empty() {
                break;
            }
            let n = (self.need - self.got.len()).min(buf.len());
            self.got.extend_from_slice(&buf[..n]);
            at += n as u64;
            buf = &buf[n..];
        }
        Ok(())
    }

    /// Expect `need` bytes of `want` at `next`.
    fn expect(&mut self, want: Want, next: u64, need: usize) {
        self.want = want;
        self.next = next;
        self.need = need;
        self.got.clear();
    }

    /// What was wanted has all passed: what comes after it.
    fn step(&mut self) -> io::Result<()> {
        let at = self.next;
        let after = at.checked_add(BLOCK).ok_or_else(overflow)?;
        match self.want {
            Want::End => {}
            Want::Pax => {
                let data = round_block(self.got.len() as u64)?;
                self.pax = Some(std::mem::take(&mut self.got));
                self.expect(Want::Header, at.checked_add(data).ok_or_else(overflow)?, 512);
            }
            Want::Sparse => {
                if self.got[504] == 1 {
                    self.expect(Want::Sparse, after, 512);
                } else {
                    self.expect(Want::Header, after.checked_add(self.sparse).ok_or_else(overflow)?, 512);
                }
            }
            Want::Header => {
                let h = std::mem::take(&mut self.got);
                if h.iter().all(|&b| b == 0) {
                    self.want = Want::End;
                    return Ok(());
                }
                let sum: u32 = h[..148].iter().chain(&h[156..]).map(|&b| u32::from(b)).sum::<u32>() + 8 * 32;
                if tar_octal(&h[148..156]).map(|c| c as u32) != Some(sum) {
                    return Err(io::Error::other("archive header checksum mismatch"));
                }
                let kind = h[156];
                let note = matches!(kind, b'L' | b'K' | b'x' | b'g');
                let ustar = &h[257..263] == b"ustar\0" && &h[263..265] == b"00";
                let gnu = &h[257..263] == b"ustar " && &h[263..265] == b" \0";
                let mut size = tar_number(&h[124..136]).ok_or_else(|| io::Error::other("tar header size isn't a number"))?;
                // The crate reads these whole; anything else it hands on, taking the PAX
                // records with it (their size counts unless it's a note itself).
                let read_whole = (ustar || gnu) && matches!(kind, b'L' | b'K' | b'x');
                if read_whole && size > TAR_NOTE {
                    return Err(self.fail(format!("It has a note of {size} bytes, more than dm reads: stopped, as it may be an archive bomb")));
                }
                if !read_whole && let Some(s) = self.pax.take().filter(|_| !note).as_deref().and_then(pax_size) {
                    size = s;
                }
                let data = round_block(size)?;
                if read_whole && kind == b'x' {
                    if self.pax.is_some() {
                        return Err(io::Error::other("two pax extensions entries describing the same member"));
                    }
                    self.expect(Want::Pax, after, size as usize);
                } else if kind == b'S' && gnu && h[482] == 1 {
                    self.sparse = data;
                    self.expect(Want::Sparse, after, 512);
                } else {
                    self.expect(Want::Header, after.checked_add(data).ok_or_else(overflow)?, 512);
                }
            }
        }
        Ok(())
    }
}

fn overflow() -> io::Error {
    io::Error::other("size overflow")
}

/// `n` rounded up to whole blocks.
fn round_block(n: u64) -> io::Result<u64> {
    Ok(n.checked_add(BLOCK - 1).ok_or_else(overflow)? & !(BLOCK - 1))
}

/// A PAX header's `size`, as the tar crate reads it.
fn pax_size(records: &[u8]) -> Option<u64> {
    for r in tar::PaxExtensions::new(records) {
        let r = r.ok()?;
        if r.key() != Ok("size") {
            continue;
        }
        return r.value().ok()?.parse().ok();
    }
    None
}

/// A number in a tar header, as the tar crate reads it: big-endian binary (its last 8
/// bytes) when the high bit is set, else octal.
fn tar_number(f: &[u8]) -> Option<u64> {
    if f[0] & 0x80 == 0 {
        return tar_octal(f);
    }
    let (first, rest) = if f.len() == 8 { (u64::from(f[0] ^ 0x80), &f[1..]) } else { (0, &f[f.len() - 8..]) };
    Some(rest.iter().fold(first, |n, &b| (n << 8) | u64::from(b)))
}

/// An octal number in a tar header: up to the first NUL, spaces trimmed.
fn tar_octal(f: &[u8]) -> Option<u64> {
    let f = f.iter().position(|&b| b == 0).map_or(f, |i| &f[..i]);
    u64::from_str_radix(std::str::from_utf8(f).ok()?.trim(), 8).ok()
}

impl<R: Read> Read for TarGuard<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(self.fail(STOPPED.into()));
        }
        let n = self.r.read(buf)?;
        self.follow(&buf[..n])?;
        self.at += n as u64;
        if self.at > self.cap {
            return Err(self.fail(bomb()));
        }
        Ok(n)
    }
}

/// A program that unpacks RAR files here, if one is installed: 7-Zip, else unrar.
pub fn rar_tool() -> Option<(PathBuf, bool)> {
    let mut seven: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        for var in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
            if let Some(d) = std::env::var_os(var) {
                seven.push(Path::new(&d).join("7-Zip").join("7z.exe"));
            }
        }
    }
    let on_path = |exe: &str| -> Option<PathBuf> {
        let exe = if cfg!(windows) { format!("{exe}.exe") } else { exe.to_string() };
        std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(&exe)).find(|p| p.is_file())
    };
    seven.into_iter().find(|p| p.is_file()).or_else(|| ["7zz", "7z"].iter().find_map(|e| on_path(e))).map(|p| (p, true)).or_else(|| on_path("unrar").map(|p| (p, false)))
}

/// How often what the RAR tool has written is measured.
const RAR_LOOK: Duration = Duration::from_millis(500);

fn unrar(archive: &Path, work: &Path, out: &mut Out) -> Result<(), String> {
    let (tool, seven) = rar_tool().ok_or("RAR files need 7-Zip or unrar installed: dm can't unpack them by itself")?;
    let mut cmd = Command::new(&tool);
    if seven {
        // -p: a password that is surely wrong, so an archive that needs one fails
        // rather than asking for it.
        cmd.arg("x").arg("-y").arg("-bd").arg("-pdm-no-password").arg(format!("-o{}", work.display())).arg(archive);
    } else {
        let mut to = work.as_os_str().to_owned();
        to.push(std::path::MAIN_SEPARATOR_STR);
        cmd.arg("x").arg("-y").arg("-p-").arg("-idq").arg(archive).arg(to);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Couldn't run {}: {e}", tool.display()))?;
    let mut said = child.stderr.take();
    let said = std::thread::spawn(move || {
        let mut v = Vec::new();
        if let Some(s) = said.as_mut() {
            let _ = s.read_to_end(&mut v);
        }
        v
    });
    // Watched as it works: stopped when asked, and at the limits.
    let mut looked = Instant::now();
    let status = loop {
        let end = match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if out.stop.load(Ordering::Relaxed) => Some(STOPPED.to_string()),
            Ok(None) if looked.elapsed() >= RAR_LOOK => {
                looked = Instant::now();
                let (files, bytes) = tally(work);
                if bytes > out.cap {
                    Some(bomb())
                } else if files > out.max_files {
                    Some(format!("It holds more than {} files: stopped, as it may be an archive bomb", out.max_files))
                } else {
                    None
                }
            }
            Ok(None) => None,
            Err(e) => Some(e.to_string()),
        };
        if let Some(e) = end {
            let _ = child.kill();
            // Waited for, so that its files are let go before they're removed.
            let _ = child.wait();
            return Err(e);
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let said = said.join().unwrap_or_default();
    if !status.success() {
        let err = String::from_utf8_lossy(&said).to_ascii_lowercase();
        if err.contains("password") || err.contains("encrypted") {
            return Err(PASSWORD.into());
        }
        let last = String::from_utf8_lossy(&said).lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
        let name = tool.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        return Err(format!("{name} couldn't unpack it ({status}){}", if last.is_empty() { String::new() } else { format!(": {last}") }));
    }
    // What the tool made, counted, with anything that isn't a plain file or folder
    // (a link) taken out again.
    let mut stack = vec![work.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).map_err(|e| e.to_string())? {
            let e = e.map_err(|e| e.to_string())?;
            let t = e.file_type().map_err(|e| e.to_string())?;
            if t.is_dir() {
                out.count()?;
                stack.push(e.path());
            } else if t.is_file() {
                out.count()?;
                out.written += fs::symlink_metadata(e.path()).map(|m| m.len()).unwrap_or(0);
                if out.written > out.cap {
                    return Err(bomb());
                }
            } else {
                let _ = fs::remove_file(e.path()).or_else(|_| fs::remove_dir(e.path()));
                out.skipped += 1;
            }
        }
    }
    Ok(())
}

/// The files and folders under `dir`, and their bytes.
fn tally(dir: &Path) -> (u64, u64) {
    let (mut files, mut bytes) = (0, 0);
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            files += 1;
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(e.path()),
                // Asked of the file itself: on Windows a folder listing's sizes can be
                // stale while the file is being written.
                _ => bytes += fs::symlink_metadata(e.path()).map(|m| m.len()).unwrap_or(0),
            }
        }
    }
    (files, bytes)
}

#[cfg(test)]
#[path = "unpack_tests.rs"]
mod tests;
