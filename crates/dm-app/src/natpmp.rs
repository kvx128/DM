//! Asking the router to forward the torrents' port, beside librqbit's UPnP (routers
//! answer one or another): PCP (RFC 6887) first, then NAT-PMP (RFC 6886), its
//! predecessor, when the router says it only speaks that or doesn't answer PCP. The
//! requests go to the torrents' network's gateway from a socket bound to that network,
//! never another one. IPv4 only: no IPv6 firewall openings.

use librqbit_dualstack_sockets::{BindDevice, BindOpts, UdpSocket};
use ring::rand::{SecureRandom, SystemRandom};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::sync::oneshot;

/// The port routers answer PCP and NAT-PMP on.
pub const PORT: u16 = 5351;
/// How long a mapping is asked for; it is renewed at half that.
const LIFETIME: u32 = 3600;
/// Waits before giving up on an answer: 250 ms, doubling (the RFCs go on longer).
const TRIES: u32 = 4;
/// After no answer, or a refusal, ask again this much later (the router may change).
const AGAIN: Duration = Duration::from_secs(600);

const OP_ADDRESS: u8 = 0;
const OP_UDP: u8 = 1;
const OP_TCP: u8 = 2;

const PCP_VERSION: u8 = 2;
const PCP_MAP: u8 = 1;
const PROTO_TCP: u8 = 6;
const PROTO_UDP: u8 = 17;
/// PCP's request and answer for MAP: a 24-byte header and 36 bytes of MAP.
const PCP_LEN: usize = 60;

/// Which protocol the router answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    Pcp,
    NatPmp,
}

impl Via {
    fn name(self) -> &'static str {
        match self {
            Via::Pcp => "PCP",
            Via::NatPmp => "NAT-PMP",
        }
    }
}

/// What the router said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Asking,
    /// Forwarded: the public address, if the router said it, and the public port.
    Mapped { address: Option<Ipv4Addr>, port: u16, via: Via },
    NoAnswer,
    Refused { via: Via, why: String },
}

impl State {
    /// For Settings.
    pub fn describe(&self) -> String {
        match self {
            State::Asking => "asking the router (PCP, NAT-PMP)…".into(),
            State::Mapped { address: Some(a), port, via } => format!("the router forwards {a}:{port} ({})", via.name()),
            State::Mapped { address: None, port, via } => format!("the router forwards port {port} ({})", via.name()),
            State::NoAnswer => "the router doesn't answer PCP or NAT-PMP".into(),
            State::Refused { via, why } => format!("the router refused {}: {why}", via.name()),
        }
    }
}

struct Client {
    sock: UdpSocket,
    gateway: SocketAddr,
    /// The address requests come from, which PCP asks to be named.
    local: Ipv4Addr,
}

#[derive(Debug)]
enum Fail {
    NoAnswer,
    /// It answered that it doesn't speak this version (PCP to a NAT-PMP router).
    NotSpoken,
    Refused(Via, String),
}

/// A mapping made: by which protocol, the public address and port, and its lifetime.
type Made = (Via, Option<Ipv4Addr>, u16, u32);

impl Client {
    /// Send `req` until `pick` accepts an answer from the gateway; None if none came.
    async fn ask<T>(&self, req: &[u8], pick: impl Fn(&[u8]) -> Option<T>) -> Option<T> {
        let mut buf = [0u8; 1100];
        for i in 0..TRIES {
            if self.sock.send_to(req, self.gateway).await.is_err() {
                return None;
            }
            let wait = Duration::from_millis(250 << i);
            let got = tokio::time::timeout(wait, async {
                loop {
                    match self.sock.recv_from(&mut buf).await {
                        Ok((n, from)) if from == self.gateway => {
                            if let Some(t) = pick(&buf[..n]) {
                                return Some(t);
                            }
                        }
                        Ok(_) => continue,
                        // Windows reports an ICMP "port unreachable" as an error here.
                        Err(_) => return None,
                    }
                }
            })
            .await;
            match got {
                Ok(r) => return r,
                Err(_) => continue,
            }
        }
        None
    }

