# Releases: installers and portable copies

`.github/workflows/release.yml` builds every download and puts it in a **draft** GitHub release. Nothing is public until someone publishes the draft; publishing creates the tag `v<version>`.

## Making a release

1. Raise `version` in `crates/dm-app/tauri.conf.json` (and the crates' `Cargo.toml` and `extension/manifest.json` if they should match).
2. On GitHub: Actions → **Release** → *Run workflow* on `main`.
3. Check the draft under Releases, then publish it.

Running it again for the same version replaces the draft's files. A version that is already published must be raised first.

## What it builds

| Runner | Files |
|---|---|
| windows-latest | `dm-<v>-windows-x64-setup.exe` (NSIS, per user), `dm-<v>-windows-x64-portable.zip`, and the browser extension: `dm-extension-<v>-chromium.zip`, `dm-extension-<v>-firefox.xpi` |
| ubuntu-22.04 | `dm-<v>-linux-amd64.deb`, `dm-<v>-linux-x86_64.AppImage`, `dm-<v>-linux-x86_64-portable.tar.gz` |
| macos-latest | `dm-<v>-macos-arm64.dmg`, `dm-<v>-macos-arm64-app.zip` (Apple silicon only) |

Plus `SHA256SUMS`, made from the files themselves. The notes come from `.github/release-notes.md`.

- Linux builds on Ubuntu 22.04 so the packages run on distributions with an older glibc.
- macOS runners use 10 times as many free minutes as Linux while the repository is private. So macOS is built only when the repository is public, or when the *macos* box is ticked.
- Windows builds are signed only if a certificate is set up as the secrets `DM_SIGN_PFX_BASE64` and `DM_SIGN_PFX_PASSWORD` (docs/signing.md). macOS builds are signed ad hoc (no Apple Developer ID), so Gatekeeper asks before the first run.

## Packaging settings

- Windows: `crates/dm-app/installer/bundle.json`.
- Linux: `installer/bundle-linux.json`; macOS: `installer/bundle-macos.json`.
  - `installer/sidecar.sh` builds dm-host and puts it where Tauri's `externalBin` expects it (`crates/dm-app/binaries/dm-host-<target>`, not committed). So the package installs dm-host next to dm-app.
  - `install-native-host.sh` and the host manifest templates go in as resources. Users run it once to connect the browser extension: `.deb` in `/usr/lib/dm/`, macOS in `dm.app/Contents/Resources/`.
  - These are separate files passed with `--config`, not `tauri.linux.conf.json`, which every `cargo build` would read.

## Portable copies

A portable copy is the programs plus `portable.txt` (`crates/dm-app/installer/portable.txt`). While that file sits next to dm-app, dm keeps everything in `data` beside it:
- the download list, settings and torrent state (`data/queue.json`, `data/torrents`);
- the web view's own files (`data/webview`).

So nothing goes in the user's profile; checked on Windows by running a copy from a fresh folder.

A portable copy can't receive downloads from the browser extension or open .torrent files and magnet links, since those are registered with the system by the installer. On Linux the tarball includes `install-native-host.sh` to connect the extension.

The AppImage isn't portable in this sense: it keeps its data in the user's profile, like an installed dm.
