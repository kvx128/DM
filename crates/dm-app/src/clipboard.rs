//! Clipboard watching: a link to a file copied in another program (a browser's "Copy
//! link", a chat, an email) is offered for download, as IDM does. Only links that end
//! in a file type people download (archives, programs, video, music, documents…) and
//! magnet links count; a link to a web page doesn't.

/// File types worth offering. A page (`.html`, `.php`, no extension) isn't one.
const FILE_TYPES: &[&str] = &[
    // Archives and disk images
    "zip", "rar", "7z", "tar", "gz", "tgz", "bz2", "tbz2", "xz", "txz", "zst", "lz", "lzma", "cab", "iso", "img", "vhd", "vhdx", "vmdk", "ova", "dmg",
    // Programs and packages
    "exe", "msi", "msix", "msixbundle", "appx", "appxbundle", "pkg", "deb", "rpm", "appimage", "flatpak", "snap", "apk", "aab", "xapk", "ipa", "jar", "bin", "run",
    // Video
    "mp4", "mkv", "avi", "mov", "wmv", "webm", "m4v", "flv", "mpg", "mpeg", "ts", "m2ts", "3gp", "vob",
    // Music
    "mp3", "flac", "wav", "m4a", "aac", "ogg", "oga", "opus", "wma", "aiff", "ape", "alac",
    // Documents and books
    "pdf", "epub", "mobi", "azw3", "djvu", "cbz", "cbr", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp",
    // Torrents, fonts, data
    "torrent", "ttf", "otf", "woff2", "csv", "sqlite", "parquet", "gguf", "safetensors", "ckpt", "pt", "onnx",
];

/// What copied text offers: a link to a file, or a magnet link.
#[derive(Debug, PartialEq, Eq)]
pub enum Offer {
    Link(String),
    Magnet(String),
}

/// The link to offer, if the copied text is one (only a link, nothing more).
pub fn offer(text: &str) -> Option<Offer> {
    let t = text.trim();
    if t.len() > 4096 || t.chars().any(char::is_whitespace) {
        return None;
    }
    if t.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("magnet:")) && t.contains("xt=urn:bt") {
        return Some(Offer::Magnet(t.to_string()));
    }
    let lower = t.to_ascii_lowercase();
    let rest = ["https://", "http://", "ftp://"].iter().find_map(|p| lower.strip_prefix(p))?;
    let path = rest.split(['?', '#']).next()?;
    let (host, path) = path.split_once('/')?;
    if host.is_empty() {
        return None;
    }
    let name = path.rsplit('/').next()?;
    let (_, ext) = name.rsplit_once('.')?;
    FILE_TYPES.contains(&ext).then(|| Offer::Link(t.to_string()))
}

#[cfg(desktop)]
pub use watch::watch;

#[cfg(desktop)]
mod watch {
    use super::{Offer, offer};
    use std::time::Duration;

    /// Read the clipboard every second, calling `seen` for each new link to a file.
    /// What is on the clipboard when dm starts isn't offered: it was copied before.
    /// `on` says whether to look at all (the setting can change any time).
    pub fn watch(on: impl Fn() -> bool + Send + 'static, seen: impl Fn(Offer) + Send + 'static) {
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                let mut clip = None;
                let mut stamp = None;
                let mut last: Option<String> = None;
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                    if !on() {
                        // Copies made while it's off aren't offered when it's turned on.
                        last = None;
                        stamp = None;
                        continue;
                    }
                    // Windows numbers each change: the clipboard is only opened when it
                    // changed (opening it can get in other programs' way).
                    let now = changes();
                    if now.is_some() && now == stamp {
                        continue;
                    }
                    if clip.is_none() {
                        clip = arboard::Clipboard::new().map_err(|e| eprintln!("clipboard: {e}")).ok();
                    }
                    let Some(c) = clip.as_mut() else {
                        std::thread::sleep(Duration::from_secs(30));
                        continue;
                    };
                    let text = c.get_text().unwrap_or_default();
                    let first = stamp.is_none() && last.is_none();
                    stamp = now;
                    if last.as_deref() == Some(text.as_str()) {
                        continue;
                    }
                    last = Some(text.clone());
                    if first {
                        continue;
                    }
                    if let Some(o) = offer(&text) {
                        seen(o);
                    }
                }
            })
            .expect("clipboard thread");
    }

    #[cfg(windows)]
    fn changes() -> Option<u32> {
        // SAFETY: no arguments; it only reads a counter.
        Some(unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() })
    }

    #[cfg(not(windows))]
    fn changes() -> Option<u32> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(s: &str) -> Option<Offer> {
        Some(Offer::Link(s.to_string()))
    }

    #[test]
    fn links_to_files_are_offered() {
        assert_eq!(offer("https://example.com/setup.exe"), link("https://example.com/setup.exe"));
        assert_eq!(offer("  https://cdn.example.net/a/b/Movie.Name.2024.MKV?token=abc#t=1\n"), link("https://cdn.example.net/a/b/Movie.Name.2024.MKV?token=abc#t=1"));
        assert_eq!(offer("http://mirror.example.org/debian/pool/x_1.0_amd64.deb"), link("http://mirror.example.org/debian/pool/x_1.0_amd64.deb"));
        assert_eq!(offer("ftp://ftp.example.org/pub/linux.iso"), link("ftp://ftp.example.org/pub/linux.iso"));
        let m = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=x";
        assert_eq!(offer(m), Some(Offer::Magnet(m.to_string())));
    }

    #[test]
    fn pages_text_and_other_things_are_not() {
        for t in [
            "",
            "hello",
            "https://example.com/",
            "https://example.com",
            "https://example.com/page.html",
            "https://example.com/download?file=setup.exe",
            "https://example.com/files/",
            "https://example.com/archive.zip and more words",
            "see https://example.com/a.zip",
            "file:///C:/Users/me/a.zip",
            "https:///a.zip",
            "magnet:?dn=nothing",
            "C:\\Downloads\\setup.exe",
        ] {
            assert_eq!(offer(t), None, "{t:?}");
        }
    }
}
