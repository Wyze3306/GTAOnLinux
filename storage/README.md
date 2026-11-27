# Mount the game while it downloads

## Install on the dedicated Debian server

Run from the project checkout. Use the metainfo for the desired package. Its game files must be under `Game/` inside the torrent root.

```sh
sudo apt-get install passt bubblewrap python3-libtorrent ca-certificates
STORE="$HOME/game-storage"
TORRENT=/path/to/package.torrent
DNS_FILE=/etc/resolv.conf
# If this file points to a loopback resolver, select the upstream resolver list.
test ! -r /run/systemd/resolve/resolv.conf || DNS_FILE=/run/systemd/resolve/resolv.conf
umask 077
mkdir -p "$STORE/kit" "$STORE/status" "$STORE/transfer"
install -m 700 storage/box.sh "$STORE/kit/box.sh"
install -m 600 storage/piece_server.py storage/receive.py "$STORE/kit/"
install -m 600 "$TORRENT" "$STORE/kit/package.torrent"
install -m 600 "$DNS_FILE" "$STORE/kit/resolv.conf"
"$STORE/kit/box.sh" /usr/bin/python3 -c 'import libtorrent; print(libtorrent.__version__)'
```

## Start or resume from the Linux PC

Run from the project checkout in a user session. Set the SSH destination, the absolute server directory and a local mountpoint. The optional block cache and read trace can live on an external drive.

```sh
sudo apt-get install python3-llfuse fuse3 openssh-client curl util-linux
SERVER=player@storage.example
REMOTE_STORE=/home/player/game-storage
MOUNT="$HOME/.local/share/gtaonlinux/remote"
export STORAGE_CACHE=/path/on/external-drive/verified-blocks
export STORAGE_CACHE_BYTES=8589934592
export STORAGE_TRACE=/path/on/external-drive/reads.jsonl
./storage/start.sh "$SERVER" "$REMOTE_STORE" "$MOUNT"
findmnt --mountpoint "$MOUNT"
ls -l "$MOUNT"
```

Re-run the same start command after a reboot or disconnection. It starts missing units, reuses verified transfer data and cached blocks, and warms archive headers and previous reads. A private installation of `llfuse` can be selected with `STORAGE_PYTHONPATH`. Unset `STORAGE_CACHE` to use the small in-memory cache alone.

```sh
./storage/start.sh "$SERVER" "$REMOTE_STORE" "$MOUNT"
journalctl --user -u gtaonlinux-piece-mount -u gtaonlinux-piece-warm -n 30
ssh "$SERVER" "cat '$REMOTE_STORE/status/progress.json'"
```

## Stop

Close the game before stopping the mount. The receiver writes a resume checkpoint every 45 seconds while downloading.

```sh
systemctl --user stop gtaonlinux-piece-warm.service || true
systemctl --user stop gtaonlinux-piece-lookahead.service
systemctl --user stop gtaonlinux-piece-mount.service gtaonlinux-piece-tunnel.service
ssh "$SERVER" 'systemctl --user stop gtaonlinux-fetch.service'
```

Once every selected file is verified, the receiver pauses the torrent and saves its checkpoint. BitTorrent peer payload uploads stay disabled. The private SSH socket continues to serve verified reads from disk until the receiver stops.
