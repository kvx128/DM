# Multi-Network Download Manager — Plan

Working name: **DM**. Goal: download one file over *every* usable network at the same time (Ethernet, Wi-Fi, cellular/tethering, Bluetooth PAN, USB tethering, VPNs) to get the highest throughput and the lowest time-to-first-byte. Targets: Windows, macOS, Linux, Android, iOS, and browser extensions.

Defaults chosen below (Rust core, Tauri desktop UI) can be changed; they are recommendations, not commitments.

---

## 1. Ground truth: what "all networks" can mean

| Link | Usable? | Notes |
|---|---|---|
| Ethernet | Yes | Usually the best link. |
| Wi-Fi (incl. a 2nd USB Wi-Fi adapter) | Yes | Two Wi-Fi adapters on two different networks also work. |
| Cellular (phone) / USB or hotspot tethering | Yes | Metered; needs user consent and data caps. |
| Bluetooth | **Only as an IP interface** (Bluetooth PAN / BT tethering) | Real-world speed is about 1–2 Mbit/s, so it adds little bandwidth. Supported for completeness; no raw-Bluetooth transport. |
| VPN / virtual adapters | Optional | Off by default (traffic would go out a physical link we already use). |

**Key rule:** aggregation only helps when the interfaces reach the internet through *different* upstream links. Two adapters on the same router share one WAN pipe. The app should detect this (same public IP / same gateway) and tell the user.

**Browser extensions cannot choose a network.** No browser API lets an extension bind a request to an interface. The extension's job is to capture a download (URL, cookies, headers, referer) and hand it to the native app. The native app does the actual downloading.

---

## 2. How the engine downloads faster

### 2.1 Segmented, multi-interface HTTP
1. **Probe:** send `HEAD` (or `GET` with `Range: bytes=0-0`) on the fastest-to-respond interface. Read size, `Accept-Ranges`, `ETag`, `Last-Modified`.
2. **Start immediately:** the first interface begins streaming from byte 0 at once (low time-to-first-byte). It does not wait for planning.
3. **Split into many small chunks** (e.g. 1–8 MiB, adaptive), not one big block per interface.
4. **Work stealing:** every interface keeps N connections open. When a connection finishes a chunk, it takes the next one. Fast links naturally take more work; slow links take less.
5. **Per-interface speed tracking:** keep a moving average of throughput and RTT per interface. Use it to decide connection count and chunk size per link, and to drop a link that is slower than its cost.
6. **Endgame:** when few chunks remain, the slow link's in-progress chunk is also requested on a fast link. The first one to finish wins and the other is cancelled. This stops the slowest link from delaying completion.
7. **Safe stitching:** every range request after the first uses `If-Range: <ETag or Last-Modified>`. If a server or a different CDN edge returns a different version, abort that piece and restart rather than writing a corrupt file. Verify checksums when available (e.g. from a hash in the page or a `.sha256` file, or `Digest`/`Repr-Digest` headers).

### 2.2 Per-interface networking
- **DNS per interface:** resolve the host *through each interface's own DNS servers*. Different networks may map to different CDN edges, which is good for speed.
- **Connection reuse:** keep-alive, HTTP/2 multiplexing, and HTTP/3 (QUIC) where the server supports it. QUIC helps on lossy cellular links.
- **TLS:** session resumption so that new connections on the same interface are cheaper.
- **Fallbacks:**
  - Server has no range support → single connection on the best interface.
  - Signed or IP-locked URLs (some CDNs, file hosts) return 403/401 when requested from a second source IP → detect it and fall back to one interface for that download.
  - An interface goes down mid-download → its chunks return to the queue, nothing is lost.

### 2.3 Disk I/O
- Pre-allocate the file (sparse or full) to avoid fragmentation.
- Write chunks at their offsets with positional writes; no reassembly step.
- Keep a small resume journal (which ranges are done, ETag) so downloads survive crashes and restarts.

### 2.4 BitTorrent (core feature)
Torrents suit multi-network downloading well: a torrent already downloads pieces from many peers in parallel, so each peer connection can simply be pinned to a different network.

- **Inputs:** `.torrent` files, magnet links, and the browser extension catching both.
- **Multi-network:**
  - Every peer connection (TCP and uTP) is pinned to one network with the same InterfaceBinder used for HTTP.
  - New peers go to whichever network currently has spare capacity, based on measured speed per network.
  - The app listens for incoming peers on each network, and announces to trackers and DHT separately per network. Each network has its own public IP, so peers can reach us on all of them.
- **Uploading (seeding):** BitTorrent needs upload to get good download speed. Upload runs only on unmetered networks by default (never on mobile data), with ratio and speed limits.
- **Standard features:** DHT, PEX, local peer discovery, trackers (HTTP/UDP), uTP, protocol encryption, UPnP/PCP/NAT-PMP port mapping per network, BitTorrent v1 + v2 hashes.
- **User features:** choose files within a torrent, sequential download (play video while downloading), file priorities, pause/resume, seeding rules, watch folder, RSS auto-download (later).
- **Mixed sources:** many torrents list HTTP mirrors ("web seeds"). Those go through the HTTP engine, so a torrent can pull from peers and HTTP servers at once.
- **Engine choice (to decide in a spike):**
  - **librqbit** (Rust, Apache-2.0): fits the Rust core, but needs patching to pin each peer connection to a network. Recommended.
  - **libtorrent-rasterbar** (C++, used by qBittorrent): the most mature, and already has `outgoing_interfaces`/`listen_interfaces` settings, but adds a C++ dependency on every platform.

### 2.5 Download-manager features (IDM / JDownloader style)
- Link grabber: paste or copy many links at once, the app finds downloadable files and groups them.
- Video/media detection in the browser extension (HLS/DASH streams and direct media files).
- Queues, scheduler, speed limits, auto-retry, categories by file type, checksum verification.

### 2.6 Other protocols (later)
- FTP/SFTP ranged downloads, HLS/DASH segment lists. These come after HTTP(S) and BitTorrent are solid.

---

## 3. Architecture

```
┌───────────── UIs ─────────────┐   ┌──── Browser extensions ────┐
│ Desktop (Tauri)               │   │ Chrome/Edge/Brave/Opera,   │
│ Android (Kotlin/Compose)      │   │ Firefox, Safari            │
│ iOS (SwiftUI)                 │   │ capture → Native Messaging │
└──────────────┬────────────────┘   └─────────────┬──────────────┘
               │ FFI (UniFFI) / IPC               │ JSON over stdio
┌──────────────▼──────────────────────────────────▼──────────────┐
│                       dm-core (Rust, tokio)                     │
│  scheduler · chunk queue · speed tracker · resume journal       │
│  HTTP/1.1, HTTP/2 (hyper), HTTP/3 (quinn/h3) · rustls · DNS     │
│  BitTorrent (peers, DHT, trackers, uTP) · web seeds via HTTP    │
│  ┌────────────────── InterfaceBinder trait ──────────────────┐  │
│  │ list_interfaces() · watch_changes() · bind_socket(iface)  │  │
│  │ resolve_dns(iface, host) · is_metered(iface)              │  │
│  └──┬──────────┬──────────┬──────────┬──────────┬────────────┘  │
└─────┼──────────┼──────────┼──────────┼──────────┼───────────────┘
   Windows     Linux      macOS     Android      iOS
```

- **dm-core (Rust):** one shared engine for all platforms. Fast, memory-safe, no garbage-collector pauses, compiles to every target.
- **Bindings:** UniFFI generates Kotlin and Swift bindings. Desktop uses Tauri (Rust backend, web UI); a CLI (`dm`) comes first and stays useful for scripting.
- **InterfaceBinder:** the only part that differs per OS. Everything else is shared.
- **Desktop app runs a local service** (tray app) that the extension's native-messaging host talks to.

---

## 4. Platform details

These are the expected mechanisms. Each one gets confirmed in a short spike before building on it.

### Windows (first, since it's your machine)
- Enumerate adapters with `GetAdaptersAddresses`; watch changes with `NotifyIpInterfaceChange`.
- Bind each socket to the adapter's source IP before connecting. **To confirm:** Windows uses the route table and interface metric, so binding to a source IP may not force the packet out that adapter when another adapter has the default route. Check whether binding alone works, or whether per-interface routes / `IP_UNICASTIF` socket option is needed.
- Per-interface DNS: query the adapter's DNS servers directly (own resolver, e.g. hickory-dns) rather than the system resolver.

### Linux
- Enumerate with netlink; watch changes the same way.
- `SO_BINDTODEVICE` (needs `CAP_NET_RAW` on older kernels; **confirm** current requirement) or bind to source IP plus policy routing.
- NetworkManager D-Bus for metered flags.

### macOS
- `IP_BOUND_IF` / `IPV6_BOUND_IF` socket options to pin a socket to an interface. Or Network.framework `requiredInterface`.
- `NWPathMonitor` for changes and "expensive" (metered) flags.

### Android
- By default Android drops cellular when Wi-Fi is connected. The app must call `ConnectivityManager.requestNetwork()` for `TRANSPORT_CELLULAR` to keep it up, then `Network.bindSocket()` per socket (fd passed into Rust).
- Needs `CHANGE_NETWORK_STATE` permission and a **foreground service** (with notification) for long downloads.
- Per-network DNS via `Network.getAllByName()` or the network's DNS servers.
- Respect metered networks and data-saver settings.

### iOS (last, most limited)
- Background `URLSession` downloads cannot choose interfaces, and custom sockets get suspended in the background.
- Plan: **foreground multi-network** downloads using Network.framework `NWConnection` with `requiredInterfaceType` (Wi-Fi + cellular), handing off to a single-interface background `URLSession` when the app is backgrounded.
- MPTCP (`multipathServiceType`) is available, but only helps if the server supports MPTCP — rare. Optional.
- App Store review: be explicit about cellular data use.

### Browser extensions
- **Chromium (Chrome, Edge, Brave, Opera, Vivaldi):** Manifest V3. Use `chrome.downloads.onDeterminingFilename` / `onCreated` to intercept, cancel the browser download, and send URL + cookies + headers + referer to the native host via `chrome.runtime.connectNative`.
- **Firefox:** WebExtensions, same approach (`browser.downloads`, native messaging).
- **Safari (macOS/iOS):** Safari Web Extension packaged inside the native app; messages go to the containing app.
- Context-menu "Download with DM", link sniffing for video/media pages, and a per-site on/off switch.
- Security: the native host only accepts messages from our extension IDs; cookies are only passed for the download's own domain.

---

## 5. Build order and milestones

| # | Milestone | Done when |
|---|---|---|
| 0 | **Spike: Windows interface binding** | A tiny Rust program downloads the same URL over Ethernet and Wi-Fi separately, and a packet capture / adapter counters prove traffic went out the chosen adapter. |
| 1 | **dm-core + Windows CLI** | `dm get <url>` downloads using chunking, work stealing, endgame, If-Range, resume. Multi-interface on Windows. |
| 2 | **Benchmark proves the benefit** | On two real links, aggregate throughput ≥ ~85% of the sum of the individual links for large files; no regression for small files vs. a single connection. |
| 3 | **Desktop app (Windows)** | Tauri tray app: queue, pause/resume, per-interface live speed, per-interface on/off, data caps, scheduler. |
| 4 | **BitTorrent** | Spike picks librqbit vs libtorrent. Then magnet/.torrent downloads with peers spread across networks, seeding on unmetered networks only, file selection, sequential mode. Shown in the desktop app. |
| 5 | **Android** | Kotlin UI + foreground service + Wi-Fi + cellular aggregation with consent. HTTP and torrents. |
| 6 | **Browser extensions + native host** | Chromium and Firefox capture downloads, magnet links and .torrent files into the desktop app (Windows first). |
| 7 | **macOS and Linux** | InterfaceBinder implementations, packaging (dmg/notarized, deb/rpm/AppImage/Flatpak). |
| 8 | **iOS + Safari extension** | Foreground aggregation, background handoff. Torrents only if App Store rules allow (see Risks). |
| 9 | **Extra protocols** | HLS/DASH, FTP/SFTP, RSS torrent auto-download. |

---

## 6. Testing and benchmarking

- **Local test server** with range support, no-range mode, changing ETag mid-download, IP-locked URLs, slow and flaky responses.
- **Network shaping:** simulate links with different bandwidth, latency, and loss (Linux `tc netem` in VMs or containers with several virtual interfaces; clumsy on Windows).
- **Scenarios:** one interface drops mid-download; an interface appears mid-download; one link 10× slower than the other; server rate-limits per connection; tiny files (ensure no overhead).
- **Metrics:** time-to-first-byte, total time, aggregate throughput vs. sum of links, CPU and memory usage, number of wasted (duplicated) bytes in endgame.
- **Correctness:** checksum every test download; fuzz the resume journal (kill the process at random points).
- **CI:** Rust unit and integration tests on Windows/macOS/Linux; Android emulator tests; extension tests with Playwright.

---

## 7. Risks

| Risk | Mitigation |
|---|---|
| OS routing ignores source-IP binding (esp. Windows) | Milestone 0 spike settles this first; fallbacks: `IP_UNICASTIF`, per-interface routes. |
| Interfaces share one upstream (no real gain) | Detect same public IP / gateway; warn and use one link. |
| Servers limit connections or block IP changes | Per-host connection limits, 403/401 detection → single-interface fallback. |
| Cellular data cost | Off by default; consent, per-download and monthly caps, metered detection. |
| iOS background limits | Scope iOS to foreground aggregation; single-link background. |
| Browser extension policy changes (MV3) | Keep the extension thin; all logic in the native app. |
| Bluetooth expectations | Be clear in the UI: Bluetooth only via PAN/tethering, low speed. |
| Apple App Store has historically rejected BitTorrent clients | Verify current rules before building; fall back to iOS without torrents, or EU alternative app stores. Google Play allows torrent clients. |
| Torrent uploads use mobile data or get blocked by some networks | Seeding off on metered networks; per-network torrent on/off switch. |

---

## 8. Tech stack summary

- **Core:** Rust, tokio, hyper (HTTP/1.1, HTTP/2), quinn + h3 (HTTP/3), rustls, hickory-dns, socket2 for socket options.
- **BitTorrent:** librqbit (patched for per-network peer connections), or libtorrent-rasterbar if the spike favours it.
- **Bindings:** UniFFI (Kotlin, Swift).
- **Desktop UI:** Tauri 2 (Windows, macOS, Linux).
- **Android:** Kotlin, Jetpack Compose, foreground service.
- **iOS/macOS native bits:** Swift, Network.framework.
- **Extensions:** TypeScript, one shared codebase built for Chromium MV3, Firefox, Safari.

## 9. Milestone 0 results (2026-12-01, Windows 11, `scripts/dev/bind-test.ps1`)

Tested with .NET sockets from PowerShell (no Rust toolchain installed yet). Same Winsock calls Rust's `socket2` will make.

| Test | Result |
|---|---|
| Wi-Fi, bind to source IP | Connected from 10.87.103.158, reached internet. PASS |
| Wi-Fi, `IP_UNICAST_IF` = ifIndex 4 (socket unbound) | Connected from 10.87.103.158, reached internet. PASS |
| VirtualBox host-only (no internet), bind to source IP | Failed with "unreachable network". No leak out through Wi-Fi. PASS |
| VirtualBox host-only, `IP_UNICAST_IF` | Failed with "unreachable network". No leak. PASS |
| 20 MB download pinned to Wi-Fi | 6.6 Mbit/s, time to first byte 564 ms |

**Conclusions so far**
- Windows does **not** silently send a pinned socket out a different adapter (strong-host behaviour). Both mechanisms are usable; use **both** (bind source IP + `IP_UNICAST_IF`) in dm-core.
- An adapter needs its own default gateway to be usable. Adapters without one fail fast; the app should list them as "no internet" rather than try them.

