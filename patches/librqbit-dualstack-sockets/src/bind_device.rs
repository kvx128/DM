#[cfg(test)]
pub(crate) mod tests;

use crate::Error;
use std::{ffi::CString, num::NonZeroU32, str::FromStr};

#[derive(Debug, Clone)]
pub struct BindDevice {
    #[allow(unused)]
    index: NonZeroU32,
    #[allow(unused)]
    name: CString,
}

impl BindDevice {
    #[cfg(not(windows))]
    pub fn new_from_name(name: &str) -> crate::Result<Self> {
        let name = CString::new(name).map_err(|_| Error::BindDeviceInvalid)?;

        let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
        let index = NonZeroU32::new(index)
            .ok_or_else(|| Error::BindDeviceInvalidError(std::io::Error::last_os_error()))?;
        Ok(Self { index, name })
    }

    /// dm patch: on Windows the "name" is the interface index (`ifIndex`, as netdev and
    /// `Get-NetAdapter` report it), since Windows has no `if_nametoindex` for friendly names.
    #[cfg(windows)]
    pub fn new_from_name(name: &str) -> crate::Result<Self> {
        let index = name
            .trim()
            .parse::<u32>()
            .ok()
            .and_then(NonZeroU32::new)
            .ok_or(Error::BindDeviceInvalid)?;
        let name = CString::new(name.trim()).map_err(|_| Error::BindDeviceInvalid)?;
        Ok(Self { index, name })
    }

    pub fn index(&self) -> NonZeroU32 {
        self.index
    }

    pub fn name(&self) -> &str {
        // We constructed from a string so this can't fail
        unsafe { std::str::from_utf8_unchecked(self.name.to_bytes()) }
    }

    #[cfg(target_os = "macos")]
    pub fn bind_sref(&self, sref: &socket2::Socket, is_v6: bool) -> crate::Result<()> {
        if is_v6 {
            sref.bind_device_by_index_v6(Some(self.index))
                .map_err(Error::BindDeviceSetDeviceError)
        } else {
            sref.bind_device_by_index_v4(Some(self.index))
                .map_err(Error::BindDeviceSetDeviceError)
        }
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    pub fn bind_sref(&self, sref: &socket2::Socket, _is_v6: bool) -> crate::Result<()> {
        let name = self.name.as_bytes_with_nul();
        sref.bind_device(Some(name))
            .map_err(Error::BindDeviceSetDeviceError)
    }

    /// dm patch: Windows sends a socket's traffic out of one interface with IP_UNICAST_IF /
    /// IPV6_UNICAST_IF (the IPv4 option takes the index in network byte order, the IPv6
    /// one in host order). Works for TCP connects and for UDP sends from an unbound socket.
    /// An IPv6 socket may be dual-stack (it then also carries IPv4, which only the IPv4
    /// option binds), so it gets both, and fails if either can't be set: unbound traffic
    /// would follow the default route. An IPv6-only socket (Windows' default) refuses
    /// the IPv4 option, and carries no IPv4 to bind.
    #[cfg(windows)]
    pub fn bind_sref(&self, sref: &socket2::Socket, is_v6: bool) -> crate::Result<()> {
        use windows_sys::Win32::Networking::WinSock::{
            IP_UNICAST_IF, IPPROTO_IP, IPPROTO_IPV6, IPV6_UNICAST_IF,
        };
        if is_v6 {
            set_u32(sref, IPPROTO_IPV6, IPV6_UNICAST_IF, self.index.get())?;
            if v6_only(sref)? {
                return Ok(());
            }
        }
        set_u32(sref, IPPROTO_IP, IP_UNICAST_IF, self.index.get().to_be())
    }

    /// dm patch: IP_UNICAST_IF leaves multicast alone (UPnP's SSDP search is multicast),
    /// so a UDP socket also gets IP_MULTICAST_IF / IPV6_MULTICAST_IF. The IPv4 option takes
    /// an index as 0.x.x.x in network byte order; the IPv6 one, the index in host order.
    #[cfg(windows)]
    pub fn bind_multicast_sref(&self, sref: &socket2::Socket, is_v6: bool) -> crate::Result<()> {
        use windows_sys::Win32::Networking::WinSock::{
            IP_MULTICAST_IF, IPPROTO_IP, IPPROTO_IPV6, IPV6_MULTICAST_IF,
        };
        if is_v6 {
            set_u32(sref, IPPROTO_IPV6, IPV6_MULTICAST_IF, self.index.get())?;
            if v6_only(sref)? {
                return Ok(());
            }
        }
        set_u32(sref, IPPROTO_IP, IP_MULTICAST_IF, self.index.get().to_be())
    }
}

/// dm patch: whether an IPv6 socket is IPv6-only (socket2's `only_v6()` panics on
/// Windows, so the option is read here).
#[cfg(windows)]
fn v6_only(sref: &socket2::Socket) -> crate::Result<bool> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{IPPROTO_IPV6, IPV6_V6ONLY, SOCKET_ERROR, getsockopt};
    let (mut v, mut len) = (0u32, std::mem::size_of::<u32>() as i32);
    let r = unsafe {
        getsockopt(
            sref.as_raw_socket() as usize,
            IPPROTO_IPV6,
            IPV6_V6ONLY,
            (&mut v as *mut u32).cast(),
            &mut len,
        )
    };
    if r == SOCKET_ERROR {
        return Err(Error::BindDeviceSetDeviceError(std::io::Error::last_os_error()));
    }
    Ok(v != 0)
}

#[cfg(windows)]
fn set_u32(sref: &socket2::Socket, level: i32, opt: i32, value: u32) -> crate::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{SOCKET_ERROR, setsockopt};
    let r = unsafe {
        setsockopt(
            sref.as_raw_socket() as usize,
            level,
            opt,
            (&value as *const u32).cast(),
            std::mem::size_of::<u32>() as i32,
        )
    };
    if r == SOCKET_ERROR {
        return Err(Error::BindDeviceSetDeviceError(std::io::Error::last_os_error()));
    }
    Ok(())
}

impl FromStr for BindDevice {
    type Err = crate::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new_from_name(s)
    }
}
