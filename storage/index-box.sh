#!/bin/sh
set -eu
kit=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
base=$(dirname -- "$kit")
bwrap=$(command -v bwrap || true)
test ! -x "$kit/usr/bin/bwrap" || bwrap="$kit/usr/bin/bwrap"
mkdir -m 700 -p "$base/status/rpf-index"
exec "$bwrap" --unshare-all --die-with-parent --new-session --cap-drop ALL \
  --clearenv --setenv PATH /usr/bin --setenv HOME /tmp --setenv PYTHONDONTWRITEBYTECODE 1 \
  --setenv PYTHONPATH /kit/usr/lib/python3/dist-packages --setenv LD_LIBRARY_PATH /kit/usr/lib/x86_64-linux-gnu \
  --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib64 /lib64 \
  --proc /proc --dev /dev --tmpfs /tmp --ro-bind "$kit" /kit --ro-bind "$base/status" /status \
  --bind "$base/status/rpf-index" /output --chdir /tmp /usr/bin/python3 /kit/index_ranges.py "$@"
