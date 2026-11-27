# Linux run record

Tests on 27 November 2026 used a Ryzen 5 5600, GeForce RTX 4060 with 8 GiB of VRAM, 16 GiB of system RAM, NVIDIA driver 550.163.01, Wine 10 and vkd3d-proton 3.0.1. The runtime came from the pinned AnyXboxX source. Other workloads were using the GPU during these tests.

| Check | Observed result |
| --- | --- |
| Title identity | SHA-256 matched the published 120,181,760-byte Xbox Series 1.0.2.1 executable. The manifest named the same executable. |
| Static imports | Rea found 587 imports from 68 DLLs. The live loader bound 94 through emulation, 421 through host functions and 72 through title DLLs. Zero unresolved imports. |
| Graphics path | The runtime's indirect-draw helper compiled with the native compiler. An independent D3D12 test executed commands on the RTX 4060. A nested Weston display presented 12 test frames and pixel readback confirmed the expected colors. |
| Sound path | Wine sent 48,000 stereo frames at 48 kHz through the private ALSA stream. The host received the expected samples on both channels. |
| Remote game files | A read from a missing torrent piece waited for it to arrive. The returned range matched an independent server read and the complete piece matched the metainfo hash. Corrupt test data was rejected. |
| Actual game startup | The game opened all twelve top-level RPF archives, created a 1280 × 720 swap chain on the RTX 4060 and made over 75,000 presentations while streaming the level, texture and interface files. The game area was still black at that point. |
| Native shader compilation | The complete 411,695,600-byte shader archive produced 26,503 records. A CPU-only server translated 25,690 unique shaders in 272.703 seconds, skipped 614 duplicates and reported 199 translation failures. |

The first cold start stalled on `packs.rpf`. Warming the archive headers allowed the next start to reach `audio.rpf`. On a later run the game resumed after individual storage waits of 108, 106, 87 and 155 seconds. It reached a read at byte 7,116,685,312 in the audio archive before the diagnostic observer's 185-second cutoff. For one wait the server already held 1,023 of a torrent piece's 1,024 blocks. It verified the full piece 84 seconds after the request and the same game process continued five seconds later.

In the first visible run with that observer, Linux merged a 4 KiB read by the title at byte 7,300,288,512 with a cache warmer's outstanding 1 MiB read. The title was waiting on a page already requested by the warmer and the observer missed the stall. The launcher now checks the title's own pending archive read as well. It can wait for the same verified page from outside the paused game scope.

A further visible run resumed repeatedly and reached byte 7,848,431,616. This piece took 544 seconds to arrive, exceeding the then-fixed 380-second startup limit. The storage server now reports progress on pending reads every 45 seconds. The updated launcher uses elapsed time since progress to decide when to release a stalled session.

A subsequent game process made 57 small audio reads over a 32.103-second stretch before its watchdog fired. All the requested data was already on USB. The mount now retains recently verified RPF directory pages in memory. With the header cache warm, replaying the same 57 reads in order through FUSE with direct I/O took 38.941 ms for 252 KiB. All 57 ranges matched an independent SHA-256-checked USB read. The 32.103 seconds include the game's work between requests. The replay measures storage alone.

With this cache installed, the next game process reached byte 28,416,163,840 of the audio archive and then read the data and shader archives. It selected SDR presentation. The physical RTX 4060 reported a local budget of 7,071 MiB when the title created its swap chain. Frame timings started arriving and the launcher ended startup storage pauses. The visual checks sampled the window interior separately from Wine's border. The same process went on to read locations up to 31.6 GB into `levels.rpf`, files for the UI, weapons and vehicles, and ranges across `textures.rpf`.

On the dedicated server, the SHA-256 of the shader archive matched a second read through the piece verifier. The native compiler reproduced an entire 2,467-byte cache entry made by Wine using the RTX 4060 settings. The complete run used two workers, with a CPU quota of 1.5 cores, and peaked at 1.7 GB of memory. The PC verified the SHA-256 of all 25,690 transferred files (980,895,726 bytes). We then compared 129 entries present in the live cache and 128 entries from a separate Wine translation run with their native counterparts. All 257 comparisons matched byte for byte. The full archive command reported an incomplete translation because 199 shaders were rejected.

