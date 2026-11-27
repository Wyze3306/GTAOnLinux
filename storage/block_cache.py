"""Bounded single-writer disk cache of verified file blocks and pages."""

from collections import OrderedDict
import fcntl
from hashlib import sha256
import logging
import os
from pathlib import Path
import re
import stat
import tempfile
import threading


class BlockCache:
    def __init__(self, directory, limit, content_id):
        if not re.fullmatch(r"[0-9a-f]{40}", content_id):
            raise ValueError("Invalid torrent identity")
        self.root = Path(directory)
        self.root.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.owner = (self.root / "writer.lock").open("a")
        fcntl.flock(self.owner, fcntl.LOCK_EX | fcntl.LOCK_NB)
        self.limit = limit
        self.content_id = content_id
        self.lock = threading.Lock()
        self.entries = OrderedDict()
        self.bytes = 0
        records = []
        record_name = re.compile(r"[0-9a-f]{40}-[0-9]+-[0-9]+\.(?:blk|page)")
        with os.scandir(self.root) as directory:
            for entry in directory:
                if entry.name.startswith("writing-") and entry.name.endswith(".tmp"):
                    Path(entry.path).unlink(missing_ok=True)
                elif record_name.fullmatch(entry.name):
                    try:
                        info = entry.stat(follow_symlinks=False)
                    except FileNotFoundError:
                        continue
                    if stat.S_ISREG(info.st_mode):
                        records.append((info.st_mtime_ns, entry.name, info.st_size))
        # A seek per metadata lookup is expensive on USB disks. Reuse each
        # entry's single stat result for both eviction order and byte accounting.
        records.sort(key=lambda entry: entry[0])
        for _, name, size in records:
            self.entries[name] = size
            self.bytes += size
        self.trim(0)

    def key(self, index, offset):
        return f"{self.content_id}-{index}-{offset}.blk"

    def page_key(self, index, offset):
        return f"{self.content_id}-{index}-{offset}.page"

    def discard(self, name):
        (self.root / name).unlink(missing_ok=True)
        self.bytes -= self.entries.pop(name, 0)

    def trim(self, incoming):
        while self.entries and self.bytes + incoming > self.limit:
            self.discard(next(iter(self.entries)))

    def get(self, key, length):
        with self.lock:
            if key not in self.entries:
                return None
            try:
                with (self.root / key).open("rb") as record:
                    blob = record.read(length + 33)
            except OSError:
                return None
            data = blob[32:]
            if len(data) == length and sha256(data).digest() == blob[:32]:
                self.entries.move_to_end(key)
                return data
            self.discard(key)
            logging.warning("Discarded corrupt cache block %s", key)
            return None

    def put(self, key, data):
        length = len(data) + 32
        if length > self.limit:
            return
        with self.lock:
            if key in self.entries:
                return
            temporary = None
            try:
                self.trim(length)
                with tempfile.NamedTemporaryFile(dir=self.root, prefix="writing-", suffix=".tmp", delete=False) as f:
                    temporary = Path(f.name)
                    f.write(sha256(data).digest())
                    f.write(data)
                os.replace(temporary, self.root / key)
                self.entries[key] = length
                self.bytes += length
            except OSError as error:
                logging.warning("Disk cache write unavailable: %s", error)
            finally:
                if temporary is not None:
                    temporary.unlink(missing_ok=True)
