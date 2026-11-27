#!/bin/bash
set -euo pipefail
if (( $# != 5 )); then
    echo "Usage: $0 SSH_HOST REMOTE_STORE LOCAL_MOUNT ARCHIVE_PATH LOCAL_SCANNER" >&2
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
test -x "$scanner"
test -S "$runtime/pieces.sock"
remote_arg=$(printf '%s' "$remote" | base64 -w0)
archive_arg=$(printf '%s' "$archive" | base64 -w0)
ssh -T -o BatchMode=yes -o ConnectTimeout=8 "$host" sh -s -- "$remote_arg" "$archive_arg" <<'REMOTE'
set -eu
base=$(printf '%s' "$1" | base64 -d)
archive=$(printf '%s' "$2" | base64 -d)
if ! systemctl --user is-active --quiet gtaonlinux-audio-index; then
    systemd-run --user --collect --unit=gtaonlinux-audio-index -p CPUQuota=30% -p MemoryMax=192M \
      -p IOWeight=10 -p Nice=15 /usr/bin/ionice -c3 "$base/kit/index-box.sh" "$archive"
fi
REMOTE
if ! systemctl --user is-active --quiet gtaonlinux-index-warm; then
    systemd-run --user --collect --unit=gtaonlinux-index-warm /usr/bin/python3 "$src/warm_index.py" \
      "$host" "$remote/status/rpf-index/index.json" "$mountpoint" "$runtime/pieces.sock" \
      --scanner "$scanner" --snapshot "$runtime/rpf-index.json"
fi
