//! How the browser extension reaches the desktop app.
//!
//! ```text
//! extension ──native messaging──▶ dm-host ──pipe──▶ dm-app (running, or started)
//! ```
//!
//! The browser starts `dm-host` for each message (native messaging: a 32-bit length,
//! then JSON, over stdin/stdout). `dm-host` checks who is calling, passes the message
//! to the app over its pipe (one JSON line each way), starting the app if a download
//! needs it, and hands the app's reply back. The same pipe makes the app
//! single-instance: a second launch passes its command line to the first and exits.
//! The pipe is a named pipe on Windows and a Unix socket elsewhere.

use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;

/// The native-messaging host name, as registered with the browsers.
pub const HOST_NAME: &str = "app.dm.host";

/// The extension, by browser: Chromium browsers name it by an ID derived from the key
/// in its manifest; Firefox by the ID in `browser_specific_settings`.
pub const CHROMIUM_ORIGIN: &str = "chrome-extension://dfljgkilolbmoblibhhgdjkmdflkjokf/";
pub const FIREFOX_ID: &str = "extension@dm.app";

/// Larger messages are refused (a .torrent file is the largest thing sent).
pub const MAX_MESSAGE: usize = 32 * 1024 * 1024;

/// A download the browser was about to make.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Caught {
    pub url: String,
    /// The name the browser chose (from Content-Disposition, say).
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub referrer: Option<String>,
    /// `name=value; ...`, as the browser would send them to `url`.
    #[serde(default)]
    pub cookies: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub mime: Option<String>,
    /// The page's origin (`https://site.example`), which a video player's requests carry.
    #[serde(default)]
    pub origin: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Is the app there? (`dm-host` answers itself when it isn't, without starting it.)
    Ping,
    /// Bring the window up.
    Show,
    Download(Caught),
    /// A .torrent file the browser fetched, base64.
    Torrent {
        data: String,
        #[serde(default)]
        name: Option<String>,
    },
    Magnet { uri: String },
    /// A second launch's command line (a .torrent path or a magnet link from Windows).
    Open { args: Vec<String> },
}

impl Request {
    /// Worth starting the app for (a ping isn't).
    pub fn starts_app(&self) -> bool {
        !matches!(self, Request::Ping)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    /// The app is running (false only in `dm-host`'s own answer to a ping).
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub version: Option<String>,
}

impl Reply {
    pub fn ok() -> Self {
        Reply { ok: true, error: None, running: true, version: Some(env!("CARGO_PKG_VERSION").into()) }
    }
    pub fn err(e: impl Into<String>) -> Self {
        Reply { ok: false, error: Some(e.into()), running: true, version: Some(env!("CARGO_PKG_VERSION").into()) }
    }
}

fn clean(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c)).collect()
}

/// The app's pipe for this user. Pipe names are machine-wide, so the user is in it.
#[cfg(windows)]
pub fn pipe_name() -> String {
    let user = std::env::var("USERNAME").unwrap_or_default();
    let domain = std::env::var("USERDOMAIN").unwrap_or_default();
    format!(r"\\.\pipe\dm-app-{}-{}", clean(&domain), clean(&user))
}

/// The app's socket for this user: in the user's runtime folder (Linux), else the
/// temporary folder (per user on macOS). The app makes it readable by the user only.
#[cfg(unix)]
pub fn pipe_name() -> String {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    let user = std::env::var("USER").unwrap_or_default();
    dir.join(format!("dm-app-{}.sock", clean(&user))).to_string_lossy().into_owned()
}

// ---------------------------------------------------------------------------
// Pipe client (the app's side is in dm-app, on tokio)
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum SendError {
    /// Nobody is listening: the app isn't running.
    NotRunning,
    Io(io::Error),
    Bad(String),
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SendError::NotRunning => write!(f, "dm isn't running"),
            SendError::Io(e) => write!(f, "couldn't talk to dm: {e}"),
            SendError::Bad(e) => write!(f, "dm's answer made no sense: {e}"),
        }
    }
}

