use super::*;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// How the fake router answers PCP.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Speaks {
    /// PCP (and NAT-PMP too, as PCP routers do).
    Pcp,
    /// NAT-PMP only: PCP gets "unsupported version", as RFC 6886 says.
    NatPmpOnly,
    /// NAT-PMP only, and PCP goes unanswered.
    PcpIgnored,
}

#[derive(Default)]
struct Seen {
    /// (protocol, inside port, lifetime, nonce)
    pcp: Vec<(u8, u16, u32, [u8; 12])>,
    /// (op, inside port, lifetime)
    natpmp: Vec<(u8, u16, u32)>,
}

/// A router on 127.0.0.1. PCP: checks the request names the address it came from and
/// asks for no particular public address, answers with result `code` (or 12 or 11 when
/// those checks fail), public address 198.51.100.7 and the port 2000 above. NAT-PMP:
/// public address 203.0.113.5 and ports 1000 above.
async fn router(speaks: Speaks, code: u8) -> (SocketAddr, Arc<Mutex<Seen>>) {
    let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = sock.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let s2 = seen.clone();
    tokio::spawn(async move {
        let mut b = [0u8; 1100];
        while let Ok((n, from)) = sock.recv_from(&mut b).await {
            let r = if b[0] == 2 {
                match speaks {
                    Speaks::PcpIgnored => continue,
                    Speaks::NatPmpOnly => vec![0, b[1] | 0x80, 0, 1, 0, 0, 0, 7],
                    Speaks::Pcp if n >= 60 && b[1] == 1 => {
                        let mut nonce = [0u8; 12];
                        nonce.copy_from_slice(&b[24..36]);
                        let port = u16::from_be_bytes([b[40], b[41]]);
                        let life = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
                        s2.lock().unwrap().pcp.push((b[36], port, life, nonce));
                        let IpAddr::V4(src) = from.ip() else { continue };
                        let code = if b[8..24] != src.to_ipv6_mapped().octets() {
                            12
                        } else if life > 0 && b[44..60] != Ipv4Addr::UNSPECIFIED.to_ipv6_mapped().octets() {
                            11
                        } else {
                            code
                        };
                        let mut r = b[..60].to_vec();
                        r[0] = 2;
                        r[1] |= 0x80;
                        r[2] = 0;
                        r[3] = code;
                        r[8..12].copy_from_slice(&7u32.to_be_bytes());
                        r[12..24].fill(0);
                        let outside = if life == 0 { 0 } else { port + 2000 };
                        r[42..44].copy_from_slice(&outside.to_be_bytes());
                        r[44..60].copy_from_slice(&Ipv4Addr::new(198, 51, 100, 7).to_ipv6_mapped().octets());
                        r
                    }
                    Speaks::Pcp => continue,
                }
            } else {
                let mut r = vec![0, b[1] | 0x80, 0, 0, 0, 0, 0, 7];
                match b[1] {
                    0 => r.extend([203, 0, 113, 5]),
                    1 | 2 if n >= 12 => {
                        let inside = u16::from_be_bytes([b[4], b[5]]);
                        let life = u32::from_be_bytes([b[8], b[9], b[10], b[11]]);
                        s2.lock().unwrap().natpmp.push((b[1], inside, life));
                        let outside = if life == 0 { 0 } else { inside + 1000 };
                        r.extend(inside.to_be_bytes());
                        r.extend(outside.to_be_bytes());
                        r.extend(life.to_be_bytes());
                    }
                    _ => continue,
                }
                r
            };
            let _ = sock.send_to(&r, from).await;
        }
    });
    (addr, seen)
}

/// Start forwarding `port` at `router`; what it reports.
fn forward(router: SocketAddr, port: u16) -> (Forward, Arc<Mutex<Vec<State>>>) {
    let states = Arc::new(Mutex::new(Vec::new()));
    let s2 = states.clone();
    let f = Forward::start(Ipv4Addr::LOCALHOST, None, router, port, move |s| s2.lock().unwrap().push(s)).unwrap();
    (f, states)
}

