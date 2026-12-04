dm {version}: a download manager that uses every network at once (built from {commit}).

## Which file

| System | Install | Portable (no install) |
|---|---|---|
| Windows 10/11 (x64) | `dm-{version}-windows-x64-setup.exe` | `dm-{version}-windows-x64-portable.zip` |
| Linux (x86_64) | `dm-{version}-linux-amd64.deb` (Debian, Ubuntu) | `dm-{version}-linux-x86_64.AppImage`, or `dm-{version}-linux-x86_64-portable.tar.gz` |
| macOS (Apple silicon) | `dm-{version}-macos-arm64.dmg` | `dm-{version}-macos-arm64-app.zip` |

macOS files are there only when the release was built for macOS. The browser extension for Chrome and Edge is `dm-extension-{version}-chromium.zip`; for Firefox, `dm-extension-{version}-firefox.xpi`. `SHA256SUMS` lists every file's checksum.

## Before you run it

These builds aren't signed with a paid certificate yet, so your system warns about them:

- **Windows**: SmartScreen says "Windows protected your PC". Choose *More info*, then *Run anyway*.
- **macOS**: after copying dm to Applications, run `xattr -dr com.apple.quarantine /Applications/dm.app` once, or open it with right-click → *Open*.
- **Linux**: make the AppImage runnable with `chmod +x dm-*.AppImage`. The tarball and AppImage need WebKitGTK 4.1 (`libwebkit2gtk-4.1-0`), which most desktops have.

## Portable copies

The portable zip and tarball keep dm's download list and settings in a `data` folder next to the program, as long as `portable.txt` is there. They don't connect to the browser extension or open .torrent files and magnet links: that needs the installer (Windows), or on Linux running `./install-native-host.sh` from the tarball's folder. The AppImage keeps its data in your profile, like an installed dm.

## Browser extension on Linux and macOS

After installing, register dm's browser helper once:

- `.deb`: `sh /usr/lib/dm/install-native-host.sh /usr/bin/dm-host`
- macOS: `sh /Applications/dm.app/Contents/Resources/install-native-host.sh /Applications/dm.app/Contents/MacOS/dm-host`
