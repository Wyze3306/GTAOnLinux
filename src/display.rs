use std::{
    env, fs,
    os::unix::fs::{DirBuilderExt, FileTypeExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

fn socket_dir(run: &Path) -> Result<PathBuf, String> {
    let name = run.file_name().ok_or("Missing session directory name.")?;
    Ok(env::temp_dir().join(format!("gta-display-{}", name.to_string_lossy())))
}

/// Only the nested compositor connects to the user's desktop.
pub struct Display {
    directory: PathBuf,
    child: Child,
}

impl Display {
    pub fn start(run: &Path, headless: bool) -> Result<Self, String> {
        let parent_wayland = env::var_os("WAYLAND_DISPLAY").map(PathBuf::from);
        let backend = if headless {
            "headless"
        } else if parent_wayland.is_some() {
            "wayland"
        } else {
            "x11"
        };
        let directory = socket_dir(run)?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .map_err(|e| format!("Private display directory: {e}"))?;
        let log = run.join("weston.log");
        let mut command = Command::new("weston");
        command
            .arg(format!("--backend={backend}"))
            .args([
                "--renderer=gl",
                "--shell=kiosk-shell.so",
                "--width=1280",
                "--height=720",
                "--socket=game",
                "--idle-time=0",
                "--no-config",
                "--debug",
            ])
            .arg(format!("--log={}", log.display()))
            .env("XDG_RUNTIME_DIR", &directory)
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        if backend == "wayland" {
            let name = parent_wayland.unwrap();
            let socket = if name.is_absolute() {
                name
            } else {
                PathBuf::from(
                    env::var_os("XDG_RUNTIME_DIR").ok_or("Missing desktop XDG_RUNTIME_DIR.")?,
                )
                .join(name)
            };
            command.env("WAYLAND_DISPLAY", socket);
        }
        let child = command
            .spawn()
            .inspect_err(|_| {
                let _ = fs::remove_dir(&directory);
            })
            .map_err(|e| format!("Could not start Weston: {e}"))?;
        let mut display = Self { directory, child };
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if display
                .child
                .try_wait()
                .map_err(|e| e.to_string())?
                .is_some()
            {
                break;
            }
            if fs::metadata(display.socket()).is_ok_and(|m| m.file_type().is_socket()) {
                return Ok(display);
            }
            thread::sleep(Duration::from_millis(50));
        }
        Err(format!(
            "Weston could not start the {backend} display. See {}.",
            log.display()
        ))
    }

    pub fn socket(&self) -> PathBuf {
        self.directory.join("game")
    }
}

pub fn snapshot(run: &Path) -> Result<PathBuf, String> {
    let run = fs::canonicalize(run).map_err(|e| format!("Cannot open session: {e}"))?;
    let directory = socket_dir(&run)?;
    if !directory
        .join("game")
        .metadata()
        .is_ok_and(|m| m.file_type().is_socket())
    {
        return Err("This session has no running game display.".into());
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?;
    let capture = run
        .join("captures")
        .join(format!("{}-{}", now.as_millis(), std::process::id()));
    crate::paths::make_dir(&capture)?;
    let status = Command::new("weston-screenshooter")
        .env("XDG_RUNTIME_DIR", &directory)
        .env("WAYLAND_DISPLAY", "game")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("DISPLAY")
        .current_dir(&capture)
        .status()
        .map_err(|e| format!("Cannot start weston-screenshooter: {e}"))?;
    if !status.success() {
        return Err(format!("Game window capture failed: {status}"));
    }
    fs::read_dir(&capture)
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|file| file.extension().is_some_and(|e| e == "png"))
        .ok_or_else(|| "Weston did not write a PNG.".into())
}

impl Drop for Display {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.directory);
    }
}
