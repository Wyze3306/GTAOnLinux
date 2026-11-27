"""Exercise cold read notifications on the PC with python3-llfuse installed."""

import os
from pathlib import Path
import socket
import tempfile
import unittest
from unittest.mock import Mock, patch

from mount import Remote, StorageStalled, TransferProgress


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
