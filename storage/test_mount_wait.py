"""Exercise cold read notifications on the PC with python3-llfuse installed."""

from concurrent.futures import ThreadPoolExecutor
import os
from http.server import BaseHTTPRequestHandler
import json
from pathlib import Path
import socket
import socketserver
import tempfile
import threading
import unittest
from unittest.mock import Mock, patch

from block_cache import BlockCache
from mount import BLOCK_SIZE, Remote, RpfHeaders, StorageStalled, TransferProgress, VerifiedMount


class TransportRecoveryTest(unittest.TestCase):
    def test_foreground_read_survives_a_recreated_socket(self):
        class Source(BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_response(206)
                self.send_header("Content-Range", "bytes 0-3/8")
                self.send_header("Content-Length", "4")
                self.end_headers()
                self.wfile.write(b"data")

            def log_message(self, *args):
                pass

        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "server.sock"
            # The old socket remains on disk after SSH exits.
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as old:
                old.bind(str(path))
            remote = Remote(str(path))
            self.addCleanup(lambda: getattr(remote.local, "http", None) and remote.local.http.close())
            attempts = []
            service = thread = None

            def reconnect(delay):
                nonlocal service, thread
                attempts.append(delay)
                if len(attempts) == 3:
                    path.unlink()
                    service = socketserver.UnixStreamServer(str(path), Source)
                    thread = threading.Thread(target=service.serve_forever, kwargs={"poll_interval": 0.01})
                    thread.start()

            try:
                with patch("mount.time.sleep", side_effect=reconnect):
                    data = remote.get("/file/3", 206, {"X-Storage-Wait": "1"}, "bytes 0-3/8")
                self.assertEqual(data, b"data")
                self.assertEqual(attempts, [0.25, 0.5, 1.0])
            finally:
                if service is not None:
                    service.shutdown()
                    thread.join()
                    service.server_close()

    def test_offline_foreground_read_has_a_deadline(self):
        with tempfile.TemporaryDirectory() as directory:
            remote = Remote(str(Path(directory) / "missing.sock"))
            with patch("mount.TRANSPORT_RETRY_SECONDS", 0):
                with self.assertRaisesRegex(StorageStalled, "connection did not recover"):
                    remote.get("/file/3", 206, {"X-Storage-Wait": "1"})


class TableHeaderTest(unittest.TestCase):
    def test_verified_first_page_is_readable_while_the_next_piece_is_missing(self):
        first = bytes(range(256)) * 16
        requests = []
        class Source(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_GET(self):
                if self.path == "/manifest":
                    body = json.dumps({"files": [[3, "data/ttdb/ui/table.ttpf", BLOCK_SIZE]]}).encode()
                    self.send_response(200)
                else:
                    span = self.headers["Range"]
                    requests.append((span, self.headers.get("X-Storage-Wait")))
                    if span == "bytes=0-4095":
                        body = first
                        self.send_response(206)
                        self.send_header("Content-Range", f"bytes 0-4095/{BLOCK_SIZE}")
                    else:
                        body = b""
                        self.send_response(503)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                if body:
                    self.wfile.write(body)

            def log_message(self, *args):
                pass

        with tempfile.TemporaryDirectory() as tmp:
            path = str(Path(tmp) / "pieces.sock")
            with socketserver.ThreadingUnixStreamServer(path, Source) as server:
                server.daemon_threads = True
                serving = threading.Thread(target=server.serve_forever, daemon=True)
                serving.start()
                remote = Remote(path)
                self.addCleanup(remote.block.cache_clear)
                try:
                    VerifiedMount(remote)
                    remote.local.reader_pid = os.getpid()
                    self.assertEqual(remote.header(3, 0, 4096, BLOCK_SIZE), first)
                    self.assertEqual(remote.header(3, 15, 40, BLOCK_SIZE), first[15:40])
                    self.assertEqual(requests, [("bytes=0-4095", "1")])
                    with self.assertRaises(OSError):
                        remote.block(3, 0, BLOCK_SIZE)
                    self.assertEqual(requests[1:], [(f"bytes=0-{BLOCK_SIZE - 1}", "1")] * 2)
                finally:
                    if getattr(remote.local, "http", None):
                        remote.local.http.close()
                    if getattr(remote.local, "events", None):
                        remote.local.events.close()
                    server.shutdown()
                    serving.join()

    def test_complete_cached_block_skips_network_and_pages_stay_bounded(self):
        with tempfile.TemporaryDirectory() as tmp:
            remote = Remote("/unused")
            remote.headers = RpfHeaders(max_pages=2)
            remote.headers.tables.add(8)
            remote.cache = BlockCache(Path(tmp), 2 * BLOCK_SIZE, "a" * 40)
            self.addCleanup(remote.cache.owner.close)
            remote.get = Mock(side_effect=AssertionError("unexpected network read"))
            data = bytes(range(256)) * (BLOCK_SIZE // 256)
            remote.cache.put(remote.cache.key(8, 0), data)
            self.assertEqual(remote.header(8, 100, 4097, BLOCK_SIZE), data[100:4097])
            self.assertLessEqual(len(remote.headers.pages), 2)
            self.assertIsNone(remote.header(8, BLOCK_SIZE // 2, BLOCK_SIZE, BLOCK_SIZE))
            remote.get.assert_not_called()

    def test_incorrect_range_and_short_responses_never_enter_the_page_cache(self):
        remote = Remote("/unused")
        remote.headers.tables.add(8)
        connection = Mock()
        wrong = Mock(status=206, getheader=Mock(return_value=f"bytes 1-4096/{BLOCK_SIZE}"))
        short = Mock(status=206, getheader=Mock(return_value=f"bytes 0-4095/{BLOCK_SIZE}"),
                     read=Mock(return_value=b"short"))
        connection.getresponse.side_effect = [wrong, wrong, short]
        with patch("mount.UnixHTTP", return_value=connection):
            with self.assertRaisesRegex(OSError, "different byte range"):
                remote.header(8, 0, 4096, BLOCK_SIZE)
            with self.assertRaisesRegex(OSError, "Short read"):
                remote.header(8, 0, 4096, BLOCK_SIZE)
        self.assertIsNone(remote.headers.read(8, 0, 4096))


class RpfHeaderTest(unittest.TestCase):
    def test_reads_only_verified_header_pages_and_handles_partial_tails(self):
        cache = RpfHeaders()
        cache.archives.add(3)
        start = 1 << 20
        page = cache.PAGE
        data = bytearray((b"abcdefg" * 2000)[:2 * page + 17])
        data[5:9] = b"9FPR"  # A marker inside an ordinary page.
        data[page:page + 4] = b"9FPR"
        data = bytes(data)
        cache.remember(3, start, data)
        self.assertIsNone(cache.read(3, start + 5, start + 9))
        self.assertIsNone(cache.read(3, start + page - 2, start + page + 2))
        self.assertEqual(cache.read(3, start + page + 7, start + len(data)), data[page + 7:])
        self.assertIsNone(cache.read(3, start + 2 * page, start + len(data) + 1))
        self.assertIsNone(cache.read(4, start + page, start + page + 4))

    def test_page_budget_evicts_the_least_recently_read_page(self):
        cache = RpfHeaders(max_pages=2)
        cache.archives.add(1)
        page = cache.PAGE
        cache.remember(1, 0, b"9FPR" + bytes(2 * page - 4))
        self.assertEqual(cache.read(1, 0, 4), b"9FPR")
        cache.remember(1, 2 * page, b"9FPR")
        self.assertIsNone(cache.read(1, page, page + 1))
        self.assertEqual(cache.read(1, 0, 4), b"9FPR")
        self.assertEqual(cache.read(1, 2 * page, 2 * page + 4), b"9FPR")


class ScatteredPageTest(unittest.TestCase):
    def test_only_recognized_aligned_probes_fetch_an_exact_page(self):
        remote = Remote("/unused")
        manifest = {"files": [[5, "pack/core_bvh4/core_bvh4.rpf", 3 * BLOCK_SIZE],
                              [6, "other/core_bvh4.rpf", 3 * BLOCK_SIZE],
                              [7, "anim.rpf", 3 * BLOCK_SIZE],
                              [8, "navmeshes.rpf", 3 * BLOCK_SIZE],
                              [9, "levels.rpf", 3 * BLOCK_SIZE]]}
        remote.get = Mock(return_value=json.dumps(manifest).encode())
        VerifiedMount(remote)
        page = remote.headers.PAGE
        start = BLOCK_SIZE + 11 * page
        size = 3 * BLOCK_SIZE
        self.assertIsNone(remote.header(6, start, start + page, size))
        self.assertIsNone(remote.header(5, start + 1, start + 17, size))
        self.assertIsNone(remote.header(5, start, start + 5 * page, size))
        self.assertIsNone(remote.header(5, BLOCK_SIZE - page, BLOCK_SIZE + page, size))
        data = b"probe" + bytes(page - 5)
        remote.get = Mock(return_value=data)
        interval = f"{start}-{start + page - 1}"
        for index in (5, 7, 8, 9):
            with self.subTest(index=index):
                remote.get.reset_mock()
                self.assertEqual(remote.header(index, start, start + page, size), data)
                remote.get.assert_called_once_with(
                    f"/file/{index}", 206, {"Range": f"bytes={interval}", "X-Read-Ahead": "1"},
                    f"bytes {interval}/{size}", None,
                )
                self.assertEqual(remote.header(index, start + 2, start + 5, size), b"obe")
                self.assertEqual(remote.get.call_count, 1)

    def test_verified_whole_block_already_contains_scattered_probes(self):
        remote = Remote("/unused")
        remote.headers.archives.add(5)
        remote.headers.scatter.add(5)
        start = BLOCK_SIZE
        data = bytearray(BLOCK_SIZE)
        data[4096:4100] = b"page"
        remote.get = Mock(return_value=bytes(data))
        self.addCleanup(remote.block.cache_clear)
        remote.block(5, start, 3 * BLOCK_SIZE)
        self.assertEqual(remote.header(5, start + 4096, start + 4100, 3 * BLOCK_SIZE), b"page")
        remote.get.assert_called_once()


class PersistentPageTest(unittest.TestCase):
    def mount(self, directory, identity="a" * 40, budget=2 * BLOCK_SIZE):
        remote = Remote("/unused")
        remote.headers.archives.add(5)
        remote.headers.scatter.add(5)
        remote.headers.tables.add(8)
        remote.cache = BlockCache(directory, budget, identity)
        return remote

    def test_restart_keeps_pages_and_blocks_separate_with_one_budget(self):
        page = RpfHeaders.PAGE
        first = b"t" * page
        block = first + bytes(BLOCK_SIZE - page)
        budget = BLOCK_SIZE + page + 64
        with tempfile.TemporaryDirectory() as tmp:
            remote = self.mount(tmp, budget=budget)
            remote.get = Mock(return_value=first)
            self.assertEqual(remote.header(5, 0, page, BLOCK_SIZE), first)
            cache = remote.cache
            cache.put(cache.key(5, 0), block)
            self.assertEqual(cache.bytes, budget)
            cache.owner.close()

            remote = self.mount(tmp, budget=budget)
            cache = remote.cache
            self.addCleanup(cache.owner.close)
            remote.get = Mock(side_effect=AssertionError("unexpected network read"))
            self.assertEqual(cache.get(cache.key(5, 0), BLOCK_SIZE), block)
            self.assertEqual(remote.header(5, 19, 39, BLOCK_SIZE), first[19:39])
            self.assertEqual(list(cache.entries), [cache.key(5, 0), cache.page_key(5, 0)])
            cache.put(cache.page_key(8, 0), b"x" * page)
            self.assertIsNone(cache.get(cache.key(5, 0), BLOCK_SIZE))
            self.assertEqual(cache.bytes, 2 * (32 + page))
            remote.get.assert_not_called()

    def test_scattered_table_probe_fetches_exact_bytes_and_survives_remount(self):
        page = RpfHeaders.PAGE
        start = BLOCK_SIZE + 10 * page
        count = 6 * page
        size = 3 * BLOCK_SIZE
        data = (b"terrain" * (count // 7 + 1))[:count]
        with tempfile.TemporaryDirectory() as tmp:
            remote = self.mount(tmp)
            remote.get = Mock(return_value=data)
            bounds = f"{start}-{start + count - 1}"
            try:
                self.assertEqual(remote.header(8, start, start + count, size), data)
                self.assertIsNone(remote.header(8, start + count, start + count + 9 * page, size))
                remote.get.assert_called_once_with(
                    "/file/8", 206, {"Range": f"bytes={bounds}", "X-Read-Ahead": "1"},
                    f"bytes {bounds}/{size}", None,
                )
            finally:
                remote.cache.owner.close()

            remote = self.mount(tmp)
            remote.get = Mock(side_effect=AssertionError("unexpected network read"))
            try:
                self.assertEqual(remote.header(8, start + 3, start + count, size), data[3:])
                remote.get.assert_not_called()
            finally:
                remote.cache.owner.close()

    def test_other_torrents_miss_and_corrupt_pages_require_a_verified_replacement(self):
        page = RpfHeaders.PAGE
        expected = b"v" * page
        with tempfile.TemporaryDirectory() as tmp:
            remote = self.mount(tmp)
            cache = remote.cache
            first_key = cache.page_key(8, 0)
            cache.put(first_key, expected)
            cache.owner.close()
            other = self.mount(tmp, identity="b" * 40)
            self.assertIsNone(other.cache.get(other.cache.page_key(8, 0), page))
            other.cache.owner.close()

            record = Path(tmp) / first_key
            with record.open("r+b") as stream:
                stream.seek(42)
                stream.write(b"!")
            remote = self.mount(tmp)
            cache = remote.cache
            remote.get = Mock(side_effect=[OSError("source unavailable"), expected])
            with self.assertLogs(level="WARNING"), self.assertRaisesRegex(OSError, "source unavailable"):
                remote.header(8, 0, page, BLOCK_SIZE)
            self.assertFalse(record.exists())
            self.assertEqual(remote.header(8, 0, page, BLOCK_SIZE), expected)
            self.assertEqual(remote.get.call_count, 2)
            cache.owner.close()

            remote = self.mount(tmp)
            self.addCleanup(remote.cache.owner.close)
            remote.get = Mock(side_effect=AssertionError("unexpected network read"))
            self.assertEqual(remote.header(8, 7, 29, BLOCK_SIZE), expected[7:29])

    def test_only_complete_pages_and_a_file_tail_are_persisted(self):
        page = RpfHeaders.PAGE
        size = page + 18
        with tempfile.TemporaryDirectory() as tmp:
            remote = self.mount(tmp)
            cache = remote.cache
            self.addCleanup(cache.owner.close)
            remote.get = Mock(side_effect=[b"h" * (page - 1), b"e" * 18])
            self.assertEqual(remote.header(8, 1, page, size), b"h" * (page - 1))
            self.assertEqual(list(cache.entries), [])
            self.assertEqual(remote.header(8, page, size, size), b"e" * 18)
            self.assertEqual(list(cache.entries), [cache.page_key(8, page)])
            self.assertEqual(cache.get(cache.page_key(8, page), 18), b"e" * 18)


class StorageWaitTest(unittest.TestCase):
    def test_speculation_is_bounded_and_a_foreground_read_can_pass(self):
        remote = Remote("/unused")
        release = threading.Event()
        condition = threading.Condition()
        active = 0
        peak = 0

        def fetch(_path, _status, headers, _range, _progress):
            nonlocal active, peak
            if headers.get("X-Read-Ahead") == "1":
                with condition:
                    active += 1
                    peak = max(active, peak)
                    condition.notify_all()
                try:
                    if not release.wait(3):
                        raise TimeoutError("test did not release the warmers")
                finally:
                    with condition:
                        active -= 1
            return b"x"

        def foreground():
            remote.local.reader_pid = os.getpid()
            return remote.verified_range(9, 0, 1, 1, None)

        remote.get = fetch
        with ThreadPoolExecutor(max_workers=7) as pool:
            warm = [pool.submit(remote.verified_range, i, 0, 1, 1, None) for i in range(6)]
            try:
                with condition:
                    self.assertTrue(condition.wait_for(lambda: active == 4, timeout=2))
                self.assertEqual(pool.submit(foreground).result(timeout=1), b"x")
            finally:
                release.set()
            self.assertEqual([job.result() for job in warm], [b"x"] * 6)
        self.assertEqual(peak, 4)

    def test_only_advancing_transfer_or_piece_counts_extend_a_wait(self):
        now = [0]
        renew = Mock()
        def response(total, index, blocks):
            fields = {"X-Storage-State": "waiting", "X-Storage-Progress": str(total),
                      "X-Storage-Piece": str(index), "X-Storage-Piece-Blocks": str(blocks)}
            return Mock(getheader=fields.get)
        with patch("mount.time.monotonic", side_effect=lambda: now[0]):
            transfer = TransferProgress()
            self.assertFalse(transfer.observe(response("broken", 2, 1), renew))
            self.assertTrue(transfer.observe(response(10, 2, 1), renew))
            now[0] = 250
            self.assertTrue(transfer.observe(response(10, 2, 2), renew))
            now[0] = 500
            self.assertTrue(transfer.observe(response(20, 2, 2), renew))
            now[0] = 750
            self.assertTrue(transfer.observe(response(20, 3, 0), renew))
            self.assertTrue(transfer.observe(response(10, 2, 4), renew))
            self.assertTrue(transfer.observe(response(20, 3, 0), renew))
            self.assertEqual(renew.call_count, 3)
            now[0] = 1080
            with self.assertRaises(StorageStalled):
                transfer.observe(response(20, 3, 0), renew)

    def test_pending_responses_return_only_the_eventual_verified_range(self):
        def reply(status, headers, data):
            return Mock(status=status, getheader=headers.get, read=Mock(return_value=data))
        waiting = {"X-Storage-State": "waiting", "X-Storage-Progress": "500"}
        remote = Remote("/unused/pieces.sock")
        conn = remote.local.http = Mock()
        conn.getresponse.side_effect = [
            reply(503, waiting, b""),
            reply(503, {**waiting, "X-Storage-Progress": "700"}, b""),
            reply(206, {"Content-Range": "bytes 0-3/4"}, b"data"),
        ]
        notify = Mock()
        with patch("mount.time.sleep"):
            data = remote.get("/file/5", 206, {"Range": "bytes=0-3", "X-Storage-Wait": "1"},
                              "bytes 0-3/4", notify)
        self.assertEqual(data, b"data")
        notify.assert_called_once_with()
        self.assertEqual(conn.request.call_count, 3)

    def test_finishes_failed_and_successful_reads_and_skips_cache_hits(self):
        with tempfile.TemporaryDirectory() as tmp, socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as listener:
            remote = Remote(str(Path(tmp) / "pieces.sock"))
            remote.local.reader_pid = os.getpid()
            self.addCleanup(lambda: remote.local.events.close())
            self.addCleanup(remote.block.cache_clear)
            listener.bind(remote.wait_path)
            listener.settimeout(1)
            remote.get = Mock(side_effect=[OSError("read failed"), b"data"])
            with self.assertRaises(OSError):
                remote.block(5, 0, 4)
            self.assertEqual(remote.block(5, 0, 4), b"data")
            ids = []
            for _ in range(2):
                begin = listener.recv(128).split()
                end = listener.recv(128).split()
                self.assertEqual(begin[0], b"B")
                self.assertEqual(begin[2], str(os.getpid()).encode())
                self.assertEqual(end, [b"E", *begin[1:]])
                ids.append(begin[1])
            self.assertNotEqual(*ids)
            self.assertEqual(remote.block(5, 0, 4), b"data")
            listener.setblocking(False)
            with self.assertRaises(BlockingIOError):
                listener.recv(128)

    def test_client_can_read_without_a_waiting_launcher(self):
        with tempfile.TemporaryDirectory() as tmp:
            remote = Remote(str(Path(tmp) / "pieces.sock"))
            remote.local.reader_pid = os.getpid()
            self.addCleanup(lambda: remote.local.events.close())
            self.addCleanup(remote.block.cache_clear)
            remote.get = Mock(return_value=b"ok")
            self.assertEqual(remote.block(5, 0, 2), b"ok")


if __name__ == "__main__":
    unittest.main()
