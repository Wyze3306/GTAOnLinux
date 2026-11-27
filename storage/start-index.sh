#!/bin/bash
set -euo pipefail
umask 077
if (( $# != 5 )); then
    echo "Usage: $0 SSH_HOST REMOTE_STORE LOCAL_MOUNT RELATIVE_ARCHIVE LOCAL_SCANNER" >&2
    exit 2
fi
host=$1
remote=$2
mountpoint=$3
archive=$4
scanner=$5
case "$host" in ''|-*) echo "Invalid SSH host" >&2; exit 2;; esac
case "$remote" in /*) ;; *) echo "Remote store must be absolute" >&2; exit 2;; esac
src=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
runtime="${XDG_RUNTIME_DIR:?A user login session is required}/gtaonlinux"
key=$("$src/index-box.sh" --archive-key "$archive")
test -x "$scanner"
test -S "$runtime/pieces.sock"
test -f "$mountpoint/$archive" || { echo "Archive is missing from the mount: $archive" >&2; exit 2; }
mountpoint=$(realpath -- "$mountpoint")
scanner=$(realpath -- "$scanner")
remote_unit=gtaonlinux-audio-index
local_unit=gtaonlinux-index-warm
index=rpf-index
if [[ "$archive" != audio.rpf ]]; then
    remote_unit="gtaonlinux-$key-index"
    local_unit="gtaonlinux-index-warm-$key"
    index="rpf-index-$key"
fi
remote_arg=$(printf '%s' "$remote" | base64 -w0)
archive_arg=$(printf '%s' "$archive" | base64 -w0)
ssh -T -o BatchMode=yes -o ConnectTimeout=8 "$host" sh -s -- "$remote_arg" "$archive_arg" "$remote_unit" <<'REMOTE'
set -eu
base=$(printf '%s' "$1" | base64 -d)
archive=$(printf '%s' "$2" | base64 -d)
unit=$3
if [ "$archive" != audio.rpf ]; then
    # An older remote kit only has the audio output directory.
    key=$("$base/kit/index-box.sh" --archive-key "$archive")
    [ "$unit" = "gtaonlinux-$key-index" ] || { echo "Remote index kit mismatch" >&2; exit 2; }
    set -- --mib-per-second 8
else
    set --
fi
if ! systemctl --user is-active --quiet "$unit"; then
    systemd-run --user --collect --unit="$unit" -p CPUQuota=30% -p MemoryMax=192M \
      -p IOWeight=10 -p Nice=15 -p UMask=0077 /usr/bin/ionice -c3 "$base/kit/index-box.sh" "$archive" "$@" || \
      systemctl --user is-active --quiet "$unit"
fi
REMOTE
if ! systemctl --user is-active --quiet "$local_unit"; then
    systemd-run --user --collect --unit="$local_unit" -p CPUQuota=30% -p MemoryMax=192M \
      -p IOWeight=10 -p Nice=15 -p UMask=0077 /usr/bin/ionice -c3 /usr/bin/python3 "$src/warm_index.py" \
      "$host" "$remote/status/$index/index.json" "$mountpoint" "$runtime/pieces.sock" \
      --scanner "$scanner" --snapshot "$runtime/$index.json" || \
      systemctl --user is-active --quiet "$local_unit"
fi
