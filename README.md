<div align="center">

<img src="crates/dm-app/icons/icon.png" alt="dm" width="96" height="96">

# dm

**A download manager that uses every network at once.**

Wi-Fi, Ethernet and your phone's mobile data, together on one file, with caps that keep mobile data under control.

[![CI](https://github.com/kvx128/DM/actions/workflows/ci.yml/badge.svg)](https://github.com/kvx128/DM/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/kvx128/DM?label=release)](https://github.com/kvx128/DM/releases/latest)
![Platforms](https://img.shields.io/badge/platforms-Windows%20%7C%20Linux%20%7C%20macOS%20%7C%20Android-informational)

[Download](#download) · [Features](#features) · [How it works](#how-it-works) · [Build from source](#build-from-source) · [Documentation](#documentation)

<img src="docs/images/screenshot.png" alt="dm's window: downloads split across two networks, a torrent, the network cards and the scheduler" width="860">

<sub>The window with sample downloads. Each progress bar is coloured by the network that carried each part.</sub>

</div>

---

## Download

| Platform | Installer | Portable (no install) |
|---|---|---|
| **Windows** 10 / 11 (x64) | [dm-windows-x64-setup.exe](https://github.com/kvx128/DM/releases/latest/download/dm-windows-x64-setup.exe) | [dm-windows-x64-portable.zip](https://github.com/kvx128/DM/releases/latest/download/dm-windows-x64-portable.zip) |
| **Linux** (x86_64) | [dm-linux-amd64.deb](https://github.com/kvx128/DM/releases/latest/download/dm-linux-amd64.deb) (Debian, Ubuntu) | [AppImage](https://github.com/kvx128/DM/releases/latest/download/dm-linux-x86_64.AppImage) · [tar.gz](https://github.com/kvx128/DM/releases/latest/download/dm-linux-x86_64-portable.tar.gz) |
| **macOS** (Apple silicon) | [dm-macos-arm64.dmg](https://github.com/kvx128/DM/releases/latest/download/dm-macos-arm64.dmg) | [dm-macos-arm64-app.zip](https://github.com/kvx128/DM/releases/latest/download/dm-macos-arm64-app.zip) |
| **Browser extension** (Chrome, Edge, Brave, Firefox) | Included with the installers | [dm-browser-extension.zip](https://github.com/kvx128/DM/releases/latest/download/dm-browser-extension.zip) |
| **Android** | Not released yet: [build it from source](docs/platforms/android.md) | |
| **iOS** | Not built yet: [what it would take](docs/platforms/ios.md) | |

All files, with their checksums (`SHA256SUMS`), are on the [Releases](https://github.com/kvx128/DM/releases) page. The Windows and Linux portable downloads also contain `dm`, the command-line tool.

> [!NOTE]
> The builds aren't signed with a paid certificate yet, so Windows SmartScreen and macOS Gatekeeper warn before the first run. The [release notes](https://github.com/kvx128/DM/releases/latest) say how to get past each warning, and how to connect the browser extension.

## Features

### Every network at once

- **One file, several networks:** dm downloads the same file over every usable network at the same time: Ethernet, Wi-Fi, a phone's USB tethering or hotspot, a second adapter. Each connection is pinned to its network, so traffic never slips onto another route.
- **Faster links take more of the work.** The file is shared out in small pieces. A network that finishes its piece takes the next one, or half of what a slower network still has queued.
- **No waiting for the slowest link:** near the end, a piece stuck on a slow network is also fetched on a fast one, and the first copy to arrive wins.
- **Connections per network adapt:** dm opens another connection only while it makes that network faster.
- **Rate-limited servers are handled:** HTTP 429 back-off and per-address limits are detected, so a server that caps each connection still gets the most out of every network.
- **Turn networks on and off** while downloading. Running downloads move to the remaining networks and carry on from where they were.
- **IPv6 too:** on a network that has an IPv6 address and an IPv6 route, HTTP and HTTPS connections go over IPv6 to servers that have it, still pinned to that network, and over IPv4 if IPv6 hasn't connected within 300 ms. FTP, SFTP, proxies and Android stay on IPv4 for now.

### Safe and resumable

- **Resume after anything:** a pause, a crash, a restart or a lost network. Progress is kept in a journal next to the partial file.
- **Expired links:** give a download a fresh address and it carries on from where it was, if the server's file is the same.
- **Tries again by itself:** a download that fails on a server or network error is tried again five times, from 10 seconds to 5 minutes apart, from where it got to.
- **Never mixes two versions of a file:** every request carries `If-Range` with the server's version tag. If the file changes on the server, dm starts over instead of stitching old and new together.
- **SHA-256 checking:** dm finds published checksums by itself, or you paste one, and checks the finished file against it.

### Several servers at once (mirrors)

- One download can use several servers serving the same file. Every network downloads from every server, and connections move towards the faster ones.
- **Finds mirrors by itself:** from Metalink files, `Link: rel=duplicate` and `Digest` headers, published `.sha256` / `SHA256SUMS` files, and built-in mirror lists for Alpine, Debian, Ubuntu, Arch Linux and kernel.org. You can edit the lists.
- Servers that send a different file, refuse ranges or crawl along are dropped or set aside automatically. One set aside is tried again if the faster servers slow down a lot.

### Mobile data under control

- **Phone connections are recognised:** USB tethering on Windows, Linux and macOS, and mobile data on Android. So are networks the system calls metered (a Wi-Fi network marked metered, a phone's hotspot): only the download itself goes over them, never mirror lookups or the extra copies dm sometimes makes to finish sooner, and torrents only if you allow it. Every network has its own switch.
- **Data caps per network:** a limit per day, per month from a chosen day, or until you reset it. dm counts the protocol overhead your carrier also counts (headers, acknowledgements) from the network adapter's own counter, so it stops at 98% of the cap (94% where the system has no counter), and moves the rest of the download to other networks.
- **Mobile data is spared optional work:** torrents don't use it unless you allow it, and dm prefers another network for its own lookups, such as finding mirrors.
- Data used is counted per network and kept across restarts.

### A full download manager

- **Queue:** 1–4 downloads at a time, in an order you set (move to the top, up, down, to the bottom); pause, resume, retry, remove; pause all and resume all. After a restart, downloads come back paused, so nothing uses data until you say so.
- **Organised:**
  - filters by state, kind and category (video, music, documents, compressed, programs, disk images, pictures);
  - tags of your own on downloads and torrents (several each), to filter and search by;
  - search, sortable columns and multi-select;
  - a context menu and keyboard shortcuts;
  - a history of removed downloads (the last 1000), to find one again and add it back.
- **Unpack and scan when done:** finished web downloads can be checked with a virus scanner (Windows Defender, ClamAV, or a program you name) and unpacked into a folder beside them: zip, 7z, tar with gz, bz2, xz or zstd, single compressed files, and RAR through 7-Zip or unrar if installed. Nothing is overwritten, an archive can't write outside its folder, archive bombs are stopped, and a file the scanner flags isn't unpacked. Both are settings, off at first; right-click a finished download to scan or unpack it at any time.
- **Files on a web page (site grabber):** give dm a page's address and it lists the files the page links to (links, images, video and audio), by kind, to tick and add in one go; a name filter takes words or patterns such as `*.pdf`. It can also look in the pages that page links to on the same site (up to 30). The page is read over a network that isn't the phone, with the site's login if dm has one. Add dialog → From a web page…, or Ctrl+Shift+G; `dm grab` lists them on the command line.
- **Export and import the list:** save the download list to a file and read it back, on this computer or another (torrents included, with the files you picked). Logins and cookies aren't in the file. Import also takes a text file of links, one per line; what it adds is paused.
- **Details per download:** speed, time left, and bytes per network and per server.
- **Your folders:** choose the download folder, and optionally a folder per category inside it, as IDM does. Right-click → Move to… moves a download to another folder, finished or not; one that is downloading stops, moves and carries on.
- **Speed limits:** one for all web downloads together, one per download, and download and upload limits for torrents. Changes apply at once.
- **Slow mode:** a second set of speed limits, switched from the status bar or at set times (say, office hours).
- **Site logins:** for servers that ask for a user name and password, dm keeps a login per site (sealed for your user account: with Windows' own protection, or with a key kept in the GNOME Keyring or KWallet on Linux and in the Keychain on macOS) and sends it to that site only, never to mirrors. A download that needs one says so; right-click → Log in to this site.
- **Proxy:** web downloads can go through an HTTP, HTTPS or SOCKS5 proxy, with a login, on every network or only some. Each network still reaches the proxy over itself.
- **Scheduler:** allow downloads only in a daily time window (for example 23:00–06:00 for a night-time data offer), and when the queue is done, quit dm, or put the computer to sleep or shut it down (after a minute's warning you can cancel).
- **Notifications** when a download finishes or fails.
- **Tray:** closing the window keeps dm downloading in the tray, with pause all, resume all and quit. dm can start when you sign in, in the tray.
- **Video streams (HLS and DASH):** paste a `.m3u8` or `.mpd` address and dm downloads its segments over all your networks and joins them into one `.ts`, `.mp4` or `.webm` file. Pick the quality in the add dialog; segments encrypted with a plain AES-128 key are decrypted; an interrupted stream resumes. Sound kept as a separate stream is joined with ffmpeg if you have it installed, otherwise saved beside the video. When the sound comes in several languages, pick one in the add dialog (`dm get --audio fr`). A DASH stream stitched from several parts (such as ads or chapters) is joined into one file with ffmpeg; without ffmpeg it is refused. Live streams and DRM-protected streams are refused.
- **FTP:** `ftp://` addresses download like web ones: in pieces over every network at once (each connection, data ones too, pinned to its network), resumed after an interruption, checked against a SHA-256. A login in the address is taken out of it and kept sealed with the download. A server that takes only a few connections gets only those. FTPS isn't supported.
- **SFTP:** `sftp://` addresses (`sftp://host/path`, or `sftp://host/~/path` from your home folder) download the same way, over SSH. A server's host key is remembered the first time and checked every time after (with your `~/.ssh/known_hosts`); a changed key stops the download and says which line to remove if the change was meant. It logs in with the password in the address or saved for the site, else with your SSH keys in `~/.ssh` that have no passphrase.
- **Quick to add:** paste a link with Ctrl+V, or drop a `.torrent` file on the window. Paste many links at once, or a numbered range such as `photo[001-120].jpg`. Copy a link to a file in any program and dm offers to download it. File names never clash with existing files.
- **Remote control:** open dm's own page in a browser on this computer, or on a phone or laptop at home, with a password (off until you turn it on in Settings). In a narrow browser window the sidebar folds away behind the toolbar's first button. On a phone's screen the list is a column of cards, tapping one opens its details, and a long press opens its menu, where Select lets taps pick several downloads at once. Other devices connect from private addresses only, never over a phone or mobile connection. It is plain HTTP, so allow other devices only on a network you trust. Windows may ask whether to let dm through its firewall: allow it on private networks. Scripts can use the same API (`POST /api/<command>` with a token from `POST /api/login`).
- **Light and dark themes**, following the system.
- **Eight languages:** English, Spanish, Brazilian Portuguese, French, German, simplified Chinese, Russian and Indonesian, in the app, its tray and notifications, the remote-control page and the browser extension. Settings → Language picks one (the system's at first); the extension follows the browser's. The translations were written by Claude and haven't been checked by native speakers, so corrections are welcome.

### BitTorrent

- Magnet links and `.torrent` files, with a choice of which files to download, changeable later, and file priorities. DHT and trackers.
- **Sequential:** files download one after another, each from its start, so a video can be played while it downloads.
- **Seeding rules:** share until a ratio (1.0 by default) or for a time, per torrent and changeable later, with a default in Settings.
- **Check files again** and **ask for peers now**, from the right-click menu.
- **Details:** a torrent's peers, its pieces as a bar, and its trackers, which you can add and remove.
- **Move to another folder**, finished or while downloading.
- **A watch folder:** `.torrent` files saved there are added.
- **Search** for torrents on the sites you add: any site's RSS search address, or Jackett and Prowlarr (Torznab), all asked at once; results show size, seeders and leechers. dm comes with no sites of its own. Searches go over the torrents' network; a Jackett or Prowlarr on your computer reaches the sites over the system's own route.
- **Make a torrent** of your own file or folder, with trackers, web seeds and private if you like, and share it at once from where the files are; copy its magnet link.
- **RSS feeds:** rules (words a title must and mustn't have, which feeds, which folder) add matching torrents, each once; the rule dialog shows what matches before you save. Feeds are fetched over the torrents' network.
- **IPv6 peers and local peer discovery**, on the torrents' network only.
- **An IP block list:** the address of a list on the web (P2P, eMule .dat or CIDR lines, gzipped or not), updated weekly, or a file; peers at its addresses are left alone.
- **Protocol encryption** (MSE/PE): take encrypted peers, or prefer or require encryption; tested against libtorrent.
- **Super-seeding:** for a torrent you are first to share, each peer is offered one piece at a time, so more of it gets out sooner.
- **Fast resume:** after a restart a torrent checks a sample of its pieces, not every file, and the DHT's nodes are remembered.
- **Download and upload speed limits**, for all torrents and for each one.
- **A fixed port**, if you want one, which dm asks the router to forward (UPnP, PCP or NAT-PMP), on the torrents' network only.
- **Torrents over every network:** one network that isn't metered keeps the torrents' listener, DHT and trackers, and peers are spread over the others too, each connection going out of its own network. Metered networks and phone connections carry no torrent traffic unless you allow it in Settings; then torrents only download over them (peers there are never uploaded to), reach only the peers the other networks have no room for (up to half as many again), and only ask for what fits in the network's cap, so the cap isn't overshot. Each torrent can leave networks out (right-click → Networks…); the torrents' own network is always used.
- On Windows, the installer makes `.torrent` files and magnet links open in dm. What opened them before is restored on uninstall.

### Browser integration

- An extension for **Chrome, Edge, Brave and Firefox** hands downloads to dm, like IDM:
  - it catches downloads of 1 MiB or more (you can change the size);
  - it skips sites and file types you list;
  - it adds **Download with dm** to the right-click menu;
  - it sends magnet links and `.torrent` links to dm;
  - it lists the video streams (HLS and DASH) and video files a page plays, with their qualities and length; one click sends one to dm, with the page's cookies, Referer and Origin. Live and DRM-protected streams are shown but not offered.
- **Logged-in downloads work:**
  - the site's cookies, Referer and User-Agent go with the link, but only to that exact URL, never to a mirror;
  - cookies kept for later are encrypted so only your user account can read them (on Linux, when a keyring such as GNOME Keyring or KWallet is running and unlocked; otherwise they're kept only until dm closes).
- **Fails open:** if dm can't take a download, the browser keeps it and the popup says why.

### Portable mode

The portable zip and tarball keep everything (the download list, settings and torrent state) in a `data` folder beside the program while `portable.txt` is there. Nothing is written to your user profile, so you can carry dm on a USB stick.

### Command line

`dm` downloads over every network from a terminal:

```sh
dm ifaces                                      # list networks and whether dm can use them
dm get https://example.com/file.iso            # download over all usable networks
dm get URL -m MIRROR_URL --sha256 HASH         # add a mirror and check the result
dm get URL -i Wi-Fi -i Ethernet -c 8 -v        # chosen networks, 8 connections each, show decisions
dm get URL --limit 2M                          # at most 2 MiB/s over all networks together
dm get URL --proxy socks5h://127.0.0.1:9050    # through a proxy (http, https, socks5), user:pass@ if needed
dm get URL --timeline end.csv                  # every chunk's story, and who held up the end
dm grab https://example.com/files/ -t video    # list the video files a page links to (--deeper: its pages too)
```

Run `dm get --help` for every option, including `--remember-speeds` and `--steady-ramp` (gentler on mobile data).

## Measured

On Windows 11 with Wi-Fi plus a phone's USB tethering, a 140 MB file from `cdn.kernel.org`, in alternating runs:

| Networks | Time |
|---|---|
| Phone only | 16.7 s, 9.4 s |
| Phone + Wi-Fi | **6.1 s, 8.3 s** |
| Wi-Fi only (earlier the same day) | 47.1 s |

Both combined runs beat every phone-only run. The phone's own speed varies a lot, so how much faster depends mostly on the networks you have. More runs, including where combining didn't help at first and what was fixed, are in the [development log](docs/development/plan.md).

## Platforms

| Platform | Status |
|---|---|
| Windows | Main platform. Tested with real networks, the installer, tray, browser extension (Chrome, Edge, Firefox) and torrents. |
| Linux | Builds and passes tests in CI; packaged as `.deb`, AppImage and tarball. Not yet tried on a Linux desktop with two networks. |
| macOS | Builds and passes tests in CI; packaged as `.dmg`. Not yet tried on a Mac. |
| Android | Tested on a phone: one file over Wi-Fi and mobile data together, mobile data stopped at its cap. A layout of its own for the phone's screen, tried on an Android 16 phone. Share a link from another app to dm to download it. No torrents yet. |
| iOS | Not built; [requirements and limits](docs/platforms/ios.md). |

## How it works

```
browser extension ──▶ dm-host ──▶ dm-app   window, queue, caps, scheduler, torrents
                                    │
                                    ▼
                                 dm-core   download engine
                                    │
                  ┌─────────────────┼─────────────────┐
                  ▼                 ▼                 ▼
                Wi-Fi           Ethernet        phone tether
          (every connection is pinned to its own network)
```

- **Pinning a connection to a network:**
  - Windows: the source address;
  - Linux: `SO_BINDTODEVICE`;
  - macOS: `IP_BOUND_IF`;
  - Android: `android_setsocknetwork`, through a small proxy per network.
- **dm-core** is the engine. It shares the file between (network, server) sources, measures each one, and adjusts connections and request sizes as it goes.
- **dm-app** is a [Tauri 2](https://tauri.app/) app with a plain HTML/CSS/JS interface. Torrents use [librqbit](https://github.com/ikatson/rqbit), patched so its sockets bind to one network on Windows too (`patches/`).
- **dm-host** is the browser's native-messaging helper. It passes caught downloads to the running app over a local pipe or socket, and starts dm if needed.

## Build from source

You need [Rust](https://rustup.rs/) (stable). On Linux, also Tauri's libraries:

```sh
sudo apt install build-essential libwebkit2gtk-4.1-dev libxdo-dev libssl-dev libayatana-appindicator3-dev librsvg2-dev
```

```sh
git clone https://github.com/kvx128/DM.git
cd DM
cargo build --release -p dm-app -p dm-host -p dm   # the app, the browser helper, the CLI
cargo test                                          # engine, CLI and helper tests
cargo test -p dm-app                                # the app's queue tests
```

The release files are tested on each system before every release: see [Testing](docs/development/testing.md).

The programs are in `target/release/`. Installers are built with the Tauri CLI; see [releases](docs/distribution/releases.md). For the Android app, see [Android](docs/platforms/android.md).

## Project layout

```
crates/
  dm-core/      download engine: networks, scheduling, mirrors, caps, resume
  dm-app/       desktop and Android app (Tauri): queue, torrents, tray, UI in ui/
    installer/  installer settings and scripts for Windows, Linux and macOS
    gen/android Android project
  dm-host/      native-messaging helper for the browser extension
  dm-cli/       the `dm` command-line tool
extension/      browser extension (Manifest V3: Chrome, Edge, Brave, Firefox)
patches/        librqbit with dm's network-binding changes
scripts/        extension packaging and browser-helper registration; dev/ has test scripts
docs/           documentation (below)
.github/        CI, the release workflow and its release notes
```

## Documentation

| | |
|---|---|
| [Linux and macOS](docs/platforms/linux-macos.md) | Building, how networks are pinned, connecting the browser extension |
| [Android](docs/platforms/android.md) | How Wi-Fi and mobile data are used together, building, tested results |
| [iOS](docs/platforms/ios.md) | What an iOS version needs and what iOS allows |
| [Releases](docs/distribution/releases.md) | Making a release, what gets built, portable mode |
| [Code signing](docs/distribution/signing.md) | Signing the Windows installer |
| [Store listing](docs/distribution/store-listing.md) | Publishing the extension to the Chrome, Edge and Firefox stores |
| [Development log](docs/development/plan.md) | Design, decisions, every measured run and what was found |
| [Testing](docs/development/testing.md) | The tests, and what each release is checked for on Windows, Linux and macOS |
| [Privacy](PRIVACY.md) | What the extension and app do with your data |
