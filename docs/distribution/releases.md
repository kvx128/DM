# Releases: installers and portable copies

`.github/workflows/release.yml` builds every download and puts it in a **draft** GitHub release. Nothing is public until someone publishes the draft; publishing creates the tag `v<version>`.

## Making a release

1. Raise `version` in `crates/dm-app/tauri.conf.json` (and the crates' `Cargo.toml` and `extension/manifest.json` if they should match).
2. On GitHub: Actions → **Release** → *Run workflow* on `main`.
3. Check the draft under Releases, then publish it.

Running it again for the same version deletes that draft and makes it again. A version that is already published must be raised first.

## What it builds

File names carry no version, so `https://github.com/kvx128/DM/releases/latest/download/<name>` (used in the README) always gets the newest published release.

| Runner | Files |
|---|---|
| windows-latest | `dm-windows-x64-setup.exe` (NSIS, per user), `dm-windows-x64-portable.zip` (with the `dm` command-line tool), and the browser extension: `dm-browser-extension.zip` (the folder as it is, for *Load unpacked*), `dm-extension-chromium-store.zip` and `dm-extension-firefox.xpi` (for the stores) |
| ubuntu-22.04 | `dm-linux-amd64.deb`, `dm-linux-x86_64.AppImage`, `dm-linux-x86_64-portable.tar.gz` (with `dm`) |
| macos-latest | `dm-macos-arm64.dmg`, `dm-macos-arm64-app.zip` (Apple silicon only) |

Plus `SHA256SUMS`, made from the files themselves. The notes come from `.github/release-notes.md`.

The extension folder keeps its `key` (the public half), which fixes its ID; dm-host accepts only that ID and the stores' IDs. The store packages have no key, so loaded by hand they get a random ID and dm-host refuses them.

- Linux builds on Ubuntu 22.04 so the packages run on distributions with an older glibc.
- macOS runners use 10 times as many free minutes as Linux while the repository is private. So macOS is built only when the repository is public, or when the *macos* box is ticked.
- Windows builds are signed only if a certificate is set up as the secrets `DM_SIGN_PFX_BASE64` and `DM_SIGN_PFX_PASSWORD` (docs/distribution/signing.md). macOS builds are signed ad hoc (no Apple Developer ID), so Gatekeeper asks before the first run.

## Packaging settings

- Windows: `crates/dm-app/installer/bundle.json`.
- Linux: `installer/bundle-linux.json`; macOS: `installer/bundle-macos.json`.
  - `installer/sidecar.sh` builds dm-host and puts it where Tauri's `externalBin` expects it (`crates/dm-app/binaries/dm-host-<target>`, not committed). So the package installs dm-host next to dm-app.
  - `install-native-host.sh`, the host manifest templates and the extension folder go in as resources: `.deb` in `/usr/lib/dm/`, macOS in `dm.app/Contents/Resources/`. Users run the script once to connect the browser extension.
  - These are separate files passed with `--config`, not `tauri.linux.conf.json`, which every `cargo build` would read.

## Portable copies

A portable copy is the programs plus `portable.txt` (`crates/dm-app/installer/portable.txt`). While that file sits next to dm-app, dm keeps everything in `data` beside it:
- the download list, settings and torrent state (`data/queue.json`, `data/torrents`);
- the web view's own files (`data/webview`).

So nothing goes in the user's profile; checked on Windows by running a copy from a fresh folder.

A portable copy can't receive downloads from the browser extension or open .torrent files and magnet links, since those are registered with the system by the installer. On Linux the tarball includes `install-native-host.sh` to connect the extension.

The AppImage isn't portable in this sense: it keeps its data in the user's profile, like an installed dm.
