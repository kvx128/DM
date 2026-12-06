use super::*;
use std::io::Cursor;
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;
use zip::write::SimpleFileOptions;

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dm-unpack-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn go(archive: &Path) -> Result<Unpacked, String> {
    unpack(archive, &AtomicBool::new(false), &|_| {}, &|_| false)
}

/// Every file under `d`, as "relative/path=contents", sorted.
fn listing(d: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![d.to_path_buf()];
    while let Some(p) = stack.pop() {
        for e in fs::read_dir(&p).unwrap() {
            let e = e.unwrap();
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
            } else {
                let rel = e.path().strip_prefix(d).unwrap().to_string_lossy().replace('\\', "/");
                out.push(format!("{rel}={}", String::from_utf8_lossy(&fs::read(e.path()).unwrap())));
            }
        }
    }
    out.sort();
    out
}

/// Names directly in `d`, sorted.
fn names(d: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

fn make_zip(path: &Path, files: &[(&str, &[u8])]) {
    let mut z = zip::ZipWriter::new(File::create(path).unwrap());
    for (n, data) in files {
        if n.ends_with('/') {
            z.add_directory(*n, SimpleFileOptions::default()).unwrap();
        } else {
            z.start_file(*n, SimpleFileOptions::default()).unwrap();
            z.write_all(data).unwrap();
        }
    }
    z.finish().unwrap();
}

fn tar_bytes(files: &[(&str, &[u8])], link: bool) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for (n, data) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        b.append_data(&mut h, n, *data).unwrap();
    }
    if link {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        b.append_link(&mut h, "pkg/link", "/etc/passwd").unwrap();
    }
    b.into_inner().unwrap()
}

fn compress(c: Comp, data: &[u8]) -> Vec<u8> {
    match c {
        Comp::Plain => data.to_vec(),
        Comp::Gz => {
            let mut w = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            w.write_all(data).unwrap();
            w.finish().unwrap()
        }
        Comp::Bz2 => {
            let mut w = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
            w.write_all(data).unwrap();
            w.finish().unwrap()
        }
        Comp::Xz => {
            let mut w = lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::with_preset(1)).unwrap();
            w.write_all(data).unwrap();
            w.finish().unwrap()
        }
        Comp::Zst => ruzstd::encoding::compress_to_vec(Cursor::new(data.to_vec()), ruzstd::encoding::CompressionLevel::Fastest),
    }
}

#[test]
fn kinds_by_name() {
    let k = |n: &str| kind_of(n);
    assert_eq!(k("a.zip"), Some((Kind::Zip, "a".into())));
    assert_eq!(k("My Files.ZIP"), Some((Kind::Zip, "My Files".into())));
    assert_eq!(k("x.tar.gz"), Some((Kind::Tar(Comp::Gz), "x".into())));
    assert_eq!(k("x.tgz"), Some((Kind::Tar(Comp::Gz), "x".into())));
    assert_eq!(k("x.tar.bz2"), Some((Kind::Tar(Comp::Bz2), "x".into())));
    assert_eq!(k("x.txz"), Some((Kind::Tar(Comp::Xz), "x".into())));
    assert_eq!(k("x.tar.zst"), Some((Kind::Tar(Comp::Zst), "x".into())));
    assert_eq!(k("x.tar"), Some((Kind::Tar(Comp::Plain), "x".into())));
    assert_eq!(k("x.7z"), Some((Kind::SevenZ, "x".into())));
    assert_eq!(k("notes.txt.gz"), Some((Kind::Single(Comp::Gz), "notes.txt".into())));
    assert_eq!(k("disk.img.xz"), Some((Kind::Single(Comp::Xz), "disk.img".into())));
    assert_eq!(k("film.rar"), Some((Kind::Rar, "film".into())));
    assert_eq!(k("film.part1.rar"), Some((Kind::Rar, "film".into())));
    assert_eq!(k("film.part001.rar"), Some((Kind::Rar, "film".into())));
    // Later parts of a split archive, and what isn't an archive.
    for n in ["film.part2.rar", "film.part010.rar", "x.7z.001", "x.zip.002", "x.iso", "x.exe", "zip", "x.gz.part"] {
        assert_eq!(k(n), None, "{n}");
    }
    assert_eq!(k(".zip"), Some((Kind::Zip, "unpacked".into())));
}

