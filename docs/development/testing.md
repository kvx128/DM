# Testing

dm has two kinds of tests:

- **Unit and integration tests** (`cargo test`) run on every push to `main`, on Windows, Linux and macOS ([ci.yml](../../.github/workflows/ci.yml)). They cover the engine, the queue, the CLI and the browser helper against local test servers.
- **Package tests** ([test-packages.yml](../../.github/workflows/test-packages.yml)) install the files a release ships and use them the way a person and a browser would. The release workflow runs them on the files it has just built and makes the draft only if they pass. They can also be run by hand on a published release: *Actions → Test packages → Run workflow*, with `latest` or a tag such as `v0.1.0`.

Two dm-app tests need a real network, so they run only when asked for, by hand (`cargo test -p dm-app -- --ignored`): a torrent session bound to the first network that isn't a phone (it sends nothing), and the DHT's nodes saved after a minute on the internet.

The package tests are in [scripts/test](../../scripts/test). They install software, replace dm's download list and end running copies of dm, so they refuse to run outside GitHub Actions unless `DM_TEST_ANYWAY=1` is set. Don't run them on a computer where dm is really used.

## What the package tests cover

Every test downloads one file (a release's `dm-linux-x86_64-portable.tar.gz`, a few MB) and compares it with what `curl` gets.

### All desktop systems: dm started the way the browser starts it

[smoke.py](../../scripts/test/smoke.py) talks to `dm-host` over native messaging, as Chrome does (a 4-byte length and JSON, one `dm-host` process per message):

1. `ping` while dm isn't running: `dm-host` answers itself.
2. `show`: `dm-host` starts the app next to it and waits for its pipe.
3. `ping`: the app answers with its version.
4. `download`: the app adds the download (the "ask first" setting is seeded off) and it arrives with the right SHA-256.
5. The finished download is in the app's `queue.json`, in the expected data folder.

### Windows ([windows-smoke.ps1](../../scripts/test/windows-smoke.ps1))

| Step | Checks |
|---|---|
| Portable zip | dm starts and downloads; its list and the web view's files are in the `data` folder beside it; nothing is written to `%LOCALAPPDATA%\app.dm.desktop` |
| Command line | `dm get` from the zip downloads the file intact |
| Started with the system | `dm-app --tray` keeps its window hidden, also when started that way again; opening dm shows it |
| Installer (`/S`) | the files in `%LOCALAPPDATA%\dm`; the native-messaging keys for Chrome, Edge, Chromium, Brave and Firefox point at a manifest whose `dm-host.exe` exists; magnet links open in dm |
| Installed dm | started from the installed `dm-host.exe`, downloads |
| Uninstaller (`/S`) | the files and keys are gone, and the "start with the system" entry; magnet links open in what opened them before |

Turning "start with the system" on and off (the Run key, the macOS launch agent, the Linux autostart entry) is a unit test in `dm-app` (`app::tests`) that only runs on CI, as it changes the user's sign-in programs.

### Linux ([linux-packages.sh](../../scripts/test/linux-packages.sh))

Runs in a clean `debian:12` container, under Xvfb and a D-Bus session. Installing the `.deb` with `apt-get` checks its dependencies.

| Step | Checks |
|---|---|
| Portable tarball | its files; dm starts and downloads; data stays beside it, nothing in `~/.local/share/app.dm.desktop` |
| Command line | `dm ifaces`, and `dm get` downloads the file intact |
| `install-native-host.sh` | writes Chromium's and Firefox's manifests with the right path and extension IDs; `--remove` deletes them |
| AppImage | starts (unpacked, as there is no FUSE) and answers on dm's socket |
| `.deb` | the files are where the docs say; dm starts from `/usr/bin/dm-host` and downloads |
| Browser extension | Chromium loads the extension from `/usr/lib/dm/extension`; a download started in the browser arrives through dm (its `queue.json` has it, finished), and the browser keeps no copy of its own |

### Linux, two networks ([linux-networks.sh](../../scripts/test/linux-networks.sh))

Two virtual links (veth pairs) between a client and a server network namespace, each with its own subnet and default route, limited to the same speed (40 Mbit/s). A small server ([range_server.py](../../scripts/test/range_server.py)) counts the bytes it sends to each client address.

1. `dm get` of a 48 MiB file: it arrives intact, each network carries at least 20% of it, and no other address appears (no traffic slips onto another route).
2. One network goes down three seconds into a download: dm finishes on the other.

### macOS ([macos-smoke.sh](../../scripts/test/macos-smoke.sh))

| Step | Checks |
|---|---|
| Disk image | mounts; `dm.app` has the app, `dm-host`, the registration script and the extension; its ad-hoc signature verifies |
| dm from `dm-host` | starts and downloads |
| `install-native-host.sh` | writes Chrome's and Firefox's manifests, without breaking the app's signature; `--remove` deletes them |
| App zip | unpacks to a signed `dm.app` |

## Not covered yet

- **Two real networks** (Wi-Fi plus a phone) are tested by hand on Windows and Android only; the [development log](plan.md) has the runs. The namespace test on Linux checks the same logic with virtual links.
- **Firefox, Edge and Brave** with the extension: by hand on Windows. The automated browser test uses Chromium on Linux.
- **Torrents** outside the unit tests.
- **Android**: tested by hand on a phone ([Android](../platforms/android.md)); there is no emulator test yet.
- **iOS**: there is no iOS version ([iOS](../platforms/ios.md)).
