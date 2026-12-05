"""A libtorrent peer for dm's interop test (manager::tests::libtorrent_peers_encrypted).

Usage: libtorrent_peer.py seed TORRENT SAVE_PATH
       libtorrent_peer.py get TORRENT SAVE_PATH PEER_PORT

Encryption is forced both ways, RC4 only, so a plain connection is refused. Prints
"port N" once listening (and, seeding, once the files are checked), and in "get" mode
"done" once the torrent is complete. libtorrent's errors and its log of each peer
connection go to stderr.
"""
import sys
import time

import libtorrent as lt

mode, torrent, save = sys.argv[1:4]
ses = lt.session({
    "listen_interfaces": "127.0.0.1:0",
    "enable_dht": False,
    "enable_lsd": False,
    "enable_upnp": False,
    "enable_natpmp": False,
    # TCP only: libtorrent 2.0 tries uTP to dm again and again and never falls back.
    "enable_outgoing_utp": False,
    "enable_incoming_utp": False,
    "out_enc_policy": 0,  # pe_forced
    "in_enc_policy": 0,  # pe_forced
    "allowed_enc_level": 2,  # pe_rc4
    "prefer_rc4": True,
    # Errors, peers, connections, and each peer connection's own log.
    "alert_mask": (1 << 0) | (1 << 1) | (1 << 5) | (1 << 15),
})
h = ses.add_torrent({"ti": lt.torrent_info(torrent), "save_path": save})
print("libtorrent", lt.__version__, flush=True)


def log():
    for a in ses.pop_alerts():
        print("lt:", a.message(), file=sys.stderr, flush=True)


start = time.time()
if mode == "seed":
    while not h.status().is_seeding:
        log()
        if time.time() - start > 30:
            print("not seeding:", h.status().state, file=sys.stderr, flush=True)
            sys.exit(1)
        time.sleep(0.1)
print("port", ses.listen_port(), flush=True)
if mode == "get":
    peer = int(sys.argv[4])
    while not h.status().is_seeding:
        log()
        if time.time() - start > 90:
            print("timeout", h.status().progress, flush=True)
            sys.exit(1)
        h.connect_peer(("127.0.0.1", peer))
        time.sleep(0.5)
    print("done", flush=True)
else:
    while True:
        log()
        time.sleep(0.2)
