//! dm patch: Message Stream Encryption (MSE, also called PE or protocol encryption), the
//! obfuscation most BitTorrent clients speak: a Diffie-Hellman exchange over a 768-bit
//! prime, then RC4 both ways, keyed by the shared secret and the torrent's info hash.
//! The constants and the order of the steps follow libtorrent (pe_crypto.cpp and
//! bt_peer_connection.cpp). dm offers and picks RC4 only: plaintext after an encrypted
//! handshake hides nothing.

use std::{
    io::IoSliceMut,
    pin::Pin,
    sync::OnceLock,
    task::{Context, Poll, ready},
};

use anyhow::{Context as _, bail};
use librqbit_core::hash_id::Id20;
use num_bigint::BigUint;
use serde::{Deserialize, Serialize};
use sha1w::ISha1;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use crate::{
    type_aliases::{BoxAsyncReadVectored, BoxAsyncWrite},
    vectored_traits::AsyncReadVectored,
};

/// When connections are encrypted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DmEncryption {
    /// Never: an encrypted peer is not understood (librqbit as it was).
    #[default]
    Off,
    /// Peers may connect encrypted or not; dm connects without.
    Allow,
    /// Both kinds are taken; dm connects encrypted, and again without if that fails.
    Prefer,
    /// Only encrypted connections, both ways.
    Require,
}

impl DmEncryption {
    pub(crate) fn to_u8(self) -> u8 {
        self as u8
    }
    pub(crate) fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Allow,
            2 => Self::Prefer,
            3 => Self::Require,
            _ => Self::Off,
        }
    }
}

const PRIME_HEX: &str = "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245E485B576625E7EC6F44C42E9A63A36210000000000090563";
const KEY_LEN: usize = 96;
const MAX_PAD: usize = 512;
const VC: [u8; 8] = [0; 8];
const CRYPTO_PLAIN: u32 = 1;
const CRYPTO_RC4: u32 = 2;
const PROTOCOL: &[u8; 20] = b"\x13BitTorrent protocol";

fn prime() -> &'static BigUint {
    static P: OnceLock<BigUint> = OnceLock::new();
    P.get_or_init(|| BigUint::parse_bytes(PRIME_HEX.as_bytes(), 16).expect("the prime"))
}

fn export(n: &BigUint) -> [u8; KEY_LEN] {
    let b = n.to_bytes_be();
    let mut out = [0u8; KEY_LEN];
    out[KEY_LEN - b.len()..].copy_from_slice(&b);
    out
}

struct Dh {
    secret: BigUint,
    public: [u8; KEY_LEN],
}

impl Dh {
    fn new() -> Self {
        let mut r = [0u8; 20];
        fill_random(&mut r);
        let secret = BigUint::from_bytes_be(&r);
        let public = export(&BigUint::from(2u32).modpow(&secret, prime()));
        Dh { secret, public }
    }

    /// The shared secret S; a degenerate key (outside 2..=p-2) is refused.
    fn shared(&self, remote: &[u8]) -> anyhow::Result<[u8; KEY_LEN]> {
        let y = BigUint::from_bytes_be(remote);
        let p = prime();
        if y < BigUint::from(2u32) || y >= p - 1u32 {
            bail!("a degenerate key");
        }
        Ok(export(&y.modpow(&self.secret, p)))
    }
}

fn fill_random(buf: &mut [u8]) {
    use rand::RngExt;
    rand::rng().fill(buf);
}

/// 0 to 512 random bytes.
fn random_pad() -> Vec<u8> {
    use rand::RngExt;
    let mut pad = vec![0u8; rand::rng().random_range(0..=MAX_PAD)];
    fill_random(&mut pad);
    pad
}

fn sha1(parts: &[&[u8]]) -> [u8; 20] {
    let mut h = sha1w::Sha1::new();
    for p in parts {
        h.update(p);
    }
    h.finish()
}

fn xor20(a: [u8; 20], b: [u8; 20]) -> [u8; 20] {
    std::array::from_fn(|i| a[i] ^ b[i])
}