/// Send one request to the app on `pipe` and wait (up to `timeout`) for its reply.
#[cfg(unix)]
pub fn send_to(pipe: &str, req: &Request, timeout: Duration) -> Result<Reply, SendError> {
    let s = match std::os::unix::net::UnixStream::connect(pipe) {
        Ok(s) => s,
        // No socket, or one left by a dm that has gone.
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
            return Err(SendError::NotRunning);
        }
        Err(e) => return Err(SendError::Io(e)),
    };
    s.set_read_timeout(Some(timeout)).map_err(SendError::Io)?;
    s.set_write_timeout(Some(timeout)).map_err(SendError::Io)?;
    let mut line = serde_json::to_string(req).map_err(|e| SendError::Bad(e.to_string()))?;
    line.push('\n');
    (&s).write_all(line.as_bytes()).map_err(SendError::Io)?;
    let mut reply = String::new();
    BufReader::new(&s).take(MAX_MESSAGE as u64).read_line(&mut reply).map_err(SendError::Io)?;
    serde_json::from_str(reply.trim()).map_err(|e| SendError::Bad(e.to_string()))
}

/// Send one request to the app on `pipe` and wait (up to `timeout`) for its reply.
#[cfg(windows)]
pub fn send_to(pipe: &str, req: &Request, timeout: Duration) -> Result<Reply, SendError> {
    let deadline = Instant::now() + timeout;
    // Every instance busy (another message being served): wait for a free one.
    let file = loop {
        match std::fs::OpenOptions::new().read(true).write(true).open(pipe) {
            Ok(f) => break f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(SendError::NotRunning),
            Err(e) if e.raw_os_error() == Some(231) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(30))
            }
            Err(e) => return Err(SendError::Io(e)),
        }
    };
    let mut line = serde_json::to_string(req).map_err(|e| SendError::Bad(e.to_string()))?;
    line.push('\n');
    // A blocking read has no timeout of its own, so it runs on its own thread.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let r = (|| {
            let mut w = &file;
            w.write_all(line.as_bytes())?;
            w.flush()?;
            let mut reply = String::new();
            BufReader::new(&file).take(MAX_MESSAGE as u64).read_line(&mut reply)?;
            Ok::<_, io::Error>(reply)
        })();
        let _ = tx.send(r);
    });
    let reply = match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return Err(SendError::Io(e)),
        Err(_) => return Err(SendError::Io(io::Error::new(io::ErrorKind::TimedOut, "no answer"))),
    };
    serde_json::from_str(reply.trim()).map_err(|e| SendError::Bad(e.to_string()))
}

/// [`send_to`] the app of this user.
pub fn send(req: &Request, timeout: Duration) -> Result<Reply, SendError> {
    send_to(&pipe_name(), req, timeout)
}

// ---------------------------------------------------------------------------
// Native messaging framing
// ---------------------------------------------------------------------------

/// One message from the browser: `None` at the end of input.
pub fn read_message(r: &mut impl Read) -> io::Result<Option<serde_json::Value>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_ne_bytes(len) as usize;
    if n > MAX_MESSAGE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("message of {n} bytes is too large")));
    }
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf)?;
    serde_json::from_slice(&buf).map(Some).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// One message to the browser (which takes at most 1 MB from a host).
pub fn write_message(w: &mut impl Write, msg: &impl Serialize) -> io::Result<()> {
    let buf = serde_json::to_vec(msg).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    w.write_all(&(buf.len() as u32).to_ne_bytes())?;
    w.write_all(&buf)?;
    w.flush()
}

/// Is the program that started us our extension? Chromium passes the caller's origin
/// first; Firefox passes the manifest's path, then the extension's ID.
pub fn caller_allowed(args: &[String]) -> bool {
    caller_allowed_by(args, &Allowed::default())
}

/// The extensions that may start the host: the unpacked one's ID, plus those the
/// stores give it.
#[derive(Clone, Debug, PartialEq)]
pub struct Allowed {
    pub chromium_origins: Vec<String>,
    pub firefox_ids: Vec<String>,
}

impl Default for Allowed {
    fn default() -> Self {
        Allowed { chromium_origins: vec![CHROMIUM_ORIGIN.into()], firefox_ids: vec![FIREFOX_ID.into()] }
    }
}

