use crate::{
    audio::Audio,
    display::Display,
    local_files::{LocalFiles, TITLE_SHA256, sha256_file},
    paths::{Paths, make_dir},
};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

const TITLE: &str = "game_scarlett_master.exe";
const RUNTIME_FILES: &[&str] = &[
    "victory.exe",
    "dxgi.dll",
    "d3d12.dll",
    "d3d12core.dll",
    "d3dcompiler_47.dll",
];

pub enum Mode {
    Bind,
    Shaders,
    WarmPipelines,
    Play {
        headless: bool,
        auto_start: bool,
        series_s: bool,
        nvidia_8gb: bool,
        wait_for_storage: bool,
        record_pipelines: bool,
    },
}

fn verify_title(dir: &Path) -> Result<(), String> {
    let exe = dir.join(TITLE);
    let input = File::open(&exe).map_err(|e| format!("Cannot open {}: {e}", exe.display()))?;
    let hash = sha256_file(input).map_err(|e| format!("Cannot hash {}: {e}", exe.display()))?;
    if hash != TITLE_SHA256 {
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

fn system_mounts(cmd: &mut Command, graphics: bool) -> Result<(), String> {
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
    if !graphics {
        return Ok(());
    }
    // Wine can use a private kernel instance for Windows events, mutexes and waits.
    cmd.args(["--dev-bind-try", "/dev/ntsync", "/dev/ntsync"]);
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

fn shader_summary(log: impl BufRead) -> Result<String, String> {
    let mut totals = None;
    let mut scanned = false;
    for line in log.lines() {
        let line = line.map_err(|e| e.to_string())?;
        if let Some((ready, rest)) = line.split_once(" shaders in the cache, ")
            && let Some((failed, _)) = rest.split_once(" do not translate, ")
        {
            totals = ready.parse::<u64>().ok().zip(failed.parse::<u64>().ok());
        }
        scanned |= line.starts_with("file scan complete: files read 1, skipped 0 (");
    }
    match (scanned, totals) {
        (true, Some((ready, failed))) if ready > 0 => Ok(format!(
            "{ready} shaders available in the cache. {failed} could not be translated."
        )),
        (true, Some((0, failed))) => Err(format!(
            "The archive produced no usable shader translations ({failed} unsupported)."
        )),
        _ => Err("The engine did not report a complete scan of shaders.rpf.".into()),
    }
}

fn native_shaders(paths: &Paths, profile: &Path, archive: &Path) -> Result<(), String> {
    let helper = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .with_file_name("gta-native-shaders");
    if !helper.is_file() {
        return Err(format!(
            "Install the native shader compiler at {}.",
            helper.display()
        ));
    }
    if !profile.is_file() {
        return Err(format!(
            "Missing calibrated shader profile {}.",
            profile.display()
        ));
    }
    let cache = paths.cache.join("shaders");
    make_dir(&cache)?;
    let mut cmd = Command::new("bwrap");
    system_mounts(&mut cmd, false)?;
    cmd.args(["--dir", "/input"]);
    bind(&mut cmd, "--ro-bind", &helper, "/engine/gta-native-shaders");
    bind(&mut cmd, "--ro-bind", profile, "/input/profile");
    bind(&mut cmd, "--ro-bind", archive, "/input/shaders.rpf");
    bind(&mut cmd, "--bind", &cache, "/cache");
    set(&mut cmd, "HOME", "/home/player");
    let status = cmd
        .args([
            "--chdir",
            "/tmp",
            "--",
            "/engine/gta-native-shaders",
            "compile",
            "--profile",
            "/input/profile",
            "--cache-dir",
            "/cache",
            "/input/shaders.rpf",
        ])
        .stdin(Stdio::null())
        .status()
        .map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("Native shader compilation stopped with {status}."));
    }
    println!("Shader cache: {}", cache.display());
    Ok(())
}

pub fn run(mode: Mode) -> Result<(), String> {
    let paths = Paths::load()?;
    let first_file = match mode {
        Mode::Shaders => Some("shaders.rpf"),
        Mode::Play { .. } | Mode::Bind => Some(TITLE),
        Mode::WarmPipelines => None,
    };
    if let (Some(helper), Some(first_file)) = (&paths.storage_start, first_file)
        && !paths.game.join(first_file).is_file()
    {
        let status = Command::new(helper)
            .status()
            .map_err(|e| format!("Cannot start game storage with {}: {e}", helper.display()))?;
        if !status.success() {
            return Err(format!("Game storage failed to start: {status}"));
        }
    }
    let local = LocalFiles::load(
        paths.local_game_cache.as_deref(),
        &paths.game,
        |name| match mode {
            Mode::Bind => {
                name == Path::new(TITLE)
                    || name == Path::new("MicrosoftGame.Config")
                    || (name.components().count() == 1
                        && name
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("dll")))
            }
            Mode::Shaders => name == Path::new("shaders.rpf"),
            Mode::WarmPipelines => false,
            Mode::Play { .. } => true,
        },
    );
    let bindings: Vec<_> = local.iter().collect();
    if matches!(mode, Mode::Bind | Mode::Play { .. })
        && !bindings.iter().any(|(name, _)| *name == Path::new(TITLE))
    {
        verify_title(&paths.game)?;
    }
    let archives: &[&str] = match mode {
        Mode::Bind | Mode::WarmPipelines => &[],
        Mode::Shaders => &["shaders.rpf"],
        Mode::Play { .. } => &["levels.rpf", "shaders.rpf"],
    };
    for name in archives {
        if !paths.game.join(name).is_file() {
            return Err(format!("Missing game archive {name}."));
        }
    }
    let origin_shader = paths.game.join("shaders.rpf");
    let shader = local.get("shaders.rpf").unwrap_or(&origin_shader);
    if matches!(mode, Mode::Shaders)
        && let Some(profile) = &paths.native_shader_profile
    {
        return native_shaders(&paths, profile, shader);
    }
    for name in RUNTIME_FILES {
        let file = paths.runtime.join(name);
        if !file.is_file() {
            return Err(format!("Missing runtime component {}.", file.display()));
        }
    }
    let prefix = paths.state.join("prefix");
    let saves = paths.state.join("saves");
    for dir in [&saves, &paths.cache] {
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
    crate::prefix::prepare(&paths.state, paths.wine_root.as_deref())
        .map_err(|e| format!("Cannot initialize {}: {e}", prefix.display()))?;
    let run = run_dir(&paths.state)?;
    let output = run.join("output");
    make_dir(&output)?;
    println!("Session files: {}", run.display());
    let display = match mode {
        Mode::Play { headless, .. } => Some(Display::start(&run, headless, (1280, 720))?),
        Mode::Shaders | Mode::WarmPipelines => Some(Display::start(&run, true, (320, 200))?),
        Mode::Bind => None,
    };
    let audio = if matches!(mode, Mode::Play { .. }) {
        Some(Audio::start(&run)?)
    } else {
        None
    };
    let mut cmd = Command::new("bwrap");
    system_mounts(&mut cmd, true)?;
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
    if matches!(mode, Mode::WarmPipelines) {
        cmd.args(["--dir", "/game"]);
    } else if matches!(mode, Mode::Shaders) {
        cmd.args(["--dir", "/game"]);
        bind(&mut cmd, "--ro-bind", shader, "/game/shaders.rpf");
    } else {
        bind(&mut cmd, "--ro-bind", &paths.game, "/game");
        for (name, copy) in bindings {
            cmd.arg("--ro-bind")
                .arg(copy)
                .arg(Path::new("/game").join(name));
        }
    }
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
    let mut dll_overrides = String::from(
        "dxgi,d3d12,d3d12core,d3dcompiler_47=n;winemenubuilder.exe,winedbg.exe,mscoree,mshtml=d",
    );
    if let Some(display) = &display {
        bind(&mut cmd, "--ro-bind", &display.socket(), "/run/player/game");
        set(&mut cmd, "WAYLAND_DISPLAY", "game");
        if paths.wine_root.is_some() {
            set(&mut cmd, "WINE_GRAPHICS_DRIVER", "wayland");
            set(&mut cmd, "WINE_USE_EGL", "1");
            set(&mut cmd, "WINE_DISABLE_FULLSCREEN_HACK", "1");
            dll_overrides.push_str(";winewayland.drv=b");
        }
    }
    if let Some(audio) = &audio {
        audio.configure(&mut cmd);
        dll_overrides.push_str(";winepulse.drv=b;winealsa.drv=d");
    } else {
        dll_overrides.push_str(";winepulse.drv=d");
    }
    for (key, value) in [
        ("HOME", "/home/player"),
        ("USER", "player"),
        ("PATH", "/usr/bin:/bin"),
        ("LC_ALL", "C.UTF-8"),
        ("XDG_RUNTIME_DIR", "/run/player"),
        ("WINEPREFIX", "/prefix"),
        ("WINEDEBUG", "-all"),
        ("WINEDLLOVERRIDES", dll_overrides.as_str()),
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
        ("VICTORY_FRAMETIME_SAMPLES", "1"),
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
    if matches!(
        mode,
        Mode::Play {
            record_pipelines: true,
            ..
        }
    ) {
        set(&mut cmd, "VICTORY_PIPELINE_BOOK", "1");
    }
    let series_s = matches!(mode, Mode::Play { series_s: true, .. });
    if series_s {
        // The internal upscaler runs without a desktop FidelityFX SDK installation.
        set(&mut cmd, "VICTORY_UPSCALER", "6");
    }
    if matches!(
        mode,
        Mode::Play {
            nvidia_8gb: true,
            ..
        }
    ) {
        let cpus = std::thread::available_parallelism().map_or(1, usize::from);
        for (key, value) in crate::game_profile::nvidia_8gb(cpus) {
            set(&mut cmd, key, value);
        }
    }
    let wine = if let Some(root) = &paths.wine_root {
        let launcher = if root.join("bin/wine64").is_file() {
            "/wine/bin/wine64"
        } else if root.join("bin/wine").is_file() {
            "/wine/bin/wine"
        } else {
            return Err("The selected Wine directory has no bin/wine64 or bin/wine.".into());
        };
        if !root.join("bin/wineserver").is_file() {
            return Err("The selected Wine directory has no bin/wineserver.".into());
        }
        bind(&mut cmd, "--ro-bind", root, "/wine");
        set(&mut cmd, "PATH", "/wine/bin:/usr/bin:/bin");
        set(&mut cmd, "WINESERVER", "/wine/bin/wineserver");
        set(&mut cmd, "LD_LIBRARY_PATH", "/wine/lib64:/wine/lib");
        launcher
    } else if Path::new("/usr/lib/wine/wine64").is_file() {
        "/usr/lib/wine/wine64"
    } else {
        "wine"
    };
    cmd.args(["--chdir", "/engine", "--", wine, "/engine/victory.exe"]);
    if matches!(mode, Mode::WarmPipelines) {
        cmd.args(["warm", "--used", "--jobs", "2"]);
    } else if matches!(mode, Mode::Shaders) {
        cmd.args(["shaders", "--jobs", "2", r"Z:\game\shaders.rpf"]);
    } else {
        cmd.args(["run", r"Z:\game\game_scarlett_master.exe"]);
        if matches!(mode, Mode::Play { .. }) {
            cmd.arg("--execute");
        }
        if series_s {
            cmd.args(["--console", "series-s"]);
        }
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
    if matches!(mode, Mode::Shaders) {
        let finished = File::open(&logfile)
            .map_err(|e| e.to_string())
            .and_then(|file| shader_summary(BufReader::new(file)));
        match finished {
            Ok(summary) => println!("{summary}"),
            Err(reason) => {
                return Err(format!(
                    "{reason} Process {result}. See {}.",
                    logfile.display()
                ));
            }
        }
    }
    if !result.success() {
        return Err(format!(
            "Runtime stopped with {result}. See {}.",
            logfile.display()
        ));
    }
    if matches!(mode, Mode::WarmPipelines) {
        let log = File::open(&logfile).map_err(|e| e.to_string())?;
        for line in BufReader::new(log).lines() {
            let line = line.map_err(|e| e.to_string())?;
            if (line.contains(" pipelines known, ") && line.contains(" to make, "))
                || (line.contains(" made in ") && line.contains(" have no host pipeline, "))
            {
                println!("{line}");
            }
        }
    }
    println!("Runtime exited. Log: {}", logfile.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::shader_summary;

    #[test]
    fn confirms_a_complete_shader_scan_and_reports_partial_translation() {
        let complete = "file scan complete: files read 1, skipped 0 (walk errors 0)\n";
        let totals = "8 shaders in the cache, 2 do not translate, 91 s\n";
        let log = format!("1000 shaders in the cache, 30 s\n{totals}{complete}");
        assert_eq!(
            shader_summary(log.as_bytes()).unwrap(),
            "8 shaders available in the cache. 2 could not be translated."
        );
        assert!(shader_summary(totals.as_bytes()).is_err());
        assert!(
            shader_summary(
                format!("0 shaders in the cache, 1 do not translate, 2 s\n{complete}").as_bytes()
            )
            .is_err()
        );
    }
}
