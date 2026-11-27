use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use tempfile::NamedTempFile;

/// Publish a complete file in its destination directory without replacing another writer.
pub fn publish(path: &Path, bytes: &[u8]) -> Result<bool> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let mut stage = NamedTempFile::new_in(parent)?;
    stage.write_all(bytes)?;
    match stage.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
            ensure!(
                fs::read(path)? == bytes,
                "existing file differs at {}",
                path.display()
            );
            Ok(false)
        }
        Err(error) => Err(error.error).with_context(|| format!("publishing {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    #[test]
    fn concurrent_writers_publish_once_and_preserve_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shard/entry");
        let start = Arc::new(Barrier::new(4));
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        publish(&path, b"complete output").unwrap()
                    })
                })
                .collect();
            let published = workers
                .into_iter()
                .map(|w| w.join().unwrap())
                .filter(|&yes| yes)
                .count();
            assert_eq!(published, 1);
        });
        assert!(publish(&path, b"different output").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"complete output");
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }
}
