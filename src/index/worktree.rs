//! Open working-tree files without following Git symlinks. Git represents a
//! symlink as its target string, not the contents of the target file.

use std::fs::File;
use std::path::{Component, Path, PathBuf};

pub(crate) struct WorktreeRoot {
    root: PathBuf,
    #[cfg(unix)]
    directory: rustix::fd::OwnedFd,
}

impl WorktreeRoot {
    pub(crate) fn new(root: &Path) -> Option<Self> {
        Self::from_canonical(root.canonicalize().ok()?)
    }

    /// Pin an already-authorized canonical scope without following a later
    /// symlink substitution of that scope.
    pub(crate) fn new_canonical(root: &Path) -> Option<Self> {
        let canonical = root.canonicalize().ok()?;
        if canonical != root {
            return None;
        }
        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags, open, openat};
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let origin = open("/", flags, Mode::empty()).ok()?;
            let relative = canonical.strip_prefix("/").ok()?;
            if relative.as_os_str().is_empty() {
                return Some(Self {
                    root: canonical,
                    directory: origin,
                });
            }
            #[cfg(any(target_os = "linux", target_os = "android"))]
            {
                use rustix::fs::{ResolveFlags, openat2};
                use rustix::io::Errno;
                match openat2(
                    &origin,
                    relative,
                    flags,
                    Mode::empty(),
                    ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
                ) {
                    Ok(directory) => {
                        return Some(Self {
                            root: canonical,
                            directory,
                        });
                    }
                    Err(Errno::NOSYS | Errno::INVAL | Errno::PERM) => {}
                    Err(_) => return None,
                }
            }
            let mut directory = origin;
            for part in relative.components() {
                let Component::Normal(name) = part else {
                    return None;
                };
                directory = openat(&directory, name, flags, Mode::empty()).ok()?;
            }
            Some(Self {
                root: canonical,
                directory,
            })
        }
        #[cfg(not(unix))]
        Self::from_canonical(canonical)
    }

    fn from_canonical(root: PathBuf) -> Option<Self> {
        if !root.is_dir() {
            return None;
        }
        #[cfg(unix)]
        let directory = {
            use rustix::fs::{Mode, OFlags, open};
            open(
                &root,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .ok()?
        };
        Some(Self {
            root,
            #[cfg(unix)]
            directory,
        })
    }

    pub(crate) fn open(&self, relative: &Path) -> Option<File> {
        let file = self.open_for_verified_read(relative)?;
        file.metadata().ok()?.is_file().then_some(file)
    }

    /// For callers that immediately validate regular-file metadata on the
    /// opened handle (before reading any bytes). Avoid issuing the same
    /// metadata syscall twice. Path confinement is identical to `open`.
    pub(crate) fn open_for_verified_read(&self, relative: &Path) -> Option<File> {
        // Git output must describe a real relative path beneath this scope.
        // In particular, an absolute path must not override Path::join.
        if relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
        {
            return None;
        }
        self.open_relative(relative)
    }

    #[cfg(unix)]
    fn open_relative(&self, relative: &Path) -> Option<File> {
        use rustix::fs::{Mode, OFlags, openat};
        // NONBLOCK prevents a replacement FIFO from blocking the server before
        // the handle is checked to be a regular file.
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;

        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            use rustix::fs::{ResolveFlags, openat2};
            use rustix::io::Errno;
            // The kernel enforces the boundary and catches component rename
            // races in one traversal. Older/filtered kernels need the fallback.
            match openat2(
                &self.directory,
                relative,
                flags,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
            ) {
                Ok(fd) => return Some(fd.into()),
                Err(Errno::NOSYS | Errno::INVAL | Errno::PERM) => {}
                Err(_) => return None,
            }
        }

        // openat is available on macOS and older Linux. Descend from the pinned
        // directory handle, never opening a symlink component. Confirm that
        // the opened file still has the expected path and identity before read.
        let dirs = flags | OFlags::DIRECTORY;
        let mut parent = rustix::io::fcntl_dupfd_cloexec(&self.directory, 0).ok()?;
        let mut parts = relative.components().peekable();
        while let Some(Component::Normal(name)) = parts.next() {
            if parts.peek().is_none() {
                let file: File = openat(&parent, name, flags, Mode::empty()).ok()?.into();
                let expected = self.root.join(relative);
                if expected.canonicalize().ok()? != expected {
                    return None;
                }
                use std::os::unix::fs::MetadataExt;
                let opened = file.metadata().ok()?;
                let current = expected.metadata().ok()?;
                return (opened.dev() == current.dev() && opened.ino() == current.ino())
                    .then_some(file);
            }
            parent = openat(&parent, name, dirs, Mode::empty()).ok()?;
        }
        None
    }

    #[cfg(windows)]
    fn open_relative(&self, relative: &Path) -> Option<File> {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
        };

        let mut expected = self.root.clone();
        for part in relative.components() {
            expected.push(part);
            // Includes junctions and other reparse points as well as symlinks.
            if expected.symlink_metadata().ok()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT
                != 0
            {
                return None;
            }
        }
        let canonical = expected.canonicalize().ok()?;
        if !canonical.starts_with(&self.root) {
            return None;
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&expected)
            .ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return None;
        }
        // Checking the actual kernel handle (not canonicalizing a path a
        // second time) prevents a parent junction swapped during opening from
        // directing the subsequent read outside this workspace.
        (final_path(&file)? == canonical).then_some(file)
    }

    #[cfg(not(any(unix, windows)))]
    fn open_relative(&self, _relative: &Path) -> Option<File> {
        // There is no confined handle-based open on this platform.
        let _ = &self.root;
        None
    }
}

