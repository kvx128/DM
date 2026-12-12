//! Checks that the patched socket crate really sends traffic out of one interface on
//! Windows (IP_UNICAST_IF): a TCP connect and a UDP DNS query, unbound and bound to each
//! interface index given. An interface with no way out must fail; one that has must work.
//!
//!     cargo run -p dm-app --example bindcheck -- <ifIndex> [<ifIndex>...]
//!     DM_PROBE=<gateway>:53 cargo run ...   (dual-stack check only, see udp_dualstack)
//!
//! Sends a TCP handshake to 1.1.1.1:443 and one ~40-byte DNS query to 1.1.1.1:53 per case.

use librqbit_dualstack_sockets::{BindDevice, BindOpts, ConnectOpts, UdpSocket, tcp_connect};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(4);

async fn tcp(dev: Option<&BindDevice>) -> String {
    let addr: SocketAddr = "1.1.1.1:443".parse().unwrap();
    match timeout(WAIT, tcp_connect(addr, ConnectOpts { source_port: None, bind_device: dev, dm_source_ip: None })).await {
        Ok(Ok(s)) => format!("connected from {}", s.local_addr().unwrap()),
        Ok(Err(e)) => format!("failed: {e:#}"),
        Err(_) => "timed out".into(),
    }
}

async fn udp(dev: Option<&BindDevice>) -> String {
    let opts = BindOpts { request_dualstack: false, reuseport: false, device: dev };
    let sock = match UdpSocket::bind_udp("0.0.0.0:0".parse().unwrap(), opts) {
        Ok(s) => s,
        Err(e) => return format!("bind failed: {e:#}"),
    };
    // DNS query for example.com, type A.
    let mut q = vec![0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in ["example", "com"] {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.extend_from_slice(&[0, 0, 1, 0, 1]);
    if let Err(e) = sock.send_to(&q, "1.1.1.1:53".parse().unwrap()).await {
        return format!("send failed: {e}");
    }
    let mut buf = [0u8; 512];
    match timeout(WAIT, sock.recv_from(&mut buf)).await {
        Ok(Ok((n, from))) => format!("{n}-byte answer from {from}"),
        Ok(Err(e)) => format!("recv failed: {e}"),
        Err(_) => "no answer".into(),
    }
}

/// A dual-stack ([::]) UDP socket sending to an IPv4 address on the first network's own
/// subnet (its gateway, given as DM_PROBE, e.g. 10.0.0.1:53): checks the binding covers
/// IPv4 traffic on dual-stack sockets too. Bound elsewhere it must fail; if the binding
/// is ignored, the packet still only goes out on that subnet's network.
async fn udp_dualstack(dev: Option<&BindDevice>, target: SocketAddr) -> String {
    let opts = BindOpts { request_dualstack: true, reuseport: false, device: dev };
    let sock = match UdpSocket::bind_udp("[::]:0".parse().unwrap(), opts) {
        Ok(s) => s,
        Err(e) => return format!("bind failed: {e:#}"),
    };
    match sock.send_to(b"dm", target).await {
        Ok(n) => format!("sent {n} bytes (dual-stack: {})", sock.is_dualstack()),
        Err(e) => format!("send failed: {e}"),
    }
}

#[tokio::main]
async fn main() {
    let mut cases: Vec<(String, Option<BindDevice>)> = vec![("unbound".into(), None)];
    for idx in std::env::args().skip(1) {
        let dev = BindDevice::new_from_name(&idx).expect("interface index");
        cases.push((format!("ifIndex {idx}"), Some(dev)));
    }
    let probe: Option<SocketAddr> = std::env::var("DM_PROBE").ok().and_then(|p| p.parse().ok());
    for (name, dev) in &cases {
        if let Some(target) = probe {
            println!("{name:<12} udp [::] -> {target}: {}", udp_dualstack(dev.as_ref(), target).await);
            continue;
        }
        println!("{name:<12} tcp: {}", tcp(dev.as_ref()).await);
        println!("{name:<12} udp: {}", udp(dev.as_ref()).await);
    }
}
