use std::collections::BTreeSet;
use std::env;
use std::fs::File;
use std::io::{self, BufRead, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::ExitCode;
use std::thread;

const ALIGN: usize = 4096;
const MARKER: &[u8] = b"9FPR";
const BLOCK: usize = 1 << 20;

fn inspect(bytes: &[u8], start: u64) -> Vec<u64> {
    let padding = (ALIGN - (start % ALIGN as u64) as usize) % ALIGN;
    let mut positions = Vec::new();
    for i in (padding..bytes.len()).step_by(ALIGN) {
        if bytes[i..].starts_with(MARKER) {
            positions.push(start + i as u64);
        }
    }
    positions
}

fn scan(start: u64) -> io::Result<()> {
    let mut bytes = Vec::new();
    io::stdin()
        .take((4 * BLOCK + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 4 * BLOCK || start.checked_add(bytes.len() as u64).is_none() {
        return Err(io::Error::other("read slice exceeds limits"));
    }
    for offset in inspect(&bytes, start) {
        println!("{offset}");
    }
    Ok(())
}

fn warm(path: &Path) -> io::Result<()> {
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    let mut blocks = BTreeSet::new();
    for line in io::stdin().lock().lines() {
        let offset: u64 = line?.parse().map_err(io::Error::other)?;
        if offset >= size {
            return Err(io::Error::other("header offset outside the archive"));
        }
        blocks.insert(offset / BLOCK as u64 * BLOCK as u64);
    }
    unsafe extern "C" {
        fn posix_fadvise(fd: i32, offset: i64, len: i64, advice: i32) -> i32;
    }
    // SAFETY: This Linux file descriptor stays live until both workers exit.
    // POSIX_FADV_RANDOM (1) stops the kernel reading beyond each requested block.
    unsafe { posix_fadvise(file.as_raw_fd(), 0, 0, 1) };
    let blocks: Vec<_> = blocks.into_iter().collect();
    let read = |lane: usize| -> io::Result<()> {
        let mut bytes = vec![0; BLOCK];
        for &offset in blocks.iter().skip(lane).step_by(2) {
            let count = (size - offset).min(BLOCK as u64) as usize;
            file.read_exact_at(&mut bytes[..count], offset)?;
        }
        Ok(())
    };
    thread::scope(|scope| {
        let second = scope.spawn(|| read(1));
        read(0)?;
        second
            .join()
            .map_err(|_| io::Error::other("warm worker failed"))?
    })
}

fn run() -> io::Result<()> {
    let mut args = env::args_os().skip(1);
    match (args.next(), args.next(), args.next()) {
        (Some(mode), Some(path), None) if mode == "warm" => warm(Path::new(&path)),
        (Some(offset), None, None) => {
            let start = offset
                .to_str()
                .and_then(|n| n.parse().ok())
                .ok_or_else(|| io::Error::other("expected a numeric file offset"))?;
            scan(start)
        }
        _ => Err(io::Error::other(
            "usage: rpf-headers FILE_OFFSET < VERIFIED_SLICE, or rpf-headers warm FILE < OFFSETS",
        )),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_only_complete_markers_aligned_in_the_whole_file() {
        let mut bytes = vec![0; 9000];
        bytes[2..6].copy_from_slice(MARKER);
        bytes[4093..4097].copy_from_slice(MARKER);
        bytes[8189..8193].copy_from_slice(MARKER);
        assert_eq!(inspect(&bytes, 3), [4096, 8192]);
        assert!(inspect(&bytes[..4096], 3).is_empty());
    }
}
