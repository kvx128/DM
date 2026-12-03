//! Android: connections pinned to one network.
//!
//! An Android app can't choose a network by source address or interface name; the
//! system's way is `android_setsocknetwork(network, fd)` on a socket before it
//! connects, with the network's handle from `ConnectivityManager`. reqwest makes its
//! own sockets, so each network gets a small SOCKS5 proxy on 127.0.0.1 whose outgoing
//! connections are made on that network, and that network's clients go through it
//! (`socks5h`: the proxy resolves names).
//!
//! The app tells dm which handle each interface has ([`set_networks`]); a link whose
//! device has a handle then uses its proxy ([`proxy_for`]).
//!
//! Names are resolved with the system's default resolver, not the pinned network's:
//! simpler, and a CDN's answer for one network works on the other.
//!
//! Any app on the phone can connect to 127.0.0.1, so the proxies take only clients
//! that know this run's random secret (SOCKS5 user name and password, RFC 1929).
//! Otherwise an app the user had kept off mobile data could use it through dm.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
use std::sync::{Mutex, OnceLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};

/// Interface name → the network's handle (`Network.getNetworkHandle()`).
static NETWORKS: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);
/// Network handle → its proxy's port.
static PROXIES: OnceLock<Mutex<HashMap<u64, u16>>> = OnceLock::new();

/// The networks the system has now, by interface name.
pub fn set_networks(by_device: HashMap<String, u64>) {
    *NETWORKS.lock().unwrap() = Some(by_device);
}

/// The proxy URL for connections on `device`'s network, starting its proxy if needed.
/// `None` if the device has no known network.
pub fn proxy_for(device: &str) -> Option<String> {
    let handle = *NETWORKS.lock().unwrap().as_ref()?.get(device)?;
    proxy_port(handle).ok().map(|p| format!("socks5h://{USER}:{}@127.0.0.1:{p}", secret()))
}

const USER: &str = "dm";

/// 128 random bits for this run, as hex (std's hasher keys come from the OS's
/// random source).
fn secret() -> &'static str {
    static S: OnceLock<String> = OnceLock::new();
    S.get_or_init(|| {
        use std::hash::{BuildHasher, Hasher};
        (0..2u64)
            .map(|i| {
                let mut h = std::collections::hash_map::RandomState::new().build_hasher();
                h.write_u64(i);
                h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
                format!("{:016x}", h.finish())
            })
            .collect()
    })
}

fn proxy_port(handle: u64) -> io::Result<u16> {
    let mut map = PROXIES.get_or_init(Default::default).lock().unwrap();
    if let Some(p) = map.get(&handle) {
        return Ok(*p);
    }
    let port = start(handle, pin, secret())?;
    map.insert(handle, port);
    Ok(port)
}

/// Put a socket on a network, before it connects.
#[cfg(target_os = "android")]
fn pin(sock: &TcpSocket, handle: u64) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    #[link(name = "android")]
    unsafe extern "C" {
        fn android_setsocknetwork(network: u64, fd: std::os::raw::c_int) -> std::os::raw::c_int;
    }
    // SAFETY: a valid socket descriptor and a plain integer handle.
    if unsafe { android_setsocknetwork(handle, sock.as_raw_fd()) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

#[cfg(not(target_os = "android"))]
fn pin(_: &TcpSocket, _: u64) -> io::Result<()> {
    Ok(())
}

type Pin = fn(&TcpSocket, u64) -> io::Result<()>;

/// Start a proxy for `handle`, for clients that know `secret`, on its own thread; its
/// port.
fn start(handle: u64, pin: Pin, secret: &'static str) -> io::Result<u16> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    std::thread::Builder::new().name(format!("dm-net-{handle}")).spawn(move || {
        rt.block_on(async move {
            let Ok(listener) = tokio::net::TcpListener::from_std(listener) else { return };
            loop {
                if let Ok((conn, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let _ = serve(conn, handle, pin, secret).await;
                    });
                }
            }
        })
    })?;
    Ok(port)
}

