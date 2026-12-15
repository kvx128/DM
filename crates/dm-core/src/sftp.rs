//! SFTP downloads (`sftp://`): SSH (russh) with the SFTP subsystem (russh-sftp, protocol
//! version 3, which OpenSSH speaks). Every network fetches its own ranges over its own
//! SSH connections (see [`crate::ranged`]), each made over its network
//! ([`crate::connect`]), through a SOCKS5 proxy if the network has one.
//!
//! The server's host key is checked against `~/.ssh/known_hosts` and dm's own file
//! (`Options::known_hosts`). A server neither knows is trusted the first time and its
//! key saved to dm's file (refused if there is none); after that only a key recorded
//! for it is accepted (only the recorded key types are offered, so a server can't
//! dodge the check with another type), and a changed key stops the download with the
//! file and line to remove if the change was meant.
//!
//! The login: the user name from the address (`sftp://user:password@host/path`), else
//! from a Basic Authorization header in `Options::headers` (how the app passes a saved
//! login), else the computer's user name. With a password: "password", then
//! "keyboard-interactive" answering its hidden prompts with it. Without one: the keys
//! in `~/.ssh` without a passphrase (`id_ed25519`, `id_ecdsa`, `id_rsa`); no agent.
//! The password is never in a message or the journal.
//!
//! The path: `sftp://host/dir/file` is `/dir/file`; `sftp://host/~/file` is `file` in
//! the login's home folder. Not supported: folders, mirrors, SSH agents, keys with a
//! passphrase, jump hosts.

use crate::connect::{self, percent_decode};
use crate::engine::{Error, Options, Summary};
use crate::ftp::basic;
use crate::links::Link;
use crate::ranged::{Fail, Meta, Source};
use reqwest::Url;
use russh::client::{self, AuthResult, KeyboardInteractiveAuthResponse};
use russh::keys::known_hosts::known_host_keys_path;
use russh::keys::ssh_key::PublicKey;
use russh::keys::{Algorithm, HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh_sftp::client::RawSftpSession;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::protocol::{Data, FileAttributes, OpenFlags, SftpHandle, StatusCode};
use std::collections::VecDeque;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;

/// How long the SSH handshake and login may take.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a request (a read included) may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// One read request's size: what every server takes (OpenSSH allows far more).
const READ_LEN: u32 = 32 * 1024;
/// Read requests in flight on a connection, so it isn't held to one per round trip.
/// At most this many are fetched beyond the point where a connection is stopped.
const DEPTH: usize = 8;

pub(crate) struct Sftp {
    /// The address without its password.
    name: String,
    host: String,
    port: u16,
    path: String,
    user: String,
    pass: Option<String>,
    /// dm's own known-hosts file (see the module's description).
    known_hosts: Option<PathBuf>,
    /// Where `known_hosts` and the keys are looked for (`~/.ssh`).
    ssh_dir: Option<PathBuf>,
}

pub(crate) struct Conn {
    /// Kept for the connection's sake: dropping it disconnects.
    _ssh: client::Handle<Keys>,
    sftp: Arc<RawSftpSession>,
    file: Option<SftpHandle>,
    /// Where the next read request starts.
    next: u64,
    /// No read request starts here or past it (see `Source::limit`).
    end: u64,
    pending: VecDeque<(u64, JoinHandle<Result<Data, SftpError>>)>,
    /// A reply's bytes not yet handed out.
    left: Vec<u8>,
    left_at: usize,
    eof: bool,
}

/// A host key recorded in a known-hosts file.
struct Recorded {
    file: PathBuf,
    line: usize,
    key: PublicKey,
}

/// The client's host-key check (see the module's description).
pub(crate) struct Keys {
    host: String,
    port: u16,
    recorded: Arc<Vec<Recorded>>,
    store: Option<PathBuf>,
    /// Why the key was refused.
    refused: Arc<Mutex<Option<String>>>,
}

impl Keys {
    fn check(&self, key: &PublicKey) -> Result<(), String> {
        let fp = key.fingerprint(HashAlg::Sha256);
        if self.recorded.is_empty() {
            let Some(store) = &self.store else {
                return Err(format!(
                    "the server's host key ({fp}) isn't known: connect once with ssh to record it in ~/.ssh/known_hosts"
                ));
            };
            return learn(&self.host, self.port, key, store)
                .map_err(|e| format!("can't save the server's host key in {}: {e}", store.display()));
        }
        if self.recorded.iter().any(|r| r.key.key_data() == key.key_data()) {
            return Ok(());
        }
        let r = &self.recorded[0];
        Err(format!(
            "the server's host key ({fp}) isn't the one recorded for it: someone may be in the way; if the key was changed on purpose, remove line {} of {}",
            r.line,
            r.file.display()
        ))
    }
}

/// Add `host`'s key to the known-hosts file `file`, as ssh writes it.
fn learn(host: &str, port: u16, key: &PublicKey, file: &Path) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    if let Some(d) = file.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut f = std::fs::OpenOptions::new().read(true).append(true).create(true).open(file)?;
    let mut last = *b"\n";
    if f.seek(SeekFrom::End(-1)).is_ok() {
        f.read_exact(&mut last)?;
    }
    let name = if port == 22 { host.to_string() } else { format!("[{host}]:{port}") };
    let line = key.to_openssh().map_err(std::io::Error::other)?;
    let lead = if last[0] == b'\n' { "" } else { "\n" };
    f.write_all(format!("{lead}{name} {line}\n").as_bytes())
}