**Not yet proven:** traffic split across **two** internet-connected adapters at once. Only Wi-Fi was online (Ethernet unplugged, Bluetooth PAN not connected). The adapter-counter check was inconclusive for the same reason: Wi-Fi's counter also counts all other background traffic. To finish Milestone 0, connect a second internet link (Ethernet cable, or phone via USB tethering) and re-run:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\spikes\bind-test.ps1
```

With two links the counter check becomes meaningful: the adapter that was *not* pinned should barely move.

## 10. Milestone 1 status (2026-12-01): code-complete; multi-network speed-up shown on real networks (section 11)

Code: `crates/dm-core` (engine library), `crates/dm-cli` (the `dm` command). Build with `cargo build --release`, binary at `target/release/dm.exe`.

```powershell
.\target\release\dm.exe ifaces
```
```powershell
.\target\release\dm.exe get https://proof.ovh.net/files/10Mb.dat
```

**Implemented**
- Network discovery (`dm ifaces`): usable = up + IPv4 + own gateway; others listed with the reason.
- One HTTP client per network, every connection bound to that network's source IP. DNS answers are filtered to the network's IP family, so an IPv4-pinned client can't escape over IPv6.
- Probe race: all networks request `bytes=X-` (rest of the file) at once; the winner keeps streaming it, so there's no wasted round trip.
- **One request per run of chunks, not per chunk** (fixes the idle round trip between chunks): a worker claims a fair share of the pending chunks and fetches them with a single range request. An idle worker steals the back half of the longest run another worker has reserved; that worker stops (closes its connection) when it reaches the stolen part. N connections per network (`-c`, default 4); chunk size `--chunk-size` (default 4 MiB; 1 MiB since "Shorter wait at the end" in section 11) is now only the bookkeeping/resume unit.
- Endgame duplication, limited to chunks in flight ≥ 0.5 s whose current copy needs ≥ 1 s more (an early version duplicated instantly and wasted bandwidth).
- `If-Range` on every range request; a changed file restarts the download once, never mixes versions.
- Resume journal (`<file>.dm.json` beside `<file>.dmpart`), saved every 0.5 s and on exit. Ctrl-C then the same command resumes.
- No-range servers: single stream on the fastest network.
- A network the server refuses (401/403/404/410/451, e.g. IP-locked links) is dropped; transient errors retry with back-off, then drop the network.
- `--sha256` verification; positional writes into a preallocated file.

**Tests** (`cargo test --workspace`: 12 engine tests + 1 CLI test, 0 failures in 25 repeated runs). Added since: empty file, refusing to overwrite (and `overwrite` replacing), a file appearing at the destination mid-download is kept (the download stays in `.dmpart`), CLI `name (1).ext` naming. Earlier ones: multi-network ranged download, small file served by the probe alone, no-range fallback, resume after server failure, file changing mid-download, checksum pass/fail, 404 reporting, **one request total for a single connection** (and fewer requests than chunks with 6 connections), **fast + slow network** (127.0.0.1 vs a throttled 127.0.0.2: finishes in under 3 s where the slow one alone needs ~8 s, fast network carries > 75%).

**Real-network benchmark** (Wi-Fi only, ~10 Mbit/s, RTT ~350 ms, 10 MiB file from proof.ovh.net):

| Tool | Time | First byte |
|---|---|---|
| curl, 1 connection | 7.0 s | 1.0–1.4 s |
| dm -c 1 --chunk-size 16M | 6.7–7.5 s | 1.3–1.4 s |
| dm -c 4 (default) | 6.9–7.6 s | 0.9 s |

All outputs had identical SHA-256 to curl's. On one network dm matches curl: one connection already fills this Wi-Fi, so the speed-up has to come from adding a second network.

Small chunks used to be measurably slower: `dm -c 1 --chunk-size 1M` took 11.7 s (curl 8.1 s in the same round), about 10 chunks × ~350 ms of idle round trips. `-c 8` took 26 s once, then 8.5 s and 10.6 s on re-runs, so that run was a one-off.

**After the one-request-per-run fix** (same file, two interleaved rounds, all hashes match curl's):

| Tool | Round 1 | Round 2 |
|---|---|---|
| curl | 11.4 s | 6.0 s |
| dm -c 1 --chunk-size 1M | **6.8 s** (was 11.7 s) | **6.6 s** |
| dm -c 4 --chunk-size 1M | 9.4 s | 8.0 s |
| dm -c 4 (default) | 8.0 s | 7.2 s |
| dm -c 8 | 8.3 s | 7.7 s |

On this single, already-full link, extra connections cost a little (more TLS handshakes, plus bytes in flight thrown away when a stolen run cuts a connection). They pay off when the server limits speed per connection, or when there are several networks.

**Known gaps / next improvements**
- Not yet measured with two internet networks (needs a second link connected).
- ~~Each new range request costs one idle round trip~~ Fixed: one request per run of chunks.
- Cutting a connection when its run is stolen throws away the bytes already in flight (about one TCP window: bandwidth × round-trip time). Could be reduced by only stealing from runs long enough to be worth it, or by preferring to steal from slower networks.
- Pick connections per network adaptively (start with 1–2, add more only while throughput still rises), since extra connections cost a little on a single full link.
- Per-network DNS servers, `IP_UNICAST_IF` in addition to source-IP binding, HTTP/3, Content-Disposition file names: not done yet.
- ~~Small bugs~~ Fixed: zero-byte files (the probe's 416 now falls back to a plain GET); existing files are never overwritten (the engine refuses with `Error::Exists` unless `overwrite` is set, checked before downloading and again before the final rename; the CLI saves as `name (1).ext` like a browser, `--overwrite` to replace); a journal with every chunk done no longer re-fetches chunk 0; on resume the probe asks only for the first missing run instead of the rest of the file.

## 11. Two real networks (2026-12-01): Wi-Fi + Android USB tethering

Setup: Wi-Fi from one device, an Android phone on USB tethering (shows up as "Remote NDIS based Internet Sharing Device", adapter "Ethernet 2"). The first connection attempt failed at the USB level ("Device Descriptor Request Failed", code 43); reconnecting fixed it.

**Pinning proven (Milestone 0 complete).** `scripts/dev/bind-test.ps1`: each network reached the internet from its own public IP (Wi-Fi 110.227.x, phone 152.56.x), and each adapter's byte counter rose by 102–104% of its own download only. Phone 112 Mbit/s, Wi-Fi 25 Mbit/s on Cloudflare.

**Public test mirrors rate-limit per IP.** proof.ovh.net and sin-speed.hetzner.com both answered HTTP 429 to dm's 4-connection bursts; OVH then blocked our addresses outright for a while. Hetzner allows ~1 request at a time per IP (1 → 206; 2 parallel → 206+429; 4 → all 429) and sends no Retry-After. The old engine treated 429 as a broken network and dropped it, failing the download.

**Fix: adaptive connections + back-off.**
- Each network starts with 1 connection; another is added every second (`ramp_interval`) while the previous one raised that network's speed by ≥ 10%, up to `-c`.
- 429/503 = "slow down", not failure: that network sheds a connection, stops growing, and waits (`Retry-After` if given, else exponential back-off up to 30 s). Only 10 consecutive refusals with no progress drop the network. A first request refused on every network is retried up to 4 times.
- Ordinary network errors also shed a connection before counting toward dropping the network.
- New test: server allowing 1 request per client IP (like Hetzner) — download completes, no network dropped, each settles on 1 connection. 14 tests, 0 failures in 25 repeated runs.

**Benchmark after the fix** (100 MB from sin-speed.hetzner.com, all three files identical SHA-256):

| Networks | Time | Average | Notes |
|---|---|---|---|
| Wi-Fi only | 41.4 s | 20.3 Mbit/s | 2 connections, rate-limited |
| Phone only | 6.0 s | 138.9 Mbit/s | peaked at 205 Mbit/s |
| Both | 6.8 s | 122.9 Mbit/s | 85% phone / 15% Wi-Fi; 147–174 Mbit/s mid-download |

Combining works mechanically — mid-download the two together ran at 147–174 Mbit/s with Wi-Fi steadily adding ~20 Mbit/s — but this pair can't show a clear end-to-end gain from one run: Wi-Fi is only ~13% of the combined capacity, while the phone's own speed swung between 94 and 205 Mbit/s from one half-second to the next (and was lower during the "both" run). Proving the gain needs several alternating runs (≈ 100 MB of mobile data each) or two networks of more similar speed.

Mobile data used by these tests: roughly 400 MB.

### Alternating benchmark: combining was slower (real problem, not noise)

Three alternating pairs, 100 MB from sin-speed.hetzner.com, all hashes correct:

| Run | Phone only | Both |
|---|---|---|
| 1–2 | 5.7 s (146.5 Mbit/s, 2 conn) | 11.0 s (76.5 Mbit/s) |
| 3–4 | 8.4 s (100.4, 1 conn) | 17.9 s (46.8) |
| 5–6 | 9.0 s (93.2, 1 conn) | 19.0 s (44.2) |

In the combined runs Wi-Fi carried 15–38% of the file (its speed share is ~13%), and the phone was stuck on 1 connection. The progress timeline of run 3 shows the phone falling to near zero for ~8 s mid-download while Wi-Fi crawled on. Diagnosis:
1. **Slow network took the fast one's work.** An idle Wi-Fi worker took the back *half* of the phone's run, at the start before any speeds were known — then the phone, finished with its half, had to wait for Wi-Fi or win it back.
2. **Each takeover cuts the victim's connection**; with a one-connection-per-IP server the victim's next request gets 429 while the closed connection is still counted, and the old back-off (1 s, 2 s, 4 s …) left the phone idle.
3. **One 429 pinned a network at fewer connections for the rest of the download** (phone: 2 connections ≈ 140 Mbit/s, 1 connection ≈ 95 Mbit/s).

Fixes (all 14 tests pass, 12/12 repeated runs):
- **Speed-proportional takeover:** an idle worker takes the end of the run that will finish last, sized `t/(t+v)` of it (t, v = per-connection speeds of thief and owner) so both finish together. With no speed measured yet it takes a single chunk, not half.
- **First 429 back-off is 250 ms** (then doubling, max 30 s), since the usual cause is our own just-closed connection.
- **A 429 pauses adding connections for 10 s** instead of forever; then ramping is retried.
- New test `slow_second_network_never_slows_download` (8× slower second network, 1 request per IP, server counts cut connections for 300 ms). Honest caveat: on loopback it passes with the old behaviour too, so it guards the behaviour but did not reproduce the real slowdown — only a real re-run can confirm the fix.

### Re-run after the fixes: better, not solved

| Pair | Phone only | Both |
|---|---|---|
| Before fixes | 5.7 / 8.4 / 9.0 s | 11.0 / 17.9 / 19.0 s |
| After fixes | 5.8 / 8.3 / 6.5 s | 7.8 / 7.4 / **15.4** s |

Wi-Fi's share dropped to 9–15% in the good runs (matching its speed share), but run 6 repeated the stall: the phone received nothing for ~8 s, matching the back-off sequence 0.25+0.5+1+2+4 s — every retry was refused.

**The mirror limits requests, not connections.** 1-byte probes from the phone's address: 8 back-to-back requests succeed, then all 429; reusing one keep-alive connection doesn't help; spaced 1 s apart, only every other request succeeds. A token bucket (~8 burst, ~1 per 2 s refill), and refused requests apparently count too — so quick retries kept the quota empty. (Back-to-back benchmark runs also start with a partly drained quota.)

Fix: on 429 without `Retry-After`, back off from 2 s (doubling, max 30 s) and stop adding connections on that network for the rest of the download (each one costs requests). 503 and network errors keep the 10 s pause-then-retry.

**Speed-test mirrors with strict per-address request limits are a poor benchmark** for a multi-connection downloader; typical large downloads come from CDNs. `cdn.kernel.org` (Fastly): range support, 12 back-to-back requests all 206, and each network is served by a different CDN edge (Wi-Fi: Mumbai `BOM`, phone: `QAF`) — per-network DNS doing its job. 140 MB test file: `linux-6.6.tar.xz`.

### kernel.org benchmark: combining beats phone alone

Two alternating pairs (phone, both, both, phone), 140 MB `linux-6.6.tar.xz` from `cdn.kernel.org`, current engine. All four files had the same SHA-256 (`D926A06C63DD…`); no 429s or errors.

| Run | Networks | Time | Average | Split | Connections |
|---|---|---|---|---|---|
| 1 | Phone only | 16.7 s | 67.1 Mbit/s | — | 2 |
| 2 | Both | **6.1 s** | 182.5 Mbit/s | phone 93% / Wi-Fi 7% | 3 + 4 |
| 3 | Both | **8.3 s** | 134.2 Mbit/s | phone 87% / Wi-Fi 13% | 2 + 4 |
| 4 | Phone only | 9.4 s | 119.6 Mbit/s | — | 2 |

(Wi-Fi alone, same file, earlier today: 47.1 s, 23.8 Mbit/s.)

- **Both runs were faster than every phone-only run**, including the better one (run 4). Run 1 is partly a cold start: its first byte took 1.5 s against 0.17 s in the others, and it opened at 17 Mbit/s.
- **The size of the gain is mostly phone noise, not Wi-Fi.** Wi-Fi carried 7–13% at 13–22 Mbit/s, which is its full capacity, so it adds at most ~15% on top of the phone. The phone's own speed swung from 66 to 236 Mbit/s within runs. What this proves is the target from section 16: combining no longer slows the fast network down, and the slow one contributes what it has.
- **Wasted bytes ≈ 4%.** The networks together received 139.2 and 139.0 MiB for a 133.6 MiB file: endgame duplicates and cut-off stolen runs.
- **Phone-only settled at 2 connections**, while in run 2 the same phone ramped to 3 and peaked at 236 Mbit/s. On a network whose speed jumps around, the "+10% or stop" ramp test can stop early by chance.
- **Resuming across CDN edges is safe.** kernel.org sends no ETag, so dm validates with `Last-Modified`, and both edges serving us (Wi-Fi: `BOM`, phone: `KTU` this time) report the same `Last-Modified` and length. No download restarted.

Mobile data used in total so far: roughly 2 GB (this benchmark ≈ 545 MB).

### Less waste, better hand-offs between networks

The networks already share one scheduler (one chunk map, each other's speeds). What was clumsy was *how* work changed hands. Four changes:

**1. No more cut connections in normal operation.**
- **Requests sized to speed.** A request covers about 2 s of work at its connection's measured speed (8 s on a rate-limited server, to use fewer requests). Near the end it shrinks to its speed-proportional share of what's left, so all networks run out together. Before, a request covered a "fair share" of the whole file, and other networks took the end of it away, which meant cutting the connection and losing the bytes already in flight.
- **Next request sent ahead.** When the bytes left in the current request would take about as long as getting response headers (1.5 × measured, plus 50 ms), the worker sends its next request. The next body starts arriving as the current one ends, with no idle round trip. Exception: a server that refuses the overlapping request (429) has its network marked rate-limited, and dm stops sending ahead on it.
- **First requests are not cancelled.** Every network's first request asks for a *different* chunk (0, 1, 2, …). The first answer sets the file size, and each other answer becomes that network's first work. Before, all networks asked for the same range and the losers were cancelled. That wasted their bytes in flight, and with servers that count open connections it got the next request refused. That was the cause of the 2 s stalls in the slow-network test.
- **Slow networks step aside at the end.** A network at least 2× slower per connection stops taking new chunks once the faster networks will finish *everything* left before it could finish one chunk.
- **Taking over a running request** (which cuts it) is now a last resort: only when that request is ≥ 3 s behind, e.g. a network that slowed down or stalled.

**2. Duplicates only when they clearly help, and only the missing part.**
- An idle network duplicates a chunk only if it would get the missing part in at most half the time the current copy needs (`ENDGAME_MAX_RATIO`).
- It then asks only for the bytes not yet written, not the whole chunk. A network whose own speed isn't known yet only rescues chunks that have stalled outright (no byte for 2 s).
- Pace estimates count bytes *received*, not just written. Before, a chunk whose bytes were still buffered looked stalled and got duplicated.
- **Stalls no longer hold up the end.** Once every chunk is done, `download()` returns at once. Before, it waited for workers stuck on a stalled connection, up to the 30 s read timeout.
- **Silent networks are rescued.** A request that gets no response headers for 2 s (or 3× that network's usual header time) has its chunks taken over by an idle worker once nothing else is pending. Examples: a phone that lost signal, or a black-holed route. Without this, those chunks waited for the 10 s connect or 30 s read timeout.
- On a server without range support, the other networks' first requests are cancelled before the single stream starts, rather than staying open for the whole download.
- An idle network's measured speed is kept rather than decayed toward 0. Otherwise a fast network that had just finished its share looked slow, exactly when it should rescue or claim the tail.

**3. Remembered speeds (option `Options::link_hints`, CLI `--remember-speeds`).**
- A hinted network starts with the connection count it settled on last time, and with its speed, so work is split sensibly from the first request.
- The CLI saves each network's average speed and connections after every download made with the flag, in `%LOCALAPPDATA%\dm\link-speeds.tsv` (or `~/.cache/dm/`), keyed by network name. Measurements replace the hint within a second or two.
- Off by default.

**4. Steady ramping (option `Options::ramp_mode = RampMode::Steady`, CLI `--steady-ramp`).**
- Judges each added connection by the average speed over 2 × `ramp_interval`, and stops only after two windows in a row without a 10% gain.
- Off by default (`Quick` = the old behaviour).

**Tests:** 19 integration, 4 engine unit and 2 CLI tests; the integration tests passed 25/25 in repeated runs. New:
- `healthy_networks_waste_almost_nothing`: two networks 4× apart; at most 1 response cut and ≤ 1 chunk of extra bytes.
- `stalled_network_is_rescued_without_waiting`: a network whose body stalls for 20 s; the download finishes in < 5 s.
- `silent_network_is_rescued_without_waiting`: a network that sends no response headers for 20 s; the download finishes in ~2 s (it took the full 20 s before the fix).
- `speed_hints_set_starting_connections` and `steady_ramp_downloads`.
- Ramp unit tests: one noisy window stops Quick but not Steady.

**Wi-Fi-only check, old engine against new**, alternating, same 140 MB kernel.org file, Wi-Fi slower today than this morning:

| Run | Engine | Time | Average |
|---|---|---|---|
| 1 | old (66bf981) | 76.7 s | 14.6 Mbit/s |
| 2 | new | 67.9 s | 16.5 Mbit/s |
| 3 | new | 64.5 s | 17.4 Mbit/s |
| 4 | old | 82.9 s | 13.5 Mbit/s |

The new engine was faster in both pairs. That's 2 runs each on one drifting network, so it's no precise figure. All four hashes matched, and the new engine received 0 extra bytes.

**Phone + Wi-Fi with the new engine**, same alternating order (phone, both, both, phone) and file as the earlier kernel.org benchmark. All four hashes matched (`D926A06C63DD…`); no 429s or errors.

| Run | Networks | Time | Average | Split | Connections | Extra bytes |
|---|---|---|---|---|---|---|
| 1 | Phone only | 50.7 s | 22.1 Mbit/s | — | 2 | 0 |
| 2 | Both | **8.4 s** | 133.0 Mbit/s | phone 91% / Wi-Fi 9% | 4 + 3 | 528 KiB (0.4%) |
| 3 | Both | 12.3 s | 91.3 Mbit/s | phone 82% / Wi-Fi 18% | 4 + 2 | 0 |
| 4 | Phone only | **10.1 s** | 111.2 Mbit/s | — | 4 | — |

- **Waste is down from ~4% to 0–0.4%.** That's the clear result: 528 KiB and 0 bytes extra, against 5.4–5.6 MiB per combined run before.
- **Speed: no clear verdict.** Pair 1 favours combining, but run 1 is abnormal: the phone took 3.6 s to the first byte and averaged 22 Mbit/s, so the phone network itself was struggling. In pair 2, combining *lost* by 2.2 s.
- **Why run 3 lost.** Partly the phone: it averaged 75 Mbit/s against 111 Mbit/s in run 4. Partly the engine: the last ~1–1.5 s the phone sat idle while Wi-Fi finished its last 4 MiB chunk. With no duplicate requests in that run, the phone simply waited.
- **The cause of that wait is chunk size.** A 4 MiB chunk takes a Wi-Fi connection (~10 Mbit/s) about 3.4 s, which is longer than the 2 s requests are sized for. The duplicate rule only helps while the slow copy still needs ≥ 1 s (`ENDGAME_MIN_ETA`) and the fast one would be ≥ 2× quicker, so a tail of up to ~1 s, sometimes more, is left. On a ~10 s download, where Wi-Fi adds at most ~12%, that tail can cancel the gain.
- **Phone-only now ramps to 4 connections** (it settled at 2 in both earlier phone-only runs), and the combined runs reached 4 + 2/3.

Mobile data: this benchmark ≈ 520 MB, total so far ≈ 2.5 GB. Not yet measured on real networks: `--remember-speeds` and `--steady-ramp`.

### Shorter wait at the end: 1 MiB chunks

**Reproduced on loopback first** (`fast_network_not_left_waiting_at_the_end`): a fast and a ~1.5× slower network, one connection each, the fast one answering requests after 200 ms like the phone. With chunks that take the slow connection ~2.8 s (the old 4 MiB over real Wi-Fi, scaled), the fast network sat idle for the last 0.8–1.8 s in 8 of 8 runs, with no duplicate requests. That's the same pattern as the real run 3.

**Cause: chunk size, not who takes the chunk.** A trace of the scheduler showed the slow network taking its last chunk at a moment when leaving it to the fast one would have ended *later*: the fast one still had its own chunk to finish. Whoever holds the last chunk decides when the download ends. Estimate errors make that tail grow with the chunk's length on the slow connection; on the real networks the phone sped up from ~70 to ~140 Mbit/s near the end, after Wi-Fi had committed to a 3.4 s chunk. Duplicates can't fill the gap: they only pay off when the helper is clearly faster (≥ 2× after its round trip), and the phone is ~1.5–3.5× faster per connection with a ~200–300 ms round trip.

**Changes:**
- **Default chunk 4 MiB → 1 MiB** (engine and CLI). A chunk takes a 10 Mbit/s Wi-Fi connection ~0.85 s instead of ~3.4 s. Requests still cover ~2 s each (several chunks), so this adds no requests once speeds are measured; only the first request per network (before any speed is known) gets smaller. Resuming a download started with 4 MiB chunks keeps using 4 MiB (the journal stores the size).
- This is not the "last request covers only part of a chunk" idea from the earlier plan: smaller chunks get the same effect without tracking half-chunks.
- **Tried and dropped: a different step-aside rule** (step aside from 1.25× slower instead of 2×, counting only the faster networks' own requests). With 1 MiB chunks, the old and new rules both passed the new test 6/6 and the full suite 3/3, so there was no evidence for it. And measured per-connection speeds swing 3–5× within a second, so at 1.25× nearly equal networks could step aside on noise alone. The 2× rule stays.

**Result on loopback** (scaled to the new 1 MiB): the same test now ends with the fast network idle 0–0.6 s, and every run finished within ~0.1 s of the others (3.5–3.6 s for 3 MiB). The remaining wait is at most about one slow chunk, and the trace showed it occurring only where leaving the chunk to the fast network would have finished no sooner.

**Real networks, one pair with 1 MiB chunks** (combined first, so the cold start counts against it; same file, hashes matched, no errors):

| Run | Networks | Time | Average | Split | Connections | Extra bytes |
|---|---|---|---|---|---|---|
| 1 | Both | 7.3 s | 152.6 Mbit/s | phone 89% / Wi-Fi 11% | 4 + 4 | 179 KiB (0.1%) |
| 2 | Phone only | 7.3 s | 152.6 Mbit/s | — | 4 | — |

- **A tie.** Wi-Fi carried 11%, which should save ~0.8 s, but the combined run lost about that much elsewhere: the phone's first byte took 285 ms against 143 ms, and the phone moved nothing in the first half-second.
- **The end is shorter but not gone.** The last 4 MiB took ~1 s in the combined run against ~0.5 s phone-only. Wi-Fi ramped to 4 connections this time, so each ran at only ~6 Mbit/s, and a 1 MiB chunk took one of them ~1.3 s. How long a chunk takes depends on the speed *per connection*, and more connections on a slow network make each one slower.
- **Waste stayed tiny:** 0.1%.
- One pair can't separate this from the phone's own swings (its speed varied 70–200 Mbit/s within each run). Mobile data: ≈ 265 MB; total so far ≈ 2.8 GB.

## 12. Several servers at once: mirrors (2026-12-02)

`dm get URL -m MIRROR_URL [-m ...]` (engine: `Options::mirrors`). For when a server, not the network, is the limit (a server that caps each connection or each address), as aria2 and IDM do.

**How it works:**
- **Each (network, server) pair is its own source** to the scheduler: own connections, measured speed, ramp, rate-limit handling and request sizing. Two networks × two servers = four sources. Nothing else in the scheduler changed.
- **The URL asked for defines the file** (its size). A mirror that answers the first request sooner waits up to 1 s (`PRIMARY_GRACE`) for that URL's own answer; if the URL is down or missing, the mirrors carry the download alone. If it answers without range support and its size differs from the mirror's, its file is streamed alone over one network. (If it takes longer than 1 s to answer, the first mirror's size is used and a primary of another size is dropped.)
- **Each server keeps its own version tag.** Different servers almost never send the same ETag, so every request carries its own server's in `If-Range`. Sending the primary's to a mirror would get the whole file back and restart the download, which would then fail the same way.
- **A mirror is dropped, on every network, when** its file has a different size, is not found (404/410), it ignores ranges (200 or 416), or it sends a different version tag from the one it started with (a mirror name can be several machines that don't agree). Only the URL asked for changing restarts the download, as before. 401/403 still drop just that network (an address-locked URL).
- **Resume** remembers each server's version in the journal (`validators`, by URL; journals from before still load). On resume, only servers the journal knows race to answer first, with `If-Range`, so whichever wins proves the part file is still good. If that's a mirror, the download resumes from it even with the URL asked for down.
- **`--remember-speeds`** saves each network's total over all its servers; with mirrors, each server starts with its share.

**Limits:**
- **Only the size is compared between servers.** Two different files of the same size would be mixed. Use `--sha256` (the `--mirror` help says so).
- **Servers on one network share its bandwidth**, but connections are added per (network, server): each starts with one, and each adds more only while that raises its own speed. One server's added connection can slow the other's on the same network, so the ramp's view is muddied. Per our measurements the networks, not kernel.org's CDN, are the limit today, so mirrors aren't expected to speed up those runs. The real run below showed exactly that, so a network's servers now share one budget (see "Connection budget per network").

**Tests** (loopback; the mirror sends a different ETag from the primary, which is what catches a wrong `If-Range`): both servers carry a real share; a mirror with a different size, without the file, or without range support is dropped and the download still finishes with the right bytes (the different-size mirror answers first, so the URL asked for defining the file is tested); a primary nobody listens on falls back to the mirror; a primary without ranges still wins over a mirror of another size; a primary whose file changes mid-download restarts it and the mirror still holding the old version is dropped (the result is entirely the new version); a download that failed on both resumes from the mirror alone while the primary keeps answering 500.

**Real servers, Wi-Fi only** (2026-12-02; the phone wasn't connected). File: `alpine-virt-3.24.4-x86_64.iso`, 67 MiB, from `dl-cdn.alpinelinux.org` (Fastly, Mumbai edge) and `mirrors.edge.kernel.org`. All three copies matched Alpine's published SHA-256.

- **The servers really do disagree on version tags.** dl-cdn sends an ETag; kernel.org's mirror sends only Last-Modified. Given dl-cdn's ETag in `If-Range`, kernel.org answers 200 (the whole file); given its own date, 206. Without a tag per server, this download would have restarted and then failed.

| Run | Time | Average | First byte | Split | Connections | Extra bytes |
|---|---|---|---|---|---|---|
| Both servers | 25.9 s | 21.7 Mbit/s | 706 ms | dl-cdn 56% / kernel.org 44% | 4 + 4 | 1.1 MiB (1.6%) |
| dl-cdn alone | 23.0 s | 24.4 Mbit/s | 271 ms | — | 4 | — |
| kernel.org alone | 33.4 s | 16.8 Mbit/s | 806 ms | — | 4 | — |

- **It works on real servers:** both carried a real share, nothing was dropped, and the file was correct.
- **No speed-up here, as expected:** Wi-Fi tops out around 25–30 Mbit/s and dl-cdn alone already fills it. Both together came in ~3 s slower than dl-cdn alone (one pair, within this Wi-Fi's swings).
- **Over-connecting, as predicted:** Wi-Fi ran 8 connections (4 per server) for the same bandwidth that 4 already filled, and 1.6% was fetched twice near the end. Fixed next (below).
- **kernel.org alone had a ~3 s stall at the end** (its last 1 MiB at 3–4 Mbit/s). With both servers the end was shorter. That's where mirrors help even on a slow network: a slow or stalling server can be covered by the other.
- **The first byte came later with mirrors** (706 vs 271 ms), likely from setting up connections to two servers at once.

Data: ≈ 230 MB over Wi-Fi (three runs plus header checks); no mobile data.

### Connection budget per network

A network's servers now share its `--connections` (default 4) instead of each server getting 4. Each server still starts with one connection, so a network with more servers than its budget still uses every server, one connection each. A server adds a connection only while its network has one to spare *and* the last one raised its speed. While the budget is full, a server waits without counting that as "no gain", so it can still grow later. A dropped server gives its connections back. With one server nothing changes.

Remembered speeds (`--remember-speeds`) are split the same way: each server starts with its share of the network's remembered connections, at least one.

Tests: no network ever goes over its budget during a two-server download (the progress reports are checked all the way through; with the budget switched off, each network peaked at 6 connections against a budget of 3). A mirror dropped for having the wrong file frees its connection for the other server (with the dropped server still counted, the other was stuck at one).

**Re-measured on real servers (same file and servers, Wi-Fi only, both copies matched the SHA-256):**

| Run | Time | Average | First byte | Split | Connections | Extra bytes |
|---|---|---|---|---|---|---|
| Both servers, shared budget | 32.6 s | 17.2 Mbit/s | 1338 ms | dl-cdn 61% / kernel.org 39% | 2 + 2 (max 4 seen) | none |
| dl-cdn alone | 25.4 s | 22.1 Mbit/s | 293 ms | — | 4 | — |

- **The budget holds:** never more than 4 connections on Wi-Fi, and nothing was fetched twice (1.6% before).
- **But two servers got slower, not faster** (32.6 vs 25.4 s here; 25.9 vs 23.0 s without the budget). The budget split 2 + 2, and kernel.org's connections are slower than dl-cdn's (3.4 vs 5.3 Mbit/s each here). With only 4 connections, giving 2 to the slower server leaves Wi-Fi unfilled; without the budget, 8 connections filled it. First come, first served is the wrong way to share: a connection should go to whichever server moves more per connection, and move from a slow server to a fast one when the budget is full.
- **The first byte is consistently later with mirrors** (1338 and 706 ms vs 271–293 ms alone). Not explained yet; it needs a timeline of the first requests (client setup, DNS, TLS, and which answer won).
- One pair each; this Wi-Fi swings ±20% between runs. The direction is the same in both pairs, though.

Data: ≈ 140 MB over Wi-Fi; no mobile data.

### Connections follow the faster server

When a network's budget is full, every ~2 s (2 × `ramp_interval`) one connection moves from its slowest server to its fastest if the fastest moves at least 1.3× (`REBALANCE_RATIO`) as much per connection. Each server keeps at least one connection, and moves stop once no work is waiting to be handed out.

Two mistakes found on loopback before it worked:
- **Dividing by the new connection limit.** Right after a move, the server that gave up a connection still has it finishing its current request, so its speed divided by its new, lower limit looked high enough to win the connection straight back. Per-connection speed now divides by the connections actually in use.
- **The smoothed speed is too jumpy to decide on.** It swung several-fold between half-second reports and bounced connections back and forth. Moves are now judged on each server's average over the whole 2 s window, and not at all near the end, where a server that ran out of work only looks slow.

Test: a mirror that moves a quarter as much per connection. After the start, the faster server holds most of the budget in ≥ 60% of progress reports (24 of 25 runs at a 70% bar during development; with moves switched off, it passed 1 of 5 by chance of ramp order).

**Real servers, Wi-Fi only** (both copies matched the SHA-256):

| Run | Time | Average | First byte | Split | Connections at the end |
|---|---|---|---|---|---|
| Both servers | 38.3 s | 14.7 Mbit/s | 293 ms | dl-cdn 37% / kernel.org 63% | 1 + 3 |
| dl-cdn alone | 37.8 s | 14.9 Mbit/s | 615 ms | — | 4 |

- **A tie, on a slow Wi-Fi day:** dl-cdn alone managed 14.9 Mbit/s (22–24 before). Wi-Fi was the limit, so how its connections are split between servers can't change the total.
- **The split ended favouring kernel.org (1 + 3)**, the opposite of the last run. When the network itself is the limit, per-connection speeds mostly reflect how the connections share Wi-Fi, so either split is about as good. Whether each move was the right call can't be read from the summary: it needs a log of the moves and the speeds behind them.
- **The later first byte with mirrors was not systematic:** 293 ms with two servers this time, against 615 ms for dl-cdn alone. The earlier 706 and 1338 ms look like Wi-Fi noise.

Data: ≈ 140 MB over Wi-Fi; no mobile data.

### Logging the moves: `dm get -v`

`Options::events` gets each decision as an `Event`; `dm get -v` prints them above the progress line. With mirrors, every window: each server's average speed per connection and its connections; and every connection moved. The rebalancing test checks that every logged move is backed by the speeds logged just before it on that network (faster ≥ 1.3× slower), and that no more moves go away from the faster server than to it.

**The same pair with `-v`** (Wi-Fi only, both copies matched the SHA-256): both servers 34.4 s (16.3 Mbit/s, kernel.org 66%, ended 1 + 3), dl-cdn alone 37.2 s (15.1 Mbit/s). The log, per connection:

| At | dl-cdn | kernel.org | Decision |
|---|---|---|---|
| 2.4 s | 4.1 Mbit/s ×2 | 1.6 Mbit/s ×2 | move to dl-cdn |
| 4.4 s | 4.5 ×3 | 3.7 ×1 | — |
| 6.9 s | 4.8 ×3 | 6.9 ×1 | move to kernel.org |
| 9.4 s | 4.7 ×2 | 4.9 ×2 | — |
| 11.4 s | 3.3 ×2 | 4.4 ×2 | move to kernel.org |
| 13.4–32.4 s | 1.1–3.6 ×1 | 2.3–5.5 ×3 | — (dl-cdn is down to its last connection, which it always keeps) |

- **Every move followed the measurements**, and connections didn't bounce: 3 moves in 34 s, none after 11.4 s.
- **On a network that is the limit, a server's speed per connection isn't its own:** it depends on how the connections share the Wi-Fi. kernel.org measured 1.6 Mbit/s per connection at the start and 6.9 with a single connection a few seconds later. So here moves mostly follow how TCP happens to share the link, which is harmless (the total stayed ~15–17 Mbit/s throughout) but not a property of the servers.
- **Two servers beat one for the first time (34.4 vs 37.2 s)**, but that's within this Wi-Fi's swings, and with the network as the limit there's no reason for a real gain.
- **Where rebalancing matters is a server that is the limit**, e.g. a slow or far-away mirror next to a fast one, on a network fast enough that the servers cap it (the phone, ~70–200 Mbit/s). That's the test still missing; on the phone it costs mobile data.

Data: ≈ 140 MB over Wi-Fi; no mobile data. Total over Wi-Fi for mirrors so far ≈ 650 MB.

### A slow mirror on the phone (2026-12-02)

The case mirrors and rebalancing are for: a network fast enough that servers set the speed. Phone only (`-i "Ethernet 2"`), `alpine-standard-3.24.4-x86_64.iso` (353 MiB), dl-cdn plus `alpinelinux.c3sl.ufpr.br` (Brazil). A 2 MB check over the phone picked it: 2.9 Mbit/s on one connection and a 2.8 s first byte, against dl-cdn's 31 Mbit/s (Tsinghua 7.1, Aachen 4.4). Both copies matched the SHA-256.

| Run | Time | Average | First byte | Split | Connections at the end |
|---|---|---|---|---|---|
| dl-cdn alone | 16.6 s | 178.1 Mbit/s | 119 ms | — | 4 |
| dl-cdn + slow mirror (`-v`) | 18.9 s | 156.3 Mbit/s | 126 ms | dl-cdn 98% / Brazil 2% | 3 + 1 |

- **Rebalancing did the right thing at once:** at 2.1 s the log showed dl-cdn 70 Mbit/s per connection against Brazil's 0.13, and a connection moved to dl-cdn. After that it stayed 3 + 1: Brazil was down to the one connection every server keeps.
- **No duplicates, and the slow mirror didn't hold up the end** (no extra bytes; the step-aside rule kept it off the last chunks).
- **But the slow mirror still cost speed.** Its one connection came out of the network's budget of 4, so dl-cdn ran on 3 (~154 Mbit/s) instead of 4 (~178), and Brazil added 2.7 Mbit/s back. The phone swings a lot, so one pair doesn't measure the size of the loss, but the cause is in the log. "Every server keeps one connection" is wrong when a server is this much slower: it should be parked (no connections, kept in reserve in case the others fail), or its last connection shouldn't count against the budget.

Mobile data: ≈ 750 MB (two runs plus ~8 MB of mirror checks); total ≈ 3.55 GB.

### Parking a far slower server

A server down to its last connection on a network now gives that one up too (it is *parked*) when the fastest server there moves at least 8× (`PARK_RATIO`) as much per connection, judged on the same ~2 s window averages as moves. Its request in progress finishes; it takes no new work, and its connection goes to the fast server. 8× sits between what the network-limited Wi-Fi runs showed (servers at most ~5× apart per connection) and the slow mirror on the phone (15–500×).

A parked server stays in reserve: if every other server on its network is dropped (fails, wrong file), it comes back at once with one connection and ramps up from there. `dm get -v` logs both (`Parked`, `Unparked`), and the summary marks a parked server.

Tests: a mirror 20× slower per connection is parked on both networks and the primary ends with the whole budget; with the fast server failing after the mirror was parked, the mirror comes back and finishes the download. The rebalancing test also checks every logged parking against the speeds logged before it.

**On the phone (2026-12-02),** the same pair as above (353 MiB, phone only, SHA-256 matched both times):

| Run | Time | Average | First byte | Split | Connections at the end |
|---|---|---|---|---|---|
| dl-cdn alone | 14.0 s | 212.1 Mbit/s | 140 ms | — | 4 |
| dl-cdn + slow mirror (`-v`) | 13.9 s | 213.5 Mbit/s | 97 ms | dl-cdn 352 MiB / Brazil 1 MiB | 4 + 0 (parked) |

- 2.1 s: dl-cdn 72.3 Mbit/s per connection vs Brazil 0.1 → a connection moved (2 + 2 → 3 + 1).
- 4.1 s: dl-cdn 69.5 vs Brazil 3.7 (19×) → Brazil parked; dl-cdn had all 4 connections from 6.6 s to the end.
- Brazil delivered one 1 MiB chunk, and it wasn't needed again.
- The slow mirror now costs nothing. Before parking, the same pair took 18.9 s against 16.6 s alone. The phone itself was faster today (14.0 s vs 16.6 s alone), so compare within a pair.

Mobile data: ≈ 740 MB (two runs); total ≈ 4.3 GB.

### Two similar mirrors on the phone (2026-12-02)

Can two servers that are each slower than the network add up? Phone only, `alpine-virt-3.24.4-x86_64.iso` (67 MiB). A 2 MB single-request check picked the pair: Tsinghua 7.4 Mbit/s, Aachen 8.0, kernel.org 7.2, Leaseweb 6.9 (dl-cdn 40.3; albony.in doesn't have 3.24.4). Tsinghua sends an ETag and Aachen doesn't, which also exercised the per-server version tags. All three copies matched the SHA-256.

| Run | Time | Average | First byte | Split | Connections at the end |
|---|---|---|---|---|---|
| Tsinghua alone | 8.3 s | 67.6 Mbit/s | 711 ms | — | 4 |
| Aachen alone | 10.6 s | 53.0 Mbit/s | 1759 ms | — | 4 |
| Both (`-v`) | 7.8 s | 71.7 Mbit/s | 622 ms | Tsinghua 67% / Aachen 33% | 3 + 1 |

- **They didn't add up: both servers together were only 6% faster than Tsinghua alone, which is within the phone's noise.** Neither server is capped per client. Each one got faster with more connections: one 2 MB request ran at 7–8 Mbit/s, while 4 connections reached 53–68 Mbit/s. So the limit is per connection (latency and TCP windows). The phone's 4-connection budget then caps the total, however it is split between servers. Mirrors would add up only for servers that cap each client, or if a network's budget grew with the number of servers (the version without a budget opened 8 connections and downloaded 1.6% twice on Wi-Fi).
- **The first rebalance misjudged Aachen.** At 2.6 s it measured Aachen at 2.0 Mbit/s per connection against Tsinghua's 7.3, and moved a connection away. That window was mostly Aachen's 1.8 s wait for the first byte. Later windows showed Aachen equal (11.3 vs 11.0 at 4.6 s), then faster (50.3 vs 33.5 at 7.1 s). Rebalancing should not judge a server before it has streamed for a full window.
- 0.5% was downloaded twice near the end (352 KiB).
- 67 MiB is short: most of each run was still ramping up.

Mobile data: ≈ 223 MB (≈ 12 MB of checks plus three runs); total ≈ 4.5 GB.

## 13. Desktop app, first version (2026-12-02): Milestone 3 started

`crates/dm-app`: a Tauri 2 window, with plain HTML/CSS/JS in `crates/dm-app/ui/` (no npm, no Tauri CLI). It is left out of the workspace's default members, so `cargo build` / `cargo test` don't compile Tauri. Build and run it with:

```
cargo build -p dm-app
target\debug\dm-app.exe
```

What it does:
- **Add a download:** a link, plus optional mirrors (one per line), SHA-256 and folder (default: Downloads). The file name comes from the URL and never clashes with an existing file or another queued download.
- **Queue:** runs 1 download at a time by default (up to 4). Pause, resume, retry after a failure (from where it got to), remove (an unfinished download's partial files are deleted; a finished file is kept), pause all / resume all, clear finished.
- **Networks:** one card per usable network, showing its live speed and connections across all downloads, and the data the app has used over it (kept until "Reset data counts"). A switch turns a network off or on for downloads. Running downloads restart at once on the new set and resume from their journal. With every network off, downloads wait and say why. Interfaces dm can't use are listed with the reason.
- **Each download:** a progress bar split into one colour per network by bytes, then speed, time left, and a per-network line (speed, connections, bytes, and notes such as rate-limited or dropped). A finished download shows its time, average speed and how much was resumed. "Show in folder" opens Explorer.
- **Restarts:** the queue, network choices and data counts are saved in `%LOCALAPPDATA%\app.dm.desktop\queue.json`. Downloads that were running or waiting come back **paused**, so nothing uses (perhaps mobile) data until you say so. Closing the window stops downloads and saves their journals.
- **Light and dark** follow Windows.

Engine change this needed: an app pauses a download by dropping it. Before, a dropped download's progress reporter kept running: it kept reporting, saving the journal and holding the part file. Now the reporter stops when the download is dropped, the journal is saved one last time, and probe requests still in flight are cancelled (new engine test `dropped_download_stops_and_resumes`; it failed before the fix). The CLI's file-naming helpers moved to `dm_core::naming` so both front ends share them.

Tests: 8 queue tests against a local server. They cover download plus data counting, pause/resume from the journal, one at a time, turning a network off mid-download, remove deleting partial files, the queue surviving a restart paused, shutdown from the main thread, and bad input. The real window was checked over Wi-Fi, driven through WebView2's DevTools port:
- the 67 MiB Alpine ISO downloaded with its SHA-256 matching;
- pause held at 40 MiB, and resume continued from there;
- Wi-Fi off made the download wait with the reason shown, and Wi-Fi on continued it;
- the app restored a closed-mid-download item paused at the right place;
- closing the window stopped downloading.

The first close in testing left the process running without a window, still downloading. It didn't happen again in three tries, so the cause is unknown. The app now also stops downloads and exits when the main window is destroyed, not only on the exit event.

**Wi-Fi + phone together (2026-12-02),** release build, `alpine-virt-3.24.4-x86_64.iso` (67 MiB) from dl-cdn, driven over CDP; both files matched the SHA-256; about 77 MB of mobile data:
- **Plain run:** 31.7 s, 17.7 Mbit/s average, phone 33.0 MiB (49%) and Wi-Fi 34.0 MiB (51%). The phone carried 7–15 Mbit/s on 2 connections and Wi-Fi 5–15 Mbit/s on 3. A phone-alone run for comparison wasn't in the data budget, so this doesn't show whether both together beat the phone alone today.
- **Phone switched off at 30%, back on 12 s later:** the phone adapter's counter stopped moving at once, and Wi-Fi carried on alone at 13–15 Mbit/s. Switching the phone back on restarted the job (about 3 s at zero), then the phone took 95% of the rest at 46 Mbit/s.
- **Data counts:** the app counted 69.2 MiB (72.6 MB) on the phone; Windows' received-bytes counter for the adapter rose 76.8 MB (protocol overhead and other traffic on the default route). Across both runs the app fetched about 3 MB more than the two files, which is what the off/on restarts threw away (chunks in flight).
- **Bug:** after a restart (network switch, pause/resume), a download's per-network split, time and average speed cover only the last run. The second download showed "67.0 MiB in 4 s (45.0 MiB resumed), Ethernet 2 95%, Wi-Fi 5%" when the networks had really split it about evenly. Keep per-download totals across runs.
- **The close problem again:** the first `CloseMainWindow` after the runs was ignored. The window was minimized (`IsIconic` true), the page was alive and the process didn't exit; a second close a few seconds later exited cleanly. Seven quick launch-and-close tries afterwards (minimized or not, with and without DevTools attached) all exited on the first close, though they didn't confirm the minimize took effect. Seen twice now, both after real downloads; cause still unknown.

Not done yet (rest of Milestone 3): data caps per network, scheduler, drag-and-drop links, and remembered speeds (`--remember-speeds`). The tray, the installer and links from the browser came in section 16.

## 14. Desktop app, second version: download-manager layout, mirror finding (2026-12-02, in progress)

Asked for: a UI like uTorrent and IDM combined, torrent support, better mirrors, better UX. Decisions: torrents seed on non-mobile networks only, to ratio 1.0 by default (each torrent can change it); all four mirror improvements; the torrent library is fetched with tethering off.

**Engine: smarter mirrors** (`crates/dm-core/src/engine.rs`):
- Each server in use beyond the first adds `extra_connections_per_mirror` (default 2) to a network's connection budget, capped so a network never gets more than twice `connections_per_link` (the real run below opened 12 connections on Wi-Fi with 5 servers before the cap). A connection is only added while it raises the *network's* total speed (with mirrors, the ramp judges the network total, not the one server's share), so on a network that is itself the limit nothing extra opens.
- No rebalancing on a network during a window in which one of its servers was still waiting for its first data after being sent a request (up to 10 s from the start).
- A server ≥8× slower per connection than the fastest on its network is parked whatever its connection count, budget full or not (with the bigger budget a slow mirror could ramp to 2 and then never be parked).
- `LinkProgress` now says which server (`source`) and whether data has arrived (`started`).
- New test `server_waiting_for_its_first_data_is_not_judged`; `mirrors_share_the_download` now checks the extra connections are used when servers are the limit. Three tests that are about moving within a fixed budget set `extra_connections_per_mirror: 0`. The suite passed 20/20 (the first version of the first-data guard made `connections_move_to_the_faster_server` fail 1 in ~13 under load: a server never asked for anything counted as "waiting" and held rebalancing back; it now counts only servers with a request out). After the cap, `far_slower_mirror_is_parked` failed 2 in 10: its 8 MiB file could be nearly done by the time the slow mirror's first-data windows were over, so the fast server moved nothing in the windows left and there was nothing to park the mirror against. The test file is now 16 MiB; the suite passed 20/20 again.

**Mirror finding** (`crates/dm-core/src/mirrors.rs`, `cargo run -p dm-core --example mirrors -- <url>`): over one chosen network, never the default route: Metalink (`<url>.meta4`), `Link: rel=duplicate` and `Digest` headers from a HEAD, a published `<url>.sha256` or `SHA256SUMS`, and editable mirror groups (base URLs serving the same tree; dm ships Alpine, Debian, Ubuntu releases, Arch, kernel.org). `test` fetches the first 256 KiB of each server: same size? ranges? first-byte time and speed. Real servers over Wi-Fi: Alpine's link found 4 mirrors from the list and its SHA-256 from the `.sha256` file, all 5 servers confirmed the same file (1.4 MB); openSUSE's Metalink gave 10 mirrors with countries and priorities, the size and the SHA-256, all 11 confirmed (3.1 MB). The speeds from a 256 KiB sample are mostly TCP slow start: only a rough ranking.

**Queue** (`crates/dm-app/src/manager.rs`): totals per network and per server, and time spent downloading, are kept across runs (restarts, pauses, app restarts), fixing the bug in section 13. Servers can be added or removed while a download runs (it restarts on the new set and resumes). Per-download server list with state (active, waiting for data, parked, dropped). Mirror lookups and tests go over a chosen network, by default the first turned-on one that doesn't look like a phone or mobile connection. File-type categories. 4 new queue tests (12 in all), 10/10 runs.

**UI** (`crates/dm-app/ui/`): toolbar (add link, torrent, resume, pause, remove, resume/pause all, settings, total down/up speed, search); sidebar filters by state, kind (web/torrent) and category, plus the network cards; a sortable table (name, size, progress coloured by network, status, down, up, time left, networks, added) with multi-select, a context menu and keys (Space, Delete, Enter, Ctrl+A/N/O/F, arrows); a details pane with tabs (General, Networks, Servers; Peers, Files, Trackers for torrents); an add dialog that names the file, finds mirrors and a checksum as the link is typed, tests the servers (automatically unless the lookup network looks mobile) and ticks the ones with the same file; a torrent dialog (file, drop, or magnet; file choice; seeding choice); settings (lookup network, mirror groups). Pasting a link anywhere opens the add dialog. Checked in a browser with sample data.

**Real-window check** (Wi-Fi only, the phone switched off in the app): the add dialog found Alpine's mirrors and SHA-256 and tested the servers; a 70 MB ISO came down from 5 servers with one removed mid-run, SHA-256 matched, 33.8 s at 16.6 Mbit/s. Wi-Fi carried 75.4 MB (data in flight thrown away at the restart, plus the endgame). The app closed on the first try.

Still to do: BitTorrent, now section 15. Also the items left in section 13.

## 15. BitTorrent (2026-12-02): Milestone 4 started

**Library:** librqbit 9.1 (Rust; sessions, DHT, trackers, uTP, magnet links, file choice, per-torrent rate limits). Its own TLS choice is turned off: its default would bring in aws-lc (needs cmake on Windows), so its HTTPS client uses the ring-based rustls dm already installs (`dm_core::install_tls`).

**One network, really bound.** librqbit can bind its sockets to an interface (`bind_device_name`), but not on Windows: there it returns "not supported", and every socket would follow the default route, which is the phone while USB tethering is on. dm carries two patched copies in `patches/` (used through `[patch.crates-io]`; every change is marked "dm patch"):
- `librqbit-dualstack-sockets`: on Windows, the "device name" is the interface index, and each socket gets `IP_UNICAST_IF` (IPv4, index in network byte order) or `IPV6_UNICAST_IF` (IPv6, host order). That covers peer connections (TCP and uTP), the listener, the DHT and UDP trackers.
- `librqbit`: the HTTP(S) client (trackers, .torrent links) binds its source address (`bind_local_ip`), since reqwest has no interface binding on Windows.
Checked with `cargo run -p dm-app --example bindcheck -- 4 11`: bound to Wi-Fi (index 4), a TCP connect and a UDP DNS query to 1.1.1.1 go out from Wi-Fi's address; bound to the VirtualBox host-only adapter (index 11, no way out), both fail at once with "unreachable network" instead of using another route. So a binding that can't work fails closed.
- Dual-stack sockets: the UDP tracker client binds `[::]` (IPv6 and IPv4 on one socket). The first patch set only `IPV6_UNICAST_IF` on IPv6 sockets, and a probe showed IPv4 packets from such a socket bound to the host-only adapter still went out (`DM_PROBE=<Wi-Fi gateway>:53 cargo run -p dm-app --example bindcheck -- 4 11`; aimed at the Wi-Fi gateway so a leak could only reach Wi-Fi). IPv6 sockets now get both options and fail if either can't be set; the same probe then fails with "unreachable network".
- With the phone as the default route (tethering on), a connection bound to Wi-Fi still came from Wi-Fi's address. (That check's unbound case went over the phone: one TCP handshake and one DNS query, under 1 KB.)
- `bound_session_starts_on_a_real_network` (ignored by default: `cargo test -p dm-app -- --ignored bound_session`) starts the app's real session, bound, with DHT and trackers off so it sends nothing: it starts and listens on Wi-Fi's address only.

**What dm does with it** (`crates/dm-app/src/torrents.rs`, queue in `manager.rs`):
- One session, bound to the first turned-on, connected network that doesn't look like a phone or mobile connection (the same test as mirror lookups). With none, torrents wait, saying why; they never use mobile data. If that network changes (turned off, address changed), running torrents restart on a new session bound to the new one.
- This is stricter than "the phone only downloads" (the seeding choice made for this milestone): one session can only be bound to one network, and two sessions on one torrent would fight over its files, so the phone doesn't help torrents yet. Splitting a torrent's peers across networks (and keeping uploads off the phone) needs per-connection control librqbit doesn't offer; later.
- LSD (local multicast discovery) and UPnP are off; a stopped torrent leaves the session (so its files aren't held open), and the session stops when no torrent is running or sharing; IPv4 only for now; no librqbit persistence. dm keeps its own list, plus a copy of each .torrent (a magnet's once peers sent the metadata) next to `queue.json`, and re-adds them on start (librqbit then checks the files already on disk).
- Torrents don't take web downloads' places in the queue. Pause, resume and remove work as for web downloads: removing an unfinished torrent deletes its files (only the files it lists, and the folders that leaves empty); a finished one's files stay.
- Sharing: once finished, a torrent shares until uploaded/size reaches its ratio (1.0 by default; 0 = stop at once), then pauses. Pausing a sharing torrent stops it; resuming shares again while below the ratio. Upload counts are kept across runs and restarts. The "time downloading" stops at completion.
- Its data counts toward its network's use like a web download's. The details pane shows peers (address, client, speeds), files (with the chosen ones), trackers, ratio and network.
- DNS lookups (tracker and DHT bootstrap host names) go through Windows' resolver like everything else dm does, so they may use the default route's DNS server: a few hundred bytes per lookup.

"Add paused" now goes with the add request (before, a torrent or download started and was paused a moment later, so a torrent briefly went online).

**Tests:** 5 new queue tests over loopback (17 in all, 10/10 runs): a librqbit seeder on 127.0.0.1 and dm's session (unbound, no DHT or trackers) told about it. A two-file torrent downloads and matches; dm shares it to a new peer after the first seeder leaves, stops at ratio 1.0, and the torrent, its upload count and its .torrent copy survive a restart; a single chosen file downloads and the size counts only it; the same torrent can't be added twice; removing a finished torrent keeps its files, an unfinished one loses only its own files; with only a phone-like network, torrents wait and no session starts; added paused, a torrent and a web download start nothing. Reading .torrent files and magnet links (name, size, files, trackers, bad input) is tested too.

**Real runs** (tethering off, so Wi-Fi was the only way out; `cargo run -p dm-app --example torrent_probe -- <ifIndex> <ip> <magnet|.torrent> <secs> <folder> [files]`):
- Leak test: the app's kind of session (DHT and trackers on) bound to the VirtualBox host-only adapter, with Sintel's magnet (UDP trackers plus DHT), for 60 s: no metadata, no peers, DHT routing table 0. Nothing got around the binding.
- In the app, through the torrent dialog: Sintel's .torrent (Blender's open movie, 11 files), the movie unticked, sharing off. The 10 subtitles and the poster (about 61 KB; 196,471 bytes including the pieces they share with the movie) arrived within 5 s, from 504–576 peers found; the poster and subtitles are intact. All 133 TCP connections the app opened came from Wi-Fi's address; the listener was on Wi-Fi's address only.
- Found there: a finished torrent stayed in librqbit's session (paused), which held its files open (the poster couldn't be read by another program), and the session's DHT kept running. Now a torrent that stops (finished, paused, removed) is taken out of the session, and with no torrent running or sharing the session itself stops. Rerun: the files could be moved, and the app had no sockets left.
- The movie that wasn't chosen still appears at its full size (123 MiB): librqbit creates every file and writes the pieces the chosen files share with it. On disk it is sparse (the folder took ~0.9 MB). Other clients do the same.

Not yet done: a per-torrent network choice. (Speed limits and a run with tethering on: section 19.) The installer registers .torrent files and magnet links (section 16).

## 16. Browser extension, tray and installer (2026-12-02): Milestone 6, Windows

Decisions: a caught link opens dm's add dialog, like IDM (a setting switches to starting it at once); the installer registers .torrent files and magnet links; registry changes made in testing were removed afterwards.

**How the pieces talk:**
- `extension/` (Manifest V3, one folder for Chrome, Edge, Brave and Firefox 128+). It sends each message to a native messaging host named `app.dm.host`. The `key` in the manifest fixes the Chromium extension ID at `dfljgkilolbmoblibhhgdjkmdflkjokf`; its private key is in `keys/`, which is gitignored and must never be committed (losing it changes the ID). Firefox's ID is `extension@dm.app`.
- `crates/dm-host` (`dm-host.exe`): the browser starts it per message (4-byte length plus JSON on stdio). It accepts only the two extension IDs above. It passes the message to the running app over a named pipe, `\\.\pipe\dm-app-<domain>-<user>` (local clients only). If dm isn't running and the message needs it, the host starts dm detached from the browser's job and waits up to 25 s for it to answer. A status ping never starts dm.
- The app owns that pipe, so it is also single-instance: a second launch hands its command line (a magnet link or a .torrent path) to the running dm and exits.

**What the extension does:**
- Downloads of 1 MiB or more (setting) are paused, sent to dm, then cancelled and erased in the browser. If dm doesn't take one, it resumes in the browser and the popup shows why ("fail open"). Skipped: the extension's own on/off switch, a skip list of sites or file types, private windows (unless allowed), and a 60-second "let the browser have the next download".
- It sends the link, the browser's file name, Referer, User-Agent, and the site's cookies for that URL. Clicking a magnet link sends it to dm. A .torrent link is fetched with the site's cookies (up to 10 MiB) and dm gets the file itself. There is also a "Download with dm" context menu item.
- The popup shows whether dm is running, the settings, "Open dm" and the last error.

**Cookies and headers in dm:**
- A caught link waits in the app behind a one-use token; the page only sees the token and the header names. The headers go only with that exact URL.
- They are sent only to the URL asked for, never to a mirror. reqwest drops the Cookie when a redirect leaves the host. Both are tested in `crates/dm-core/tests/browser_headers.rs`.
- In `queue.json`, Cookie and Authorization are sealed with Windows DPAPI (only this Windows user can read them); Referer and User-Agent are kept as they are. The browser's file name is made safe for Windows (`naming::safe_file_name`).

**Tray:** the window's close button hides dm to the tray (setting), and downloads keep going. The tray menu has Show dm, Pause all, Resume all and Quit dm; its tooltip shows the active downloads and speed.

**Installer:** NSIS, per user (no admin), 4.85 MiB. Build it from `crates/dm-app` (the Tauri CLI comes through npx, and NSIS is fetched on the first build):

```
npx @tauri-apps/cli@2 build --config installer/bundle.json
```

- The installer config is a separate file because `tauri-build` checks bundle resources even on a plain `cargo build`.
- It installs `dm-app.exe`, `dm-host.exe`, the host manifests and the extension folder into `%LOCALAPPDATA%\dm`.
- `installer/hooks.nsh` registers the host for Chrome, Edge, Chromium, Brave and Firefox. It makes magnet links open in dm and keeps the previous owner (here BitTorrent) to put back on uninstall.
- Tauri's own .torrent association backs up the previous owner on every install, so a reinstall overwrote the backup with dm itself. The hooks now keep the original.
- Uninstall puts both back. Tauri keeps one key, `HKCU\Software\dm\dm` (the install folder), unless "delete app data" is ticked.

**Tested for real** (Wi-Fi only):
- Chrome 158 and Edge 158, throwaway profiles. Branded Chrome no longer loads `--load-extension`, so the test loads the extension through DevTools (`Extensions.loadUnpacked`).
- A cookie-gated file on a local test site. dm started from the browser, and its dialog showed the server's file name and size and noted that the site's cookie would be sent. Chrome's download list stayed empty.
- The Alpine minirootfs from the internet. dm found 4 mirrors and the SHA-256 on its own, downloaded it, and the SHA-256 matched. It sent Referer and User-Agent; the site set no cookies.
- A magnet link click opened the torrent dialog. A .torrent link came with the cookie and showed its file.
- With dm broken (exe renamed), Chrome kept the download and the popup showed the error.
- The tray: close hid the window and dm kept running; a second launch reused the running dm; a .torrent path and `start magnet:` opened in it; quit exited cleanly.
- Install and uninstall: afterwards the magnet and .torrent keys matched an export taken before installing, byte for byte.

**Problems found:**
- The silent uninstall gave up when McAfee held the exe after dm had run. Restart Manager can't close McAfee ("permission denied"). The hooks used to undo dm's registrations before that check, which left a half-registered dm. The undo now runs after the check. An uninstall right after installing (exe never run) went through cleanly.
- Opening a .torrent from Explorer brought up Windows 11's "choose an app" prompt. An installer can't make itself the default silently; the user picks dm once.
- When Tauri hides the window, `document.hidden` stays false (minimized too), so the page kept asking for the queue's state every 500 ms while dm sat in the tray. Fixed (2026-12-03): dm tells the page when the window is hidden, shown, minimized or restored (`dm://shown`). Measured over DevTools' network events: 11 `state` calls per 5 s while shown, none in the tray or minimized, and back to 11 as soon as the window returns.

