use std::{
    collections::{BTreeMap, btree_map::Entry},
    fs::{self, File, Metadata},
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
};

// Xbox Series 1.0.2.1, identified in AnyXboxX docs/research/first-boot-1021.md.
pub const TITLE_SHA256: &str = "e95020b2fa4a721db3df59fdecf75621730ac559d8835252f6c3b658d5a08993";
const TITLE: &str = "game_scarlett_master.exe";

pub fn sha256_file(input: File) -> io::Result<String> {
    let output = Command::new("sha256sum").stdin(input).output()?;
    let digest = output
        .stdout
        .split(|byte| byte.is_ascii_whitespace())
        .next();
    if output.status.success()
        && let Some(hex) = digest.filter(|h| h.len() == 64 && h.iter().all(u8::is_ascii_hexdigit))
    {
        return Ok(String::from_utf8_lossy(hex).to_ascii_lowercase());
    }
    Err(io::Error::other("Could not read a full SHA-256 digest"))
}

#[derive(PartialEq)]
struct Revision {
    device: u64,
    inode: u64,
    length: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Revision {
    fn regular(meta: Metadata) -> Option<Self> {
        meta.is_file().then(|| Self {
            device: meta.dev(),
            inode: meta.ino(),
            length: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }

    fn at(path: &Path) -> Option<Self> {
        // The root is already canonical. A different result means a component
        // below it was a symlink, including links to another cached file.
        if fs::canonicalize(path).ok()? != path {
            return None;
        }
        Self::regular(fs::symlink_metadata(path).ok()?)
    }
}

struct Copy {
    path: PathBuf,
    checked: Revision,
}

impl Copy {
    fn verify(path: PathBuf, original: &Path, digest: &str) -> Option<Self> {
        let checked = Revision::at(&path)?;
        let origin = fs::metadata(original).ok()?;
        if !origin.is_file() || origin.len() != checked.length {
            return None;
        }
        let file = File::open(&path).ok()?;
        if Revision::regular(file.metadata().ok()?)? != checked
            || !sha256_file(file).ok()?.eq_ignore_ascii_case(digest)
            || Revision::at(&path)? != checked
        {
            return None;
        }
        Some(Self { path, checked })
    }

    fn current(&self) -> Option<&Path> {
        (Revision::at(&self.path)? == self.checked).then_some(&self.path)
    }
}

// Keep duplicate names in the table as invalid entries. A later line must
// never re-enable an ambiguous path, even on a case-insensitive game drive.
fn manifest_entries(text: &str) -> BTreeMap<String, Option<(&Path, &str)>> {
    let mut entries = BTreeMap::new();
    for line in text.lines() {
        let Some((digest, value)) = line.split_once(' ') else {
            continue;
        };
        let Some(name) = value
            .strip_prefix([' ', '*'])
            .and_then(|name| name.strip_prefix("Game/"))
        else {
            continue;
        };
        if name.contains(['\\', ':'])
            || name.chars().any(char::is_control)
            || name.split('/').any(|part| matches!(part, "" | "." | ".."))
        {
            continue;
        }
        match entries.entry(name.to_ascii_lowercase()) {
            Entry::Occupied(mut duplicate) => {
                duplicate.insert(None);
            }
            Entry::Vacant(entry) => {
                let valid = digest.len() == 64
                    && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                    && (!name.eq_ignore_ascii_case(TITLE)
                        || digest.eq_ignore_ascii_case(TITLE_SHA256));
                entry.insert(valid.then_some((Path::new(name), digest)));
            }
        }
    }
    entries
}

#[derive(Default)]
pub struct LocalFiles {
    files: BTreeMap<PathBuf, Copy>,
}

impl LocalFiles {
    /// Verify selected private copies once for this launcher invocation.
    pub fn load(
        cache_root: Option<&Path>,
        game_root: &Path,
        include: impl Fn(&Path) -> bool,
    ) -> Self {
        let mut result = Self::default();
        let Some(root) = cache_root.and_then(|dir| dir.canonicalize().ok()) else {
            return result;
        };
        let manifest = root.join("SHA256SUMS");
        // Avoid interpreting an archive accidentally placed at the manifest
        // path as text. The file list for this game fits in a few kilobytes.
        if Revision::at(&manifest).is_none_or(|revision| revision.length > 16 << 20) {
            return result;
        }
        let Ok(text) = fs::read_to_string(manifest) else {
            return result;
        };
        let game = root.join("Game");
        for (relative, digest) in manifest_entries(&text).into_values().flatten() {
            if !include(relative) {
                continue;
            }
            let copy = Copy::verify(game.join(relative), &game_root.join(relative), digest);
            if let Some(copy) = copy {
                result.files.insert(relative.to_owned(), copy);
            } else {
                eprintln!(
                    "Using original game file for {} (local copy could not be verified).",
                    relative.display()
                );
            }
        }
        result
    }

    pub fn get(&self, relative: impl AsRef<Path>) -> Option<&Path> {
        self.files.get(relative.as_ref())?.current()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Path, &Path)> {
        self.files
            .iter()
            .filter_map(|(name, copy)| Some((name.as_path(), copy.current()?)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::symlink,
        sync::atomic::{AtomicU64, Ordering},
    };

    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        root: PathBuf,
        origin: PathBuf,
        cache: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "gta-local-files-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            let origin = root.join("origin");
            let cache = root.join("cache");
            fs::create_dir(&origin).unwrap();
            fs::create_dir_all(cache.join("Game")).unwrap();
            Self {
                root,
                origin,
                cache,
            }
        }

        fn pair(&self, name: &str, local: &[u8], source: &[u8]) {
            for (path, data) in [
                (self.cache.join("Game").join(name), local),
                (self.origin.join(name), source),
            ] {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, data).unwrap();
            }
        }

        fn write_manifest(&self, names: &[&str]) {
            let text = names
                .iter()
                .map(|name| format!("{ABC}  {name}\n"))
                .collect::<String>();
            fs::write(self.cache.join("SHA256SUMS"), text).unwrap();
        }

        fn load(&self, only: Option<&Path>) -> LocalFiles {
            LocalFiles::load(Some(&self.cache), &self.origin, |name| {
                only.is_none_or(|wanted| name == wanted)
            })
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.root).unwrap();
        }
    }

    #[test]
    fn selects_individually_by_size_checksum_and_published_executable() {
        let f = Fixture::new();
        f.pair("nested/map.rpf", b"abc", b"abc");
        f.pair("shaders.rpf", b"abc", b"abc");
        f.pair("wrong-size.rpf", b"abc", b"longer");
        f.pair("corrupt.rpf", b"abd", b"abc");
        f.pair(TITLE, b"abc", b"abc");
        f.write_manifest(&[
            "Game/nested/map.rpf",
            "Game/shaders.rpf",
            "Game/wrong-size.rpf",
            "Game/corrupt.rpf",
            "Game/game_scarlett_master.exe",
            "Game/missing.rpf",
        ]);
        let files = f.load(None);
        assert_eq!(
            files.iter().map(|(name, _)| name).collect::<Vec<_>>(),
            [Path::new("nested/map.rpf"), Path::new("shaders.rpf")]
        );
        assert_eq!(
            files.get("shaders.rpf"),
            Some(f.cache.join("Game/shaders.rpf").as_path())
        );
        let only = f.load(Some(Path::new("shaders.rpf")));
        assert_eq!(only.iter().count(), 1);
        assert!(only.get("nested/map.rpf").is_none());
        assert!(
            LocalFiles::load(None, &f.origin, |_| true)
                .get(TITLE)
                .is_none()
        );
    }

    #[test]
    fn rejects_ambiguous_paths_nonregular_files_and_links() {
        let f = Fixture::new();
        for name in ["ok", "ambiguous", "nested/file", "linked", "outside"] {
            f.pair(name, b"abc", b"abc");
        }
        fs::remove_file(f.cache.join("Game/linked")).unwrap();
        symlink(f.cache.join("Game/ok"), f.cache.join("Game/linked")).unwrap();
        symlink(&f.origin, f.cache.join("Game/escape")).unwrap();
        fs::create_dir_all(f.origin.join("escape")).unwrap();
        fs::write(f.origin.join("escape/outside"), b"abc").unwrap();
        fs::create_dir(f.cache.join("Game/directory")).unwrap();
        fs::write(f.origin.join("directory"), b"abc").unwrap();
        f.write_manifest(&[
            "Game/ok",
            "Game/ambiguous",
            "Game/AMBIGUOUS",
            "Game/ambiguous",
            "Game/linked",
            "Game/escape/outside",
            "Game/directory",
            "Game/nested/./file",
            "Game/nested//file",
            "Game/../escape",
            "Game/nested/../ok",
            "/Game/ok",
            "Game/ok/",
            "Game/\\evil",
            "Game/C:/evil",
        ]);
        let files = f.load(None);
        assert_eq!(
            files.iter().map(|(name, _)| name).collect::<Vec<_>>(),
            [Path::new("ok")]
        );
        fs::remove_file(f.cache.join("SHA256SUMS")).unwrap();
        symlink(f.origin.join("outside"), f.cache.join("SHA256SUMS")).unwrap();
        assert_eq!(f.load(None).iter().count(), 0);
    }

    #[test]
    fn detects_a_replaced_copy_and_invalid_manifest_rows() {
        let f = Fixture::new();
        f.pair("first", b"abc", b"abc");
        f.pair("second", b"abc", b"abc");
        fs::write(
            f.cache.join("SHA256SUMS"),
            format!(
                "broken  Game/first\n{ABC}  Game/first\n{} *Game/second\n",
                ABC.to_uppercase()
            ),
        )
        .unwrap();
        let files = f.load(None);
        assert!(files.get("first").is_none());
        assert!(files.get("second").is_some());
        let second = f.cache.join("Game/second");
        fs::write(f.cache.join("replacement"), b"xyz").unwrap();
        fs::rename(f.cache.join("replacement"), second).unwrap();
        assert!(files.get("second").is_none());
        assert_eq!(files.iter().count(), 0);
    }
}
