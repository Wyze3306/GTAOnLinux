use super::{Freezer, PAUSE_AFTER, Reads, Request};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_READ: usize = 4 << 20;

fn current_tid() -> Option<u32> {
    fs::read_link("/proc/thread-self")
        .ok()?
        .file_name()?
        .to_str()?
        .parse()
        .ok()
}

#[derive(Clone, Eq, PartialEq)]
struct ArchiveRead {
    file: PathBuf,
    device: u64,
    inode: u64,
    fd: u32,
    buffer: u64,
    length: usize,
    offset: u64,
}

fn archive_name(path: &Path) -> Option<PathBuf> {
    let mut parts = path.strip_prefix("/game").ok()?.components();
    let Component::Normal(name) = parts.next()? else {
        return None;
    };
    let name = Path::new(name);
    (parts.next().is_none() && name.extension()?.eq_ignore_ascii_case("rpf"))
        .then(|| name.to_owned())
}

// /proc/<tid>/syscall on Linux x86-64 prints the syscall number in decimal
// followed by hexadecimal arguments. Syscall 17 is pread64 on this ABI.
fn pread_args(line: &str) -> Option<(u32, u64, usize, u64)> {
    let mut words = line.split_ascii_whitespace();
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) || words.next()? != "17" {
        return None;
    }
    let mut arg = || u64::from_str_radix(words.next()?.strip_prefix("0x")?, 16).ok();
    let fd = u32::try_from(arg()?).ok()?;
    let buffer = arg()?;
    let length = usize::try_from(arg()?).ok()?;
    let offset = arg()?;
    (fd <= i32::MAX as u32
        && buffer != 0
        && (1..=MAX_READ).contains(&length)
        && offset.checked_add(length as u64)? <= i64::MAX as u64)
        .then_some((fd, buffer, length, offset))
}

// Start time disambiguates reused task IDs. Other Wine threads can inherit
// the name of the main title thread, so choose its earliest named task.
fn task_stat(path: &Path) -> Option<(String, u64, bool)> {
    let raw = fs::read_to_string(path.join("stat")).ok()?;
    let (lhs, rhs) = raw.rsplit_once(") ")?;
    let (_, name) = lhs.split_once('(')?;
    let mut words = rhs.split_ascii_whitespace();
    let blocked = words.next()? == "D";
    let start = words.nth(18)?.parse().ok()?; // field 22
    Some((name.to_owned(), start, blocked))
}

struct TitleThread {
    pid: u32,
    tid: u32,
    start: u64,
}

impl TitleThread {
    fn task(&self) -> PathBuf {
        PathBuf::from(format!("/proc/{}/task/{}", self.pid, self.tid))
    }

    fn find(group: &Path) -> Option<Self> {
        let procs = Path::new("/sys/fs/cgroup")
            .join(group.strip_prefix("/").ok()?)
            .join("cgroup.procs");
        let mut found = None;
        for pid in fs::read_to_string(procs)
            .ok()?
            .lines()
            .filter_map(|s| s.parse::<u32>().ok())
        {
            let proc = PathBuf::from(format!("/proc/{pid}"));
            let Ok(args) = fs::read(proc.join("cmdline")) else {
                continue;
            };
            let args: Vec<_> = args.split(|&b| b == 0).collect();
            if !args.windows(3).any(|w| {
                w == [
                    b"/engine/victory.exe".as_slice(),
                    b"run",
                    br"Z:\game\game_scarlett_master.exe",
                ]
            }) {
                continue;
            }
            let tasks = fs::read_dir(proc.join("task")).ok()?;
            let first = tasks
                .flatten()
                .filter_map(|task| {
                    let tid = task.file_name().to_str()?.parse::<u32>().ok()?;
                    let (name, start, _) = task_stat(&task.path())?;
                    (name == "title-main").then_some((start, tid))
                })
                .min();
            if let Some((start, tid)) = first {
                if found.is_some() {
                    return None;
                }
                found = Some(Self { pid, tid, start });
            }
        }
        found
    }

