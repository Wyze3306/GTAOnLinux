#!/bin/sh
set -eu
umask 077

archive_key() {
    name=$1
    case "$name" in ''|-*|/*|*//*|*\\*|*[![:print:]]*) return 1;; esac
    case "/$name/" in */../*|*/./*) return 1;; esac
    case "${name##*/}" in .rpf) return 1;; *.rpf) ;; *) return 1;; esac
    stem=${name%.rpf}
    case "$stem" in
        *[!a-zA-Z0-9_]* ) ;;
        *) if [ "${#stem}" -le 200 ]; then printf '%s\n' "$stem"; return; fi;;
    esac
    # Nested and long names get a stable key. A plain stem never contains a hyphen.
    digest=$(printf '%s' "$name" | sha256sum) || return 1
    printf 'path-%s\n' "${digest%% *}"
}

print_key=false
if [ "${1:-}" = --archive-key ]; then
    [ "$#" -eq 2 ] || exit 2
    print_key=true
    shift
fi
key=$(LC_ALL=C archive_key "${1:-}") || { echo "Invalid relative RPF archive name" >&2; exit 2; }
if "$print_key"; then printf '%s\n' "$key"; exit 0; fi

kit=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
base=$(dirname -- "$kit")
bwrap=$(command -v bwrap || true)
test ! -x "$kit/usr/bin/bwrap" || bwrap="$kit/usr/bin/bwrap"
output="$base/status/rpf-index"
if [ "$key" != audio ]; then output="$output-$key"; fi
mkdir -m 700 -p -- "$output"
exec "$bwrap" --unshare-all --die-with-parent --new-session --cap-drop ALL \
  --clearenv --setenv PATH /usr/bin --setenv HOME /tmp --setenv PYTHONDONTWRITEBYTECODE 1 \
  --setenv PYTHONPATH /kit/usr/lib/python3/dist-packages --setenv LD_LIBRARY_PATH /kit/usr/lib/x86_64-linux-gnu \
  --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib64 /lib64 \
  --proc /proc --dev /dev --tmpfs /tmp --ro-bind "$kit" /kit --ro-bind "$base/status" /status \
  --bind "$output" /output --chdir /tmp /usr/bin/python3 /kit/index_ranges.py "$@"
