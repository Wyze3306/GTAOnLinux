"""Run with python3-libtorrent. All test inputs are generated locally."""

from collections import OrderedDict
from concurrent.futures import Future
from hashlib import sha1
from http.client import HTTPConnection
import json
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import threading
import time
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import libtorrent as lt
import piece_server


class ProjectionTest(unittest.TestCase):
    def test_sparse_or_corrupt_piece_never_reaches_reader(self):
        # A verified-once file can subsequently supply a sparse read or be
        # modified. Exercise the separate digest check on the delivery path.
        good = bytes(range(251)) * 101
        reader = piece_server.PieceServer.__new__(piece_server.PieceServer)
        reader.lock = threading.Lock()
        reader.cache = OrderedDict()
        reader.pending = {}
        reader.info = SimpleNamespace(piece_size=lambda i: len(good),
                                      hash_for_piece=lambda i: sha1(good).digest())
        class ReadAlert:
            piece = 0
            ec = SimpleNamespace(value=lambda: 0)
        with patch.object(piece_server.lt, "read_piece_alert", ReadAlert):
            for data in (bytes(len(good)), good[:-1], good[:-1] + bytes([good[-1] ^ 1]), good):
                future = reader.pending[0] = Future()
                alert = ReadAlert()
                alert.buffer = data
                reader.accept(alert)
                if data == good:
                    self.assertEqual(future.result(), good)
                    self.assertEqual(reader.cache[0], good)
                else:
                    with self.assertRaises(OSError):
                        future.result()
                    self.assertNotIn(0, reader.cache)

    def test_paused_completed_transfer_serves_ranges_after_restart(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            work = root / "data"
            status = root / "status"
            status.mkdir()
            files = lt.file_storage()
            first = bytes(range(251)) * 187
            second = bytes(reversed(range(251))) * 250
            for relative, data in [("fixture/Game/first.bin", first),
                                   ("fixture/Game/second.rpf", second),
                                   ("fixture/Other/discard.txt", b"outside")]:
                file = work / relative
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_bytes(data)
                files.add_file(relative, len(data))
            torrent = lt.create_torrent(files, 16384, lt.create_torrent.v1_only)
            torrent.set_priv(True)
            lt.set_piece_hashes(torrent, str(work))
            metadata = root / "fixture.torrent"
            metadata.write_bytes(lt.bencode(torrent.generate()))
            command = [sys.executable, str(Path(__file__).with_name("receive.py")),
                       "--work", str(work), "--status", str(status), "--metainfo", str(metadata)]
            for attempt in range(2):
                if attempt:
                    checkpoint = lt.read_resume_data((status / "resume.bin").read_bytes())
                    self.assertTrue(checkpoint.flags & lt.torrent_flags.paused)
                    (status / "progress.json").unlink()
                with (root / "receiver.log").open("w+") as log:
                    process = subprocess.Popen(command, stdout=log, stderr=log)
                    try:
                        for _ in range(150):
                            progress = status / "progress.json"
                            if process.poll() is not None:
                                log.seek(0)
                                self.fail(log.read())
                            if (progress.exists() and json.loads(progress.read_text())["complete"]
                                    and (status / "resume.bin").exists()):
                                # The pause must already have reached libtorrent.
                                saved = lt.read_resume_data((status / "resume.bin").read_bytes())
                                if saved.flags & lt.torrent_flags.paused:
                                    break
                            time.sleep(.1)
                        else:
                            self.fail("Receiver did not checkpoint the finished torrent")
                        report = json.loads(progress.read_text())
                        self.assertEqual(report["uploaded"], 0)
                        self.assertEqual(report["peers"], 0)
                        connection = HTTPConnection("localhost", timeout=6)
                        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as stream:
                            stream.settimeout(6)
                            stream.connect(str(status / "pieces.sock"))
                            connection.sock = stream
                            connection.request("GET", "/manifest")
                            response = connection.getresponse()
                            self.assertEqual(response.status, 200)
                            manifest = json.loads(response.read())
                            names = {name: idx for idx, name, _ in manifest["files"]}
                            self.assertEqual(set(names), {"first.bin", "second.rpf"})
                            connection.request("GET", f"/file/{names['second.rpf']}",
                                               headers={"Range": "bytes=1700-20000"})
                            response = connection.getresponse()
                            self.assertEqual(response.status, 206)
                            self.assertEqual(response.read(), second[1700:20001])
                    finally:
                        process.terminate()
                        try:
                            process.wait(timeout=10)
                        except subprocess.TimeoutExpired:
                            process.kill()
                            process.wait()


if __name__ == "__main__":
    unittest.main()
