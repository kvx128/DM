//! Network link discovery.

use serde::Serialize;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// A network link the engine can pin connections to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// Human-readable name, e.g. "Wi-Fi" or "Ethernet".
    pub name: String,
    /// Source address every connection on this link is bound to.
    pub local_ip: IpAddr,
    /// The interface connections are pinned to by name (Linux, Android, macOS, iOS:
    /// there a source address alone doesn't choose the route). Windows routes by source
    /// address, so it isn't needed there.
    pub device: Option<String>,
    /// A proxy for this link's connections: `http://`, `https://`, `socks5://` or
    /// `socks5h://` (the proxy resolves names), with `user:password@` if it needs a
    /// login. The connection to the proxy still goes out on this link. Not on Android.
    pub proxy: Option<String>,
}

impl Link {
    pub fn new(name: impl Into<String>, local_ip: IpAddr) -> Self {
        Self { name: name.into(), local_ip, device: None, proxy: None }
    }

    /// Send this link's connections through a proxy (see [`Link::proxy`]).
    pub fn via_proxy(mut self, proxy: impl Into<String>) -> Self {
        self.proxy = Some(proxy.into());
        self
    }

    /// Also pin connections to the interface named `device` (see [`Link::device`]).
    pub fn on_device(mut self, device: impl Into<String>) -> Self {
        self.device = Some(device.into());
        self
    }
}

/// What discovery found about one interface, usable or not.
#[derive(Debug, Clone, Serialize)]
pub struct LinkInfo {
    pub name: String,
    /// The system's name for the interface ("wlan0", "en0"; a GUID on Windows).
    pub device: String,
    pub description: Option<String>,
    pub index: u32,
    pub kind: String,
    pub ipv4: Option<Ipv4Addr>,
    pub gateway: Option<Ipv4Addr>,
    pub speed_bps: Option<u64>,
    pub usable: bool,
    /// Why the interface can't be used, when `usable` is false.
    pub reason: Option<String>,
}

impl LinkInfo {
    /// The link to download over, if this interface has an IPv4 address.
    pub fn link(&self) -> Option<Link> {
        let link = Link::new(self.name.clone(), IpAddr::V4(self.ipv4?));
        Some(if cfg!(windows) || self.device.is_empty() { link } else { link.on_device(self.device.clone()) })
    }
}

/// List the machine's network interfaces (IPv4 only for now), usable ones first.
///
/// An interface is usable when it is up, has a routable IPv4 address and has its own
/// default gateway. Milestone 0 showed that Windows refuses (rather than reroutes)
/// connections pinned to an interface without a gateway, so those are reported as
/// "no internet route" instead of being tried.
pub fn discover() -> Vec<LinkInfo> {
    let mut out: Vec<LinkInfo> = netdev::get_interfaces()
        .into_iter()
        .filter(|i| !i.is_loopback())
        .map(|i| {
            let ipv4 = i
                .ipv4_addrs()
                .into_iter()
                .find(|a| !a.is_link_local() && !a.is_unspecified());
            let gateway = i.gateway.as_ref().and_then(|g| g.ipv4.first().copied());
            let reason = if !i.is_up() {
                Some("down".to_string())
            } else if ipv4.is_none() {
                Some("no IPv4 address".to_string())
            } else if gateway.is_none() {
                Some("no gateway (no internet route)".to_string())
            } else {
                None
            };
            LinkInfo {
                name: i.friendly_name.clone().unwrap_or_else(|| i.name.clone()),
                device: i.name.clone(),
                description: i.description.clone().or_else(|| driver(&i.name)),
                index: i.index,
                kind: format!("{:?}", i.if_type),
                ipv4,
                gateway,
                speed_bps: i.receive_speed,
                usable: reason.is_none(),
                reason,
            }
        })
        .collect();
    out.sort_by_key(|l| (!l.usable, l.name.clone()));
    out
}

/// An interface's global IPv6 addresses (2000::/3), now: the system adds and drops
/// temporary ones as time goes by. Empty if it has none (or isn't there).
pub fn global_ipv6(index: u32) -> Vec<Ipv6Addr> {
    netdev::get_interfaces()
        .into_iter()
        .filter(|i| i.index == index)
        .flat_map(|i| i.ipv6_addrs())
        .filter(|a| a.segments()[0] & 0xe000 == 0x2000)
        .collect()
}

/// Linux names no adapter; its kernel driver says what it is (`rndis_host`,
/// `ipheth`: a phone's USB tethering).
#[cfg(any(target_os = "linux", target_os = "android"))]
fn driver(dev: &str) -> Option<String> {
    let link = std::fs::read_link(format!("/sys/class/net/{dev}/device/driver")).ok()?;
    Some(format!("driver {}", link.file_name()?.to_string_lossy()))
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn driver(_: &str) -> Option<String> {
    None
}