#[test]
fn paths_stay_inside() {
    let c = |s: &str| clean_path(s).map(|p| p.to_string_lossy().replace('\\', "/"));
    assert_eq!(c("a/b/c.txt").as_deref(), Some("a/b/c.txt"));
    assert_eq!(c("/etc/passwd").as_deref(), Some("etc/passwd"));
    assert_eq!(c("./a/./b").as_deref(), Some("a/b"));
    assert_eq!(c("a\\b").as_deref(), Some("a/b"));
    assert_eq!(c("C:\\Windows\\x.dll").as_deref(), Some("C_/Windows/x.dll"));
    assert_eq!(c("a/b:c?.txt").as_deref(), Some("a/b_c_.txt"));
    assert_eq!(c("dir/CON.txt").as_deref(), Some("dir/_CON.txt"));
    for bad in ["../x", "a/../../x", "a/..", "..\\x", "", "/", "./.", "a/. /b/.."] {
        assert_eq!(c(bad), None, "{bad:?}");
    }
}

#[test]
fn unzips_into_a_folder_named_for_it() {
    let d = dir("zip");
    let a = d.join("bundle.zip");
    make_zip(&a, &[("readme.txt", b"hello"), ("docs/", b""), ("docs/guide.md", b"# guide"), ("bin/tool", b"\x7fELF")]);
    let u = go(&a).unwrap();
    assert_eq!(u.path, d.join("bundle"));
    // Files and folders: "bin", which no entry names, is made and counted too.
    assert_eq!((u.files, u.bytes, u.skipped), (5, 16, 0));
    assert_eq!(listing(&u.path), ["bin/tool=\u{7f}ELF", "docs/guide.md=# guide", "readme.txt=hello"]);
    // The archive stays; nothing else is left beside it.
    assert_eq!(names(&d), ["bundle", "bundle.zip"]);
    // Again: a new name, nothing overwritten.
    fs::write(u.path.join("readme.txt"), "mine").unwrap();
    let again = go(&a).unwrap();
    assert_eq!(again.path, d.join("bundle (1)"));
    assert_eq!(fs::read_to_string(d.join("bundle").join("readme.txt")).unwrap(), "mine");
}

#[test]
fn one_folder_inside_is_moved_up() {
    let d = dir("one");
    let a = d.join("project-1.2.zip");
    make_zip(&a, &[("project-1.2/", b""), ("project-1.2/a.txt", b"a"), ("project-1.2/src/b.rs", b"b")]);
    let u = go(&a).unwrap();
    assert_eq!(u.path, d.join("project-1.2"));
    assert_eq!(listing(&u.path), ["a.txt=a", "src/b.rs=b"]);
    // One file alone, too.
    let a = d.join("single.zip");
    make_zip(&a, &[("only.bin", b"x")]);
    assert_eq!(go(&a).unwrap().path, d.join("only.bin"));
    assert_eq!(names(&d), ["only.bin", "project-1.2", "project-1.2.zip", "single.zip"]);
}

#[test]
fn hostile_entries_are_left_out() {
    let d = dir("hostile");
    let a = d.join("evil.zip");
    let mut z = zip::ZipWriter::new(File::create(&a).unwrap());
    for (n, data) in [("../escaped.txt", "x"), ("a/../../escaped2.txt", "x"), ("/rooted.txt", "r"), ("ok.txt", "ok"), ("dup.txt", "1")] {
        z.start_file(n, SimpleFileOptions::default()).unwrap();
        z.write_all(data.as_bytes()).unwrap();
    }
    z.add_symlink("link", "/etc/passwd", SimpleFileOptions::default()).unwrap();
    z.finish().unwrap();
    let u = go(&a).unwrap();
    assert_eq!(u.skipped, 3, "{u:?}");
    assert_eq!(listing(&u.path), ["dup.txt=1", "ok.txt=ok", "rooted.txt=r"]);
    assert_eq!(names(&d), ["evil", "evil.zip"], "nothing outside the new folder");
    assert!(!d.parent().unwrap().join("escaped.txt").exists());
}