impl client::Handler for Keys {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let key = match key {
            PublicKeyOrCertificate::PublicKey { key, .. } => key.clone(),
            PublicKeyOrCertificate::Certificate(c) => PublicKey::new(c.public_key().clone(), ""),
        };
        match self.check(&key) {
            Ok(()) => Ok(true),
            Err(why) => {
                *self.refused.lock().unwrap() = Some(why);
                Ok(false)
            }
        }
    }
}

fn io_fail(e: std::io::Error) -> Fail {
    match e.kind() {
        ErrorKind::Unsupported => Fail::Fatal(Error::Unsupported(e.to_string())),
        ErrorKind::PermissionDenied => Fail::Fatal(Error::ProxyLogin),
        ErrorKind::InvalidInput => Fail::Fatal(Error::Client(e.to_string())),
        _ => Fail::Again(e.to_string()),
    }
}

fn ssh_fail(e: russh::Error) -> Fail {
    match e {
        // Servers at their limit of unauthenticated connections (OpenSSH's MaxStartups)
        // close new ones before the handshake ends.
        russh::Error::Disconnect | russh::Error::HUP => {
            Fail::Busy("the server closed the connection before the login (it may limit connections)".into())
        }
        russh::Error::IO(e)
            if matches!(
                e.kind(),
                ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::BrokenPipe
            ) =>
        {
            Fail::Busy("the server closed the connection before the login (it may limit connections)".into())
        }
        e => Fail::Again(format!("SSH: {e}")),
    }
}

/// Whether the key types `a` and `b` are the same (RSA whatever its signature hash).
fn same_type(a: &Algorithm, b: &Algorithm) -> bool {
    matches!((a, b), (Algorithm::Rsa { .. }, Algorithm::Rsa { .. })) || a == b
}

impl Sftp {
    pub(crate) fn new(url: &Url, headers: &[(String, String)], known_hosts: Option<PathBuf>) -> Result<Self, Error> {
        let host = url.host_str().ok_or_else(|| Error::Client("the address has no server".into()))?;
        // An IPv6 address without its brackets, as known-hosts files have it.
        let host = host.trim_start_matches('[').trim_end_matches(']').to_string();
        let raw = percent_decode(url.path());
        let path = match raw.strip_prefix("/~/") {
            Some(home) => home.to_string(),
            None => raw,
        };
        if path.is_empty() || path == "/" || path.ends_with('/') {
            return Err(Error::Unsupported("the address is a folder: dm downloads files over SFTP".into()));
        }
        let login = basic(headers);
        let user = if !url.username().is_empty() {
            percent_decode(url.username())
        } else if let Some((u, _)) = &login {
            u.clone()
        } else {
            std::env::var("USER")
                .or_else(|_| std::env::var("USERNAME"))
                .map_err(|_| Error::Client("the address has no user name".into()))?
        };
        let pass = match url.password() {
            Some(p) => Some(percent_decode(p)),
            None => login.map(|(_, p)| p).filter(|p| !p.is_empty()),
        };
        let mut name = url.clone();
        let _ = name.set_password(None);
        Ok(Self {
            name: name.to_string(),
            host,
            port: url.port().unwrap_or(22),
            path,
            user,
            pass,
            known_hosts,
            ssh_dir: std::env::home_dir().map(|h| h.join(".ssh")),
        })
    }

    /// The host keys recorded for the server, in `~/.ssh/known_hosts` and dm's file.
    fn recorded(&self) -> Vec<Recorded> {
        let system = self.ssh_dir.as_ref().map(|d| d.join("known_hosts"));
        let mut out = Vec::new();
        for file in system.iter().chain(self.known_hosts.iter()) {
            // A file that can't be read counts as empty, as for ssh.
            for (line, key) in known_host_keys_path(&self.host, self.port, file).unwrap_or_default() {
                out.push(Recorded { file: file.clone(), line, key });
            }
        }
        out
    }

