use crate::{
    audio::Audio,
    display::Display,
    paths::{Paths, make_dir},
};
use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

const TITLE: &str = "game_scarlett_master.exe";
// Xbox Series 1.0.2.1, identified in AnyXboxX docs/research/first-boot-1021.md.
const TITLE_SHA256: &str = "e95020b2fa4a721db3df59fdecf75621730ac559d8835252f6c3b658d5a08993";
const RUNTIME_FILES: &[&str] = &[
    "victory.exe",
    "dxgi.dll",
    "d3d12.dll",
    "d3d12core.dll",
    "d3dcompiler_47.dll",
];

pub enum Mode {
    Bind,
    Play {
        headless: bool,
        auto_start: bool,
        series_s: bool,
        wait_for_storage: bool,
    },
}

fn verify_title(dir: &Path) -> Result<(), String> {
    let exe = dir.join(TITLE);
    let input = File::open(&exe).map_err(|e| format!("Cannot open {}: {e}", exe.display()))?;
    let hash = Command::new("sha256sum")
        .stdin(input)
        .output()
        .map_err(|e| format!("sha256sum: {e}"))?;
    if !hash.status.success() {
        return Err(format!("Could not finish reading {}.", exe.display()));
    }
    if String::from_utf8_lossy(&hash.stdout)
        .split_whitespace()
        .next()
        != Some(TITLE_SHA256)
    {
        return Err("The executable differs from the published Xbox Series 1.0.2.1 build. Check the installation and verified storage.".into());
    }
    Ok(())
}

fn bind(cmd: &mut Command, option: &str, src: &Path, dest: &str) {
    cmd.arg(option).arg(src).arg(dest);
}

fn set(cmd: &mut Command, key: &str, value: &str) {
    cmd.args(["--setenv", key, value]);
}

fn system_mounts(cmd: &mut Command) -> Result<(), String> {
    cmd.args([
        "--unshare-all",
        "--die-with-parent",
        "--new-session",
        "--cap-drop",
        "ALL",
        "--clearenv",
        "--ro-bind",
        "/usr",
        "/usr",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--ro-bind",
        "/sys",
        "/sys",
        "--tmpfs",
        "/tmp",
        "--perms",
        "0700",
        "--dir",
        "/run/player",
        "--perms",
        "0700",
        "--dir",
        "/home/player",
        "--dir",
        "/engine",
    ]);
    for dir in ["/bin", "/sbin", "/lib", "/lib64"] {
        let path = Path::new(dir);
        if let Ok(target) = fs::read_link(path) {
            cmd.arg("--symlink").arg(target).arg(path);
        } else if path.is_dir() {
            bind(cmd, "--ro-bind", path, dir);
        }
    }
    for file in [
        "/etc/alternatives",
        "/etc/ld.so.cache",
        "/etc/fonts",
        "/etc/passwd",
        "/etc/group",
        "/etc/localtime",
        "/etc/vulkan",
        "/etc/glvnd",
    ] {
        cmd.args(["--ro-bind-try", file, file]);
    }
    for entry in fs::read_dir("/dev").map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("nvidia") && !entry.path().is_dir() {
            cmd.arg("--dev-bind").arg(entry.path()).arg(entry.path());
        }
    }
    if let Ok(entries) = fs::read_dir("/dev/dri") {
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            if entry.file_name().to_string_lossy().starts_with("renderD") {
                cmd.arg("--dev-bind").arg(entry.path()).arg(entry.path());
            }
        }
    }
    Ok(())
}

fn run_dir(state: &Path) -> Result<PathBuf, String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?;
    let path = state
        .join("runs")
        .join(format!("{}-{}", now.as_millis(), std::process::id()));
    make_dir(&path)?;
    Ok(path)
}

fn uses_verified_mount(game: &Path) -> bool {
    Command::new("findmnt")
        .args(["--noheadings", "--output", "SOURCE", "--target"])
        .arg(game)
        .output()
        .is_ok_and(|result| {
            result.status.success()
                && String::from_utf8_lossy(&result.stdout)
                    .trim()
                    .split('[')
                    .next()
                    == Some("verified-pieces")
        })
}

