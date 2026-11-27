#[path = "../../storage/warm-rs/src/block.rs"]
mod block;

use std::collections::BTreeSet;
use std::env;
use std::io::{self, BufRead, Read};
use std::path::Path;
use std::process::ExitCode;
use std::thread;

const ALIGN: usize = 4096;
const MARKER: &[u8] = b"9FPR";
const BLOCK: usize = block::SIZE;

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
    // Linux x86 and ARM use different flags for O_DIRECT. Other hosts keep
    // the buffered file reader; scanning stdin is independent of this choice.
    let direct = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86" | "x86_64" | "riscv64" | "loongarch64" | "s390x") => 0x4000,
        ("linux", "arm" | "aarch64") => 0x10000,
        _ => 0,
    };
    let file = block::WarmFile::open(path, direct)?;
    let mut blocks = BTreeSet::new();
    for line in io::stdin().lock().lines() {
        let offset: u64 = line?.parse().map_err(io::Error::other)?;
        if offset >= file.size {
            return Err(io::Error::other("header offset outside the archive"));
        }
        blocks.insert(offset / BLOCK as u64 * BLOCK as u64);
    }
    let blocks: Vec<_> = blocks.into_iter().collect();
    let read = |lane: usize| -> io::Result<()> {
        let mut bytes = block::Buffer::new();
        for &offset in blocks.iter().skip(lane).step_by(2) {
            file.read(&mut bytes, offset)?;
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
