//! Remote control's settings and its checks: who may log in, with what, and from where.
//! The server itself is `crate::remote` (desktop only).
//!
//! It is off until the user turns it on and gives a password. dm keeps only a PBKDF2
//! verifier of the password, so it survives restarts everywhere. A login gives a token,
//! kept in memory only (a restart or a new password ends every login); failed logins
//! slow down all logins. Connections are taken only from this computer, or, if the user
//! allows other devices, from private addresses (a home network) that reach dm over a
//! network that isn't metered (or a phone or mobile connection) and has data left.

use super::*;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use ring::rand::{SecureRandom, SystemRandom};
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroU32;

pub const DEFAULT_PORT: u16 = 8765;
/// The shortest password allowed.
pub const MIN_PASSWORD: usize = 8;
const ROUNDS: u32 = 100_000;
/// Logins kept at once; the oldest goes first.
const MAX_TOKENS: usize = 20;
/// The wait after a failed login, and after `SLOW_AFTER` in a row.
const WAIT: Duration = Duration::from_secs(1);
const SLOW_AFTER: u32 = 5;
const SLOW_WAIT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct SavedRemote {
    on: bool,
    port: u16,
    /// Other devices may connect (from private addresses), not only this computer.
    others: bool,
    verifier: Option<Verifier>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Verifier {
    salt: String,
    hash: String,
    rounds: u32,
}

impl Verifier {
    fn new(password: &str) -> Self {
        let mut salt = [0u8; 16];
        SystemRandom::new().fill(&mut salt).expect("system random");
        let mut hash = [0u8; 32];
        ring::pbkdf2::derive(ring::pbkdf2::PBKDF2_HMAC_SHA256, rounds(ROUNDS), &salt, password.as_bytes(), &mut hash);
        Verifier { salt: B64.encode(salt), hash: B64.encode(hash), rounds: ROUNDS }
    }

    fn verify(&self, password: &str) -> bool {
        let (Ok(salt), Ok(hash)) = (B64.decode(&self.salt), B64.decode(&self.hash)) else { return false };
        ring::pbkdf2::verify(ring::pbkdf2::PBKDF2_HMAC_SHA256, rounds(self.rounds), &salt, password.as_bytes(), &hash).is_ok()
    }
}

fn rounds(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n.max(1)).expect("not zero")
}

/// Where the server listens: set when remote control is on and has a password.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bind {
    pub port: u16,
    pub others: bool,
}

/// Logins, in memory only.
#[derive(Default)]
pub(super) struct Auth {
    /// SHA-256 of each token given out (compared as hashes, so timing tells nothing).
    tokens: Vec<[u8; 32]>,
    fails: u32,
    next_try: Option<Instant>,
}

pub(super) struct Remote {
    saved: SavedRemote,
    pub(super) auth: Auth,
    /// Why the server isn't listening, if it should be.
    error: Option<String>,
    tx: tokio::sync::watch::Sender<Option<Bind>>,
}

impl Remote {
    pub(super) fn load(saved: Option<SavedRemote>) -> Self {
        let saved = saved.unwrap_or(SavedRemote { port: DEFAULT_PORT, ..Default::default() });
        let (tx, _) = tokio::sync::watch::channel(None);
        let r = Remote { saved, auth: Auth::default(), error: None, tx };
        r.tx.send_replace(r.bind());
        r
    }

    pub(super) fn saved(&self) -> SavedRemote {
        self.saved.clone()
    }

    fn bind(&self) -> Option<Bind> {
        let s = &self.saved;
        (s.on && s.verifier.is_some() && !cfg!(mobile)).then_some(Bind { port: s.port, others: s.others })
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct RemoteView {
    /// Remote control can run here (not on a phone).
    pub possible: bool,
    pub on: bool,
    pub port: u16,
    pub others: bool,
    pub has_password: bool,
    pub error: Option<String>,
    /// Addresses to open in a browser, while it is on.
    pub addresses: Vec<String>,
}

/// Why a login failed.
#[derive(Debug, PartialEq, Eq)]
pub enum LoginError {
    Off,
    /// Too many failed logins: try again in this many seconds.
    Wait(u64),
    Wrong,
}

/// Private addresses: this computer, a home network (RFC 1918) or a link (169.254/16).
/// Peers elsewhere, and all IPv6 peers but this computer, are refused.
pub fn private_peer(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| private_peer(IpAddr::V4(v4))),
    }
}

impl Manager {
    pub fn remote_view(&self) -> RemoteView {
        self.remote_view_in(&mut self.lock())
    }

    pub(super) fn remote_view_in(&self, g: &mut Inner) -> RemoteView {
        let r = &g.remote;
        let (on, port, others) = (r.saved.on, r.saved.port, r.saved.others);
        let (has_password, error) = (r.saved.verifier.is_some(), r.error.clone());
        let mut addresses = Vec::new();
        if on && has_password {
            addresses.push(format!("http://127.0.0.1:{port}/"));
            if others {
                let nets = self.networks(g);
                for n in nets.iter().filter(|n| n.usable && !metered(n) && !g.capped(&n.name)) {
                    if let Some(ip) = n.ipv4.filter(|ip| ip.is_private()) {
                        addresses.push(format!("http://{ip}:{port}/"));
                    }
                }
            }
        }
        RemoteView { possible: !cfg!(mobile), on, port, others, has_password, error, addresses }
    }

