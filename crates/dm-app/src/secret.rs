//! Secrets the queue keeps across restarts (a browser's cookies for a download) are
//! sealed for this Windows user with DPAPI before they're written to disk, so
//! `queue.json` never holds them in the clear. Another user, or another machine,
//! can't open them; they are then simply dropped.

/// Sealed, as hex. `None` if it can't be sealed (then it isn't saved).
pub fn seal(plain: &[u8]) -> Option<String> {
    imp::seal(plain).map(|b| b.iter().map(|x| format!("{x:02x}")).collect())
}

pub fn unseal(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok()).collect();
    imp::unseal(&bytes?)
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };

    /// Ties the sealed data to dm as well as to the user.
    const ENTROPY: &[u8] = b"dm-app: browser headers";

    fn blob(b: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB { cbData: b.len() as u32, pbData: b.as_ptr() as *mut u8 }
    }

    fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        // SAFETY: DPAPI filled `out` with a LocalAlloc'd buffer of cbData bytes, which
        // is copied, then freed once.
        unsafe {
            let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            LocalFree(out.pbData as _);
            v
        }
    }

    pub fn seal(plain: &[u8]) -> Option<Vec<u8>> {
        let (input, entropy) = (blob(plain), blob(ENTROPY));
        let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        // SAFETY: the input blobs point at live slices; `out` is written by the call.
        let ok = unsafe {
            CryptProtectData(
                &input,
                std::ptr::null(),
                &entropy,
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        (ok != 0).then(|| take(out))
    }

    pub fn unseal(sealed: &[u8]) -> Option<Vec<u8>> {
        let (input, entropy) = (blob(sealed), blob(ENTROPY));
        let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        // SAFETY: as in `seal`.
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                &entropy,
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        (ok != 0).then(|| take(out))
    }
}

#[cfg(not(windows))]
mod imp {
    // No sealing here yet: secrets aren't saved (they last until the app closes).
    pub fn seal(_: &[u8]) -> Option<Vec<u8>> {
        None
    }
    pub fn unseal(_: &[u8]) -> Option<Vec<u8>> {
        None
    }
}

#[cfg(all(test, windows))]
mod tests {
    #[test]
    fn seals_and_unseals() {
        let s = super::seal(b"session=abc123").unwrap();
        assert!(!s.contains("session"), "sealed text must not show the secret");
        assert_eq!(super::unseal(&s).unwrap(), b"session=abc123");
        assert!(super::unseal("00ff").is_none());
        assert!(super::unseal("zz").is_none());
    }
}
