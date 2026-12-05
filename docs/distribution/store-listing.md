# Browser extension: store listings

Everything the Chrome Web Store, Microsoft Edge Add-ons and addons.mozilla.org (AMO) ask for, ready to paste. Submitting needs the publisher's own developer accounts (Chrome charges a one-time US$5 registration fee; Edge and AMO are free).

## Packages

Build them with:

```
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/package-extension.ps1
```

- `dist/dm-extension-<version>-chromium.zip`: upload to the Chrome Web Store and to Edge Add-ons.
- `dist/dm-extension-<version>-firefox.xpi`: upload to AMO. It keeps its ID, `extension@dm.app`. AMO signs it; release Firefox installs only signed add-ons.

Raise `version` in `extension/manifest.json` before each upload; the stores refuse a version they already have.

## After the first upload: add the store IDs

The Chrome Web Store and Edge Add-ons give the extension its own ID (shown on the item's page in each dashboard), not the ID the unpacked copy has (`dfljgkilolbmoblibhhgdjkmdflkjokf`). The browser only lets an extension talk to dm-host if its ID is listed in the host manifest, and dm-host checks the same list. So, once each store shows its ID, add it to `allowed_origins` in `crates/dm-app/installer/app.dm.host.json`:

```json
"allowed_origins": [
  "chrome-extension://dfljgkilolbmoblibhhgdjkmdflkjokf/",
  "chrome-extension://<Chrome Web Store ID>/",
  "chrome-extension://<Edge Add-ons ID>/"
]
```

and release a new dm installer. Firefox needs nothing: AMO keeps `extension@dm.app`.

## Listing text

**Name:** dm

**Summary** (Chrome: up to 132 characters; Edge: short description; AMO: summary, up to 250):

> Sends your downloads, .torrent files and magnet links to dm, the download manager that uses all your networks at once.

**Description:**

> dm is a download manager for Windows that downloads one file over several network connections at the same time: Wi-Fi, Ethernet and a phone's USB tethering together. It also finds mirrors of a file, checks it against its published SHA-256, and downloads torrents.
>
> This extension connects your browser to the dm app:
>
> • Downloads of 1 MiB or more go to dm instead of the browser (you can change the size, turn it off, or skip sites and file types).
> • Downloads that need you to be signed in still work: the site's cookies for that one link go with it to dm on your computer.
> • Video streams (HLS and DASH) and video files a page plays are listed in the popup, to download with dm in one click.
> • Clicking a magnet link or a .torrent link opens it in dm.
> • "Download with dm" in the right-click menu sends any link.
> • If dm isn't running, it starts; if dm can't take a download, the browser keeps it.
>
> The extension needs the dm app, installed separately from https://github.com/kvx128/DM. It works only with the app on your own computer and sends nothing anywhere else.

**Category:** Chrome: Productivity → Tools. Edge: Productivity. AMO: Download Management.

**Language:** English.

**Support / homepage:** https://github.com/kvx128/DM

**Privacy policy URL:** https://github.com/kvx128/DM/blob/main/PRIVACY.md

## Chrome Web Store: privacy practices tab

**Single purpose:**

> Hands the browser's downloads, the videos pages play, .torrent files and magnet links to the dm download manager app installed on the same computer.

**Permission justifications:**

| Permission | Why |
|---|---|
| downloads | To see a download as it starts, pause it, and cancel and remove it from the browser's list once dm has taken it (or resume it in the browser if dm can't). |
| nativeMessaging | To pass downloads and links to the dm app on the same computer, through its native messaging host. |
| contextMenus | The "Download with dm" item on links. |
| storage | The extension's settings (minimum size, sites and file types to skip, on/off) and the last error, shown in its popup. |
| webRequest | To spot video streams (HLS playlists and DASH manifests) and video files a page plays, by the address and content type of its responses (observing only; nothing is blocked or changed), and list them in the popup. |
| cookies | To pass the site's cookies for the one link being downloaded to the dm app, so downloads that need a sign-in still work. |
| Host permission `<all_urls>` | Downloads and magnet links can come from any site, and the cookies read are those of the site the file is on. The content script only watches for clicks on magnet links. |
| Remote code | No. All code is in the package. |

**Data usage** (tick these):

- Authentication information: yes. The site's cookies for a link being downloaded. They go only to the dm app on the user's computer.
- Web history: no. Website content: no. Everything else: no.

Certify all three: no selling or transfer to third parties, no use unrelated to the single purpose, no use for creditworthiness or lending.

## Edge Add-ons

The same zip, text and privacy policy URL as the Chrome Web Store. Edge asks for "Notes for certification"; paste:

> The extension works with the dm desktop app (Windows), which it talks to through native messaging (host name app.dm.host). Without the app, the popup shows "dm isn't running" and downloads stay in the browser. To test with the app: install it from https://github.com/kvx128/DM/releases, then add this extension's store ID to allowed_origins in %LOCALAPPDATA%\dm\app.dm.host.json.

## AMO

- Upload the .xpi as "On this site" (listed).
- Source code: not needed; nothing is minified or generated.
- Data collection: the manifest says `none`: nothing is transmitted off the computer. Cookies only go to the local app.
- Notes for reviewers: the same as Edge's above.

## Screenshots

The stores want 1280×800 (or 640×400) images. `docs/images/screenshot.png` is the app with sample downloads, taken from the UI preview with headless Chrome:

```
python -m http.server 5178 --bind 127.0.0.1 --directory crates/dm-app/ui
chrome --headless=new --hide-scrollbars --window-size=1280,800 --screenshot=docs/images/screenshot.png --virtual-time-budget=3000 http://localhost:5178/
```

The store icon is `extension/icons/icon128.png`.
