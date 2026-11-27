"""Read-only, piece-verified HTTP ranges for a running libtorrent session."""

from collections import Counter, OrderedDict, deque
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
HEARTBEAT_TIMEOUT = 45
CONTINUATION_GRACE = 12
ALERT_RETRY = 5
WIRE_BLOCK = 16 << 10


class PieceWaiting(TimeoutError):
    def __init__(self, piece, verified, blocks):
        super().__init__(f"Waiting for piece {piece}")
        self.piece = piece
        self.verified = verified
        self.blocks = blocks


class PendingPiece:
    def __init__(self, priority=0):
        self.future = Future()
        self.original_priority = priority
        self.foreground = 0
        self.speculative = 0
        self.background_priority = False
        self.critical = False
        self.resume_until = 0
        self.started = time.monotonic()
        self.retry_at = self.started + ALERT_RETRY
        self.received_blocks = 0


class PieceWindow:
    """Advance a bounded band of regular priorities in front of the player."""

    def __init__(self, handle, last_piece, width, slots=6, base_priorities=None):
        self.handle = handle
        self.last_piece = last_piece
        self.width = width
        self.slots = slots
        self.base_priorities = base_priorities
        self.anchor = None
        self.candidates = deque()
        self.active = {}  # Replaced priorities within the current band.

    def move(self, piece, pinned=()):
        if self.anchor is not None and piece <= self.anchor:
            return
        self.anchor = piece
        end = min(piece + self.width, self.last_piece)
        for index in tuple(self.active):
            if piece < index <= end:
                continue
            previous = self.active.pop(index)
            if index not in pinned and not self.handle.have_piece(index):
                self.handle.piece_priority(index, previous)
        self.candidates = deque(range(piece + 1, end + 1))
        self.fill()

    def fill(self):
        self.active = {p: priority for p, priority in self.active.items() if not self.handle.have_piece(p)}
        while self.candidates and len(self.active) < self.slots:
            piece = self.candidates.popleft()
            if piece not in self.active and not self.handle.have_piece(piece):
                self.active[piece] = (self.base_priorities[piece] if self.base_priorities is not None
                                      else self.handle.piece_priority(piece))
                self.handle.piece_priority(piece, 7)

    def report(self):
        return dict(cursor=self.anchor, width=self.width, slots=self.slots, promoted=sorted(self.active))