pub fn run(mode: Mode) -> Result<(), String> {
    let paths = Paths::load()?;
    for name in RUNTIME_FILES {
        let file = paths.runtime.join(name);
        if !file.is_file() {
            return Err(format!("Missing runtime component {}.", file.display()));
        }
    }
    if let Some(helper) = &paths.storage_start
        && !paths.game.join(TITLE).is_file()
    {
        let status = Command::new(helper)
            .status()
            .map_err(|e| format!("Cannot start game storage with {}: {e}", helper.display()))?;
        if !status.success() {
            return Err(format!("Game storage failed to start: {status}"));
        }
    }
    verify_title(&paths.game)?;
    if matches!(mode, Mode::Play { .. }) {
        for name in ["levels.rpf", "shaders.rpf"] {
            if !paths.game.join(name).is_file() {
                return Err(format!("Missing game archive {name}."));
            }
        }
    }
    let prefix = paths.state.join("prefix");
    let saves = paths.state.join("saves");
    for dir in [&prefix, &saves, &paths.cache] {
        make_dir(dir)?;
    }
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(paths.state.join("session.lock"))
        .map_err(|e| e.to_string())?;
    lock.try_lock().map_err(|e| {
        format!("Cannot use this Wine prefix while another session has it open: {e}")
    })?;
    let run = run_dir(&paths.state)?;
    let output = run.join("output");
    make_dir(&output)?;
    println!("Session files: {}", run.display());
    let display = match mode {
        Mode::Play { headless, .. } => Some(Display::start(&run, headless)?),
        Mode::Bind => None,
    };
    let audio = display.as_ref().map(|_| Audio::start(&run)).transpose()?;
    let mut cmd = Command::new("bwrap");
    system_mounts(&mut cmd)?;
    if let Some(icd) = &paths.vulkan_icd {
        if !icd.is_file() {
            return Err(format!("Missing Vulkan driver manifest {}.", icd.display()));
        }
        // Keep relative driver library paths valid beside the selected manifest.
        // The system library directories are already visible to the graphics driver.
        let directory = icd.parent().ok_or("Invalid Vulkan manifest directory.")?;
        if !directory.starts_with("/usr") && directory != Path::new("/etc/vulkan/icd.d") {
            return Err(
                "Choose a system-installed Vulkan driver manifest under /usr or /etc/vulkan/icd.d."
                    .into(),
            );
        }
        cmd.arg("--setenv").arg("VK_DRIVER_FILES").arg(icd);
        cmd.arg("--setenv").arg("VK_ICD_FILENAMES").arg(icd);
        set(&mut cmd, "VICTORY_D3D12_ADAPTER", "0");
    }
    bind(&mut cmd, "--ro-bind", &paths.game, "/game");
    for name in RUNTIME_FILES
        .iter()
        .copied()
        .chain(["dxcompiler.dll", "dxil.dll"])
    {
        let src = paths.runtime.join(name);
        if src.is_file() {
            bind(&mut cmd, "--ro-bind", &src, &format!("/engine/{name}"));
        }
    }
    for (src, dest) in [
        (&prefix, "/prefix"),
        (&saves, "/saves"),
        (&paths.cache, "/cache"),
        (&output, "/run-output"),
    ] {
        bind(&mut cmd, "--bind", src, dest);
    }
    if let Some(display) = &display {
        bind(&mut cmd, "--ro-bind", &display.socket(), "/run/player/game");
        set(&mut cmd, "WAYLAND_DISPLAY", "game");
    }
    if let Some(audio) = &audio {
        audio.configure(&mut cmd);
    }
    for (key, value) in [
        ("HOME", "/home/player"),
        ("USER", "player"),
        ("PATH", "/usr/bin:/bin"),
        ("LC_ALL", "C.UTF-8"),
        ("XDG_RUNTIME_DIR", "/run/player"),
        ("WINEPREFIX", "/prefix"),
        ("WINEDEBUG", "-all"),
        (
            "WINEDLLOVERRIDES",
            "dxgi,d3d12,d3d12core,d3dcompiler_47=n;winepulse.drv,winemenubuilder.exe,winedbg.exe,mscoree,mshtml=d",
        ),
        ("DXVK_CONFIG", "dxgi.hideNvidiaGpu = False"),
        ("VKD3D_CONFIG", "descriptor_heap"),
        ("VKD3D_SHADER_CACHE_PATH", "/cache"),
        ("XDG_CACHE_HOME", "/cache"),
        ("VICTORY_GAME_DIR", r"Z:\game"),
        ("VICTORY_DATA_DIR", r"Z:\saves"),
        ("VICTORY_CACHE_DIR", r"Z:\cache"),
        ("VICTORY_DISCORD", "0"),
        ("VICTORY_OVERLAY", "0"),
        ("VICTORY_OCEAN_READBACK", "1"),
        ("VICTORY_FRAMETIME_DUMP", r"Z:\run-output\frametime.csv"),
        ("VICTORY_OUTPUT", "1280x720"),
        ("VICTORY_FRAME_INTERVAL_MS", "16.667"),
    ] {
        set(&mut cmd, key, value);
    }
    if matches!(
        mode,
        Mode::Play {
            auto_start: true,
            ..
        }
    ) {
        set(&mut cmd, "VICTORY_AUTO_A", "150");
        set(&mut cmd, "VICTORY_KEYS_FILE", r"Z:\run-output\input.txt");
    }
    let series_s = matches!(mode, Mode::Play { series_s: true, .. });
    if series_s {
        // The internal upscaler runs without a desktop FidelityFX SDK installation.
        set(&mut cmd, "VICTORY_UPSCALER", "6");
    }
    let wine = if Path::new("/usr/lib/wine/wine64").is_file() {
        "/usr/lib/wine/wine64"
    } else {
        "wine"
    };
    cmd.args([
        "--chdir",
        "/engine",
        "--",
        wine,
        "/engine/victory.exe",
        "run",
        r"Z:\game\game_scarlett_master.exe",
    ]);
    if matches!(mode, Mode::Play { .. }) {
        cmd.arg("--execute");
    }
    if series_s {
        cmd.args(["--console", "series-s"]);
    }
    let logfile = run.join("runtime.log");
    let log = File::create(&logfile).map_err(|e| e.to_string())?;
    let streaming = matches!(mode, Mode::Play { wait_for_storage, .. }
        if wait_for_storage || uses_verified_mount(&paths.game));
    let result = if streaming {
        let session = run
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("Invalid session name")?;
        crate::storage_wait::run(&cmd, &output, log, session, &paths.game)?
    } else {
        cmd.stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|e| e.to_string())?)
            .stderr(log)
            .status()
            .map_err(|e| format!("Could not start bubblewrap: {e}"))?
    };
    if !result.success() {
        return Err(format!(
            "Runtime stopped with {result}. See {}.",
            logfile.display()
        ));
    }
    println!("Runtime exited. Log: {}", logfile.display());
    Ok(())
}
