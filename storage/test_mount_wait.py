"""Exercise cold read notifications on the PC with python3-llfuse installed."""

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


class StorageWaitTest(unittest.TestCase):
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