/// One SOCKS5 CONNECT (RFC 1928), with user name and password (RFC 1929).
async fn serve(mut c: TcpStream, handle: u64, pin: Pin, secret: &str) -> io::Result<()> {
    let mut head = [0u8; 2];
    c.read_exact(&mut head).await?;
    let mut methods = vec![0u8; head[1] as usize];
    c.read_exact(&mut methods).await?;
    if head[0] != 5 || !methods.contains(&2) {
        c.write_all(&[5, 0xff]).await?;
        return Ok(());
    }
    c.write_all(&[5, 2]).await?;
    let mut v = [0u8; 2];
    c.read_exact(&mut v).await?;
    let mut user = vec![0u8; v[1] as usize];
    c.read_exact(&mut user).await?;
    let mut n = [0u8; 1];
    c.read_exact(&mut n).await?;
    let mut pass = vec![0u8; n[0] as usize];
    c.read_exact(&mut pass).await?;
    if v[0] != 1 || user != USER.as_bytes() || pass != secret.as_bytes() {
        c.write_all(&[1, 1]).await?;
        return Ok(());
    }
    c.write_all(&[1, 0]).await?;

    let mut req = [0u8; 4];
    c.read_exact(&mut req).await?;
    let host = match req[3] {
        1 => {
            let mut a = [0u8; 4];
            c.read_exact(&mut a).await?;
            Host::Ip(IpAddr::from(a))
        }
        4 => {
            let mut a = [0u8; 16];
            c.read_exact(&mut a).await?;
            Host::Ip(IpAddr::V6(Ipv6Addr::from(a)))
        }
        3 => {
            let mut n = [0u8; 1];
            c.read_exact(&mut n).await?;
            let mut name = vec![0u8; n[0] as usize];
            c.read_exact(&mut name).await?;
            Host::Name(String::from_utf8_lossy(&name).into_owned())
        }
        _ => return reply(&mut c, 8).await,
    };
    let mut p = [0u8; 2];
    c.read_exact(&mut p).await?;
    let port = u16::from_be_bytes(p);
    if req[0] != 5 || req[1] != 1 {
        return reply(&mut c, 7).await;
    }

    // dm downloads over IPv4 (see links): only those addresses.
    let addrs: Vec<SocketAddr> = match host {
        Host::Ip(ip) => vec![SocketAddr::new(ip, port)],
        Host::Name(n) => match tokio::net::lookup_host((n.as_str(), port)).await {
            Ok(a) => a.filter(SocketAddr::is_ipv4).collect(),
            Err(_) => return reply(&mut c, 4).await,
        },
    };
    let mut out = None;
    for a in addrs.iter().filter(|a| a.is_ipv4()) {
        let s = TcpSocket::new_v4()?;
        if pin(&s, handle).is_err() {
            return reply(&mut c, 3).await; // that network is gone
        }
        if let Ok(conn) = s.connect(*a).await {
            out = Some(conn);
            break;
        }
    }
    let Some(mut out) = out else { return reply(&mut c, if addrs.is_empty() { 4 } else { 5 }).await };
    let _ = out.set_nodelay(true);
    reply(&mut c, 0).await?;
    tokio::io::copy_bidirectional(&mut c, &mut out).await.map(|_| ())
}

enum Host {
    Ip(IpAddr),
    Name(String),
}

async fn reply(c: &mut TcpStream, code: u8) -> io::Result<()> {
    c.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0]).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static PINNED: AtomicU64 = AtomicU64::new(0);

    fn record(_: &TcpSocket, h: u64) -> io::Result<()> {
        PINNED.store(h, Ordering::SeqCst);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn downloads_go_through_the_networks_proxy() {
        let app = axum::Router::new().route("/f", axum::routing::get(|| async { "through the proxy" }));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

        crate::install_tls();
        let port = start(42, record, "s3cret").unwrap();
        let via = |url: String| reqwest::Client::builder().proxy(reqwest::Proxy::all(url).unwrap()).build().unwrap();
        // Only with the secret.
        for wrong in [format!("socks5h://127.0.0.1:{port}"), format!("socks5h://dm:guess@127.0.0.1:{port}")] {
            let r = via(wrong.clone()).get(format!("http://{addr}/f")).send().await;
            assert!(r.is_err(), "{wrong} must be refused");
        }
        assert_eq!(PINNED.load(Ordering::SeqCst), 0, "nothing was connected for them");
        let client = via(format!("socks5h://dm:s3cret@127.0.0.1:{port}"));
        // By name (the proxy resolves it) and by address.
        for url in [format!("http://localhost:{}/f", addr.port()), format!("http://{addr}/f")] {
            let body = client.get(&url).send().await.unwrap().text().await.unwrap();
            assert_eq!(body, "through the proxy", "{url}");
        }
        assert_eq!(PINNED.load(Ordering::SeqCst), 42, "the outgoing socket was put on the network");

        set_networks(HashMap::from([("rmnet_data0".to_string(), 7)]));
        let url = proxy_for("rmnet_data0").unwrap();
        assert!(url.starts_with(&format!("socks5h://dm:{}@127.0.0.1:", secret())) && secret().len() == 32, "{url}");
        assert_eq!(proxy_for("wlan0"), None);
    }
}
