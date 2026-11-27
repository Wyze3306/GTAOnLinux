//! Initialize a fresh portable Proton prefix using the runner's own Windows files.

use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

fn private_directory(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)
}

fn link_destination(source: &Path, template: &Path, runner: &Path) -> io::Result<PathBuf> {
    let target = fs::read_link(source)?;
    if source == template.join("dosdevices/z:") && target == Path::new("/") {
        return Ok(target);
    }
    let parent = source.parent().expect("a template entry has a parent");
    let mut absolute = PathBuf::new();
    for part in parent.join(&target).components() {
        match part {
            Component::ParentDir => {
                absolute.pop();
            }
            Component::CurDir => {}
            _ => absolute.push(part),
        }
    }
    if absolute.starts_with(template) {
        let common = parent
            .ancestors()
            .find(|p| absolute.starts_with(p))
            .unwrap();
        let mut relative = PathBuf::new();
        for _ in parent.strip_prefix(common).unwrap().components() {
            relative.push("..");
        }
        relative.push(absolute.strip_prefix(common).unwrap());
        return Ok(if relative.as_os_str().is_empty() {
            ".".into()
        } else {
            relative
        });
    }
    if let Ok(tail) = absolute.strip_prefix(runner) {
        return Ok(Path::new("/wine").join(tail));
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "Proton template link {} points outside the runner",
            source.display()
        ),
    ))
}

fn copy_directory(source: &Path, dest: &Path, template: &Path, runner: &Path) -> io::Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let src = entry.path();
        let dst = dest.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            symlink(link_destination(&src, template, runner)?, dst)?;
        } else if kind.is_dir() {
            private_directory(&dst)?;
            copy_directory(&src, &dst, template, runner)?;
        } else if kind.is_file() {
            fs::copy(&src, &dst)?;
            fs::set_permissions(dst, fs::Permissions::from_mode(0o600))?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Unsupported Proton template entry {}", src.display()),
            ));
        }
    }
    Ok(())
}

/// The caller holds the session lock. Leave populated prefixes to Wine to migrate.
pub(crate) fn prepare(state: &Path, wine_root: Option<&Path>) -> io::Result<()> {
    let prefix = state.join("prefix");
    match fs::symlink_metadata(&prefix) {
        Ok(meta) if meta.is_symlink() && prefix.is_dir() => return Ok(()),
        Ok(_) if fs::read_dir(&prefix)?.next().transpose()?.is_some() => return Ok(()),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let Some(root) = wine_root else {
        return fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(prefix);
    };
    let runner = root.canonicalize()?;
    let template = runner.join("share/default_pfx");
    if !template.try_exists()? {
        return fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(prefix);
    }
    if !template.join("system.reg").is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Missing Proton template system.reg",
        ));
    }
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let stage = state.join(format!(".prefix-{}-{nonce}", std::process::id()));
    private_directory(&stage)?;
    let result = (|| {
        copy_directory(&template, &stage, &template, &runner)?;
        let devices = stage.join("dosdevices");
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&devices)?;
        for (name, target) in [("c:", "../drive_c"), ("z:", "/")] {
            let link = devices.join(name);
            match fs::symlink_metadata(&link) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => symlink(target, link)?,
                Err(e) => return Err(e),
            }
        }
        fs::rename(&stage, &prefix)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(stage);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relocates_the_runner_and_preserves_existing_user_data() {
        let scratch = std::env::temp_dir().join(format!("gtaprefix-{}", std::process::id()));
        private_directory(&scratch).unwrap();
        let runner = scratch.join("runner");
        let template = runner.join("share/default_pfx");
        let system = template.join("drive_c/windows/system32");
        fs::create_dir_all(&system).unwrap();
        fs::create_dir(runner.join("lib")).unwrap();
        fs::write(runner.join("lib/test.dll"), b"fixture").unwrap();
        fs::write(template.join("system.reg"), b"registry").unwrap();
        symlink("../../../../../lib/test.dll", system.join("test.dll")).unwrap();
        symlink("system32", system.parent().unwrap().join("alias")).unwrap();
        let state = scratch.join("state");
        fs::create_dir(&state).unwrap();
        let prefix = state.join("prefix");
        fs::create_dir(&prefix).unwrap();
        symlink("/unavailable", system.join("external")).unwrap();
        assert!(prepare(&state, Some(&runner)).is_err());
        assert_eq!(fs::read_dir(&prefix).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&state).unwrap().count(), 1);
        fs::remove_file(system.join("external")).unwrap();
        prepare(&state, Some(&runner)).unwrap();
        for (name, expected) in [
            ("drive_c/windows/system32/test.dll", "/wine/lib/test.dll"),
            ("drive_c/windows/alias", "system32"),
            ("dosdevices/c:", "../drive_c"),
            ("dosdevices/z:", "/"),
        ] {
            assert_eq!(
                fs::read_link(prefix.join(name)).unwrap(),
                Path::new(expected)
            );
        }
        fs::write(prefix.join("system.reg"), b"saved changes").unwrap();
        prepare(&state, Some(&runner)).unwrap();
        assert_eq!(
            fs::read(prefix.join("system.reg")).unwrap(),
            b"saved changes"
        );
        fs::remove_dir_all(scratch).unwrap();
    }
}
