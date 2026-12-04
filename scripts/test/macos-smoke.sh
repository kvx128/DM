#!/bin/sh
# Tests the macOS release files (CI runs it on macos-latest):
#
#   sh scripts/test/macos-smoke.sh DIR URL SHA256
#
# DIR has the release files; URL is a file to download and SHA256 its checksum.
#
# 1. The .dmg mounts and holds dm.app, whose (ad-hoc) signature is intact.
# 2. dm starts from dm-host inside the app and downloads.
# 3. install-native-host.sh from the app registers dm-host with the browsers.
# 4. The app zip unpacks to the same, signed app.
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

step "1. Disk image"
mnt="$work/mnt"
mkdir -p "$mnt" "$work/apps"
hdiutil attach -nobrowse -readonly -mountpoint "$mnt" "$dir/dm-macos-arm64.dmg"
ls -l "$mnt"
[ -d "$mnt/dm.app" ] || fail "the disk image has no dm.app"
[ -L "$mnt/Applications" ] || echo "note: no Applications shortcut in the disk image"
cp -R "$mnt/dm.app" "$work/apps/"
hdiutil detach "$mnt"
app="$work/apps/dm.app"
for f in Contents/MacOS/dm-app Contents/MacOS/dm-host Contents/Resources/install-native-host.sh \
  Contents/Resources/app.dm.host.json Contents/Resources/extension/manifest.json; do
  [ -e "$app/$f" ] || fail "dm.app has no $f"
done
codesign --verify --deep --strict --verbose=2 "$app" || fail "dm.app's signature is broken"
echo "ok"

step "2. dm from dm-host"
python3 "$here/smoke.py" --host "$app/Contents/MacOS/dm-host" \
  --data "$HOME/Library/Application Support/app.dm.desktop" --downloads "$HOME/Downloads" \
  --url "$url" --sha256 "$sha" --name mac-test.bin --stop

step "3. Registering dm-host"
base="$HOME/Library/Application Support"
mkdir -p "$base/Google/Chrome" "$base/Mozilla"
sh "$app/Contents/Resources/install-native-host.sh" "$app/Contents/MacOS/dm-host"
m="$base/Google/Chrome/NativeMessagingHosts/app.dm.host.json"
python3 -c "import json,sys;m=json.load(open(sys.argv[1]));assert m['path']==sys.argv[2],m" "$m" "$app/Contents/MacOS/dm-host"
python3 -c "import json,sys;m=json.load(open(sys.argv[1]));assert m['path']==sys.argv[2],m" \
  "$base/Mozilla/NativeMessagingHosts/app.dm.host.json" "$app/Contents/MacOS/dm-host"
codesign --verify --deep --strict "$app" || fail "registering dm-host broke the app's signature"
sh "$app/Contents/Resources/install-native-host.sh" --remove
[ ! -e "$m" ] || fail "--remove left a manifest"
echo "ok"

step "4. App zip"
mkdir -p "$work/zip"
ditto -x -k "$dir/dm-macos-arm64-app.zip" "$work/zip"
[ -x "$work/zip/dm.app/Contents/MacOS/dm-app" ] || fail "the zip has no dm.app"
codesign --verify --deep --strict "$work/zip/dm.app" || fail "the zipped app's signature is broken"
echo "ok"

echo
echo "PASS"
