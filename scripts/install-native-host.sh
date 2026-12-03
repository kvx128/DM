#!/bin/sh
# Registers dm's browser helper (dm-host) with the browsers, for this user, on Linux
# and macOS. (On Windows the installer does this.)
#
#   scripts/install-native-host.sh [path/to/dm-host]      register
#   scripts/install-native-host.sh --remove                undo it
#
# dm-host defaults to target/release/dm-host. The app (dm-app) must sit next to it:
# dm-host starts it when a download arrives and dm isn't running.
#
# It writes app.dm.host.json into each browser's NativeMessagingHosts folder (Chrome,
# Chromium, Edge, Brave, Vivaldi; Firefox's is native-messaging-hosts on Linux), with
# the extension IDs from crates/dm-app/installer. Copies go next to dm-host too:
# dm-host reads the allowed IDs from there, so store IDs added to those files count.
set -eu

here=$(cd "$(dirname "$0")/.." && pwd)
templates="$here/crates/dm-app/installer"

case "$(uname -s)" in
  Darwin)
    base="$HOME/Library/Application Support"
    chromium_dirs="Google/Chrome Chromium Microsoft\ Edge BraveSoftware/Brave-Browser Vivaldi"
    firefox_dir="$base/Mozilla/NativeMessagingHosts"
    sub="NativeMessagingHosts"
    ;;
  Linux)
    base="${XDG_CONFIG_HOME:-$HOME/.config}"
    chromium_dirs="google-chrome chromium microsoft-edge BraveSoftware/Brave-Browser vivaldi"
    firefox_dir="$HOME/.mozilla/native-messaging-hosts"
    sub="NativeMessagingHosts"
    ;;
  *)
    echo "This script is for Linux and macOS; on Windows the installer registers dm-host." >&2
    exit 1
    ;;
esac

if [ "${1:-}" = "--remove" ]; then
  eval "set -- $chromium_dirs"
  for d in "$@"; do rm -f "$base/$d/$sub/app.dm.host.json"; done
  rm -f "$firefox_dir/app.dm.host.json"
  echo "dm-host is no longer registered with the browsers."
  exit 0
fi

host="${1:-$here/target/release/dm-host}"
[ -x "$host" ] || { echo "No dm-host at $host (build it: cargo build --release -p dm-host)" >&2; exit 1; }
host="$(cd "$(dirname "$host")" && pwd)/$(basename "$host")"
case "$host" in
  *'"'* | *'\'*) echo "dm-host's path can't contain quotes or backslashes: $host" >&2; exit 1 ;;
esac
dir=$(dirname "$host")

# The templates name dm-host.exe, relative; browsers here need the absolute path.
manifest() {
  sed "s|\"path\": *\"[^\"]*\"|\"path\": \"$host\"|" "$templates/$1"
}

manifest app.dm.host.json > "$dir/app.dm.host.json"
manifest app.dm.host.firefox.json > "$dir/app.dm.host.firefox.json"

eval "set -- $chromium_dirs"
for d in "$@"; do
  # Only browsers that are installed for this user (their folder exists).
  [ -d "$base/$d" ] || continue
  mkdir -p "$base/$d/$sub"
  cp "$dir/app.dm.host.json" "$base/$d/$sub/app.dm.host.json"
  echo "registered for $d"
done
if [ -d "$(dirname "$firefox_dir")" ]; then
  mkdir -p "$firefox_dir"
  cp "$dir/app.dm.host.firefox.json" "$firefox_dir/app.dm.host.json"
  echo "registered for Firefox"
fi
