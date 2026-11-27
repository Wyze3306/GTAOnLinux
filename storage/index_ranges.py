"""Feed already-verified windows of an archive to the aligned header scanner."""
import argparse
import http.client
import json
from pathlib import Path
import socket
import subprocess
import time

import libtorrent as lt

WINDOW = 4 << 20


def connect(path):
    stream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    stream.settimeout(20)
    stream.connect(str(path))
    client = http.client.HTTPConnection("localhost")
    client.sock = stream
    return client


def read_window(connection, index, start, end, size):
    connection.request("GET", f"/file/{index}",
                       headers={"Range": f"bytes={start}-{end}", "X-Read-Ahead": "1"})
    response = connection.getresponse()
    expected = f"bytes {start}-{end}/{size}"
    if response.status != 206 or response.getheader("Content-Range") != expected:
        raise OSError(f"Unexpected range response ({response.status})")
    data = response.read()
    if len(data) != end - start + 1:
        raise OSError("Short range response")
    return data


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("file")
    parser.add_argument("--metainfo", type=Path, default=Path("/kit/package.torrent"))
    parser.add_argument("--status", type=Path, default=Path("/status"))
    parser.add_argument("--out", type=Path, default=Path("/output"))
    parser.add_argument("--scanner", default="/kit/rpf-headers")
    parser.add_argument("--mib-per-second", type=float, default=32)
    args = parser.parse_args()
    if args.mib_per_second <= 0:
        parser.error("A positive scan rate is required")
    info = lt.torrent_info(str(args.metainfo))
    files = info.files()
    path = f"{info.name()}/Game/{args.file}"
    index = next(i for i in range(files.num_files()) if files.file_path(i) == path)
    size = files.file_size(index)
    base = files.file_offset(index)
    identity = str(info.info_hashes().v1)
    output = args.out / "index.json"
    done, headers = set(), set()
    if output.exists():
        old = json.loads(output.read_text())
        if old["torrent"] == identity and old["file"] == args.file and old["window"] == WINDOW:
            done.update(old["scanned"])
            headers.update(old["headers"])

    def save():
        snapshot = dict(torrent=identity, file=args.file, size=size, window=WINDOW,
                        scanned=sorted(done), headers=sorted(headers))
        temp = output.with_suffix(".tmp")
        temp.write_text(json.dumps(snapshot, separators=(",", ":")))
        temp.replace(output)

    save()
    count = (size + WINDOW - 1) // WINDOW
    connection = None
    while len(done) < count:
        checkpoint = args.status / "resume.bin"
        if not checkpoint.exists():
            time.sleep(2)
            continue
        resume = lt.read_resume_data(checkpoint.read_bytes())
        if resume.info_hashes != info.info_hashes():
            raise ValueError("Checkpoint belongs to another torrent")
        have = resume.have_pieces
        priority = args.out / "demand.txt"
        hints = []
        if priority.exists():
            hints = [int(line) // WINDOW for line in priority.read_text().splitlines() if line.isdecimal()]
        processed = 0
        for window in dict.fromkeys([*hints, *range(count)]):
            if not 0 <= window < count or window in done:
                continue
            start = window * WINDOW
            end = min(start + WINDOW, size) - 1
            first = (base + start) // info.piece_length()
            last = (base + end) // info.piece_length()
            if last >= len(have) or not all(have[i] for i in range(first, last + 1)):
                continue
            tick = time.monotonic()
            try:
                if connection is None:
                    connection = connect(args.status / "pieces.sock")
                data = read_window(connection, index, start, end, size)
                batch = subprocess.run([args.scanner, str(start)], input=data,
                                       stdout=subprocess.PIPE, check=True)
            except (OSError, http.client.HTTPException, subprocess.CalledProcessError) as error:
                print(f"Range {start} deferred: {error}", flush=True)
                if connection:
                    connection.close()
                connection = None
                time.sleep(2)
                break
            headers.update(int(line) for line in batch.stdout.splitlines())
            done.add(window)
            processed += 1
            if processed % 16 == 1:
                save()
            budget = len(data) / (args.mib_per_second * (1 << 20))
            time.sleep(max(0, budget - (time.monotonic() - tick)))
            if processed >= 64:
                break
        save()
        if not processed:
            time.sleep(4)
    print(f"Indexed {size} bytes and found {len(headers)} aligned headers", flush=True)


if __name__ == "__main__":
    main()