#[test]
fn tars_with_every_compression() {
    let files: &[(&str, &[u8])] = &[("pkg/a.txt", b"alpha"), ("pkg/sub/b.txt", b"beta"), ("top.txt", b"t")];
    let tar = tar_bytes(files, true);
    for (c, ext) in [(Comp::Plain, "tar"), (Comp::Gz, "tar.gz"), (Comp::Bz2, "tar.bz2"), (Comp::Xz, "tar.xz"), (Comp::Zst, "tzst")] {
        let d = dir(&format!("tar-{ext}"));
        let a = d.join(format!("src.{ext}"));
        fs::write(&a, compress(c, &tar)).unwrap();
        let u = go(&a).unwrap_or_else(|e| panic!("{ext}: {e}"));
        assert_eq!(u.path, d.join("src"), "{ext}");
        assert_eq!(listing(&u.path), ["pkg/a.txt=alpha", "pkg/sub/b.txt=beta", "top.txt=t"], "{ext}");
        assert_eq!(u.skipped, 1, "{ext}: the link isn't made");
    }
}

#[test]
fn single_compressed_files() {
    let body = b"line one\nline two\n".repeat(100);
    for (c, ext) in [(Comp::Gz, "gz"), (Comp::Bz2, "bz2"), (Comp::Xz, "xz"), (Comp::Zst, "zst")] {
        let d = dir(&format!("single-{ext}"));
        let a = d.join(format!("log.txt.{ext}"));
        fs::write(&a, compress(c, &body)).unwrap();
        let u = go(&a).unwrap_or_else(|e| panic!("{ext}: {e}"));
        assert_eq!(u.path, d.join("log.txt"), "{ext}");
        assert_eq!(fs::read(&u.path).unwrap(), body, "{ext}");
        assert_eq!(names(&d), ["log.txt".to_string(), format!("log.txt.{ext}")]);
    }
}

#[test]
fn sevenz() {
    let d = dir("7z");
    let src = d.join("src");
    fs::create_dir_all(src.join("inner")).unwrap();
    fs::write(src.join("x.txt"), "ex").unwrap();
    fs::write(src.join("inner").join("y.txt"), "why").unwrap();
    let a = d.join("pack.7z");
    sevenz_rust2::compress_to_path(&src, &a).unwrap();
    fs::remove_dir_all(&src).unwrap();
    let seen = Mutex::new(Vec::new());
    let u = unpack(&a, &AtomicBool::new(false), &|p| seen.lock().unwrap().push(p), &|_| false).unwrap();
    assert_eq!(listing(&u.path), ["inner/y.txt=why", "x.txt=ex"]);
    let seen = seen.lock().unwrap();
    assert!(seen.windows(2).all(|w| w[0] <= w[1]) && seen.last().is_some_and(|&p| p > 0.99), "{seen:?}");
}