A second pass with the release compiler and a read-only cache recognized all 25,690 existing entries in 3.507 seconds. It classified 195 rejections as unsupported program stages and four as wave64 programs without a wave32 translation. An isolated mount test also verified the source of a local shader archive and a remote `packs.rpf` by device and inode. The checksums of the eight local game files, together 543,698,544 bytes, took 32.852 seconds to verify on the external drive.

GE-Proton11-12 translated the same real shader on the RTX 4060 in two separate empty caches. Both runs exited successfully and reproduced all 2,467 bytes. Wine 10 had produced the correct file but exited with a segmentation fault after the offline translation finished. Linux 6.16 provided `/dev/ntsync` for the second GE run. Its Wine server opened the device and created synchronization objects. In a separate Windows event test, 512 round trips took 129.057 ms with server-side synchronization and 34.290 ms with kernel synchronization, one run each. This measures event handling. [GE-Proton release](https://github.com/GloriousEggroll/proton-ge-custom/releases/tag/GE-Proton11-12) · [Linux synchronization driver](https://docs.kernel.org/userspace-api/ntsync.html)

A clean GE-Proton11-12 prefix initialized without the runner's template failed to load the 32-bit `kernel32.dll`. The Rust launcher now initializes an empty prefix from the release template and remaps its library links. A fresh normal `gtaonlinux bind` run loaded the real executable and its DLLs, bound all 587 imports and exited successfully. The PC also checked the 16 title DLLs and the package manifest (4,819,230 bytes in total) against complete, independently verified ranges from the dedicated server.

A second FUSE mount reproduced a cold read of the 4 KiB `ttdb_interiors_1_3.ttpf` header in 154.464 ms and a repeated direct read in 2.141 ms. The capture showed one HTTP request for bytes 0–4095. Its first 16 MiB torrent piece was verified before the test and the following piece was still missing at the end. The header's SHA-256 matched an independent read of the same range.

The title issued twelve parallel 16-byte reads in `pack/core_bvh4/core_bvh4.rpf`. Two records at offsets 36,810,752 and 36,966,400 occupied the same verified torrent piece. Reading their full 1 MiB cache block also required the following piece. While that piece still had only 1,023 of 1,024 blocks, a prototype FUSE mount returned the page at 36,810,752 in 77.967 ms and repeated it in 0.057 ms. A separate mount using the integrated code subsequently took 160.886 ms and 0.069 ms. Each pair of kernel reads produced one HTTP 206 for exactly 4,096 bytes. The page SHA-256 matched an independent server read.

Six temporary FUSE mounts tested a fresh file lookup while an offline source held parallel reads for 1.5 seconds. The game mount continued running throughout. Times are milliseconds for a single `stat` in each condition.

| Concurrent reads | 8 FUSE workers | 16 FUSE workers | 24 FUSE workers |
| --- | ---: | ---: | ---: |
| 12 | 1,546.299 | 3.513 | 0.784 |
| 18 | 1,516.122 | 1,509.196 | 0.239 |

On the running game, the first 39 distinct 16-byte BVH probes were page-aligned. Their maximum offset advanced from 35.3 to 107.9 MiB across successive 20-second samples, while some readers remained behind. A separate window requested ordinary-priority pieces up to 64 MiB ahead of the maximum actual kernel read. An isolated metadata access at the end of the 8.3 GB archive was excluded from the cursor. During the initial 212-second trial the cursor moved from byte 1,253,638,144 to 2,316,677,120. One of the six forward requests was observed on a real read within this interval. Median time between the first and last sampled foreground wait for a completed piece was 68 seconds in the preceding interval (nine pieces) and 82.5 seconds during the trial (ten). Median torrent receive rate also fell from 1.20 to 1.08 MiB/s. The changed workload and peer rate limit attribution.

A separate 1280 × 720 graphics check ran with another GPU workload active and 921 MiB of local DXGI budget at startup. Wine and vkd3d-proton presented 12 D3D12 test frames on the RTX 4060. Readback from the visible Weston window confirmed the expected blue/yellow and green/yellow pixels. A second run on the headless GL backend produced both color pairs as well.

The 16.667 ms setting was accepted by the title's clock. No gameplay frame rate was recorded in these runs. The graphics and audio checks above used independent test programs.
