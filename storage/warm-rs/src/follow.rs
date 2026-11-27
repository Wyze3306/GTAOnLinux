use crate::{http, trace::Rows};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Seek, SeekFrom},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

#[derive(serde::Deserialize)]
struct Manifest {
    files: Vec<(u32, String, u64)>,
    piece_length: Option<u64>,
    #[serde(default)]
    managed_lookahead_files: Vec<u32>,
}

type Key = (u32, u64);
struct Job {
    key: Key,
    offset: u64,
    name: String,
    size: u64,
}

#[derive(Default)]
struct Queue {
    pending: VecDeque<Job>,
    known: HashSet<Key>, // Includes work still on the queue or in flight.
    completed: VecDeque<Key>,
}

impl Queue {
    fn enqueue(&mut self, job: Job) -> bool {
        if !self.known.insert(job.key) {
            return false;
        }
        if self.pending.len() == 8 {
            let oldest = self.pending.pop_front().unwrap();
            self.known.remove(&oldest.key);
        }
        self.pending.push_back(job);
        true
    }

    fn finish(&mut self, key: Key, success: bool) {
        if success {
            self.completed.push_back(key);
            if self.completed.len() > 4096 {
                self.known.remove(&self.completed.pop_front().unwrap());
            }
        } else {
            self.known.remove(&key);
        }
    }
}

type Shared = (Mutex<Queue>, Condvar);

fn worker(socket: PathBuf, shared: Arc<Shared>) {
    loop {
        let job = {
            let queue = shared.0.lock().unwrap();
            shared
                .1
                .wait_while(queue, |q| q.pending.is_empty())
                .unwrap()
                .pending
                .pop_front()
                .unwrap()
        };
        let start = Instant::now();
        let result = http::get(
            &socket,
            &format!("/file/{}", job.key.0),
            206,
            Some((job.offset, job.size)),
            1,
        );
        shared.0.lock().unwrap().finish(job.key, result.is_ok());
        match result {
            Err(e) => eprintln!("{} {} deferred: {e}", job.name, job.offset),
            Ok(_) if start.elapsed().as_secs() >= 1 => println!(
                "{} {} ready in {:.2} s",
                job.name,
                job.offset,
                start.elapsed().as_secs_f64()
            ),
            _ => {}
        }
    }
}

fn open_trace(path: &Path) -> io::Result<File> {
    match File::open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(path),
        other => other,
    }
}

pub fn run(socket: &Path, path: &Path, fallback: Option<u64>) -> io::Result<()> {
    let manifest: Manifest =
        serde_json::from_slice(&http::get(socket, "/manifest", 200, None, 16 << 20)?)?;
    let length = manifest
        .piece_length
        .filter(|&n| n > 0)
        .or(fallback)
        .ok_or_else(|| io::Error::other("A positive torrent piece length is required"))?;
    let files: HashMap<_, _> = manifest
        .files
        .into_iter()
        .filter(|(index, _, _)| !manifest.managed_lookahead_files.contains(index))
        .map(|(index, name, size)| (name, (index, size)))
        .collect();
    let mut reader = BufReader::new(open_trace(path)?);
    let mut position = reader.seek(SeekFrom::End(0))?;
    let mut metadata = reader.get_ref().metadata()?;
    let mut rows = Rows::default();
    let shared = Arc::new((Mutex::new(Queue::default()), Condvar::new()));
    for _ in 0..2 {
        let queue = Arc::clone(&shared);
        let socket = socket.to_owned();
        thread::spawn(move || worker(socket, queue));
    }
    loop {
        position += rows.drain(&mut reader, false, |row| {
            let (tid, name, off) = (row.tid, row.name, row.offset);
            let Some(&(index, size)) = files.get(&name) else {
                return;
            };
            if !Path::new(&name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("rpf"))
            {
                return;
            }
            let Some(offset) = off.checked_add(length).filter(|&n| n < size) else {
                return;
            };
            let Ok(comm) = fs::read_to_string(format!("/proc/{tid}/comm")) else {
                return;
            };
            if comm.starts_with("python")
                || comm.starts_with("gta-storage-war")
                || comm.trim_end() == "rpf-headers"
            {
                return;
            }
            // One full piece from the actual read also advances a physically unaligned file.
            let job = Job {
                key: (index, offset / length),
                offset,
                name,
                size,
            };
            if shared.0.lock().unwrap().enqueue(job) {
                shared.1.notify_one();
            }
        })?;
        thread::sleep(Duration::from_millis(150));
        match fs::metadata(path) {
            Ok(current)
                if current.ino() != metadata.ino()
                    || current.dev() != metadata.dev()
                    || current.len() < position =>
            {
                reader = BufReader::new(open_trace(path)?);
                metadata = reader.get_ref().metadata()?;
                position = 0;
                rows = Rows::default();
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(offset: u64) -> Job {
        Job {
            key: (3, offset),
            offset,
            name: "packs.rpf".into(),
            size: 10000,
        }
    }

    #[test]
    fn queue_keeps_inflight_deduplicates_and_retries_failed_reads() {
        let mut queue = Queue::default();
        queue.enqueue(job(0));
        let active = queue.pending.pop_front().unwrap();
        for n in 1..=9 {
            queue.enqueue(job(n));
        }
        assert_eq!(queue.pending.len(), 8);
        assert_eq!(queue.pending.front().unwrap().key, (3, 2));
        assert!(!queue.enqueue(job(0)));
        queue.finish(active.key, false);
        assert!(queue.enqueue(job(0)));
        assert!(!queue.enqueue(job(0)));
        let j = queue.pending.pop_front().unwrap();
        queue.finish(j.key, true);
        assert!(!queue.enqueue(job(j.offset)));
    }
}