#[test]
fn bombs_damage_passwords_and_stops_leave_nothing() {
    let d = dir("bad");
    let small = Limits { ratio: 10, min_cap: 0, files: 1000 };
    // Compresses far better than 10 to 1.
    let a = d.join("bomb.zip");
    make_zip(&a, &[("zeros.bin", &vec![0u8; 1 << 20])]);
    let e = unpack_with(&a, &AtomicBool::new(false), &|_| {}, &|_| false, small).unwrap_err();
    assert!(e.contains("archive bomb"), "{e}");
    let many: Vec<(String, Vec<u8>)> = (0..30).map(|i| (format!("f{i}"), vec![])).collect();
    let many: Vec<(&str, &[u8])> = many.iter().map(|(n, b)| (n.as_str(), b.as_slice())).collect();
    let a2 = d.join("many.zip");
    make_zip(&a2, &many);
    let e = unpack_with(&a2, &AtomicBool::new(false), &|_| {}, &|_| false, Limits { ratio: 1000, min_cap: 1 << 30, files: 20 }).unwrap_err();
    assert!(e.contains("more than 20 files"), "{e}");

    // Cut short: damaged.
    let a3 = d.join("cut.tar.gz");
    let full = compress(Comp::Gz, &tar_bytes(&[("a.txt", &[b'a'; 100_000])], false));
    fs::write(&a3, &full[..full.len() / 2]).unwrap();
    let e = go(&a3).unwrap_err();
    assert!(e.contains("damaged or incomplete"), "{e}");
    fs::write(d.join("junk.zip"), b"not a zip at all").unwrap();
    assert!(go(&d.join("junk.zip")).unwrap_err().contains("Not a zip"));
    fs::write(d.join("junk.7z"), b"not a 7z at all, not at all").unwrap();
    assert!(go(&d.join("junk.7z")).is_err());

    // A password: the zip's "encrypted" flag set in both of its headers.
    let a4 = d.join("locked.zip");
    make_zip(&a4, &[("secret.txt", b"s")]);
    let mut b = fs::read(&a4).unwrap();
    for (sig, flags_at) in [(&[0x50u8, 0x4b, 0x03, 0x04], 6), (&[0x50, 0x4b, 0x01, 0x02], 8)] {
        let at = b.windows(4).position(|w| w == sig).unwrap();
        b[at + flags_at] |= 1;
    }
    fs::write(&a4, b).unwrap();
    assert_eq!(go(&a4).unwrap_err(), PASSWORD);

    // Stopped.
    let a5 = d.join("stopme.zip");
    make_zip(&a5, &[("a.bin", &vec![1u8; 300_000])]);
    let e = unpack(&a5, &AtomicBool::new(true), &|_| {}, &|_| false).unwrap_err();
    assert_eq!(e, "Stopped");

    // Not one of them left a folder or file behind.
    let mut left = names(&d);
    left.retain(|n| !n.ends_with(".zip") && !n.ends_with(".gz") && !n.ends_with(".7z"));
    assert!(left.is_empty(), "{left:?}");
    assert!(go(&d.join("film.iso")).unwrap_err().contains("isn't an archive"));
}

#[test]
fn rar_goes_through_an_installed_tool() {
    let Some((tool, _)) = rar_tool() else {
        eprintln!("no 7-Zip or unrar here: skipped");
        return;
    };
    // 7-Zip and unrar tell a file's kind by what's in it: a zip named .rar shows the
    // way through the tool (dm can't make a real RAR file; that needs WinRAR).
    if tool.file_stem().is_some_and(|s| s.to_string_lossy().contains("unrar")) {
        return;
    }
    let d = dir("rar");
    let a = d.join("film.part1.rar");
    make_zip(&a, &[("film.mkv", b"frames"), ("subs/en.srt", b"1")]);
    let u = go(&a).unwrap();
    assert_eq!(u.path, d.join("film"));
    assert_eq!(listing(&u.path), ["film.mkv=frames", "subs/en.srt=1"]);
    assert_eq!((u.files, u.bytes), (3, 7));
    fs::write(d.join("broken.rar"), b"Rar!\x1a\x07\x00 broken").unwrap();
    assert!(go(&d.join("broken.rar")).is_err());
    assert_eq!(names(&d), ["broken.rar", "film", "film.part1.rar"]);
}

/// A tar header made by hand: any kind and size, its checksum right.
fn header(name: &str, kind: u8, size: u64) -> Vec<u8> {
    let mut h = tar::Header::new_gnu();
    h.set_path(name).unwrap();
    h.set_entry_type(tar::EntryType::new(kind));
    h.set_size(size);
    h.set_mode(0o644);
    h.set_cksum();
    h.as_bytes().to_vec()
}

/// `data`, padded to whole tar blocks.
fn blocks(data: &[u8]) -> Vec<u8> {
    let mut v = data.to_vec();
    v.resize(data.len().div_ceil(512) * 512, 0);
    v
}

