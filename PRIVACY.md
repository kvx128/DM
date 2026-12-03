# dm privacy policy

Applies to the dm desktop app and the dm browser extension (Chrome, Edge, Firefox). Last changed 2026-12-03.

**dm collects no data.** Nothing about you, your downloads or your browsing is sent to the people who make dm, and dm has no analytics, telemetry, accounts or ads.

## What the extension reads, and where it goes

The extension works only with the dm app on the same computer. It talks to it through the browser's native messaging, which runs a small program (dm-host) installed with the app. Nothing it reads leaves your computer through the extension.

- **Downloads:** when the browser starts a download of 1 MiB or more (you can change this), the extension reads its address, file name and size, and hands it to dm instead.
- **Cookies:** for that one address, it reads the site's cookies, so a download that needs you to be signed in still works in dm. It also passes the page address (Referer) and the browser's User-Agent.
- **Links you choose:** magnet links you click, .torrent links, and links you send with "Download with dm" in the right-click menu.
- **Settings:** its own settings, and the last error, kept in the browser's extension storage.

## What the app does with it

- The app downloads the file from the site you were downloading from, over your own network connections.
- Cookies are sent only to the address they came with, never to other servers (mirrors). They are kept in the app's queue file only while the download is in it, sealed with Windows' data protection so only your Windows account can read them.
- To find faster copies of a file, the app may ask well-known mirror services for the file's other locations, and fetch checksum files next to it. These requests carry no cookies.
- For torrents, the app talks to the torrent's trackers and to other BitTorrent peers, like any BitTorrent client.

## Contact

Questions or problems: open an issue at https://github.com/kvx128/DM/issues.