#[cfg(windows)]
fn final_path(file: &File) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_NAME_NORMALIZED, GetFinalPathNameByHandleW, VOLUME_NAME_DOS,
    };
    let mut buffer = vec![0_u16; 32_768];
    // SAFETY: The live File owns the handle. The writable buffer contains the
    // supplied number of UTF-16 elements and outlives the call.
    let len = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
        )
    } as usize;
    if len == 0 || len >= buffer.len() {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(&buffer[..len])))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn opens_only_regular_relative_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorktreeRoot::new(dir.path()).unwrap();
        fs::create_dir(dir.path().join("src")).unwrap();
        let file = dir.path().join("src").join("example.rs");
        fs::write(&file, "fn real() {}").unwrap();
        assert!(root.open(Path::new("src/example.rs")).is_some());
        for bad in [
            Path::new(""),
            Path::new("src"),
            Path::new("../outside"),
            &file,
        ] {
            assert!(root.open(bad).is_none(), "{bad:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_symlink_substitution_never_reads_target() {
        use std::io::Read;
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root_dir = dir.path().join("repo");
        fs::create_dir(&root_dir).unwrap();
        let outside = dir.path().join("outside.rs");
        fs::write(&outside, "fn private_target() {}").unwrap();
        let root = WorktreeRoot::new(&root_dir).unwrap();
        let file = root_dir.join("race.rs");
        fs::write(&file, "fn safe() {}").unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let temp = root_dir.join("temp");
                for _ in 0..200 {
                    symlink(&outside, &temp).unwrap();
                    fs::rename(&temp, &file).unwrap();
                    fs::write(&temp, "fn safe() {}").unwrap();
                    fs::rename(&temp, &file).unwrap();
                }
            });
            for _ in 0..400 {
                if let Some(mut file) = root.open(Path::new("race.rs")) {
                    let mut text = String::new();
                    file.read_to_string(&mut text).unwrap();
                    assert_eq!(text, "fn safe() {}");
                }
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_parent_substitution_never_reads_target() {
        use std::io::Read;
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root_dir = dir.path().join("repo");
        let outside = dir.path().join("outside");
        let parent = root_dir.join("src");
        fs::create_dir_all(&parent).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(parent.join("file.rs"), "fn safe() {}").unwrap();
        fs::write(outside.join("file.rs"), "fn secret() {}").unwrap();
        let root = WorktreeRoot::new(&root_dir).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let held = root_dir.join("held");
                for _ in 0..200 {
                    fs::rename(&parent, &held).unwrap();
                    symlink(&outside, &parent).unwrap();
                    fs::remove_file(&parent).unwrap();
                    fs::rename(&held, &parent).unwrap();
                }
            });
            for _ in 0..400 {
                if let Some(mut file) = root.open(Path::new("src/file.rs")) {
                    let mut text = String::new();
                    file.read_to_string(&mut text).unwrap();
                    assert_eq!(text, "fn safe() {}");
                }
            }
        });
    }

    #[cfg(windows)]
    #[test]
    fn rejects_windows_symlink_components() {
        use std::os::windows::fs::{symlink_dir, symlink_file};
        let dir = tempfile::tempdir().unwrap();
        let root_dir = dir.path().join("repo");
        let outside = dir.path().join("repo-other");
        fs::create_dir_all(root_dir.join("src")).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("victim.rs"), "fn secret() {}").unwrap();
        fs::write(root_dir.join("src/real.rs"), "fn real() {}").unwrap();
        let root = WorktreeRoot::new(&root_dir).unwrap();
        let leaf = root_dir.join("leaf.rs");
        if let Err(err) = symlink_file(outside.join("victim.rs"), &leaf) {
            // Windows runners without Developer Mode or the symlink privilege
            // cannot manufacture the fixture. Regular paths are tested above.
            if err.raw_os_error() == Some(1314) {
                eprintln!("skipping Windows symlink fixture: missing privilege");
                return;
            }
            panic!("create symlink fixture: {err}");
        }
        symlink_dir(&outside, root_dir.join("ancestor")).unwrap();
        symlink_file(root_dir.join("src/real.rs"), root_dir.join("alias.rs")).unwrap();
        for name in ["leaf.rs", "ancestor/victim.rs", "alias.rs"] {
            assert!(root.open(Path::new(name)).is_none(), "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_components_and_special_files() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root_dir = dir.path().join("repo");
        let outside = dir.path().join("repo-other");
        fs::create_dir_all(root_dir.join("src")).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("victim.rs"), "fn secret() {}").unwrap();
        fs::write(root_dir.join("src/real.rs"), "fn real() {}").unwrap();
        let root = WorktreeRoot::new(&root_dir).unwrap();
        symlink(outside.join("victim.rs"), root_dir.join("leaf.rs")).unwrap();
        symlink(&outside, root_dir.join("ancestor")).unwrap();
        symlink(root_dir.join("src/real.rs"), root_dir.join("alias.rs")).unwrap();
        symlink(root_dir.join("src"), root_dir.join("alias-dir")).unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(root_dir.join("pipe.rs"))
                .status()
                .unwrap()
                .success()
        );
        for name in [
            "leaf.rs",
            "ancestor/victim.rs",
            "alias.rs",
            "alias-dir/real.rs",
            "pipe.rs",
        ] {
            assert!(root.open(Path::new(name)).is_none(), "{name}");
        }
    }
}