/// The hash that tells a receiving peer which torrent: HASH('req2', SKEY) xor HASH('req3', S).
fn torrent_mark(info_hash: &Id20, s: &[u8]) -> [u8; 20] {
    xor20(sha1(&[b"req2", &info_hash.0]), sha1(&[b"req3", s]))
}

/// RC4, as MSE uses it.
#[derive(Clone)]
pub struct Rc4 {
    s: [u8; 256],
    i: u8,
    j: u8,
}

impl Rc4 {
    /// Plain RC4 (for the test vectors); MSE uses [`Rc4::mse`].
    pub fn raw(key: &[u8]) -> Self {
        let mut s: [u8; 256] = std::array::from_fn(|k| k as u8);
        let mut j = 0u8;
        for i in 0..256 {
            j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
            s.swap(i, j as usize);
        }
        Rc4 { s, i: 0, j: 0 }
    }

    /// RC4 with its first 1024 bytes of key stream thrown away.
    fn mse(key: &[u8]) -> Self {
        let mut r = Self::raw(key);
        r.apply(&mut [0u8; 1024]);
        r
    }

    pub fn apply(&mut self, buf: &mut [u8]) {
        for b in buf {
            self.i = self.i.wrapping_add(1);
            self.j = self.j.wrapping_add(self.s[self.i as usize]);
            self.s.swap(self.i as usize, self.j as usize);
            *b ^= self.s[self.s[self.i as usize].wrapping_add(self.s[self.j as usize]) as usize];
        }
    }
}

/// (to send, to receive): the side that connected sends with HASH('keyA', S, SKEY) and
/// receives with HASH('keyB', S, SKEY); the other side the other way round.
fn ciphers(s: &[u8], info_hash: &Id20, connecting: bool) -> (Rc4, Rc4) {
    let a = Rc4::mse(&sha1(&[b"keyA", s, &info_hash.0]));
    let b = Rc4::mse(&sha1(&[b"keyB", s, &info_hash.0]));
    if connecting { (a, b) } else { (b, a) }
}

/// What has come from the peer and not been used yet.
struct Wire<'a> {
    r: &'a mut BoxAsyncReadVectored,
    buf: Vec<u8>,
}

impl Wire<'_> {
    async fn fill(&mut self, n: usize) -> anyhow::Result<()> {
        let mut tmp = [0u8; 2048];
        while self.buf.len() < n {
            let k = self.r.read(&mut tmp).await.context("reading")?;
            if k == 0 {
                bail!("the peer closed the connection");
            }
            self.buf.extend_from_slice(&tmp[..k]);
        }
        Ok(())
    }

    /// Where `needle` starts, looked for from `from` within `window` bytes after it.
    async fn find(&mut self, needle: &[u8], from: usize, window: usize) -> anyhow::Result<usize> {
        loop {
            let end = self.buf.len().min(from + window);
            if let Some(i) = self.buf[from..end].windows(needle.len()).position(|w| w == needle) {
                return Ok(from + i);
            }
            if end == from + window {
                bail!("no sync point within the padding");
            }
            let more = self.buf.len() + 1;
            self.fill(more).await?;
        }
    }

    /// `n` bytes from `at`, deciphered.
    async fn take(&mut self, at: usize, n: usize, rc4: &mut Rc4) -> anyhow::Result<Vec<u8>> {
        self.fill(at + n).await?;
        let mut v = self.buf[at..at + n].to_vec();
        rc4.apply(&mut v);
        Ok(v)
    }
}

fn be16(b: &[u8]) -> usize {
    u16::from_be_bytes([b[0], b[1]]) as usize
}

