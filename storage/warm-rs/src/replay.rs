use crate::trace::{BLOCK, Rows};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    io::{self, BufReader, Read},
    os::{
        fd::AsRawFd,
        unix::fs::{FileExt, MetadataExt},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    thread,
    time::Instant,
};

const HOT: [&str; 9] = [
    "packs.rpf",
    "movies.rpf",
    "anim.rpf",
    "data.rpf",
    "levels.rpf",
    "navmeshes.rpf",
    "appdata0.rpf",
    "common.rpf",
    "shaders.rpf",
];
const REMEMBER: usize = 2048;
type Block = (PathBuf, u64);

fn files(root: &Path, dir: &Path, all: &mut HashMap<PathBuf, u64>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let path = entry.path();
        if kind.is_dir() {
            files(root, &path, all)?;
        } else if kind.is_file() {
            all.insert(
                path.strip_prefix(root).unwrap().to_owned(),
                entry.metadata()?.len(),
            );
        }
    }
    Ok(())
}

fn plan(root: &Path, trace: Option<&Path>) -> io::Result<Vec<Block>> {
    let mut all = HashMap::new();
    files(root, root, &mut all)?;
    let mut order = BTreeMap::new();
    let mut times = HashMap::new();
    let mut sequence = 0u64;
    if let Some(path) = trace {
        match File::open(path) {
            Ok(input) => {
                let size = input.metadata()?.len();
                let mut reader = BufReader::new(input.take(size));
                Rows::default().drain(&mut reader, true, |row| {
                    let block = row.block;
                    let key = (PathBuf::from(row.name), block);
                    if all.get(&key.0).is_none_or(|size| block >= *size) {
                        return;
                    }
                    if let Some(old) = times.insert(key.clone(), sequence) {
                        order.remove(&old);
                    }
                    order.insert(sequence, key);
                    sequence += 1;
                    if order.len() > REMEMBER
                        && let Some((_, oldest)) = order.pop_first()
                    {
                        times.remove(&oldest);
                    }
                })?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    let mut headers: Vec<_> = all
        .keys()
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("rpf"))
        })
        .cloned()
        .collect();
    headers.sort_unstable();
    let hot = HOT
        .into_iter()
        .map(PathBuf::from)
        .filter(|path| all.contains_key(path))
        .map(|p| (p, 0));
    let mut scheduled = HashSet::new();
    Ok(hot
        .chain(order.into_values())
        .chain(headers.into_iter().map(|p| (p, 0)))
        .filter(|key| scheduled.insert(key.clone()))
        .collect())
}

pub fn run(root: &Path, trace: Option<&Path>) -> io::Result<()> {
    let root = root.canonicalize()?;
    let meta = root.metadata()?;
    if !meta.is_dir()
        || root
            .parent()
            .is_some_and(|p| p.metadata().is_ok_and(|m| m.dev() == meta.dev()))
    {
        return Err(io::Error::other("Expected a mounted filesystem"));
    }
    let jobs = plan(&root, trace)?;
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| {
                let mut buf = vec![0; BLOCK as usize];
                while let Some((name, offset)) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let now = Instant::now();
                    let read = (|| -> io::Result<usize> {
                        let f = File::open(root.join(name))?;
                        // Keep the kernel from turning a sparse replay into a sequential FUSE scan.
                        let result = unsafe {
                            libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_RANDOM)
                        };
                        if result != 0 {
                            return Err(io::Error::from_raw_os_error(result));
                        }
                        let goal = f.metadata()?.len().saturating_sub(*offset).min(BLOCK) as usize;
                        f.read_exact_at(&mut buf[..goal], *offset)?;
                        Ok(goal)
                    })();
                    match read {
                        Ok(n) => println!(
                            "{} {offset} {n} bytes {:.2} s",
                            name.display(),
                            now.elapsed().as_secs_f64()
                        ),
                        Err(e) => {
                            eprintln!("{} {offset}: {e}", name.display());
                            failed.store(true, Ordering::Relaxed);
                        }
                    }
                }
            });
        }
    });
    if failed.load(Ordering::Relaxed) {
        Err(io::Error::other("Some warm reads failed"))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufWriter, Write};

    #[test]
    fn keeps_recent_demand_between_hot_and_remaining_headers() {
        let root = crate::tests::scratch("replay");
        let blocks = REMEMBER as u64 + 2;
        let data = PathBuf::from("data.bin");
        File::create(root.join(&data))
            .unwrap()
            .set_len(blocks * BLOCK)
            .unwrap();
        for name in ["packs.rpf", "z.rpf"] {
            fs::write(root.join(name), [0]).unwrap();
        }
        let trace = root.join("reads.jsonl");
        let mut f = BufWriter::new(File::create(&trace).unwrap());
        for n in (0..blocks).chain([3]) {
            let off = n * BLOCK;
            writeln!(f, r#"[1,42,"data.bin",{off},{off},1]"#).unwrap();
        }
        f.flush().unwrap();
        let jobs = plan(&root, Some(&trace)).unwrap();
        assert_eq!(jobs.len(), REMEMBER + 2);
        assert_eq!(jobs[0], (PathBuf::from("packs.rpf"), 0));
        assert_eq!(jobs[1], (data.clone(), 2 * BLOCK));
        assert_eq!(jobs[jobs.len() - 2], (data, 3 * BLOCK));
        assert_eq!(jobs[jobs.len() - 1], (PathBuf::from("z.rpf"), 0));
        fs::remove_dir_all(root).unwrap();
    }
}