async fn settles(states: &Arc<Mutex<Vec<State>>>) -> State {
    let t = Instant::now();
    loop {
        if let Some(s) = states.lock().unwrap().last().filter(|s| **s != State::Asking) {
            return s.clone();
        }
        assert!(t.elapsed() < Duration::from_secs(15), "no answer reported");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn pcp_maps_both_and_deletes_them_with_their_nonces() {
    let (r, seen) = router(Speaks::Pcp, 0).await;
    let (f, states) = forward(r, 40001);
    let st = settles(&states).await;
    assert_eq!(st, State::Mapped { address: Some(Ipv4Addr::new(198, 51, 100, 7)), port: 42001, via: Via::Pcp });
    assert_eq!(st.describe(), "the router forwards 198.51.100.7:42001 (PCP)");
    f.stop().await;
    let s = seen.lock().unwrap();
    assert!(s.natpmp.is_empty(), "PCP answered: NAT-PMP isn't asked");
    let asked: Vec<(u8, u16, u32)> = s.pcp.iter().map(|&(p, port, l, _)| (p, port, l)).collect();
    assert_eq!(asked, [(6, 40001, 3600), (17, 40001, 3600), (6, 40001, 0), (17, 40001, 0)]);
    // Each mapping has its own random nonce, and is deleted with it.
    let (tcp, udp) = (s.pcp[0].3, s.pcp[1].3);
    assert!(tcp != udp && tcp != [0; 12] && udp != [0; 12]);
    assert_eq!((s.pcp[2].3, s.pcp[3].3), (tcp, udp));
}

#[tokio::test]
async fn a_nat_pmp_router_is_asked_by_nat_pmp() {
    let (r, seen) = router(Speaks::NatPmpOnly, 0).await;
    let t = Instant::now();
    let (f, states) = forward(r, 40002);
    let st = settles(&states).await;
    assert_eq!(st.describe(), "the router forwards 203.0.113.5:41002 (NAT-PMP)");
    // Told at once that it doesn't speak PCP: no waiting for PCP to time out.
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    f.stop().await;
    let s = seen.lock().unwrap();
    assert_eq!(s.natpmp, [(2, 40002, 3600), (1, 40002, 3600), (2, 40002, 0), (1, 40002, 0)]);
}

#[tokio::test]
async fn a_router_silent_to_pcp_is_asked_by_nat_pmp() {
    let (r, seen) = router(Speaks::PcpIgnored, 0).await;
    let (f, states) = forward(r, 40003);
    assert_eq!(settles(&states).await.describe(), "the router forwards 203.0.113.5:41003 (NAT-PMP)");
    f.stop().await;
    assert_eq!(seen.lock().unwrap().natpmp[..2], [(2, 40003, 3600), (1, 40003, 3600)]);
}

#[tokio::test]
async fn a_pcp_refusal_is_said_and_not_worked_around() {
    let (r, seen) = router(Speaks::Pcp, 2).await;
    let (f, states) = forward(r, 40004);
    assert_eq!(settles(&states).await.describe(), "the router refused PCP: not allowed (turned off on the router?)");
    f.stop().await;
    let s = seen.lock().unwrap();
    assert!(s.natpmp.is_empty());
    // Nothing mapped, so nothing deleted.
    assert!(s.pcp.iter().all(|&(_, _, l, _)| l == 3600));
}

#[test]
fn pcp_requests_and_answers() {
    let nonce = [7u8; 12];
    let r = pcp_request(Ipv4Addr::new(192, 168, 1, 20), &nonce, PROTO_TCP, 6881, 3600);
    assert_eq!(r[..2], [2, 1]);
    assert_eq!(r[8..24], Ipv4Addr::new(192, 168, 1, 20).to_ipv6_mapped().octets());
    assert_eq!((r[36], &r[40..44]), (6, &[0x1a, 0xe1, 0x1a, 0xe1][..]));
    // No preference for the public address: any IPv4 one, not "::" (an IPv6 one).
    assert_eq!(r[44..60], [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0, 0, 0, 0]);

    let mut a = r;
    a[1] |= 0x80;
    a[42..44].copy_from_slice(&7000u16.to_be_bytes());
    a[44..60].copy_from_slice(&Ipv4Addr::new(198, 51, 100, 7).to_ipv6_mapped().octets());
    assert_eq!(pcp_answer(&a, &nonce, PROTO_TCP, 6881), Some(PcpAnswer::Mapped { port: 7000, lifetime: 3600, address: Some(Ipv4Addr::new(198, 51, 100, 7)) }));
    // Not ours: another nonce, protocol or port.
    assert_eq!(pcp_answer(&a, &[8; 12], PROTO_TCP, 6881), None);
    assert_eq!(pcp_answer(&a, &nonce, PROTO_UDP, 6881), None);
    assert_eq!(pcp_answer(&a, &nonce, PROTO_TCP, 6882), None);
    // A refusal, with or without the MAP part.
    a[3] = 8;
    assert_eq!(pcp_answer(&a, &nonce, PROTO_TCP, 6881), Some(PcpAnswer::Refused(8)));
    assert_eq!(pcp_answer(&a[..24], &nonce, PROTO_TCP, 6881), Some(PcpAnswer::Refused(8)));
    // NAT-PMP's "unsupported version", and PCP's.
    assert_eq!(pcp_answer(&[0, 0x81, 0, 1, 0, 0, 0, 9], &nonce, PROTO_TCP, 6881), Some(PcpAnswer::NotSpoken));
    a[3] = 1;
    assert_eq!(pcp_answer(&a[..24], &nonce, PROTO_TCP, 6881), Some(PcpAnswer::NotSpoken));
    // A NAT-PMP answer that isn't "unsupported version" isn't an answer to PCP.
    assert_eq!(pcp_answer(&[0, 0x81, 0, 0, 0, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0, 0], &nonce, PROTO_TCP, 6881), None);
}