    fn read(&self, scope: &Freezer) -> Option<ArchiveRead> {
        let task = self.task();
        let (name, start, blocked) = task_stat(&task)?;
        if !blocked || name != "title-main" || start != self.start || !scope.contains(self.tid) {
            return None;
        }
        let (fd, buffer, length, offset) =
            pread_args(&fs::read_to_string(task.join("syscall")).ok()?)?;
        let fd_path = task.join("fd").join(fd.to_string());
        let file = archive_name(&fs::read_link(&fd_path).ok()?)?;
        let meta = fs::metadata(fd_path).ok()?;
        (meta.is_file() && offset.checked_add(length as u64)? <= meta.len()).then_some(
            ArchiveRead {
                file,
                device: meta.dev(),
                inode: meta.ino(),
                fd,
                buffer,
                length,
                offset,
            },
        )
    }
}

impl ArchiveRead {
    fn matches_worker_syscall(&self, tid: u32) -> bool {
        let task = PathBuf::from(format!("/proc/self/task/{tid}"));
        let Some((fd, _, length, offset)) = fs::read_to_string(task.join("syscall"))
            .ok()
            .and_then(|line| pread_args(&line))
        else {
            return false;
        };
        offset >= self.offset
            && offset + length as u64 <= self.offset + self.length as u64
            && fs::metadata(task.join("fd").join(fd.to_string()))
                .is_ok_and(|meta| (meta.dev(), meta.ino()) == (self.device, self.inode))
    }

    fn read_outside_scope(&self, game_root: &Path) -> io::Result<()> {
        // O_NOFOLLOW and O_NONBLOCK also prevent an unexpected link or FIFO at
        // the configured mount from redirecting or stalling the worker at open.
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(0o400000 | 0o4000)
            .open(game_root.join(&self.file))?;
        let meta = file.metadata()?;
        if !meta.is_file()
            || (meta.dev(), meta.ino()) != (self.device, self.inode)
            || self
                .offset
                .checked_add(self.length as u64)
                .is_none_or(|end| end > meta.len())
        {
            return Err(io::Error::other(
                "The game and storage observer do not share this archive range.",
            ));
        }
        file.read_exact_at(&mut vec![0; self.length], self.offset)
    }
}

pub(super) struct Probe {
    root: PathBuf,
    title: Option<TitleThread>,
    last_scan: Option<Instant>,
    candidate: Option<(ArchiveRead, Instant)>,
    attempted: Option<ArchiveRead>,
    worker: Option<JoinHandle<io::Result<()>>>,
    worker_tid: Arc<AtomicU32>,
    events: Reads,
}

