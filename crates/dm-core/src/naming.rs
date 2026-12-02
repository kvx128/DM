//! Choosing where a download is saved.

use std::path::{Path, PathBuf};

/// The file name a URL points at (its last path segment, made safe for Windows), or
/// "download" when the path has none. `None` unless the URL is http(s).
pub fn file_name_from_url(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let path = rest.split_once('/').map_or("", |(_, p)| p);
    let path = path.split(['?', '#']).next().unwrap_or("");
    let name = path.rsplit('/').find(|s| !s.is_empty()).unwrap_or("download");
    let name: String = name.chars().map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c }).collect();
    Some(if name.is_empty() { "download".into() } else { name })
}

/// A file name someone else suggested (a browser, from the server's
/// Content-Disposition), made safe to save as: only its last path component, no
/// characters Windows forbids, no trailing dots or spaces, no device names (CON, NUL…).
/// `None` if nothing usable is left.
pub fn safe_file_name(name: &str) -> Option<String> {
    let last = name.rsplit(['/', '\\']).next().unwrap_or("");
    let clean: String = last.chars().map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c }).collect();
    let clean = clean.trim().trim_end_matches(['.', ' ']).to_string();
    if clean.is_empty() || clean.chars().all(|c| c == '.') {
        return None;
    }
    let stem = clean.split('.').next().unwrap_or("").to_ascii_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit());
    Some(if device { format!("_{clean}") } else { clean })
}

/// `path`, or "name (1).ext", "name (2).ext"… if a file of that name already exists.
/// An interrupted download (only its `.dmpart` exists) keeps its name, so it resumes.
pub fn free_path(path: &Path) -> PathBuf {
    free_path_avoiding(path, |_| false)
}

/// Like [`free_path`], also skipping names `taken` says are spoken for (e.g. other
/// queued downloads that haven't created their file yet).
pub fn free_path_avoiding(path: &Path, taken: impl Fn(&Path) -> bool) -> PathBuf {
    if !path.exists() && !taken(path) {
        return path.to_path_buf();
    }
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (1..)
        .map(|n| path.with_file_name(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists() && !taken(p))
        .expect("unbounded search")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_urls() {
        let n = |u: &str| file_name_from_url(u);
        assert_eq!(n("https://x.org/a/b/alpine.iso?x=1#f").as_deref(), Some("alpine.iso"));
        assert_eq!(n("https://x.org/a/b/").as_deref(), Some("b"));
        assert_eq!(n("https://x.org").as_deref(), Some("download"));
        assert_eq!(n("HTTP://x.org/a:b*c").as_deref(), Some("a_b_c"));
        assert_eq!(n("ftp://x.org/f"), None);
        assert_eq!(n("not a url"), None);
    }

    #[test]
    fn suggested_names_are_made_safe() {
        let n = |s: &str| safe_file_name(s);
        assert_eq!(n("report 2026.pdf").as_deref(), Some("report 2026.pdf"));
        assert_eq!(n(r"C:\Users\x\Downloads\setup.exe").as_deref(), Some("setup.exe"));
        assert_eq!(n("../../etc/passwd").as_deref(), Some("passwd"));
        assert_eq!(n("a:b?.zip").as_deref(), Some("a_b_.zip"));
        assert_eq!(n("name.txt. . ").as_deref(), Some("name.txt"));
        assert_eq!(n("CON.txt").as_deref(), Some("_CON.txt"));
        assert_eq!(n("com1").as_deref(), Some("_com1"));
        assert_eq!(n("console.log").as_deref(), Some("console.log"));
        assert_eq!(n(".."), None);
        assert_eq!(n("dir/"), None);
        assert_eq!(n(""), None);
    }

    #[test]
    fn free_path_numbers_existing_and_taken_names() {
        let dir = std::env::temp_dir().join(format!("dm-naming-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("movie.mkv");
        assert_eq!(free_path(&p), p, "free name is kept");

        std::fs::write(&p, b"x").unwrap();
        assert_eq!(free_path(&p), dir.join("movie (1).mkv"));
        std::fs::write(dir.join("movie (1).mkv"), b"x").unwrap();
        assert_eq!(free_path(&p), dir.join("movie (2).mkv"));
        let queued = dir.join("movie (2).mkv");
        assert_eq!(free_path_avoiding(&p, |q| q == queued), dir.join("movie (3).mkv"));

        let noext = dir.join("README");
        std::fs::write(&noext, b"x").unwrap();
        assert_eq!(free_path(&noext), dir.join("README (1)"));

        let partial = dir.join("big.iso");
        std::fs::write(dir.join("big.iso.dmpart"), b"x").unwrap();
        assert_eq!(free_path(&partial), partial);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
