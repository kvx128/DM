//! Network link discovery.

use serde::Serialize;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use netdev::interface::ipv6_addr_flags::Ipv6AddrFlags;
use std::sync::Mutex;
use std::time::{Duration, Instant};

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
    /// Data on it costs (a phone's plan, say): the engine sends no endgame duplicates
    /// over it, only work that is needed (see [`crate::download`]).
    pub metered: bool,
    /// The network's own IPv6 address, next to the IPv4 `local_ip`: HTTP(S) connections
    /// then go over IPv6 where the server has it, each bound to this address, and over
    /// IPv4 if IPv6 hasn't connected within 300 ms (Happy Eyeballs). Not through a
    /// proxy, nor for FTP, SFTP or on Android: those stay IPv4.
    pub ipv6: Option<Ipv6Addr>,
}

impl Link {
    pub fn new(name: impl Into<String>, local_ip: IpAddr) -> Self {
        Self { name: name.into(), local_ip, device: None, proxy: None, metered: false, ipv6: None }
    }

    /// Also use IPv6, from this address (see [`Link::ipv6`]).
    pub fn with_ipv6(mut self, ipv6: Option<Ipv6Addr>) -> Self {
        self.ipv6 = ipv6;
        self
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

    /// Mark the link metered, or not (see [`Link::metered`]).
    pub fn metered(mut self, metered: bool) -> Self {
        self.metered = metered;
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
    /// What the system says of its cost: metered (data that is paid for or limited),
    /// not metered, or None when it doesn't say. Windows says it per connection (the
    /// user can mark a Wi-Fi network metered; a phone's hotspot often is), Android per
    /// network, Linux through NetworkManager; macOS isn't asked.
    pub metered: Option<bool>,
    /// The address IPv6 connections go out from, when the interface has a global
    /// IPv6 address and an IPv6 gateway (see [`ipv6_source`]).
    pub ipv6: Option<Ipv6Addr>,
}

impl LinkInfo {
    /// The link to download over, if this interface has an IPv4 address; metered if
    /// the system says so; using IPv6 too if the interface has it.
    pub fn link(&self) -> Option<Link> {
        let link = Link::new(self.name.clone(), IpAddr::V4(self.ipv4?)).metered(self.metered == Some(true)).with_ipv6(self.ipv6);
        Some(if cfg!(windows) || self.device.is_empty() { link } else { link.on_device(self.device.clone()) })
    }
}

/// List the machine's network interfaces, usable ones first.
///
/// An interface is usable when it is up, has a routable IPv4 address and has its own
/// default gateway. Milestone 0 showed that Windows refuses (rather than reroutes)
/// connections pinned to an interface without a gateway, so those are reported as
/// "no internet route" instead of being tried.
pub fn discover() -> Vec<LinkInfo> {
    let metered = system_metered();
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
                metered: metered.get(&device_key(&i.name)).copied(),
                ipv6: ipv6_source(&i),
            }
        })
        .collect();
    out.sort_by_key(|l| (!l.usable, l.name.clone()));
    out
}

/// How long what the system said of networks' costs is kept: asking takes a process
/// (Linux) or a thread (Windows), and networks are listed every few seconds.
const METERED_FRESH: Duration = Duration::from_secs(10);

/// Metered or not, by interface ([`device_key`]), as the system says, for the networks
/// it says it of.
fn system_metered() -> HashMap<String, bool> {
    static LAST: Mutex<Option<(Instant, HashMap<String, bool>)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, m)) = last.as_ref()
        && at.elapsed() < METERED_FRESH
    {
        return m.clone();
    }
    let m = ask_metered();
    *last = Some((Instant::now(), m.clone()));
    m
}

/// An interface's name as [`system_metered`] keys it: Windows' adapter GUIDs come with
/// braces and in capitals from one API, without from another.
fn device_key(device: &str) -> String {
    device.trim_matches(['{', '}']).to_ascii_lowercase()
}

