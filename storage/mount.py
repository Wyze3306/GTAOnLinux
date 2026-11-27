"""Project verified torrent ranges as a read-only filesystem over a private socket."""

import argparse
from collections import defaultdict
from contextlib import contextmanager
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


class Remote:
    def __init__(self, socket_path):
        self.socket_path = socket_path
        self.local = threading.local()
        self.cache = None
        self.wait_path = str(Path(socket_path).with_name("storage-wait.sock"))
        self.read_ids = count(time.monotonic_ns())

    @contextmanager
    def cold_read(self):
        # The launcher can pause its own scope while this worker waits. A local
        # game, a cache hit or a session without an observer needs no coordination.
        pid = getattr(self.local, "reader_pid", None)
        if not pid:
            yield
            return
        request = f"{next(self.read_ids)} {pid}".encode("ascii")
        if not hasattr(self.local, "events"):
            self.local.events = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
            self.local.events.settimeout(0.1)
        events = self.local.events
        try:
            events.sendto(b"B " + request, self.wait_path)
        except OSError:
            yield
            return
        try:
            yield
        finally:
            try:
                events.sendto(b"E " + request, self.wait_path)
            except OSError:
                pass  # The observer may have exited after the first present.

    def get(self, path, expected_status, headers=None, expected_range=None):
        for attempt in range(2):
            if not getattr(self.local, "http", None):
                self.local.http = UnixHTTP(self.socket_path)
            connection = self.local.http
            try:
                connection.request("GET", path, headers=headers or {})
                response = connection.getresponse()
                if response.status != expected_status:
                    raise OSError(f"Storage returned HTTP {response.status}")
                if expected_range is not None and response.getheader("Content-Range") != expected_range:
                    raise OSError("Storage returned a different byte range")
                return response.read()
            except (OSError, http.client.HTTPException):
                connection.close()
                self.local.http = None
                if attempt:
                    raise

    @lru_cache(maxsize=16)
    def block(self, index, start, size):
        end = min(size, start + BLOCK_SIZE) - 1
        key = self.cache.key(index, start) if self.cache else None
        if self.cache:
            stored = self.cache.get(key, end - start + 1)
            if stored is not None:
                return stored
        with self.cold_read():
            data = self.get(f"/file/{index}", 206, {"Range": f"bytes={start}-{end}"},
                            f"bytes {start}-{end}/{size}")
            if len(data) != end - start + 1:
                raise OSError("Short read from storage")
            if self.cache:
                self.cache.put(key, data)
            return data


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
        if self.trace:
            try:
                arguments = Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")
                if (any(arg.endswith(b"/storage/warm.py") or arg.rsplit(b"/", 1)[-1] == b"gta-storage-warm"
                        for arg in arguments) or
                        (arguments[0].rsplit(b"/", 1)[-1] == b"rpf-headers" and b"warm" in arguments[1:2])):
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
        llfuse.main(workers=8)
    finally:
        llfuse.close()
