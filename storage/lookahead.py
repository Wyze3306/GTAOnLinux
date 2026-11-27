"""Prioritize up to two neighboring torrent pieces while a game reads archives."""

import argparse
from collections import OrderedDict
import json
from pathlib import Path
import queue
import threading
import time

from mount import Remote


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("socket")
    parser.add_argument("trace", type=Path)
    parser.add_argument("--piece-bytes", type=int)
    args = parser.parse_args()
    remote = Remote(args.socket)
    manifest = json.loads(remote.get("/manifest", 200))
    length = manifest.get("piece_length") or args.piece_bytes
    if not length or length <= 0:
        parser.error("A positive torrent piece length is required")
    files = {name: (index, size) for index, name, size in manifest["files"]}
    jobs = queue.Queue(maxsize=8)
    seen = OrderedDict()
    lock = threading.Lock()

    def worker():
        while True:
            key, name, index, offset, size = jobs.get()
            start = time.monotonic()
            try:
                data = remote.get(f"/file/{index}", 206,
                                  {"Range": f"bytes={offset}-{offset}", "X-Read-Ahead": "1"},
                                  f"bytes {offset}-{offset}/{size}")
                if len(data) != 1:
                    raise OSError("Speculative read was short")
                elapsed = time.monotonic() - start
                if elapsed >= 1:
                    print(f"{name} {offset} ready in {elapsed:.2f} s", flush=True)
            except Exception as error:
                with lock:
                    seen.pop(key, None)
                print(f"{name} {offset} deferred: {error}", flush=True)

    for _ in range(2):
        threading.Thread(target=worker, daemon=True).start()
    args.trace.touch(mode=0o600, exist_ok=True)
    with args.trace.open() as trace:
        trace.seek(0, 2)
        while True:
            line = trace.readline()
            if not line:
                time.sleep(.15)
                continue
            if line.startswith("#"):
                continue
            try:
                _, pid, name, _, off, _ = json.loads(line)
                index, size = files[name]
            except (KeyError, TypeError, ValueError):
                continue
            if not name.lower().endswith(".rpf"):
                continue
            try:
                if Path(f"/proc/{pid}/comm").read_text().startswith("python"):
                    continue  # warm.py reads headers and replays past requests.
            except OSError:
                continue
            # Adding exactly one piece length lands in the next physical
            # piece even when this file starts in the middle of a piece.
            offset = off + length
            if offset >= size:
                continue
            key = index, offset // length
            with lock:
                if key in seen:
                    continue
                if jobs.full():
                    try:
                        stale, *_ = jobs.get_nowait()
                        seen.pop(stale, None)
                    except queue.Empty:
                        pass
                seen[key] = None
                if len(seen) > 4096:
                    seen.popitem(last=False)
                jobs.put_nowait((key, name, index, offset, size))


if __name__ == "__main__":
    main()
