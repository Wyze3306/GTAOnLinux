# GTAOnLinux

Run the Xbox Series 1.0.2.1 build of Grand Theft Auto VI on a Linux PC using the Rust VIctory runtime from AnyXboxX. Wine runs the game's x86-64 code on the CPU. DXVK and vkd3d-proton connect the runtime to Vulkan.

The launcher requests **1280 × 720 at 60 Hz** and records presentation timings. The local run record tracks startup, visible output and hardware. The pinned Vice-Tay runtime reached a median of about 24 FPS in a 1080p world session on the upstream maintainer's Windows PC with an RTX 4070 SUPER. [Local run record](docs/validation.md) · [Upstream hardware and measurements](https://github.com/LooperSalty/AnyXboxX/blob/a4453083ad6563ca50efcefead1eaa7a2aaaa12b/README.md)

## Install

The Linux launcher requires Rust 1.89 or newer, 64-bit Wine with its Wayland and PulseAudio drivers, Weston with its GL renderer and kiosk shell, bubblewrap and Coreutils. Audio playback uses PipeWire with its Pulse tunnel module, WirePlumber with the `policy` profile, and `pactl`. The desktop must have a working PulseAudio or PipeWire-Pulse output. The GPU needs Vulkan support for the D3D12 features used by the runtime, including mesh shaders. The Windows runtime builds on Linux with Rust 1.98.1 and x86-64 MinGW-w64.

```sh
cargo install --path . --locked
rustup toolchain install 1.98.1 --profile minimal
scripts/build-runtime /path/to/build-volume/gta-build "$HOME/.local/share/gtaonlinux/runtime"
```

Put the following **64-bit** graphics libraries beside the generated `victory.exe`.

| File | Source |
| --- | --- |
| `d3d12.dll`, `d3d12core.dll` | A matching pair from vkd3d-proton |
| `dxgi.dll` | DXVK, for example from the same Proton distribution |
| `d3dcompiler_47.dll` | Microsoft's native compiler from a Windows or SDK installation |
| `dxcompiler.dll`, `dxil.dll` | Optional matching DirectX Shader Compiler libraries |