/// Windows: the connection profile each adapter is connected with now (Windows keeps
/// one per Wi-Fi network ever joined, all on the same adapter), and its cost. Fixed or
/// variable is metered; so is one roaming or over its data limit.
#[cfg(windows)]
fn ask_metered() -> HashMap<String, bool> {
    // On a thread of its own, in the multithreaded apartment: the caller's may be the
    // window's, set up otherwise.
    std::thread::spawn(|| {
        use windows::Networking::Connectivity::{NetworkConnectivityLevel, NetworkCostType, NetworkInformation};
        use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
        // SAFETY: initialises COM for this thread, undone below before it ends.
        let init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        let mut out = HashMap::new();
        if let Ok(profiles) = NetworkInformation::GetConnectionProfiles() {
            for p in profiles {
                if p.GetNetworkConnectivityLevel().is_ok_and(|l| l == NetworkConnectivityLevel::None) {
                    continue;
                }
                let (Ok(adapter), Ok(cost)) = (p.NetworkAdapter(), p.GetConnectionCost()) else { continue };
                let (Ok(id), Ok(kind)) = (adapter.NetworkAdapterId(), cost.NetworkCostType()) else { continue };
                let busy = cost.Roaming().unwrap_or(false) || cost.OverDataLimit().unwrap_or(false);
                let metered = match kind {
                    NetworkCostType::Fixed | NetworkCostType::Variable => true,
                    NetworkCostType::Unrestricted => busy,
                    _ => continue,
                };
                out.insert(guid_key(id.data1, id.data2, id.data3, id.data4), metered);
            }
        }
        if init {
            // SAFETY: pairs with the successful CoInitializeEx above, on this thread.
            unsafe { CoUninitialize() };
        }
        out
    })
    .join()
    .unwrap_or_default()
}

