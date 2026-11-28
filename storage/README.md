# Mount the game while it downloads

## Install on the dedicated Debian server

Run from the project checkout. Use metainfo with v1 piece hashes and game files under `Game/` inside the torrent root.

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
cargo install --locked --path storage/warm-rs --root "$HOME/.local"
export STORAGE_WARM_BIN="$HOME/.local/bin/gta-storage-warm"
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

Re-run the same start command after a reboot or disconnection. It starts missing units, reuses verified transfer data and cached blocks, and replays previous reads. A second worker uses the live trace to request adjacent pieces. The script finds `gta-storage-warm` on `PATH` when `STORAGE_WARM_BIN` is unset. A private installation of `llfuse` can be selected with `STORAGE_PYTHONPATH`. Unset `STORAGE_CACHE` to use the small in-memory cache alone.

The projection runs 24 FUSE workers so file lookups can proceed during parallel game reads. At most four speculative requests from the mount can wait on the remote range service at once.

Foreground reads retry for up to six minutes while the SSH socket is missing, disconnected or being replaced. The mount opens a fresh connection and checks the returned byte range before using it. An invalid HTTP response or byte range still fails the read.

```sh
./storage/start.sh "$SERVER" "$REMOTE_STORE" "$MOUNT"
journalctl --user -u gtaonlinux-piece-mount -u gtaonlinux-piece-warm -n 30
ssh "$SERVER" "cat '$REMOTE_STORE/status/progress.json'"
```

The receiver sets libtorrent's peer block timeout to 12 seconds. It prioritizes up to six missing pieces within the next 512 MiB of `audio.rpf`, following the furthest foreground read. The band uses ordinary priorities. Only foreground reads set download deadlines. `progress.json` records the band cursor, its active pieces, and counts of foreground readers, speculative readers, and requested and received blocks per pending piece. To compare with a 60-second peer timeout and disable the window, stop the receiver and run this command on the server.

```sh
systemctl --user stop gtaonlinux-fetch.service
"$STORE/kit/box.sh" /usr/bin/python3 /kit/receive.py --request-timeout 60 --audio-ahead-pieces 0
```

A foreground client sending `X-Storage-Wait: 1` can receive a `503` heartbeat every 45 seconds while its piece is incomplete. `X-Storage-State: waiting` accompanies the verified torrent byte count, the physical piece index and its received block count in `X-Storage-Progress`, `X-Storage-Piece` and `X-Storage-Piece-Blocks`. A retry within 12 seconds preserves the original deadline. After that grace period the receiver removes an abandoned deadline on its next progress update. Speculative and legacy reads have a 180-second timeout. Disk and integrity errors return a plain `503`.

To switch running Python workers to the Rust binary, restart the two workers after installing it. The mounted files stay available during the switch.

```sh
systemctl --user stop gtaonlinux-piece-warm.service gtaonlinux-piece-lookahead.service || true
./storage/start.sh "$SERVER" "$REMOTE_STORE" "$MOUNT"
systemctl --user show -p ExecStart gtaonlinux-piece-lookahead
```

## Stop

Close the game before stopping the mount. The receiver writes a resume checkpoint every 45 seconds while downloading.

```sh
systemctl --user stop gtaonlinux-piece-warm.service || true
systemctl --user stop gtaonlinux-index-warm.service 2>/dev/null || true
systemctl --user stop gtaonlinux-index-warm-levels.service 2>/dev/null || true
systemctl --user stop gtaonlinux-piece-lookahead.service
systemctl --user stop gtaonlinux-piece-mount.service gtaonlinux-piece-tunnel.service
ssh "$SERVER" 'systemctl --user stop gtaonlinux-audio-index.service 2>/dev/null || true'
ssh "$SERVER" 'systemctl --user stop gtaonlinux-levels-index.service 2>/dev/null || true'
ssh "$SERVER" 'systemctl --user stop gtaonlinux-fetch.service'
```

Once every selected file is verified, the receiver pauses the torrent and saves its checkpoint. It publishes each resume snapshot after libtorrent acknowledges the disk cache flush. This preserves the part-file index for verified pieces shared by the game and excluded files. BitTorrent peer payload uploads stay disabled. The private SSH socket continues to serve verified reads from disk until the receiver stops.

## Optional aligned archive headers

Build the scanner on each Linux machine or copy the binary between compatible machines. On the server, use the same `STORE` as above.

```sh
cargo build --release --bin rpf-headers
install -m 700 target/release/rpf-headers storage/index-box.sh "$STORE/kit/"
install -m 600 storage/index_ranges.py "$STORE/kit/"
```

On the PC, start the mount, then choose the archives to scan. Each index reads verified 4 MiB windows and records numeric offsets. The audio scan reads up to 32 MiB/s. Each additional archive has its own service, reads up to 8 MiB/s and keeps a separate index. Two readers per archive warm up to 2,048 one-MiB blocks in the shared cache.

The mount also keeps up to 32 MiB of verified archive directory pages in RAM. Reading a verified block with a page-aligned RPF header warms up to 32 KiB starting at that header. Short, repeated directory reads can then return directly from memory. An unverified or missing page follows the normal verified storage path.

Small reads in the first 32 KiB of a TTDB table use the verified bytes that the title requested. Aligned reads of up to 32 KiB within a single cache block also use exact ranges throughout the table. An existing local block can satisfy these reads. A cold table header can arrive as soon as its own torrent piece is complete, even when the remainder of the first MiB extends into a missing piece. Complete pages share the bounded memory cache.

During startup the title probes aligned records in `pack/core_bvh4/core_bvh4.rpf`, `anim.rpf`, `navmeshes.rpf` and `levels.rpf`. For these archives, a page-aligned read of up to 16 KiB inside one cache block uses its exact verified range. Repeated probes reuse the same page cache, and an existing verified block supplies any pages it contains.

The receiver follows these foreground probes and raises the ordinary priority of up to two missing pieces within the next three physical pieces. The initial footer read leaves the cursor in place. Once a real read catches a prepared piece, that read keeps its deadline and the window can prepare another piece. `progress.json` reports the cursor and outstanding promotions in `bvh_window`. The local Rust worker skips archives with receiver-managed lookahead. Older workers can still read verified ranges without extending the window.

With `STORAGE_CACHE` enabled, these archive and TTDB probes also save complete 4 KiB pages on disk. The final page of a file uses its actual length. Pages and 1 MiB blocks have separate names under the same torrent identity, share the `STORAGE_CACHE_BYTES` limit and use the same writer lock. After remounting, the first disk read checks the record's length and SHA-256. A corrupt page is discarded and its range is fetched from verified storage.

```sh
cargo build --release --bin rpf-headers
./storage/start-index.sh "$SERVER" "$REMOTE_STORE" "$MOUNT" audio.rpf "$PWD/target/release/rpf-headers"
./storage/start-index.sh "$SERVER" "$REMOTE_STORE" "$MOUNT" levels.rpf "$PWD/target/release/rpf-headers"
journalctl --user -u gtaonlinux-index-warm -u gtaonlinux-index-warm-levels -n 10
```

To check rejection of sparse or corrupted pieces and reading a completed transfer after a restart, run the test on a machine with Debian's `python3-libtorrent`. It builds its own private torrent locally.

```sh
/usr/bin/python3 storage/test_projection.py -v
cargo test --bin rpf-headers
```