#[test]
fn tar_notes_and_skipped_data_stay_in_the_limits() {
    let d = dir("tarlimits");
    let file = [header("x.txt", b'0', 1), blocks(b"x")].concat();
    let end = vec![0u8; 1024];

    // A long name, as GNU tar writes one: read, and followed past.
    let long = b"long/name/file.txt\0";
    let a = d.join("named.tar");
    fs::write(&a, [header("././@LongLink", b'L', long.len() as u64), blocks(long), header("short", b'0', 2), blocks(b"ok"), file.clone(), end.clone()].concat()).unwrap();
    let u = go(&a).unwrap();
    assert_eq!(listing(&u.path), ["long/name/file.txt=ok", "x.txt=x"]);

    // One longer than TAR_NOTE: the tar crate would hold all of it in memory.
    let note = vec![b'a'; (TAR_NOTE + 1) as usize];
    let a = d.join("note.tar.gz");
    fs::write(&a, compress(Comp::Gz, &[header("././@LongLink", b'L', note.len() as u64), blocks(&note), file.clone(), end.clone()].concat())).unwrap();
    let e = go(&a).unwrap_err();
    assert!(e.contains("a note of 1048577 bytes"), "{e}");

    // A link that claims data: read through, within the size cap (and counted).
    let a = d.join("link.tar.gz");
    fs::write(&a, compress(Comp::Gz, &[header("pkg/link", b'2', 200_000), blocks(&vec![0u8; 200_000]), file.clone(), end.clone()].concat())).unwrap();
    let e = unpack_with(&a, &AtomicBool::new(false), &|_| {}, &|_| false, Limits { ratio: 10, min_cap: 0, files: 1000 }).unwrap_err();
    assert!(e.contains("archive bomb"), "{e}");
    let u = go(&a).unwrap();
    assert_eq!((u.files, u.skipped), (2, 1));

    // Stopped, in a tar too.
    let e = unpack(&a, &AtomicBool::new(true), &|_| {}, &|_| false).unwrap_err();
    assert_eq!(e, "Stopped");

    // Nothing left behind but what unpacked.
    let mut left = names(&d);
    left.retain(|n| !n.ends_with(".tar") && !n.ends_with(".gz"));
    assert_eq!(left, ["named", "x.txt"]);
}

#[test]
fn folders_count_and_names_spoken_for_are_left() {
    let d = dir("names");
    // Every folder made counts, not just the entry that needs them.
    let a = d.join("deep.zip");
    make_zip(&a, &[("a/b/c/d/e/f/g.txt", b"g")]);
    let e = unpack_with(&a, &AtomicBool::new(false), &|_| {}, &|_| false, Limits { ratio: 1000, min_cap: 1 << 30, files: 5 }).unwrap_err();
    assert!(e.contains("more than 5 files"), "{e}");
    assert_eq!(go(&a).unwrap().files, 7);

    // A name another download will take isn't unpacked to.
    let a = d.join("installer.zip");
    make_zip(&a, &[("setup.exe", b"exe")]);
    let u = unpack(&a, &AtomicBool::new(false), &|_| {}, &|p| p.file_name().is_some_and(|n| n == "setup.exe")).unwrap();
    assert_eq!(u.path, d.join("setup (1).exe"));
    assert!(!d.join("setup.exe").exists());

    // A single file whose work name another unpack has: its own file is what's moved.
    fs::write(d.join("data.dmunpack"), "the other one's").unwrap();
    let a = d.join("data.gz");
    fs::write(&a, compress(Comp::Gz, b"mine")).unwrap();
    let u = go(&a).unwrap();
    assert_eq!((u.path.clone(), fs::read_to_string(&u.path).unwrap()), (d.join("data"), "mine".to_string()));
    assert_eq!(fs::read_to_string(d.join("data.dmunpack")).unwrap(), "the other one's");
    assert!(!d.join("data (1).dmunpack").exists());
}

#[test]
fn leftovers_of_an_unpack_cut_short_are_cleared() {
    let d = dir("leftovers");
    fs::create_dir_all(d.join("pack.dmunpack").join("in")).unwrap();
    fs::write(d.join("pack.dmunpack").join("in").join("a"), "a").unwrap();
    fs::write(d.join("pack (2).dmunpack"), "single").unwrap();
    for keep in ["pack (x).dmunpack", "packs.dmunpack", "pack.zip", "other.dmunpack"] {
        fs::write(d.join(keep), "").unwrap();
    }
    assert_eq!(remove_leftovers(&d.join("pack.zip")), 2);
    assert_eq!(names(&d), ["other.dmunpack", "pack (x).dmunpack", "pack.zip", "packs.dmunpack"]);
    assert_eq!(remove_leftovers(&d.join("notes.txt")), 0);
}