/// Linux: NetworkManager's view, if it runs (`nmcli`).
#[cfg(all(target_os = "linux", not(target_os = "android")))]
fn ask_metered() -> HashMap<String, bool> {
    std::process::Command::new("nmcli")
        .args(["-t", "-f", "GENERAL.DEVICE,GENERAL.METERED", "device", "show"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| parse_nmcli(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default()
}

/// Android says it in the network list itself (`android.rs`); macOS isn't asked.
#[cfg(not(any(windows, all(target_os = "linux", not(target_os = "android")))))]
fn ask_metered() -> HashMap<String, bool> {
    HashMap::new()
}

/// A GUID's parts as [`device_key`] writes them: `0e726ef9-3dbd-413e-8207-85c3bd1e032e`.
#[cfg_attr(not(windows), allow(dead_code))]
fn guid_key(a: u32, b: u16, c: u16, d: [u8; 8]) -> String {
    format!("{a:08x}-{b:04x}-{c:04x}-{:02x}{:02x}-{}", d[0], d[1], d[2..].iter().map(|x| format!("{x:02x}")).collect::<String>())
}

/// `nmcli -t -f GENERAL.DEVICE,GENERAL.METERED device show`: for each device, "yes" or
/// "yes (guessed)" is metered (NetworkManager guesses so from a phone's hotspot, a
/// modem), "no" isn't, and "no (guessed)" (its guess for anything else) or "unknown"
/// says nothing.
#[cfg_attr(not(all(target_os = "linux", not(target_os = "android"))), allow(dead_code))]
fn parse_nmcli(text: &str) -> HashMap<String, bool> {
    let mut out = HashMap::new();
    let mut device = None;
    for line in text.lines() {
        if let Some(d) = line.strip_prefix("GENERAL.DEVICE:") {
            device = Some(d.trim().to_string());
        } else if let (Some(v), Some(d)) = (line.strip_prefix("GENERAL.METERED:"), device.take()) {
            let metered = match v.trim() {
                "yes" | "yes (guessed)" => true,
                "no" => false,
                _ => continue,
            };
            out.insert(device_key(&d), metered);
        }
    }
    out
}

/// The address an interface's IPv6 connections should come from: a global one (see
/// [`global_ipv6`]) that is ready and not deprecated, a temporary (privacy) one first
/// as the system itself would pick, and only if the interface has an IPv6 gateway;
/// otherwise IPv6 connections would fail.
fn ipv6_source(i: &netdev::Interface) -> Option<Ipv6Addr> {
    let flags = |n: usize| i.ipv6_addr_flags.get(n).copied().unwrap_or_default();
    let addrs: Vec<(Ipv6Addr, Ipv6AddrFlags)> = i.ipv6_addrs().into_iter().enumerate().map(|(n, a)| (a, flags(n))).collect();
    pick_ipv6(&addrs, i.gateway.as_ref().is_some_and(|g| !g.ipv6.is_empty()))
}

/// See [`ipv6_source`].
fn pick_ipv6(addrs: &[(Ipv6Addr, Ipv6AddrFlags)], has_gateway: bool) -> Option<Ipv6Addr> {
    if !has_gateway {
        return None;
    }
    let usable: Vec<&(Ipv6Addr, Ipv6AddrFlags)> = addrs
        .iter()
        .filter(|(a, f)| is_global_v6(a) && !f.deprecated && !f.tentative && !f.duplicated)
        .collect();
    usable.iter().find(|(_, f)| f.temporary).or(usable.first()).map(|(a, _)| *a)
}

fn is_global_v6(a: &Ipv6Addr) -> bool {
    a.segments()[0] & 0xe000 == 0x2000
}

/// Every interface's byte counter now (received plus sent, as the system counts them:
/// headers and acknowledgements included), by [`LinkInfo::device`]. Interfaces the
/// system gives no counter for are left out.
pub fn adapter_counters() -> HashMap<String, u64> {
    netdev::get_interfaces()
        .into_iter()
        .filter_map(|i| Some((i.name.clone(), i.stats.map(|s| s.rx_bytes.saturating_add(s.tx_bytes))?)))
        .collect()
}

/// An interface's global IPv6 addresses (2000::/3), now: the system adds and drops
/// temporary ones as time goes by. Empty if it has none (or isn't there).
pub fn global_ipv6(index: u32) -> Vec<Ipv6Addr> {
    netdev::get_interfaces()
        .into_iter()
        .filter(|i| i.index == index)
        .flat_map(|i| i.ipv6_addrs())
        .filter(is_global_v6)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_networkmanager_says_is_read() {
        let text = "GENERAL.DEVICE:wlan0\nGENERAL.METERED:no (guessed)\n\nGENERAL.DEVICE:usb0\nGENERAL.METERED:yes (guessed)\n\n\
                    GENERAL.DEVICE:wwan0\nGENERAL.METERED:yes\n\nGENERAL.DEVICE:eth0\nGENERAL.METERED:no\n\nGENERAL.DEVICE:lo\nGENERAL.METERED:unknown\n\n\
                    GENERAL.DEVICE:p2p-dev-wlan0\n\nGENERAL.METERED:yes\n";
        let m = parse_nmcli(text);
        assert_eq!(m.get("usb0"), Some(&true));
        assert_eq!(m.get("wwan0"), Some(&true));
        assert_eq!(m.get("eth0"), Some(&false));
        // A guess of "no" (NetworkManager's for anything it knows nothing of), and
        // "unknown", say nothing; a value without its device isn't anyone's.
        assert_eq!(m.len(), 3, "{m:?}");
    }

    #[test]
    fn windows_adapters_are_matched_however_written() {
        let id = guid_key(0x0e72_6ef9, 0x3dbd, 0x413e, [0x82, 0x07, 0x85, 0xc3, 0xbd, 0x1e, 0x03, 0x2e]);
        assert_eq!(id, "0e726ef9-3dbd-413e-8207-85c3bd1e032e");
        assert_eq!(device_key("{0E726EF9-3DBD-413E-8207-85C3BD1E032E}"), id);
        assert_eq!(device_key("wlan0"), "wlan0");
    }

    #[test]
    fn ipv6_comes_from_a_global_temporary_address_if_there_is_a_way_out() {
        let a = |s: &str| s.parse::<Ipv6Addr>().unwrap();
        let f = |temporary, deprecated| Ipv6AddrFlags { temporary, deprecated, ..Default::default() };
        let stable = (a("2401:4900:adae:fdb:5e4c:bed0:5400:7799"), f(false, false));
        let temp = (a("2401:4900:adae:fdb:1401:4cab:7736:292b"), f(true, false));
        let old_temp = (a("2401:4900:adae:fdb:aaaa:bbbb:cccc:dddd"), f(true, true));
        let link_local = (a("fe80::b1cf:3e8f:c43b:2520"), f(false, false));
        let ula = (a("fd00::5"), f(true, false));
        // The privacy address, as the system itself would choose, not a deprecated one.
        assert_eq!(pick_ipv6(&[link_local, old_temp, stable, temp], true), Some(temp.0));
        assert_eq!(pick_ipv6(&[link_local, stable, ula], true), Some(stable.0));
        // Without an IPv6 gateway, or only local addresses: no IPv6.
        assert_eq!(pick_ipv6(&[stable, temp], false), None);
        assert_eq!(pick_ipv6(&[link_local, ula, old_temp], true), None);
        assert_eq!(pick_ipv6(&[], true), None);
    }

    #[test]
    fn a_metered_network_makes_metered_links() {
        let info = LinkInfo {
            name: "Phone".into(),
            device: "usb0".into(),
            description: None,
            index: 3,
            kind: "Ethernet".into(),
            ipv4: Some(Ipv4Addr::new(192, 168, 42, 7)),
            gateway: Some(Ipv4Addr::new(192, 168, 42, 129)),
            speed_bps: None,
            usable: true,
            reason: None,
            metered: Some(true),
            ipv6: None,
        };
        assert!(info.link().unwrap().metered);
        let v6 = "2001:db8::7".parse().unwrap();
        assert_eq!(LinkInfo { ipv6: Some(v6), ..info.clone() }.link().unwrap().ipv6, Some(v6));
        assert_eq!(info.link().unwrap().ipv6, None);
        for said in [Some(false), None] {
            assert!(!LinkInfo { metered: said, ..info.clone() }.link().unwrap().metered);
        }
    }
}
