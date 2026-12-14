use std::{
    net::{IpAddr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use tokio_util::sync::CancellationToken;

use anyhow::{Context, bail};
use librqbit_dualstack_sockets::ConnectOpts;
use librqbit_utp::{BindDevice, UtpSocketUdp};
use serde::Serialize;
use tracing::debug;

use crate::{
    Error, PeerConnectionOptions, Result,
    type_aliases::{BoxAsyncReadVectored, BoxAsyncWrite},
    vectored_traits::AsyncReadVectoredIntoCompat,
};

#[derive(Debug, Clone, Copy, Serialize)]
pub enum ConnectionKind {
    #[serde(rename = "tcp")]
    Tcp,
    #[serde(rename = "utp")]
    Utp,
    #[serde(rename = "socks")]
    Socks,
}

impl std::fmt::Display for ConnectionKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectionKind::Tcp => f.write_str("tcp"),
            ConnectionKind::Utp => f.write_str("uTP"),
            ConnectionKind::Socks => f.write_str("socks"),
        }
    }
}

pub struct ConnectionOptions {
    // socks5://[username:password@]host:port
    // If set, all outgoing connections will go through the proxy over TCP.
    pub proxy_url: Option<String>,
    // TCP outgoing connections are enabled by default
    pub enable_tcp: bool,
    pub peer_opts: Option<PeerConnectionOptions>,
}