The native compiler matters for the indirect draw pass. A failed helper shader can leave the HUD visible over a black world. [Upstream compiler investigation](https://github.com/LooperSalty/AnyXboxX/issues/264)

## Configure the game

Create `~/.config/gtaonlinux/paths.conf`. Use absolute paths with literal spaces and no quotation marks. The `game` directory holds `MicrosoftGame.Config`, `game_scarlett_master.exe`, the title DLLs and the archives. Supply local game files or the verified remote mount described in the [storage guide](storage/README.md).

```ini
game=/path/to/Game
runtime=/path/to/gtaonlinux/runtime
cache=/path/to/large-volume/gtaonlinux-shader-cache
```

The optional `state` path defaults to `$XDG_DATA_HOME/gtaonlinux/state` or `~/.local/share/gtaonlinux/state`. Keep the Wine prefix on a Linux filesystem. The cache and game can use separate volumes. `GTAONLINUX_CONFIG` selects another configuration.

On a PC with one physical GPU, `vulkan_icd` can select its system-installed Vulkan driver manifest. The runtime then opens hardware adapter 0 from that driver. The tested NVIDIA system uses `vulkan_icd=/usr/share/vulkan/icd.d/nvidia_icd.json`.

For a portable Wine install, set `wine_root` to the directory containing `bin/wine` or `bin/wine64` and `bin/wineserver`. For GE-Proton11-12 this is its `files` directory. Use a separate `state` directory for each Wine version. On its first launch the game copies Proton's supplied default prefix and connects its Windows libraries to the runner inside the sandbox. This was tested with the title's real executable and DLLs in a fresh GE prefix.

For a remote installation, `storage_start` can point to an executable you configure to run the storage start command. The launcher invokes it when the game executable is unavailable.

`local_game_cache` can point to a private directory containing `Game/` and `SHA256SUMS`. Keep dense copies of frequently read, verified files there. Manifest paths start with `Game/`. For example, an entry for the shader archive has the form `SHA256_DIGEST  Game/shaders.rpf`. At launch each selected file must match its manifest digest and the original file's length. The executable must also match the published build. The game reads matching copies from local storage and can still read the rest through the remote mount.

## Run

```sh
gtaonlinux bind
gtaonlinux play
```

Once `shaders.rpf` is available, `gtaonlinux shaders` translates its console shaders. With the Wine runtime it uses a small offscreen display, the configured Vulkan adapter and the game's prefix. Run this mode between play sessions. Its `runtime.log` records the translation totals.

To compile on the CPU while playing, build `gta-native-shaders` beside the launcher, calibrate it against a real cache entry made on the target GPU and set `native_shader_profile` to the resulting `.toml` file. In this mode the launcher starts two CPU workers in an offline sandbox. They publish complete translations to the same cache that the game reads. A calibrated profile can also be used on a separate Linux machine. [Build and calibration](native-shaders/README.md)

An optional runtime and compiler can translate 195 more geometry shaders from the supported game build. This variant uses a separate prefix and shader cache. [Build instructions and measured coverage](docs/geometry-shaders.md)

To prepare the GPU pipelines used early in a real session, launch once with `gtaonlinux play --record-pipelines`. After closing the game, run `gtaonlinux warm-pipelines` with the same configuration. VIctory stores encountered pipeline descriptions and replays the ones in its early-use list with two worker processes. The command prints how many it found and how many remain to build. It can run while game storage is offline. Use the same graphics driver and runtime for the next launch.

`bind` checks the title's SHA-256 against the published build, maps it and resolves its imports. `play` enters its startup routine. The desktop shows a nested Weston window. The game sees its own display, a playback-only stereo device, read-only game files and private storage for its prefix, saves and caches. Its network namespace is offline. Press Enter for the controller's A button on the first-run screens. [Build fingerprint](https://github.com/LooperSalty/AnyXboxX/blob/a4453083ad6563ca50efcefead1eaa7a2aaaa12b/docs/research/first-boot-1021.md#1-triage-of-the-executable)

`play --auto-start` enables the runtime's startup button presses. `play --headless` selects Weston's offscreen backend. `play --series-s` selects the smaller console memory profile and the title's internal upscaler. The default is Series X. `play --nvidia-8gb` applies the optional graphics and worker settings for an 8 GiB NVIDIA card. Each launch prints the path to a new session directory containing `runtime.log` and, during play, `weston.log`. [NVIDIA profile](docs/game-profile.md)

When the game runs from the project's verified mount, the launcher starts the game in a dedicated systemd user scope. If a startup read takes longer than 1.75 seconds, it pauses that scope while the storage service finishes the outstanding reads. A growing verified download or a newly received block can extend the wait. After 380 seconds without progress the supervisor releases the game. The first complete row in the presentation log ends this feature for the rest of the session. The desktop, compositor, download and other applications continue running throughout. Use `--wait-for-storage` if the mount is supplied through another path that `findmnt` cannot identify.

## Check gameplay and frame rate

Capture the game's private compositor while it runs, including on the headless backend. The command prints the PNG path. Check movement, input response and lighting inside and outside buildings. Menus, loading movies and a changing HUD can all produce presentation samples before gameplay.

```sh
gtaonlinux snapshot /path/to/active-session
gtaonlinux measure /path/to/session/output/frametime.csv FIRST_PRESENT LAST_PRESENT
```

Use a visually confirmed gameplay interval. Present numbers start at 1. With the standard upstream runtime, each CSV row covers a group of presents. The measurement reports the number of frames, duration, weighted mean FPS and worst recorded interval. The tool reports the row's boundaries when a selection splits it.

For individual frame times, build the runtime with `scripts/build-runtime --frame-times "$BUILD_ROOT" "$INSTALL_ROOT"`. Select `$INSTALL_ROOT/frame-times-v1` as the runtime and place the same graphics DLLs there. The option can be combined with `--geometry-1315`, which installs in `$INSTALL_ROOT/geometry-1315-v2-frame-times-v1`. It preserves the shader cache keys of the corresponding renderer. The same `measure` command then accepts any two successful presents and reports the median, p95, p99 and longest interval. `FIRST_PRESENT` and `LAST_PRESENT` bound the elapsed time between their two timestamps. An orderly exit saves the final partial group. After an abrupt stop, only complete timestamp records are available.

During an `--auto-start` test, the runtime also accepts input in `output/input.txt` in the session directory. Each line contains a key and a hold duration in seconds, such as `W 1.0` or `Esc 0.2`. Write a temporary file in that directory and rename it to `input.txt` to submit the complete input. Take captures before and after the input to verify that the game responds.

## Sources

The runtime is built separately from [AnyXboxX at the tested revision](https://github.com/LooperSalty/AnyXboxX/tree/a4453083ad6563ca50efcefead1eaa7a2aaaa12b/third_party/victory). The project inherits its loader and shader translation from [VIctory](https://github.com/Marvisak/VIctory). [Rea](https://github.com/morluto/rea) can independently inspect the title's PE imports offline.

[Project Leonida](https://github.com/ProjectLeonidaL/leonida) also runs the Xbox title through a compatibility layer. [Veyra](https://github.com/Likely7/Veyra-NRVideo) processes an existing video or capture input. [bridge-mind/leonida](https://github.com/bridge-mind/leonida) is a separate browser game.