    async fn login(&self, ssh: &mut client::Handle<Keys>) -> Result<(), Fail> {
        let refused = || {
            Fail::Fatal(Error::Remote(match &self.pass {
                Some(_) => format!("the server refused the login of {}", self.user),
                None => format!(
                    "the server refused the login of {}: give a password, or keep a key without a passphrase in ~/.ssh",
                    self.user
                ),
            }))
        };
        let err = |e: russh::Error| Fail::Again(format!("SSH: {e}"));
        if let Some(pass) = &self.pass {
            if ssh.authenticate_password(&self.user, pass).await.map_err(err)?.success() {
                return Ok(());
            }
            // Servers that ask through PAM take the password as keyboard-interactive.
            let mut r = ssh.authenticate_keyboard_interactive_start(&self.user, None).await.map_err(err)?;
            for _ in 0..4 {
                match r {
                    KeyboardInteractiveAuthResponse::Success => return Ok(()),
                    KeyboardInteractiveAuthResponse::Failure { .. } => break,
                    // Only hidden prompts are taken for the password.
                    KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } if prompts.iter().all(|p| !p.echo) => {
                        let answers = prompts.iter().map(|_| pass.clone()).collect();
                        r = ssh.authenticate_keyboard_interactive_respond(answers).await.map_err(err)?;
                    }
                    KeyboardInteractiveAuthResponse::InfoRequest { .. } => break,
                }
            }
            return Err(refused());
        }
        for name in ["id_ed25519", "id_ecdsa", "id_rsa"] {
            let Some(path) = self.ssh_dir.as_ref().map(|d| d.join(name)) else { break };
            // Missing, or with a passphrase: skipped.
            let Ok(key) = russh::keys::load_secret_key(&path, None) else { continue };
            let hash = if matches!(key.algorithm(), Algorithm::Rsa { .. }) {
                ssh.best_supported_rsa_hash().await.ok().flatten().flatten()
            } else {
                None
            };
            let r = ssh
                .authenticate_publickey(&self.user, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
                .await
                .map_err(err)?;
            if matches!(r, AuthResult::Success) {
                return Ok(());
            }
        }
        Err(refused())
    }

    fn sftp_fail(&self, e: SftpError) -> Fail {
        match &e {
            SftpError::Status(s) if s.status_code == StatusCode::NoSuchFile => {
                Fail::Fatal(Error::Remote(format!("the server has no file {}", self.path)))
            }
            SftpError::Status(s) if s.status_code == StatusCode::PermissionDenied => {
                Fail::Fatal(Error::Remote(format!("the server won't let {} read {}", self.user, self.path)))
            }
            _ => Fail::Again(format!("SFTP: {e}")),
        }
    }
}

impl Conn {
    fn drop_pending(&mut self) {
        for (_, h) in self.pending.drain(..) {
            h.abort();
        }
    }

    fn fill(&mut self) {
        let Some(file) = &self.file else { return };
        while self.pending.len() < DEPTH && self.next < self.end {
            let (s, f, at) = (self.sftp.clone(), file.clone(), self.next);
            self.pending.push_back((at, tokio::spawn(async move { s.read(f, at, READ_LEN).await })));
            self.next += READ_LEN as u64;
        }
    }
}

impl Drop for Conn {
    /// Read requests in flight die with the connection (a dropped JoinHandle doesn't
    /// stop its task).
    fn drop(&mut self) {
        self.drop_pending();
    }
}

impl Source for Sftp {
    type Conn = Conn;

    fn name(&self) -> &str {
        &self.name
    }

