# Linux run record

Tests on 27 November 2026 used a Ryzen 5 5600, GeForce RTX 4060 with 8 GiB of VRAM, 16 GiB of system RAM, NVIDIA driver 550.163.01, Wine 10 and vkd3d-proton 3.0.1. The runtime came from the pinned AnyXboxX source. Other workloads were using the GPU during these tests.

| Check | Observed result |
| --- | --- |
| Title identity | SHA-256 matched the published 120,181,760-byte Xbox Series 1.0.2.1 executable. The manifest named the same executable. |
| Static imports | Rea found 587 imports from 68 DLLs. The live loader bound 94 through emulation, 421 through host functions and 72 through title DLLs. Zero unresolved imports. |
| Graphics path | The runtime's indirect-draw helper compiled with the native compiler. An independent D3D12 test executed commands on the RTX 4060. A nested Weston display presented 12 test frames and pixel readback confirmed the expected colors. |
| Sound path | Wine sent 48,000 stereo frames at 48 kHz through the private ALSA stream. The host received the expected samples on both channels. |
| Remote game files | A read from a missing torrent piece waited for it to arrive. The returned range matched an independent server read and the complete piece matched the metainfo hash. Corrupt test data was rejected. |
| Actual game startup | The game entered its entry point, initialized input and DirectStorage, opened all twelve top-level RPF archives and started loading audio metadata. A slow synchronous read on the title's main thread triggered its 30-second watchdog before its first frame. |

The first cold start stalled on `packs.rpf`. Warming the archive headers allowed the next start to reach `audio.rpf`. On a later run the game resumed after individual storage waits of 108, 106, 87 and 155 seconds. It reached a read at byte 7,116,685,312 in the audio archive before the diagnostic observer's 185-second cutoff. For one wait the server already held 1,023 of a torrent piece's 1,024 blocks. It verified the full piece 84 seconds after the request and the same game process continued five seconds later.

In the first visible run with that observer, Linux merged a 4 KiB read by the title at byte 7,300,288,512 with a cache warmer's outstanding 1 MiB read. The title was waiting on a page already requested by the warmer and the observer missed the stall. The launcher now checks the title's own pending archive read as well. It can wait for the same verified page from outside the paused game scope.

A further visible run resumed repeatedly and reached byte 7,848,431,616. This piece took 544 seconds to arrive, exceeding the then-fixed 380-second startup limit. The storage server now reports progress on pending reads every 45 seconds. The updated launcher uses elapsed time since progress to decide when to release a stalled session.

A subsequent game process made 57 small audio reads over a 32.103-second stretch before its watchdog fired. All the requested data was already on USB. The mount now retains recently verified RPF directory pages in memory. With the header cache warm, replaying the same 57 reads in order through FUSE with direct I/O took 38.941 ms for 252 KiB. All 57 ranges matched an independent SHA-256-checked USB read. The 32.103 seconds include the game's work between requests. The replay measures storage alone.

A separate 1280 × 720 graphics check ran with another GPU workload active and 921 MiB of local DXGI budget at startup. Wine and vkd3d-proton presented 12 D3D12 test frames on the RTX 4060. Readback from the visible Weston window confirmed the expected blue/yellow and green/yellow pixels. A second run on the headless GL backend produced both color pairs as well.

The 16.667 ms setting was accepted by the title's clock. No gameplay frame rate was recorded in these runs. The graphics and audio checks above used independent test programs.