class PieceServer:
    def __init__(self, handle, info, directory, relative_root, audio_ahead=0, base_priorities=None):
        if not info.info_hashes().has_v1():
            raise ValueError("This reader needs v1 piece hashes")
        self.handle = handle
        self.info = info
        self.lock = threading.Lock()
        self.cache = OrderedDict()
        self.pending = {}
        self.verified = 0
        self.base_priorities = base_priorities
        self.closed = False
        self.files = {}
        self.windows = {}
        self.audio_index = None
        self.bvh_index = None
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
                self.windows[index] = PieceWindow(handle, last, audio_ahead, base_priorities=base_priorities)
            if size and relative.as_posix() == "pack/core_bvh4/core_bvh4.rpf":
                last = (storage.file_offset(index) + size - 1) // info.piece_length()
                self.bvh_index = index
                self.windows[index] = PieceWindow(handle, last, 3, slots=2, base_priorities=base_priorities)
        self.manifest = json.dumps(entries).encode()
        content_id = str(info.info_hashes().v1)
        managed = [self.bvh_index] if self.bvh_index is not None else []
        self.identity = json.dumps({"id": content_id, "piece_length": info.piece_length(), "files": entries,
                                    "managed_lookahead_files": managed}).encode()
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
        with self.lock:
            for window in self.windows.values():
                window.fill()
            self.active_heads = {p for p in self.active_heads if not self.handle.have_piece(p)}
            while self.heads and len(self.active_heads) < 3:
                piece = self.heads.popleft()
                if not self.handle.have_piece(piece):
                    self.handle.piece_priority(piece, 7)
                    self.active_heads.add(piece)

    def release_unused(self, index, request, now):
        # The caller holds self.lock. A heartbeat keeps a single critical request
        # alive across the short gap before its next HTTP connection.
        if request.foreground or request.resume_until > now:
            return
        if not self.handle.have_piece(index):
            if request.critical:
                # Libtorrent resets the priority to 1 when removing a deadline.
                self.handle.reset_piece_deadline(index)
            in_window = any(index in window.active for window in self.windows.values())
            keep_high = (request.speculative and request.background_priority) or index in self.active_heads or in_window
            self.handle.piece_priority(index, 7 if keep_high else request.original_priority)
        request.critical = False
        if not request.speculative:
            del self.pending[index]

    def update_progress(self, verified):
        now = time.monotonic()
        with self.lock:
            self.verified = max(self.verified, verified)
            for index, request in list(self.pending.items()):
                if not request.foreground and (request.critical or not request.speculative):
                    self.release_unused(index, request, now)
            waiting = dict(self.pending)
        if not waiting:
            return {}
        # The Python binding also includes endpoints in its block records. Only
        # state counters for outstanding reads leave this method.
        partials = {p['piece_index']: p for p in self.handle.get_download_queue() if p['piece_index'] in waiting}
        copies = self.handle.piece_availability()
        result = {}
        for index, request in waiting.items():
            partial = partials.get(index, {})
            states = Counter(b['state'] for b in partial.get('blocks', ()))
            total = (self.info.piece_size(index) + WIRE_BLOCK - 1) // WIRE_BLOCK
            have = self.handle.have_piece(index)
            received = total if have else states[2] + states[3]  # writing and finished
            with self.lock:
                if self.pending.get(index) is not request:
                    continue
                request.received_blocks = received
                result[index] = dict(foreground=request.foreground, speculative=request.speculative,
                                     deadline=request.critical, age_seconds=round(now - request.started, 1),
                                     have=have, received=received, requested=states[1], total=total,
                                     advertised_copies=copies[index] if index < len(copies) else None)
        return result

    def window_status(self, *, bvh=False):
        with self.lock:
            window = self.windows.get(self.bvh_index if bvh else self.audio_index)
            return window.report() if window else None

    def advance_window(self, window, index):
        # Keep real deadlines and independently promoted reads when the band
        # advances. A managed background reader alone cannot pin an old slot.
        pinned = {i for i, r in self.pending.items()
                  if r.critical or r.foreground or (r.speculative and r.background_priority)}
        window.move(index, pinned | self.active_heads)

    def piece(self, index, background=False, window=None, *, deadline=None, heartbeat=False, promote_background=True):
        if deadline is None:
            deadline = time.monotonic() + READ_TIMEOUT
        with self.lock:
            if self.closed:
                raise OSError("Transfer stopped")
            if index in self.cache:
                self.cache.move_to_end(index)
                if window is not None and not background:
                    self.advance_window(window, index)
                return self.cache[index]
            request = self.pending.get(index)
            available = self.handle.have_piece(index)
            if request is None:
                priority = (self.base_priorities[index] if self.base_priorities is not None
                            else self.handle.piece_priority(index))
                if self.base_priorities is None:
                    for candidate in self.windows.values():
                        if index in candidate.active:
                            priority = candidate.active[index]
                            break
                request = self.pending[index] = PendingPiece(priority)
                if available:
                    self.handle.read_piece(index)
            if background:
                request.speculative += 1
                if promote_background and not request.background_priority:
                    request.background_priority = True
                    if not available and not request.critical:
                        self.handle.piece_priority(index, 7)
            else:
                request.foreground += 1
                if not available and not request.critical:
                    # A piece_finished_alert triggers read_piece. Omitting the
                    # alert flag also avoids a spurious disk error on cancellation.
                    self.handle.set_piece_deadline(index, 0)
                    request.critical = True
                if window is not None:
                    self.advance_window(window, index)
        try:
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    with self.lock:
                        if request.future.done():
                            return request.future.result()
                        if self.handle.have_piece(index):
                            raise OSError("Reading the verified piece from disk timed out")
                        if heartbeat and not background:
                            request.resume_until = time.monotonic() + CONTINUATION_GRACE
                        raise PieceWaiting(index, self.verified, request.received_blocks)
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
                if background:
                    request.speculative -= 1
                else:
                    request.foreground -= 1
                if self.pending.get(index) is request:
                    self.release_unused(index, request, time.monotonic())

    def accept(self, alert):
        if isinstance(alert, lt.piece_finished_alert):
            with self.lock:
                if alert.piece_index in self.pending:
                    self.handle.read_piece(alert.piece_index)
            return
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

    def read(self, index, start, end, background=False, heartbeat=False):
        base, _ = self.files[index]
        piece_size = self.info.piece_length()
        window = self.windows.get(index)
        if index == self.bvh_index and (start % 4096 or end - start >= 16384
                                       or (base + end) // piece_size >= window.last_piece):
            # Opening the archive probes its footer before the forward BVH scan.
            window = None
        deadline = time.monotonic() + (HEARTBEAT_TIMEOUT if heartbeat and not background else READ_TIMEOUT)
        position = base + start
        parts = []
        while position <= base + end:
            number, offset = divmod(position, piece_size)
            data = self.piece(number, background, window, deadline=deadline, heartbeat=heartbeat,
                              promote_background=index != self.bvh_index)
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
        background = self.headers.get("X-Read-Ahead") == "1"
        heartbeat = self.headers.get("X-Storage-Wait") == "1"
        try:
            data = reader.read(index, start, end, background, heartbeat)
        except PieceWaiting as error:
            headers = {"Retry-After": "1"}
            if not background:
                headers.update({"X-Storage-State": "waiting", "X-Storage-Progress": str(error.verified),
                                "X-Storage-Piece": str(error.piece), "X-Storage-Piece-Blocks": str(error.blocks)})
            self.reply(503, **headers)
            return
        except (TimeoutError, OSError, RuntimeError) as error:
            logging.warning("Read unavailable on file %d [%d,%d]: %s", index, start, end, error)
            self.reply(503, **{"Retry-After": "1"})
            return
        self.reply(206, data, **{"Content-Range": f"bytes {start}-{end}/{size}"})