**Not done:**
- Firefox: tested in section 20 (release Firefox needs the extension signed through AMO).
- The context-menu item: tested in Firefox (section 20).
- Store listings: packages and text ready (section 20); submitting needs the user's developer accounts. Until then, "Load unpacked" from the installed `extension` folder.
- Video and media sniffing on pages.
- Code-signing: wired and tested with a test certificate (section 20); a real certificate is still needed (SmartScreen will warn).
- Safari, macOS and Linux hosts.

## 17. Per-network data caps (2026-12-03)

Each network can have a cap: so many MiB or GiB per day, per month from a chosen day (1–28), or until reset by hand. Set it from the network's card in the app; the card then shows a bar and "X of Y this month · resets D".

**How it works:**
- The engine has a `Budget` per network (`dm_core::Budget`), shared by every download and torrent on that network. It is charged as each piece of data arrives, before it is written.
- Soft stop: before a connection asks for a chunk, the engine subtracts what is still owed to other connections on that network. It shrinks the request so it ends at the cap, or doesn't send it. So downloads don't overshoot by the data already in flight.
- Hard stop: if a network passes its cap anyway, it is dropped from the download at once ("data cap reached") and the rest comes over the other networks. A network already out of data isn't used at all.
- dm stops at 94% of the cap (`STOP_AT_PERCENT`). A carrier also counts TCP/IP and TLS headers and the acknowledgements going up, which dm doesn't see.
- If every network is out of data, downloads wait in the queue: "Waiting: the data cap is reached on X". They start again when a cap is raised, reset or removed, or a new day or month begins. The app checks for that every 60 s, even when the window is hidden.
- Torrents are charged each second for data down and up. When their network runs out they move to another network or wait.
- Caps and the data used are kept in `queue.json`. Local dates come from chrono.

