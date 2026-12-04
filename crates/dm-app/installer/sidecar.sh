#!/bin/sh
# Linux and macOS packages: builds dm-host and puts it where Tauri's externalBin looks
# for it (binaries/dm-host-<target triple>), so the package installs it next to dm-app.
set -eu
root=$(cd "$(dirname "$0")/../../.." && pwd)
cd "$root"
cargo build --release --locked -p dm-host
triple=$(rustc -vV | sed -n 's/^host: //p')
mkdir -p crates/dm-app/binaries
cp target/release/dm-host "crates/dm-app/binaries/dm-host-$triple"
