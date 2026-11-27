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

The first cold start stalled on `packs.rpf`. After warming the archive headers, the next start passed that read and stalled in `audio.rpf`. A subsequent run passed the observed audio offsets after caching them and reached further reads more than 4 GiB into the archive. The on-demand mount records the file and byte offsets so they can be warmed across runs.

The 16.667 ms setting was accepted by the title's clock. No gameplay frame rate was recorded in these runs. The graphics and audio checks above used independent test programs.