    /// A NAT-PMP request's answer (`len` bytes at least when it worked).
    async fn natpmp(&self, req: &[u8], len: usize) -> Result<Vec<u8>, Fail> {
        let op = req[1] | 0x80;
        let r = self
            .ask(req, |b| {
                let worked = b.len() >= 4 && u16::from_be_bytes([b[2], b[3]]) == 0;
                (b.len() >= 4 && b[0] == 0 && b[1] == op && (b.len() >= len || !worked)).then(|| b.to_vec())
            })
            .await
            .ok_or(Fail::NoAnswer)?;
        match u16::from_be_bytes([r[2], r[3]]) {
            0 => Ok(r),
            code => Err(Fail::Refused(Via::NatPmp, natpmp_text(code))),
        }
    }

    async fn natpmp_address(&self) -> Option<Ipv4Addr> {
        let r = self.natpmp(&[0, OP_ADDRESS], 12).await.ok()?;
        Some(Ipv4Addr::new(r[8], r[9], r[10], r[11]))
    }

    /// Map `port` by NAT-PMP (also asked for outside), or delete its mapping with
    /// `lifetime` 0. Returns the public port and the lifetime granted.
    async fn natpmp_map(&self, op: u8, port: u16, lifetime: u32) -> Result<(u16, u32), Fail> {
        let mut req = [0u8; 12];
        req[1] = op;
        req[4..6].copy_from_slice(&port.to_be_bytes());
        // Asking for no public port (0) along with no lifetime deletes the mapping.
        let outside = if lifetime == 0 { 0 } else { port };
        req[6..8].copy_from_slice(&outside.to_be_bytes());
        req[8..12].copy_from_slice(&lifetime.to_be_bytes());
        let r = self.natpmp(&req, 16).await?;
        Ok((u16::from_be_bytes([r[10], r[11]]), u32::from_be_bytes([r[12], r[13], r[14], r[15]])))
    }

    /// TCP and UDP by NAT-PMP.
    async fn natpmp_both(&self, port: u16) -> Result<Made, Fail> {
        let (outside, lifetime) = self.natpmp_map(OP_TCP, port, LIFETIME).await?;
        // uTP and the DHT's port aren't this one; UDP mapped all the same.
        let _ = self.natpmp_map(OP_UDP, port, LIFETIME).await;
        Ok((Via::NatPmp, self.natpmp_address().await, outside, lifetime))
    }

    /// Map `port` for `proto` by PCP (or delete it, with `lifetime` 0), with `nonce`,
    /// the same for the mapping's whole life.
    async fn pcp_map(&self, nonce: &[u8; 12], proto: u8, port: u16, lifetime: u32) -> Result<Made, Fail> {
        let req = pcp_request(self.local, nonce, proto, port, lifetime);
        match self.ask(&req, |b| pcp_answer(b, nonce, proto, port)).await {
            None => Err(Fail::NoAnswer),
            Some(PcpAnswer::NotSpoken) => Err(Fail::NotSpoken),
            Some(PcpAnswer::Refused(code)) => Err(Fail::Refused(Via::Pcp, pcp_text(code))),
            Some(PcpAnswer::Mapped { port, lifetime, address }) => Ok((Via::Pcp, address, port, lifetime)),
        }
    }

    /// TCP and UDP by PCP.
    async fn pcp_both(&self, port: u16, nonces: &[[u8; 12]; 2]) -> Result<Made, Fail> {
        let made = self.pcp_map(&nonces[0], PROTO_TCP, port, LIFETIME).await?;
        let _ = self.pcp_map(&nonces[1], PROTO_UDP, port, LIFETIME).await;
        Ok(made)
    }

