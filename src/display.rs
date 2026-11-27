use std::{
    env, fs,
    io::{Read, Seek, SeekFrom},
    os::unix::fs::{DirBuilderExt, FileTypeExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const START_TIMEOUT: Duration = Duration::from_secs(15);
const RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(5)];

fn socket_dir(run: &Path) -> Result<PathBuf, String> {
    let name = run.file_name().ok_or("Missing session directory name.")?;
    Ok(env::temp_dir().join(format!("gta-display-{}", name.to_string_lossy())))
}

fn allocation_failure(backend: &str, log: &str) -> Option<&'static str> {
    if log
        .lines()
        .any(|line| line.contains("EGL_BAD_") && !line.contains("EGL_BAD_ALLOC"))
    {
        return None;
    }
    let out_of_memory = |s: &str| s.contains("EGL_BAD_ALLOC") || s.contains("GL_OUT_OF_MEMORY");
    let mut gl_renderer = false;
    let mut previous = "";
    for line in log.lines() {
        let message = line.split_once("] ").map_or(line, |(_, text)| text).trim();
        if message == "Using GL renderer" {
            gl_renderer = true;
        }
        if gl_renderer
            && message.starts_with("Enabling output \"")
            && message.ends_with("\" failed.")
        {
            if out_of_memory(previous) {
                return Some("The graphics driver reported an allocation failure.");
            }
            if previous == "failed to create egl surface" {
                return Some("Weston could not create its EGL output surface.");
            }
            // Weston 14's headless GL backend returns without logging another
            // error when create_fbo() fails after the color profile was set.
            if backend == "headless"
                && message == "Enabling output \"headless\" failed."
                && previous.starts_with("Output 'headless' using color profile: ")
            {
                return Some("Weston could not create its headless GL framebuffer.");
            }
        }
        previous = message;
    }
    out_of_memory(previous).then_some("The graphics driver reported an allocation failure.")
}

fn attempt_log(log: &Path, start: u64) -> String {
    let mut text = String::new();
    if let Ok(mut file) = fs::File::open(log)
        && file.seek(SeekFrom::Start(start)).is_ok()
    {
        let _ = file.take(128 * 1024).read_to_string(&mut text);
    }
    text
}

/// Only the nested compositor connects to the user's desktop.
pub struct Display {
    directory: PathBuf,
    child: Child,
}

impl Display {
    pub fn start(run: &Path, headless: bool, (width, height): (u16, u16)) -> Result<Self, String> {
        let parent_wayland = env::var_os("WAYLAND_DISPLAY").map(PathBuf::from);
        let backend = if headless {
            "headless"
        } else if parent_wayland.is_some() {
            "wayland"
        } else {
            "x11"
        };
        let directory = socket_dir(run)?;
        let log = run.join("weston.log");
        let mut command = Command::new("weston");
        command
            .arg(format!("--backend={backend}"))
            .args([
                "--renderer=gl",
                "--shell=kiosk-shell.so",
                "--socket=game",
                "--idle-time=0",
                "--no-config",
                "--debug",
            ])
            .arg(format!("--width={width}"))
            .arg(format!("--height={height}"))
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
        Self::start_command(&mut command, &directory, &log, backend, &RETRY_DELAYS)
    }

