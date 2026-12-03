# dm on iPhone and iPad: what it would take

There is no iOS build yet. It can't be built here: iOS apps are built only on a Mac with Xcode. This page lists what an iOS version needs, and what iOS allows.

## What carries over

- The app's code and window: Tauri 2 builds for iOS from the same crate (`tauri ios init`, then `tauri ios build`). The app is already split for it: `dm_app_lib::run()` is the mobile entry point, and the tray, browser bridge and file associations are desktop-only (`cfg(desktop)`).
- The download engine: per-network connections on iOS use `IP_BOUND_IF` with the interface's index. That is the macOS mechanism, and dm-core already pins connections that way on macOS and iOS (`reqwest`'s `interface()`).

## Using Wi-Fi and mobile data together

iOS keeps mobile data up while Wi-Fi is on, for apps that ask:

- `NWParameters.requiredInterfaceType = .cellular` (Network framework), or `IP_BOUND_IF` on a BSD socket to the cellular interface (`pdp_ip0`), opens a connection over mobile data while Wi-Fi is the default. Apple documents this for apps that need a specific interface.
- The user can turn mobile data off per app (Settings → Mobile Data); then those connections fail. dm should then say mobile data is off for it.
- Interface names: Wi-Fi is `en0`, mobile data is `pdp_ip0` (sometimes `pdp_ip1`…). `getifaddrs`, which `netdev` uses, lists them with their addresses.

So dm-core's existing name-based pinning should work. Mark `pdp_ip*` as a phone network in `looks_mobile`, so caps and the no-torrents rule apply. A test on a device has to confirm this.

## What iOS doesn't allow

- **Background downloads**: an app gets a few seconds after it leaves the screen. Long downloads in the background have to be handed to `URLSession` background transfers, which pick the network themselves (one at a time). In practice dm on iOS downloads while it is open.
- **Browser integration**: Safari has no native messaging to other apps. A Safari web extension could pass links through the share sheet or an app group.
- **Torrents**: allowed technically, but App Store review often rejects BitTorrent clients. Leave them off as on Android.
- **Files**: downloads go to the app's Documents folder, shown in the Files app with `UIFileSharingEnabled` and `LSSupportsOpeningDocumentsInPlace` in Info.plist.

## Steps, on a Mac

1. Install Xcode, then `rustup target add aarch64-apple-ios aarch64-apple-ios-sim`.
2. Add `"staticlib"` to `crate-type` in `crates/dm-app/Cargo.toml`: iOS links the app as a static library.
3. `cd crates/dm-app && npx @tauri-apps/cli@2.13.0 ios init`, then set the development team (an Apple ID works for running on your own device; the App Store needs the US$99/year Developer Program).
4. Add `pdp_ip` to `looks_mobile`, and on iOS skip the desktop open/reveal commands, as on Android.
5. `npx @tauri-apps/cli@2.13.0 ios dev` on a plugged-in iPhone. Check that a download uses both `en0` and `pdp_ip0` (the app's network panel shows bytes per network).
