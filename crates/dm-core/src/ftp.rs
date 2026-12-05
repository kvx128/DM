//! FTP downloads (`ftp://`): RFC 959, with SIZE, MDTM and REST (RFC 3659) for the
//! file's size, version and ranges, and EPSV (RFC 2428, PASV when the server lacks it)
//! for passive data connections. Every network fetches its own ranges over its own
//! connections (see [`crate::ranged`]); a server that can't send from an offset gets
//! one connection for the whole file.
//!
//! Every connection, the data ones too, is made over its network ([`crate::connect`]).
//! Data connections go to the server the control connection reached, whatever address
//! PASV names (servers behind NAT give their private address; a hostile one could
//! point elsewhere). The login comes from the address (`ftp://user:password@host/…`),
//! else from a Basic Authorization header in `Options::headers` (how the app passes a
//! saved login), else it is anonymous. The password is never in a message or the
//! journal. Not supported: FTPS (FTP over TLS), active mode, mirrors.

use crate::connect::{self, percent_decode};
use crate::engine::{Error, Options, Summary};
use crate::links::Link;
use crate::ranged::{Fail, Meta, Source};
use reqwest::Url;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

/// How long a reply may take.
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
/// How long data may take to come.
const DATA_TIMEOUT: Duration = Duration::from_secs(30);
/// How long to wait for the reply to a transfer stopped early.
const ABORT_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct Ftp {
    /// The address without its password.
    name: String,
    host: String,
    port: u16,
    /// As sent: relative to the login's folder unless it starts with `/` (`%2F`).
    path: String,
    user: String,
    pass: String,
}

pub(crate) struct Conn {
    ctl: BufReader<TcpStream>,
    data: Option<TcpStream>,
    /// Where data connections go: the control connection's peer (or, through a proxy,
    /// the server's name).
    data_host: String,
    link: Link,
    epsv: bool,
}

fn io_fail(e: std::io::Error) -> Fail {
    match e.kind() {
        ErrorKind::Unsupported => Fail::Fatal(Error::Unsupported(e.to_string())),
        ErrorKind::PermissionDenied => Fail::Fatal(Error::ProxyLogin),
        ErrorKind::InvalidInput => Fail::Fatal(Error::Client(e.to_string())),
        _ => Fail::Again(e.to_string()),
    }
}

