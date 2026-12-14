//! Secrets the queue keeps across restarts (a browser's cookies for a download, site
//! logins, the proxy's password, search keys) are sealed before they're written to
//! disk, so `queue.json` never holds them in the clear. Another user, or another
//! machine, can't open them; they are then simply dropped.
//!
//! - Windows: DPAPI, for this user.
//! - Linux and macOS: AES-256-GCM, with one random key per user kept in the system's
//!   own store: the Secret Service (GNOME Keyring, KWallet) or the Keychain. The key is
//!   made the first time something is sealed, and only when the store says it has none:
//!   a store that is locked, refuses, or isn't there means nothing is kept this run (as
//!   before), never a new key, which would leave what was sealed with the old one
//!   unreadable.
//! - Elsewhere (Android): nothing is kept.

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
    pub fn kept() -> bool {
        true
    }
    pub fn prepare() {}
    pub fn kept_now() -> bool {
        true
    }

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

/// Whether secrets are kept across restarts here (on Linux and macOS: whether the
/// system's store answered). The first call waits for the store.
pub fn kept() -> bool {
    imp::kept()
}

/// Ask the system's store for the key, and make one if it has none, so that sealing
/// never has to wait for the store (it's done as dm starts, on a thread of its own).
pub fn prepare() {
    imp::prepare()
}

