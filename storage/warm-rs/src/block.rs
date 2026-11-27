use std::{
    fs::{File, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{FileExt, OpenOptionsExt},
    },
    path::Path,
    sync::OnceLock,
};

pub const SIZE: usize = 1 << 20;
const ALIGN: usize = 4096;

pub struct Buffer(Vec<u8>);

impl Buffer {
    pub fn new() -> Self {
        Self(vec![0; SIZE + ALIGN - 1])
    }

    fn bytes(&mut self) -> &mut [u8] {
        let start = self.0.as_ptr().align_offset(ALIGN);
        &mut self.0[start..start + SIZE]
    }
}

fn unsupported(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
    )
}

fn random_access(file: File) -> io::Result<File> {
    unsafe extern "C" {
        #[cfg_attr(
            all(target_env = "gnu", target_pointer_width = "32"),
            link_name = "posix_fadvise64"
        )]
        fn posix_fadvise(fd: i32, offset: i64, len: i64, advice: i32) -> i32;
    }
    // SAFETY: the live descriptor is borrowed, and both range arguments are zero.
    let result = unsafe { posix_fadvise(file.as_raw_fd(), 0, 0, 1) }; // POSIX_FADV_RANDOM
    if result != 0 && !unsupported(&io::Error::from_raw_os_error(result)) {
        return Err(io::Error::from_raw_os_error(result));
    }
    Ok(file)
}

pub struct WarmFile {
    file: File,
    direct: bool,
    backup: OnceLock<File>,
    pub size: u64,
}

impl WarmFile {
    pub fn open(path: &Path, direct_flag: i32) -> io::Result<Self> {
        let open = OpenOptions::new()
            .read(true)
            .custom_flags(direct_flag)
            .open(path);
        Self::from_open(path, open, direct_flag != 0)
    }

    fn from_open(path: &Path, open: io::Result<File>, direct: bool) -> io::Result<Self> {
        let (file, direct) = match open {
            Ok(file) if direct => (file, true),
            Ok(file) => (random_access(file)?, false),
            Err(e) if unsupported(&e) => (random_access(File::open(path)?)?, false),
            Err(e) => return Err(e),
        };
        let size = file.metadata()?.len();
        Ok(Self {
            file,
            direct,
            backup: OnceLock::new(),
            size,
        })
    }

    /// Warm the 1 MiB block containing this byte. The last direct request still
    /// has an aligned size, and the kernel returns the bytes preceding EOF.
    pub fn read(&self, buffer: &mut Buffer, offset: u64) -> io::Result<usize> {
        let start = offset / SIZE as u64 * SIZE as u64;
        let need = self.size.saturating_sub(start).min(SIZE as u64) as usize;
        if need == 0 {
            return Ok(0);
        }
        let data = buffer.bytes();
        if self.direct && self.backup.get().is_none() {
            let end = need.next_multiple_of(ALIGN);
            let mut done = 0;
            while done < need {
                match self.file.read_at(&mut data[done..end], start + done as u64) {
                    Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Ok(n) => {
                        done += n;
                        if done >= need {
                            return Ok(need);
                        }
                        if !done.is_multiple_of(ALIGN) {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if unsupported(&e) => break,
                    Err(e) => return Err(e),
                }
            }
            // Some filesystems accept O_DIRECT at open but reject the actual read.
            // Reopen the same inode even if the pathname has since changed.
            let path = format!("/proc/self/fd/{}", self.file.as_raw_fd());
            let file = random_access(File::open(path)?)?;
            self.backup.get_or_init(|| file);
        }
        let file = self.backup.get().unwrap_or(&self.file);
        file.read_exact_at(&mut data[..need], start)?;
        Ok(need)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn reads_unaligned_header_positions_and_a_short_last_block() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("gta-block-{}-{stamp}", std::process::id()));
        let fixture = File::create_new(&path).unwrap();
        fixture.set_len(SIZE as u64 + 37).unwrap();
        fixture.write_all_at(b"first", 0).unwrap();
        fixture.write_all_at(b"tail", SIZE as u64 + 33).unwrap();
        let mut scratch = Buffer::new();
        assert_eq!(scratch.bytes().as_ptr().align_offset(ALIGN), 0);

        // The direct path may return a short final read. Repeat the same
        // requests after an unsupported O_DIRECT open to cover buffered fallback.
        let fallback =
            WarmFile::from_open(&path, Err(io::ErrorKind::InvalidInput.into()), true).unwrap();
        assert!(!fallback.direct);
        let check = |file: &WarmFile, scratch: &mut Buffer| {
            assert_eq!(file.read(scratch, 17).unwrap(), SIZE);
            assert_eq!(&scratch.bytes()[..5], b"first");
            assert_eq!(file.read(scratch, SIZE as u64 + 35).unwrap(), 37);
            assert_eq!(&scratch.bytes()[33..37], b"tail");
            assert_eq!(file.read(scratch, 2 * SIZE as u64).unwrap(), 0);
        };
        check(&fallback, &mut scratch);
        #[cfg(all(target_os = "linux", any(target_arch = "x86", target_arch = "x86_64")))]
        check(&WarmFile::open(&path, 0x4000).unwrap(), &mut scratch);
        std::fs::remove_file(path).unwrap();
    }
}
