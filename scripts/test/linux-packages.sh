#!/bin/sh
# Tests the Linux release files on a clean system (CI runs it in a debian:12
# container), inside an X server and a D-Bus session:
#
#   dbus-run-session -- xvfb-run -a sh scripts/test/linux-packages.sh DIR URL SHA256
#
# DIR has the release files; URL is a file of 1 MiB or more to download, SHA256 its
# checksum. The .deb must already be installed (apt-get install ./dm-linux-amd64.deb,
# which also proves its dependencies are right).
#
# 1. Portable tarball: dm starts from dm-host, downloads, keeps its data beside itself.
# 2. Its command-line tool downloads the file.
# 3. Its install-native-host.sh registers dm-host with the browsers.
# 4. AppImage: starts and answers on dm's socket.
# 5. .deb: the files are where the docs say; dm starts from dm-host and downloads.
# 6. The browser extension in Chromium hands a download to dm.
set -eu
if [ -z "${GITHUB_ACTIONS:-}" ] && [ "${DM_TEST_ANYWAY:-}" != 1 ]; then
  echo "This installs dm, replaces its download list and ends it: it runs in CI only (DM_TEST_ANYWAY=1 to force)." >&2
  exit 1
fi

dir=$(cd "$1" && pwd); url=$2; sha=$3
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
fail() { echo "FAIL: $*"; exit 1; }
step() { echo; echo "== $*"; }
data="${XDG_DATA_HOME:-$HOME/.local/share}/app.dm.desktop"
downloads="$HOME/Downloads"
# Where dm downloads to (without this, a fresh account has no Downloads folder).
mkdir -p "$HOME/.config" "$downloads"
echo 'XDG_DOWNLOAD_DIR="$HOME/Downloads"' > "$HOME/.config/user-dirs.dirs"

step "1. Portable tarball"
tar -C "$work" -xzf "$dir/dm-linux-x86_64-portable.tar.gz"
p="$work/dm"
ls -l "$p"
for f in dm-app dm-host dm portable.txt install-native-host.sh app.dm.host.json app.dm.host.firefox.json extension/manifest.json; do
  [ -e "$p/$f" ] || fail "the tarball has no $f"
done
rm -rf "$data"
python3 "$here/smoke.py" --host "$p/dm-host" --data "$p/data" --downloads "$downloads" \
  --url "$url" --sha256 "$sha" --name portable-test.bin --stop
[ ! -e "$data" ] || fail "the portable copy wrote to $data"
echo "ok: nothing written to $data"

step "2. Command line"
"$p/dm" ifaces
"$p/dm" get "$url" -o "$work/cli.bin" --sha256 "$sha"
[ "$(sha256sum "$work/cli.bin" | cut -d' ' -f1)" = "$sha" ] || fail "the CLI's file is damaged"
echo "ok"

step "3. Registering dm-host (tarball)"
mkdir -p "$HOME/.config/chromium" "$HOME/.mozilla"
sh "$p/install-native-host.sh"
m="$HOME/.config/chromium/NativeMessagingHosts/app.dm.host.json"
python3 - "$m" "$p/dm-host" <<'EOF'
import json, sys
m = json.load(open(sys.argv[1]))
assert m["path"] == sys.argv[2], m
assert m["allowed_origins"] == ["chrome-extension://dfljgkilolbmoblibhhgdjkmdflkjokf/"], m
EOF
f="$HOME/.mozilla/native-messaging-hosts/app.dm.host.json"
python3 -c "import json,sys;m=json.load(open(sys.argv[1]));assert m['path']==sys.argv[2] and m['allowed_extensions']==['extension@dm.app'],m" "$f" "$p/dm-host"
sh "$p/install-native-host.sh" --remove
[ ! -e "$m" ] && [ ! -e "$f" ] || fail "--remove left a manifest"
echo "ok"