    /// Map TCP and UDP by whichever the router speaks: PCP, unless it is known to
    /// speak only NAT-PMP.
    async fn map(&self, port: u16, nonces: &[[u8; 12]; 2], speaks: Option<Via>) -> Result<Made, Fail> {
        if speaks == Some(Via::NatPmp) {
            return self.natpmp_both(port).await;
        }
        match self.pcp_both(port, nonces).await {
            Err(Fail::NotSpoken | Fail::NoAnswer) => match self.natpmp_both(port).await {
                // Neither: say so as no answer.
                Err(Fail::NotSpoken) => Err(Fail::NoAnswer),
                r => r,
            },
            r => r,
        }
    }

    /// Delete the mappings made by `via`.
    async fn unmap(&self, via: Via, port: u16, nonces: &[[u8; 12]; 2]) {
        match via {
            Via::Pcp => {
                let _ = self.pcp_map(&nonces[0], PROTO_TCP, port, 0).await;
                let _ = self.pcp_map(&nonces[1], PROTO_UDP, port, 0).await;
            }
            Via::NatPmp => {
                let _ = self.natpmp_map(OP_TCP, port, 0).await;
                let _ = self.natpmp_map(OP_UDP, port, 0).await;
            }
        }
    }
}

/// A PCP MAP request (RFC 6887 §7.1, §11.1): this computer's address and port, and no
/// preference for the public ones (port: the same, if the router can; address: any
/// IPv4 one, `::ffff:0.0.0.0`). Lifetime 0 deletes the mapping.
fn pcp_request(local: Ipv4Addr, nonce: &[u8; 12], proto: u8, port: u16, lifetime: u32) -> [u8; PCP_LEN] {
    let mut r = [0u8; PCP_LEN];
    r[0] = PCP_VERSION;
    r[1] = PCP_MAP;
    r[4..8].copy_from_slice(&lifetime.to_be_bytes());
    r[8..24].copy_from_slice(&local.to_ipv6_mapped().octets());
    r[24..36].copy_from_slice(nonce);
    r[36] = proto;
    r[40..42].copy_from_slice(&port.to_be_bytes());
    let outside = if lifetime == 0 { 0 } else { port };
    r[42..44].copy_from_slice(&outside.to_be_bytes());
    r[44..60].copy_from_slice(&Ipv4Addr::UNSPECIFIED.to_ipv6_mapped().octets());
    r
}

#[derive(Debug, PartialEq, Eq)]
enum PcpAnswer {
    Mapped { port: u16, lifetime: u32, address: Option<Ipv4Addr> },
    Refused(u8),
    /// The router doesn't speak this version: a NAT-PMP router's answer to PCP.
    NotSpoken,
}

/// `b` as the answer to a MAP request for `proto` and `port` with `nonce`, if it is one.
fn pcp_answer(b: &[u8], nonce: &[u8; 12], proto: u8, port: u16) -> Option<PcpAnswer> {
    let op = PCP_MAP | 0x80;
    // A NAT-PMP router's "unsupported version" (RFC 6886 §3.5): version 0, result 1.
    if b.len() >= 4 && b[0] == 0 && b[1] == op {
        return (u16::from_be_bytes([b[2], b[3]]) == 1).then_some(PcpAnswer::NotSpoken);
    }
    if b.len() < 24 || b[1] != op {
        return None;
    }
    let code = b[3];
    // UNSUPP_VERSION, with the version the router speaks.
    if code == 1 {
        return Some(PcpAnswer::NotSpoken);
    }
    if b[0] != PCP_VERSION {
        return None;
    }
    let ours = b.len() >= PCP_LEN && b[24..36] == nonce[..] && b[36] == proto && b[40..42] == port.to_be_bytes();
    if code != 0 {
        // A refusal may come without the request's MAP part (RFC 6887 §7.2).
        return (b.len() < PCP_LEN || ours).then_some(PcpAnswer::Refused(code));
    }
    if !ours {
        return None;
    }
    let lifetime = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
    let mut a = [0u8; 16];
    a.copy_from_slice(&b[44..60]);
    let address = std::net::Ipv6Addr::from(a).to_ipv4_mapped().filter(|a| !a.is_unspecified());
    Some(PcpAnswer::Mapped { port: u16::from_be_bytes([b[42], b[43]]), lifetime, address })
}

