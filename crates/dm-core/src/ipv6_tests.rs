//! IPv6 next to IPv4 on one network (see `Link::ipv6`), on the loopback: `::1` and
//! 127.0.0.1 stand for a network's two addresses. Hosted CI machines have no IPv6 to
//! the internet, but they have `::1`; if it can't be used these tests fail, not skip.

use super::*;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const V4: Ipv4Addr = Ipv4Addr::LOCALHOST;
const V6: Ipv6Addr = Ipv6Addr::LOCALHOST;
/// A global address no machine has (documentation prefix): binding to it fails.
const NOT_OURS: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);

/// An HTTP server on `addr` that answers every request with the address it came from.
async fn echo_peer(addr: SocketAddr) -> u16 {
    let l = TcpListener::bind(addr).await.unwrap_or_else(|e| panic!("can't listen on {addr}: {e}"));
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, peer)) = l.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let mut got = Vec::new();
                while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => got.extend_from_slice(&buf[..n]),
                    }
                }
                let body = peer.ip().to_string();
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = s.write_all(head.as_bytes()).await;
                let _ = s.write_all(body.as_bytes()).await;
            });
        }
    });
    port
}

fn link(ipv6: Option<Ipv6Addr>) -> Link {
    Link::new("Wi-Fi", IpAddr::V4(V4)).with_ipv6(ipv6)
}

/// Where the server saw the request come from, and how long it took.
async fn ask(client: Client, url: &str) -> Result<(String, Duration), String> {
    let t = Instant::now();
    let resp = client.get(url).send().await.map_err(|e| err_chain(&e))?;
    let body = resp.text().await.map_err(|e| err_chain(&e))?;
    Ok((body, t.elapsed()))
}

fn client(link: &Link) -> Client {
    install_crypto();
    build_client_with(link, 1, &[]).unwrap()
}

/// `name` resolving to `addrs`, in that order, for this test only (the resolver is
/// bypassed; the URL's port is used).
fn client_resolving(link: &Link, name: &str, addrs: &[SocketAddr]) -> Client {
    install_crypto();
    client_builder(link, 1, &[]).unwrap().resolve_to_addrs(name, addrs).build().unwrap()
}

#[tokio::test]
async fn a_network_with_ipv6_reaches_a_server_that_has_only_ipv6() {
    let port = echo_peer(SocketAddr::new(IpAddr::V6(V6), 0)).await;
    let url = format!("http://[::1]:{port}/");
    let (peer, _) = ask(client(&link(Some(V6))), &url).await.unwrap();
    assert_eq!(peer, "::1");
    // Without it, as before: IPv4 only, never an unbound IPv6 connection.
    assert!(ask(client(&link(None)), &url).await.is_err(), "an IPv4-only link reached an IPv6 server");
}

#[tokio::test]
async fn ipv6_connections_are_bound_to_the_networks_ipv6_address() {
    let port = echo_peer(SocketAddr::new(IpAddr::V6(V6), 0)).await;
    let url = format!("http://[::1]:{port}/");
    // Bound to an address the machine doesn't have, the connection can't be made: so
    // it is bound (an unbound one would go out over the default route and succeed).
    let e = ask(client(&link(Some(NOT_OURS))), &url).await.unwrap_err();
    assert!(!e.is_empty());
}

#[tokio::test]
async fn ipv4_takes_over_at_once_when_ipv6_is_refused() {
    let port = echo_peer(SocketAddr::new(IpAddr::V4(V4), 0)).await;
    // Nothing listens on [::1]:port (checked), so IPv6, tried first, is refused.
    drop(std::net::TcpListener::bind((V6, port)).expect("[::1] has the port free"));
    let c = client_resolving(&link(Some(V6)), "dual.test", &[SocketAddr::new(IpAddr::V6(V6), port), SocketAddr::new(IpAddr::V4(V4), port)]);
    let (peer, took) = ask(c, &format!("http://dual.test:{port}/")).await.unwrap();
    assert_eq!(peer, "127.0.0.1");
    assert!(took < Duration::from_secs(2), "took {took:?}");
}

#[tokio::test]
async fn ipv6_is_tried_first_when_the_server_has_both() {
    let port = echo_peer(SocketAddr::new(IpAddr::V4(V4), 0)).await;
    // The same port on both, as a real server has it.
    echo_peer(SocketAddr::new(IpAddr::V6(V6), port)).await;
    let c = client_resolving(&link(Some(V6)), "dual.test", &[SocketAddr::new(IpAddr::V6(V6), port), SocketAddr::new(IpAddr::V4(V4), port)]);
    let (peer, _) = ask(c, &format!("http://dual.test:{port}/")).await.unwrap();
    assert_eq!(peer, "::1");
}

#[tokio::test]
async fn an_ipv6_address_the_network_no_longer_has_falls_back_to_ipv4() {
    // Temporary IPv6 addresses come and go: one that went away mustn't stop downloads.
    let port = echo_peer(SocketAddr::new(IpAddr::V4(V4), 0)).await;
    let c = client_resolving(&link(Some(NOT_OURS)), "dual.test", &[SocketAddr::new(IpAddr::V6(V6), port), SocketAddr::new(IpAddr::V4(V4), port)]);
    let (peer, took) = ask(c, &format!("http://dual.test:{port}/")).await.unwrap();
    assert_eq!(peer, "127.0.0.1");
    assert!(took < Duration::from_secs(2), "took {took:?}");
}

#[test]
fn names_resolve_to_the_families_the_link_can_use_ipv6_first() {
    let a = |s: &str| s.parse::<SocketAddr>().unwrap();
    let all = [a("192.0.2.1:0"), a("[2001:db8::1]:0"), a("192.0.2.2:0"), a("[2001:db8::2]:0")];
    assert_eq!(family_order(all.into_iter(), true, false), [a("192.0.2.1:0"), a("192.0.2.2:0")]);
    assert_eq!(family_order(all.into_iter(), false, true), [a("[2001:db8::1]:0"), a("[2001:db8::2]:0")]);
    assert_eq!(
        family_order(all.into_iter(), true, true),
        [a("[2001:db8::1]:0"), a("[2001:db8::2]:0"), a("192.0.2.1:0"), a("192.0.2.2:0")]
    );
}

#[test]
fn ipv6_stays_off_where_it_isnt_handled() {
    assert_eq!(dual_stack(&link(Some(V6)), true), if cfg!(target_os = "android") { None } else { Some(V6) });
    assert_eq!(dual_stack(&link(None), true), None);
    // Unpinned (a proxy on this computer) or through any proxy: as before.
    assert_eq!(dual_stack(&link(Some(V6)), false), None);
    assert_eq!(dual_stack(&link(Some(V6)).via_proxy("socks5://192.0.2.9:1080"), true), None);
    // FTP and SFTP connect through `connect`, which uses `local_ip` alone: IPv4.
    assert!(link(Some(V6)).local_ip.is_ipv4());
}

#[test]
fn names_resolve_to_ipv6_only_for_a_client_bound_for_it() {
    // hyper-util also drops a family the client isn't bound for; this keeps it so if
    // that ever changes.
    let r = FamilyResolver::for_link(&link(None), None);
    assert!(r.v4 && !r.v6);
    let r = FamilyResolver::for_link(&link(Some(V6)), Some(V6));
    assert!(r.v4 && r.v6);
    let r = FamilyResolver::for_link(&Link::new("lo", IpAddr::V6(V6)), None);
    assert!(!r.v4 && r.v6);
}
