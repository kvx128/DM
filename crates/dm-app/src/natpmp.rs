//! NAT-PMP (RFC 6886): ask the router to forward the torrents' port, beside librqbit's
//! UPnP (routers answer one or the other). The requests go to the torrents' network's
//! gateway from a socket bound to that network, never another one.

use librqbit_dualstack_sockets::{BindDevice, BindOpts, UdpSocket};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::sync::oneshot;

/// The port routers answer NAT-PMP on.
pub const PORT: u16 = 5351;
/// How long a mapping is asked for; it is renewed at half that.
const LIFETIME: u32 = 3600;
/// Waits before giving up on an answer: 250 ms, doubling (RFC 6886 goes on longer).
const TRIES: u32 = 4;
/// After no answer, or a refusal, ask again this much later (the router may change).
const AGAIN: Duration = Duration::from_secs(600);

const OP_ADDRESS: u8 = 0;
const OP_UDP: u8 = 1;
const OP_TCP: u8 = 2;

/// What the router said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Asking,
    /// Forwarded: the public address, if the router said it, and the public port.
    Mapped { address: Option<Ipv4Addr>, port: u16 },
    NoAnswer,
    Refused(String),
}

impl State {
    /// For Settings.
    pub fn describe(&self) -> String {
        match self {
            State::Asking => "asking the router (NAT-PMP)…".into(),
            State::Mapped { address: Some(a), port } => format!("the router forwards {a}:{port} (NAT-PMP)"),
            State::Mapped { address: None, port } => format!("the router forwards port {port} (NAT-PMP)"),
            State::NoAnswer => "the router doesn't answer NAT-PMP".into(),
            State::Refused(why) => format!("the router refused NAT-PMP: {why}"),
        }
    }
}

struct Client {
    sock: UdpSocket,
    gateway: SocketAddr,
}

enum Fail {
    NoAnswer,
    Refused(String),
}

impl Client {
    /// Send `req` and wait for its answer (`len` bytes at least) from the gateway.
    async fn ask(&self, req: &[u8], len: usize) -> Result<Vec<u8>, Fail> {
        let mut buf = [0u8; 64];
        for i in 0..TRIES {
            if self.sock.send_to(req, self.gateway).await.is_err() {
                return Err(Fail::NoAnswer);
            }
            let wait = Duration::from_millis(250 << i);
            let got = tokio::time::timeout(wait, async {
                loop {
                    match self.sock.recv_from(&mut buf).await {
                        Ok((n, from)) if from == self.gateway && n >= len && buf[0] == 0 && buf[1] == req[1] | 0x80 => {
                            return Some(buf[..n].to_vec());
                        }
                        Ok(_) => continue,
                        // Windows reports an ICMP "port unreachable" as an error here.
                        Err(_) => return None,
                    }
                }
            })
            .await;
            match got {
                Ok(Some(r)) => {
                    let code = u16::from_be_bytes([r[2], r[3]]);
                    return if code == 0 { Ok(r) } else { Err(Fail::Refused(result_text(code))) };
                }
                Ok(None) => return Err(Fail::NoAnswer),
                Err(_) => continue,
            }
        }
        Err(Fail::NoAnswer)
    }

    async fn address(&self) -> Option<Ipv4Addr> {
        let r = self.ask(&[0, OP_ADDRESS], 12).await.ok()?;
        Some(Ipv4Addr::new(r[8], r[9], r[10], r[11]))
    }

    /// Map `port` (also asked for outside), or delete its mapping with `lifetime` 0.
    /// Returns the public port and the lifetime granted.
    async fn map(&self, op: u8, port: u16, lifetime: u32) -> Result<(u16, u32), Fail> {
        let mut req = [0u8; 12];
        req[1] = op;
        req[4..6].copy_from_slice(&port.to_be_bytes());
        // Asking for no public port (0) along with no lifetime deletes the mapping.
        let outside = if lifetime == 0 { 0 } else { port };
        req[6..8].copy_from_slice(&outside.to_be_bytes());
        req[8..12].copy_from_slice(&lifetime.to_be_bytes());
        let r = self.ask(&req, 16).await?;
        Ok((u16::from_be_bytes([r[10], r[11]]), u32::from_be_bytes([r[12], r[13], r[14], r[15]])))
    }
}

fn result_text(code: u16) -> String {
    match code {
        1 => "unsupported version".into(),
        2 => "not allowed (turned off on the router?)".into(),
        3 => "the router has no public address".into(),
        4 => "the router is out of mappings".into(),
        5 => "unsupported request".into(),
        c => format!("result {c}"),
    }
}

/// A running NAT-PMP mapping. `stop` deletes it (waiting a few seconds at most).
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
        .map_err(|e| format!("NAT-PMP socket: {e}"))?;
        let (tx, mut rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let c = Client { sock, gateway };
            let mut mapped = false;
            loop {
                report(State::Asking);
                let wait = match c.map(OP_TCP, port, LIFETIME).await {
                    Ok((outside, lifetime)) => {
                        mapped = true;
                        // uTP and the DHT's port aren't this one; UDP mapped all the same.
                        let _ = c.map(OP_UDP, port, LIFETIME).await;
                        let address = c.address().await;
                        report(State::Mapped { address, port: outside });
                        Duration::from_secs(u64::from(lifetime.max(120)) / 2)
                    }
                    Err(Fail::NoAnswer) => {
                        report(State::NoAnswer);
                        AGAIN
                    }
                    Err(Fail::Refused(why)) => {
                        report(State::Refused(why));
                        AGAIN
                    }
                };
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = &mut rx => break,
                }
            }
            if mapped {
                let _ = c.map(OP_TCP, port, 0).await;
                let _ = c.map(OP_UDP, port, 0).await;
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
