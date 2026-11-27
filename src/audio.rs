use std::{
    env,
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const PCM: &str = "/run/player/playback.pcm";
const CONFIG: &str = "/run/player/alsa.conf";
const ALSA: &str = r#"
pcm.gta_sink {
    type file
    slave.pcm { type null }
    file "/run/player/playback.pcm"
    format "raw"
}
pcm.gta_stereo {
    type plug
    slave { pcm "gta_sink" format S16_LE channels 2 rate 48000 }
}
pcm.!default {
    type asym
    playback.pcm "gta_stereo"
    hint { show on description "GTAOnLinux Stereo" ioid "Output" }
}
"#;

/// Wine writes stereo PCM into a FIFO. Only the host player contacts the audio server.
pub struct Audio {
    directory: PathBuf,
    // Wine can close and reopen the device between streams. Keep the reader alive.
    writer: Option<File>,
    player: Option<Child>,
    relay: Option<thread::JoinHandle<()>>,
}

impl Audio {
    pub fn start(run: &Path) -> Result<Self, String> {
        let id = run.file_name().ok_or("Missing audio session identifier.")?;
        let directory = env::temp_dir().join(format!("gta-audio-{}", id.to_string_lossy()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .map_err(|e| format!("Cannot create the private audio directory: {e}"))?;
        let mut audio = Self {
            directory,
            writer: None,
            player: None,
            relay: None,
        };
        let fifo = audio.directory.join("playback.pcm");
        fs::write(audio.directory.join("alsa.conf"), ALSA).map_err(|e| e.to_string())?;
        let status = Command::new("mkfifo")
            .args(["-m", "600", "--"])
            .arg(&fifo)
            .status()
            .map_err(|e| format!("Cannot start mkfifo: {e}"))?;
        if !status.success() {
            return Err(format!("Cannot create the playback FIFO: {status}"));
        }
        audio.writer = Some(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&fifo)
                .map_err(|e| e.to_string())?,
        );
        let mut reader = File::open(&fifo).map_err(|e| e.to_string())?;
        let child = Command::new("pacat")
            .args([
                "--playback",
                "--raw",
                "--format=s16le",
                "--rate=48000",
                "--channels=2",
                "--latency-msec=40",
                "--client-name=GTAOnLinux",
                "--stream-name=GTA VI",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .map_err(|e| format!("Cannot start stereo playback: {e}"))?;
        let mut output = audio.player.insert(child).stdin.take().unwrap();
        audio.relay = Some(
            thread::Builder::new()
                .name("game-audio".into())
                .spawn(move || {
                    if io::copy(&mut reader, &mut output).is_err() {
                        // A disconnected output device must not stall the game on a full FIFO.
                        let _ = io::copy(&mut reader, &mut io::sink());
                    }
                })
                .map_err(|e| format!("Cannot start the playback relay: {e}"))?,
        );
        Ok(audio)
    }

    pub fn configure(&self, sandbox: &mut Command) {
        sandbox
            .arg("--ro-bind")
            .arg(self.directory.join("alsa.conf"))
            .arg(CONFIG)
            .arg("--bind")
            .arg(self.directory.join("playback.pcm"))
            .arg(PCM)
            .args(["--setenv", "ALSA_CONFIG_PATH", CONFIG]);
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        self.writer.take();
        if let Some(player) = &mut self.player {
            // Closing the last writer lets pacat play the queued tail and exit on EOF.
            // A suspended or unavailable sound server must not hold up shutdown.
            let deadline = Instant::now() + Duration::from_secs(2);
            while matches!(player.try_wait(), Ok(None)) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            if !matches!(player.try_wait(), Ok(Some(_))) {
                let _ = player.kill();
                let _ = player.wait();
            }
        }
        if let Some(relay) = self.relay.take() {
            let _ = relay.join();
        }
        let _ = fs::remove_dir_all(&self.directory);
    }
}