#[test]
fn the_rar_tool_is_kept_to_the_limits_and_stopped() {
    let Some((tool, _)) = rar_tool() else {
        eprintln!("no 7-Zip or unrar here: skipped");
        return;
    };
    if tool.file_stem().is_some_and(|s| s.to_string_lossy().contains("unrar")) {
        return;
    }
    let d = dir("rarlimits");
    let a = d.join("zeros.rar");
    make_zip(&a, &[("zeros.bin", &vec![0u8; 3 << 20])]);
    let e = unpack_with(&a, &AtomicBool::new(false), &|_| {}, &|_| false, Limits { ratio: 10, min_cap: 0, files: 1000 }).unwrap_err();
    assert!(e.contains("archive bomb"), "{e}");
    let e = unpack(&a, &AtomicBool::new(true), &|_| {}, &|_| false).unwrap_err();
    assert_eq!(e, "Stopped");
    assert_eq!(names(&d), ["zeros.rar"]);
}

/// A PAX record ("len key=value\n", its length counting itself).
fn pax(key: &str, value: &str) -> Vec<u8> {
    let rest = format!(" {key}={value}\n");
    let mut len = rest.len() + 1;
    while format!("{len}{rest}").len() != len {
        len += 1;
    }
    format!("{len}{rest}").into_bytes()
}

/// `h` with its size field set to `size` (12 bytes, as written) and its checksum redone.
fn with_size(h: &[u8], size: [u8; 12]) -> Vec<u8> {
    let mut h = tar::Header::from_byte_slice(h).clone();
    h.as_old_mut().size = size;
    h.set_cksum();
    h.as_bytes().to_vec()
}

#[test]
fn tar_headers_are_followed_as_the_tar_crate_reads_them() {
    let d = dir("tarheaders");
    let end = vec![0u8; 1024];
    let big = vec![b'a'; (TAR_NOTE + 1) as usize];
    let note = [header("././@LongLink", b'L', big.len() as u64), blocks(&big)].concat();
    let data = vec![b'd'; 600];
    let check = |name: &str, tar: Vec<u8>| {
        let a = d.join(name);
        fs::write(&a, tar).unwrap();
        let e = go(&a).unwrap_err();
        assert!(e.contains("a note of 1048577 bytes"), "{name}: {e}");
    };

    // A PAX header's size overrides the next entry's: the note after its data is found.
    let records = pax("size", "600");
    let tar = [header("PaxHeaders/f", b'x', records.len() as u64), blocks(&records), header("f", b'0', 0), blocks(&data), note.clone(), end.clone()].concat();
    // (Without the note, that is how the tar crate reads it.)
    let ok = [header("PaxHeaders/f", b'x', records.len() as u64), blocks(&records), header("f", b'0', 0), blocks(&data), end.clone()].concat();
    let a = d.join("pax-ok.tar");
    fs::write(&a, ok).unwrap();
    let u = go(&a).unwrap();
    assert_eq!((u.path.clone(), fs::read(&u.path).unwrap()), (d.join("f"), data.clone()));
    check("pax.tar", tar);
    // A long name between the PAX header and its entry: the size still goes to the entry.
    let long = b"long/name\0";
    check(
        "pax-long.tar",
        [header("PaxHeaders/f", b'x', records.len() as u64), blocks(&records), header("././@LongLink", b'L', long.len() as u64), blocks(long), header("f", b'0', 0), blocks(&data), note.clone(), end.clone()].concat(),
    );
    // A global PAX header takes them instead, and its own size stands.
    check(
        "pax-global.tar",
        [header("PaxHeaders/f", b'x', records.len() as u64), blocks(&records), header("global", b'g', 0), header("f", b'0', 0), note.clone(), end.clone()].concat(),
    );

    // A size in binary: its last 8 bytes, whatever is before them.
    let mut size = [0u8; 12];
    size[..4].copy_from_slice(&[0x80, 0xff, 0xff, 0xff]);
    size[10..].copy_from_slice(&600u16.to_be_bytes());
    check("binary.tar", [with_size(&header("f", b'0', 0), size), blocks(&data), note.clone(), end.clone()].concat());

    // In octal: up to the first NUL, whatever is after it.
    check("octal.tar", [with_size(&header("f", b'0', 0), *b"0001130\0zz z"), blocks(&data), note.clone(), end.clone()].concat());

    // A GNU sparse file whose "more headers follow" flag isn't 1: none follow.
    let mut h = tar::Header::new_gnu();
    h.set_path("sparse").unwrap();
    h.set_entry_type(tar::EntryType::GNUSparse);
    h.set_size(0);
    h.as_gnu_mut().unwrap().set_real_size(0);
    h.as_gnu_mut().unwrap().isextended[0] = 2;
    h.set_cksum();
    check("sparse.tar", [h.as_bytes().to_vec(), note.clone(), end.clone()].concat());

    // A header the crate can't read either ends the reading.
    let mut bad = header("f", b'0', 1);
    bad[0] ^= 1;
    let a = d.join("checksum.tar");
    fs::write(&a, [bad, blocks(b"x"), end.clone()].concat()).unwrap();
    assert!(go(&a).unwrap_err().contains("checksum"));

    // Sizes that would overflow, after a sparse file's extension headers: refused, not
    // a panic.
    let mut h = tar::Header::new_gnu();
    h.set_path("sparse").unwrap();
    h.set_entry_type(tar::EntryType::GNUSparse);
    h.as_gnu_mut().unwrap().set_is_extended(true);
    h.set_cksum();
    // (The crate takes this size; with the extension header it is past u64.)
    let mut size = [0u8; 12];
    size[0] = 0x80;
    size[4..].copy_from_slice(&(u64::MAX - 1023).to_be_bytes());
    let a = d.join("overflow.tar");
    fs::write(&a, [with_size(h.as_bytes(), size), vec![0u8; 512], end.clone()].concat()).unwrap();
    assert!(go(&a).is_err());

    // Nothing left behind but what unpacked.
    let mut left = names(&d);
    left.retain(|n| !n.ends_with(".tar"));
    assert_eq!(left, ["f"]);
}