impl Default for ConnectionOptions {
    fn default() -> Self {
        Self {
            enable_tcp: true,
            proxy_url: None,
            peer_opts: None,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SocksProxyConfig {
    pub host: String,
    pub port: u16,
    pub username_password: Option<(String, String)>,
}

#[derive(Default, Debug, Clone)]
pub(crate) struct StreamConnectorArgs {
    pub enable_tcp: bool,
    pub socks_proxy_config: Option<SocksProxyConfig>,
    pub utp_socket: Option<Arc<UtpSocketUdp>>,
    pub bind_device: Option<BindDevice>,
    pub ipv4_only: bool,
}

impl SocksProxyConfig {
    /// socks5h:// resolves hostnames via the proxy; socks5:// resolves them locally.
    pub fn parse(url: &str) -> anyhow::Result<Self> {
        let url = ::url::Url::parse(url).context("invalid proxy URL")?;
        match url.scheme() {
            "socks5" | "socks5h" => {}
            other => anyhow::bail!("unsupported proxy URL scheme \"{other}\""),
        }
        let host = url.host_str().context("missing host")?;
        let port = url.port().context("missing port")?;
        let up = url
            .password()
            .map(|p| (url.username().to_owned(), p.to_owned()));
        Ok(Self {
            host: host.to_owned(),
            port,
            username_password: up,
        })
    }

    async fn connect(
        &self,
        addr: SocketAddr,
    ) -> tokio_socks::Result<(
        impl tokio::io::AsyncRead + Unpin + 'static,
        impl tokio::io::AsyncWrite + Unpin + 'static,
    )> {
        let proxy_addr = (self.host.as_str(), self.port);

        let stream = if let Some((username, password)) = self.username_password.as_ref() {
            tokio_socks::tcp::Socks5Stream::connect_with_password(
                proxy_addr,
                addr,
                username.as_str(),
                password.as_str(),
            )
            .await?
        } else {
            tokio_socks::tcp::Socks5Stream::connect(proxy_addr, addr).await?
        };

        Ok(tokio::io::split(stream))
    }
}

gen_stats!(SingleStatAtomic SingleStatSnapshot, [
    attempts u64,
    successes u64,
    errors u64
], []);
gen_stats!(PerFamilyAtomic PerFamilySnapshot, [], [
    v4 SingleStatAtomic SingleStatSnapshot,
    v6 SingleStatAtomic SingleStatSnapshot
]);
gen_stats!(ConnectStatsAtomic ConnectStatsSnapshot, [], [
    socks PerFamilyAtomic PerFamilySnapshot,
    tcp PerFamilyAtomic PerFamilySnapshot,
    utp PerFamilyAtomic PerFamilySnapshot
]);

/// dm patch: another network that connections to peers may go out of, besides the
/// session's own (which keeps the listener, the DHT, trackers and uTP).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DmPath {
    /// What dm calls the network (shown with each peer, and the key for its counts).
    pub name: String,
    /// The interface to bind sockets to (Windows: its index), as for the session.
    pub bind_device_name: Option<String>,
    /// The local address to connect from.
    pub local_ip: Option<IpAddr>,
    /// Whether peers reached over it may be uploaded to. When not, they are never
    /// unchoked and what they ask for is ignored: the network only downloads.
    pub upload: bool,
    /// Whether it can reach IPv6 peers.
    pub ipv6: bool,
}

/// dm patch: a network connections go out of: the session's own (`path` None) or a
/// [`DmPath`].
#[derive(Debug)]
pub struct DmRoute {
    pub(crate) path: Option<DmPath>,
    device: Option<BindDevice>,
    /// Connections to peers open over it now (from [`DmLease`]s).
    live: AtomicUsize,
    /// Cancelled when the network is taken away: its connections close.
    pub(crate) cancel: CancellationToken,
    /// Bytes asked of peers over it so far, and how far that may go (u64::MAX: no
    /// limit). See [`Session::dm_set_room`](crate::Session::dm_set_room).
    asked: AtomicU64,
    limit: AtomicU64,
    /// Bytes received from peers over it so far, and how many of them dm has been told
    /// of (and charged its cap for): the rest still count against the room.
    got: AtomicU64,
    reported: AtomicU64,
    /// Held while room is taken and the request entered among those in flight, and
    /// while the room is set: a request is then always either in `asked` before the
    /// room was set, or in flight when it was, never counted as neither.
    pub(crate) gate: parking_lot::Mutex<()>,
    /// Connections that failed in a row, and until when (ms after `DM_EPOCH`) it rests:
    /// a network whose connections fail at once (no way out) would otherwise have the
    /// fewest open, and be picked for nearly every new one.
    fails: std::sync::atomic::AtomicU32,
    resting_until: AtomicU64,
}

/// dm patch: after this many failures in a row a network rests, for this long.
const DM_FAILS_TO_REST: u32 = 5;
const DM_REST: Duration = Duration::from_secs(30);

fn dm_now_ms() -> u64 {
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

impl DmRoute {
    /// The network's name; None for the session's own.
    pub fn name(&self) -> Option<&str> {
        self.path.as_ref().map(|p| p.name.as_str())
    }

    pub fn upload(&self) -> bool {
        self.path.as_ref().is_none_or(|p| p.upload)
    }

    fn new(path: Option<DmPath>, device: Option<BindDevice>) -> Self {
        DmRoute {
            path,
            device,
            live: AtomicUsize::new(0),
            cancel: CancellationToken::new(),
            asked: AtomicU64::new(0),
            limit: AtomicU64::new(u64::MAX),
            got: AtomicU64::new(0),
            reported: AtomicU64::new(0),
            gate: parking_lot::Mutex::new(()),
            fails: Default::default(),
            resting_until: AtomicU64::new(0),
        }
    }

    fn resting(&self) -> bool {
        self.resting_until.load(Ordering::Relaxed) > dm_now_ms()
    }

    fn dm_note(&self, ok: bool) {
        if ok {
            self.fails.store(0, Ordering::Relaxed);
        } else if self.fails.fetch_add(1, Ordering::Relaxed) + 1 >= DM_FAILS_TO_REST {
            self.fails.store(0, Ordering::Relaxed);
            self.resting_until
                .store(dm_now_ms() + DM_REST.as_millis() as u64, Ordering::Relaxed);
        }
    }

    /// Take room for `n` more bytes asked of a peer: false if the network has none.
    pub(crate) fn dm_take(&self, n: u64) -> bool {
        let limit = self.limit.load(Ordering::Acquire);
        let mut a = self.asked.load(Ordering::Acquire);
        loop {
            let next = a.saturating_add(n);
            if limit != u64::MAX && next > limit {
                return false;
            }
            match self.asked.compare_exchange_weak(a, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return true,
                Err(now) => a = now,
            }
        }
    }

    /// `n` bytes came from a peer over it.
    pub(crate) fn dm_got(&self, n: u64) {
        self.got.fetch_add(n, Ordering::AcqRel);
    }

    /// The bytes received over it that dm hasn't been told of yet; told of them now.
    pub(crate) fn dm_report(&self) -> u64 {
        let got = self.got.load(Ordering::Acquire);
        got.saturating_sub(self.reported.swap(got, Ordering::AcqRel))
    }

    /// The bytes received over it that dm hasn't been told of yet.
    pub(crate) fn dm_unreported(&self) -> u64 {
        let reported = self.reported.load(Ordering::Acquire);
        self.got.load(Ordering::Acquire).saturating_sub(reported)
    }

    /// From now on, `room` more bytes may be asked for (None: no limit).
    pub(crate) fn dm_set_room(&self, room: Option<u64>) {
        let limit = match room {
            Some(r) => self.asked.load(Ordering::Acquire).saturating_add(r).min(u64::MAX - 1),
            None => u64::MAX,
        };
        self.limit.store(limit, Ordering::Release);
    }
}

/// dm patch: a connection's hold on its route, counted while it lasts.
#[derive(Debug)]
pub(crate) struct DmLease(pub Arc<DmRoute>);

impl DmLease {
    fn new(r: Arc<DmRoute>) -> Self {
        r.live.fetch_add(1, Ordering::Relaxed);
        DmLease(r)
    }
}

impl Drop for DmLease {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Debug)]
pub(crate) struct StreamConnector {
    proxy_config: Option<SocksProxyConfig>,
    enable_tcp: bool,
    bind_device: Option<BindDevice>,
    utp_socket: Option<Arc<librqbit_utp::UtpSocketUdp>>,
    stats: ConnectStatsAtomic,
    ipv4_only: bool,
    /// dm patch: the session's own network, and the others (see [`DmPath`]).
    dm_own: Arc<DmRoute>,
    dm_paths: arc_swap::ArcSwap<Vec<Arc<DmRoute>>>,
    dm_turn: AtomicUsize,
}

impl StreamConnector {
    pub async fn new(config: StreamConnectorArgs) -> anyhow::Result<Self> {
        #[allow(clippy::single_match)]
        match (
            config.socks_proxy_config.is_some(),
            config.enable_tcp,
            config.utp_socket.is_some(),
        ) {
            (false, false, false) => {
                bail!("no way to connect to peers, enable TCP, uTP or socks proxy")
            }
            _ => {
                // TODO: maybe validate other combinations. For now there's no way to disable TCP
            }
        }

        Ok(Self {
            proxy_config: config.socks_proxy_config,
            enable_tcp: config.enable_tcp,
            utp_socket: config.utp_socket,
            dm_own: Arc::new(DmRoute::new(None, config.bind_device.clone())),
            bind_device: config.bind_device,
            stats: Default::default(),
            ipv4_only: config.ipv4_only,
            dm_paths: Default::default(),
            dm_turn: AtomicUsize::new(0),
        })
    }

    /// dm patch: the other networks connections may go out of, from now on. A network
    /// no longer listed (or changed) has its connections closed; one that stays as it
    /// was keeps them.
    pub fn dm_set_paths(&self, paths: Vec<DmPath>) -> anyhow::Result<()> {
        let old = self.dm_paths.load_full();
        let mut new = Vec::with_capacity(paths.len());
        for p in paths {
            if let Some(r) = old.iter().find(|r| r.path.as_ref() == Some(&p)) {
                new.push(r.clone());
                continue;
            }
            let device = match p.bind_device_name.as_deref() {
                Some(d) => Some(
                    BindDevice::new_from_name(d)
                        .with_context(|| format!("error creating bind device {d}"))?,
                ),
                None => None,
            };
            new.push(Arc::new(DmRoute::new(Some(p), device)));
        }
        for r in old.iter() {
            if !new.iter().any(|n| Arc::ptr_eq(n, r)) {
                r.cancel.cancel();
            }
        }
        self.dm_paths.store(Arc::new(new));
        Ok(())
    }

    /// dm patch: the network called `name` (None: the session's own), if it's there.
    pub(crate) fn dm_route(&self, name: Option<&str>) -> Option<Arc<DmRoute>> {
        match name {
            None => Some(self.dm_own.clone()),
            Some(n) => self.dm_paths.load().iter().find(|r| r.name() == Some(n)).cloned(),
        }
    }

    /// dm patch: every network connections may go out of now, the session's own first.
    pub(crate) fn dm_routes(&self) -> Vec<Arc<DmRoute>> {
        let mut v = vec![self.dm_own.clone()];
        v.extend(self.dm_paths.load().iter().cloned());
        v
    }

    /// dm patch: the networks a connection to `addr` could go out of now, the
    /// session's own first, and only those `allow` takes (a torrent's choice, and
    /// whether the peer is one of the extra ones download-only networks get).
    fn dm_routes_for(&self, addr: SocketAddr, allow: &dyn Fn(&DmRoute) -> bool) -> Vec<Arc<DmRoute>> {
        let mut v: Vec<Arc<DmRoute>> = Some(self.dm_own.clone()).filter(|r| allow(r)).into_iter().collect();
        // Through a proxy, or without TCP (the others are TCP only), only its own.
        if self.proxy_config.is_none() && self.enable_tcp {
            v.extend(
                self.dm_paths
                    .load()
                    .iter()
                    .filter(|r| !addr.is_ipv6() || r.path.as_ref().is_some_and(|p| p.ipv6))
                    .filter(|r| !r.resting())
                    .filter(|r| allow(r))
                    .cloned(),
            );
        }
        v
    }

    /// dm patch: the network a new connection to `addr` goes out of: the one with the
    /// fewest connections open, taking turns among equals. None if `allow` leaves none.
    pub(crate) fn dm_pick(&self, addr: SocketAddr, allow: &dyn Fn(&DmRoute) -> bool) -> Option<DmLease> {
        let routes = self.dm_routes_for(addr, allow);
        let turn = self.dm_turn.fetch_add(1, Ordering::Relaxed);
        let n = routes.len();
        let pick = (0..n)
            .map(|i| &routes[(turn + i) % n])
            .min_by_key(|r| r.live.load(Ordering::Relaxed))?;
        Some(DmLease::new(pick.clone()))
    }

    /// dm patch: whether a connection to `addr` could go out of any network `allow`
    /// takes now.
    pub(crate) fn dm_can_reach(&self, addr: SocketAddr, allow: &dyn Fn(&DmRoute) -> bool) -> bool {
        !self.dm_routes_for(addr, allow).is_empty()
    }

    /// dm patch: connect to `addr` over the network `route` (the session's own as
    /// [`StreamConnector::connect`] does; another over TCP, from its address).
    pub(crate) async fn dm_connect_on(
        &self,
        addr: SocketAddr,
        route: &DmRoute,
    ) -> Result<(ConnectionKind, BoxAsyncReadVectored, BoxAsyncWrite)> {
        let Some(path) = route.path.as_ref() else {
            return self.connect(addr).await;
        };
        if addr.port() == 0 {
            return Err(Error::Anyhow(anyhow::anyhow!(
                "invalid peer address (port 0): {}",
                addr
            )));
        }
        let conn = tokio::select! {
            r = self.with_stat(
                ConnectionKind::Tcp,
                addr.is_ipv6(),
                librqbit_dualstack_sockets::tcp_connect(
                    addr,
                    ConnectOpts {
                        source_port: None,
                        bind_device: route.device.as_ref(),
                        // An IPv4 address only for IPv4 peers.
                        dm_source_ip: path.local_ip.filter(|ip| ip.is_ipv6() == addr.is_ipv6()),
                    },
                ),
            ) => {
                route.dm_note(r.is_ok());
                r.map_err(Error::TcpConnect)?
            }
            _ = route.cancel.cancelled() => {
                return Err(Error::Anyhow(anyhow::anyhow!("network {} taken away", path.name)));
            }
        };
        debug!(?addr, network = path.name, "connected over TCP");
        let (r, w) = conn.into_split();
        Ok((ConnectionKind::Tcp, Box::new(r), Box::new(w)))
    }

    fn get_stat(&self, kind: ConnectionKind, is_v6: bool) -> &SingleStatAtomic {
        let stat = match kind {
            ConnectionKind::Tcp => &self.stats.tcp,
            ConnectionKind::Utp => &self.stats.utp,
            ConnectionKind::Socks => &self.stats.socks,
        };
        if is_v6 { &stat.v6 } else { &stat.v4 }
    }

    async fn with_stat<R, E>(
        &self,
        kind: ConnectionKind,
        is_v6: bool,
        fut: impl Future<Output = std::result::Result<R, E>>,
    ) -> std::result::Result<R, E> {
        let stat = self.get_stat(kind, is_v6);
        stat.attempts(1);
        fut.await
            .inspect(|_| stat.successes(1))
            .inspect_err(|_| stat.errors(1))
    }

    async fn tcp_connect(
        &self,
        addr: SocketAddr,
    ) -> librqbit_dualstack_sockets::Result<tokio::net::TcpStream> {
        self.with_stat(
            ConnectionKind::Tcp,
            addr.is_ipv6(),
            librqbit_dualstack_sockets::tcp_connect(
                addr,
                ConnectOpts {
                    // Setting source port doesn't work with cloudflare warp on linux
                    // source_port: self.tcp_source_port,
                    source_port: None,
                    bind_device: self.bind_device.as_ref(),
                    dm_source_ip: None,
                },
            ),
        )
        .await
    }

    pub fn stats(&self) -> &ConnectStatsAtomic {
        &self.stats
    }

    pub async fn connect(
        &self,
        addr: SocketAddr,
    ) -> Result<(ConnectionKind, BoxAsyncReadVectored, BoxAsyncWrite)> {
        if addr.port() == 0 {
            return Err(Error::Anyhow(anyhow::anyhow!(
                "invalid peer address (port 0): {}",
                addr
            )));
        }

        if self.ipv4_only && addr.is_ipv6() {
            return Err(Error::Anyhow(anyhow::anyhow!(
                "ipv6 disabled, skipping connection to {}",
                addr
            )));
        }

        if let Some(proxy) = self.proxy_config.as_ref() {
            let (r, w) = self
                .with_stat(ConnectionKind::Socks, addr.is_ipv6(), proxy.connect(addr))
                .await?;
            debug!(?addr, "connected through SOCKS5");
            return Ok((
                ConnectionKind::Socks,
                Box::new(r.into_vectored_compat()),
                Box::new(w),
            ));
        }

        // Try to connect over TCP first. If in 1 second we haven't connected, try uTP also (if configured).
        // Whoever connects first wins.
        let tcp_connect = async {
            if !self.enable_tcp {
                return Ok(None);
            }
            let conn = self.tcp_connect(addr).await?;
            debug!(?addr, "connected over TCP");
            Ok::<_, librqbit_dualstack_sockets::Error>(Some(conn))
        };

        let tcp_failed_notify = tokio::sync::Notify::new();

        let utp_connect = async {
            let sock = match self.utp_socket.as_ref() {
                Some(sock) => sock,
                None => return Ok(None),
            };

            // Give TCP priority as it's more mature and simpler.
            if self.enable_tcp {
                // wait until either 1 second has passed or TCP failed.
                tokio::select! {
                    _ = tcp_failed_notify.notified() => {},
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }

            let conn = self
                .with_stat(ConnectionKind::Utp, addr.is_ipv6(), sock.connect(addr))
                .await?;

            debug!(?addr, "connected over uTP");
            Ok(Some(conn))
        };

        tokio::pin!(tcp_connect);
        tokio::pin!(utp_connect);

        let mut tcp_err: Option<Option<librqbit_dualstack_sockets::Error>> = None;
        let mut utp_err: Option<Option<librqbit_utp::Error>> = None;

        // wait until all fail, or one succeeds.
        loop {
            if let (Some(tcp), Some(utp)) = (tcp_err.as_mut(), utp_err.as_mut()) {
                match (tcp.take(), utp.take()) {
                    (Some(tcp), Some(utp)) => return Err(Error::Connect { tcp, utp }),
                    (Some(tcp), None) => return Err(Error::TcpConnect(tcp)),
                    (None, Some(utp)) => return Err(Error::UtpConnect(utp)),
                    (None, None) => return Err(Error::ConnectDisabled),
                }
            }
            tokio::select! {
                tcp_res = &mut tcp_connect, if tcp_err.is_none() => {
                    match tcp_res {
                        Ok(Some(stream)) => {
                            let (r, w) = stream.into_split();
                            return Ok((ConnectionKind::Tcp, Box::new(r), Box::new(w)));
                        },
                        Ok(None) => {
                            tcp_err = Some(None);
                            tcp_failed_notify.notify_waiters();
                        }
                        Err(e) => {
                            tcp_err = Some(Some(e));
                            tcp_failed_notify.notify_waiters();
                        }
                    }
                },
                utp_res = &mut utp_connect, if utp_err.is_none() => {
                    match utp_res {
                        Ok(Some(stream)) => {
                            let (r, w) = stream.split();
                            return Ok((ConnectionKind::Utp, Box::new(r), Box::new(w)));
                        },
                        Ok(None) => {
                            utp_err = Some(None);
                        }
                        Err(e) => {
                            utp_err = Some(Some(e));
                        }
                    }
                },
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_socks5() {
        let c = SocksProxyConfig::parse("socks5://myhost:1234").unwrap();
        assert_eq!(c.host, "myhost");
        assert_eq!(c.port, 1234);
        assert_eq!(c.username_password, None);
    }

    #[test]
    fn test_parse_socks5h() {
        let c = SocksProxyConfig::parse("socks5h://myhost:1234").unwrap();
        assert_eq!(c.host, "myhost");
        assert_eq!(c.port, 1234);
    }

    #[test]
    fn test_parse_with_password() {
        let c = SocksProxyConfig::parse("socks5h://user:pass@myhost:1234").unwrap();
        assert_eq!(c.host, "myhost");
        assert_eq!(c.port, 1234);
        assert_eq!(
            c.username_password,
            Some(("user".to_owned(), "pass".to_owned()))
        );
    }

    #[test]
    fn test_parse_rejects_other_schemes() {
        for url in [
            "http://myhost:1234",
            "socks4://myhost:1234",
            "socks4a://myhost:1234",
        ] {
            assert!(SocksProxyConfig::parse(url).is_err(), "should reject {url}");
        }
    }

    #[test]
    fn test_parse_rejects_garbage() {
        assert!(SocksProxyConfig::parse("not a url").is_err());
        assert!(SocksProxyConfig::parse("socks5://").is_err());
    }
}
