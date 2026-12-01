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
- **Standard features:** DHT, PEX, local peer discovery, trackers (HTTP/UDP), uTP, protocol encryption, UPnP/NAT-PMP port mapping per network, BitTorrent v1 + v2 hashes.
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

## 9. Milestone 0 results (2026-12-01, Windows 11, `spikes/bind-test.ps1`)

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
- **One request per run of chunks, not per chunk** (fixes the idle round trip between chunks): a worker claims a fair share of the pending chunks and fetches them with a single range request. An idle worker steals the back half of the longest run another worker has reserved; that worker stops (closes its connection) when it reaches the stolen part. N connections per network (`-c`, default 4); chunk size `--chunk-size` (default 4 MiB) is now only the bookkeeping/resume unit.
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

**Pinning proven (Milestone 0 complete).** `spikes/bind-test.ps1`: each network reached the internet from its own public IP (Wi-Fi 110.227.x, phone 152.56.x), and each adapter's byte counter rose by 102–104% of its own download only. Phone 112 Mbit/s, Wi-Fi 25 Mbit/s on Cloudflare.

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
- **The size of the gain is mostly phone noise, not Wi-Fi.** Wi-Fi carried 7–13% at 13–22 Mbit/s, which is its full capacity, so it adds at most ~15% on top of the phone. The phone's own speed swung from 66 to 236 Mbit/s within runs. What this proves is the target from section 12: combining no longer slows the fast network down, and the slow one contributes what it has.
- **Wasted bytes ≈ 4%.** The networks together received 139.2 and 139.0 MiB for a 133.6 MiB file: endgame duplicates and cut-off stolen runs.
- **Phone-only settled at 2 connections**, while in run 2 the same phone ramped to 3 and peaked at 236 Mbit/s. On a network whose speed jumps around, the "+10% or stop" ramp test can stop early by chance.
- **Resuming across CDN edges is safe.** kernel.org sends no ETag, so dm validates with `Last-Modified`, and both edges serving us (Wi-Fi: `BOM`, phone: `KTU` this time) report the same `Last-Modified` and length. No download restarted.

Mobile data used in total so far: roughly 2 GB (this benchmark ≈ 545 MB).

## 12. Next step

1. Make ramping less sensitive to noise: for example, compare speeds averaged over 2–3 s instead of one interval, or allow one more try before stopping.
2. Use IPv6 too: both networks here have public IPv6 addresses, and dm is IPv4-only so far.
3. Reduce the ~4% of bytes wasted on endgame duplicates and cut-off stolen runs. This matters most on metered mobile data. For example, don't duplicate onto a metered network, or stop the request at the chunk boundary instead of cutting the connection.
4. Then Milestone 3 (desktop app) or Milestone 4 (BitTorrent).
