#!/usr/bin/env python3
"""Smoke test of an installed or portable dm, driven the way the browser drives it.

It talks to dm-host over native messaging (a 4-byte length, then JSON), as Chrome does,
one dm-host process per message:

  1. ping      -> dm-host answers itself: ok, not running
  2. show      -> dm-host starts dm-app next to it and waits for its pipe
  3. ping      -> the app answers: running, with its version
  4. download  -> the app adds the download (the "ask first" setting is seeded off)
  5. the file lands in the download folder with the expected SHA-256

  python smoke.py --host PATH/dm-host --data DIR --downloads DIR --url URL --sha256 HEX

--data is the folder the app keeps queue.json in (seeded here); --stop ends the app
afterwards. Runs the same on Windows, Linux and macOS. Exits non-zero on any failure.

It replaces the app's queue.json and ends every running dm-app, so it refuses to run
outside CI unless DM_TEST_ANYWAY=1 is set: don't run it where dm is really used.
"""

import argparse
import hashlib
import json
import os
import struct
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ORIGIN = "chrome-extension://dfljgkilolbmoblibhhgdjkmdflkjokf/"


def say(msg):
    print(f"[smoke] {msg}", flush=True)


def fail(msg):
    print(f"[smoke] FAIL: {msg}", flush=True)
    sys.exit(1)


def native_message(host, msg, timeout=60):
    """Send one message to dm-host the way a browser does; return its reply.

    Like a browser, it reads the length-prefixed reply rather than waiting for the
    end of dm-host's output: an app dm-host starts may hold that pipe open (on
    Windows it inherits the handle)."""
    body = json.dumps(msg).encode()
    err = tempfile.TemporaryFile()
    p = subprocess.Popen([host, ORIGIN], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=err)
    p.stdin.write(struct.pack("<I", len(body)) + body)
    p.stdin.close()
    got = {}

    def read():
        head = p.stdout.read(4)
        if len(head) == 4:
            (n,) = struct.unpack("<I", head)
            got["reply"] = p.stdout.read(n)

    t = threading.Thread(target=read, daemon=True)
    t.start()
    t.join(timeout)
    try:
        p.wait(10)
    except subprocess.TimeoutExpired:
        p.kill()
    err.seek(0)
    text = err.read().decode(errors="replace").strip()
    if text:
        say(f"dm-host stderr: {text}")
    if "reply" not in got:
        fail(f"no reply from dm-host to {msg['type']} within {timeout} s (exit {p.returncode})")
    reply = json.loads(got["reply"])
    say(f"{msg['type']} -> {reply}")
    return reply


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def stop_app():
    if os.name == "nt":
        subprocess.run(["taskkill", "/F", "/IM", "dm-app.exe"], capture_output=True)
    else:
        subprocess.run(["pkill", "-x", "dm-app"], capture_output=True)
    time.sleep(2)


def wait_for_file(path, want, seconds):
    t0 = time.time()
    last = None
    while time.time() - t0 < seconds:
        if path.is_file():
            got = sha256(path)
            if got == want:
                return time.time() - t0
            if got != last:
                last = got
        time.sleep(1)
    listing = sorted(p.name for p in path.parent.iterdir()) if path.parent.is_dir() else []
    fail(f"{path} didn't arrive with SHA-256 {want} within {seconds} s (last {last}; folder has {listing})")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--host", required=True, help="dm-host to drive")
    ap.add_argument("--data", required=True, help="the app's data folder (queue.json)")
    ap.add_argument("--downloads", required=True, help="the app's download folder")
    ap.add_argument("--url", required=True)
    ap.add_argument("--sha256", required=True)
    ap.add_argument("--name", default="dm-smoke-test.bin", help="file name to ask for")
    ap.add_argument("--timeout", type=int, default=180)
    ap.add_argument("--stop", action="store_true", help="end the app afterwards")
    a = ap.parse_args()
    if not os.environ.get("GITHUB_ACTIONS") and os.environ.get("DM_TEST_ANYWAY") != "1":
        fail("this replaces dm's download list and ends dm: it runs in CI only (DM_TEST_ANYWAY=1 to force)")

    host = str(Path(a.host).resolve())
    if not Path(host).is_file():
        fail(f"no dm-host at {host}")
    data, downloads = Path(a.data), Path(a.downloads)

    stop_app()  # nothing left over from an earlier step
    # Downloads from the browser start at once, without asking (the setting's default
    # is to ask, which needs a person).
    data.mkdir(parents=True, exist_ok=True)
    (data / "queue.json").write_text(json.dumps({"jobs": [], "browser_ask": False}))
    downloads.mkdir(parents=True, exist_ok=True)
    target = downloads / a.name
    if target.exists():
        target.unlink()

    r = native_message(host, {"type": "ping"})
    if not r.get("ok") or r.get("running"):
        fail("dm-host should answer a ping itself while dm isn't running")

    r = native_message(host, {"type": "show"})
    if not r.get("ok"):
        fail(f"dm-host couldn't start dm: {r.get('error')}")

    r = native_message(host, {"type": "ping"})
    if not (r.get("ok") and r.get("running") and r.get("version")):
        fail("the started app didn't answer a ping with its version")
    say(f"dm {r['version']} is running")

    r = native_message(host, {"type": "download", "url": a.url, "file_name": a.name})
    if not r.get("ok"):
        fail(f"dm refused the download: {r.get('error')}")

    took = wait_for_file(target, a.sha256.lower(), a.timeout)
    say(f"{target} arrived with the right SHA-256 after {took:.1f} s")

    for _ in range(20):
        q = json.loads((data / "queue.json").read_text())
        if any(j.get("url") == a.url and j.get("state") == "done" for j in q.get("jobs", [])):
            break
        time.sleep(0.5)
    else:
        fail(f"the finished download isn't in {data / 'queue.json'}: {q}")
    say(f"the app keeps its list in {data}")

    if a.stop:
        stop_app()
        r = native_message(host, {"type": "ping"})
        if r.get("running"):
            fail("dm is still running after being stopped")
    say("PASS")


if __name__ == "__main__":
    main()
