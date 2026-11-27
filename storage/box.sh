#!/bin/sh
set -eu
kit=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
base=$(dirname -- "$kit")
pasta=$(command -v pasta || true)
bwrap=$(command -v bwrap || true)
test ! -x "$kit/usr/bin/pasta" || pasta="$kit/usr/bin/pasta"
test ! -x "$kit/usr/bin/bwrap" || bwrap="$kit/usr/bin/bwrap"
exec "$pasta" -4 --config-net --no-map-gw -t none -u none -T none -U none -- \
  "$bwrap" --unshare-all --share-net --die-with-parent --new-session --cap-drop ALL \
  --clearenv --setenv PATH /usr/bin --setenv HOME /tmp --setenv LANG C.UTF-8 \
  --setenv PYTHONDONTWRITEBYTECODE 1 --setenv PYTHONPATH /kit/usr/lib/python3/dist-packages \
  --setenv LD_LIBRARY_PATH /kit/usr/lib/x86_64-linux-gnu --ro-bind /usr /usr \
  --symlink usr/bin /bin --symlink usr/sbin /sbin --symlink usr/lib /lib --symlink usr/lib64 /lib64 \
  --proc /proc --dev /dev --tmpfs /tmp --dir /etc --ro-bind "$kit/resolv.conf" /etc/resolv.conf \
  --ro-bind /etc/ssl/certs /etc/ssl/certs --ro-bind "$kit" /kit \
  --bind "$base/transfer" /work --bind "$base/status" /status --chdir /work "$@"