/// A Basic Authorization header's user name and password.
pub(crate) fn basic(headers: &[(String, String)]) -> Option<(String, String)> {
    let v = headers.iter().find(|(k, _)| k.trim().eq_ignore_ascii_case("authorization"))?.1.trim();
    let token = v.strip_prefix("Basic ").or_else(|| v.strip_prefix("basic "))?;
    let plain = String::from_utf8(base64_decode(token.trim())?).ok()?;
    let (u, p) = plain.split_once(':')?;
    Some((u.to_string(), p.to_string()))
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let s = s.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for &c in s {
        acc = (acc << 6) | val(c)? as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

impl Ftp {
    pub(crate) fn new(url: &Url, headers: &[(String, String)]) -> Result<Self, Error> {
        let host = url.host_str().ok_or_else(|| Error::Client("the address has no server".into()))?.to_string();
        let raw = url.path().strip_prefix('/').unwrap_or(url.path());
        let raw = raw.split(";type=").next().unwrap_or(raw);
        let path = percent_decode(raw);
        if path.is_empty() || path.ends_with('/') {
            return Err(Error::Unsupported("the address is a folder: dm downloads files over FTP".into()));
        }
        if path.contains(['\r', '\n']) {
            return Err(Error::Client("the file's name has a line break".into()));
        }
        let (user, pass) = if !url.username().is_empty() {
            (percent_decode(url.username()), percent_decode(url.password().unwrap_or("")))
        } else if let Some(l) = basic(headers) {
            l
        } else {
            ("anonymous".into(), "anonymous@".into())
        };
        if user.contains(['\r', '\n']) || pass.contains(['\r', '\n']) {
            return Err(Error::Client("the login has a line break".into()));
        }
        let mut name = url.clone();
        let _ = name.set_password(None);
        Ok(Self { name: name.to_string(), host, port: url.port().unwrap_or(21), path, user, pass })
    }
}

impl Conn {
    async fn send(&mut self, line: &str) -> Result<(), Fail> {
        let s = self.ctl.get_mut();
        s.write_all(line.as_bytes()).await.map_err(io_fail)?;
        s.write_all(b"\r\n").await.map_err(io_fail)
    }

    async fn line(&mut self) -> Result<String, Fail> {
        let mut buf = Vec::new();
        let n = (&mut self.ctl).take(8192).read_until(b'\n', &mut buf).await.map_err(io_fail)?;
        if n == 0 {
            return Err(Fail::Again("the server closed the connection".into()));
        }
        Ok(String::from_utf8_lossy(&buf).trim_end().to_string())
    }

    /// The next reply: its code and text (a multi-line reply's lines joined).
    async fn reply(&mut self) -> Result<(u16, String), Fail> {
        tokio::time::timeout(REPLY_TIMEOUT, async {
            let first = self.line().await?;
            let code: u16 = first
                .get(..3)
                .and_then(|c| c.parse().ok())
                .ok_or_else(|| Fail::Again(format!("not an FTP reply: {first:?}")))?;
            let mut text = first[3..].trim_start_matches([' ', '-']).to_string();
            if first.as_bytes().get(3) == Some(&b'-') {
                let end = format!("{code} ");
                loop {
                    let l = self.line().await?;
                    if l.starts_with(&end) || l == code.to_string() {
                        text.push(' ');
                        text.push_str(l[3..].trim());
                        break;
                    }
                }
            }
            Ok((code, text))
        })
        .await
        .map_err(|_| Fail::Again("the server didn't answer".into()))?
    }

    async fn cmd(&mut self, line: &str) -> Result<(u16, String), Fail> {
        self.send(line).await?;
        self.reply().await
    }
}

/// A reply that wasn't the one wanted.
fn unexpected(what: &str, code: u16, text: &str) -> Fail {
    let why = format!("{what}: {code} {text}");
    let busy = {
        let t = text.to_ascii_lowercase();
        ["too many", "maximum", "connection limit", "max connections"].iter().any(|w| t.contains(w))
    };
    match code {
        421 => Fail::Busy(why),
        // ProFTPD turns clients past its limit away with 530 at login.
        530 if busy => Fail::Busy(why),
        400..=499 => Fail::Again(why),
        _ => Fail::Fatal(Error::Remote(why)),
    }
}

/// EPSV's `(|||port|)`.
fn epsv_port(text: &str) -> Option<u16> {
    let inner = text.split('(').nth(1)?.split(')').next()?;
    let d = inner.chars().next()?;
    inner.split(d).nth(3)?.parse().ok()
}

/// PASV's `(h1,h2,h3,h4,p1,p2)`: the port only (see the module's description).
fn pasv_port(text: &str) -> Option<u16> {
    let start = text.find(|c: char| c.is_ascii_digit())?;
    let nums: Vec<u16> = text[start..]
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .take(6)
        .map(|s| s.parse().ok())
        .collect::<Option<_>>()?;
    match nums.as_slice() {
        [_, _, _, _, p1, p2] if *p1 < 256 && *p2 < 256 => Some(p1 * 256 + p2),
        _ => None,
    }
}

impl Source for Ftp {
    type Conn = Conn;

    fn name(&self) -> &str {
        &self.name
    }

    async fn connect(&self, link: &Link) -> Result<(Conn, Meta), Fail> {
        let s = connect::connect(link, &self.host, self.port).await.map_err(io_fail)?;
        let data_host = if connect::proxied(link) {
            self.host.clone()
        } else {
            s.peer_addr().map_err(io_fail)?.ip().to_string()
        };
        let mut c = Conn { ctl: BufReader::new(s), data: None, data_host, link: link.clone(), epsv: true };
        loop {
            match c.reply().await? {
                (120, _) => continue,
                (220, _) => break,
                (code, text) => return Err(unexpected("the server's greeting", code, &text)),
            }
        }
        match c.cmd(&format!("USER {}", self.user)).await? {
            (230, _) => {}
            (331, _) => match c.cmd(&format!("PASS {}", self.pass)).await? {
                (230 | 202, _) => {}
                (530, t) if !t.to_ascii_lowercase().contains("too many") && !t.to_ascii_lowercase().contains("maximum") => {
                    return Err(Fail::Fatal(Error::Remote(format!("the server refused the login ({t})"))));
                }
                (code, t) => return Err(unexpected("login", code, &t)),
            },
            (332, _) => return Err(Fail::Fatal(Error::Unsupported("the server wants an account (ACCT), which dm doesn't send".into()))),
            (530, t) if !t.to_ascii_lowercase().contains("too many") && !t.to_ascii_lowercase().contains("maximum") => {
                return Err(Fail::Fatal(Error::Remote(format!("the server refused the login ({t})"))));
            }
            (code, t) => return Err(unexpected("login", code, &t)),
        }
        match c.cmd("TYPE I").await? {
            (200, _) => {}
            (code, t) => return Err(unexpected("binary mode", code, &t)),
        }
        let size = match c.cmd(&format!("SIZE {}", self.path)).await? {
            (213, t) => Some(t.trim().parse::<u64>().map_err(|_| Fail::Again(format!("a bad size: {t}")))?),
            (550, t) => return Err(Fail::Fatal(Error::Remote(format!("the server has no file {} ({t})", self.path)))),
            (421, t) => return Err(Fail::Busy(t)),
            _ => None,
        };
        let modified = match c.cmd(&format!("MDTM {}", self.path)).await? {
            (213, t) => Some(t.trim().to_string()),
            (421, t) => return Err(Fail::Busy(t)),
            _ => None,
        };
        // REST 0 changes nothing, and says whether REST works.
        let ranges = match c.cmd("REST 0").await? {
            (350, _) => true,
            (421, t) => return Err(Fail::Busy(t)),
            _ => false,
        };
        let validator = size.zip(modified).map(|(s, m)| format!("{s} bytes, changed {m}"));
        Ok((c, Meta { size, validator, ranges }))
    }

    async fn start(&self, c: &mut Conn, offset: u64) -> Result<(), Fail> {
        if c.data.is_some() {
            self.stop(c, false).await?;
        }
        let mut port = None;
        if c.epsv {
            match c.cmd("EPSV").await? {
                (229, t) => port = Some(epsv_port(&t).ok_or_else(|| Fail::Again(format!("a bad EPSV reply: {t}")))?),
                (421, t) => return Err(Fail::Busy(t)),
                // Not supported: PASV from now on.
                _ => c.epsv = false,
            }
        }
        let port = match port {
            Some(p) => p,
            None => match c.cmd("PASV").await? {
                (227, t) => pasv_port(&t).ok_or_else(|| Fail::Again(format!("a bad PASV reply: {t}")))?,
                (code, t) => return Err(unexpected("passive mode", code, &t)),
            },
        };
        let data = connect::connect(&c.link, &c.data_host.clone(), port).await.map_err(io_fail)?;
        // (From the start needs none: a server without REST can still send the whole.)
        if offset > 0 {
            match c.cmd(&format!("REST {offset}")).await? {
                (350, _) => {}
                (code, t) => return Err(unexpected("starting at an offset", code, &t)),
            }
        }
        match c.cmd(&format!("RETR {}", self.path)).await? {
            (125 | 150, _) => {}
            (550, t) => return Err(Fail::Fatal(Error::Remote(format!("the server has no file {} ({t})", self.path)))),
            (code, t) => return Err(unexpected("sending the file", code, &t)),
        }
        c.data = Some(data);
        Ok(())
    }

    async fn read(&self, c: &mut Conn, buf: &mut [u8]) -> Result<usize, Fail> {
        let data = c.data.as_mut().ok_or_else(|| Fail::Again("no transfer".into()))?;
        tokio::time::timeout(DATA_TIMEOUT, data.read(buf))
            .await
            .map_err(|_| Fail::Again(format!("no data for {} s", DATA_TIMEOUT.as_secs())))?
            .map_err(io_fail)
    }

    async fn stop(&self, c: &mut Conn, at_end: bool) -> Result<(), Fail> {
        // Closing the data connection ends the transfer; the server then says how it went.
        drop(c.data.take());
        if at_end {
            return match c.reply().await? {
                (code, _) if (200..300).contains(&code) => Ok(()),
                (code, t) => Err(unexpected("the end of the transfer", code, &t)),
            };
        }
        // Stopped early: one reply (226, 426 or 451, by server), then a NOOP's 200 to
        // be sure nothing more is coming.
        tokio::time::timeout(ABORT_TIMEOUT, async {
            c.reply().await?;
            c.send("NOOP").await?;
            for _ in 0..3 {
                if c.reply().await?.0 == 200 {
                    return Ok(());
                }
            }
            Err(Fail::Again("the server kept answering after a stopped transfer".into()))
        })
        .await
        .map_err(|_| Fail::Again("the server didn't answer after a stopped transfer".into()))?
    }
}

/// Download the file at `url` (`ftp://`) to `out` over `links`.
pub async fn download(url: &str, out: &Path, links: &[Link], opts: Options) -> Result<Summary, Error> {
    let u = Url::parse(url).map_err(|_| Error::Client("not a valid address".into()))?;
    let src = Arc::new(Ftp::new(&u, &opts.headers)?);
    crate::ranged::download(src, out, links, opts).await
}

#[cfg(test)]
#[path = "ftp_tests.rs"]
pub(crate) mod tests;