step "4. AppImage"
cp "$dir/dm-linux-x86_64.AppImage" "$work/dm.AppImage"
chmod +x "$work/dm.AppImage"
# No FUSE in a container: the AppImage unpacks itself instead.
APPIMAGE_EXTRACT_AND_RUN=1 "$work/dm.AppImage" > "$work/appimage.log" 2>&1 &
ok=
for _ in $(seq 60); do
  sleep 1
  r=$(python3 -c "
import json, struct, subprocess, sys
b = json.dumps({'type': 'ping'}).encode()
o = subprocess.run([sys.argv[1], 'chrome-extension://dfljgkilolbmoblibhhgdjkmdflkjokf/'], input=struct.pack('<I', len(b)) + b, capture_output=True).stdout
print(json.loads(o[4:]).get('running'))" "$p/dm-host")
  [ "$r" = True ] && { ok=1; break; }
done
[ -n "$ok" ] || { cat "$work/appimage.log"; fail "the AppImage didn't start dm"; }
echo "ok: the AppImage's dm answers"
pkill -x dm-app || pkill -f dm.AppImage || true
sleep 2

step "5. .deb"
dpkg -L dm | grep -v '^/usr/share/icons' || true
for f in /usr/bin/dm-app /usr/bin/dm-host /usr/lib/dm/install-native-host.sh /usr/lib/dm/app.dm.host.json /usr/lib/dm/extension/manifest.json /usr/share/applications/dm.desktop; do
  [ -e "$f" ] || fail "the .deb has no $f"
done
python3 "$here/smoke.py" --host /usr/bin/dm-host --data "$data" --downloads "$downloads" \
  --url "$url" --sha256 "$sha" --name deb-test.bin --stop

step "6. Browser extension (Chromium)"
sh /usr/lib/dm/install-native-host.sh /usr/bin/dm-host
# Chromium saves its own downloads elsewhere, so a file in ~/Downloads is dm's.
profile="$HOME/.config/chromium"
mkdir -p "$profile/Default" "$work/chromium-downloads"
cat > "$profile/Default/Preferences" <<EOF
{"download": {"default_directory": "$work/chromium-downloads", "prompt_for_download": false, "directory_upgrade": true}}
EOF
name=$(basename "${url%%\?*}")
rm -f "$downloads/$name"
chromium=$(command -v chromium || command -v chromium-browser)
flags="--no-sandbox --no-first-run --no-default-browser-check --disable-gpu --disable-dev-shm-usage
  --disable-features=DisableLoadExtensionCommandLineSwitch --load-extension=/usr/lib/dm/extension"
# shellcheck disable=SC2086
"$chromium" $flags about:blank > "$work/chromium.log" 2>&1 &
sleep 8 # the extension's service worker starts
# A second start hands the link to the running browser, which downloads it.
# shellcheck disable=SC2086
"$chromium" $flags "$url" >> "$work/chromium.log" 2>&1 || true
t=0
until [ -f "$downloads/$name" ] && [ "$(sha256sum "$downloads/$name" | cut -d' ' -f1)" = "$sha" ]; do
  t=$((t + 1))
  if [ $t -gt 180 ]; then
    tail -n 40 "$work/chromium.log"
    ls -la "$downloads" "$work/chromium-downloads"
    fail "dm didn't receive the browser's download"
  fi
  sleep 1
done
# The file must be dm's finished download, not a copy the browser kept.
python3 - "$data/queue.json" "$downloads/$name" <<'EOF2'
import json, os, sys
jobs = json.load(open(sys.argv[1]))["jobs"]
assert any(j["state"] == "done" and os.path.abspath(j["out"]) == sys.argv[2] for j in jobs), jobs
EOF2
echo "dm downloaded $name for the browser in about $t s"
sleep 2
left=$(find "$work/chromium-downloads" -type f ! -name '*.crdownload' | head -n 1)
[ -z "$left" ] || fail "the browser also kept its own copy: $left"
echo "ok: the browser handed the download over and kept no copy"
pkill -f "$chromium" || true
pkill -x dm-app || true

echo
echo "PASS"