fn natpmp_text(code: u16) -> String {
    match code {
        1 => "unsupported version".into(),
        2 => "not allowed (turned off on the router?)".into(),
        3 => "the router has no public address".into(),
        4 => "the router is out of mappings".into(),
        5 => "unsupported request".into(),
        c => format!("result {c}"),
    }
}

/// PCP's result codes (RFC 6887 §7.4).
fn pcp_text(code: u8) -> String {
    match code {
        1 => "unsupported version".into(),
        2 => "not allowed (turned off on the router?)".into(),
        3 => "a request it couldn't read".into(),
        4 => "it doesn't do port mapping".into(),
        5 | 6 => "an option it doesn't take".into(),
        7 => "a network failure on the router".into(),
        8 => "the router is out of mappings".into(),
        9 => "it doesn't map that protocol".into(),
        10 => "this computer has all the mappings it may have".into(),
        11 => "it can't give the public address or port asked for".into(),
        12 => "this computer is behind another router (address mismatch)".into(),
        13 => "too many remote peers".into(),
        c => format!("result {c}"),
    }
}

/// A running mapping. `stop` deletes it (waiting a few seconds at most).
pub struct Forward {
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl Forward {
    /// Map `port` (TCP and UDP) at `gateway`, from `local` (port 0) on `device`, and keep
    /// it until stopped. `report` hears each change.
    pub fn start(
        local: Ipv4Addr,
        device: Option<BindDevice>,
        gateway: SocketAddr,
        port: u16,
        report: impl Fn(State) + Send + Sync + 'static,
    ) -> Result<Forward, String> {
        let sock = UdpSocket::bind_udp(
            SocketAddr::from((local, 0)),
            BindOpts { device: device.as_ref(), request_dualstack: false, ..Default::default() },
        )
        .map_err(|e| format!("port mapping socket: {e}"))?;
        // PCP asks for the address requests come from: the one the socket has.
        let local = match sock.socket().local_addr().map(|a| a.ip()) {
            Ok(IpAddr::V4(a)) if !a.is_unspecified() => a,
            _ => local,
        };
        // A random nonce for each mapping (RFC 6887 §11.1), kept for its renewals and
        // its deletion.
        let mut nonces = [[0u8; 12]; 2];
        let rng = SystemRandom::new();
        for n in &mut nonces {
            rng.fill(n).map_err(|_| "no random numbers for PCP".to_string())?;
        }
        let (tx, mut rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let c = Client { sock, gateway, local };
            // The protocol the mappings were made by, to delete them by; and the one the
            // router answered last, to renew them by (PCP is tried again after a failure).
            let (mut mapped, mut speaks) = (None, None);
            loop {
                report(State::Asking);
                let wait = match c.map(port, &nonces, speaks).await {
                    Ok((via, address, outside, lifetime)) => {
                        (mapped, speaks) = (Some(via), Some(via));
                        report(State::Mapped { address, port: outside, via });
                        Duration::from_secs(u64::from(lifetime.max(120)) / 2)
                    }
                    Err(e) => {
                        speaks = None;
                        report(match e {
                            Fail::Refused(via, why) => State::Refused { via, why },
                            Fail::NoAnswer | Fail::NotSpoken => State::NoAnswer,
                        });
                        AGAIN
                    }
                };
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = &mut rx => break,
                }
            }
            if let Some(via) = mapped {
                c.unmap(via, port, &nonces).await;
            }
        });
        Ok(Forward { stop: Some(tx), task })
    }

    pub async fn stop(mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if tokio::time::timeout(Duration::from_secs(5), &mut self.task).await.is_err() {
            self.task.abort();
        }
    }
}

#[cfg(test)]
#[path = "natpmp_tests.rs"]
mod tests;
