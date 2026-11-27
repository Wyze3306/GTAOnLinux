# Native VIctory shader precompiler

This Linux program translates shader containers on the CPU and publishes the same VSH2 files that the pinned VIctory runtime reads. Use a measured profile for the machine and settings that will render the game. The precompiler reads the input files and writes only the named profile and shader cache.

## Build

```sh
scripts/build-native-shaders /path/to/build-work /path/to/tools
```

The script reads the revision and Rust toolchain from `scripts/build-runtime`. It reuses the checkout in the work directory or fetches that revision. Set `ANYXBOXX_SOURCE` to reuse a separate clean checkout. Python 3 stages sources, Cargo builds the Linux executable using the checked-in dependency lock, and the script installs `gta-native-shaders`. Builds use at most two Cargo jobs. The default build is optimized for release.

## Calibrate on one real translation

Keep the same shader-related `VICTORY_*` environment in both programs. The following shell variables represent the four **measured decimal integers** returned by `victory_shader::emit::host_settings()`.

| Variable | Runtime measurement |
| --- | --- |
| `WAVE` | Maximum wave lane count reported by the D3D12 host. |
| `NULL_SLOT` | Last, reserved descriptor slot. The value logged as `views` minus one. |
| `RAW_BASE` | First slot occupied by raw twins. This revision uses 2097152 when the view-heap probe reports `raw_twins=true`, or zero when false. |
| `RDNA_MASK` | Effective RDNA floating-point optimization mask (0–15). Zero disables all bits. For a partial mask, use the same `VICTORY_RDNA_FLOAT` value as the measured runtime. |

```sh
gta-native-shaders calibrate \
  --host-settings "$WAVE,$NULL_SLOT,$RAW_BASE,$RDNA_MASK" \
  --archive "$GAME/shaders.rpf" --cache-dir "$WINE_CACHE/shaders" --profile "$PROFILE"
```

The command searches the first MiB of the archive for a shader whose full computed key exists in the Wine cache, doubling the prefix until a witness is found or the archive ends. It reproduces that entry on the CPU and reports the record location and byte count read. A missing witness, a translation error, or a byte difference makes calibration fail. The reference cache is read-only. With a standalone DXBC and its original Wine shard and filename, use the explicit pair instead.

```sh
gta-native-shaders calibrate \
  --host-settings "$WAVE,$NULL_SLOT,$RAW_BASE,$RDNA_MASK" \
  --container "$SAMPLE" --reference "$WINE_CACHE_ENTRY" --profile "$PROFILE"
```

Calibration reproduces the full cache key and compares every VSH2 byte. It saves the four measurements, runtime revision, translator identity, input digest, Wine entry key and digest, and a fingerprint of the native translator settings. A changed translator, profile, or effective environment requires another calibration. Choose a new profile path when those settings change.

## Compile an archive

```sh
gta-native-shaders compile --profile "$PROFILE" \
  --cache-dir "$RUNTIME_CACHE/shaders" --jobs 2 "$GAME/shaders.rpf"
```

The cache directory is the one containing the two-character shards. Give one or more input files up to the upstream 2 GiB scan limit each. The default is two CPU workers. Each archive is read into memory individually. The scanner supports SGD5 records embedded inside an archive as well as raw DXBC containers. For raw entries the precompiler takes the byte length in the DXBC header, so adjacent archive bytes do not enter the shader key. Shaders rejected by the upstream translator stay in the failure count, and the command exits unsuccessfully on any such failure or unreadable input.

Complete entries become visible atomically to a running game. A structurally valid existing VSH2 from the current translator counts as existing. A damaged or stale entry stays in place and produces an error. If another writer wins a publication race, both outputs must match byte for byte. Calibration and precompilation work without a display or GPU device.

## Source and license

The front end and staged VIctory code are licensed under GPL-3.0-or-later. The application links the pinned `victory-shader`, `victory-game` and `victory-pipeline` crates. The build stages VIctory's private shader scanner, cache converter, settings fingerprint, VSH2 encoder and decoder directly from that same checkout. The CPU adapter supplies the measured view limit where the Windows build would query D3D12. The original shader-source fingerprint is computed against the upstream files. The local code handles calibration, reporting and publish-if-absent writes. [Upstream source](https://github.com/LooperSalty/AnyXboxX/tree/a4453083ad6563ca50efcefead1eaa7a2aaaa12b/third_party/victory) · [License](LICENSE)
