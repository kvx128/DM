# dm privacy policy

Applies to the dm desktop app and the dm browser extension (Chrome, Edge, Firefox). Last changed 2026-12-05.

**dm collects no data.** Nothing about you, your downloads or your browsing is sent to the people who make dm, and dm has no analytics, telemetry, accounts or ads.

## What the extension reads, and where it goes

The extension works only with the dm app on the same computer. It talks to it through the browser's native messaging, which runs a small program (dm-host) installed with the app. Nothing it reads leaves your computer through the extension.

- **Downloads:** when the browser starts a download of 1 MiB or more (you can change this), the extension reads its address, file name and size, and hands it to dm instead.
- **Cookies:** for that one address, it reads the site's cookies, so a download that needs you to be signed in still works in dm. It also passes the page address (Referer) and the browser's User-Agent.
- **Links you choose:** magnet links you click, .torrent links, and links you send with "Download with dm" in the right-click menu.
- **Video on pages:** to list the video streams (HLS playlists and DASH manifests) and the video and sound files a page plays, the extension looks at the address and content type of the responses pages receive. It never reads their contents, with one exception: a playlist or manifest it finds is fetched once more, as the page did, to show its qualities and length. What it finds is kept in the browser's memory for that tab only (with the page's title and address), shown in its popup, and dropped when the tab goes to another page or closes. Nothing goes to dm until you choose Download; then the stream's address, the page's title (as the file name), the page's address and origin, the browser's User-Agent and the site's cookies for that address go to dm.
- **Settings:** its own settings, and the last error, kept in the browser's extension storage.

## What the app does with it

- The app downloads the file from the site you were downloading from, over your own network connections.
- Cookies are sent only to the address they came with, never to other servers (mirrors). For a video stream, they go only to the server its playlist or manifest is on, not to the servers of its pieces. They are kept in the app's queue file only while the download is in it, sealed with Windows' data protection so only your Windows account can read them. A user name and password typed into an FTP or SFTP address (`ftp://user:password@…`, `sftp://…`) are kept the same way, apart from the address, and sent only to that server.
- For SFTP, dm reads `~/.ssh/known_hosts` and keeps the host keys of servers you download from in a `known_hosts` file in its own folder. Without a password it logs in with the SSH keys in `~/.ssh` that have no passphrase: a key's signature goes only to the server you download from, and the key itself never leaves your computer.
- To find faster copies of a file, the app may ask well-known mirror services for the file's other locations, and fetch checksum files next to it. These requests carry no cookies.
- When you ask it to list the files on a web page, the app reads that page (and, if you tick it, up to 30 pages it links to on the same site) and nothing else. It sends the site's login if you saved one for that site, and no browser cookies.
- If you turn on virus scans, the app runs the scanner you chose on each finished web download, on your computer. Windows Defender and ClamAV may send samples or reports to their makers as their own settings say; dm sends nothing itself.
- The app remembers the last 1000 downloads you removed from the list (name, address without its login, size, dates, where it was saved), in a `history.json` file in its own folder, until you clear them. An exported list holds the downloads' addresses, servers, checksums and tags and torrents' files, without logins or cookies; it is written only where you see it, in the download folder.
- For torrents, the app talks to the torrent's trackers and to other BitTorrent peers, like any BitTorrent client.

## Contact

Questions or problems: open an issue at https://github.com/kvx128/DM/issues.
