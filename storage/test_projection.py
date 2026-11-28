"""Run with python3-libtorrent. All test inputs are generated locally."""

from collections import OrderedDict
from concurrent.futures import ThreadPoolExecutor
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


def make_torrent(work, entries, piece_size=16384):
    files = lt.file_storage()
    for relative, data in entries:
        file = work / relative
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_bytes(data)
        files.add_file(relative, len(data))
    torrent = lt.create_torrent(files, piece_size, lt.create_torrent.v1_only)
    torrent.set_priv(True)
    lt.set_piece_hashes(torrent, str(work))
    return lt.bencode(torrent.generate())


class ProjectionTest(unittest.TestCase):
    def test_heartbeat_keeps_only_the_active_player_deadline(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            size = 65536
            data = bytes(range(251)) * 800
            info = lt.torrent_info(lt.bdecode(make_torrent(root / "seed", [("fixture/Game/t.rpf", data)], size)))
            priorities = {}
            deadlines, resets = [], []
            states = [3, 1, 0, 0]

            def priority(index, value=None):
                if value is not None:
                    priorities[index] = value
                return priorities.get(index, 6)

            handle = SimpleNamespace(have_piece=lambda index: index == 0,
                                     piece_priority=priority,
                                     set_piece_deadline=lambda index, ms: deadlines.append((index, ms)),
                                     reset_piece_deadline=lambda index: resets.append(index),
                                     piece_availability=lambda: [3, 3, 3, 3],
                                     get_download_queue=lambda: [{"piece_index": 1,
                                         "blocks": [{"state": state} for state in states]}])
            reader = piece_server.PieceServer(handle, info, root, Path("fixture/Game"))
            reader.cache[0] = data[:size]

            def fetch(headers):
                with socket.socket(socket.AF_UNIX) as stream:
                    stream.settimeout(4)
                    stream.connect(str(reader.path))
                    client = HTTPConnection("localhost")
                    client.sock = stream
                    client.request("GET", "/file/0", headers={"Range": f"bytes={size - 2}-{size + 1}", **headers})
                    response = client.getresponse()
                    self.assertEqual(response.read(), b"")
                    return response.status, dict(response.getheaders())

            def sample_when(predicate, verified):
                end = time.monotonic() + 2
                while time.monotonic() < end:
                    sample = reader.update_progress(verified).get(1, {})
                    if predicate(sample):
                        return sample
                    time.sleep(.005)
                self.fail("Expected the synthetic read to reach its scheduler state")

            with patch.object(piece_server, "HEARTBEAT_TIMEOUT", .18), patch.object(piece_server, "READ_TIMEOUT", 1), \
                    patch.object(piece_server, "CONTINUATION_GRACE", .13), ThreadPoolExecutor(max_workers=3) as pool:
                try:
                    background = pool.submit(fetch, {"X-Read-Ahead": "1", "X-Storage-Wait": "1"})
                    sample_when(lambda s: s.get("speculative") == 1, size)
                    self.assertEqual(deadlines, [])
                    self.assertEqual(priorities[1], 7)
                    for received in (1, 2):
                        if received == 2:
                            states[1] = 2
                        player = pool.submit(fetch, {"X-Storage-Wait": "1"})
                        sample = sample_when(lambda s: s.get("foreground") == 1, received * size)
                        self.assertEqual(sample["received"], received)
                        self.assertEqual(sample["requested"], 2 - received)
                        self.assertEqual(sample["advertised_copies"], 3)
                        status, headers = player.result(timeout=2)
                        self.assertEqual(status, 503)
                        self.assertEqual(headers["X-Storage-State"], "waiting")
                        self.assertEqual(headers["X-Storage-Piece"], "1")
                        self.assertEqual(headers["X-Storage-Progress"], str(received * size))
                        self.assertEqual(headers["X-Storage-Piece-Blocks"], str(received))
                        self.assertFalse(background.done())
                    self.assertEqual(deadlines, [(1, 0)])
                    self.assertEqual(resets, [])
                    sample_when(lambda s: s.get("deadline") is False, 2 * size)
                    self.assertEqual(resets, [1])
                    self.assertEqual(priorities[1], 7)
                    status, headers = background.result(timeout=2)
                    self.assertEqual(status, 503)
                    self.assertNotIn("X-Storage-State", headers)
                    self.assertEqual(priorities[1], 6)
                    with patch.object(reader, "read", side_effect=OSError("Piece integrity check failed")):
                        status, headers = fetch({"X-Storage-Wait": "1"})
                        self.assertEqual(status, 503)
                        self.assertNotIn("X-Storage-Progress", headers)
                finally:
                    reader.close()

    def test_audio_band_moves_forward_with_six_slots_and_preserves_active_reads(self):
        complete = {12}
        calls = []
        handle = SimpleNamespace(have_piece=complete.__contains__,
                                 piece_priority=lambda piece, priority: calls.append((piece, priority)))
        window = piece_server.PieceWindow(handle, last_piece=24, width=10, base_priorities=[6] * 25)
        window.move(10)
        self.assertEqual(set(window.active), {11, 13, 14, 15, 16, 17})
        count = len(calls)
        window.move(9)
        self.assertEqual(len(calls), count)
        complete.add(11)
        window.fill()
        self.assertEqual(set(window.active), {13, 14, 15, 16, 17, 18})
        window.move(20, pinned={13})
        self.assertEqual(set(window.active), {21, 22, 23, 24})
        self.assertEqual({n for n, p in calls if p == 6}, {14, 15, 16, 17, 18})
        self.assertNotIn((13, 6), calls)
        self.assertEqual(window.report()['cursor'], 20)
        complete.update(window.active)
        window.fill()
        self.assertFalse(window.active)

    def test_bvh_promotes_two_successors_and_keeps_caught_requests_critical(self):
        piece = 65536
        content = bytes(range(256)) * (piece * 9 // 256)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            path = "fixture/Game/pack/core_bvh4/core_bvh4.rpf"
            info = lt.torrent_info(lt.bdecode(make_torrent(root / "seed", [(path, content)], piece)))
            priorities, deadlines, resets = [], [], []
            handle = SimpleNamespace(have_piece=lambda number: False,
                                     piece_priority=lambda n, value: priorities.append((n, value)),
                                     set_piece_deadline=lambda n, delay: deadlines.append((n, delay)),
                                     reset_piece_deadline=resets.append)
            reader = piece_server.PieceServer(handle, info, root, Path("fixture/Game"), base_priorities=[4] * 9)
            window = reader.windows[0]
            self.assertEqual(json.loads(reader.identity)["managed_lookahead_files"], [0])

            def wait_for(number, foreground):
                until = time.monotonic() + 2
                while time.monotonic() < until:
                    with reader.lock:
                        request = reader.pending.get(number)
                        if request and (request.foreground if foreground else request.speculative):
                            return
                    time.sleep(.005)
                self.fail("Expected the requested piece to enter the scheduler")

            with ThreadPoolExecutor(max_workers=4) as pool:
                try:
                    reader.cache[8] = content[-piece:]
                    reader.read(0, 8 * piece, 8 * piece + 4095)
                    self.assertIsNone(window.anchor)
                    reader.cache[0] = content[:piece]
                    reader.read(0, 0, 4095, background=True)
                    self.assertIsNone(window.anchor)
                    reader.read(0, 0, 4095)
                    self.assertEqual(set(window.active), {1, 2})

                    # An older warmer can request other positions. Only the
                    # receiver window chooses purely speculative promotions.
                    extra = pool.submit(reader.read, 0, 7 * piece, 7 * piece, True)
                    wait_for(7, False)
                    self.assertNotIn((7, 7), priorities)
                    first = pool.submit(reader.read, 0, piece, piece + 4095)
                    wait_for(1, True)
                    second = pool.submit(reader.read, 0, 2 * piece, 2 * piece + 4095)
                    wait_for(2, True)
                    self.assertEqual(reader.window_status(bvh=True)["promoted"], [3, 4])
                    self.assertEqual(deadlines, [(1, 0), (2, 0)])
                    self.assertEqual(set(priorities), {(1, 7), (2, 7), (3, 7), (4, 7)})
                    self.assertFalse(resets)
                    trailing = pool.submit(reader.read, 0, 3 * piece, 3 * piece, True)
                    wait_for(3, False)
                    reader.cache[6] = content[6 * piece:7 * piece]
                    reader.read(0, 6 * piece, 6 * piece + 4095)
                    self.assertIn((3, 4), priorities)
                    self.assertNotIn((1, 4), priorities)
                    self.assertNotIn((2, 4), priorities)
                    self.assertFalse(resets)
                finally:
                    reader.close()
                for future in (extra, first, second, trailing):
                    with self.assertRaisesRegex(OSError, "Transfer stopped"):
                        future.result(timeout=1)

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
                request = reader.pending[0] = piece_server.PendingPiece()
                future = request.future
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

    def test_expired_request_clears_and_lost_disk_alert_retries(self):
        good = b"verified local fixture"
        reader = piece_server.PieceServer.__new__(piece_server.PieceServer)
        reader.lock = threading.Lock()
        reader.pending, reader.cache, reader.closed = {}, OrderedDict(), False
        reader.active_heads, reader.windows, reader.verified = set(), {}, 0
        reader.base_priorities = None
        reader.info = SimpleNamespace(piece_size=lambda _: len(good), hash_for_piece=lambda _: sha1(good).digest())
        calls = []
        available = False
        reader.handle = SimpleNamespace(have_piece=lambda _: available,
                                        piece_priority=lambda *_: 6,
                                        reset_piece_deadline=lambda _: None,
                                        set_piece_deadline=lambda *args: None,
                                        read_piece=lambda piece: calls.append(piece))
        class ReadAlert:
            piece, buffer = 0, good
            ec = SimpleNamespace(value=lambda: 0)
        with patch.object(piece_server, "ALERT_RETRY", .025), patch.object(piece_server, "READ_TIMEOUT", .1):
            with self.assertRaises(TimeoutError):
                reader.piece(0)
            self.assertFalse(reader.pending)
            self.assertFalse(calls)
        # Make the piece available but drop the first read_piece_alert.
        available = True
        with patch.object(piece_server, "ALERT_RETRY", .025), patch.object(piece_server, "READ_TIMEOUT", 3), \
                patch.object(piece_server.lt, "read_piece_alert", ReadAlert), ThreadPoolExecutor(max_workers=1) as pool:
            result = pool.submit(reader.piece, 0)
            end = time.monotonic() + 1
            while len(calls) < 2 and time.monotonic() < end:
                time.sleep(.005)
            self.assertGreaterEqual(len(calls), 2)
            reader.accept(ReadAlert())
            self.assertEqual(result.result(timeout=1), good)
            self.assertFalse(reader.pending)

    def test_sparse_file_waits_for_a_hash_verified_piece(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            relative = "fixture/Game/test.rpf"
            good = bytes(range(251)) * 263
            info = lt.torrent_info(lt.bdecode(make_torrent(root / "seed", [(relative, good)])))
            target = root / "download" / relative
            target.parent.mkdir(parents=True)
            with target.open("wb") as f:
                f.truncate(len(good))
            block = info.piece_length()
            params = lt.add_torrent_params()
            params.ti, params.save_path = info, str(root / "download")
            params.flags &= ~(lt.torrent_flags.paused | lt.torrent_flags.auto_managed)
            session = lt.session({"enable_dht": False, "enable_lsd": False,
                                  "enable_upnp": False, "enable_natpmp": False,
                                  "enable_outgoing_tcp": False, "enable_outgoing_utp": False,
                                  "enable_incoming_tcp": False, "enable_incoming_utp": False,
                                  "alert_mask": int(lt.alert.category_t.all_categories)})
            handle = session.add_torrent(params)
            reader = piece_server.PieceServer(handle, info, root, Path("fixture/Game"))

            def pump(condition):
                end = time.monotonic() + 5
                while time.monotonic() < end:
                    session.wait_for_alert(50)
                    alerts = session.pop_alerts()
                    for alert in alerts:
                        reader.accept(alert)
                    if condition(alerts):
                        return
                self.fail("Timed out waiting for the local torrent")

            def read_missing():
                with socket.socket(socket.AF_UNIX) as stream:
                    stream.settimeout(8)
                    stream.connect(str(reader.path))
                    client = HTTPConnection("localhost")
                    client.sock = stream
                    client.request("GET", "/file/0", headers={"Range": f"bytes={block}-{block + 255}"})
                    response = client.getresponse()
                    return response.status, response.read()

            with ThreadPoolExecutor(max_workers=1) as requests:
                try:
                    pump(lambda _: handle.status().state == lt.torrent_status.downloading)
                    result = requests.submit(read_missing)
                    pump(lambda _: 1 in reader.pending)
                    self.assertFalse(result.done())
                    progress = reader.update_progress(0)[1]
                    self.assertEqual((progress["foreground"], progress["received"], progress["requested"]), (1, 0, 0))
                    handle.add_piece(1, bytes(block), 0)
                    pump(lambda alerts: any(isinstance(a, lt.hash_failed_alert) for a in alerts))
                    self.assertFalse(handle.have_piece(1))
                    self.assertFalse(result.done())
                    handle.add_piece(1, good[block:2 * block], 0)
                    pump(lambda _: result.done())
                    self.assertEqual(result.result(), (206, good[block:block + 256]))
                finally:
                    reader.close()

    def test_paused_completed_transfer_serves_ranges_after_restart(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            work = root / "data"
            work.mkdir()
            status = root / "status"
            status.mkdir()
            first = bytes(range(251)) * 187
            second = bytes(reversed(range(251))) * 250
            excluded = b"outside" * 4000
            metadata = root / "fixture.torrent"
            metadata.write_bytes(make_torrent(root / "seed", [("fixture/Game/first.bin", first),
                                                              ("fixture/Game/audio.rpf", second),
                                                              ("fixture/Other/discard.txt", excluded)]))
            fixture_data = root / "input.bin"
            fixture_data.write_bytes(first + second + excluded)
            # Feed only selected pieces into the real receiver session without peers.
            # The last Game piece stores its excluded suffix in the native part file.
            inject = """
from pathlib import Path
import runpy
import sys
import time
from types import SimpleNamespace
from unittest.mock import patch
import libtorrent as lt

fixture = Path(sys.argv[1]).read_bytes()
status = Path(sys.argv[2])
real_add = lt.session.add_torrent
real_pop = lt.session.pop_alerts
real_flush = lt.torrent_handle.flush_cache
flush_pending = None

def add_pieces(session, params):
    handle = real_add(session, params)
    deadline = time.monotonic() + 5
    while handle.status().state != lt.torrent_status.downloading:
        if time.monotonic() >= deadline:
            raise RuntimeError("Fixture torrent did not reach the downloading state")
        time.sleep(.01)
    size = params.ti.piece_length()
    for index, priority in enumerate(params.piece_priorities):
        if priority:
            handle.add_piece(index, fixture[index * size:(index + 1) * size], 0)
    return handle

def gate_flush(handle):
    global flush_pending
    flush_pending = handle

def poll_alerts(session):
    global flush_pending
    if flush_pending is not None:
        if (status / "flush-allowed").exists():
            real_flush(flush_pending)
            flush_pending = None
        else:
            (status / "flush-requested").touch()
    return real_pop(session)

if not (status / "resume.bin").exists():
    lt.session.add_torrent = add_pieces
    lt.session.pop_alerts = poll_alerts
    lt.torrent_handle.flush_cache = gate_flush
sys.argv = sys.argv[3:]
sys.path.insert(0, str(Path(sys.argv[0]).parent))
# The fixture only writes a few KiB and can use a small temporary filesystem.
with patch("shutil.disk_usage", return_value=SimpleNamespace(free=64 << 30)):
    runpy.run_path(sys.argv[0], run_name="__main__")
"""
            command = [sys.executable, "-c", inject, str(fixture_data), str(status),
                       str(Path(__file__).with_name("receive.py")),
                       "--work", str(work), "--status", str(status), "--metainfo", str(metadata)]
            for attempt in range(2):
                previous_checkpoint = None
                if attempt:
                    checkpoint = lt.read_resume_data((status / "resume.bin").read_bytes())
                    self.assertTrue(checkpoint.flags & lt.torrent_flags.paused)
                    # An older checkpoint can have independent piece priorities.
                    # They must not interfere with resuming a completed download.
                    checkpoint.piece_priorities = [1] * len(checkpoint.have_pieces)
                    (status / "resume.bin").write_bytes(lt.write_resume_data_buf(checkpoint))
                    previous_checkpoint = (status / "resume.bin").stat().st_mtime_ns
                    (status / "progress.json").unlink()
                with (root / "receiver.log").open("w+") as log:
                    options = ["--request-timeout", "60", "--audio-ahead-pieces", "0"] if attempt else []
                    process = subprocess.Popen(command + options, stdout=log, stderr=log)
                    try:
                        flush_allowed = status / "flush-allowed"
                        for _ in range(150):
                            progress = status / "progress.json"
                            if process.poll() is not None:
                                log.seek(0)
                                self.fail(log.read())
                            if not attempt and not flush_allowed.exists() and (status / "flush-requested").exists():
                                self.assertFalse((status / "resume.bin").exists())
                                flush_allowed.touch()
                            if (progress.exists() and json.loads(progress.read_text())["complete"]
                                    and (status / "resume.bin").exists()):
                                # The pause must already have reached libtorrent.
                                saved = lt.read_resume_data((status / "resume.bin").read_bytes())
                                fresh = (status / "resume.bin").stat().st_mtime_ns != previous_checkpoint
                                if fresh and saved.flags & lt.torrent_flags.paused:
                                    break
                            time.sleep(.1)
                        else:
                            self.fail("Receiver did not checkpoint the finished torrent")
                        report = json.loads(progress.read_text())
                        self.assertEqual(report["uploaded"], 0)
                        self.assertEqual(report["peers"], 0)
                        self.assertEqual(report["request_timeout_seconds"], 60 if attempt else 12)
                        self.assertEqual(report["audio_ahead_pieces"], 0 if attempt else (512 << 20) // 16384)
                        if not attempt:
                            self.assertEqual(report["audio_window"]["slots"], 6)
                            self.assertTrue(flush_allowed.exists())
                        self.assertFalse((work / "fixture/Other/discard.txt").exists())
                        if attempt:
                            info = lt.torrent_info(str(metadata))
                            fs = info.files()
                            audio = next(i for i in range(fs.num_files()) if fs.file_name(i) == "audio.rpf")
                            interior = fs.file_offset(audio) // info.piece_length() + 1
                            self.assertTrue(saved.have_pieces[interior])
                            # Libtorrent omits the per-piece array on finished torrents.
                            self.assertEqual(saved.file_priorities[audio], 6)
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
                            self.assertEqual(set(names), {"first.bin", "audio.rpf"})
                            connection.request("GET", f"/file/{names['audio.rpf']}",
                                               headers={"Range": "bytes=1700-20000"})
                            response = connection.getresponse()
                            self.assertEqual(response.status, 206)
                            self.assertEqual(response.read(), second[1700:20001])
                            tail = len(second) - 502
                            connection.request("GET", f"/file/{names['audio.rpf']}",
                                               headers={"Range": f"bytes={tail}-{len(second) - 1}"})
                            response = connection.getresponse()
                            self.assertEqual(response.status, 206)
                            self.assertEqual(response.read(), second[tail:])
                    finally:
                        # Restart from the on-disk checkpoint without a graceful flush.
                        if attempt:
                            process.terminate()
                        else:
                            process.kill()
                        try:
                            process.wait(timeout=10)
                        except subprocess.TimeoutExpired:
                            process.kill()
                            process.wait()
                    if attempt:
                        log.seek(0)
                        self.assertEqual(process.returncode, 0, log.read())


if __name__ == "__main__":
    unittest.main()
