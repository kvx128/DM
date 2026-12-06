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
//! A failed or stopped unpack leaves nothing behind.
//!
//! An archive can't reach outside its folder: each path is cleaned part by part (no
//! `..`, no drive or root; characters Windows can't take become `_`), and links,
//! devices and other special entries are skipped. An archive that would unpack to more
//! than [`RATIO`] times its size (at least [`MIN_CAP`]), or into more than
//! [`MAX_FILES`] files, is stopped: an archive bomb. Archives with a password are
//! refused, saying so.

use crate::naming::{free_path, safe_file_name};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

/// Unpacking may write at most this many times the archive's size…
pub const RATIO: u64 = 1000;
/// …or this much, whichever is more.
pub const MIN_CAP: u64 = 1 << 30;
/// And at most this many files and folders.
pub const MAX_FILES: u64 = 200_000;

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
/// Blocking: run it on a thread of its own.
pub fn unpack(archive: &Path, stop: &AtomicBool, progress: &dyn Fn(f32)) -> Result<Unpacked, String> {
    unpack_with(archive, stop, progress, Limits { ratio: RATIO, min_cap: MIN_CAP, files: MAX_FILES })
}

/// The archive-bomb limits (smaller in tests).
pub(crate) struct Limits {
    pub ratio: u64,
    pub min_cap: u64,
    pub files: u64,
}

pub(crate) fn unpack_with(archive: &Path, stop: &AtomicBool, progress: &dyn Fn(f32), limits: Limits) -> Result<Unpacked, String> {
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
        stop,
        progress,
        size: size.max(1),
        last: 0.0,
    };
    let work = free_path(&parent.join(format!("{stem}.dmunpack")));
    if let Kind::Single(c) = kind {
        let r = (|| {
            let mut src = decompress(c, Counted::open(archive)?)?;
            out.file(&work, &mut src)
        })();
        return match r.and_then(|_| {
            let to = free_path(&parent.join(&stem));
            fs::rename(&work, &to).map_err(|e| e.to_string())?;
            Ok(to)
        }) {
            Ok(path) => Ok(Unpacked { path, files: 1, bytes: out.written, skipped: 0 }),
            Err(e) => {
                let _ = fs::remove_file(&work);
                Err(e)
            }
        };
    }
    fs::create_dir(&work).map_err(|e| format!("Couldn't make a folder beside it: {e}"))?;
    let r = match kind {
        Kind::Zip => unzip(archive, &work, &mut out),
        Kind::SevenZ => un7z(archive, &work, &mut out),
        Kind::Tar(c) => untar(archive, c, &work, &mut out),
        Kind::Rar => unrar(archive, &work, &mut out),
        Kind::Single(_) => unreachable!(),
    }
    .and_then(|_| finish(&work, parent, &stem));
    match r {
        Ok(path) => Ok(Unpacked { path, files: out.files, bytes: out.written, skipped: out.skipped }),
        Err(e) => {
            let _ = fs::remove_dir_all(&work);
            Err(e)
        }
    }
}

/// Move what was unpacked into `work` to its place beside the archive: one folder or
/// file alone is moved up; else `work` becomes the archive's name.
fn finish(work: &Path, parent: &Path, stem: &str) -> Result<PathBuf, String> {
    let entries: Vec<fs::DirEntry> = fs::read_dir(work).map_err(|e| e.to_string())?.collect::<Result<_, _>>().map_err(|e| e.to_string())?;
    if let [one] = entries.as_slice() {
        let to = free_path(&parent.join(one.file_name()));
        fs::rename(one.path(), &to).map_err(|e| e.to_string())?;
        fs::remove_dir(work).map_err(|e| e.to_string())?;
        return Ok(to);
    }
    let to = free_path(&parent.join(stem));
    fs::rename(work, &to).map_err(|e| e.to_string())?;
    Ok(to)
}

/// Where unpacked files go, and the limits they're kept to.
struct Out<'a> {
    cap: u64,
    max_files: u64,
    written: u64,
    files: u64,
    skipped: u64,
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

    fn dir(&mut self, path: &Path) -> Result<(), String> {
        self.count()?;
        fs::create_dir_all(path).map_err(|e| e.to_string())
    }

    /// Write `src` to `path` (a new file; a name already taken gets a number).
    fn file(&mut self, path: &Path, src: &mut dyn Read) -> Result<(), String> {
        self.count()?;
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        let path = free_path(path);
        let mut f = File::create_new(&path).map_err(|e| format!("Couldn't write {}: {e}", path.display()))?;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return Err("Stopped".into());
            }
            let n = match src.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(read_error(e)),
            };
            self.written += n as u64;
            if self.written > self.cap {
                return Err(format!(
                    "It unpacks to more than {RATIO} times its size: stopped, as it may be an archive bomb"
                ));
            }
            f.write_all(&buf[..n]).map_err(|e| format!("Couldn't write {}: {e}", path.display()))?;
        }
        Ok(())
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