**Tested:**
- `crates/dm-core/tests/data_cap.rs`: a capped network stops at its cap and the download finishes over the other; a network out of data isn't used; with only capped networks the download stops and says why; two downloads share one cap.
- App tests: the network drops out, downloads wait with every network out of data, a daily cap starts again the next day, reset and remove.
- For real, Wi-Fi plus the phone tether, an 8 MiB daily cap on the phone, the 67 MiB Alpine virt ISO, compared with Windows' counters for the phone adapter (received plus sent):

| Version | dm counted on the phone | Phone adapter | Of the 8 MiB cap |
|---|---|---|---|
| Hard stop only | 7,895,423 | 8,914,373 | 106.3% (over) |
| Soft stop, stop at 94% | 7,340,032 | 7,781,602 | 92.8% |

With the soft stop, dm stopped at 7 MiB, the last whole 1 MiB chunk under its 7.52 MB stop point. The adapter counted 6% more than dm.

**Found along the way:** the tether also carried all of the PC's IPv6 traffic (Windows put it first), about 0.8 MB/s while idle. Its interface metric is now 500, so Wi-Fi is the default route and only dm uses the phone.

## 18. Scheduler (2026-12-03)

The Schedule button (or the status bar) sets times when downloads may run: a daily window on chosen days, such as 23:00 to 06:00 every night for a night-time data offer. A window past midnight belongs to the day it starts; the same time twice means the whole day.