    async fn connect(&self, link: &Link) -> Result<(Conn, Meta), Fail> {
        let tcp = connect::connect(link, &self.host, self.port).await.map_err(io_fail)?;
        let recorded = self.recorded();
        let mut config = client::Config {
            inactivity_timeout: Some(Duration::from_secs(120)),
            keepalive_interval: Some(Duration::from_secs(15)),
            ..Default::default()
        };
        if !recorded.is_empty() {
            // Offer only the key types recorded for the server.
            let known: Vec<Algorithm> = config
                .preferred
                .key
                .iter()
                .filter(|a| recorded.iter().any(|r| same_type(a, &r.key.algorithm())))
                .cloned()
                .collect();
            config.preferred.key = known.into();
        }
        let refused = Arc::new(Mutex::new(None));
        let keys = Keys {
            host: self.host.clone(),
            port: self.port,
            recorded: Arc::new(recorded),
            store: self.known_hosts.clone(),
            refused: refused.clone(),
        };
        let ssh = tokio::time::timeout(LOGIN_TIMEOUT, async {
            let mut ssh = client::connect_stream(Arc::new(config), tcp, keys).await.map_err(|e| {
                match refused.lock().unwrap().take() {
                    Some(why) => Fail::Fatal(Error::Remote(why)),
                    None => ssh_fail(e),
                }
            })?;
            self.login(&mut ssh).await?;
            Ok::<_, Fail>(ssh)
        })
        .await
        .map_err(|_| Fail::Again("the server didn't finish the login".into()))??;
        let channel = ssh.channel_open_session().await.map_err(|e| Fail::Again(format!("SSH: {e}")))?;
        channel.request_subsystem(true, "sftp").await.map_err(|e| Fail::Again(format!("SSH: {e}")))?;
        let sftp = RawSftpSession::new(channel.into_stream());
        sftp.set_timeout(REQUEST_TIMEOUT.as_secs());
        sftp.init().await.map_err(|e| Fail::Again(format!("SFTP: {e}")))?;
        let attrs: FileAttributes = sftp.stat(self.path.as_str()).await.map_err(|e| self.sftp_fail(e))?.attrs;
        if attrs.is_dir() {
            return Err(Fail::Fatal(Error::Unsupported(format!("{} is a folder: dm downloads files over SFTP", self.path))));
        }
        let validator = attrs.size.zip(attrs.mtime).map(|(s, m)| format!("{s} bytes, changed {m}"));
        let c = Conn {
            _ssh: ssh,
            sftp: Arc::new(sftp),
            file: None,
            next: 0,
            end: u64::MAX,
            pending: VecDeque::new(),
            left: Vec::new(),
            left_at: 0,
            eof: false,
        };
        Ok((c, Meta { size: attrs.size, validator, ranges: true }))
    }

    async fn start(&self, c: &mut Conn, offset: u64) -> Result<(), Fail> {
        if c.file.is_some() {
            self.stop(c, false).await?;
        }
        let h = c
            .sftp
            .open(self.path.as_str(), OpenFlags::READ, FileAttributes::default())
            .await
            .map_err(|e| self.sftp_fail(e))?;
        c.file = Some(h.handle);
        c.next = offset;
        c.end = u64::MAX;
        c.left.clear();
        c.left_at = 0;
        c.eof = false;
        Ok(())
    }

    fn limit(&self, c: &mut Conn, end: u64) {
        c.end = end;
    }

    async fn read(&self, c: &mut Conn, buf: &mut [u8]) -> Result<usize, Fail> {
        loop {
            if c.left_at < c.left.len() {
                let n = buf.len().min(c.left.len() - c.left_at);
                buf[..n].copy_from_slice(&c.left[c.left_at..c.left_at + n]);
                c.left_at += n;
                return Ok(n);
            }
            if c.eof {
                return Ok(0);
            }
            c.fill();
            let Some((at, h)) = c.pending.pop_front() else {
                return Err(Fail::Again("no transfer".into()));
            };
            let r = h.await.map_err(|e| Fail::Again(format!("SFTP: {e}")))?;
            match r {
                Ok(d) => {
                    if (d.data.len() as u32) < READ_LEN {
                        // A short read: the requests after it start past a gap, so
                        // they're asked again from the end of this one.
                        c.drop_pending();
                        c.next = at + d.data.len() as u64;
                        if d.data.is_empty() {
                            c.eof = true;
                        }
                    }
                    c.left = d.data;
                    c.left_at = 0;
                }
                Err(SftpError::Status(s)) if s.status_code == StatusCode::Eof => {
                    c.drop_pending();
                    c.eof = true;
                }
                Err(e) => return Err(self.sftp_fail(e)),
            }
        }
    }

    async fn stop(&self, c: &mut Conn, _at_end: bool) -> Result<(), Fail> {
        c.drop_pending();
        c.left.clear();
        c.left_at = 0;
        if let Some(h) = c.file.take() {
            // The replies of the dropped reads are discarded as they come.
            tokio::time::timeout(Duration::from_secs(5), c.sftp.close(h))
                .await
                .map_err(|_| Fail::Again("the server didn't answer".into()))?
                .map_err(|e| Fail::Again(format!("SFTP: {e}")))?;
        }
        Ok(())
    }
}

/// Download the file at `url` (`sftp://`) to `out` over `links`.
pub async fn download(url: &str, out: &Path, links: &[Link], opts: Options) -> Result<Summary, Error> {
    let u = Url::parse(url).map_err(|_| Error::Client("not a valid address".into()))?;
    let src = Arc::new(Sftp::new(&u, &opts.headers, opts.known_hosts.clone())?);
    crate::ranged::download(src, out, links, opts).await
}

#[cfg(test)]
#[path = "sftp_tests.rs"]
mod tests;