/// The archive, read through a buffer.
struct Counted {
    f: BufReader<File>,
}

impl Counted {
    fn open(p: &Path) -> Result<Self, String> {
        Ok(Counted { f: BufReader::with_capacity(256 * 1024, File::open(p).map_err(|e| e.to_string())?) })
    }
}

impl Read for Counted {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.f.read(buf)
    }
}

impl Seek for Counted {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.f.seek(to)
    }
}

/// How far into the archive a reader is, shared with the code writing files.
struct Pos<R>(R, std::rc::Rc<std::cell::Cell<u64>>);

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
    let mut z = zip::ZipArchive::new(Counted::open(archive)?).map_err(|e| format!("Not a zip file dm can read: {e}"))?;
    for i in 0..z.len() {
        let mut f = z.by_index(i).map_err(|e| match e {
            zip::result::ZipError::UnsupportedArchive(m) if m.to_ascii_lowercase().contains("password") || m.contains("AES") => PASSWORD.into(),
            e => format!("The zip file is damaged or uses something dm can't read: {e}"),
        })?;
        if f.encrypted() {
            return Err(PASSWORD.into());
        }
        let name = f.name().map(|n| n.into_owned()).unwrap_or_default();
        let Some(rel) = clean_path(&name) else {
            out.skipped += 1;
            continue;
        };
        if f.is_dir() {
            out.dir(&work.join(rel))?;
        } else if f.is_symlink() {
            out.skipped += 1;
        } else {
            out.file(&work.join(rel), &mut f)?;
        }
        drop(f);
        out.tell((i + 1) as f32 / z.len() as f32);
    }
    Ok(())
}

fn un7z(archive: &Path, work: &Path, out: &mut Out) -> Result<(), String> {
    let pos = std::rc::Rc::new(std::cell::Cell::new(0u64));
    let mut r = sevenz_rust2::ArchiveReader::new(Counted::open(archive)?, sevenz_rust2::Password::empty()).map_err(seven_error)?;
    // Progress by what has been unpacked, of all its files' sizes.
    let total = r.archive().files.iter().map(|f| f.size).sum::<u64>().max(1);
    let mut failed: Option<String> = None;
    let read = r.for_each_entries(|e, src| {
        let mut src = Pos(src, pos.clone());
        let done = match clean_path(e.name()) {
            _ if e.is_anti_item => Ok(()),
            None => {
                out.skipped += 1;
                Ok(())
            }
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
        e => format!("The 7z file is damaged or uses something dm can't read: {e}"),
    }
}

fn untar(archive: &Path, c: Comp, work: &Path, out: &mut Out) -> Result<(), String> {
    let pos = std::rc::Rc::new(std::cell::Cell::new(0u64));
    let src = decompress(c, Pos(Counted::open(archive)?, pos.clone()))?;
    let mut t = tar::Archive::new(src);
    for e in t.entries().map_err(read_error)? {
        let mut e = e.map_err(read_error)?;
        let kind = e.header().entry_type();
        let name = String::from_utf8_lossy(&e.path_bytes()).into_owned();
        match clean_path(&name) {
            Some(rel) if kind.is_dir() => out.dir(&work.join(rel))?,
            Some(rel) if kind.is_file() || kind == tar::EntryType::Continuous => out.file(&work.join(rel), &mut e)?,
            // Links, devices, the archive's own notes: not files.
            _ => out.skipped += 1,
        }
        out.tell(pos.get() as f32 / out.size as f32);
    }
    Ok(())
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
    let run = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).output().map_err(|e| format!("Couldn't run {}: {e}", tool.display()))?;
    if !run.status.success() {
        let err = String::from_utf8_lossy(&run.stderr).to_ascii_lowercase();
        if err.contains("password") || err.contains("encrypted") {
            return Err(PASSWORD.into());
        }
        let last = String::from_utf8_lossy(&run.stderr).lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
        let name = tool.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        return Err(format!("{name} couldn't unpack it ({}){}", run.status, if last.is_empty() { String::new() } else { format!(": {last}") }));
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
                out.written += e.metadata().map(|m| m.len()).unwrap_or(0);
            } else {
                let _ = fs::remove_file(e.path()).or_else(|_| fs::remove_dir(e.path()));
                out.skipped += 1;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "unpack_tests.rs"]
mod tests;
