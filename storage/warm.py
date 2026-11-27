"""Warm archive headers and previously requested blocks through the verified mount."""

import argparse
from collections import OrderedDict
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path, PurePosixPath
import sys
import time


BLOCK = 1 << 20
HOT = ("packs.rpf", "movies.rpf", "anim.rpf", "data.rpf", "levels.rpf",
       "navmeshes.rpf", "appdata0.rpf", "common.rpf", "shaders.rpf")


def requests(root, trace):
    archives = {str(p.relative_to(root)) for p in root.rglob("*.rpf")}
    jobs = dict.fromkeys((name, 0) for name in HOT if name in archives)
    replay = OrderedDict()
    if trace and trace.is_file():
        with trace.open() as lines:
            for line in lines:
                if line.startswith("#"):
                    continue
                try:
                    _, _, name, offset, _, _ = json.loads(line)
                    path = PurePosixPath(name)
                    if path.is_absolute() or ".." in path.parts or offset < 0:
                        continue
                    replay[name, offset] = None
                    replay.move_to_end((name, offset))
                    # Bound startup even after a long session in the open world.
                    if len(replay) > 2048:
                        replay.popitem(last=False)
                except (TypeError, ValueError):
                    continue
    jobs.update(replay)
    jobs.update(((name, 0), None) for name in sorted(archives))
    return jobs


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mount", type=Path)
    parser.add_argument("--trace", type=Path)
    args = parser.parse_args()
    if not os.path.ismount(args.mount):
        parser.error("Expected a mounted filesystem")
    def warm(job):
        name, offset = job
        start = time.monotonic()
        with (args.mount / name).open("rb", buffering=0) as file:
            os.posix_fadvise(file.fileno(), 0, 0, os.POSIX_FADV_RANDOM)
            file.seek(offset)
            length = len(file.read(BLOCK))
        print(f"{name} {offset} {length} bytes {time.monotonic() - start:.2f} s", flush=True)
    failures = 0
    with ThreadPoolExecutor(max_workers=3) as workers:
        futures = [workers.submit(warm, job) for job in requests(args.mount, args.trace)]
        for future in futures:
            try:
                future.result()
            except OSError as error:
                print(error, file=sys.stderr)
                failures += 1
    return bool(failures)


if __name__ == "__main__":
    sys.exit(main())
