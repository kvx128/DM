# dm on Linux and macOS

dm builds and runs on Linux and macOS from the same code as on Windows. CI (`.github/workflows/ci.yml`) builds, tests and lints it on Ubuntu and Windows on every push, and on macOS once the repository is public (macOS runners are free only for public repositories).

## Building

Linux needs the WebKitGTK and tray libraries Tauri uses:

```
sudo apt install build-essential libwebkit2gtk-4.1-dev libxdo-dev libssl-dev libayatana-appindicator3-dev librsvg2-dev
cargo build --release -p dm-app -p dm-host -p dm-cli
```

macOS needs only the Xcode command-line tools (`xcode-select --install`).

The binaries are `target/release/dm-app` (the app), `dm-host` (the browser helper) and `dm` (the command line). Keep `dm-app` and `dm-host` in the same folder.

## Using several networks

On Windows a connection's source address picks the network. Linux and macOS route by destination instead, so dm also pins each connection to the network's interface by name:

- Linux: `SO_BINDTODEVICE`. Since Linux 5.7 this needs no special permission. Older kernels need `CAP_NET_RAW`: `sudo setcap cap_net_raw+ep target/release/dm-app`.
- macOS: `IP_BOUND_IF`, which needs no permission.

Torrents are pinned the same way: their own network (one that isn't a phone) keeps the listener, DHT and trackers, and each connection to a peer is pinned to the network it goes out of.

Phone tethering is recognised so torrents and extra work stay off it:

- Linux: by the interface's kernel driver (`rndis_host`, `cdc_ether`, `cdc_ncm` for Android phones, `ipheth` for iPhones, `qmi_wwan` and `cdc_mbim` for modems), or a name starting with `usb`, `wwan`, `wwp` or `rmnet`.
- macOS: by the service name, such as "iPhone USB".

## The browser extension

Register the browser helper for your user:

```
scripts/install-native-host.sh target/release/dm-host
```

This writes `app.dm.host.json` into the native-messaging folder of each installed browser:

- Linux: `~/.config/google-chrome`, `chromium`, `microsoft-edge`, `BraveSoftware/Brave-Browser` and `vivaldi`, each under `NativeMessagingHosts`, and `~/.mozilla/native-messaging-hosts` for Firefox.
- macOS: the same browsers under `~/Library/Application Support/…/NativeMessagingHosts`, and `~/Library/Application Support/Mozilla/NativeMessagingHosts` for Firefox.

Copies also go next to `dm-host`, which reads the allowed extension IDs from them. To allow store IDs, add them to those copies and to the browsers' files.

Remove the registration with `scripts/install-native-host.sh --remove`.

Firefox installed as a Snap or Flatpak runs in a sandbox and may not be able to start dm-host (untested). If the extension says dm's helper isn't installed, try Firefox from the distribution's own package or from mozilla.org.

The app and `dm-host` talk over a socket only you can use: `$XDG_RUNTIME_DIR/dm-app-<user>.sock` on Linux, and the per-user temporary folder on macOS.

## Not there yet

- Installers: the release workflow builds a `.deb`, an AppImage and a portable tarball for Linux, and a `.dmg` for macOS (docs/distribution/releases.md). The macOS build is signed ad hoc, not with an Apple Developer ID, so Gatekeeper asks before the first run.
- .torrent files and magnet links aren't registered with the system, so opening one doesn't start dm.
- Cookies a browser hands over for a download aren't kept across restarts. Windows seals them with DPAPI; the Linux and macOS equivalents (Secret Service, Keychain) aren't wired up, so they last until dm closes.