    fn start_command(
        command: &mut Command,
        directory: &Path,
        log: &Path,
        backend: &str,
        retry_delays: &[Duration],
    ) -> Result<Self, String> {
        let mut attempt = 1;
        loop {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(directory)
                .map_err(|e| format!("Private display directory: {e}"))?;
            // Weston appends to its log on every start. Diagnose this child only.
            let start = fs::metadata(log).map_or(0, |m| m.len());
            let child = command
                .spawn()
                .inspect_err(|_| {
                    let _ = fs::remove_dir(directory);
                })
                .map_err(|e| format!("Could not start Weston: {e}"))?;
            let mut display = Self {
                directory: directory.to_owned(),
                child,
            };
            let deadline = Instant::now() + START_TIMEOUT;
            let status = loop {
                if let Some(status) = display.child.try_wait().map_err(|e| e.to_string())? {
                    break status;
                }
                if fs::metadata(display.socket()).is_ok_and(|m| m.file_type().is_socket()) {
                    return Ok(display);
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "Weston timed out starting the {backend} display on attempt {attempt}. See {}.",
                        log.display()
                    ));
                }
                thread::sleep(Duration::from_millis(50));
            };
            drop(display);
            let lines = attempt_log(log, start);
            let failure = allocation_failure(backend, &lines);
            if let (Some(cause), Some(delay), Some(code)) =
                (failure, retry_delays.get(attempt - 1), status.code())
                && code != 0
            {
                eprintln!(
                    "Weston {backend} attempt {attempt} failed. {cause} Retrying in {} s. See {}.",
                    delay.as_secs(),
                    log.display()
                );
                thread::sleep(*delay);
                attempt += 1;
                continue;
            }
            let cause = failure
                .or_else(|| lines.lines().last())
                .unwrap_or("No startup diagnostic was written.");
            return Err(format!(
                "Weston {backend} exited on attempt {attempt} ({status}). {cause} See {}.",
                log.display()
            ));
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    const EGL: &str = "[12:00:01] Using GL renderer\n[12:00:02] failed to create egl surface\n[12:00:02] Enabling output \"screen0\" failed.\n";
    const HEADLESS: &str = "[12:00:01] Using GL renderer\n[12:00:02] Output 'headless' using color profile: stock sRGB color profile\n";
    const FAILED: &str = "[12:00:03] Enabling output \"headless\" failed.\n";

    #[test]
    fn recognizes_the_observed_output_failures() {
        assert!(allocation_failure("x11", EGL).is_some());
        assert!(allocation_failure("headless", &format!("{HEADLESS}{FAILED}")).is_some());
        assert!(allocation_failure("headless", FAILED).is_none());
        assert!(allocation_failure("x11", "EGL_BAD_ALLOC\nCannot open desktop display.").is_none());
        assert!(allocation_failure("wayland", "EGL_BAD_ALLOC").is_some());
        assert!(allocation_failure("x11", &format!("EGL_BAD_MATCH\n{EGL}")).is_none());
        assert!(
            allocation_failure(
                "headless",
                &format!("{HEADLESS}failed to add finish frame timer\n{FAILED}")
            )
            .is_none()
        );
    }

    #[test]
    fn retries_only_allocation_failures_from_the_current_attempt() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = env::temp_dir().join(format!("gta-display-test-{}-{stamp}", std::process::id()));
        fs::create_dir(&root).unwrap();
        for (mode, expected, success) in [
            ("recover", 2, true),
            ("persistent", 3, false),
            ("configuration", 1, false),
            ("different", 2, false),
        ] {
            let run = root.join(mode);
            fs::create_dir(&run).unwrap();
            let log = run.join("weston.log");
            let socket = run.join("private");
            let _ready = UnixListener::bind(run.join("ready")).unwrap();
            fs::write(run.join("allocation"), EGL).unwrap();
            let mut command = Command::new("sh");
            command.current_dir(&run).arg("-c").arg(r#"
                if test -e private/old-lock; then exit 9; fi
                touch private/old-lock
                echo x >> attempts
                case "$1/$(wc -l < attempts)" in
                    recover/2) mv ready private/game && exec sleep 15 ;;
                    configuration/*|different/2) echo "Cannot open desktop display." >> weston.log ;;
                    *) cat allocation >> weston.log ;;
                esac
                exit 1
            "#).arg("fake-weston").arg(mode);
            let result =
                Display::start_command(&mut command, &socket, &log, "x11", &[Duration::ZERO; 2]);
            assert_eq!(result.is_ok(), success, "{mode}");
            if let Err(error) = &result {
                assert!(error.contains(&format!("attempt {expected}")), "{error}");
                assert!(error.contains(log.to_str().unwrap()), "{error}");
            }
            drop(result);
            assert_eq!(
                fs::read_to_string(run.join("attempts"))
                    .unwrap()
                    .lines()
                    .count(),
                expected
            );
            assert!(!socket.exists());
        }
        fs::remove_dir_all(root).unwrap();
    }
}
