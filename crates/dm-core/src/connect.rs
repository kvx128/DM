//! TCP connections pinned to one network, for the protocols reqwest doesn't speak (FTP,
//! SFTP), made the way the web client makes its own: bound to the link's address (and
//! its interface, where the system routes by interface), names looked up for the
//! link's address family only, and through the link's proxy if it has one. On Android
//! that proxy is the network's own (see `pinned`), so a connection never falls onto
//! another network. Only SOCKS5 proxies carry these protocols; an HTTP proxy is refused.

use crate::links::Link;
pub(crate) use crate::naming::percent_decode;
use reqwest::Url;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};

pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The proxy a link's connections go through: the user's, or on Android its network's.
fn proxy_of(link: &Link) -> io::Result<Option<String>> {
    #[cfg(target_os = "android")]
    {
        if link.proxy.is_some() {
            return Err(io::Error::new(ErrorKind::Unsupported, "proxies can't be used on Android"));
        }
        link.device
            .as_deref()
            .and_then(crate::pinned::proxy_for)
            .map(Some)
            .ok_or_else(|| io::Error::other(format!("can't put connections on {}", link.name)))
    }
    #[cfg(not(target_os = "android"))]
    Ok(link.proxy.clone())
}

/// Whether `link`'s connections go through a proxy (then a connection's peer is the
/// proxy, not the server).
pub(crate) fn proxied(link: &Link) -> bool {
    proxy_of(link).is_ok_and(|p| p.is_some())
}

struct Socks {
    host: String,
    port: u16,
    login: Option<(String, String)>,
    /// `socks5h`: the proxy looks names up.
    remote_names: bool,
}

fn socks(proxy: &str) -> io::Result<Socks> {
    let bad = || io::Error::new(ErrorKind::InvalidInput, "the proxy's address isn't valid");
    let u = Url::parse(proxy).map_err(|_| bad())?;
    let remote_names = match u.scheme().to_ascii_lowercase().as_str() {
        "socks5" => false,
        "socks5h" => true,
        _ => {
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                "FTP and SFTP can't go through an HTTP proxy: set a SOCKS5 proxy for this network, or none",
            ));
        }
    };
    let host = u.host_str().ok_or_else(bad)?.trim_start_matches('[').trim_end_matches(']').to_string();
    let login = match (u.username(), u.password()) {
        ("", None) => None,
        (user, pass) => Some((percent_decode(user), percent_decode(pass.unwrap_or("")))),
    };
    Ok(Socks { host, port: u.port().unwrap_or(1080), login, remote_names })
}

/// `host`'s addresses of the link's family (an address given as such is kept).
async fn lookup(link: &Link, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    let v4 = link.local_ip.is_ipv4();
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let all: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
    let same: Vec<SocketAddr> = all.iter().copied().filter(|a| a.is_ipv4() == v4).collect();
    if same.is_empty() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!("{host} has no {} address", if v4 { "IPv4" } else { "IPv6" }),
        ));
    }
    Ok(same)
}

/// One TCP connection to `addr`, from the link's address (and interface) when `pin`.
async fn raw(link: &Link, addr: SocketAddr, pin: bool) -> io::Result<TcpStream> {
    use socket2::{Domain, Protocol, Socket, Type};
    let sock = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    if pin {
        #[cfg(target_os = "linux")]
        if let Some(d) = &link.device {
            sock.bind_device(Some(d.as_bytes()))?;
        }
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        if let Some(d) = &link.device {
            let index = netdev::get_interfaces()
                .into_iter()
                .find(|i| i.name == *d)
                .and_then(|i| std::num::NonZeroU32::new(i.index))
                .ok_or_else(|| io::Error::new(ErrorKind::NotFound, format!("no interface {d}")))?;
            if addr.is_ipv4() {
                sock.bind_device_by_index_v4(Some(index))?;
            } else {
                sock.bind_device_by_index_v6(Some(index))?;
            }
        }
        sock.bind(&SocketAddr::new(link.local_ip, 0).into())?;
    }
    sock.set_nonblocking(true)?;
    sock.set_tcp_nodelay(true)?;
    let s = TcpSocket::from_std_stream(std::net::TcpStream::from(sock));
    tokio::time::timeout(CONNECT_TIMEOUT, s.connect(addr))
        .await
        .map_err(|_| io::Error::new(ErrorKind::TimedOut, format!("{addr} didn't answer")))?
}

/// The first of `addrs` that takes a connection.
async fn first(link: &Link, addrs: &[SocketAddr], pin: bool) -> io::Result<TcpStream> {
    let mut last = None;
    for a in addrs {
        match raw(link, *a, pin).await {
            Ok(s) => return Ok(s),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::new(ErrorKind::NotFound, "no address")))
}

