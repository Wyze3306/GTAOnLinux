use std::{
    env,
    ffi::OsString,
    fs::{self, OpenOptions},
    os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const GAME_SOCKET: &str = "/run/player/pulse-native";
const SINK: &str = "gta_stereo";

/// The tunnel sends one mixed stereo stream to the desktop. The private graph
/// has no hardware monitor, and its Pulse socket refuses recording clients.
const PIPEWIRE: &str = r#"
context.properties = {
    core.daemon = true
    core.name = pipewire-0
    support.dbus = false
    default.clock.rate = 48000
}
context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    support.* = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-spa-node-factory }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-access }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-link-factory }
    { name = libpipewire-module-session-manager }
    { name = libpipewire-module-protocol-pulse }
    { name = libpipewire-module-pulse-tunnel args = {
        tunnel.mode = sink
        pulse.latency = 60
        reconnect.interval.ms = 1000
        audio.format = S16LE
        audio.rate = 48000
        audio.channels = 2
        audio.position = [ FL FR ]
        stream.props = { node.name = gta_stereo node.description = "GTAOnLinux Stereo" }
    } }
]
context.objects = [
    { factory = spa-node-factory args = {
        factory.name = support.node.driver node.name = Dummy-Driver
        node.group = pipewire.dummy priority.driver = 20000
    } }
]
pulse.properties = {
    server.address = [ "unix:native" ]
    pulse.allow-module-loading = false
}
pulse.rules = [ {
    matches = [ { application.name = "~.*" } ]
    actions = { quirks = [ block-record-stream ] }
} ]
"#;

fn socket_address(path: &Path) -> OsString {
    let mut address = OsString::from("unix:");
    address.push(path);
    address
}

fn desktop_server() -> Result<OsString, String> {
    if let Some(server) = env::var_os("PULSE_SERVER").filter(|s| !s.is_empty()) {
        return Ok(server);
    }
    let directory = env::var_os("PULSE_RUNTIME_PATH")
        .map(PathBuf::from)
        .or_else(|| env::var_os("XDG_RUNTIME_DIR").map(|path| Path::new(&path).join("pulse")))
        .ok_or("Set XDG_RUNTIME_DIR or PULSE_SERVER for desktop playback.")?;
    Ok(socket_address(&directory.join("native")))
}

pub struct Audio {
    directory: PathBuf,
    server: Option<Child>,
    policy: Option<Child>,
}

impl Audio {
    pub fn start(run: &Path) -> Result<Self, String> {
        let desktop = desktop_server()?;
        let id = run.file_name().ok_or("Missing audio session identifier.")?;
        let directory = env::temp_dir().join(format!("gta-audio-{}", id.to_string_lossy()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .map_err(|e| format!("Cannot create the private audio directory: {e}"))?;
        let mut audio = Self {
            directory,
            server: None,
            policy: None,
        };
        let config = audio.directory.join("game-pipewire.conf");
        fs::write(&config, PIPEWIRE).map_err(|e| e.to_string())?;
        let log = run.join("audio.log");
        audio.server = Some(
            audio
                .process("pipewire", &log)?
                .arg("-c")
                .arg(config)
                .env("PULSE_SERVER", desktop)
                .spawn()
                .map_err(|e| format!("Cannot start private PipeWire: {e}"))?,
        );
        let deadline = Instant::now() + Duration::from_secs(6);
        let core = audio.directory.join("pipewire-0");
        while !core.metadata().is_ok_and(|m| m.file_type().is_socket()) {
            audio.check_startup(deadline, &log)?;
            thread::sleep(Duration::from_millis(25));
        }
        // The policy profile links playback clients to the tunnel. Hardware,
        // Bluetooth and camera discovery belong to separate WirePlumber profiles.
        audio.policy = Some(
            audio
                .process("wireplumber", &log)?
                .args(["--profile", "policy"])
                .spawn()
                .map_err(|e| format!("Cannot start the private WirePlumber policy: {e}"))?,
        );
        let socket = socket_address(&audio.socket());
        loop {
            audio.check_startup(deadline, &log)?;
            let mut query = Command::new("pactl")
                .arg("--server")
                .arg(&socket)
                .arg("get-default-sink")
                .env("LC_ALL", "C")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("Cannot check the private playback sink: {e}"))?;
            loop {
                if query.try_wait().map_err(|e| e.to_string())?.is_some() {
                    break;
                }
                if let Err(error) = audio.check_startup(deadline, &log) {
                    let _ = query.kill();
                    let _ = query.wait();
                    return Err(error);
                }
                thread::sleep(Duration::from_millis(10));
            }
            let result = query.wait_with_output().map_err(|e| e.to_string())?;
            if result.status.success() && result.stdout.trim_ascii() == SINK.as_bytes() {
                return Ok(audio);
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn socket(&self) -> PathBuf {
        self.directory.join("pulse/native")
    }

    fn process(&self, program: &str, log: &Path) -> Result<Command, String> {
        let output = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(log)
            .map_err(|e| format!("Cannot open {}: {e}", log.display()))?;
        let mut command = Command::new(program);
        command
            .env("XDG_RUNTIME_DIR", &self.directory)
            .env("PIPEWIRE_RUNTIME_DIR", &self.directory)
            .env("PIPEWIRE_REMOTE", "pipewire-0")
            .env("PULSE_RUNTIME_PATH", self.directory.join("pulse"))
            .env("XDG_CONFIG_HOME", self.directory.join("config"))
            .env("XDG_STATE_HOME", self.directory.join("state"))
            .env("XDG_CACHE_HOME", self.directory.join("cache"))
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/dev/null")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(output);
        Ok(command)
    }

    fn check_startup(&mut self, deadline: Instant, log: &Path) -> Result<(), String> {
        for (name, child) in [
            ("PipeWire", &mut self.server),
            ("WirePlumber", &mut self.policy),
        ] {
            if let Some(proc) = child
                && let Some(status) = proc.try_wait().map_err(|e| e.to_string())?
            {
                return Err(format!(
                    "Private {name} exited ({status}). See {}.",
                    log.display()
                ));
            }
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "Private stereo playback did not become ready. See {}.",
                log.display()
            ));
        }
        Ok(())
    }

    pub fn configure(&self, sandbox: &mut Command) {
        sandbox
            .arg("--ro-bind")
            .arg(self.socket())
            .arg(GAME_SOCKET)
            .args(["--setenv", "PULSE_SERVER", "unix:/run/player/pulse-native"])
            .args(["--setenv", "PULSE_SINK", SINK]);
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        for proc in [&mut self.policy, &mut self.server].into_iter().flatten() {
            let _ = proc.kill();
            let _ = proc.wait();
        }
        let _ = fs::remove_dir_all(&self.directory);
    }
}