#[test]
fn top_folders_and_deletions_are_not_left_out() {
    let d = dir("roots");
    // A tar made with `tar -cf x.tar .` starts with "./".
    let a = d.join("dot.tar");
    fs::write(&a, [header("./", b'5', 0), header("./a.txt", b'0', 1), blocks(b"a"), header("./b.txt", b'0', 1), blocks(b"b"), vec![0u8; 1024]].concat()).unwrap();
    let u = go(&a).unwrap();
    assert_eq!((listing(&u.path), u.skipped), (vec!["a.txt=a".to_string(), "b.txt=b".into()], 0));

    // A 7z with its top folder, and a note that a file was deleted.
    let a = d.join("anti.7z");
    let mut w = sevenz_rust2::ArchiveWriter::create(&a).unwrap();
    w.push_archive_entry::<&[u8]>(sevenz_rust2::ArchiveEntry::new_directory("."), None).unwrap();
    w.push_archive_entry(sevenz_rust2::ArchiveEntry::new_file("a.txt"), Some(&b"a"[..])).unwrap();
    w.push_archive_entry(sevenz_rust2::ArchiveEntry::new_file("b.txt"), Some(&b"b"[..])).unwrap();
    let gone = sevenz_rust2::ArchiveEntry { name: "gone.txt".into(), has_stream: false, is_anti_item: true, ..Default::default() };
    w.push_archive_entry::<&[u8]>(gone, None).unwrap();
    w.finish().unwrap();
    let u = go(&a).unwrap();
    assert_eq!((listing(&u.path), u.skipped), (vec!["a.txt=a".to_string(), "b.txt=b".into()], 0));

    // A zip with its top folder.
    let a = d.join("dot.zip");
    make_zip(&a, &[("./", b""), ("a.txt", b"a"), ("b.txt", b"b")]);
    let u = go(&a).unwrap();
    assert_eq!((listing(&u.path), u.skipped), (vec!["a.txt=a".to_string(), "b.txt=b".into()], 0));
}

#[test]
fn sevenz_allows_7_zips_largest_dictionary() {
    // 7-Zip's slowest setting uses a 1536 MiB dictionary on 64-bit computers.
    const { assert!(SEVEN_MEMORY >= 1536 * 1024 + 1024) };
}
