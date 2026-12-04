#!/bin/sh
# dm over two networks at once, on Linux, without two real networks: two virtual
# links (veth pairs) between a "client" and a "server" network namespace, each link
# with its own subnet and default route, as Wi-Fi plus a phone's tethering would be.
#
#   sudo sh scripts/test/linux-networks.sh path/to/dm
#
# 1. Both links limited to the same speed: the file must arrive intact, and the server
#    must have sent a fair share of it over each link (it counts bytes per client
#    address, and no other address may appear: no traffic slips onto another route).
# 2. One link goes down in the middle of a download: dm must finish on the other.
#
# Needs root (namespaces, and dm binding sockets to a device) and python3.
set -eu

dm=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
server_pid=

cleanup() {
  [ -n "$server_pid" ] && kill "$server_pid" 2>/dev/null || true
  ip netns del dmcli 2>/dev/null || true
  ip netns del dmsrv 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT

fail() { echo "FAIL: $*"; exit 1; }
cli() { ip netns exec dmcli "$@"; }
srv() { ip netns exec dmsrv "$@"; }

ip netns add dmcli
ip netns add dmsrv
ip link add ca type veth peer name sa
ip link add cb type veth peer name sb
ip link set ca netns dmcli
ip link set cb netns dmcli
ip link set sa netns dmsrv
ip link set sb netns dmsrv

# Network A: 10.71.1.0/24, network B: 10.71.2.0/24. The server's address (on its
# loopback) is reachable over either.
srv ip link set lo up
srv ip addr add 10.71.9.9/32 dev lo
srv ip addr add 10.71.1.1/24 dev sa
srv ip addr add 10.71.2.1/24 dev sb
srv ip link set sa up
srv ip link set sb up
cli ip link set lo up
cli ip addr add 10.71.1.2/24 dev ca
cli ip addr add 10.71.2.2/24 dev cb
cli ip link set ca up
cli ip link set cb up
# A default route per network (dm calls a network usable when it has a gateway).
cli ip route add default via 10.71.1.1 dev ca metric 100
cli ip route add default via 10.71.2.1 dev cb metric 200
# Replies from the server arrive on both links; strict reverse-path filtering would
# drop those on B (the best route back is A's).
for ns in dmcli dmsrv; do
  for c in all default; do ip netns exec $ns sysctl -qw net.ipv4.conf.$c.rp_filter=0; done
done
for d in ca cb; do cli sysctl -qw net.ipv4.conf.$d.rp_filter=0; done
for d in sa sb; do srv sysctl -qw net.ipv4.conf.$d.rp_filter=0; done
# The same speed on each link, from the server's side: 40 Mbit/s.
for d in sa sb; do srv tc qdisc add dev $d root tbf rate 40mbit burst 64kb latency 400ms; done

echo "Networks dm sees in the client namespace:"
cli "$dm" ifaces

mkdir -p "$work/files"
head -c $((48 * 1024 * 1024)) /dev/urandom > "$work/files/blob.bin"
sha=$(sha256sum "$work/files/blob.bin" | cut -d' ' -f1)
size=$(stat -c %s "$work/files/blob.bin")
srv python3 "$here/range_server.py" --dir "$work/files" --port 8080 --stats "$work/stats.json" &
server_pid=$!
up=
for _ in $(seq 50); do
  cli python3 -c "import urllib.request as u;u.urlopen(u.Request('http://10.71.9.9:8080/blob.bin',method='HEAD'),timeout=1)" 2>/dev/null && { up=1; break; }
  sleep 0.2
done
[ -n "$up" ] || fail "the test server didn't start"
url=http://10.71.9.9:8080/blob.bin

# Bytes the server has sent to each client address so far.
sent() { python3 -c "import json,sys;print(json.load(open(sys.argv[1])).get(sys.argv[2],0))" "$work/stats.json" "$1"; }
others() {
  python3 -c "import json,sys;print(' '.join(k for k in json.load(open(sys.argv[1])) if k not in ('10.71.1.2','10.71.2.2')))" "$work/stats.json"
}

echo
echo "== 1. Two networks at the same speed"
a0=$(sent 10.71.1.2); b0=$(sent 10.71.2.2)
t0=$(date +%s.%N)
cli "$dm" get "$url" -o "$work/one.bin" --sha256 "$sha" --overwrite
t1=$(date +%s.%N)
[ "$(sha256sum "$work/one.bin" | cut -d' ' -f1)" = "$sha" ] || fail "the file arrived damaged"
a=$(( $(sent 10.71.1.2) - a0 )); b=$(( $(sent 10.71.2.2) - b0 ))
echo "network A carried $a bytes, network B $b bytes, of $size, in $(python3 -c "print(round($t1 - $t0, 1))") s"
[ -z "$(others)" ] || fail "traffic came from other addresses: $(others)"
[ $((a * 100 / size)) -ge 20 ] || fail "network A carried under 20% of the file"
[ $((b * 100 / size)) -ge 20 ] || fail "network B carried under 20% of the file"
echo "ok: both networks carried a share, nothing went another way"

echo
echo "== 2. Network A goes down in the middle"
b0=$(sent 10.71.2.2)
cli "$dm" get "$url" -o "$work/two.bin" --sha256 "$sha" --overwrite > "$work/two.log" 2>&1 &
dm_pid=$!
sleep 3
cli ip link set ca down
echo "network A is down"
waited=0
while kill -0 "$dm_pid" 2>/dev/null; do
  [ $waited -lt 240 ] || { cat "$work/two.log"; kill "$dm_pid"; fail "dm didn't finish within 240 s on network B"; }
  sleep 1; waited=$((waited + 1))
done
wait "$dm_pid" || { cat "$work/two.log"; fail "dm exited with an error"; }
tail -n 5 "$work/two.log"
[ "$(sha256sum "$work/two.bin" | cut -d' ' -f1)" = "$sha" ] || fail "the file arrived damaged"
b=$(( $(sent 10.71.2.2) - b0 ))
echo "network B carried $b bytes after A went down"
[ -z "$(others)" ] || fail "traffic came from other addresses: $(others)"
echo "ok: the download finished on the remaining network"

echo
echo "PASS"