    /// Change remote control's settings. A new password ends every login; one is needed
    /// to turn it on.
    pub fn set_remote(&self, on: bool, port: u16, others: bool, password: Option<String>) -> Result<(), String> {
        if cfg!(mobile) {
            return Err("Remote control isn't available on a phone".into());
        }
        if port < 1024 {
            return Err("Choose a port from 1024 to 65535".into());
        }
        let password = password.filter(|p| !p.is_empty());
        if let Some(p) = &password
            && p.chars().count() < MIN_PASSWORD
        {
            return Err(format!("The password needs at least {MIN_PASSWORD} characters"));
        }
        // (PBKDF2 takes a while: not while holding the queue.)
        let verifier = password.map(|p| Verifier::new(&p));
        let mut g = self.lock();
        if on && verifier.is_none() && g.remote.saved.verifier.is_none() {
            return Err("Choose a password first".into());
        }
        let r = &mut g.remote;
        if let Some(v) = verifier {
            r.saved.verifier = Some(v);
            r.auth = Auth::default();
        }
        let was = r.bind();
        r.saved.on = on;
        r.saved.port = port;
        r.saved.others = others;
        r.error = None;
        let bind = r.bind();
        // Off, or somewhere else: every login ends (a page kept open logs in again).
        if bind != was {
            r.auth.tokens.clear();
        }
        r.tx.send_if_modified(|b| std::mem::replace(b, bind) != bind);
        self.save(&mut g);
        Ok(())
    }

    /// Where the server should listen, as it changes.
    pub fn remote_bind(&self) -> tokio::sync::watch::Receiver<Option<Bind>> {
        self.lock().remote.tx.subscribe()
    }

    /// The server's state, for Settings (None: listening, or off).
    pub fn set_remote_error(&self, e: Option<String>) {
        self.lock().remote.error = e;
    }

    /// Check a password and give a token for the requests that follow.
    pub fn remote_login(&self, password: &str) -> Result<String, LoginError> {
        let verifier = {
            let mut g = self.lock();
            let r = &mut g.remote;
            if r.bind().is_none() {
                return Err(LoginError::Off);
            }
            let now = Instant::now();
            if let Some(t) = r.auth.next_try.filter(|&t| t > now) {
                return Err(LoginError::Wait((t - now).as_secs() + 1));
            }
            // Until this one is checked, no other.
            r.auth.next_try = Some(now + WAIT);
            r.saved.verifier.clone().ok_or(LoginError::Off)?
        };
        let ok = verifier.verify(password);
        let mut g = self.lock();
        let a = &mut g.remote.auth;
        if !ok {
            a.fails += 1;
            a.next_try = Some(Instant::now() + if a.fails >= SLOW_AFTER { SLOW_WAIT } else { WAIT });
            return Err(LoginError::Wrong);
        }
        a.fails = 0;
        a.next_try = None;
        let mut token = [0u8; 32];
        SystemRandom::new().fill(&mut token).expect("system random");
        let token = B64.encode(token);
        if a.tokens.len() >= MAX_TOKENS {
            a.tokens.remove(0);
        }
        a.tokens.push(digest(&token));
        Ok(token)
    }

    /// Whether `token` is a login given out since the password was last set.
    pub fn remote_token_ok(&self, token: &str) -> bool {
        let g = self.lock();
        g.remote.bind().is_some() && g.remote.auth.tokens.contains(&digest(token))
    }

    pub fn remote_logout(&self, token: &str) {
        let d = digest(token);
        self.lock().remote.auth.tokens.retain(|t| *t != d);
    }

    /// Whether a connection from `peer`, arriving at this computer's address `local`, may
    /// be served: from this computer; or, when others may connect, from a private
    /// address over a network dm knows that isn't metered (see [`metered`]) and has
    /// data left (a phone tethered to this computer is on a private network too).
    pub fn remote_allowed(&self, local: SocketAddr, peer: SocketAddr) -> bool {
        let (local, peer) = (unmap(local.ip()), unmap(peer.ip()));
        if local.is_loopback() && peer.is_loopback() {
            return true;
        }
        let mut g = self.lock();
        if !g.remote.saved.others || !private_peer(peer) {
            return false;
        }
        let nets = self.networks(&mut g);
        nets.iter()
            .find(|n| n.ipv4.map(IpAddr::V4) == Some(local))
            .is_some_and(|n| !metered(n) && !g.capped(&n.name))
    }
}

fn unmap(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    }
}

fn digest(token: &str) -> [u8; 32] {
    let d = ring::digest::digest(&ring::digest::SHA256, token.as_bytes());
    d.as_ref().try_into().expect("32 bytes")
}