/// Connect encrypted for `info_hash` over a fresh connection; the BitTorrent handshake
/// follows through the streams returned.
pub async fn connect(
    mut read: BoxAsyncReadVectored,
    mut write: BoxAsyncWrite,
    info_hash: Id20,
) -> anyhow::Result<(BoxAsyncReadVectored, BoxAsyncWrite)> {
    let dh = Dh::new();
    let mut hello = dh.public.to_vec();
    hello.extend(random_pad());
    write.write_all(&hello).await.context("writing")?;

    let mut w = Wire { r: &mut read, buf: Vec::new() };
    w.fill(KEY_LEN).await?;
    let s = dh.shared(&w.buf[..KEY_LEN])?;
    let (mut send, mut recv) = ciphers(&s, &info_hash, true);

    // HASH('req1', S), which torrent, then ENCRYPT(VC, crypto_provide, len(PadC), PadC, len(IA)).
    let mut msg = sha1(&[b"req1", &s]).to_vec();
    msg.extend(torrent_mark(&info_hash, &s));
    let pad = random_pad();
    let mut tail = VC.to_vec();
    tail.extend(CRYPTO_RC4.to_be_bytes());
    tail.extend((pad.len() as u16).to_be_bytes());
    tail.extend(&pad);
    tail.extend(0u16.to_be_bytes()); // No initial payload: the handshake follows.
    send.apply(&mut tail);
    msg.extend(tail);
    write.write_all(&msg).await.context("writing")?;

    // The other side's ENCRYPT(VC) comes after its padding.
    let mut vc = VC;
    recv.apply(&mut vc);
    let at = w.find(&vc, KEY_LEN, MAX_PAD + VC.len()).await? + VC.len();
    let head = w.take(at, 6, &mut recv).await?;
    let select = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    let pad_len = be16(&head[4..]);
    if select != CRYPTO_RC4 {
        bail!("the peer chose {select}, not RC4");
    }
    if pad_len > MAX_PAD {
        bail!("padding too long");
    }
    w.take(at + 6, pad_len, &mut recv).await?;
    let mut pending = w.buf.split_off(at + 6 + pad_len);
    recv.apply(&mut pending);
    Ok((
        Box::new(DmMseRead { inner: read, rc4: Some(recv), pending, at: 0 }),
        Box::new(DmMseWrite { inner: write, rc4: send, scratch: Vec::new() }),
    ))
}

/// A connection taken in: a plain one, if `policy` allows it (the torrent is then named
/// by its handshake: None), or an encrypted one for one of `torrents` (named here).
pub async fn accept(
    mut read: BoxAsyncReadVectored,
    mut write: BoxAsyncWrite,
    policy: DmEncryption,
    torrents: impl FnOnce() -> Vec<Id20>,
) -> anyhow::Result<(BoxAsyncReadVectored, BoxAsyncWrite, Option<Id20>)> {
    let mut w = Wire { r: &mut read, buf: Vec::new() };
    w.fill(PROTOCOL.len()).await?;
    if w.buf.starts_with(PROTOCOL) {
        if policy == DmEncryption::Require {
            bail!("a peer that doesn't encrypt");
        }
        let pending = std::mem::take(&mut w.buf);
        return Ok((Box::new(DmMseRead { inner: read, rc4: None, pending, at: 0 }), write, None));
    }
    if policy == DmEncryption::Off {
        bail!("not a BitTorrent handshake");
    }

    w.fill(KEY_LEN).await?;
    let dh = Dh::new();
    let s = dh.shared(&w.buf[..KEY_LEN])?;
    let mut hello = dh.public.to_vec();
    hello.extend(random_pad());
    write.write_all(&hello).await.context("writing")?;

    let at = w.find(&sha1(&[b"req1", &s]), KEY_LEN, MAX_PAD + 20).await? + 20;
    w.fill(at + 20).await?;
    let mark: [u8; 20] = w.buf[at..at + 20].try_into().unwrap();
    let info_hash = torrents()
        .into_iter()
        .find(|h| torrent_mark(h, &s) == mark)
        .context("not a torrent here")?;
    let (mut send, mut recv) = ciphers(&s, &info_hash, false);

    let at = at + 20;
    let head = w.take(at, 8 + 4 + 2, &mut recv).await?;
    if head[..8] != VC {
        bail!("a wrong verification constant");
    }
    let provide = u32::from_be_bytes([head[8], head[9], head[10], head[11]]);
    let pad_len = be16(&head[12..]);
    if pad_len > MAX_PAD {
        bail!("padding too long");
    }
    let at = at + 14;
    w.take(at, pad_len, &mut recv).await?;
    let at = at + pad_len;
    let ia_len = be16(&w.take(at, 2, &mut recv).await?);
    let at = at + 2;
    // The initial payload (the peer's handshake, usually) is always enciphered.
    let mut pending = w.take(at, ia_len, &mut recv).await?;
    let select = if provide & CRYPTO_RC4 != 0 {
        CRYPTO_RC4
    } else if provide & CRYPTO_PLAIN != 0 && policy != DmEncryption::Require {
        CRYPTO_PLAIN
    } else {
        bail!("no way of encrypting in common (offered {provide})");
    };
    let pad = random_pad();
    let mut reply = VC.to_vec();
    reply.extend(select.to_be_bytes());
    reply.extend((pad.len() as u16).to_be_bytes());
    reply.extend(&pad);
    send.apply(&mut reply);
    write.write_all(&reply).await.context("writing")?;

    let mut rest = w.buf.split_off(at + ia_len);
    if select == CRYPTO_PLAIN {
        pending.extend(rest);
        return Ok((Box::new(DmMseRead { inner: read, rc4: None, pending, at: 0 }), write, Some(info_hash)));
    }
    recv.apply(&mut rest);
    pending.extend(rest);
    Ok((
        Box::new(DmMseRead { inner: read, rc4: Some(recv), pending, at: 0 }),
        Box::new(DmMseWrite { inner: write, rc4: send, scratch: Vec::new() }),
        Some(info_hash),
    ))
}

