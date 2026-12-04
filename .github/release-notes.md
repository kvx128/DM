dm {version}: a download manager that uses every network at once (built from {commit}).

## Downloads

| System | Installer | Portable (no install) |
|---|---|---|
| Windows 10/11, x64 | `dm-windows-x64-setup.exe` | `dm-windows-x64-portable.zip` |
| Linux, x86_64 | `dm-linux-amd64.deb` (Debian, Ubuntu) | `dm-linux-x86_64.AppImage`, `dm-linux-x86_64-portable.tar.gz` |
| macOS, Apple silicon | `dm-macos-arm64.dmg` | `dm-macos-arm64-app.zip` |

The Windows and Linux portable downloads include `dm`, the command-line tool. `SHA256SUMS` lists every file's checksum.

**Browser extension** (Chrome, Edge, Brave, Firefox):
- `dm-browser-extension.zip`: the extension folder, for installing by hand (below). The installers already include it.
- `dm-extension-chromium-store.zip` and `dm-extension-firefox.xpi`: packages for the browser stores, not for installing by hand.

## Before you run it

These builds aren't signed with a paid certificate yet, so your system warns about them:

- **Windows**: SmartScreen says "Windows protected your PC". Choose *More info*, then *Run anyway*.
- **macOS**: after copying dm to Applications, run `xattr -dr com.apple.quarantine /Applications/dm.app` once, or open it with right-click → *Open*.
- **Linux**: make the AppImage runnable with `chmod +x dm-linux-x86_64.AppImage`. The AppImage and tarball need WebKitGTK 4.1 (`libwebkit2gtk-4.1-0`), which most desktops have.

## Connecting the browser extension

1. **Register dm's browser helper.** The Windows installer does this. On Linux and macOS, run once:
   - `.deb`: `sh /usr/lib/dm/install-native-host.sh /usr/bin/dm-host`
   - Linux tarball: `./install-native-host.sh` in its folder
   - macOS: `sh /Applications/dm.app/Contents/Resources/install-native-host.sh /Applications/dm.app/Contents/MacOS/dm-host`
2. **Load the extension.**
   - **Chrome, Edge, Brave**: open `chrome://extensions` (`edge://extensions`), turn on *Developer mode*, choose *Load unpacked* and pick the extension folder. It is in `%LOCALAPPDATA%\dm\extension` after installing on Windows, `/usr/lib/dm/extension` from the `.deb`, `dm.app/Contents/Resources/extension` on macOS, or `dm-extension` from `dm-browser-extension.zip`.
   - **Firefox**: until dm is on addons.mozilla.org, open `about:debugging` → *This Firefox* → *Load Temporary Add-on* and pick `dm-extension-firefox.xpi`. It stays until Firefox restarts.

## Portable copies

The portable zip and tarball keep dm's download list and settings in a `data` folder next to the program, as long as `portable.txt` is there. Without the installer they don't open .torrent files and magnet links, and on Windows the browser extension can't reach them. The AppImage keeps its data in your profile, like an installed dm.