/// A TCP connection to `host:port` over `link` (see the module's description). Errors:
/// `Unsupported` for a proxy that can't be used, `PermissionDenied` when the proxy
/// turns the login down.
pub(crate) async fn connect(link: &Link, host: &str, port: u16) -> io::Result<TcpStream> {
    let Some(proxy) = proxy_of(link)? else {
        return first(link, &lookup(link, host, port).await?, true).await;
    };
    let p = socks(&proxy)?;
    // As for the web client: a proxy on this computer picks the route itself, and a
    // connection pinned to a network can't reach 127.0.0.1 (unless the link is the
    // loopback, as in tests).
    let pin = link.local_ip.is_loopback() || !crate::engine::proxy_on_this_computer(&proxy);
    let proxy_addrs = tokio::net::lookup_host((p.host.as_str(), p.port)).await?.collect::<Vec<_>>();
    let mut s = first(link, &proxy_addrs, pin).await?;
    let target = if p.remote_names {
        None
    } else {
        Some(lookup(link, host, port).await?[0])
    };
    tokio::time::timeout(CONNECT_TIMEOUT, handshake(&mut s, &p, host, port, target))
        .await
        .map_err(|_| io::Error::new(ErrorKind::TimedOut, "the proxy didn't answer"))??;
    Ok(s)
}

/// SOCKS5 (RFC 1928), with a user name and password (RFC 1929) if the proxy has one.
async fn handshake(s: &mut TcpStream, p: &Socks, host: &str, port: u16, target: Option<SocketAddr>) -> io::Result<()> {
    let proto = |why: &str| io::Error::new(ErrorKind::InvalidData, format!("the proxy {why}"));
    let denied = || io::Error::new(ErrorKind::PermissionDenied, "the proxy refused the login");
    s.write_all(if p.login.is_some() { &[5, 2, 0, 2] } else { &[5, 1, 0] }).await?;
    let mut r = [0u8; 2];
    s.read_exact(&mut r).await?;
    if r[0] != 5 {
        return Err(proto("isn't a SOCKS5 proxy"));
    }
    match (r[1], &p.login) {
        (0, _) => {}
        (2, Some((user, pass))) => {
            if user.len() > 255 || pass.len() > 255 {
                return Err(proto("login is too long"));
            }
            let mut m = vec![1, user.len() as u8];
            m.extend(user.as_bytes());
            m.push(pass.len() as u8);
            m.extend(pass.as_bytes());
            s.write_all(&m).await?;
            s.read_exact(&mut r).await?;
            if r[1] != 0 {
                return Err(denied());
            }
        }
        _ => return Err(denied()),
    }
    let mut m = vec![5, 1, 0];
    match target {
        Some(SocketAddr::V4(a)) => {
            m.push(1);
            m.extend(a.ip().octets());
        }
        Some(SocketAddr::V6(a)) => {
            m.push(4);
            m.extend(a.ip().octets());
        }
        None => {
            let h = host.trim_start_matches('[').trim_end_matches(']');
            match h.parse::<IpAddr>() {
                Ok(IpAddr::V4(ip)) => {
                    m.push(1);
                    m.extend(ip.octets());
                }
                Ok(IpAddr::V6(ip)) => {
                    m.push(4);
                    m.extend(ip.octets());
                }
                Err(_) => {
                    if h.len() > 255 {
                        return Err(proto("can't take so long a name"));
                    }
                    m.push(3);
                    m.push(h.len() as u8);
                    m.extend(h.as_bytes());
                }
            }
        }
    }
    m.extend(port.to_be_bytes());
    s.write_all(&m).await?;
    let mut head = [0u8; 4];
    s.read_exact(&mut head).await?;
    if head[1] != 0 {
        let why = match head[1] {
            2 => "isn't allowed to connect there",
            3 => "says the network can't be reached",
            4 => "says the server can't be reached",
            5 => "says the server refused the connection",
            _ => "couldn't connect",
        };
        return Err(io::Error::new(ErrorKind::ConnectionRefused, format!("the proxy {why}")));
    }
    // The address the proxy connected from, unused.
    let skip = match head[3] {
        1 => 4,
        4 => 16,
        3 => {
            let mut n = [0u8; 1];
            s.read_exact(&mut n).await?;
            n[0] as usize
        }
        _ => return Err(proto("sent a bad answer")),
    };
    let mut rest = vec![0u8; skip + 2];
    s.read_exact(&mut rest).await?;
    Ok(())
}