impl Allowed {
    /// The same lists the browsers check, from the host manifests in `dir`
    /// (`allowed_origins` in `app.dm.host.json`, `allowed_extensions` in
    /// `app.dm.host.firefox.json`), so a store's ID is added in one place. A manifest
    /// that is missing or unreadable leaves the built-in ID.
    pub fn from_manifests(dir: &std::path::Path) -> Self {
        let list = |file: &str, key: &str| -> Option<Vec<String>> {
            let v: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join(file)).ok()?).ok()?;
            let l: Vec<String> = v.get(key)?.as_array()?.iter().filter_map(|x| x.as_str().map(String::from)).collect();
            (!l.is_empty()).then_some(l)
        };
        let d = Allowed::default();
        Allowed {
            chromium_origins: list("app.dm.host.json", "allowed_origins").unwrap_or(d.chromium_origins),
            firefox_ids: list("app.dm.host.firefox.json", "allowed_extensions").unwrap_or(d.firefox_ids),
        }
    }
}

pub fn caller_allowed_by(args: &[String], allowed: &Allowed) -> bool {
    match args {
        [origin, ..] if origin.starts_with("chrome-extension://") => allowed.chromium_origins.contains(origin),
        [_, id, ..] => allowed.firefox_ids.contains(id),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_round_trips() {
        let mut buf = Vec::new();
        write_message(&mut buf, &serde_json::json!({"type": "ping"})).unwrap();
        write_message(&mut buf, &serde_json::json!({"type": "magnet", "uri": "magnet:?xt=urn:btih:abc"})).unwrap();
        let mut r = &buf[..];
        assert_eq!(read_message(&mut r).unwrap().unwrap()["type"], "ping");
        let m: Request = serde_json::from_value(read_message(&mut r).unwrap().unwrap()).unwrap();
        assert_eq!(m, Request::Magnet { uri: "magnet:?xt=urn:btih:abc".into() });
        assert!(read_message(&mut r).unwrap().is_none());
    }

    #[test]
    fn huge_message_is_refused() {
        let mut buf = ((MAX_MESSAGE + 1) as u32).to_ne_bytes().to_vec();
        buf.extend_from_slice(b"{}");
        assert!(read_message(&mut &buf[..]).is_err());
    }

    #[test]
    fn download_message_reads_with_missing_fields() {
        let m: Request = serde_json::from_str(r#"{"type":"download","url":"https://x.test/a.iso","size":5}"#).unwrap();
        assert_eq!(m, Request::Download(Caught { url: "https://x.test/a.iso".into(), size: Some(5), ..Default::default() }));
        assert!(m.starts_app());
        assert!(!Request::Ping.starts_app());
    }

    #[test]
    fn only_our_extension_may_call() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(caller_allowed(&s(&[CHROMIUM_ORIGIN, "--parent-window=0"])));
        assert!(!caller_allowed(&s(&["chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/"])));
        assert!(caller_allowed(&s(&[r"C:\dm\app.dm.host.firefox.json", FIREFOX_ID])));
        assert!(!caller_allowed(&s(&[r"C:\dm\app.dm.host.firefox.json", "other@x"])));
        assert!(!caller_allowed(&s(&[])));
    }

    #[test]
    fn store_ids_come_from_the_host_manifests() {
        let dir = std::env::temp_dir().join(format!("dm-host-allowed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(Allowed::from_manifests(&dir), Allowed::default(), "no manifests: the built-in IDs");
        let store = "chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/";
        std::fs::write(
            dir.join("app.dm.host.json"),
            format!(r#"{{"name":"app.dm.host","allowed_origins":["{CHROMIUM_ORIGIN}","{store}"]}}"#),
        )
        .unwrap();
        std::fs::write(dir.join("app.dm.host.firefox.json"), "not json").unwrap();
        let a = Allowed::from_manifests(&dir);
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(caller_allowed_by(&s(&[store]), &a));
        assert!(caller_allowed_by(&s(&[CHROMIUM_ORIGIN]), &a));
        assert!(!caller_allowed_by(&s(&["chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/"]), &a));
        assert!(caller_allowed_by(&s(&["x.json", FIREFOX_ID]), &a), "unreadable: the built-in ID");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_app_means_not_running() {
        #[cfg(windows)]
        let pipe = r"\\.\pipe\dm-test-nobody-here".to_string();
        #[cfg(unix)]
        let pipe = std::env::temp_dir().join("dm-test-nobody-here.sock").to_string_lossy().into_owned();
        let r = send_to(&pipe, &Request::Ping, Duration::from_secs(1));
        assert!(matches!(r, Err(SendError::NotRunning)), "{r:?}");
    }
}
