# Optional geometry shader support

This patch ports VIctory's single-stream triangle geometry path to AnyXboxX commit `a4453083ad6563ca50efcefead1eaa7a2aaaa12b`. It translates the console geometry shader and copy vertex shader into a D3D12 geometry stage, binds its resources and puts that bytecode into the graphics pipeline. Unsupported primitive types, stream layouts and execution masks still return errors. r4tedx authored the upstream work, and ryotdev contributed the regression for ring writes issued before vertex emission. The port and upstream code use GPL-3.0-or-later. [VIctory pull request 1315](https://github.com/Marvisak/VIctory/pull/1315) · [Upstream head](https://github.com/r4tedx/VIctory/commit/0d45a59e5d2c080b51a59dc01b351b93f31e06c6) · [Pinned AnyXboxX source](https://github.com/LooperSalty/AnyXboxX/tree/a4453083ad6563ca50efcefead1eaa7a2aaaa12b/third_party/victory)

The port preserves Vice-Tay's spill pass, the bytecode emitter's constant ordering for existing stages and its synthetic rectangle pipelines. Real geometry shaders use one PSV semantic name per signature element. The December 2021 Microsoft validator requires this string-table layout, and the September 2026 validator accepts it. [Microsoft 1.6 serializer](https://github.com/microsoft/DirectXShaderCompiler/blob/v1.6.2112/lib/DxilContainer/DxilContainerAssembler.cpp#L414-L428) · [License](../native-shaders/LICENSE)

## Build the runtime and native compiler

Run from this repository with Git, Python 3, Rust 1.98.1 and the MinGW-w64 x86-64 linker installed. Set `BUILD_ROOT` and `INSTALL_ROOT` to absolute paths on a volume with space for a Rust build.

```sh
scripts/build-runtime --geometry-1315 "$BUILD_ROOT" "$INSTALL_ROOT"
scripts/build-native-shaders --geometry-1315 "$BUILD_ROOT" "$INSTALL_ROOT"
```

Both commands use a separate pinned source tree under `$BUILD_ROOT/geometry-1315-v2/source`. They check the staged, unstaged and untracked source against the exact patch on every build. Set `ANYXBOXX_SOURCE` to reuse a clean checkout of the pinned revision. The variant has separate Windows and native Cargo targets, and both executables install in `$INSTALL_ROOT/geometry-1315-v2/`. Ordinary invocations without the switch retain their original source and output paths.

## Run with a private cache

The variant adds `gtaonlinux-geometry-1315-v2` to its shader cache key and uses a distinct pipeline-library key for real geometry. Give it a private cache directory and a private Wine prefix as well. Use a separate launcher configuration with absolute paths, for example the following `paths.conf`.

```ini
game=/path/to/game
runtime=/path/to/install/geometry-1315-v2
state=/path/to/geometry-test/state
cache=/path/to/geometry-test/cache
```

Place copies of the normal runtime's DXGI and D3D12 DLLs alongside the variant's `victory.exe`. Include the two compiler DLLs there when testing the installed shader validator. Place a copy of the Linux `gtaonlinux` launcher alongside the variant's `gta-native-shaders` if using its native shader mode. Point `GTAONLINUX_CONFIG` to this configuration. Preserve any storage and Wine path settings needed by the machine in the test configuration. [Launcher instructions](../README.md)

For native precompilation, calibrate this build's compiler against a Wine translation produced by this variant with measured host settings. Save its profile separately and use the private cache's `shaders` directory for `--cache-dir`. The configuration accepts the resulting profile's path in `native_shader_profile`. [Native shader calibration](../native-shaders/README.md)

## Measured results

| Check | Result |
| --- | --- |
| Full title shader archive on a measured wave32 profile | 26,503 records, 614 duplicates. All 25,690 pre-existing translations retained identical DXIL and binding metadata after their verified source ID. |
| Newly emitted stages | 195 geometry shaders, 1,260,849 bytes of DXIL. Four wave64 compute shaders still require a wave32 lowering. |
| Microsoft DXIL validation | All 195 passed both the installed 101.6.2112.13 and SDK 1.9.2609.5 validators. |
| Direct3D 12 pixel readback | On an RTX 4060 with NVIDIA 550.163.01 under Wine and vkd3d-proton, both 16 × 16 fixtures matched their HLSL reference across the entire surface. Each triangle covered 44 pixels, with and without interpolated parameters. |
| Linux shader library tests | 222 passed, two ignored by upstream. |

GE-Proton11-12 on the RTX 4060 produced a fresh 2,467-byte calibration entry for this variant. The native run wrote 25,885 entries (982,183,875 bytes). A second, read-only pass located every key in 7.340 seconds, and all 195 new geometry programs matched the separately validated output. With this configuration the normal `bind` command resolved all 587 title imports.

The two pixel comparisons exercise a synthetic triangle. Verification in the game requires a visible, controllable scene and a frametime capture.
