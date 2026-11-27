"""Fetch an offset index over SSH and keep the corresponding file blocks warm."""
import argparse
import http.client
import json
from pathlib import Path, PurePosixPath
import shlex
import socket
import subprocess
import time

BLOCK = 1 << 20


def fetch_manifest(path):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as stream:
        stream.settimeout(8)
        stream.connect(str(path))
        connection = http.client.HTTPConnection("localhost")
        connection.sock = stream
        connection.request("GET", "/manifest")
        response = connection.getresponse()
        if response.status != 200:
            raise OSError(f"Manifest unavailable ({response.status})")
        return json.loads(response.read())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host")
    parser.add_argument("remote_index")
    parser.add_argument("mount", type=Path)
    parser.add_argument("socket", type=Path)
    parser.add_argument("--scanner", required=True)
    parser.add_argument("--snapshot", type=Path)
    parser.add_argument("--max-blocks", type=int, default=2048)
    args = parser.parse_args()
    manifest = fetch_manifest(args.socket)
    files = {name: size for _, name, size in manifest["files"]}
    seen = set()
    while True:
        try:
            result = subprocess.run(["ssh", "-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=8",
                                     args.host, "cat -- " + shlex.quote(args.remote_index)],
                                    capture_output=True, timeout=20, check=True)
            data = json.loads(result.stdout)
            name, size = data["file"], data["size"]
            path = PurePosixPath(name)
            if data["torrent"] != manifest["id"] or files.get(name) != size or path.is_absolute() or ".." in path.parts:
                raise ValueError("Index belongs to another package or is outside the mount")
            offsets = {offset // BLOCK * BLOCK for offset in data["headers"]
                       if isinstance(offset, int) and 0 <= offset < size}
            if args.snapshot:
                temp = args.snapshot.with_suffix(".tmp")
                temp.write_bytes(result.stdout)
                temp.replace(args.snapshot)
            jobs = sorted(offsets - seen)[:max(0, args.max_blocks - len(seen))]
            if jobs:
                request = "".join(f"{offset}\n" for offset in jobs)
                subprocess.run([args.scanner, "warm", args.mount / name], input=request, text=True, check=True)
                seen.update(jobs)
                print(f"{len(seen)} header blocks warmed of {len(offsets)} discovered", flush=True)
            if len(data["scanned"]) * data["window"] >= size:
                print(f"Complete index: {len(data['headers'])} headers, {len(offsets)} blocks, {len(seen)} warmed", flush=True)
                return
        except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
            print(f"Index refresh deferred: {error}", flush=True)
        time.sleep(12)


if __name__ == "__main__":
    main()
