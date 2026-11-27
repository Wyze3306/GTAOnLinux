"""Read-only, piece-verified HTTP ranges for a running libtorrent session."""

from collections import OrderedDict, deque
from concurrent.futures import Future, TimeoutError
from hashlib import sha1
from http.server import BaseHTTPRequestHandler
import json
import logging
import os
from pathlib import Path, PurePosixPath
import re
import socketserver
import threading
import time

import libtorrent as lt


READ_TIMEOUT = 180
ALERT_RETRY = 5


class PendingPiece:
    def __init__(self):
        self.future = Future()
        self.waiters = 0
        self.retry_at = time.monotonic() + ALERT_RETRY


class PieceWindow:
    """Raise at most two regular requests without adding streaming deadlines."""

    def __init__(self, handle, last_piece, width):
        self.handle = handle
        self.last_piece = last_piece
        self.width = width
        self.anchor = None
        self.candidates = deque()
        self.active = set()

    def move(self, piece):
        if piece == self.anchor:
            return
        self.anchor = piece
        self.candidates = deque(range(piece + 1, min(piece + self.width, self.last_piece) + 1))
        self.fill()

    def fill(self):
        self.active = {piece for piece in self.active if not self.handle.have_piece(piece)}
        while self.candidates and len(self.active) < 2:
            piece = self.candidates.popleft()
            if piece not in self.active and not self.handle.have_piece(piece):
                self.handle.piece_priority(piece, 7)
                self.active.add(piece)