/// Reads what came during the handshake first, then the connection, deciphered.
struct DmMseRead {
    inner: BoxAsyncReadVectored,
    rc4: Option<Rc4>,
    pending: Vec<u8>,
    at: usize,
}

impl DmMseRead {
    fn take_pending(&mut self, out: &mut [u8]) -> usize {
        let n = out.len().min(self.pending.len() - self.at);
        out[..n].copy_from_slice(&self.pending[self.at..self.at + n]);
        self.at += n;
        if self.at == self.pending.len() {
            self.pending = Vec::new();
            self.at = 0;
        }
        n
    }
}

impl AsyncRead for DmMseRead {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if !this.pending.is_empty() {
            let n = this.take_pending(buf.initialize_unfilled());
            buf.advance(n);
            return Poll::Ready(Ok(()));
        }
        let before = buf.filled().len();
        ready!(Pin::new(&mut this.inner).poll_read(cx, buf))?;
        if let Some(r) = &mut this.rc4 {
            r.apply(&mut buf.filled_mut()[before..]);
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncReadVectored for DmMseRead {
    fn poll_read_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        vec: &mut [IoSliceMut<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if !this.pending.is_empty() {
            let mut n = 0;
            for s in vec.iter_mut() {
                if this.pending.is_empty() {
                    break;
                }
                n += this.take_pending(s);
            }
            return Poll::Ready(Ok(n));
        }
        let n = ready!(Pin::new(&mut this.inner).poll_read_vectored(cx, vec))?;
        if let Some(r) = &mut this.rc4 {
            let mut left = n;
            for s in vec.iter_mut() {
                if left == 0 {
                    break;
                }
                let k = left.min(s.len());
                r.apply(&mut s[..k]);
                left -= k;
            }
        }
        Poll::Ready(Ok(n))
    }
}

/// Writes enciphered. The key stream moves on only by what the connection took, so a
/// write cut short or put off loses nothing.
struct DmMseWrite {
    inner: BoxAsyncWrite,
    rc4: Rc4,
    scratch: Vec<u8>,
}

impl AsyncWrite for DmMseWrite {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, data: &[u8]) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let data = &data[..data.len().min(64 << 10)];
        let mut next = this.rc4.clone();
        this.scratch.clear();
        this.scratch.extend_from_slice(data);
        next.apply(&mut this.scratch);
        let n = ready!(Pin::new(&mut this.inner).poll_write(cx, &this.scratch))?;
        if n == data.len() {
            this.rc4 = next;
        } else {
            this.rc4.apply(&mut this.scratch[..n]);
        }
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}