/// As [`kept`], without waiting: false while the store hasn't answered yet.
pub fn kept_now() -> bool {
    imp::kept_now()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod imp {
    use super::keeper::Keeper;
    use super::store;

    static KEEPER: Keeper = Keeper::new(load, store::store);

    fn load() -> Option<super::Found> {
        // Tests never touch this user's real store (a Keychain prompt would hang them).
        if cfg!(test) && std::env::var_os("DM_TEST_SECRET_STORE").is_none() {
            return None;
        }
        store::load()
    }

    pub fn kept() -> bool {
        KEEPER.kept()
    }
    pub fn prepare() {
        KEEPER.prepare()
    }
    pub fn kept_now() -> bool {
        KEEPER.kept_now()
    }
    pub fn seal(plain: &[u8]) -> Option<Vec<u8>> {
        KEEPER.seal(plain)
    }
    pub fn unseal(sealed: &[u8]) -> Option<Vec<u8>> {
        KEEPER.unseal(sealed)
    }
}

/// The key from a store (Linux and macOS), asked for once a run, and made only when the
/// store said it has none. (Everywhere in tests, with a stand-in store.)
#[cfg_attr(not(any(test, target_os = "linux", target_os = "macos")), allow(dead_code))]
mod keeper {
    use std::sync::Mutex;

    use super::{Found, aead};

    #[derive(Clone)]
    enum State {
        Key([u8; 32]),
        /// The store answered and has no key yet: one is made when something is sealed.
        Absent,
        /// No store, or it is locked or refused: nothing is kept this run.
        Unavailable,
    }

    pub struct Keeper {
        /// None until the store has been asked.
        state: Mutex<Option<State>>,
        load: fn() -> Option<Found>,
        store: fn(&[u8]) -> bool,
    }

    impl Keeper {
        pub const fn new(load: fn() -> Option<Found>, store: fn(&[u8]) -> bool) -> Self {
            Keeper { state: Mutex::new(None), load, store }
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, Option<State>> {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if g.is_none() {
                *g = Some(match (self.load)() {
                    Some(Found::Key(k)) => k.try_into().map_or(State::Unavailable, State::Key),
                    Some(Found::Absent) => State::Absent,
                    None => State::Unavailable,
                });
            }
            g
        }

        pub fn kept(&self) -> bool {
            !matches!(*self.lock(), Some(State::Unavailable))
        }

        /// As `kept`, without waiting for the store: false until it has answered.
        pub fn kept_now(&self) -> bool {
            self.state.try_lock().is_ok_and(|g| matches!(*g, Some(State::Key(_) | State::Absent)))
        }

        /// The key, made (and stored) if the store has none. The lock is held while it
        /// is made, so two can't be (the second would replace the first, and what it
        /// sealed couldn't be opened).
        fn key(&self) -> Option<[u8; 32]> {
            let mut g = self.lock();
            match g.clone()? {
                State::Key(k) => Some(k),
                State::Unavailable => None,
                State::Absent => {
                    let made = aead::new_key().filter(|k| (self.store)(k));
                    *g = Some(made.map_or(State::Unavailable, State::Key));
                    made
                }
            }
        }

        pub fn prepare(&self) {
            self.key();
        }

        pub fn seal(&self, plain: &[u8]) -> Option<Vec<u8>> {
            aead::seal(&self.key()?, plain)
        }

        pub fn unseal(&self, sealed: &[u8]) -> Option<Vec<u8>> {
            let Some(State::Key(k)) = self.lock().clone() else { return None };
            aead::open(&k, sealed)
        }
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod imp {
    // No store here: secrets aren't saved (they last until the app closes).
    pub fn kept() -> bool {
        false
    }
    pub fn prepare() {}
    pub fn kept_now() -> bool {
        false
    }
    pub fn seal(_: &[u8]) -> Option<Vec<u8>> {
        None
    }
    pub fn unseal(_: &[u8]) -> Option<Vec<u8>> {
        None
    }
}

/// AES-256-GCM with a key of 32 bytes: a version byte (1), the 12-byte nonce (random),
/// then the sealed text and its tag. Anything else, or a wrong key, opens to None.
#[cfg_attr(not(any(test, target_os = "linux", target_os = "macos")), allow(dead_code))]
mod aead {
    use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
    use ring::rand::{SecureRandom, SystemRandom};

    const VERSION: u8 = 1;
    const AAD: &[u8] = b"dm-app secret";

    pub fn new_key() -> Option<[u8; 32]> {
        let mut k = [0u8; 32];
        SystemRandom::new().fill(&mut k).ok()?;
        Some(k)
    }

    fn key(k: &[u8; 32]) -> Option<LessSafeKey> {
        Some(LessSafeKey::new(UnboundKey::new(&AES_256_GCM, k).ok()?))
    }

    pub fn seal(k: &[u8; 32], plain: &[u8]) -> Option<Vec<u8>> {
        let mut nonce = [0u8; NONCE_LEN];
        SystemRandom::new().fill(&mut nonce).ok()?;
        let mut data = plain.to_vec();
        key(k)?.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(AAD), &mut data).ok()?;
        let mut out = Vec::with_capacity(1 + NONCE_LEN + data.len());
        out.push(VERSION);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&data);
        Some(out)
    }

    pub fn open(k: &[u8; 32], sealed: &[u8]) -> Option<Vec<u8>> {
        let (&version, rest) = sealed.split_first()?;
        if version != VERSION || rest.len() < NONCE_LEN {
            return None;
        }
        let (nonce, data) = rest.split_at(NONCE_LEN);
        let mut data = data.to_vec();
        let plain = key(k)?.open_in_place(Nonce::try_assume_unique_for_key(nonce).ok()?, Aad::from(AAD), &mut data).ok()?;
        Some(plain.to_vec())
    }
}

/// What the system's store has: dm's key, or nothing yet (the store answered).
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
enum Found {
    Key(Vec<u8>),
    Absent,
}

/// The Secret Service (freedesktop.org), over D-Bus: GNOME Keyring, KWallet, KeePassXC.
/// The key is an item in the default collection with the attributes below. A locked
/// item or collection isn't unlocked (that would put a prompt in front of the user as
/// dm starts): nothing is kept that run. (Compiled in Windows tests too, to check it.)
#[cfg(any(target_os = "linux", all(windows, test)))]
mod secret_service {
    use std::collections::HashMap;
    use std::time::Duration;

    use zbus::blocking::{Connection, Proxy, connection};
    use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

    use super::Found;

    const DEST: &str = "org.freedesktop.secrets";
    const PATH: &str = "/org/freedesktop/secrets";
    const DEFAULT: &str = "/org/freedesktop/secrets/aliases/default";
    /// A store that doesn't answer (or a prompt nobody sees) doesn't hold dm up.
    const TIMEOUT: Duration = Duration::from_secs(5);

    pub(super) fn attributes() -> HashMap<&'static str, &'static str> {
        HashMap::from([("application", "dm"), ("dm", "sealing key")])
    }

    /// A secret as the Secret Service sends it: session, parameters, value, type.
    type Secret = (OwnedObjectPath, Vec<u8>, Vec<u8>, String);

    /// The value in GetSecret's answer.
    pub(super) fn secret_of(reply: &zbus::Message) -> Option<Vec<u8>> {
        let (_, _, value, _): Secret = reply.body().deserialize().ok()?;
        Some(value)
    }

    type CreateItem<'a> = (HashMap<&'static str, Value<'static>>, (ObjectPath<'a>, Vec<u8>, Vec<u8>, &'static str), bool);

    /// CreateItem's arguments: the item's label and attributes, the key, replace.
    fn create_item<'a>(session: ObjectPath<'a>, key: &[u8]) -> CreateItem<'a> {
        let properties = HashMap::from([
            ("org.freedesktop.Secret.Item.Label", Value::from("dm: the key to its saved logins and cookies")),
            ("org.freedesktop.Secret.Item.Attributes", Value::from(attributes())),
        ]);
        (properties, (session, Vec::new(), key.to_vec(), "application/octet-stream"), true)
    }

    #[cfg(test)]
    pub(super) fn create_item_body(session: &ObjectPath, key: &[u8]) -> zbus::Message {
        zbus::Message::method_call("/x", "CreateItem").unwrap().build(&create_item(session.as_ref(), key)).unwrap()
    }

    /// The session bus, or the bus at `address` (tests).
    fn open(address: Option<&str>) -> zbus::Result<(Connection, OwnedObjectPath)> {
        let builder = match address {
            Some(a) => connection::Builder::address(a)?,
            None => connection::Builder::session()?,
        };
        let conn = builder.method_timeout(TIMEOUT).build()?;
        let service = Proxy::new(&conn, DEST, PATH, "org.freedesktop.Secret.Service")?;
        // "plain": the key crosses the session bus, to this user's own process, as is.
        let (_, session): (OwnedValue, OwnedObjectPath) = service.call("OpenSession", &("plain", Value::from("")))?;
        Ok((conn, session))
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn load() -> Option<Found> {
        load_at(None)
    }

    pub(super) fn load_at(address: Option<&str>) -> Option<Found> {
        let (conn, session) = open(address).ok()?;
        let service = Proxy::new(&conn, DEST, PATH, "org.freedesktop.Secret.Service").ok()?;
        let (unlocked, locked): (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) =
            service.call("SearchItems", &(attributes(),)).ok()?;
        if let Some(item) = unlocked.into_iter().next() {
            let item = Proxy::new(&conn, DEST, item, "org.freedesktop.Secret.Item").ok()?;
            return secret_of(&item.call_method("GetSecret", &(&session,)).ok()?).map(Found::Key);
        }
        // There, but locked: not this run.
        if !locked.is_empty() {
            return None;
        }
        Some(Found::Absent)
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn store(key: &[u8]) -> bool {
        store_at(None, key)
    }

    pub(super) fn store_at(address: Option<&str>, key: &[u8]) -> bool {
        let made = || -> zbus::Result<bool> {
            let (conn, session) = open(address)?;
            let collection = Proxy::new(&conn, DEST, DEFAULT, "org.freedesktop.Secret.Collection")?;
            let (item, prompt): (OwnedObjectPath, OwnedObjectPath) =
                collection.call("CreateItem", &create_item(session.as_ref(), key))?;
            // A prompt (the collection is locked) isn't shown: no key, nothing kept.
            Ok(prompt.as_str() == "/" && item.as_str() != "/")
        };
        made().unwrap_or(false)
    }
}

/// The Keychain: a generic password, service "dm", account "sealing key".
#[cfg(target_os = "macos")]
mod keychain {
    use security_framework::passwords::{get_generic_password, set_generic_password};

    use super::Found;

    const SERVICE: &str = "dm";
    const ACCOUNT: &str = "sealing key";
    /// errSecItemNotFound: the only answer that means "none yet".
    const NOT_FOUND: i32 = -25300;

    pub fn load() -> Option<Found> {
        match get_generic_password(SERVICE, ACCOUNT) {
            Ok(k) => Some(Found::Key(k)),
            Err(e) if e.code() == NOT_FOUND => Some(Found::Absent),
            // Denied, no interaction allowed, or anything else: not this run.
            Err(_) => None,
        }
    }

    pub fn store(key: &[u8]) -> bool {
        set_generic_password(SERVICE, ACCOUNT, key).is_ok()
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod store {
    #[cfg(target_os = "macos")]
    pub use super::keychain::{load, store};
    #[cfg(target_os = "linux")]
    pub use super::secret_service::{load, store};
}

#[cfg(test)]
mod tests {
    use super::aead;

    #[cfg(windows)]
    #[test]
    fn seals_and_unseals() {
        let s = super::seal(b"session=abc123").unwrap();
        assert!(!s.contains("session"), "sealed text must not show the secret");
        assert_eq!(super::unseal(&s).unwrap(), b"session=abc123");
        assert!(super::unseal("00ff").is_none());
        assert!(super::unseal("zz").is_none());
        assert!(super::kept());
    }

    /// The sealing used with a key from the Secret Service or the Keychain.
    #[test]
    fn a_key_seals_and_only_it_opens() {
        let k = aead::new_key().unwrap();
        let s = aead::seal(&k, b"session=abc123").unwrap();
        assert!(!s.windows(7).any(|w| w == b"session"), "sealed text must not show the secret");
        assert_eq!(aead::open(&k, &s).unwrap(), b"session=abc123");
        assert_ne!(aead::seal(&k, b"session=abc123").unwrap(), s, "a new nonce each time");
        let other = aead::new_key().unwrap();
        assert!(aead::open(&other, &s).is_none(), "another key");
        let mut bent = s.clone();
        *bent.last_mut().unwrap() ^= 1;
        assert!(aead::open(&k, &bent).is_none(), "changed");
        assert!(aead::open(&k, &s[..s.len() - 1]).is_none(), "cut short");
        assert!(aead::open(&k, &s[..5]).is_none(), "shorter than a nonce");
        assert!(aead::open(&k, &[]).is_none());
        let mut v2 = s.clone();
        v2[0] = 2;
        assert!(aead::open(&k, &v2).is_none(), "another version");
    }

    /// Without a bus (no Secret Service), the store isn't there: nothing is kept, and
    /// nothing is made. (On Windows this checks the code compiles and fails closed.)
    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn no_secret_service_keeps_nothing() {
        let nowhere = Some("unix:path=/nonexistent/dm-test-bus");
        assert!(super::secret_service::load_at(nowhere).is_none());
        assert!(!super::secret_service::store_at(nowhere, &[7; 32]));
        assert_eq!(super::secret_service::attributes()["application"], "dm");
    }

    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::Found;
    use super::keeper::Keeper;

    /// A store that is locked or refuses (None) is never given a new key: what an
    /// earlier run sealed with the old one would become unreadable.
    #[test]
    fn a_store_that_refuses_gets_no_new_key() {
        static STORED: AtomicUsize = AtomicUsize::new(0);
        let k = Keeper::new(|| None, |_| STORED.fetch_add(1, Ordering::SeqCst) == usize::MAX);
        assert!(!k.kept());
        assert!(k.seal(b"x").is_none() && k.unseal(&[1; 40]).is_none());
        assert_eq!(STORED.load(Ordering::SeqCst), 0, "no key made");
    }

    /// A store with no key yet gets one, once, the first time something is sealed; then
    /// what is sealed opens, and a store that had the key opens it in the next run.
    #[test]
    fn a_key_is_made_once_when_the_store_has_none() {
        static LOADS: AtomicUsize = AtomicUsize::new(0);
        static MADE: std::sync::Mutex<Vec<Vec<u8>>> = std::sync::Mutex::new(Vec::new());
        let k = Keeper::new(
            || {
                LOADS.fetch_add(1, Ordering::SeqCst);
                Some(Found::Absent)
            },
            |key| {
                MADE.lock().unwrap().push(key.to_vec());
                true
            },
        );
        assert!(!k.kept_now(), "not asked yet");
        assert!(k.kept() && k.kept_now());
        assert!(MADE.lock().unwrap().is_empty(), "asking makes no key");
        k.prepare();
        assert_eq!(MADE.lock().unwrap().len(), 1, "preparing makes it");
        let a = k.seal(b"one").unwrap();
        let b = k.seal(b"two").unwrap();
        assert_eq!(k.unseal(&a).unwrap(), b"one");
        assert_eq!(k.unseal(&b).unwrap(), b"two");
        assert_eq!(MADE.lock().unwrap().len(), 1, "one key, made once");
        assert_eq!(LOADS.load(Ordering::SeqCst), 1, "the store is asked once");
        // The next run finds it.
        static NEXT: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
        *NEXT.lock().unwrap() = MADE.lock().unwrap()[0].clone();
        let next = Keeper::new(|| Some(Found::Key(NEXT.lock().unwrap().clone())), |_| panic!("no new key"));
        assert_eq!(next.unseal(&a).unwrap(), b"one");
    }

    /// A store that won't take the new key: nothing is kept that run, and it isn't asked
    /// again.
    #[test]
    fn a_key_the_store_wont_take_keeps_nothing() {
        static TRIES: AtomicUsize = AtomicUsize::new(0);
        let k = Keeper::new(|| Some(Found::Absent), |_| {
            TRIES.fetch_add(1, Ordering::SeqCst);
            false
        });
        assert!(k.seal(b"x").is_none());
        assert!(k.seal(b"y").is_none());
        assert!(!k.kept());
        assert_eq!(TRIES.load(Ordering::SeqCst), 1);
    }

    /// A stored key of the wrong length is no key.
    #[test]
    fn a_key_of_the_wrong_length_keeps_nothing() {
        let k = Keeper::new(|| Some(Found::Key(vec![1; 16])), |_| panic!("no new key"));
        assert!(!k.kept() && k.seal(b"x").is_none());
    }

    /// The shapes of the Secret Service's messages, as its specification gives them:
    /// GetSecret answers with one struct (oayays); CreateItem takes a{sv}(oayays)b.
    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn secret_service_message_shapes() {
        use zbus::message::Message;
        use zbus::zvariant::ObjectPath;
        // The signature as it goes on the wire, in the message's header.
        let wire = |m: &Message, sig: &str| {
            let mut want = vec![sig.len() as u8];
            want.extend_from_slice(sig.as_bytes());
            want.push(0);
            m.data().windows(want.len()).any(|w| w == want.as_slice())
        };
        let session = ObjectPath::try_from("/org/freedesktop/secrets/session/1").unwrap();
        let reply = Message::method_call("/x", "GetSecret")
            .unwrap()
            .build(&((session.clone(), Vec::<u8>::new(), vec![7u8; 32], "application/octet-stream"),))
            .unwrap();
        assert!(wire(&reply, "(oayays)"));
        assert_eq!(super::secret_service::secret_of(&reply).unwrap(), vec![7u8; 32]);
        let call = super::secret_service::create_item_body(&session, &[7; 32]);
        assert!(wire(&call, "a{sv}(oayays)b"), "CreateItem's arguments");
    }

    /// In tests the system's store is left alone: nothing is kept, as the tests of
    /// saved logins and cookies expect off Windows.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn tests_leave_the_real_store_alone() {
        if std::env::var_os("DM_TEST_SECRET_STORE").is_none() {
            assert!(!super::kept() && !super::kept_now());
            assert!(super::seal(b"x").is_none());
        }
    }
}