class PieceServer:
    def __init__(self, handle, info, directory, relative_root, audio_ahead=0):
        if not info.info_hashes().has_v1():
            raise ValueError("This reader needs v1 piece hashes")
        self.handle = handle
        self.info = info
        self.lock = threading.Lock()
        self.cache = OrderedDict()
        self.pending = {}
        self.closed = False
        self.files = {}
        self.audio_index = None
        self.audio_window = None
        entries = []
        storage = info.files()
        for index in range(storage.num_files()):
            path = PurePosixPath(storage.file_path(index))
            if not path.is_relative_to(relative_root):
                continue
            relative = path.relative_to(relative_root)
            if (not relative.parts or ".." in relative.parts or
                    storage.file_flags(index) & (lt.file_storage.flag_symlink | lt.file_storage.flag_pad_file)):
                continue
            size = storage.file_size(index)
            self.files[index] = (storage.file_offset(index), size)
            entries.append([index, relative.as_posix(), size])
            if audio_ahead and size and relative.as_posix() == "audio.rpf":
                last = (storage.file_offset(index) + size - 1) // info.piece_length()
                self.audio_index = index
                self.audio_window = PieceWindow(handle, last, audio_ahead)
        self.manifest = json.dumps(entries).encode()
        content_id = str(info.info_hashes().v1)
        self.identity = json.dumps({"id": content_id, "piece_length": info.piece_length(), "files": entries}).encode()
        # Three background pieces leave room for immediately needed reads.
        preferred = ("packs.rpf", "movies.rpf", "anim.rpf", "data.rpf", "levels.rpf", "navmeshes.rpf",
                     "appdata0.rpf", "common.rpf", "shaders.rpf")
        order = {name: position for position, name in enumerate(preferred)}
        self.heads = deque()
        self.active_heads = set()
        scheduled = set()
        length = info.piece_length()
        for index, name, size in sorted(entries, key=lambda entry: order.get(entry[1], len(order))):
            if size and name.lower().endswith(".rpf"):
                base, _ = self.files[index]
                # Cover the first MiB, even if the beginning straddles two pieces.
                last = (base + min(size, 1 << 20) - 1) // length
                for piece in range(base // length, last + 1):
                    if piece not in scheduled:
                        scheduled.add(piece)
                        self.heads.append(piece)
        self.path = Path(directory) / "pieces.sock"
        if self.path.is_socket():
            self.path.unlink()
        self.http = UnixHTTPServer(str(self.path), RangeHandler)
        os.chmod(self.path, 0o600)
        self.http.reader = self
        threading.Thread(target=self.http.serve_forever, daemon=True).start()

    def prefetch_heads(self):
        if self.audio_window:
            with self.lock:
                self.audio_window.fill()
        self.active_heads = {p for p in self.active_heads if not self.handle.have_piece(p)}
        while self.heads and len(self.active_heads) < 3:
            piece = self.heads.popleft()
            if not self.handle.have_piece(piece):
                self.handle.set_piece_deadline(piece, 15000)
                self.active_heads.add(piece)

    def piece(self, index, background=False, audio=False):
        with self.lock:
            if self.closed:
                raise OSError("Transfer stopped")
            if index in self.cache:
                self.cache.move_to_end(index)
                return self.cache[index]
            request = self.pending.get(index)
            available = self.handle.have_piece(index)
            if request is None:
                request = self.pending[index] = PendingPiece()
                if available:
                    self.handle.read_piece(index)
                else:
                    # The read_piece_alert arrives only once this piece is available.
                    self.handle.set_piece_deadline(index, 5000 if background else 0,
                                                   lt.torrent_handle.alert_when_available)
            elif not background and not available:
                self.handle.set_piece_deadline(index, 0, lt.torrent_handle.alert_when_available)
            if audio and not background and not available:
                self.audio_window.move(index)
            request.waiters += 1
        deadline = time.monotonic() + READ_TIMEOUT
        try:
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError("Piece is unavailable")
                try:
                    return request.future.result(timeout=min(remaining, ALERT_RETRY))
                except TimeoutError:
                    # An availability alert can be lost. Only issue a fresh disk
                    # read when libtorrent confirms the complete piece is present.
                    with self.lock:
                        now = time.monotonic()
                        if self.pending.get(index) is request and now >= request.retry_at:
                            request.retry_at = now + ALERT_RETRY
                            if self.handle.have_piece(index):
                                self.handle.read_piece(index)
        finally:
            with self.lock:
                request.waiters -= 1
                if not request.waiters and self.pending.get(index) is request:
                    del self.pending[index]

    def accept(self, alert):
        if not isinstance(alert, lt.read_piece_alert):
            return
        index = alert.piece
        with self.lock:
            request = self.pending.pop(index, None)
            if request is None:
                return
            future = request.future
            if alert.ec.value():
                future.set_exception(OSError(alert.ec.message()))
                return
            data = alert.buffer
            if (len(data) != self.info.piece_size(index) or
                    sha1(data).digest() != self.info.hash_for_piece(index)):
                future.set_exception(OSError("Piece integrity check failed"))
                return
            self.cache[index] = data
            while len(self.cache) > 4:
                self.cache.popitem(last=False)
            future.set_result(data)

    def read(self, index, start, end, background=False):
        base, _ = self.files[index]
        piece_size = self.info.piece_length()
        position = base + start
        parts = []
        while position <= base + end:
            number, offset = divmod(position, piece_size)
            data = self.piece(number, background, index == self.audio_index)
            length = min(len(data) - offset, base + end + 1 - position)
            parts.append(data[offset:offset + length])
            position += length
        return b"".join(parts)

    def close(self):
        with self.lock:
            self.closed = True
            for request in self.pending.values():
                request.future.set_exception(OSError("Transfer stopped"))
            self.pending.clear()
        self.http.shutdown()
        self.http.server_close()
        self.path.unlink(missing_ok=True)


class UnixHTTPServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True
    request_queue_size = 32


class RangeHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *unused):
        pass

    def reply(self, code, data=b"", **headers):
        self.send_response(code)
        for key, value in headers.items():
            self.send_header(key, value)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if data:
            self.wfile.write(data)

    def do_GET(self):
        reader = self.server.reader
        if self.path == "/files":
            self.reply(200, reader.manifest, **{"Content-Type": "application/json"})
            return
        if self.path == "/manifest":
            self.reply(200, reader.identity, **{"Content-Type": "application/json"})
            return
        path = re.fullmatch(r"/file/(\d+)", self.path)
        if path is None or int(path[1]) not in reader.files:
            self.reply(404)
            return
        index = int(path[1])
        _, size = reader.files[index]
        bounds = re.fullmatch(r"bytes=(\d+)-(\d+)", self.headers.get("Range", ""))
        if not bounds:
            self.reply(416, **{"Content-Range": f"bytes */{size}"})
            return
        start, end = map(int, bounds.groups())
        if not 0 <= start <= end < size or end - start >= (4 << 20):
            self.reply(416, **{"Content-Range": f"bytes */{size}"})
            return
        try:
            data = reader.read(index, start, end, self.headers.get("X-Read-Ahead") == "1")
        except (TimeoutError, OSError, RuntimeError) as error:
            logging.warning("Read unavailable on file %d [%d,%d]: %s", index, start, end, error)
            self.reply(503, **{"Retry-After": "1"})
            return
        self.reply(206, data, **{"Content-Range": f"bytes {start}-{end}/{size}"})
