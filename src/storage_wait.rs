#[path = "storage_probe.rs"]
mod storage_probe;
use std::{
    collections::{HashMap, HashSet},
    env,
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, FileExt, FileTypeExt, OpenOptionsExt, PermissionsExt},
        net::UnixDatagram,
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::atomic::{AtomicI32, Ordering},
    thread,
    time::{Duration, Instant},
};
use storage_probe::Probe;

const POLL: Duration = Duration::from_millis(50);
const PAUSE_AFTER: Duration = Duration::from_millis(1_750);
const MAX_WAIT: Duration = Duration::from_secs(380);

struct SessionLock(File);

impl Drop for SessionLock {
    fn drop(&mut self) {
        // A thread may have forked while the lock was held. Unlock the shared
        // file description even if that child has not exec'd and closed it yet.
        let _ = self.0.unlock();
    }
}

struct Listener {
    socket: UnixDatagram,
    path: Option<PathBuf>,
    _lock: SessionLock,
}

impl Listener {
    fn bind(dir: &Path) -> io::Result<Self> {
        match fs::DirBuilder::new().mode(0o700).create(dir) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            other => other?,
        }
        let meta = fs::symlink_metadata(dir)?;
        if !meta.is_dir() || meta.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other(
                "Storage wait needs a private runtime directory.",
            ));
        }
        // Keep this inode across sessions. Removing a locked inode lets a second
        // launcher take an independent lock under the same name.
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(dir.join("storage-wait.lock"))?;
        lock.try_lock().map_err(|e| {
            io::Error::other(format!("Cannot acquire the storage wait lock ({e})."))
        })?;
        let lock = SessionLock(lock);
        let path = dir.join("storage-wait.sock");
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&path)?,
            Ok(_) => {
                return Err(io::Error::other(
                    "The storage wait socket path is already occupied.",
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let socket = UnixDatagram::bind(&path)?;
        let listener = Self {
            socket,
            path: Some(path.clone()),
            _lock: lock,
        };
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        listener.socket.set_nonblocking(true)?;
        Ok(listener)
    }

    fn retire(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.retire();
    }
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct Request {
    id: String,
    pid: u32,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Event {
    Begin,
    End,
    Progress,
}

fn message(data: &[u8]) -> Option<(Event, Request)> {
    let mut words = std::str::from_utf8(data).ok()?.split_ascii_whitespace();
    let event = match words.next()? {
        "B" => Event::Begin,
        "E" => Event::End,
        "P" => Event::Progress,
        _ => return None,
    };
    let id = words.next()?;
    let pid = words.next()?.parse().ok()?;
    if pid == 0
        || id.len() > 96
        || !id.bytes().all(|b| b.is_ascii_graphic())
        || words.next().is_some()
    {
        return None;
    }
    Some((
        event,
        Request {
            id: id.to_owned(),
            pid,
        },
    ))
}

#[derive(Clone, Copy)]
struct Wait {
    since: Instant,
    last_progress: Instant,
}

impl Wait {
    fn new(now: Instant) -> Self {
        Self {
            since: now,
            last_progress: now,
        }
    }

    fn expired(self, now: Instant) -> bool {
        now.duration_since(self.last_progress) >= MAX_WAIT
    }
}

#[derive(Default)]
struct Reads {
    pending: HashMap<Request, Wait>,
    // A completion can arrive before its begin. Keep completed IDs for this boot.
    done: HashSet<Request>,
}

impl Reads {
    // Only progress on an existing (PID, ID) pair renews an idle deadline.
    fn event(&mut self, event: Event, request: Request, now: Instant) -> bool {
        match event {
            Event::Begin if !self.done.contains(&request) => {
                self.pending
                    .entry(request)
                    .or_insert_with(|| Wait::new(now));
            }
            Event::End => {
                self.pending.remove(&request);
                self.done.insert(request);
            }
            Event::Progress => {
                if let Some(wait) = self.pending.get_mut(&request) {
                    wait.last_progress = now;
                    return true;
                }
            }
            Event::Begin => {}
        }
        false
    }
}

fn pid_group(pid: u32) -> Option<PathBuf> {
    let text = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let path = PathBuf::from(text.lines().find_map(|s| s.strip_prefix("0::"))?);
    path.is_absolute().then_some(path)
}

fn descends_from(mut pid: u32, leader: u32) -> bool {
    while pid > 1 && pid != leader {
        let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else {
            return false;
        };
        let field = |name: &str| {
            status
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .and_then(|value| value.trim().parse::<u32>().ok())
        };
        // FUSE may report a task ID. A thread of the scoped launcher shares
        // its thread group but reports the launcher's parent as its own PPid.
        if field("Tgid:") == Some(leader) {
            return true;
        }
        let Some(parent) = field("PPid:") else {
            return false;
        };
        if parent == pid {
            return false;
        }
        pid = parent;
    }
    pid == leader
}

struct Freezer {
    group: PathBuf,
    control: File,
    requested: Option<Wait>,
}

impl Freezer {
    fn for_reader(pid: u32, leader: u32, unit: &str) -> io::Result<Option<Self>> {
        let Some(member) = pid_group(pid) else {
            return Ok(None);
        };
        let Some(group) = member
            .ancestors()
            .find(|p| p.file_name() == Some(OsStr::new(unit)))
        else {
            return Ok(None);
        };
        // Check ancestry as well as the exact scope component before pinning the
        // control file. A named scope belonging to another launcher cannot qualify.
        if !descends_from(pid, leader) {
            return Ok(None);
        }
        let path = Path::new("/sys/fs/cgroup")
            .join(group.strip_prefix("/").unwrap())
            .join("cgroup.freeze");
        let control = OpenOptions::new().write(true).open(path)?;
        Ok(Some(Self {
            group: group.to_owned(),
            control,
            requested: None,
        }))
    }

    fn contains(&self, pid: u32) -> bool {
        pid_group(pid).is_some_and(|path| path.starts_with(&self.group))
    }

    fn set(&mut self, pause: bool, now: Instant) -> io::Result<()> {
        if pause == self.requested.is_some() {
            return Ok(());
        }
        if pause {
            self.requested = Some(Wait::new(now));
        }
        // A FUSE reader may still be in D state: cgroup.events can report
        // frozen=0 even though a freeze was requested. Always cancel that request.
        match self
            .control
            .write_all_at(if pause { b"1" } else { b"0" }, 0)
        {
            Ok(()) => {}
            Err(e) if !pause && matches!(e.raw_os_error(), Some(2 | 19)) => {} // scope removed
            Err(e) => return Err(e),
        }
        if !pause {
            self.requested = None;
        }
        Ok(())
    }
}

impl Drop for Freezer {
    fn drop(&mut self) {
        if let Err(e) = self.set(false, Instant::now()) {
            let _ = writeln!(
                io::stderr().lock(),
                "Could not release the game scope ({e})."
            );
        }
    }
}

fn has_frame(path: &Path) -> io::Result<bool> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let mut reader = BufReader::new(file.take(128 * 1024));
    let mut line = String::new();
    let mut columns = 0;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 || !line.ends_with('\n') {
            return Ok(false);
        }
        let line = line.trim_end_matches(['\n', '\r']);
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if columns == 0 {
            if !line.starts_with("t_ms,frame,frames,fps,ms_per_frame,frame_ms_max,") {
                return Ok(false);
            }
            columns = line.split(',').count();
            continue;
        }
        let mut fields = line.split(',');
        return Ok(fields.clone().count() == columns
            && fields.next().and_then(|v| v.parse::<u128>().ok()).is_some()
            && fields.next().and_then(|v| v.parse::<u64>().ok()).is_some()
            && fields
                .next()
                .and_then(|v| v.strip_suffix(".000"))
                .and_then(|v| v.parse::<u64>().ok())
                .is_some_and(|n| n > 0));
    }
}

static INTERRUPTED: AtomicI32 = AtomicI32::new(0);
unsafe extern "C" {
    fn signal(number: i32, handler: usize) -> usize;
    fn kill(pid: i32, number: i32) -> i32;
}
extern "C" fn interrupt(number: i32) {
    INTERRUPTED.store(number, Ordering::Relaxed);
}

struct Signals(Vec<(i32, usize)>);
impl Signals {
    fn install() -> io::Result<Self> {
        let mut signals = Self(Vec::new());
        INTERRUPTED.store(0, Ordering::Relaxed);
        for n in [1, 2, 3, 15] {
            // SIGHUP, SIGINT, SIGQUIT, SIGTERM on Linux
            // The handler only sets a lock-free flag; cleanup runs in the parent loop.
            let old = unsafe { signal(n, interrupt as *const () as usize) };
            if old == usize::MAX {
                return Err(io::Error::last_os_error());
            }
            signals.0.push((n, old));
        }
        Ok(signals)
    }
}
impl Drop for Signals {
    fn drop(&mut self) {
        for &(n, old) in &self.0 {
            unsafe {
                signal(n, old);
            }
        }
    }
}

struct Game {
    child: Child,
    freezer: Option<Freezer>,
    finished: bool,
}
impl Game {
    fn release(&mut self) -> io::Result<()> {
        if let Some(f) = &mut self.freezer {
            f.set(false, Instant::now())?;
        }
        Ok(())
    }
}
impl Drop for Game {
    fn drop(&mut self) {
        let _ = self.release();
        if !self.finished {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

struct Boot<'a> {
    unit: &'a str,
    capture: PathBuf,
    reads: Reads,
    probe: Probe,
}

impl Boot<'_> {
    fn tick(&mut self, game: &mut Game, socket: &UnixDatagram, log: &mut File) -> io::Result<bool> {
        if has_frame(&self.capture)? {
            game.release()?;
            writeln!(
                log,
                "[storage-wait] First frametime row received. Storage pauses are off."
            )?;
            return Ok(false);
        }
        let now = Instant::now();
        // A page-cache waiter can be invisible to FUSE. Discover the scope
        // from its spawned leader before waiting for any datagram.
        if game.freezer.is_none() {
            game.freezer = Freezer::for_reader(game.child.id(), game.child.id(), self.unit)?;
        }
        let mut data = [0_u8; 160];
        for _ in 0..256 {
            let n = match socket.recv(&mut data) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if n == data.len() {
                continue;
            }
            let Some((event, request)) = message(&data[..n]) else {
                continue;
            };
            let verified = if let Some(mirror) = self.probe.reader_events(&request) {
                // The independent reader already has its own completion handle.
                // Its events can supply progress but cannot hold the game frozen.
                mirror.event(event, request, now)
            } else {
                let known = self.reads.pending.contains_key(&request);
                if event == Event::Progress && !known {
                    continue;
                }
                // Accept a known completion even if its reader has exited or moved.
                if !known || event == Event::Progress {
                    if game.freezer.is_none() {
                        game.freezer =
                            Freezer::for_reader(request.pid, game.child.id(), self.unit)?;
                    }
                    if !game
                        .freezer
                        .as_ref()
                        .is_some_and(|f| f.contains(request.pid))
                    {
                        continue;
                    }
                }
                self.reads.event(event, request, now)
            };
            if verified
                && let Some(pause) = game.freezer.as_mut().and_then(|f| f.requested.as_mut())
            {
                if pause.last_progress == pause.since {
                    writeln!(
                        log,
                        "[storage-wait] Verified storage progress received. The idle timeout has been extended."
                    )?;
                }
                pause.last_progress = now;
            }
        }
        let Some(f) = &mut game.freezer else {
            return Ok(true);
        };
        if f.requested.is_some_and(|wait| wait.expired(now))
            || self.reads.pending.values().any(|wait| wait.expired(now))
        {
            f.set(false, now)?;
            writeln!(
                log,
                "[storage-wait] No verified storage progress for 380 seconds. Game resumed with storage pauses off."
            )?;
            return Ok(false);
        }
        let mirrored = self
            .probe
            .waiting(f, now, self.reads.pending.is_empty(), log)?;
        if self.reads.pending.is_empty()
            && !mirrored
            && let Some(start) = f.requested
        {
            f.set(false, now)?;
            writeln!(
                log,
                "[storage-wait] All cold reads finished. Game scope resumed after {:.3} s.",
                now.duration_since(start.since).as_secs_f64()
            )?;
        }
        if f.requested.is_none()
            && (mirrored
                || self.reads.pending.iter().any(|(r, wait)| {
                    now.duration_since(wait.since) >= PAUSE_AFTER && f.contains(r.pid)
                }))
        {
            f.set(true, now)?;
            writeln!(
                log,
                "[storage-wait] Requested game scope pause with {} cold reads pending.",
                self.reads.pending.len() + usize::from(mirrored)
            )?;
        }
        Ok(true)
    }
}

pub fn run(
    command: &Command,
    output: &Path,
    mut log: File,
    session: &str,
    game_root: &Path,
) -> Result<ExitStatus, String> {
    if session.is_empty()
        || session.len() > 180
        || !session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err("Invalid name for the storage wait session.".into());
    }
    let runtime = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or("Storage wait needs an absolute XDG_RUNTIME_DIR.")?;
    let mut listener = Listener::bind(&runtime.join("gtaonlinux"))
        .map_err(|e| format!("Cannot open the storage wait socket: {e}"))?;
    let _signals = Signals::install().map_err(|e| format!("Cannot monitor interruptions: {e}"))?;
    let name = format!("gtaonlinux-boot-{session}");
    let unit = format!("{name}.scope");
    let mut wrapped = Command::new("systemd-run");
    wrapped
        .args(["--user", "--scope", "--collect", "--quiet"])
        .arg(format!("--unit={name}"))
        .arg("--")
        .arg(command.get_program())
        .args(command.get_args());
    if let Some(dir) = command.get_current_dir() {
        wrapped.current_dir(dir);
    }
    for (key, value) in command.get_envs() {
        if let Some(value) = value {
            wrapped.env(key, value);
        } else {
            wrapped.env_remove(key);
        }
    }
    let clone = || {
        log.try_clone()
            .map_err(|e| format!("Cannot share the runtime log: {e}"))
    };
    let child = wrapped
        .stdin(Stdio::null())
        .stdout(clone()?)
        .stderr(clone()?)
        .spawn()
        .map_err(|e| format!("Cannot launch the game scope: {e}"))?;
    let mut game = Game {
        child,
        freezer: None,
        finished: false,
    };
    let mut boot = Boot {
        unit: &unit,
        capture: output.join("frametime.csv"),
        reads: Reads::default(),
        probe: Probe::new(game_root),
    };
    let mut active = true;
    let mut stopping = None;
    loop {
        if let Some(status) = game
            .child
            .try_wait()
            .map_err(|e| format!("Cannot wait for the game: {e}"))?
        {
            game.finished = true;
            game.release()
                .map_err(|e| format!("Cannot release the game scope: {e}"))?;
            return Ok(status);
        }
        let sig = INTERRUPTED.swap(0, Ordering::Relaxed);
        if sig != 0 {
            game.release()
                .map_err(|e| format!("Cannot release the game scope: {e}"))?;
            active = false;
            listener.retire();
            // A positive, unreaped child PID identifies only this launcher.
            unsafe {
                kill(game.child.id() as i32, sig);
            }
            stopping.get_or_insert_with(Instant::now);
        }
        if stopping.is_some_and(|at| Instant::now().duration_since(at) >= Duration::from_secs(5)) {
            let _ = game.child.kill();
            stopping = None;
        }
        if active {
            active = match boot.tick(&mut game, &listener.socket, &mut log) {
                Ok(active) => active,
                Err(e) => {
                    game.release().map_err(|release| format!("Storage wait failed ({e}). Could not release the game scope ({release})."))?;
                    let _ = writeln!(
                        log,
                        "[storage-wait] Monitoring failed ({e}). Game resumed with storage pauses off."
                    );
                    false
                }
            };
            if !active {
                listener.retire();
            }
        }
        thread::sleep(if active {
            POLL
        } else {
            Duration::from_millis(150)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    pub(super) struct Temp(pub(super) PathBuf);
    impl Temp {
        pub(super) fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = env::temp_dir().join(format!(
                "gtaonlinux-wait-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_live_listener_keeps_its_socket_and_lock() {
        let dir = Temp::new();
        let socket = dir.0.join("storage-wait.sock");
        drop(UnixDatagram::bind(&socket).unwrap()); // a stale socket
        let mut first = Listener::bind(&dir.0).unwrap();
        assert_eq!(
            fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(Listener::bind(&dir.0).is_err());
        UnixDatagram::unbound()
            .unwrap()
            .send_to(b"test", &socket)
            .unwrap();
        let mut data = [0; 4];
        assert_eq!(first.socket.recv(&mut data).unwrap(), 4);
        assert_eq!(&data, b"test");
        first.retire();
        assert!(!socket.exists());
        assert!(Listener::bind(&dir.0).is_err());
        // A concurrent fork keeps the same open file description until exec.
        let inherited = first._lock.0.try_clone().unwrap();
        drop(first);
        drop(Listener::bind(&dir.0).unwrap());
        drop(inherited);
        fs::write(&socket, b"keep").unwrap();
        assert!(Listener::bind(&dir.0).is_err());
        assert_eq!(fs::read(&socket).unwrap(), b"keep");
    }

    struct Fixture {
        dir: Temp,
        game: Game,
        boot: Boot<'static>,
        tx: UnixDatagram,
        rx: UnixDatagram,
        log: File,
    }
    impl Fixture {
        fn new() -> Self {
            let dir = Temp::new();
            let path = dir.0.join("cgroup.freeze");
            fs::write(&path, "0").unwrap();
            let control = OpenOptions::new().write(true).open(path).unwrap();
            // A regular file records the requested state. These tests never
            // write to a real cgroup or create a systemd unit.
            let group = pid_group(std::process::id()).unwrap();
            let freezer = Freezer {
                group,
                control,
                requested: None,
            };
            let game = Game {
                child: Command::new("sleep").arg("60").spawn().unwrap(),
                freezer: Some(freezer),
                finished: false,
            };
            let boot = Boot {
                unit: "test.scope",
                capture: dir.0.join("frametime.csv"),
                reads: Reads::default(),
                probe: Probe::new(&dir.0),
            };
            let (tx, rx) = UnixDatagram::pair().unwrap();
            rx.set_nonblocking(true).unwrap();
            let log = File::create(dir.0.join("log")).unwrap();
            Self {
                dir,
                game,
                boot,
                tx,
                rx,
                log,
            }
        }
        fn send(&self, action: char, id: &str) {
            self.tx
                .send(format!("{action} {id} {}", self.game.child.id()).as_bytes())
                .unwrap();
        }
        fn tick(&mut self) -> bool {
            self.boot
                .tick(&mut self.game, &self.rx, &mut self.log)
                .unwrap()
        }
        fn age(&mut self, duration: Duration) {
            for wait in self.boot.reads.pending.values_mut() {
                *wait = Wait::new(Instant::now() - duration);
            }
        }
        fn state(&self) -> String {
            fs::read_to_string(self.dir.0.join("cgroup.freeze")).unwrap()
        }
    }

    #[test]
    fn overlaps_finish_together_and_late_begins_do_not_refreeze() {
        let mut f = Fixture::new();
        f.send('E', "late");
        f.send('B', "late");
        f.send('B', "first");
        f.send('B', "second");
        assert!(f.tick());
        assert_eq!(f.state(), "0");
        assert_eq!(f.boot.reads.pending.len(), 2);
        f.age(PAUSE_AFTER);
        f.send('B', "first");
        assert!(f.tick());
        assert_eq!(f.state(), "1");
        f.send('E', "first");
        assert!(f.tick());
        assert_eq!(f.state(), "1");
        f.send('E', "second");
        f.send('B', "second");
        assert!(f.tick());
        // No cgroup.events file exists: thaw cancels even an incomplete freeze.
        assert_eq!(f.state(), "0");
        assert!(f.boot.reads.pending.is_empty());
    }

    #[test]
    fn timeout_and_first_complete_measurement_release_pending_reads() {
        let mut f = Fixture::new();
        f.send('B', "cold");
        assert!(f.tick());
        f.age(PAUSE_AFTER);
        assert!(f.tick());
        assert_eq!(f.state(), "1");
        f.age(MAX_WAIT);
        assert!(!f.tick());
        assert_eq!(f.state(), "0");

        let mut f = Fixture::new();
        let header =
            "# victory frametime dump\nt_ms,frame,frames,fps,ms_per_frame,frame_ms_max,cpu_pct\n";
        let row = "1000,60,60.000,60.000,16.667,17.000,";
        fs::write(&f.boot.capture, format!("{header}{row}")).unwrap();
        f.send('B', "cold");
        assert!(f.tick());
        f.age(PAUSE_AFTER);
        assert!(f.tick());
        assert_eq!(f.state(), "1");
        fs::write(&f.boot.capture, format!("{header}{row}\n")).unwrap();
        assert!(!f.tick());
        assert_eq!(f.state(), "0");
    }

    #[test]
    fn progress_renews_only_an_active_read_and_its_freeze_until_storage_falls_silent() {
        let mut f = Fixture::new();
        f.send('P', "initial");
        assert!(f.tick());
        assert!(f.boot.reads.pending.is_empty());
        assert_eq!(f.state(), "0");

        f.send('B', "cold");
        assert!(f.tick());
        f.age(PAUSE_AFTER);
        assert!(f.tick());
        let before = Instant::now();
        let old = Wait {
            since: before - 2 * MAX_WAIT,
            last_progress: before - MAX_WAIT + Duration::from_secs(1),
        };
        *f.boot.reads.pending.values_mut().next().unwrap() = old;
        f.game.freezer.as_mut().unwrap().requested = Some(old);
        f.send('P', "cold");
        assert!(f.tick());
        let read = f.boot.reads.pending.values().next().unwrap();
        let pause = f.game.freezer.as_ref().unwrap().requested.unwrap();
        assert_eq!(read.since, old.since);
        assert_eq!(pause.since, old.since);
        assert!(read.last_progress >= before && pause.last_progress >= before);
        assert_eq!(f.state(), "1");

        f.age(MAX_WAIT);
        f.send('P', "other");
        f.send('B', "cold"); // a duplicate begin is not progress
        f.tx.send(format!("P cold {}", std::process::id()).as_bytes())
            .unwrap();
        assert!(!f.tick());
        assert_eq!(f.state(), "0");
    }

    #[test]
    fn unwinding_releases_a_requested_freeze_and_reaps_the_child() {
        let Fixture { dir, mut game, .. } = Fixture::new();
        game.freezer
            .as_mut()
            .unwrap()
            .set(true, Instant::now())
            .unwrap();
        let pid = game.child.id();
        let result = std::panic::catch_unwind(move || {
            let _running = game;
            std::panic::resume_unwind(Box::new(()));
        });
        assert!(result.is_err());
        assert_eq!(fs::read(dir.0.join("cgroup.freeze")).unwrap(), b"0");
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }

    #[test]
    fn only_the_spawned_tree_can_establish_scope_ownership() {
        let mut f = Fixture::new();
        let pid = f.game.child.id();
        let our_pid = std::process::id();
        assert!(descends_from(pid, our_pid));
        assert!(!descends_from(our_pid, pid));
        let task = fs::read_link("/proc/thread-self").unwrap();
        let tid = task
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .parse::<u32>()
            .unwrap();
        assert!(descends_from(tid, our_pid));
        let group = pid_group(our_pid).unwrap();
        let unit = group
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("test.scope");
        assert!(Freezer::for_reader(our_pid, pid, unit).unwrap().is_none());
        f.game.freezer.as_mut().unwrap().group = PathBuf::from("/unrelated.scope");
        f.send('B', "outside");
        assert!(f.tick());
        assert!(f.boot.reads.pending.is_empty());
        assert!(message(b"B too many fields 1").is_none());
        assert!(message(b"B zero 0").is_none());
    }
}
