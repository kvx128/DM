//! Android: the phone's networks, from `ConnectivityManager` (`Networks.kt`, in the
//! Android project), through JNI.
//!
//! Android doesn't let an app pick a network by address or interface name, so each
//! network's handle goes to dm-core's per-network proxies (`dm_core::pinned`), and the
//! links name the interface whose proxy to use. Asking for the list also asks Android
//! to keep mobile data up next to Wi-Fi (it otherwise turns it off when Wi-Fi is on).

use dm_core::LinkInfo;
use jni::JavaVM;
use jni::objects::{JObject, JString, JValue};
use serde::Deserialize;
use std::collections::HashMap;
use std::net::Ipv4Addr;

/// The Kotlin class, in the app's package.
const CLASS: &str = "app.dm.android.Networks";

#[derive(Debug, Deserialize)]
struct Network {
    handle: u64,
    device: String,
    /// "wifi", "cellular", "ethernet", "vpn" or "other".
    transport: String,
    ipv4: Option<Ipv4Addr>,
    /// Android has checked it reaches the internet.
    validated: bool,
    down_kbps: Option<u64>,
    /// Android says data on it costs (no NET_CAPABILITY_NOT_METERED); missing from an
    /// app built before it was asked.
    #[serde(default)]
    metered: Option<bool>,
}

/// The networks to download over, in dm's terms.
pub fn discover() -> Vec<LinkInfo> {
    let nets = match networks() {
        Ok(n) => n,
        Err(e) => {
            eprintln!("dm: couldn't list the phone's networks: {e}");
            return Vec::new();
        }
    };
    dm_core::pinned::set_networks(nets.iter().map(|n| (n.device.clone(), n.handle)).collect::<HashMap<_, _>>());
    let mut out: Vec<LinkInfo> = nets.into_iter().filter(|n| n.transport != "vpn").map(link_info).collect();
    out.sort_by_key(|l| (!l.usable, l.name.clone()));
    out
}

fn link_info(n: Network) -> LinkInfo {
    let (name, description) = match n.transport.as_str() {
        "wifi" => ("Wi-Fi".to_string(), "Android Wi-Fi"),
        // "cellular" is how dm knows to keep torrents and extra work off it.
        "cellular" => ("Mobile data".to_string(), "Android cellular"),
        "ethernet" => ("Ethernet".to_string(), "Android Ethernet"),
        _ => (n.device.clone(), "Android network"),
    };
    // Many mobile networks are IPv6-only, with IPv4 through 464XLAT: IPv4 connections
    // still work there (the proxy makes them on the network), from the translator's
    // address, 192.0.0.4 (RFC 7335). dm doesn't bind to it; it's for show.
    let ipv4 = n.ipv4.or(Some(Ipv4Addr::new(192, 0, 0, 4)));
    let reason = if !n.validated {
        Some("no internet (Android hasn't confirmed it)".to_string())
    } else {
        None
    };
    LinkInfo {
        name,
        device: n.device,
        description: Some(description.into()),
        index: 0,
        kind: n.transport,
        ipv4,
        // Android routes it; dm only needs to know it has a way out.
        gateway: ipv4.filter(|_| n.validated),
        speed_bps: n.down_kbps.map(|k| k * 1000),
        usable: reason.is_none(),
        reason,
        metered: n.metered,
        // Android's connections go through dm's own proxy, IPv4 only so far.
        ipv6: None,
    }
}

/// `Networks.json(context)`, parsed.
fn networks() -> Result<Vec<Network>, String> {
    let ctx = ndk_context::android_context();
    // SAFETY: the VM and the application context that Tauri set up at start, valid
    // for the life of the process.
    let vm = unsafe { JavaVM::from_raw(ctx.vm().cast()) }.map_err(|e| e.to_string())?;
    let mut env = vm.attach_current_thread().map_err(|e| e.to_string())?;
    let context = unsafe { JObject::from_raw(ctx.context().cast()) };
    let result = (|| -> jni::errors::Result<String> {
        // The app's own classes need the app's class loader (this thread isn't Java's).
        let loader = env.call_method(&context, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?.l()?;
        let name = env.new_string(CLASS)?;
        let class = env.call_method(&loader, "loadClass", "(Ljava/lang/String;)Ljava/lang/Class;", &[JValue::Object(&name)])?.l()?;
        let json = env
            .call_static_method(
                jni::objects::JClass::from(class),
                "json",
                "(Landroid/content/Context;)Ljava/lang/String;",
                &[JValue::Object(&context)],
            )?
            .l()?;
        Ok(env.get_string(&JString::from(json))?.into())
    })();
    let json = match result {
        Ok(j) => j,
        Err(e) => {
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_describe();
                let _ = env.exception_clear();
            }
            return Err(e.to_string());
        }
    };
    serde_json::from_str(&json).map_err(|e| format!("{e}: {json}"))
}
