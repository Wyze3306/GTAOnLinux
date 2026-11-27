#!/bin/bash
set -euo pipefail

if (( $# != 3 )); then
    echo "Usage: $0 SSH_HOST ABSOLUTE_REMOTE_DIRECTORY LOCAL_MOUNTPOINT" >&2
    exit 2
fi
host=$1
remote=$2
mountpoint=$3
case "$host" in ''|-*) echo "Invalid SSH host" >&2; exit 2;; esac
case "$remote" in /*) ;; *) echo "Remote directory must be absolute" >&2; exit 2;; esac
case "$remote" in *:*) echo "SSH socket paths cannot contain a colon" >&2; exit 2;; esac
scripts=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
if [[ -n ${STORAGE_WARM_BIN:-} ]]; then
    warm_bin=$(command -v -- "$STORAGE_WARM_BIN") || {
        echo "Cannot execute STORAGE_WARM_BIN: $STORAGE_WARM_BIN" >&2
        exit 1
    }
else
    warm_bin=$(command -v gta-storage-warm || true)
fi
if [[ -n "$warm_bin" ]]; then warm_bin=$(realpath -- "$warm_bin"); fi
runtime="${XDG_RUNTIME_DIR:?A user login session is required}/gtaonlinux"
socket="$runtime/pieces.sock"
umask 077
mkdir -p -- "$runtime" "$mountpoint"
exec 9>"$runtime/start.lock"
flock -x 9
ssh_options=(-T -o BatchMode=yes -o ConnectTimeout=10)
encoded=$(printf '%s' "$remote" | base64 -w0)
ssh "${ssh_options[@]}" "$host" sh -s -- "$encoded" <<'REMOTE'
set -eu
base=$(printf '%s' "$1" | base64 -d)
if ! systemctl --user is-active --quiet gtaonlinux-fetch; then
    systemctl --user reset-failed gtaonlinux-fetch 2>/dev/null || true
    if systemctl --user cat gtaonlinux-fetch >/dev/null 2>&1; then
        systemctl --user start gtaonlinux-fetch
    else
        systemd-run --user --collect --unit=gtaonlinux-fetch -p MemoryMax=1200M \
          -p CPUQuota=135% -p Nice=10 "$base/kit/box.sh" /usr/bin/python3 /kit/receive.py
    fi
fi
REMOTE

launch_unit() {
    local unit=$1
    shift
    if systemctl --user is-active --quiet "$unit"; then return; fi
    systemctl --user reset-failed "$unit" 2>/dev/null || true
    if systemctl --user cat "$unit" >/dev/null 2>&1; then
        systemctl --user start "$unit"
    else
        systemd-run --user --collect --unit="$unit" "$@"
    fi
}

launch_unit gtaonlinux-piece-tunnel -p Restart=on-failure -p RestartSec=2 \
  /usr/bin/ssh "${ssh_options[@]}" -N -o ExitOnForwardFailure=yes -o StreamLocalBindUnlink=yes \
  -o StreamLocalBindMask=0177 -o ServerAliveInterval=10 -o ServerAliveCountMax=3 \
  -L "$socket:$remote/status/pieces.sock" "$host"
for ((i=0; i<60; ++i)); do
    if curl --noproxy '*' -fsS --max-time 3 --unix-socket "$socket" http://localhost/manifest -o /dev/null 2>/dev/null; then
        break
    fi
    sleep .25
done
curl --noproxy '*' -fsS --max-time 5 --unix-socket "$socket" http://localhost/manifest -o /dev/null

trace=${STORAGE_TRACE:-"$runtime/reads.jsonl"}
mkdir -p -- "$(dirname -- "$trace")"
args=("$scripts/mount.py" "$socket" "$mountpoint" --trace "$trace")
if [[ -n "${STORAGE_CACHE:-}" ]]; then
    args+=(--cache-dir "$STORAGE_CACHE" --cache-bytes "${STORAGE_CACHE_BYTES:-8589934592}")
fi
source=$(findmnt -n -o SOURCE --mountpoint "$mountpoint" || true)
if [[ -n "$source" && "$source" != verified-pieces ]]; then
    echo "Mountpoint is occupied by $source" >&2
    exit 1
fi
launch_unit gtaonlinux-piece-mount -p Restart=on-failure -p RestartSec=2 \
  --setenv="PYTHONPATH=${STORAGE_PYTHONPATH:-}" /usr/bin/python3 "${args[@]}"
wait_for_mount() {
    local unit=gtaonlinux-piece-mount.service details key value source
    local started=$SECONDS last_activity=$SECONDS previous= announced=0 activity stat_line
    local -a fields
    while :; do
        if ! details=$(systemctl --user show --property=ActiveState,SubState,Result,ExecMainStatus,MainPID,CPUUsageNSec "$unit"); then
            echo "Cannot query $unit from the user service manager." >&2
            return 1
        fi
        local state=unknown substate=unknown result=unknown status=unknown pid=0 cpu=
        while IFS='=' read -r key value; do
            case $key in
                ActiveState) state=$value ;;
                SubState) substate=$value ;;
                Result) result=$value ;;
                ExecMainStatus) status=$value ;;
                MainPID) pid=$value ;;
                CPUUsageNSec) cpu=$value ;;
            esac
        done <<< "$details"
        case $state/$substate in
            */auto-restart*|inactive/*|failed/*|deactivating/*|maintenance/*|unknown/*)
                echo "$unit is $state/$substate (result $result, exit $status). See journalctl --user -u $unit." >&2
                return 1 ;;
        esac
        source=$(findmnt -n -o SOURCE --mountpoint "$mountpoint" || true)
        if [[ $source == verified-pieces && ( $state == active || $state == reloading || $state == refreshing ) ]]; then
            return 0
        elif [[ -n $source && $source != verified-pieces ]]; then
            echo "Mountpoint is occupied by $source" >&2
            return 1
        fi

        # Building the index is real startup work even before llfuse publishes
        # the mount. Only time out an active process that has stopped doing work.
        activity="$pid:$cpu"
        if [[ ! $cpu =~ ^[0-9]+$ || $cpu == 18446744073709551615 ]]; then
            if [[ $pid =~ ^[1-9][0-9]*$ && -r /proc/$pid/stat ]] && stat_line=$(<"/proc/$pid/stat"); then
                read -ra fields <<< "${stat_line##*) }"
                activity="$pid:${fields[11]:-}:${fields[12]:-}"
            fi
        fi
        if [[ $activity != "$previous" ]]; then
            previous=$activity
            last_activity=$SECONDS
        elif (( SECONDS - last_activity >= 300 )); then
            echo "$unit is $state/$substate but has shown no startup activity for 300 seconds. See journalctl --user -u $unit." >&2
            return 1
        fi
        if (( announced == 0 && SECONDS - started >= 10 )); then
            echo "Waiting for the verified storage mount. The service is $state/$substate." >&2
            announced=1
        fi
        sleep .5
    done
}
wait_for_mount
if [[ -n "$warm_bin" ]]; then
    replay=("$warm_bin" "$mountpoint" --trace "$trace")
    lookahead=("$warm_bin" --follow "$socket" "$trace")
else
    # Preserve older checkouts' behavior while their Rust binary is installed.
    replay=(/usr/bin/python3 "$scripts/warm.py" "$mountpoint" --trace "$trace")
    lookahead=(/usr/bin/python3 "$scripts/lookahead.py" "$socket" "$trace")
fi
if [[ -n "${STORAGE_PIECE_BYTES:-}" ]]; then lookahead+=(--piece-bytes "$STORAGE_PIECE_BYTES"); fi
# Replay and live prediction run independently of the foreground launch.
launch_unit gtaonlinux-piece-warm "${replay[@]}"
launch_unit gtaonlinux-piece-lookahead -p Restart=on-failure -p RestartSec=3 \
  --setenv="PYTHONPATH=${STORAGE_PYTHONPATH:-}" "${lookahead[@]}"
printf '%s\n' "$mountpoint"