- Outside the window, added and resumed downloads wait in the queue ("Waiting for the schedule: downloads start at 23:00", or "Tue 23:00"). Running downloads and torrents go back to the queue when it closes and carry on from their journal when it opens. Finished torrents keep sharing.
- The app checks every 15 s, window open or not. The schedule is kept in `queue.json`.
- "When the queue is done: Quit dm" quits once nothing is queued or running (once; it isn't kept across restarts). Shutting Windows down isn't offered: it couldn't be tested here.
- Code: `crates/dm-app/src/schedule.rs` (the window, unit tested for windows past midnight, weekdays and whole days); the queue's side is in `manager.rs`.

**Tested:**
- App tests: a download waits until 23:00, runs, goes back to the queue at 06:00 with nothing more downloaded, and finishes the next night after a restart; "quit when done" fires once, after both downloads finish, and not again.
- In the real app (Wi-Fi only): with the window two hours away, a download of the Alpine minirootfs waited with the message and 0 bytes; moving the window to now started it; it finished with the right SHA-256 and dm quit by itself.

## 19. Torrent speed limits, and a run with tethering on (2026-12-03)

**Speed limits:** Settings has a download and an upload limit for all torrents together, in KiB/s (empty: no limit). They use librqbit's session limiter and change running torrents at once. The lowest is 16 KiB/s, because librqbit asks its limiter for one 16 KiB block at a time and a lower limit could never grant one. Web downloads aren't limited. The speed readouts' tooltips show a limit that is set. Tested over loopback: at 512 KiB/s, at most a second's burst plus the limit per second came in; lifting the limit mid-download let the rest come at once; with an upload limit, a new peer got no more than allowed from dm; the limits are kept across restarts.

**Tethering on, watched against Windows' counters** (2026-12-03): the Debian 13.8 netinst torrent, the phone tether plugged in and turned on for downloads in dm, a 2 MiB/s download limit, 75 s:

| | Received | Sent |
|---|---|---|
| Phone adapter | +7,884 bytes | +4,792 bytes |
| Wi-Fi adapter | +160.2 MB | +3.0 MB |

- dm put the torrent on Wi-Fi and left the phone out ("looks like a phone or mobile connection"). The phone's 12.7 KB is Windows' own background traffic over 80 s (about what it moves idle, section 17).
- From second 20 to 74 the torrent averaged 1.92 MiB/s against the 2 MiB/s limit. No peer asked dm for data in that time, so the upload limit wasn't seen on the internet.
- The torrent and its files were removed afterwards.

## 20. Signed installer, store packages, Firefox (2026-12-03)

**Code signing** (`docs/distribution/signing.md`): `crates/dm-app/installer/sign.ps1` signs a file with signtool when a certificate is set: `DM_SIGN_PFX` (a path) or `DM_SIGN_PFX_BASE64` (for a CI secret), with `DM_SIGN_PFX_PASSWORD`, timestamped (DigiCert by default). With none set it leaves the file unsigned and the build goes on; `DM_SIGN_REQUIRED=1` makes that an error. The installer build calls it for dm-host.exe (`beforeBuildCommand`) and, through Tauri's `signCommand`, for dm-app.exe, the NSIS plugins, the uninstaller and the installer.
- Proved with a throwaway self-signed certificate made with openssl (CN "dm throwaway test signing", code-signing use, 7 days), passed as a file: the installer, and dm-app.exe, dm-host.exe and uninstall.exe as installed, carry its signature and a DigiCert timestamp. Windows calls them "not trusted" (the test root isn't), as expected. The Windows certificate store's counts were the same before and after.
- Found: Tauri looks for signtool under the 64-bit Windows Kits folder, which this SDK (10.0.26100) doesn't fill, and failed with "SignTool not found" even with a custom sign command. `TAURI_WINDOWS_SIGNTOOL_PATH` fixes it. And `beforeBuildCommand` runs in `crates/`, not `crates/dm-app`.
- Still needed: a real certificate (OV or EV, or Azure Trusted Signing). Until then SmartScreen warns.

**Store packages** (`docs/distribution/store-listing.md`): `scripts/package-extension.ps1` builds `dist/dm-extension-<version>-chromium.zip` (Chrome Web Store, Edge Add-ons) and `-firefox.xpi` (AMO) from `extension/`, each with a manifest trimmed for its store (no `key`; the service worker for Chromium, the background script for Firefox; Firefox's ID kept and "collects no data" declared). The listing text, permission reasons, privacy answers and reviewer notes are written; `PRIVACY.md` is the privacy policy; `docs/images/screenshot.png` is a store screenshot. Submitting needs the publisher's accounts.
- The Chrome Web Store and Edge Add-ons give the extension their own IDs. dm-host now takes the IDs it accepts from the host manifests next to it (`allowed_origins`, `allowed_extensions`), the same lists the browsers check, so adding a store's ID is one edit (`crates/dm-app/installer/app.dm.host.json`).

**Firefox, tested for real** (Firefox 161.0.1, unpacked from Mozilla's signed installer into a scratch folder, not installed; driven through Marionette; the store .xpi loaded as a temporary add-on; the signed dm installer installed per-user and uninstalled afterwards):
- Found a bug that broke catching downloads in Firefox: Firefox pauses a download by stopping it, and its downloads API then calls it "interrupted", with error `USER_CANCELED` when there's no data yet or the server can't resume. The extension took that as "already over" and left the download paused, and dm got nothing. Fixed: only "complete" or a real error ends it. Also, when dm can't take the download, a download Firefox can't resume is started over in the browser, instead of resuming.
- After the fix: a cookie-gated file opened dm's dialog with its file name, size and "sends its cookies … only to that site". The Alpine minirootfs link went to dm, which found the SHA-256 by itself; it downloaded over Wi-Fi and matched. Firefox's download list stayed empty.
- The context menu: a real right-click on a link opened Firefox's menu, "Download with dm" was in it, and choosing it opened dm's dialog with the link and its cookie.
- A magnet link and a .torrent link (fetched with the site's cookie) opened dm's torrent dialog.
- With dm-host missing, the popup said "dm couldn't take a download … The browser kept it", and Firefox downloaded the file itself, all 3 MiB (without the Referer, since the extension restarted it).
- Afterwards the uninstall removed the host registrations, and the magnet key matched the export taken before installing.
- Not re-run in Chrome after the extension change. The change only adds Firefox's case; in Chrome a paused download is still "in_progress".

## 21. Linux and macOS (2026-12-03)

The same code builds for Linux and macOS (`docs/platforms/linux-macos.md`).

- **Picking a network:** Linux and macOS route by destination, so a source address alone doesn't choose the network. Each connection is also pinned to its interface by name: reqwest's `interface()`, which uses `SO_BINDTODEVICE` on Linux and `IP_BOUND_IF` on macOS. Torrents pass the interface name to the patched dualstack-sockets (Windows still passes the index).
- **Phone tethers:** recognised by the kernel driver on Linux (`rndis_host`, `cdc_ether`, `cdc_ncm`, `ipheth`, `qmi_wwan`, `cdc_mbim`, read from `/sys/class/net/<if>/device/driver`) or the name (`usb*`, `wwan*`, `wwp*`, `rmnet*`), and by the service name on macOS ("iPhone USB").
- **Browser bridge:** a Unix socket only the user can use (mode 0600) instead of the named pipe: `$XDG_RUNTIME_DIR/dm-app-<user>.sock`, or the temporary folder. A socket left by a dm that has gone is replaced. `scripts/install-native-host.sh` registers dm-host with Chrome, Chromium, Edge, Brave, Vivaldi and Firefox for the user. It was tried against a scratch home folder on Windows' sh: the manifests were written with dm-host's absolute path and removed again.
- **"Open" and "Show in folder":** `open` / `open -R` on macOS, `xdg-open` on Linux.
- **CI:** `.github/workflows/ci.yml` builds, tests and runs clippy (`-D warnings`) on ubuntu-latest and windows-latest on every push. macOS joins once the repository is public: macOS runners are free only for public repositories.
  - First Linux run: everything built. One test failed: it expected a browser's cookie to survive a restart, but cookies are sealed only with Windows' DPAPI. Elsewhere they aren't saved, and the test now says so.
  - Second run (6d68af0): green on both systems. It included a new test that downloads with the link pinned to `lo` by name, as the runner's ordinary user, and checks that a missing interface fails instead of using another route. So `SO_BINDTODEVICE` needs no special permission on the runner's kernel. The Unix-socket bridge tests passed there too.
- **Not done:**
  - macOS hasn't been compiled. reqwest 0.13.5 does have `interface()` on macOS.
  - Nothing has run on a real Linux or macOS machine with two networks.
  - No .deb, AppImage or .dmg yet.
  - .torrent files and magnet links aren't registered with the system.
  - Cookies aren't kept across restarts (Secret Service and Keychain aren't wired up).

## 22. Android (2026-12-03)

The app is now a Tauri mobile app too (`docs/platforms/android.md`). The window, queue, engine and UI are the desktop's.

- **Both networks at once:** Android lets an app put a socket on a network only with `android_setsocknetwork(network, fd)` before it connects. reqwest makes its own sockets, so dm runs one SOCKS5 proxy per network on 127.0.0.1 (`dm-core/src/pinned.rs`). The proxy pins its outgoing connections to its network, and that network's clients use it (`socks5h`). The engine is unchanged.
  - Tested on Windows with a stand-in for the pin: downloads went through the proxy, by name and by address, and its outgoing socket went to the pin.
- **The networks:** `Networks.kt` lists them for the Rust side (JNI, loaded through the app's class loader), with handle, interface, Wi-Fi or mobile, and whether Android has confirmed internet. The first call asks Android to keep mobile data up next to Wi-Fi (`requestNetwork`, `CHANGE_NETWORK_STATE`). Mobile data counts as a phone network, as the tether does on Windows. IPv6-only mobile networks (464XLAT) are shown with the translator's 192.0.0.4.
- **Torrents are refused on Android:** librqbit makes its own sockets, which dm can't keep off mobile data there.
- **Build:** librqbit's SHA-1 wrapper used OpenSSL on Android, which doesn't cross-build here, so `patches/librqbit-sha1-wrapper` uses the pure-Rust `sha1`/`sha2` there. `gen/android` is the generated project with dm's edits.
  - A debug APK for arm64 builds (293 MB with debug symbols).
  - The phone adapter moved 69 KB during the whole Gradle run (its usual idle traffic); the downloads went over Wi-Fi.
  - The desktop app still starts and answers after the code moved into the library.
- **On a real phone** (realme GT 6T, Android 16, Jio mobile data, not on Wi-Fi; debug APK installed over USB):
  - dm started and listed "Mobile data" as a mobile network, at 192.0.0.2 (Jio's IPv4 next to IPv6). Android logged dm's request to keep mobile data up. Downloads go to dm's own folder (`Android/data/app.dm.android/files/Download`).
  - Found a bug: every HTTPS download failed with "Expect rustls-platform-verifier to be initialized". reqwest checks certificates with Android's own checker, which needs a Java component dm doesn't ship. Fixed: on Android dm checks against Mozilla's root certificates, built in (`webpki-root-certs`).
  - Then, with a 30 MB cap on Mobile data: the Alpine 3.24.4 aarch64 minirootfs (4,029,843 bytes) downloaded through the mobile network's proxy, and its SHA-256 matched Alpine's. Android's per-network count for dm on mobile data: 4,224,003 bytes received and 29,771 sent, which is the file plus TCP/IP and TLS overhead and an earlier failed try.
  - Android's per-app total counts that twice, because the hop from dm to its own proxy over 127.0.0.1 is counted too. Use the per-network figure.
  - The layout is the desktop's on a narrow screen: usable, but it needs a phone layout.
  - The PC side cost more. Turning on USB debugging made Windows add the tether again as a new adapter, "Ethernet 3", with metric 25. About 31 MB of the PC's own traffic went over mobile data before it was set to 500.
- **Wi-Fi and mobile data together**, with the phone on Wi-Fi:
  - Found a bug: dm marked the phone's Wi-Fi as a mobile network. It decides by words in a network's description, meant for a phone tethered to a computer, and "Android Wi-Fi" contains "android". So the Wi-Fi would have taken mobile data's rules, and name lookups went over mobile data. Fixed: on Android only networks Android calls cellular count as mobile.
  - Then the Alpine 3.24.4 aarch64 virt ISO (93,464,576 bytes) came over both: 24,117,248 bytes over mobile data and 69,347,328 over Wi-Fi. At the start mobile data was the faster of the two.
  - Mobile data stopped at its cap: 28,147,091 bytes used of 30 MB (dm stops at 94%), and Wi-Fi finished the rest. The SHA-256 matched Alpine's.
  - Android counted 25,187,340 bytes received and 204,501 sent over mobile data for dm during the download, and 72.4 MB received over Wi-Fi. That is 4–5% more than the file's bytes: TCP/IP and TLS overhead, which dm's caps don't count. The 6% margin under a cap covers it.
- Mobile data used for the phone work, by Android's count: about 29.6 MB by dm (4.3 MB in the first test, 25.4 MB in this one).

## 23. iOS (2026-12-03)

Not built: iOS apps build only on a Mac with Xcode. `docs/platforms/ios.md` covers:
- what carries over: Tauri's iOS target, and the macOS pinning (`IP_BOUND_IF`) for `en0` and `pdp_ip0`;
- what iOS doesn't allow: long background downloads, native messaging, and likely torrents in the App Store;
- the steps on a Mac.

## 24. Release builds (2026-12-04)

- `.github/workflows/release.yml`, run by hand, builds:
  - Windows: installer and portable zip;
  - Linux: `.deb`, AppImage and portable tarball;
  - macOS: `.dmg` and the app zipped, only when the repository is public or asked for.
- It puts the files in a draft GitHub release with `SHA256SUMS`. See docs/distribution/releases.md.
- Portable mode: `portable.txt` next to dm-app makes dm keep its data, and the web view's, in `data` beside it.
  - The main window is now made in code instead of from tauri.conf.json, so it can be given that folder.
  - Checked on Windows from a fresh folder: the download list landed in `data`, and nothing under `%LOCALAPPDATA%\app.dm.desktop` changed. A normal copy still opens with its existing list.
- `install-native-host.sh` now works from a package too: it finds the templates next to itself, and writes copies next to dm-host only where it can (not in `/usr/bin`, not inside a macOS app).
- First run (Windows and Linux; macOS skipped while the repository is private): a draft release v0.1.0 with the installer, portable zip, `.deb`, AppImage, portable tarball, both extension packages and `SHA256SUMS`.
  - The first try failed on Linux: Tauri has no "Network" category; it's "Utility" now.
  - The Windows files downloaded from the draft matched `SHA256SUMS`, and the portable zip ran from a fresh folder with everything in its `data` folder.
  - The `.deb` installs dm-app and dm-host in `/usr/bin` and the registration script in `/usr/lib/dm`.
  - Not yet tried: the Linux packages on a Linux desktop, and any macOS build.
- Found on CI: removing an unfinished download could leave its journal behind. The progress reporter, stopped but not waited for, could finish a save after dm deleted the file. Saves now take a lock, and the last one closes the journal.

- Published as v0.1.0 (2026-12-04), with Windows, Linux and macOS files under names without a version, so the README links to `releases/latest/download/<name>`.
- Found by the first macOS CI run: when a run was stopped (paused, a network turned off, a server added), the data that came in after its last progress report was never counted, so the per-network and per-server totals came out short (by 32 KiB in that test), and so did the networks' data used. The engine now sends one last report when a download ends or is dropped, and the app adds a stopped run's late report to its totals and saves them. Caps weren't affected: the engine charges them as data arrives.

- Found by CI (a test that failed now and then on macOS and Linux): a torrent's data was counted from dm's first reading of its counters, so what arrived before that (on a fast swarm, up to a second's worth) was never counted as data used, nor against a network's cap. A run now counts from 0, or, for a torrent still live from before, from where its counters were when the run began.

## 25. Matching IDM and the torrent clients (2026-12-04)

What dm still lacks next to IDM, Free Download Manager and JDownloader for links, and qBittorrent, Transmission and Deluge for torrents. Tier 1 is what nearly all of them have and users expect; it is built first, in this order. Each item is ticked here when it ships.

### Tier 1: common features

Downloads (links):

- [x] Automatic retry of failed downloads: five more tries, 10 s to 5 min apart, counted afresh whenever a try gets some of the file; server and network errors only, not "file not found" or a wrong checksum. The window counts down to the next try; pausing cancels it.
- [x] Speed limits: one for all web downloads together and one per download (right-click → Speed limit), next to the torrent limits; `dm get --limit`. Changes apply to running downloads at once.
- [x] A download folder chosen in Settings, and optionally a folder per category inside it (Video, Music, Documents, Compressed, Programs, Disk images, Pictures), as IDM does. A folder typed in the add dialog still wins.
- [x] System notifications when a download finishes or fails for good (not while it waits to be tried again); a switch in Settings.
- [x] Clipboard watching: a link to a file (by its type) or a magnet copied in another program opens the add dialog; not what was copied before dm started, nor links already in the list, nor copies made in dm's own window. A setting, on by default.
- [x] Add many links at once (Ctrl+Shift+N, or paste several): a list or any text with links, and number and letter ranges (`file[001-120].jpg`, `part[a-f].zip`); links already in the list are skipped.
- [x] Queue order: a "#" column, and move to the top, up, down and to the bottom (right-click, or Ctrl+Home, Ctrl+↑, Ctrl+↓, Ctrl+End); the first waiting download starts first.
- [x] Duplicate check: adding a link already in the list says so; a second click adds a copy.
- [x] Change a download's address (an expired link): right-click → Change address. What was downloaded is kept when the server says the file is the same (If-Range with the old version tag), else it starts over.
- [x] Start with the system, in the tray: a setting (off by default) that adds dm to this user's sign-in programs with `--tray` (Run key, launch agent, XDG autostart; never for all users). Uninstalling removes it.
- [x] When the queue is done: sleep or shut down, next to quitting dm (Schedule dialog; once). A minute's warning with the window up, Cancel (or Escape) and "now"; shutting down saves and quits dm first and isn't forced. Desktop only. Not tried for real (on CI it would end the runner).
- [x] Proxy (HTTP, HTTPS and SOCKS5, with a login) for web downloads: one proxy, used on every network or only the ones ticked; each network reaches it over itself, and one on this computer is reached directly. The password is sealed (Windows) and never sent to the page; a refused login is its own error, not tried again. `dm get --proxy`. Not for torrents (librqbit's SOCKS option would need checking that peers still stay on their network), nor on Android (its connections already go through dm's own per-network proxies).
- [x] Site logins (HTTP basic authentication): a login per site (host, and port unless the usual one), kept like the browser's cookies (sealed; never sent to the page), added as an Authorization header for that site's own URL only (never mirrors; reqwest drops it when a redirect leaves the host), lookups included. A 401 says whether a login is needed or was turned down; right-click → Log in to this site saves one and starts the download again. Settings lists them.

Torrents:

- [x] A fixed listening port (Settings; empty: a new one each time), forwarded by the router with UPnP (on by default, 60 s leases renewed while torrents run). Only the torrents' network's router is asked: on Windows the patched socket library now also sets IP_MULTICAST_IF, since IP_UNICAST_IF left the SSDP search to the default interface (a test reads the option back; it was 0 before). A port that's taken says so and names the setting. Not tried against a real router.
- [x] NAT-PMP port mapping, beside librqbit's UPnP, under the same setting (Settings → "Ask the router to forward it (UPnP, NAT-PMP)"). dm's own client (RFC 6886): from a socket bound to the torrents' network, to its gateway, the session's port for TCP and UDP, an hour at a time renewed at half, deleted when torrents stop or the app closes. Settings says what the router answered (the public address and port, a refusal and why, or no answer, asked again ten minutes later). Test, against a NAT-PMP responder on 127.0.0.1: both mappings asked for with the session's port and an hour; the public address and port shown; both deleted when the session stops (fails without the delete); a refusal shown with its reason; nothing asked with forwarding off. Not tried against a real NAT-PMP router: the Wi-Fi's router here doesn't answer it.
- [x] PCP port mapping (RFC 6887, NAT-PMP's successor), under the same setting (now "UPnP, PCP, NAT-PMP"). The router is asked by PCP first: a MAP request for TCP and one for UDP, each with its own random 96-bit nonce (ring) kept for its renewals and its deletion, naming the address the socket is bound to (IPv4-mapped, as PCP asks; a wrong one gets ADDRESS_MISMATCH) and no preference for the public address (`::ffff:0.0.0.0`, any IPv4 one; `::` would ask for an IPv6 one), the same public port suggested, an hour at a time renewed at half. An answer counts only from the gateway, as PCP version 2 with MAP's response bit, and with the request's nonce, protocol and port (a refusal may come without them). NAT-PMP is asked instead when the router answers with NAT-PMP's "unsupported version" (version 0, result 1: what RFC 6886 has a NAT-PMP router say to PCP) or PCP's own, and when PCP goes unanswered; a PCP refusal (NOT_AUTHORIZED, say) is said, with the reason for each of PCP's 13 result codes, not worked around. Renewals go by whichever answered, PCP being tried again after a failure; the mappings are deleted by the protocol that made them. Settings says which one forwards the port. Tests, against fake routers on 127.0.0.1: one that speaks PCP gets both mappings with their own nonces and the deletions with the same nonces, NAT-PMP never asked, and checks the request names the address it came from and asks for an IPv4 public address; one that speaks only NAT-PMP is asked by NAT-PMP within 2 s (no waiting for PCP to time out); one that ignores PCP is asked by NAT-PMP after; a PCP refusal is shown, nothing else asked; answers with another nonce, protocol or port are ignored; the manager-level NAT-PMP test still passes, its fake router now answering PCP as RFC 6886 says. Ten negative controls (no nonce or protocol check, a new nonce to delete, a refusal or no answer handled the wrong way, a wrong client address, `::`, no deletion, either "unsupported version" missed) each fail a test. IPv4 only: no IPv6 firewall openings, and no PCP ANNOUNCE or epoch handling (a router that restarts gets the mappings back at the next renewal, within half an hour). Not tried against a real router.
- [x] Fast resume: no full re-check of the files after a restart; DHT state kept between runs. Each torrent's pieces are noted in `pieces/<info hash>.bitv` beside dm's state (a dm patch to librqbit, whose own fast resume needs its session store, which would keep a second list of torrents); a restart checks one piece of each file and a random sample, and checks everything if any fails. Removing a torrent removes its note. The DHT's nodes are saved to `dht.json` every minute while torrents run (125 addresses after a minute on Wi-Fi). Test: a finished torrent started again with no peers, whose note was changed to say its last piece is missing, shows that piece missing (a full check would find it on disk); with the note deleted it finds every piece and notes them again. (A first version compared the note file's creation time, which Windows' file-name tunnelling keeps when a file is deleted and made again under the same name.)
- [x] Change which files download after adding, file priorities, and sequential download (watch while it downloads). In the Files tab: a box per file and a priority (First, Normal, Last). A file left out stays on disk as it is; a running torrent restarts on the new choice (quick, from the fast-resume note), a finished one starts for files added. librqbit already takes files one after another (by name), each from its start after its first and last pieces, so downloads are sequential and a video can be played while it downloads; priorities change that file order (a dm patch: an order when the torrent starts, and a call to change it while it runs). Tests: a file added after finishing is fetched; with the download limited, a file set first finishes while the other waits, set before starting and while running (both fail without the patch's order).
- [x] Seeding rules: change the ratio after adding, a seeding-time limit, and a default for new torrents. A finished torrent shares until its ratio or its time limit (minutes, counted only while it shares, kept across restarts), whichever comes first. Right-click → Sharing changes both for one or more torrents; one that may now share more starts again, one past its new limits stops. Settings has the default the add dialog starts from.
- [x] Force re-check and force re-announce (right-click → Check files again, Ask for peers now). A re-check forgets the fast-resume note and starts the torrent: a finished one whose files turn out incomplete downloads again (and notifies when finished); one found whole is finished as it was, with no second notice and its figures kept (the same now holds when a torrent starts to share again). A paused one is checked when resumed. Re-announce is a dm patch to librqbit (it has none): a second peer stream from the trackers and the DHT for a minute, beside the torrent's own, without dropping peers. Tests: a zeroed range in the middle of a file is found and fetched again; a local tracker sees an announce after the call (none came without the patch's stream).
- [x] Details: the peers, trackers (add and remove) and pieces of a torrent.
- [x] Move a torrent, finished or running, to another folder (right-click → Move to…). A running one stops, its files move, and it starts again from what fast resume noted; one that isn't running moves at once. Files are renamed where they can be, else copied and deleted (another drive). All or nothing: if a file is already at the new place nothing moves, and after a failure the files already moved go back; the row then says why. A torrent can't be removed while its files move. Tests: a finished torrent moves and its old folder goes; a move onto an existing file is refused with everything left in place; a torrent moved while downloading finishes at the new place (fails if the stop doesn't move it). Web downloads can't be moved yet.
- [x] A watch folder (Settings): .torrent files saved there are added, into the download folder with the sharing rule for new torrents, and renamed `.torrent.added` (one already in the list too). One that can't be added is renamed `.torrent.invalid`, and Settings says why. dm looks every 2 s and takes a file once two looks in a row find the same size and time, so one still being copied waits (a copy can keep the original's time). Test: a torrent and a broken file saved there; the torrent is added and downloads, the broken one is marked with its reason, a text file is left alone, a second copy of the torrent isn't added twice, and the setting is kept. The wait for a file still being written has no test of its own.
- [x] Per-torrent speed limits, download and upload (right-click → Speed limit…, which shows both for torrents), beside the limits for all torrents in Settings. Kept with the queue; given to librqbit when the torrent starts (its own per-torrent limiter) and changed while it runs by a dm patch (librqbit had no call for that). Test: held to 128 KiB/s, it has at most 640 KiB after 3 s; lifting the limit while it runs lets it finish within 15 s (fails without the patch, as the rest would take over 25 s). The upload limit takes the same path but has no test of its own.
- [x] IPv6 peers and local peer discovery, on the torrents' network only. When it has a global IPv6 address, peers at IPv6 addresses are tried (sent out of that network, like everything else) and the DHT works over both. Incoming IPv6 peers connect to whichever of its addresses they learnt, and Windows' temporary addresses rotate, so a second listener (a dm patch to librqbit) is on `[::]`, IPv6 only, on the same port, and drops any connection not sent to one of the network's own global addresses: on Windows such a listener takes connections from every network, a phone's too. The socket patch now sets only IPV6_UNICAST_IF on IPv6-only sockets (Windows' default): the IPv4 option it also set made Windows refuse them (error 10022), which would have broken every IPv6 connection on a bound network. LSD is librqbit's, on only when torrents are bound to a network: it joins and sends multicast on that network's addresses alone. HTTP trackers stay on IPv4 on Windows (a test). Tests, over [::1]: with IPv6 off a peer there is never tried; on, dm downloads from it, a peer connecting over IPv6 downloads from dm (fails without the listener), and a connection sent to an address not allowed gets nothing (fails if the filter lets all in). Windows: IPv6-only sockets are bound to the network. On the real network (Wi-Fi, ignored test, local traffic only): two sessions with no DHT, trackers or peers given find each other by LSD in 0.2 s (none in 60 s with LSD off), and the IPv6 listener keeps a connection to the Wi-Fi's global address and drops one to [::1]. NAT-PMP and PCP (see below) map IPv4 only, as UPnP does.

### Tier 2: less common, or large

- [x] RSS feeds with rules that add matching torrents (the Feeds button). RSS 2.0, 1.0 and Atom, read with quick-xml: an entry's torrent is its BitTorrent enclosure or `.torrent` link, else its `torrent:magnetURI` or a magnet link, else its first enclosure or link (a page then fails to add and says so); addresses may be relative to the feed's. An entry is known by its guid (Atom id), else its torrent, else title and date. A rule has words a title must all have and words it must have none of (any case), the feeds it looks at (all by default), a folder, and on/off; the rule dialog lists what matches in the feeds as fetched before it is saved, and rules apply to entries already listed. Feeds are fetched one at a time over the torrents' network (never a mobile one, nor one at its cap; through the web proxy unless that network skips it), every 30 minutes by default (5 at the least) and at start; with no such network nothing is fetched and the feed says why. Each feed keeps, across restarts, the ids it dealt with (added, already in the list, or given up on), forgetting only ids it no longer lists (and none when it lists nothing), so a torrent the user removed isn't added again. An entry whose torrent can't be had or added is tried at the next checks, 3 in all, then marked failed with the reason; any entry can be added by hand. Feeds and `.torrent` files over 10 MiB, or taking over 60 s (untested), are refused. These fetches don't count toward a network's data use. A feed whose entries have no guid and whose torrent links carry a changing key gives them new ids each time, so a torrent removed from such a feed could come back. Tests: a feed with RSS and Atom traps (CDATA, entities, `&amp;` in links, magnets, no guid); a local site serving a feed and the seeder's torrent: the matching entry is added and downloads, the excluded ones aren't, the rule applies to entries already fetched without a new fetch, each check fetches the feed once and adds nothing twice, a missing torrent is tried 3 times then left, a removed torrent isn't added again before or after a restart, ids the feed drops are forgotten, a magnet entry is added by its own rule, one entry is added by hand, and with no network torrents may use nothing is fetched. Each of these fails when its part is broken (no handled set, not saved, no pruning, any network used). Not tried against real feeds of torrent sites.
- [x] Torrent search (the Search button). Not code plugins, as qBittorrent has (they would need Python, or a script engine running code from the internet): a source is an address that answers with an RSS feed, `{query}` where the words go and `{key}` where an API key goes. That covers sites' own RSS searches and Torznab, so Jackett and Prowlarr bring their hundreds of indexers. dm comes with no sources. The key is sealed like passwords (Windows; elsewhere kept until dm closes) and taken out of error messages. A search asks every turned-on source at once over the torrents' network (never a mobile one; through the web proxy unless that network skips it), 30 s at most each, and nothing while torrents have no network. A source on this computer (`localhost`, 127.x, `[::1]`: a Jackett or Prowlarr) is asked directly, unpinned and without the proxy, since a connection pinned to a network can't reach it (Windows error 10049, seen with Wi-Fi), and it may not redirect anywhere off this computer (a magnet link aside); such a program reaches the sites over the system's own route, not dm's, so it can use mobile data if that is the default route. Feeds take the same path. Search fetches don't count toward a network's data use. Answers are refused over 10 MiB; results (500 at most, one per torrent address) come most seeders first, with size, seeders and leechers read from Torznab attributes, ezRSS, Nyaa-style tags or the enclosure's length, and each source says how many it found or why it failed. Download fetches the result's .torrent over the same network (or takes the magnet link its address redirects to, as Jackett's do) and opens the Torrent dialog. Tests: the feed reader on Torznab, ezRSS and Nyaa-style results; dm-core: a redirect to a magnet link is taken, others followed; a local site with an RSS search, a Torznab search wanting a key, and a source that can't be reached: each turned-on source is asked once with the words and key encoded, results merge and sort by seeders, relative links resolve, the unreachable one's error has no key (fails without the scrubbing), nor does a failed .torrent fetch whose address has a key (fails without), a turned-off source isn't asked (fails if it is), the order fails without the sort, sources and their keys survive a restart, changing a source keeps its key, a .torrent and a magnet redirect are fetched, and with no network torrents may use nothing is asked. dm-core: which addresses are this computer; a local server can't redirect a fetch off it (fails without the check); on the real Wi-Fi (ignored test, local traffic only) 127.0.0.1 and `localhost` are reached though the link is pinned (fails without unpinning). Not tried against a real Jackett or Prowlarr.
- [x] Creating a torrent from files (the Create button). A file or a folder (its files in name order; links skipped) becomes a BitTorrent v1 torrent: trackers (one tier each), web seeds, a comment, a source tag, private, and a piece size (automatic: about 2000 pieces, 16 KiB to 64 MiB). dm writes the file itself, with SHA-1 from librqbit's wrapper, while the dialog shows how much is read; it can be cancelled, and one torrent is made at a time. The .torrent is saved where asked, never over a file. If asked, the torrent is then shared at once from where its files are, under the sharing rule given (ratio 1.0 by default), on the torrents' network like any other: its files are only checked, not downloaded. dm refuses to share it if it would name the torrent's folder differently from the one the files are in (the .torrent is still saved). The magnet link can be copied. On Android a torrent can be made but not shared, as torrents aren't run there yet. Tests: piece sizes grow with the size; a folder's torrent is read by librqbit with the same files, and every piece hash is checked against the files; a file's torrent has the info hash librqbit's own maker gives; nothing to share, a bad tracker or piece size, and a cancel are refused; through the manager: the .torrent is saved with its info hash, a second save to the same name is refused, the torrent shares with all its bytes at once and nothing new appears beside the files, and a separate librqbit session downloads the files from dm over 127.0.0.1, equal to the originals (fails if shared from the wrong folder). A caller that goes away (a remote page hanging up) stops the reading and doesn't leave a torrent "being made" (test; fails without). BitTorrent v2 and hybrid torrents aren't made. The refusal for a renamed folder has no test.
- [x] Remote control: a web interface and an API (Settings → Remote control; desktop only). Off until turned on with a password (8 characters at least); dm keeps a PBKDF2-SHA256 verifier (100 000 rounds, ring), never the password, so it survives restarts on every system. The page is the window's own, served by dm (axum) at `http://<address>:8765/` by default, and marked remote in its own HTML (a `<meta>`, so it can't load unmarked and fall back to sample data): it then calls `POST /api/<command>` with the same JSON arguments the window sends, and a token from `POST /api/login` in an `Authorization: Bearer` header; it never shows sample data. Tokens live in memory (20 at most); a restart, logging out, a new password, turning it off, or changing its port or who may connect ends them. The verifier is derived outside the queue's lock. A failed login makes every login wait 1 s, 30 s after five in a row. Commands are an allow-list (`remote::COMMANDS`): opening or showing files on the computer, the window's own settings (tray, autostart, clipboard), quitting, powering off now and remote control's own settings are left out; the page hides what it can't do. This computer (127.0.0.1, [::1]) can always connect; other devices only if allowed, from private IPv4 addresses (RFC 1918, 169.254/16), over a network dm knows that isn't a phone or mobile connection and isn't at its data cap (a tethered phone is on a private network too). The check is made when a connection is taken and again on every request. Requests must name the computer by an address, `localhost` or its own name (against DNS rebinding), and a browser's Origin must be the page's. No UPnP or NAT-PMP for this port, and no IPv6 from other devices. Windows may ask to let dm through its firewall (Settings and the README say to allow it on private networks). Plain HTTP: the password crosses the network unencrypted; whoever has it can add downloads to any folder dm can write to and share any file as a torrent (Settings says so). Tests: every command the page calls is either answered or listed as the window's own, never both, and each answered one is a window command (fails if `power_now` isn't listed); names it answers to; private peers; who may connect: this computer, a device on the Wi-Fi only when allowed, never from the internet, over the phone's network, over an unknown network or one at its cap (each fails without its check); settings are checked, kept as a verifier only, and survive a restart; over HTTP on 127.0.0.1: the page marked remote and its headers, 401 without a login or with a made-up token, a wrong password then a wait (429), commands with the window's arguments, errors as 400, the window's own commands 404, a foreign Host or Origin 403, logout and a new password end logins (each fails without its check), a new port moves the server and off closes it; a taken port is reported in Settings; no id twice on the page. The page was used in a browser against the real server (log in, wrong password, Settings saved remotely). A connection kept open (as a page keeps one) is closed or refused once the port changes, and its login is over (fails without clearing logins); axum closes idle connections when a server stops, so the per-request port check only matters for a request already arriving, and has no test that fails without it. Nothing was tried from another device.
- [x] An IP block list for torrents (Settings): an http(s) address or a file's full path. Peers at its addresses are neither connected to nor taken in. A dm patch to librqbit makes the list replaceable while torrents run (it was read once, from a URL, when the session started, and a failed fetch stopped the session), and its parser reads, besides P2P lines (`name:first-last`; names may have commas), eMule .dat lines (leading zeros; a level above 127 means allowed), CIDR ranges, bare ranges and single addresses, plain or gzipped. A list from the web is fetched over the torrents' network (never a mobile one; through the web proxy unless that network skips it), at most 64 MiB within 120 s, kept beside the queue and read from there at the next start, fetched again after a week (an hour after a failure), and on "Update now"; a file is read at start and on "Update now". A list with no addresses, or one that can't be had, is refused with the reason, and the list in use stays. New connections are checked; peers already connected stay (a torrent started again drops them). Settings shows how many ranges, when updated, and how many connections were refused. Tests: every format, with comments, junk, an allowed .dat line and a backwards range left out; with a list blocking the seeder dm never gets a byte and counts refusals (fails if the list isn't given to a new session), and once the list changes while torrents run the torrent, started again, downloads (fails if the list can't be replaced); a full path is needed and the file must exist; no list: none in use; a list from a local site: one with no addresses is refused with the reason, a good one is used and kept, read from the copy after a restart without being fetched again, and fetched when asked. Not tried with a real list (the largest are around 200 000 ranges).
- [x] Protocol encryption (MSE/PE), in Settings: off; allow (the default: encrypted peers are taken, dm connects plainly); prefer (dm connects encrypted, and plainly when that fails); require (only encrypted connections, both ways). A dm patch to librqbit (dm_mse.rs) does the Diffie-Hellman exchange (768-bit prime, 160-bit secrets, degenerate keys refused) and RC4 (first 1024 bytes dropped) as libtorrent does; dm offers and picks RC4 only, and takes a plaintext choice from a peer that offers only that, unless encryption is required. A connection taken in is told apart by its first 20 bytes; the encrypted handshake names the torrent among all the session's. Tests: RC4 against its published vectors; between two sessions, each way and policy (require with require, prefer falling back to a peer with it off, allow taking a plain peer, require refusing a plain peer and a peer with it off), with the right torrent found among four, and the setting kept and allow by default (fails without the require check, without the fallback, if dm never encrypts, if the first torrent is taken, if the setting isn't applied). Against libtorrent (2.1 here, 2.0 in CI on Linux), set to force RC4 both ways: dm takes a torrent from it, a plain dm gets nothing, and it takes the torrent from dm; its own log shows the torrent found by stream key and RC4 chosen. That test fails with keyA and keyB swapped or the 1024 bytes kept, which the test between two sessions does not catch. Not tried with other clients (qBittorrent, Transmission) over the internet.
- [x] Super-seeding (initial seeding: each peer is told of pieces one at a time), per torrent from its right-click menu, and kept. A dm patch to librqbit: while it is on and all pieces are here, a peer gets an empty bitfield and then one Have, for the piece offered least so far, and the next only once some peer reports having the last one offered. Tests, against peers that speak the wire protocol themselves: the bitfield is empty, one piece is offered, the next only after the peer has it, a second peer is offered a different piece, and once it is off a new peer gets the full bitfield; the setting is saved (fails if the switch does nothing, if a peer that sends no bitfield is offered nothing, if no next piece is offered, or if the first missing piece is offered rather than the least offered). Limits: peers already connected when it is switched keep what they were told; a peer asking for a piece it wasn't offered is still served; not tried in a real swarm.
- [x] A second set of speed limits ("slow mode"): web downloads together, and torrents each way; turned on and off from the status bar, or at set times (days, from, to, as for the schedule) in the Schedule dialog. While it is on, its limits stand in for the usual ones (empty is no limit; at least 16 KiB/s); a download's own limit still holds. Set times turn it on when they start and off when they end; switched by hand in between, it stays so until the next of those; set times newly turned on or changed turn it on or off as they hold at that moment, as do times that started or ended while dm was closed. The status bar shows when the set times next switch it. Tests (test time, real web limiter and torrent session limits): off by default; limits below 16 KiB/s refused; on and off by hand change both; changing the usual limits while it is on leaves its own in force; nightly times turn it off when saved outside them, on at 23:00 and off at 06:00, and a switch by hand holds until the next edge; a whole-day window changes at midnight; kept (fails if the switch doesn't apply the limits, if torrents ignore it, without edge detection, without the midnight edge, or if the usual web limit overrides it).
- [x] Tags on downloads and torrents: words of the user's own, several to each (file-type categories already sort them by kind). Set from the right-click menu for one or many (ticked if all have a tag, half-ticked if some; new ones typed with commas), shown beside the name (giving way to it), listed in the sidebar with counts to filter by, matched by the search box; right-click one in the sidebar to rename it everywhere (merging with a tag of that name) or remove it from all. Tags differing only in case are one tag, in the spelling already in use; spaces are trimmed and runs of them made one; at most 40 characters and 20 tags on one download; kept in the queue file. Tests: set and taken off several at once, any case, cleaned and in order, empty, too long, control characters and too many refused with nothing changed, renamed and merged in the spelling in use, removed everywhere, kept (fails if case counts, without the limit, if a merge takes the new spelling, if not saved, if not cleaned).
- [x] HLS streams (a pasted `.m3u8` address), in dm, the app and the command line (`dm get`, `--quality N`). dm_core::hls reads the playlists (RFC 8216): a master playlist's qualities (the highest bandwidth unless one is picked in the add dialog, which lists them with resolution and bit rate, the length, the number of segments and whether it is encrypted), addresses relative to where the playlist came from after redirects, byte ranges (one without an offset carries on from the previous), initialization sections (fragmented MP4: each written before the segments that use it, again when it changes), AES-128 keys (one fetch per key; with no IV, the segment's media sequence number). Segments are fetched over every network at once, a few connections each, through the same data caps, speed limits, retries and progress as a file; the job shows segments saved of how many, since the size is only known at the end. They wait in a folder beside the file (`name.dm-hls`, with a hash of the stream's paths and ranges, not its signed queries), so an interrupted download fetches only what is missing, and another stream there starts over. The file is named for what it holds: `.ts`, `.mp4`, or `.aac`/`.mp3` for sound-only. A quality whose sound is a playlist of its own gets that too, joined into one `.mp4` by ffmpeg (streams copied, not re-encoded) if ffmpeg is installed; dm doesn't bring its own, and without it the sound is kept as `name.audio.ext` and the download says so. Cookies and Authorization go to the playlist's own server only (scheme, host and port), Referer and User-Agent to every server. Refused with a reason and not retried (a new `Error::Unsupported`): live streams (no `#EXT-X-ENDLIST` and not VOD), DRM (SAMPLE-AES, SAMPLE-AES-CTR, a key format other than identity, in the playlist or the master's session keys), a server that ignores ranges where the stream needs them. Mirrors and a SHA-256 are refused for streams. Tests with a local server: an encrypted stream behind a redirect and a master playlist (two keys, one with its own IV, one using the sequence number from 7, then unencrypted segments) comes out byte for byte; another quality picked; byte ranges in one file with two initialization sections; live and DRM refused before any segment is fetched; a 403 mid-way, then a resume that fetches only the rest though the addresses' signatures changed; a different stream's leftovers discarded; a cookie reaching the page's server and not a second one, Referer reaching both; a capped network stopping at its cap (every byte charged) while another finishes, and stopping with the reason when it is the only one; a speed limit holding; sound kept apart when ffmpeg isn't found. In the app: a stream job named as a video, joined into `.ts`, data use counted, kept across a restart; a live stream failing without a retry. With streams ffmpeg 8.1 makes (CI: Linux's ffmpeg): AES-128 MPEG-TS without an IV from sequence 5, fragmented MP4, a single file with byte ranges, and video and sound apart joined into one `.mp4`; each decodes to the same picture frames (MD5 of every frame) as ffmpeg reading the source playlist itself. Each test fails when its behaviour is broken: an IV that ignores the media sequence, a byte range starting one byte late, no decryption, the cookie sent everywhere, an initialization section written once only, live streams allowed, the cap not charged, the speed limit skipped, a refusal retried, the file not renamed. (The ffmpeg MPEG-TS test alone doesn't catch the wrong IV, which spoils only the first 16 bytes of each segment.) Not tried against real sites; `dm get` was not run against a stream here (it pins connections to real networks, which can't reach a server on this computer). A finished stream's separate sound file isn't moved with it.
- [x] Video and audio from web pages, in the extension (0.2.0): with the webRequest permission, observing only, it spots responses that are HLS playlists (by content type, or a path ending in .m3u8 / .m3u) and the files `<video>` and `<audio>` elements play (video/ and audio/ types of media requests; a player's own requests for pieces, MPEG-TS and fMP4 segments are left out). Each playlist is fetched once more (with the browser's cookies) to tell a master (its qualities, highest resolution) from one quality (length, live, DRM); a master stands for its quality, sound and I-frame playlists, which aren't listed apart; something named .m3u8 that isn't a playlist is dropped. The list is kept per tab in session storage (at most 30), shown as a count on the toolbar button and in the popup, and emptied when the tab loads another page or closes; private windows only if allowed. Download sends the address, the page's title as the file name, the page's address (Referer) and origin (Origin, a new field dm sends like Referer, to the playlist's own and other servers alike), the User-Agent, the site's cookies for that address, and for a stream its playlist's type, by which dm makes it a stream job (also when the window doesn't ask). Live and DRM streams are listed, with the reason, but can't be sent. Tests: background.js run in Node under a stand-in for the browser's API, given the responses a player gets (a master and its playlists made by ffmpeg, segments, a text/plain playlist, an HTML page named .m3u8, a live and a SAMPLE-AES playlist, a `<video>` file's partial answer, a player's own MP4 piece, the master again): the list has the master (1 quality, 240p), the plain playlist, live and DRM marked, the file with its full size from Content-Range; the message sent to dm is checked; a new page empties it. Without the master check its quality playlists are listed too. The popup was looked at in a page with stand-ins (the live stream's button off with its reason; Download sends the message). In the app: a caught link's Origin is kept and sent (and sealed apart from cookies as before); the add dialog takes a caught playlist type as a stream. Not tried in a real browser with real sites.
- [x] DASH streams (`.mpd`), in dm, the app, the command line and the extension. dm_core::stream fetches the address once and tells an HLS playlist from a DASH manifest by what comes back (not by its name), so `dm get`, the app's stream jobs and the add dialog's qualities take either. dm_core::dash reads the manifest (ISO/IEC 23009-1) with roxmltree: BaseURL at every level, relative to where the manifest came from after redirects; the video qualities (the highest bandwidth unless one is picked) and the first sound track's qualities (the best of them; later sound tracks are other languages); subtitles left out. Segments addressed by a SegmentTemplate (`$RepresentationID$`, `$Bandwidth$`, `$Number$`, `$Time$`, `%0Nd` widths, `$$`; inherited from the set or period), counted from the period's length and the segment duration (and `endNumber`) or listed by a SegmentTimeline (`r` repeats, `r="-1"` up to the next entry or the period's end), by a SegmentList (separate files, or byte ranges of one), or by a SegmentBase whose `sidx` index (versions 0 and 1) gives one file's segments: fetched first, then the file's header with the index and each segment as a range. A quality with none of these is one file. The pieces go through the same machinery as HLS (every network, caps, limits, retries, resume, the parts folder): video and sound are joined each, then into one `.mp4` (or `.webm` when both are WebM) by ffmpeg if installed, else kept as `name.mp4` and `name.audio.m4a`. Refused with a reason before any segment, and not retried: live manifests (`type="dynamic"`), several periods (parts stitched together, such as ads), and a protected quality (ContentProtection) among the ones to fetch. The extension lists DASH manifests (by `application/dash+xml` or a path ending in .mpd), fetched once to show video qualities, the tallest, the length, and live, DRM or several periods (not offered); the app's add dialog and caught links take them as streams and name them `.mp4`. Tests: manifests read for a template with a segment duration (numbers from 3, widths, the BaseURL chain, `endNumber`, no length refused), a timeline (`$Time$`, `r`, both kinds of `r="-1"`), a segment list in byte ranges with only the first sound track's qualities and subtitles skipped, an indexed file and a whole one, and live, two periods, broken XML and protection; durations, templates, and `sidx` boxes of both versions (a box before it, nested indexes refused, cut short, empty). With a local server: a manifest with no .mpd in its address recognized; two video qualities and a sound track without ffmpeg (the best quality byte for byte, then another picked, its segments only; the sound beside it); an indexed file fetched as its index then four ranges and joined exactly up to its last segment; live and protected manifests (protected video, or only the sound) refused before any segment; a sound-only manifest saved as `.m4a`. In the app: a DASH job named `.mp4` from the start and joined. With streams ffmpeg 8.1 makes from a file it encoded first (copied, not re-encoded): template with timeline, template with segment duration, segment list, one file in byte ranges, WebM (VP9 and Opus), and a fragmented MP4 with an index at its start under a hand-written SegmentBase manifest; each decodes to the same picture frames (MD5 of every frame) as that file, and has video and sound. The `sidx` tests found that the first version read the first segment's offset four bytes early. Each test fails when its behaviour is broken: every sound track taken, `r="-1"` rounded down, `endNumber` ignored, the index left out of the header, protection not checked, the index's first offset ignored, live allowed, the lowest quality picked, the MPD's BaseURL ignored, the manifest recognized by its name only, `.mpd` not renamed; in the extension, DASH not recognized or several periods not marked. Not tried against real sites or in a real browser. Not supported: live DASH, multi-period manifests, DRM, nested `sidx` indexes, and choosing a sound track by language.
- [x] FTP downloads (`ftp://`), with ranges, over every network; SFTP below. dm_core::download takes `ftp://` addresses itself (`ftps://` is refused with a reason), so the app's queue, the add dialog (paste, name, category; no mirror search, servers or stream box) and `dm get` take them as they take web addresses. A minimal client of dm's own (RFC 959; SIZE, MDTM and REST from RFC 3659; EPSV from RFC 2428, then PASV when a server lacks it), because each data connection must be made over its network: every connection, control and data, goes through a new dm_core::connect, which binds it to the network's address (and its interface on Linux and macOS, through socket2), looks names up for that network's address family, and goes through the network's SOCKS5 proxy if it has one, with its login (the user's, or on Android the network's own proxy, so nothing falls onto the default network); an HTTP proxy is refused for FTP with a reason. Data connections go to the server the control connection reached, whatever address PASV names. The file is shared out by a new dm_core::ranged, which SFTP will use too: tracked in chunks, each connection reads on from where it starts, chunk after chunk, while the next is free, and an idle one starts in the middle of the largest free stretch; with the same data caps (charged as bytes arrive), speed limits, retries with back-off, a network dropped after too many failures, progress, resume journal (keyed by the address without its password, and by the file's size and modification time: a changed file starts over), SHA-256 and refusal to replace a file. A transfer stopped early is ended by closing its data connection, then the server's reply and a NOOP are read so the next command isn't answered by a stray reply. A server that turns connections away (421, or ProFTPD's 530 "maximum") gets fewer from that network, without failing; a login refused or a missing file fails at once, not retried (a new `Error::Remote`, in the server's words). A server without REST (or a file of unknown size) is fetched whole over one connection, from the start again after a failure. The login comes from the address (decoded), else from the site's saved login (a Basic header), else anonymous; in the app a login typed into the address is taken out of it and kept with the download's other secret headers (sealed on Windows), so it isn't in the address shown, the queue file or the journal, nor in messages. Tests with an FTP server in the test (multi-line greeting, EPSV and PASV, REST, a login, injected faults) over two networks (127.0.0.1 and 127.0.0.2): a 3 MiB file byte for byte with both networks' control and data connections seen by the server, ranges asked for and fewer requests than chunks; PASV naming 10.255.255.1 ignored and EPSV not asked again; a login from the address (with @, space and : escaped) and from a saved Basic login, a wrong one refused once, on one network, its password in no message; a server taking two connections when four were wanted finishing without a failure; a transfer cut mid-way fetched again; a data cap stopping the first run, the journal without the password, the second run fetching only what was missing, then a file changed on the server (same size, new time) fetched from scratch; a server without REST sending the whole file once; a missing file not retried; a wrong and a right checksum; an existing file kept; mirrors and FTPS refused; through a SOCKS5 proxy wanting a login (control and data both through it), a wrong proxy password refused, an HTTP proxy refused. In the app: the job named from its path, its address shown without the login, the file joined, no password in the saved queue (in the clear or in Base64), mirrors refused, a wrong password failing without a retry or the password in the message. Each test fails when its behaviour is broken: the address PASV names trusted, REST one byte late, a stopped transfer's reply not read, 421 taken as a failure, connections not pinned, the password left in the journal's address, a refused login retried, the version not compared on resume, no reading on into the next chunk, the cap not charged, ranges assumed without REST; in the app, the login left in the address, a refused login retried. Limits: no FTPS, no active mode, no adding connections only while they pay off (each network opens its connection count, fewer if the server says so), no last chunk raced on two networks, no mirrors; a file without MDTM downloads but can't resume. Not tried against real FTP servers, nor on Linux, macOS or Android outside CI's builds; `dm get` was build-checked only.
- [x] SFTP downloads (`sftp://`), with ranges, over every network. dm_core::download takes `sftp://` addresses itself (a new dm_core::sftp), so the app's queue, the add dialog and `dm get` take them as they take FTP ones (no mirrors, no stream). SSH comes from russh 0.66 with its ring backend (no aws-lc, so the Android build stays as it was) and SFTP version 3 from russh-sftp 4, both over a connection made by dm_core::connect (pinned to its network, through its SOCKS5 proxy if it has one), and the file is shared out by dm_core::ranged as FTP's is: every connection has its own SSH session, reads 32 KiB requests with eight in flight (a connection stopped at a chunk's end has fetched at most 256 KiB more), and a short reply makes the requests after it asked again from where it ended. Host keys: the server's key is checked against `~/.ssh/known_hosts` and dm's own file (`Options::known_hosts`, which the app keeps in its data folder and `dm get` in dm's folder); a server neither knows is trusted the first time and written to dm's file, as ssh writes it (`[host]:port key`); after that only a recorded key is accepted, and only the recorded key types are offered in the handshake, so a server holding another key type can't sidestep the check and a server with several keys isn't taken for a changed one; a changed key stops the download at once (not retried, before any request) with the fingerprint and the file and line to remove if the change was meant. Without a file of dm's (the library's default), only servers already in `~/.ssh/known_hosts` are accepted. The login: the user from the address, else from the site's saved login (a Basic header), else the computer's user name; with a password, "password" then "keyboard-interactive" answering its hidden prompts with it (servers that ask through PAM); without one, the keys in `~/.ssh` without a passphrase (id_ed25519, id_ecdsa, id_rsa, with the server's best RSA signature). A refused login or a missing or unreadable file fails at once, in the server's words; a server closing connections before the handshake (OpenSSH's MaxStartups) gets fewer from that network without failing. Resume is keyed by the address without its password and the file's size and modification time. `sftp://host/~/path` is from the login's home folder, `sftp://host/path` from the root. In the app the login typed into the address is taken out of it and sealed with the download's secret headers, as for FTP. Tests with an SSH and SFTP server in the test (russh's server side and russh-sftp's, with injected faults) over two networks (127.0.0.1 and 127.0.0.2), with `~/.ssh` and dm's file in a test folder: a 3 MiB file byte for byte with both networks' connections seen by the server and every 32 KiB asked for about once; a host key learned into dm's file (one line, though several connections were made, and not into `~/.ssh`), accepted again with nothing more written, then a new key refused with the line to remove, no request sent and no retry; without dm's file an unknown server refused and one in `~/.ssh/known_hosts` accepted; a server with an Ed25519 key and the recorded ECDSA one asked only for ECDSA, and refused once it has only Ed25519; logins by password (with @, space and : escaped), by a saved Basic login through dm_core::download, by keyboard-interactive only, and by an Ed25519 key in `~/.ssh` (refused, naming `~/.ssh`, until the key is there); a wrong password refused on one network, at most two tries, its password in no message; a server taking two connections when four were wanted finishing without a failure; a connection cut mid-way fetched again; a server sending 10,000 bytes per read; a data cap stopping the first run, the journal without the password, the second run fetching only what was missing and nothing from the start, then a file changed on the server fetched from scratch; a missing file not retried, a folder refused, `~/f` asked for as `f`, mirrors refused; through a SOCKS5 proxy wanting a login (every connection through it, the key saved under the name asked for). In the app: the job named from its path, its address shown and saved without the login (in the clear or in Base64), a `.m3u8` name not taken for a stream, mirrors refused. Each test fails when its behaviour is broken: a changed key accepted, all key types offered, an unknown server accepted without dm's file, short reads taken as full, no keyboard-interactive, a refused login retried, a turned-away connection taken as a failure, the version not including the time, connections not pinned, `~/` kept in the path, the password left in the address; in the app, an SFTP login left in the address. Limits: no SSH agent (Pageant or ssh-agent), no keys with a passphrase, no certificates checked against a CA (a host certificate's key is checked as a plain key), no jump hosts or ~/.ssh/config, no folders, no mirrors, no host-key prompt (the first key is trusted without asking, and a key change can only be cleared by editing the file). Not tried against real SSH servers (OpenSSH, Bitvise), nor on Linux, macOS or Android outside CI's builds and the Android clippy check; `dm get` was build-checked only.
- [x] Site grabber: the files a page links to, by type (add dialog → From a web page…, Ctrl+Shift+G; `dm grab`). dm_core::grab reads a page with a small, forgiving scan of its tags, not an HTML parser (pages are seldom well formed and only links matter): `<a>`/`<area>` href, `<img>` src, srcset and the lazy-loading data-src, data-srcset and data-original, `<video>` src and poster, `<audio>`, `<source>`, `<track>` and `<embed>` src, `<object>` data, `<iframe>`/`<frame>` src; `<base href>` (the first) moves where relative links point, for links before it too; comments and what is inside `<script>` and `<style>` are skipped; character references in values are decoded. Links are resolved against the page (after its redirects), their `#fragment` dropped, kept once in the page's order, http, https, ftp and sftp only, at most 5000. A link is a web page, not a file, when its path ends in `/`, has no file type, or a page's (`.html`, `.php`, `.aspx` and so on); the rest are sorted into the usual categories. "Deeper" also reads up to 30 of the page's links to pages on the same site (scheme, host and port: the site's login is that site's), 4 at a time, and takes only their files; one that fails is listed, not fatal. A page must answer as HTML (or with no type: a file is refused, with a word to add it as a download), within 4 MiB and 20 s. The app reads it over the lookup network (not the phone, as for mirror lookups) with the site's login if dm has one, never browser cookies; remote control can use it too. The dialog shows a chip per kind found (pages off at first), a name filter taking words or `*`/`?` patterns, select all shown or none, and adds what is ticked and shown as the many-links dialog does (folder, skip links already in the list, paused). `dm grab PAGE [-t KIND]… [--deeper] [--pages] [-i NET] [--proxy URL]` prints the addresses one per line on stdout and what was read on stderr. Pages that build their links with scripts show only the links in their HTML: grabbing from the browser extension, which sees the page as shown, would cover those.
- [x] Unpack archives when they finish; a virus scan of finished files with the system's scanner. Both are settings ("When a download finishes"), off at first, for web downloads (not torrents, whose files are being shared); the right-click menu runs either one at any time (Scan for viruses, Unpack). dm_core::unpack tells archives by name: zip (deflate, deflate64, bzip2, LZMA, xz), 7z, tar and tar.gz/tgz, tar.bz2, tar.xz, tar.zst, and single .gz/.bz2/.xz/.zst files, all with pure-Rust decoders (zip without its C zstd or AES; sevenz-rust2 decoding only; flate2, bzip2 on libbz2-rs, lzma-rust2, ruzstd), so nothing new is built in C. RAR goes through 7-Zip (Program Files, or 7z/7zz on PATH) or unrar when installed, as RAR's own decoder has a licence that doesn't allow building it in; later parts of a split archive (`.part2.rar`) are left alone. It unpacks into `name.dmunpack` beside the archive, then renames that to the archive's name, or moves up the one folder or file it holds; a name already taken gets " (1)", so nothing is overwritten, and a failed or stopped unpack removes what it wrote. Each path is cleaned part by part (no `..`, no root or drive, Windows-unsafe characters and device names made safe), links and devices are skipped (and anything but files and folders the external tool made is removed), more than 1000 times the archive's size (at least 1 GiB) or 200 000 files stops it as an archive bomb, and archives with a password are refused, saying so. The scan runs Windows Defender's MpCmdRun (`-Scan -ScanType 3 -File`, the newest platform's copy) on Windows, ClamAV's clamscan elsewhere if installed, or a program the user names with its arguments (`{file}`; any non-zero exit means it found something). Defender's exit code 2 means both "threats found" and "couldn't scan" (found here: Defender is turned off on this computer, with another antivirus in charge), so its output decides: `[Failed]` is a failure, said with a hint to name the antivirus in use. A flagged file isn't unpacked, and there is a notification; a scan that can't run says so and doesn't unpack (right-click → Unpack does). Progress shows in the status column; the outcome is kept with the download, and work cut short by quitting says so after a restart. The archive can be deleted after unpacking. Setting the scanner is desktop only: from remote control it would let a remote user name a program to run. Removing the download, or clearing finished ones, stops its scan or unpacking. A review of the first version found 21 faults, all fixed with a test for each that fails without its fix (checked): a tar's long-name or PAX note is read whole into memory by the tar crate, so the tar stream now passes through a guard that follows its headers and stops at a note over 1 MiB, at Stop, and at the size cap (headers and padding allowed for); a 7z's headers and decoders get at most 1600 MiB of memory (room for the 1536 MiB dictionary of 7-Zip's slowest setting); a link's or a skipped entry's data is read through within the limits rather than skipped unseen; every folder made counts toward the 200 000, not just the entry that needs it; the RAR tool runs watched (killed at Stop, and when what it wrote passes the size or file limit, measured twice a second) and is held to the cap after it ends too; a single file's work name taken by another unpack no longer gets the other's file renamed; names other downloads are about to take aren't unpacked to; the archive is kept (and said to be) when something in it wasn't unpacked; a restart clears what an unpack cut short left (`name.dmunpack`, `name (2).dmunpack`); quitting stops scans and unpacks and waits up to 5 s for them to clean up; the When-done action is no longer stuck when a download being scanned is cleared; a download that finishes as it's paused is still scanned and unpacked; the scanner's output is read as bytes (Defender writes in the console's code page: a non-ASCII user name made a failed scan read as a threat), the threat's own line is shown (not the report's "Threat information" heading), and a helper the scanner leaves running with its output open can't hold the scan up past 5 s; the system scanner and the RAR tool are looked for again after a minute (Defender's monthly updates move MpCmdRun), and outside the queue's lock; Scan for viruses works on finished streams, and Unpack is offered only for what dm unpacks (not `.part2.rar`). A second review found 8 more, fixed the same way except where said: the tar guard now reads each header as the tar crate does (a PAX header's `size` overriding the next entry's, also past a long name, and taken without effect by a global header; binary sizes from their last 8 bytes; octal up to the first NUL; a GNU sparse file's extension headers only when the flag is exactly 1), and a header neither can read ends the reading, so a huge note can no longer slip past it after a header it misread; sizes are added with overflow checks (a sparse file's could panic); a tar's `./` top folder, a zip's or 7z's top folder, and a 7z's notes of deleted files are no longer counted as left out (which kept the archive); the 7z memory limit is raised as above; the RAR tool's output is measured by asking each file (on Windows a folder listing's sizes are stale while a file is written; no failing test); the scanner and RAR tool lookups happen before the queue's lock is taken (no failing test). Not tested by a failing test: the RAR tool killed mid-way (a 7-Zip extraction big enough to watch would take gigabytes), quitting mid-unpack, and a download finishing as it's paused.
- [x] Import and export of the download list; a history of removed downloads. Export writes the list as a versioned JSON file (`dm_list: 1`) into the download folder (`dm-list-<date>.json`, a new name beside an earlier one; no file dialog, so it works the same on Android) and the toast says where. A web download keeps its address, servers, SHA-256, file name, tags and stream quality; a torrent its .torrent file (Base64), magnet link, files picked and sharing rule. Nothing secret goes in: no cookies, no Authorization (so an FTP or SFTP login typed into the address, which the app keeps apart, stays behind; the download needs it again or the site's saved login), no sealed headers, no paths of this computer. Import (Settings, Import a list…) reads dm's file or a text file of links one per line (http, https, ftp, sftp, magnet; comments and blank lines skipped, a byte-order mark taken off) and treats it as untrusted: at most 64 MB and 10,000 entries, every entry added through the same checks as a link typed in (add or add_torrent), saved in the download folder (by category if set) under its name made safe, never at a path the file names, and paused, so an import starts nothing and uses no data; what's already in the list is skipped, finished entries are left out, and each that fails is listed with why (a damaged .torrent, a line that isn't a link, an address dm can't download). A list from a newer dm is refused with a reason. The history: every download taken off the list (removed, or cleared as finished) is noted with its name, kind, address (a torrent's magnet link, made from its hash, name and trackers when it has none), size, whether it had finished, where it was saved, and when it was added, finished and removed; the last 1000 are kept in `history.json` beside the queue's file. The sidebar's "removed" opens it: find by name or address, copy the link, add it again (through the add or torrent dialog, as a new download), forget one, or clear them all. Not from the remote-control page (hidden there). Tests (app, in test folders): a list of a finished download, a waiting one with servers, a checksum and a tag, an FTP one with a login, a browser's with a cookie, and a torrent with one of two files picked, exported with none of the password, its Base64, the cookie or the folder's path in it; written to the download folder, a second export beside the first; imported by another manager: four added and the finished one left out, all paused, all in its own folder, servers, checksum and tag kept, the FTP address without its login, the torrent with the same size picked; imported again, all skipped. A file naming `..\..\..\Windows\evil.exe` and `/etc/cron.d/y` saves both in the download folder; a text list with a byte-order mark, CRLF lines, a comment, a magnet link, an SFTP address and a line that isn't a link adds three and names line 5; broken JSON, a newer version, text that isn't a list, an oversized file, too many entries, a damaged .torrent and an entry without an address are refused or listed. The history: an FTP download removed and a finished one cleared noted, the latest first, the address without its login and nothing of it in the file; kept across a restart; a torrent's noted as a magnet link with its tracker; one forgotten, then all, also after a restart; a full history of 1000 losing its oldest when another is removed, ids still new. Each test fails when its behaviour is broken: headers exported, the file's folder trusted, imports not paused, clearing finished downloads not noted, no cap on the history, duplicates added again, finished entries added, no size limit, the history not saved. The dialogs were checked in the preview: search, forget, add again (a torrent's opens the torrent dialog with its magnet), import of a text file with one bad line (the toast and the list of failures), export's toast. Limits: no file dialog to choose where the export goes; no IDM or other managers' own list formats (their text exports of links work); tags beyond 20 dropped; the history isn't searchable from the main list, and removing many at once notes each.
- [x] Translations of the interface: Spanish, Brazilian Portuguese, French, German, simplified Chinese, Russian and Indonesian, written by Claude and not yet checked by native speakers. **Design.** The English text is the key (gettext style): `t("Pause")`, `t("Downloading {name}", { name })`, `tn(n, "{n} file", "{n} files")` for plurals (a catalogue gives the forms its language has, `one`/`few`/`many`/`other`, picked with Intl.PluralRules), `tc(context, text)` for the same English meaning two things, `N_()` to mark the labels in tables (states, columns, filters, menus, days), shown with `t()` when drawn, so ids stay ids, and `NC_(context, text)` for a table's label with a meaning of its own (the sidebar's "Finished", a group of downloads, apart from one download's state; "Finished" beside a time); in the page, `data-i18n-ctx` (the weekdays' "On", apart from on/off). A catalogue is `ui/i18n/<code>.js`, a JSON object handed to `dmCatalogue()`: the page loads it as a script (the app's security policy allows no fetch) and the Rust side reads the same file (`include_str!`). English has no catalogue; what a catalogue lacks shows in English. index.html is translated once as the page starts (`translatePage`): text nodes and title/placeholder/aria-label, skipping `translate="no"`; a sentence with `<b>`/`<code>` inside is one key (`data-i18n="html"`, its tags rebuilt bare, never as markup from the catalogue), and a sentence with a control inside is one key with the control as `{name}` (`data-i18n="slots"`), so a translation can move it. Numbers in text go through `num()` (toFixed in English, the language's decimal comma otherwise), a ratio the user gave through `numAsIs()`, a percentage through one key (`{percent}%`: French writes "12,5 %"), dates through the language's locale; units are keys (French writes Kio). Two counts in one sentence are two plurals joined by a key ("Added 3 downloads, skipped 2 already in the list"). Text from dm's Rust side (errors, notes) stays English, inside a translated frame ("Failed: {error}"); the few fixed words it gives the page as values are translated there (why a network can't be used; the day in "Tue 23:00"). Changing the language reloads the page, and any other page open on dm (the window, the phone's) reloads into it at its next refresh, once nothing on it would be lost (no dialog open, nothing the browser handed over still waiting to be shown: dm gives that to the page once). **Which language:** a setting (Settings → Language; "As the system" at first); the system's comes from GetUserPreferredUILanguages on Windows and elsewhere as gettext reads the environment (the locale is the first of LC_ALL, LC_MESSAGES, LANG; the C locale is English; otherwise LANGUAGE's list, then the locale), then from the page's browser; a regional variant falls back to its language (pt-PT → pt-BR), but Chinese in traditional characters (zh-TW, zh-HK, zh-Hant) does not take the simplified catalogue (a script decides before a region: zh-Hans-HK does). A saved language this build has no catalogue for stays saved until another choice is made, "As the system" included. The tray menu, its tooltip, notifications and the power messages come from the same catalogues in Rust (`i18n::tr`; `trn` for the tooltip's count, with each language's plural rule, checked against Intl.PluralRules) and change language within 2 s of the setting. Remote control's page is in dm's language: the server puts it in the page (`<meta name="dm-lang">`, so the sign-in is translated too) and serves `/i18n.js` and `/i18n/<code>.js`. The browser extension uses `_locales` and chrome.i18n (the browser's language, as extensions do); what it keeps of a failed hand-over is now a kind (`magnet`), not an English phrase, and an older phrase still reads right; the store packages now include `_locales`. **Making it translatable:** about 700 of the page's own strings, converted by nine agents on disjoint parts of app.js and one on index.html, each then checked by an adversarial reviewer. Sentences built from pieces (a ternary inside a sentence, `" when the queue is done"` glued on, a lowercased status spliced in) became one key per variant, English unchanged; hand-made plurals became `tn`. Step 0, text that acted as data: `fmtBps(x) === "–"` became `noSpeed(x)`; the details' cache keys stay the English labels; categories, "Web pages" and states stay English ids. Found on the way: app.js had its own top-level `lookup()` (finding mirrors), which would have replaced the translation lookup in the page's shared scope and fired a mirror search on every `t()`; app.js's is now `lookupMirrors` and i18n.js's internals are `i18n…`. **Checks (Rust tests):** every catalogue key is text dm shows (keys read out of app.js's `t`/`tn`/`tc`/`N_`/`rich` calls by a small JS tokenizer, out of index.html as translatePage computes them, and out of app.rs), with the same `{names}`, the same tags (each closed) and plurals with exactly their language's forms, each showing `{n}` unless its "one" is 1 alone (Russian's is also 21, French's also 0); every call gives the `{names}` its key has, in app.js and in app.rs; no key is built at run time, and none is both a count and plain text; a lint fails on English the page shows untranslated: straight into `el()`, `setText()`, `toast()`, `showErr()`, `confirmBox()`, `linkBtn()`, `rowNote()`, `setHeads()`, `filterItem()`, a menu's items, `append()` and the like or a text node, `.textContent` (`=` or `+=`), `.title`, `.placeholder`, an aria-label, text or such an attribute inside `.innerHTML`'s markup (a template's pieces read as one, so a `title` beside or split by `${}` counts), and any capitalized string anywhere else: in a table, an object, a function's body, or the arguments of a call that only keeps it (`push()`, `new Set()`), with only a call's own arguments left to it (a table's label without `N_`); a table's labels with `{names}` (`t(u[i], { n })`) are checked against the names the call gives, and one no call is seen to fill fails; the tokenizer fails loudly on a string, comment or regular expression it can't end (negative controls for each); the extension's messages: every name it asks for is there (names in a list it indexes too; a name it can't follow fails) and none is unused, each language keeps English's `$NAMES$` (each taking the same argument), `{slots}` and every plural family whole (the browser would fill a missing form with English's), and its `locale` is its folder's code; language matching and choosing; the setting kept over a restart and refused for a code dm lacks; the remote page's language and catalogue routes. **Review:** seven independent reviewers over the whole change (the Rust side, i18n.js, app.js in three parts, the page with the extension, the checks), each finding then challenged by a verifier: 39 confirmed, about 25 distinct, all fixed. The worst: the extension's new `msg()` helper was hidden by parameters named `msg`, so with dm's helper missing a browser download would have stayed paused; Rust filled a value's own braces (a file named `a{error}.zip`); a catalogue's bare `<style>` between allowed tags would have become an element; the tooltip's count had no plural; the checks let a call's arguments differ from its key's `{names}`. A second review of the result (three reviewers, one verifier each) confirmed 8 of 9, all fixed with a negative control for each: a language changed elsewhere reloaded the window even with the Add dialog open or a browser download waiting, losing that download (the browser had already let it go); "As the system" couldn't be saved over a language this build lacks; zh-Hans-HK got no catalogue; the extension's plural picked a form by the language's rules for English's fallback text; and four holes in the checks (strings in `push()`, tables and function bodies; table labels' `{names}`; markup split by `${}`; extension names reached through a list). **Evidence:** every text the page shows with sample data (formatters, the list, each download's tabs and menu, 21 dialogs) dumped before and after: identical but for the new Language row. The extension's popup, old and new, shows the same text in six states; with a pseudo-catalogue every string changes, the number field moves within its sentence and decimals take a comma. **The languages** (a second commit): a catalogue each in `ui/i18n/`, with all 733 texts when written, 42 of them counts with each language's forms, and `_locales` for the extension (its store description within the 132-character limit). Each was written as numbered lines against the exported keys and built into the catalogue by a script that refuses a missing number, other `{names}`, tags or forms, and a line that lost the numbers or protocol names its English has (a line against the wrong key). "From" meant two things (where a server came from; a start time), so the schedule's two now have the context `hours`. More tests: every catalogue file is listed and reaches the Rust side (the tray, the tooltip's count, French's no-break space), the extension has a folder per language, and its description fits; negative controls for each. No test requires a catalogue to be complete, so a new English text shows in English until translated. Looked at in the preview, each language: no text left in English but names and shared words; found and fixed: the status bar's number box squeezed away by longer words, "Time left" cut off in three languages and the queue column's header in Chinese and Indonesian. The toolbar was wider than the default 1060 px window even in English (the search box off-screen, the upload speed cut), and longer words made it worse. It now shows its buttons' labels only while they fit (`fitToolbar`, measured with the labels in, on start and on resize) and icons alone, their tooltips saying the rest, when not: at 1060 px it fits in all eight languages, at 1400 px each keeps its labels, and down to about 900 px it still fits (the search box shrinking); narrower, the speeds are cut as before.
- [ ] File-hosting sites with waits and captchas (JDownloader's plugins): probably never, as each site needs its own code.

dm's own additions stay ahead of all of them: every network at once, mirrors, per-network caps and mobile data kept for what needs it.

## 26. Next step

0. Tier 2 of section 25, in its order (tier 1 is done).

1. Find out why the last ~1 s of the combined run was still slow. Wi-Fi's ~6 Mbit/s connections are ~7× slower than the phone's, so the step-aside rule should already have kept them off the final chunks. A per-chunk timeline of a real run (who took which chunk, when it finished) would show it; measuring any fix needs several real pairs, since one pair is within the phone's noise. Also still to try: `--remember-speeds` and `--steady-ramp` against the defaults.
2. Mirrors: parking is confirmed on the phone (section 12). A parked server is only brought back when its network has no other server; bringing it back when the fast server slows down a lot would need a fresh measurement of it. Two similar mirrors on the phone didn't add up, because the per-network connection budget is the limit (section 12). Next:
   - done in section 14: no rebalancing while a server waits for its first data; the budget grows with the servers in use, capped at twice the base;
   - re-measure on the phone with a larger file.
3. ~~Use IPv6 too: both networks here have public IPv6 addresses, and dm is IPv4-only so far.~~ Done for HTTP(S) (2026-12-12). Each network stays one link (budgets, speeds, caps, the step-aside rule and `metered` are all per link; a second link per network for IPv6 would have split or doubled all of them). `LinkInfo::ipv6` is the address the network's IPv6 connections come from: a global one (2000::/3) that is neither deprecated, tentative nor duplicated, the temporary (privacy) one first, as the system itself would pick (netdev's per-address flags: Windows' suffix origin "random", Linux's and macOS's temporary flag), and only when the interface has an IPv6 gateway. It is read whenever networks are listed, so a rotated temporary address is followed. `Link::ipv6` carries it, and the link's HTTP client binds IPv4 connections to the IPv4 address and IPv6 ones to the IPv6 address. reqwest can't do that (`local_address` takes one address, and hyper-util then drops the other family's addresses), so `patches/reqwest` is reqwest 0.13.5 with a `local_addresses(v4, v6)` (marked "dm patch") that sets hyper-util's own `set_local_addresses`. hyper-util then does Happy Eyeballs per connection: the resolver's first address's family first, the other 300 ms later if nothing has connected; `FamilyResolver` puts IPv6 first. So each connection and each redirect picks for itself, and a server or network whose IPv6 is broken costs at most 300 ms per new connection, or nothing when IPv6 is refused at once; an IPv6 address that went away fails to bind at once and IPv4 takes over. Choosing one family per download instead was rejected: requests follow redirects every time, and a redirect from a host with IPv6 to one without would have failed. Left on IPv4, deliberately: anything through a proxy (the proxy is reached as before), FTP and SFTP and SOCKS (`connect.rs` uses `local_ip` alone; FTP's PASV only gives IPv4 addresses), and Android (connections go through dm's own proxy, IPv4 in `pinned.rs`). `dm ifaces` shows each network's IPv6 address; here Wi-Fi's is the temporary one Windows itself uses. Tests on the loopback (`::1` and 127.0.0.1 standing for a network's two addresses; CI has `::1` but no IPv6 to the internet): a server with only IPv6 is reached with it and not without it; a connection from an address the machine doesn't have fails (so connections are bound); IPv4 takes over within 2 s when IPv6 is refused and when the IPv6 address has gone; IPv6 is first when the server has both; the resolver's order; the address chosen (temporary over stable, no deprecated, link-local or ULA, none without a gateway); IPv6 off with a proxy or unpinned. Negative controls, each caught: the client not given the IPv6 address, the patch not reaching the connector, only IPv6 bound, nothing bound, IPv4 first, the resolver giving IPv6 to an IPv4-only client (hyper-util also drops it, so this one is caught only by the resolver's own test), IPv6 through a proxy, a deprecated address, the stable address before the temporary one, IPv6 without a gateway, the discovered address not put on the link. Over Wi-Fi for real: `dm get https://api64.ipify.org` came back with Wi-Fi's temporary IPv6 address, and https://api.ipify.org (IPv4 only) still worked, with the IPv4 address. Not tried: a network whose IPv6 is broken in the real world, two networks both on IPv6 at once (the phone's needs its data), Linux and macOS (their pinning by interface covers both families), and torrents, which already had IPv6 (section 25).
4. ~~Know which networks are metered, and never send endgame duplicates or optional work over them.~~ Done (2026-12-12). `LinkInfo::metered` is what the system says: on Windows the cost of the connection profile each adapter is connected with now (Windows.Networking.Connectivity: fixed or variable, or roaming, or over its data limit, is metered; it keeps a profile per Wi-Fi network ever joined, so only connected ones count, and it marks some phone hotspots metered on its own, which the adapter-name guess never could), on Android the network's lack of NET_CAPABILITY_NOT_METERED, on Linux NetworkManager's `GENERAL.METERED` ("yes" or a guessed yes; its guessed "no" says nothing), asked at most every 10 s; macOS isn't asked. The app counts a network as metered when the system says so or it looks like a phone's (`metered()`), and its links carry `Link::metered`. The engine then makes no endgame copy over a metered link, except to rescue a chunk that has had no byte at all for 2 s (the connection may be dead; without it such a download waited for the 30 s read timeout, 320 s in the test with the rule removed). What it already did not waste stays as it was: each network's first request is its own first work, and taking over a slow request's end cuts that request rather than copying it. Optional work stays off metered networks as it did off phones: torrents, feeds and searches, mirror lookups and server tests while another network is on (tests only when asked otherwise), remote control from other devices. The network card says "metered" (the system's word, in each language) where it doesn't already say "mobile"; the CLI's list says "metered" or "not metered". Tests: NetworkManager's answers, Windows' GUIDs with and without braces, a metered network's links, the endgame without copies (the same run unmetered copies 80 KiB, so the scene does call for one) and with the rescue, the app's torrents, lookups, links and remote control beside an unmetered network and alone; negative controls for each. Not tested on a network Windows calls metered with the app running, nor on Android or Linux.
5. Desktop app (sections 13–14, 16–20): a real code-signing certificate, and submitting the extension to the Chrome, Edge and Firefox stores (both need the publisher's accounts). ~~Caps could also learn from the adapter's own counter instead of a fixed 94%.~~ Done (2026-12-12): every second (`Cap::meter`, `METER_EVERY`) the app reads the byte counter (received plus sent) of each capped network's adapter (`dm_core::adapter_counters`, netdev's per-interface statistics: Windows' interface table, Linux's sysfs, macOS's interface list; matched by the device name discovery gives). In a second in which dm brought data in over that network, what is spent is put right to what the adapter counted in that second (never below the data itself), so the cap counts what the carrier sees: headers, acknowledgements going up, and anything else on the network at that moment. Seconds in which dm brought nothing aren't charged: other programs' use of the network on their own isn't dm's. The overhead the adapter shows is learnt (seconds with at least 256 KiB of data; the first measure as it is, then a running average 3:1; at most 30%, so a burst of someone else's traffic can't stop dm far too early) and `Budget` charges it on every byte as it arrives (`Budget::set_overhead`, in thousandths), so the soft stop between two readings is right too: requests are sized by `Budget::room()`, the data that still fits with its overhead, not by what is left of the limit. Without that, a fast download would run into the cap by up to a second's overhead (6% of 20 MB/s is 1.2 MB) and be cut off. With a counter, dm stops at 98% of a cap (`STOP_AT_PERCENT_COUNTED`; the 2% covers the counter being up to a second behind and a carrier counting a little differently); without one (no device, Android untried) it stops at 94% as before, and goes back to it if the counter goes away. A network that was out of data at 94% comes back when its counter appears. A counter that goes backwards (the adapter came back) or a new day or month starts the measure again. The overhead learnt is kept in `queue.json` with the cap. The card's tooltip says the real percentage, and the cap dialog explains it, in all eight languages. For real here, over Wi-Fi only: 20,000,000 bytes from Cloudflare's speed test, twice; Windows' counter for the Wi-Fi adapter rose 2.3% and 3.6% more than dm's count (Wi-Fi's own background traffic included). Tests: the engine sizing requests so data and overhead end at the cap; the meter putting spent right, learning and averaging, idle seconds, an adapter counting less than dm, a counter going back, a new day, too little to learn from, the 30% bound, 98% and back to 94%, a cap reached once a chunk and its overhead no longer fit; the app reading the right adapter (by device), the overhead kept across a restart, a network out of data at 94% coming back. Negative controls, each caught: requests sized by what is left of the limit rather than by the room (caught once the test's cap left more than a chunk by the limit but less with its overhead, and only one network could fill it; with whole chunks and a second network the first version of the test missed it), the overhead not charged with the data, no correction, idle seconds counted, an adapter counting less taking data away, a new period keeping the old measure, learning from too little, no bound, 94% kept with a counter, 98% kept without one, reached ignoring the overhead, the counter looked up by name rather than device, the overhead not kept, a counter that went back charged anyway. Not covered by a test: that a network coming back restarts running downloads (the same path as raising a cap, which is tested). Not tried with the phone (it needs its data), on Linux or macOS machines, nor on Android.
6. BitTorrent (sections 15, 19): ~~peers spread over several networks, with uploads kept off mobile ones~~; a per-torrent network choice. Done (2026-12-13), the first part: one librqbit session still (two sessions on one torrent would fight over its files), with the network chosen per connection to a peer. **What stays on the torrents' own network** (the first turned-on, connected, unmetered one with data left, as before): the listener (IPv4 and IPv6), the DHT, HTTP and UDP trackers, uTP, local discovery, UPnP and PCP/NAT-PMP, feeds and searches. If only metered networks are left, torrents wait as before. **The others** (`Manager::torrent_paths`): every other turned-on, connected network with data left that isn't metered, and, only if Settings → "Torrents on metered networks" is ticked (off at first), the metered ones and phone or mobile connections too. Each is a `librqbit::DmPath` (name, interface to bind, local address, upload allowed, IPv6) given to the session with `Session::dm_set_paths`; the list is worked out on every pump, and a change doesn't restart anything: a network dropped from it (turned off, out of data, gone) has its connections closed at once (its `CancellationToken`), and one that stays keeps them. Only a change of the own network restarts torrents, as before. **Each outgoing connection** (dm patches in `stream_connect.rs` and `peer_connection.rs`) goes out of the network with the fewest connections open now, taking turns among equals; IPv6 peers only over networks with IPv6; the others are TCP only (uTP's socket is the listener's, on the own network) and bind both the interface (as the session does) and the network's IPv4 address (`ConnectOpts::dm_source_ip`, a dm patch to librqbit-dualstack-sockets, which also lets loopback tests tell 127.0.0.1 from 127.0.0.2). A network whose connections fail five times in a row rests for 30 s: the leak check below showed why (one with no way out has 0 connections open, so nearly every new connection was given to it). Incoming connections are on the own network. **Download only:** a peer reached over a network that doesn't upload is never sent Unchoke (librqbit unchokes every peer at once otherwise), a Request from it is dropped without closing the connection (it may still bring data), and super-seeding offers it nothing. Choked peers reciprocate less under tit-for-tat, so what a metered network adds will come mostly from seeders and optimistic unchokes: to be measured, not promised. **Counting:** each torrent counts bytes in (every block, wanted or not) and out per network (`TorrentStateLive::dm_net_bytes`); the snapshot gives each network's share, speed and connections, the job shows one row per network, each peer in the details shows its network, and each network's cap is charged its own share, both ways. **Caps aren't overshot by requests in flight:** librqbit keeps up to 128 requests of 16 KiB per peer in flight, and dm charges once a second, so a fast phone could have gone several MB past its cap. Now each network has a room (`Session::dm_set_room`, set from its cap's `Budget::room` when the session starts, when the networks change, and every second): a block is asked for only if it fits, what is asked and not yet received counts against it, and a requester waits (250 ms steps) while there is none; other peers can take its piece meanwhile. This holds for the own network's cap too. **Interface:** the checkbox and a note in Settings, the torrent dialog's line ("Torrents run over Wi-Fi, and reach peers over Ethernet, Phone (download only) too."), the network badges' tooltips when the setting is on, and the dialog's paragraph; 7 new texts and 2 changed ones in all 7 languages. **Tests** (loopback, 6 new): two unmetered networks both bring data from two seeders and each is counted; over a metered one a hand-written peer that asks for a block while choked is never unchoked or sent it, while the same peer over the own network is; with the setting off no connection comes from the metered network's address; turning a network off closes its peer at once while the other stays, and the peer list and per-network rows name each; a capped network brings no more than its cap's room (and its cap is charged) while the rest comes over the other; a network whose connections fail gets five tries and then rests. 308 tests in all; clippy clean on desktop and Android. **Negative controls:** 18, 16 caught: always unchoking; serving requests on download-only networks; always the own network; no source address; metered networks uploading; the setting ignored; the network's cancellation ignored; a dropped network not cancelled; no room check; only the own network's cap charged; peers' network not shown; no per-network byte count; networks not given to a new session; connection counts off; picks ignoring rests; failures not noted. Not caught: in-flight requests not subtracted from the room (on loopback no refresh falls while requests are in flight; on a real cap the network is also dropped once less than a chunk of room is left), and rooms not set again when a network joins mid-run (they are set when the session starts and every second). **Real check** (Wi-Fi only, the phone not connected): `DM_ALSO=11:192.168.56.1 cargo run -p dm-app --example torrent_probe -- 4 <Wi-Fi IPv4> <Sintel magnet> 60 <folder>` (the VirtualBox host-only adapter, with no way out, as a download-only second network): Wi-Fi brought 57 MB from 9–10 peers in 64 s, and the host-only network never had a peer or a byte, so its connections failed rather than leaking out over Wi-Fi. **Measured with the phone** (2026-12-13, up to 200 MB of its data allowed; 124.9 MB used by its adapter's count): three pairs of 40 s runs of Sintel (129 MB), alternating Wi-Fi alone and Wi-Fi plus the phone as a download-only network (`DM_ALSO=5:<phone IPv4> DM_ALSO_ROOM=55000000`, the probe built optimised in its own target folder), each run from an empty folder. Done after ~42 s, Wi-Fi alone vs with the phone: 103.5 vs 116.6 MB, 111.0 vs 116.7, 122.2 vs 117.8: +4% on average, one pair worse, within the swarm's noise. The phone brought 34.4, 32.6 and 48.2 MB, but Wi-Fi's peers fell from 35–41 to 15–20: picking the network with the fewest connections gives the phone about half the peers, and here the swarm's peers were the limit, not Wi-Fi (about 22 Mbit/s), so the phone mostly took peers Wi-Fi would have used. The phone's adapter counted 6.5–11% more than the data (handshakes, bitfields and messages to choked peers). The Wi-Fi-only runs moved 2–5 KB on the phone's adapter (not dm's). Next: give a metered, download-only network connections only beyond what the own network keeps (for example, only once the own network has reached its peer limit, or only to seeders), and measure again; and try two unmetered networks. **Not tried:** Linux and macOS; super-seeding's skip on download-only peers has no test.
7. Android (section 22): run it on a phone; then a foreground service for downloads in the background, share-to-dm for links, and torrents once their sockets can be pinned.
8. Linux and macOS (section 21): a run on real machines with two networks, and the packages from the release workflow tried on them.
