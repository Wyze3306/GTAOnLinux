"""Project verified torrent ranges as a read-only filesystem over a private socket."""

import argparse
from collections import OrderedDict, defaultdict
from contextlib import contextmanager, nullcontext
import errno
from functools import lru_cache
import http.client
from itertools import count
import json
import logging
import os
from pathlib import Path, PurePosixPath
import socket
import stat
import threading
import time

import llfuse
from block_cache import BlockCache


class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__("localhost", timeout=190)
        self.path = path

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(self.timeout)
        self.sock.connect(self.path)


class StorageStalled(OSError):
    pass


SCATTERED_ARCHIVES = {
    "anim.rpf",
    "levels.rpf",
    "navmeshes.rpf",
    "pack/core_bvh4/core_bvh4.rpf",
}
TRANSPORT_RETRY_SECONDS = 360


class RpfHeaders:
    """Keep verified archive and TTDB pages in bounded RAM."""

    PAGE = 4096
    SPAN = 8 * PAGE

    def __init__(self, max_pages=8192):
        self.archives = set()
        self.tables = set()
        self.scatter = set()
        self.pages = OrderedDict()
        self.max_pages = max_pages
        self.lock = threading.Lock()

    def remember(self, index, start, data):
        if index in self.scatter:
            self.remember_pages(index, start, data, start + len(data))
        elif index in self.tables and start == 0:
            # A complete first block can also serve future short table reads.
            self.remember_pages(index, start, data[:self.SPAN], len(data))
        elif index in self.archives:
            chunks = {}
            offset = data.find(b"9FPR")
            while offset >= 0:
                if (start + offset) % self.PAGE == 0:
                    for pos in range(offset, min(len(data), offset + self.SPAN), self.PAGE):
                        chunks[index, start + pos] = data[pos:pos + self.PAGE]
                offset = data.find(b"9FPR", offset + 4)
            self.store(chunks)
        return data

    def store(self, chunks):
        if chunks:
            with self.lock:
                for key, page in chunks.items():
                    self.pages[key] = page
                    self.pages.move_to_end(key)
                while len(self.pages) > self.max_pages:
                    self.pages.popitem(last=False)

    def table_header(self, index, start, end):
        return index in self.tables and 0 <= start < end <= self.SPAN

    def narrow(self, index, start, end):
        if self.table_header(index, start, end):
            return True
        # The game probes short records spread across the archives and tables.
        if index in self.tables:
            limit = self.SPAN
        elif index in self.scatter:
            limit = 4 * self.PAGE
        else:
            return False
        return (start >= 0 and start % self.PAGE == 0 and 0 < end - start <= limit
                and start // BLOCK_SIZE == (end - 1) // BLOCK_SIZE)

    def remember_pages(self, index, start, data, size, disk=None):
        # Cache only whole pages (including the actual last page of a file).
        # An unaligned request still returns its exact verified bytes.
        first = (start + self.PAGE - 1) // self.PAGE * self.PAGE
        end = start + len(data)
        chunks = {}
        for pos in range(first, end, self.PAGE):
            length = min(self.PAGE, size - pos)
            if pos + length <= end:
                page = data[pos - start:pos - start + length]
                chunks[index, pos] = page
                if disk is not None:
                    disk.put(disk.page_key(index, pos), page)
        self.store(chunks)

    def read(self, index, start, end, disk=None, size=0):
        if not 0 < end - start <= self.SPAN:
            return None
        if index not in self.archives and index not in self.tables:
            return None
        persistent = disk is not None and (index in self.scatter or index in self.tables)
        chunks = []
        for pos in range(start // self.PAGE * self.PAGE, end, self.PAGE):
            key = (index, pos)
            with self.lock:
                page = self.pages.get(key)
                if page is not None:
                    self.pages.move_to_end(key)
            if page is None and persistent:
                page = disk.get(disk.page_key(index, pos), min(self.PAGE, size - pos))
                if page is not None:
                    self.store({key: page})
            take = min(end - pos, self.PAGE)
            if page is None or len(page) < take:
                return None
            chunks.append(page[max(0, start - pos):take])
        return b"".join(chunks)


class TransferProgress:
    def __init__(self):
        self.previous = None
        self.updated = time.monotonic()

    def observe(self, response, notify):
        if response.getheader("X-Storage-State") != "waiting":
            return False
        numbers = []
        for header in ("X-Storage-Progress", "X-Storage-Piece", "X-Storage-Piece-Blocks"):
            value = response.getheader(header)
            if value is None and header != "X-Storage-Progress":
                numbers.append(-1)
            elif value is not None and len(value) <= 20 and value.isascii() and value.isdecimal():
                numbers.append(int(value))
            else:
                return False
        downloaded, piece, blocks = numbers
        now = time.monotonic()
        if self.previous is not None:
            last_bytes, last_piece, last_blocks = self.previous
            if downloaded > last_bytes or piece > last_piece or (piece == last_piece and blocks > last_blocks):
                self.updated = now
                if notify is not None:
                    notify()
            downloaded = max(last_bytes, downloaded)
            if piece == last_piece:
                blocks = max(last_blocks, blocks)
            elif piece < last_piece:
                piece, blocks = last_piece, last_blocks
        self.previous = downloaded, piece, blocks
        if now - self.updated >= 330:
            raise StorageStalled("The requested piece and the verified transfer have stopped progressing")
        return True


class Remote:
    def __init__(self, socket_path):
        self.socket_path = socket_path
        self.local = threading.local()
        self.cache = None
        self.headers = RpfHeaders()
        self.speculative_slots = threading.BoundedSemaphore(4)
        self.wait_path = str(Path(socket_path).with_name("storage-wait.sock"))
        self.read_ids = count(time.monotonic_ns())

    @contextmanager
    def cold_read(self):
        # The launcher can pause its own scope while this worker waits. A local
        # game, a cache hit or a session without an observer needs no coordination.
        pid = getattr(self.local, "reader_pid", None)
        if not pid:
            yield None
            return
        request = f"{next(self.read_ids)} {pid}".encode("ascii")
        if not hasattr(self.local, "events"):
            self.local.events = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
            self.local.events.settimeout(0.1)
        events = self.local.events
        try:
            events.sendto(b"B " + request, self.wait_path)
        except OSError:
            yield None
            return

        def progress():
            try:
                events.sendto(b"P " + request, self.wait_path)
            except OSError:
                pass

        try:
            yield progress
        finally:
            try:
                events.sendto(b"E " + request, self.wait_path)
            except OSError:
                pass  # The observer may have exited after the first present.

    def get(self, path, expected_status, headers=None, expected_range=None, progress=None):
        transfer = TransferProgress() if headers and headers.get("X-Storage-Wait") == "1" else None
        failures = 0
        reconnect_since = None
        reconnect_delay = 0.25
        while True:
            if not getattr(self.local, "http", None):
                self.local.http = UnixHTTP(self.socket_path)
            connection = self.local.http
            try:
                connection.request("GET", path, headers=headers or {})
                response = connection.getresponse()
                if reconnect_since is not None and response.status == 503:
                    # A reachable receiver starts a new storage-progress window.
                    transfer = TransferProgress()
                if response.status != expected_status:
                    if response.status == 503 and transfer and transfer.observe(response, progress):
                        response.read()
                        reconnect_since = None
                        reconnect_delay = 0.25
                        time.sleep(0.5)
                        continue
                    raise OSError(f"Storage returned HTTP {response.status}")
                if expected_range is not None and response.getheader("Content-Range") != expected_range:
                    raise OSError("Storage returned a different byte range")
                return response.read()
            except (OSError, http.client.HTTPException) as error:
                connection.close()
                self.local.http = None
                if transfer and isinstance(
                    error, (ConnectionError, FileNotFoundError, TimeoutError, http.client.IncompleteRead)
                ):
                    now = time.monotonic()
                    if reconnect_since is None:
                        reconnect_since = now
                    left = TRANSPORT_RETRY_SECONDS - (now - reconnect_since)
                    if left <= 0:
                        raise StorageStalled("The verified storage connection did not recover") from error
                    time.sleep(min(left, reconnect_delay))
                    reconnect_delay = min(2.0, 2 * reconnect_delay)
                    continue
                failures += 1
                if failures >= 2 or isinstance(error, StorageStalled):
                    raise

    def cached_block(self, index, start, size):
        if self.cache:
            stored = self.cache.get(self.cache.key(index, start), min(size - start, BLOCK_SIZE))
            if stored is not None:
                return self.headers.remember(index, start, stored)

    def verified_range(self, index, start, end, size, progress):
        interval = f"{start}-{end - 1}"
        headers = {"Range": f"bytes={interval}"}
        foreground = bool(getattr(self.local, "reader_pid", None))
        headers["X-Storage-Wait" if foreground else "X-Read-Ahead"] = "1"
        with (nullcontext() if foreground else self.speculative_slots):
            data = self.get(f"/file/{index}", 206, headers, f"bytes {interval}/{size}", progress)
        if len(data) != end - start:
            raise OSError("Short read from storage")
        return data

    def header(self, index, start, end, size):
        pages = self.headers.read(index, start, end, self.cache, size)
        if pages is not None or not self.headers.narrow(index, start, end):
            return pages
        block_start = start // BLOCK_SIZE * BLOCK_SIZE
        block = self.cached_block(index, block_start, size)
        if block is not None:
            return block[start - block_start:end - block_start]
        with self.cold_read() as progress:
            data = self.verified_range(index, start, end, size, progress)
            self.headers.remember_pages(index, start, data, size, self.cache)
            return data

    @lru_cache(maxsize=16)
    def block(self, index, start, size):
        stored = self.cached_block(index, start, size)
        if stored is not None:
            return stored
        with self.cold_read() as progress:
            data = self.verified_range(index, start, min(size, start + BLOCK_SIZE), size, progress)
            if self.cache:
                self.cache.put(self.cache.key(index, start), data)
            return self.headers.remember(index, start, data)


BLOCK_SIZE = 1 << 20


class VerifiedMount(llfuse.Operations):
    def __init__(self, remote, cache_dir=None, cache_bytes=8 << 30, trace=None):
        super().__init__()
        self.remote = remote
        self.children = defaultdict(dict)
        self.files = {}
        self.dirs = {llfuse.ROOT_INODE}
        self.total_bytes = 0
        self.timestamp = time.time_ns()
        self.handles = {}
        self.sequence = 0
        self.trace = open(trace, "a", buffering=1) if trace else None
        self.seen = set()
        self.names = {}
        next_inode = llfuse.ROOT_INODE + 1
        manifest = json.loads(remote.get("/manifest", 200))
        if cache_dir:
            remote.cache = BlockCache(cache_dir, cache_bytes, manifest["id"])
        if self.trace:
            self.trace.write(f"# {time.time_ns()} {manifest['id']}\n")
        for index, name, size in manifest["files"]:
            path = PurePosixPath(name)
            if path.is_absolute() or not path.parts or ".." in path.parts or size < 0:
                raise ValueError("Invalid storage manifest")
            parent = llfuse.ROOT_INODE
            for part in path.parts[:-1]:
                key = os.fsencode(part)
                if key not in self.children[parent]:
                    self.children[parent][key] = next_inode
                    self.dirs.add(next_inode)
                    next_inode += 1
                parent = self.children[parent][key]
                if parent not in self.dirs:
                    raise ValueError("File used as directory")
            key = os.fsencode(path.name)
            if key in self.children[parent]:
                raise ValueError("Duplicate storage path")
            self.children[parent][key] = next_inode
            self.files[next_inode] = (index, size)
            self.names[index] = name
            if path.suffix.lower() == ".rpf":
                remote.headers.archives.add(index)
                if path.as_posix().lower() in SCATTERED_ARCHIVES:
                    remote.headers.scatter.add(index)
            elif path.suffix.lower() == ".ttpf" and "ttdb" in path.parts:
                remote.headers.tables.add(index)
            self.total_bytes += size
            next_inode += 1

    def getattr(self, inode, ctx=None):
        attr = llfuse.EntryAttributes()
        attr.st_ino = inode
        attr.st_uid, attr.st_gid = os.getuid(), os.getgid()
        attr.st_mtime_ns = attr.st_atime_ns = attr.st_ctime_ns = self.timestamp
        if inode in self.dirs:
            attr.st_mode = stat.S_IFDIR | 0o500
            attr.st_nlink = 2
        elif inode in self.files:
            attr.st_mode = stat.S_IFREG | 0o400
            attr.st_size = self.files[inode][1]
            attr.st_blocks = (attr.st_size + 511) // 512
        else:
            raise llfuse.FUSEError(errno.ENOENT)
        return attr

    def lookup(self, parent_inode, name, ctx=None):
        try:
            inode = self.children[parent_inode][name]
        except KeyError:
            raise llfuse.FUSEError(errno.ENOENT)
        return self.getattr(inode)

    def opendir(self, inode, ctx):
        if inode not in self.dirs:
            raise llfuse.FUSEError(errno.ENOTDIR)
        return inode

    def readdir(self, fh, off):
        for position, (name, inode) in enumerate(self.children[fh].items(), 1):
            if position > off:
                yield name, self.getattr(inode), position

    def open(self, inode, flags, ctx):
        if flags & os.O_ACCMODE != os.O_RDONLY:
            raise llfuse.FUSEError(errno.EROFS)
        if inode not in self.files:
            raise llfuse.FUSEError(errno.EISDIR)
        self.sequence += 1
        pid = ctx.pid
        try:
            arguments = Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")
            program = arguments[0].rsplit(b"/", 1)[-1]
            if (program == b"gta-storage-warm" or
                    (program == b"rpf-headers" and arguments[1:2] == [b"warm"]) or
                    any(arg.endswith(b"/storage/warm.py") for arg in arguments[1:2])):
                pid = None
        except OSError:
            pass
        self.handles[self.sequence] = (inode, pid)
        return self.sequence

    def release(self, fh):
        self.handles.pop(fh, None)

    def read(self, fh, off, size):
        inode, pid = self.handles[fh]
        index, length = self.files[inode]
        end = min(length, off + size)
        parts = []
        if self.trace and pid is not None and off < end:
            first, last = off // BLOCK_SIZE, (end - 1) // BLOCK_SIZE
            for block in range(first, last + 1):
                key = (pid, index, block)
                if key not in self.seen:
                    self.seen.add(key)
                    self.trace.write(json.dumps([time.time_ns(), pid, self.names[index],
                                                 block * BLOCK_SIZE, off, end - off]) + "\n")
        with llfuse.lock_released:
            self.remote.local.reader_pid = pid
            try:
                cached = self.remote.header(index, off, end, length)
                if cached is not None:
                    return cached
                while off < end:
                    start = off // BLOCK_SIZE * BLOCK_SIZE
                    block = self.remote.block(index, start, length)
                    count = min(end - off, len(block) - (off - start))
                    parts.append(block[off - start:off - start + count])
                    off += count
            except (OSError, http.client.HTTPException) as error:
                logging.error("Read unavailable for file %d at %d: %s", index, off, error)
                raise llfuse.FUSEError(errno.EIO)
            finally:
                self.remote.local.reader_pid = None
        return b"".join(parts)

    def statfs(self, ctx):
        stats = llfuse.StatvfsData()
        stats.f_bsize = stats.f_frsize = 4096
        stats.f_blocks = (self.total_bytes + 4095) // 4096
        stats.f_files = len(self.files) + len(self.dirs)
        stats.f_namemax = 255
        return stats


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("socket")
    parser.add_argument("mountpoint")
    parser.add_argument("--cache-dir")
    parser.add_argument("--cache-bytes", type=int, default=8 << 30)
    parser.add_argument("--trace")
    args = parser.parse_args()
    filesystem = VerifiedMount(Remote(args.socket), args.cache_dir, args.cache_bytes, args.trace)
    llfuse.init(filesystem, args.mountpoint, llfuse.default_options | {"ro", "fsname=verified-pieces"})
    try:
        # The game issues 12 concurrent probes. Leave room for metadata and
        # other callers while those reads wait for missing pieces.
        llfuse.main(workers=24)
    finally:
        llfuse.close()