impl Probe {
    pub(super) fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            title: None,
            last_scan: None,
            candidate: None,
            attempted: None,
            worker: None,
            worker_tid: Arc::new(AtomicU32::new(0)),
            events: Reads::default(),
        }
    }

    pub(super) fn reader_events(&mut self, request: &Request) -> Option<&mut Reads> {
        if self
            .worker
            .as_ref()
            .is_none_or(|worker| worker.is_finished())
        {
            return None;
        }
        let tid = self.worker_tid.load(Ordering::Acquire);
        if tid == 0 {
            return None;
        }
        // Some FUSE implementations report the process rather than its task.
        // In that case verify the actual worker syscall before admitting a new ID.
        let worker = request.pid == tid
            || (request.pid == std::process::id()
                && (self.events.pending.contains_key(request)
                    || self.events.done.contains(request)
                    || self
                        .attempted
                        .as_ref()
                        .is_some_and(|source| source.matches_worker_syscall(tid))));
        worker.then_some(&mut self.events)
    }

    pub(super) fn waiting(
        &mut self,
        scope: &Freezer,
        now: Instant,
        observe: bool,
        log: &mut impl Write,
    ) -> io::Result<bool> {
        if let Some(worker) = &self.worker {
            if !worker.is_finished() {
                return Ok(true);
            }
            let result = self
                .worker
                .take()
                .unwrap()
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("Storage observer thread stopped.")));
            match result {
                Ok(()) => writeln!(
                    log,
                    "[storage-wait] Matching archive pread completed outside the game scope."
                )?,
                Err(e) => writeln!(
                    log,
                    "[storage-wait] Matching archive pread ended with an error ({e})."
                )?,
            }
            return Ok(false);
        }
        if !observe {
            self.candidate = None;
            return Ok(false);
        }
        if self
            .last_scan
            .is_none_or(|at| now.duration_since(at) >= Duration::from_millis(300))
        {
            self.last_scan = Some(now);
            let live = self.title.as_ref().is_some_and(|t| {
                scope.contains(t.tid)
                    && task_stat(&t.task())
                        .is_some_and(|(name, start, _)| name == "title-main" && start == t.start)
            });
            if !live {
                self.title = TitleThread::find(&scope.group);
                self.candidate = None;
                self.attempted = None;
            }
        }
        let read = self.title.as_ref().and_then(|title| title.read(scope));
        self.observe(read, now, log)
    }

    fn observe(
        &mut self,
        read: Option<ArchiveRead>,
        now: Instant,
        log: &mut impl Write,
    ) -> io::Result<bool> {
        let Some(read) = read else {
            self.candidate = None;
            self.attempted = None;
            return Ok(false);
        };
        if self.attempted.as_ref() == Some(&read) {
            return Ok(false);
        }
        self.attempted = None;
        if !self
            .candidate
            .as_ref()
            .is_some_and(|(last, _)| *last == read)
        {
            self.candidate = Some((read, now));
            return Ok(false);
        }
        if now.duration_since(self.candidate.as_ref().unwrap().1) < PAUSE_AFTER {
            return Ok(false);
        }
        let root = self.root.clone();
        let source = read.clone();
        self.events = Reads::default();
        self.worker_tid.store(0, Ordering::Release);
        let worker_tid = self.worker_tid.clone();
        self.worker = Some(thread::Builder::new().name("archive-read".into()).spawn(
            move || {
                if let Some(tid) = current_tid() {
                    worker_tid.store(tid, Ordering::Release);
                }
                source.read_outside_scope(&root)
            },
        )?);
        writeln!(
            log,
            "[storage-wait] Title thread blocked in pread64. Matching {} bytes at {} in {} outside the game scope.",
            read.length,
            read.offset,
            read.file.display()
        )?;
        self.attempted = Some(read);
        self.candidate = None;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Boot, Game, Reads, tests::Temp};
    use super::*;
    use std::{fs::File, os::unix::net::UnixDatagram, process::Command, sync::mpsc};

    #[test]
    fn accepts_only_bounded_pread64_on_top_level_archives() {
        let sample = "17 0xa3 0x6ffff8b4b000 0x1000 0x1b3219000 0x0 0x0 0x7ffff0 0x7f99";
        assert_eq!(
            pread_args(sample),
            Some((163, 0x6ffff8b4b000, 4096, 7_300_288_512))
        );
        for invalid in [
            "running",
            "0 0x1 0x2 0x4000 0x0",
            "17 0x1 0x2 0x0 0x0",
            "17 0x1 0x2 0x400001 0x0",
            "17 0x1 0x2 0x4 0xffffffffffffffff",
        ] {
            assert!(pread_args(invalid).is_none());
        }
        assert_eq!(
            archive_name(Path::new("/game/audio.rpf")),
            Some(PathBuf::from("audio.rpf"))
        );
        for invalid in [
            "/games/audio.rpf",
            "/game/sub/audio.rpf",
            "/game/../audio.rpf",
            "/game/title.exe",
            "/game/audio.rpf (deleted)",
            "audio.rpf",
        ] {
            assert!(archive_name(Path::new(invalid)).is_none());
        }
    }

    #[test]
    fn requires_one_continuous_read_and_matches_the_backing_inode_and_range() {
        let dir = Temp::new();
        let path = dir.0.join("audio.rpf");
        fs::write(&path, b"0123456789").unwrap();
        let meta = fs::metadata(&path).unwrap();
        let original = ArchiveRead {
            file: "audio.rpf".into(),
            device: meta.dev(),
            inode: meta.ino(),
            fd: 7,
            buffer: 1234,
            length: 2,
            offset: 2,
        };
        let mut wrong = original.clone();
        wrong.offset = 9;
        assert!(wrong.read_outside_scope(&dir.0).is_err());
        wrong.offset = original.offset;
        wrong.inode += 1;
        assert!(wrong.read_outside_scope(&dir.0).is_err());
        let mut probe = Probe::new(&dir.0);
        let now = Instant::now();
        let mut log = Vec::new();
        assert!(
            !probe
                .observe(Some(original.clone()), now, &mut log)
                .unwrap()
        );
        let mut next = original;
        next.offset = 3;
        assert!(
            !probe
                .observe(Some(next.clone()), now + PAUSE_AFTER, &mut log)
                .unwrap()
        );
        assert!(
            !probe
                .observe(
                    Some(next.clone()),
                    now + PAUSE_AFTER + Duration::from_millis(1),
                    &mut log
                )
                .unwrap()
        );
        assert!(
            probe
                .observe(Some(next.clone()), now + 2 * PAUSE_AFTER, &mut log)
                .unwrap()
        );
        probe.worker.take().unwrap().join().unwrap().unwrap();
        assert!(
            !probe
                .observe(Some(next), now + 3 * PAUSE_AFTER, &mut log)
                .unwrap()
        );
        assert_eq!(fs::read(&path).unwrap(), b"0123456789");
    }

    #[test]
    fn an_external_reader_holds_and_releases_the_game_without_datagrams() {
        let dir = Temp::new();
        let path = dir.0.join("cgroup.freeze");
        fs::write(&path, b"0").unwrap();
        let scope = Freezer {
            group: "/test.scope".into(),
            control: OpenOptions::new().write(true).open(&path).unwrap(),
            requested: None,
        };
        let mut game = Game {
            child: Command::new("sleep").arg("60").spawn().unwrap(),
            freezer: Some(scope),
            finished: false,
        };
        let mut probe = Probe::new(&dir.0);
        let (done, waiting) = mpsc::channel();
        let (started, worker_id) = mpsc::channel();
        let worker_tid = probe.worker_tid.clone();
        probe.worker = Some(thread::spawn(move || {
            let tid = current_tid().unwrap();
            worker_tid.store(tid, Ordering::Release);
            started.send(tid).unwrap();
            waiting.recv().unwrap();
            Ok(())
        }));
        let tid = worker_id.recv().unwrap();
        let mut boot = Boot {
            unit: "test.scope",
            capture: dir.0.join("frametime.csv"),
            reads: Reads::default(),
            probe,
        };
        let (events, socket) = UnixDatagram::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        let mut log = File::create(dir.0.join("log")).unwrap();
        assert!(boot.tick(&mut game, &socket, &mut log).unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"1");
        use super::super::{MAX_WAIT, Wait};
        let before = Instant::now();
        let old = Wait {
            since: before - 2 * MAX_WAIT,
            last_progress: before - MAX_WAIT + Duration::from_secs(1),
        };
        game.freezer.as_mut().unwrap().requested = Some(old);
        events.send(format!("P sample {tid}").as_bytes()).unwrap();
        assert!(boot.tick(&mut game, &socket, &mut log).unwrap());
        assert_eq!(
            game.freezer
                .as_ref()
                .unwrap()
                .requested
                .unwrap()
                .last_progress,
            old.last_progress
        );
        events.send(format!("B sample {tid}").as_bytes()).unwrap();
        events.send(format!("P sample {tid}").as_bytes()).unwrap();
        assert!(boot.tick(&mut game, &socket, &mut log).unwrap());
        assert!(
            game.freezer
                .as_ref()
                .unwrap()
                .requested
                .unwrap()
                .last_progress
                >= before
        );
        assert!(boot.reads.pending.is_empty());
        events.send(format!("E sample {tid}").as_bytes()).unwrap();
        assert!(boot.tick(&mut game, &socket, &mut log).unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"1"); // only the actual worker releases this wait
        done.send(()).unwrap();
        let limit = Instant::now() + Duration::from_secs(2);
        while boot.probe.worker.is_some() {
            assert!(Instant::now() < limit);
            assert!(boot.tick(&mut game, &socket, &mut log).unwrap());
            thread::yield_now();
        }
        assert_eq!(fs::read(&path).unwrap(), b"0");
    }
}
