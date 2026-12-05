"""A libtorrent peer for dm's interop test (manager::tests::libtorrent_peers_encrypted).

Usage: libtorrent_peer.py seed TORRENT SAVE_PATH
       libtorrent_peer.py get TORRENT SAVE_PATH PEER_PORT

Encryption is forced both ways, RC4 only, so a plain connection is refused. Prints
"port N" once listening, and in "get" mode "done" once the torrent is complete.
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
    "out_enc_policy": 0,  # pe_forced
    "in_enc_policy": 0,  # pe_forced
    "allowed_enc_level": 2,  # pe_rc4
    "prefer_rc4": True,
})
h = ses.add_torrent({"ti": lt.torrent_info(torrent), "save_path": save})
print("libtorrent", lt.__version__, flush=True)
print("port", ses.listen_port(), flush=True)
if mode == "get":
    peer = int(sys.argv[4])
    start = time.time()
    while not h.status().is_seeding:
        if time.time() - start > 60:
            print("timeout", h.status().progress, flush=True)
            sys.exit(1)
        h.connect_peer(("127.0.0.1", peer))
        time.sleep(0.5)
    print("done", flush=True)
else:
    while True:
        time.sleep(1)
