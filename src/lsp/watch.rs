//! Workspace-wide freshness fence established before metadata; independent
//! of AST sample. Active events and watch loss invalidate the generation;
//! one completed idle edit may be classified only against known open inodes.
//! Inotify is not a filesystem transaction; validate endpoint bytes too.
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Identity captured from the actual confined file opened by the client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct KnownDocument {
    pub path: PathBuf,
    pub identity: (u64, u64),
}

#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) enum IdleEdit {
    Quiet,
    Changed(PathBuf),
    Invalid,
}

#[cfg(target_os = "linux")]
pub(super) fn regular_identity(metadata: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    (metadata.is_file() && metadata.nlink() == 1).then_some((metadata.dev(), metadata.ino()))
}

#[cfg(not(target_os = "linux"))]
pub(super) fn regular_identity(_metadata: &std::fs::Metadata) -> Option<(u64, u64)> {
    None
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use rustix::fd::OwnedFd;
    use rustix::fs::inotify::{self, CreateFlags, ReadFlags, Reader, WatchFlags};
    use rustix::io::Errno;
    use std::collections::HashMap;
    use std::fs;
    use std::mem::MaybeUninit;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::time::Duration;

    const MAX_ENTRIES: usize = 32_768;
    const MAX_DIRS: usize = 4_096;
    const MAX_DEPTH: usize = 64;
    const MAX_PATH_BYTES: usize = 4 * 1024 * 1024;
    const MAX_AGE: Duration = Duration::from_secs(120);

    pub(super) fn local(path: &Path) -> bool {
        rustix::fs::statfs(path).is_ok_and(|s| {
            matches!(
                s.f_type as u64,
                0xef53 | 0x9123683e | 0x58465342 | 0x01021994
            )
        })
    }
    fn quiet_result(result: Result<ReadFlags, Errno>) -> bool {
        matches!(result, Err(Errno::AGAIN))
    }
    fn unchanged(fd: &OwnedFd) -> bool {
        let mut buf = [MaybeUninit::uninit(); 4096];
        quiet_result(Reader::new(fd, &mut buf).next().map(|event| event.events()))
    }
    fn mask() -> WatchFlags {
        WatchFlags::MODIFY
            | WatchFlags::CLOSE_WRITE
            | WatchFlags::ATTRIB
            | WatchFlags::DELETE_SELF
            | WatchFlags::MOVE_SELF
            | WatchFlags::DONT_FOLLOW
    }
    fn watch_dir(fd: &OwnedFd, dir: &Path) -> Option<i32> {
        if !local(dir) {
            return None;
        }
        inotify::add_watch(
            fd,
            dir,
            mask()
                | WatchFlags::CREATE
                | WatchFlags::DELETE
                | WatchFlags::MOVED_FROM
                | WatchFlags::MOVED_TO
                | WatchFlags::ONLYDIR,
        )
        .ok()
    }
    fn identity(path: &Path) -> Option<(u64, u64)> {
        let m = fs::symlink_metadata(path).ok()?;
        m.is_dir().then_some((m.dev(), m.ino()))
    }
    fn file_identity(path: &Path) -> Option<(u64, u64)> {
        let m = fs::symlink_metadata(path).ok()?;
        (m.is_file() && m.nlink() == 1).then_some((m.dev(), m.ino()))
    }

    // Unrelated cache locks/ancestor events may be ignored, but creation of
    // authority filenames or any loss/overflow invalidates the whole fence.
    struct Boundary {
        fd: OwnedFd,
        rules: HashMap<i32, Vec<&'static [u8]>>,
    }
    impl Boundary {
        fn new(root: &Path, home: Option<&Path>) -> Option<Self> {
            let mut result = Self {
                fd: inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).ok()?,
                rules: HashMap::new(),
            };
            let root_names: &[&[u8]] = &[
                b".cargo",
                b"Cargo.toml",
                b"rust-toolchain",
                b"rust-toolchain.toml",
            ];
            let config_names: &[&[u8]] = &[
                b"config",
                b"config.toml",
                b"credentials",
                b"credentials.toml",
            ];
            for ancestor in root.ancestors().skip(1) {
                if result.rules.len() >= MAX_DEPTH {
                    return None;
                }
                result.add(ancestor, root_names)?;
                let cargo = ancestor.join(".cargo");
                match fs::symlink_metadata(&cargo) {
                    Ok(m) if m.is_dir() => result.add(&cargo, config_names)?,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    _ => return None,
                }
            }
            if let Some(home) = home {
                result.add(home, config_names)?;
            }
            result.quiet().then_some(result)
        }
        fn add(&mut self, dir: &Path, names: &[&'static [u8]]) -> Option<()> {
            if dir.canonicalize().ok().as_deref() != Some(dir) {
                return None;
            }
            let id = watch_dir(&self.fd, dir)?;
            self.rules.entry(id).or_default().extend_from_slice(names);
            Some(())
        }
        fn quiet(&self) -> bool {
            let mut buf = [MaybeUninit::uninit(); 4096];
            let mut reader = Reader::new(&self.fd, &mut buf);
            for _ in 0..1024 {
                match reader.next() {
                    Err(Errno::AGAIN) => return true,
                    Err(_) => return false,
                    Ok(event) => {
                        if event.events().intersects(
                            ReadFlags::QUEUE_OVERFLOW
                                | ReadFlags::IGNORED
                                | ReadFlags::UNMOUNT
                                | ReadFlags::DELETE_SELF
                                | ReadFlags::MOVE_SELF,
                        ) {
                            return false;
                        }
                        let Some(names) = self.rules.get(&event.wd()) else {
                            return false;
                        };
                        let Some(name) = event.file_name() else {
                            return false;
                        };
                        if names.contains(&name.to_bytes()) {
                            return false;
                        }
                    }
                }
            }
            false
        }
    }
    pub(super) struct Fence {
        fd: OwnedFd,
        boundary: Boundary,
        external_files: Vec<(PathBuf, (u64, u64))>,
        directories: HashMap<i32, PathBuf>,
        root: PathBuf,
        root_identity: (u64, u64),
        expires: Instant,
        valid: bool,
    }
    impl Fence {
        pub(super) fn build(
            root: &Path,
            files: &[&Path],
            home: Option<&Path>,
            deadline: Instant,
        ) -> Option<Self> {
            if root.canonicalize().ok().as_deref() != Some(root) || !local(root) {
                return None;
            }
            let root_identity = identity(root)?;
            let boundary = Boundary::new(root, home)?;
            let fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).ok()?;
            let mut pending = vec![(root.to_owned(), 0)];
            let mut directories = HashMap::new();
            let (mut dirs, mut entries, mut bytes) = (0, 0, 0usize);
            while let Some((dir, depth)) = pending.pop() {
                dirs += 1;
                if Instant::now() >= deadline || dirs > MAX_DIRS || depth > MAX_DEPTH {
                    return None;
                }
                if dir.canonicalize().ok().as_ref() != Some(&dir) {
                    return None;
                }
                // Register parent before enumerating. New directories or moves
                // during the scan invalidate rather than silently evade coverage.
                let wd = watch_dir(&fd, &dir)?;
                if directories.insert(wd, dir.clone()).is_some() {
                    return None;
                }
                for entry in fs::read_dir(&dir).ok()? {
                    entries += 1;
                    if entries > MAX_ENTRIES || Instant::now() >= deadline {
                        return None;
                    }
                    let path = entry.ok()?.path();
                    bytes = bytes.checked_add(path.as_os_str().as_encoded_bytes().len() + 64)?;
                    if bytes > MAX_PATH_BYTES {
                        return None;
                    }
                    let m = fs::symlink_metadata(&path).ok()?;
                    if m.is_dir() {
                        pending.push((path, depth + 1));
                    } else if !m.is_file() || m.nlink() != 1 {
                        return None;
                    }
                }
            }
            let mut external_files = Vec::new();
            for &file in files {
                if Instant::now() >= deadline
                    || file.canonicalize().ok().as_deref() != Some(file)
                    || !local(file)
                {
                    return None;
                }
                let id = file_identity(file)?;
                inotify::add_watch(&fd, file, mask()).ok()?;
                external_files.push((file.to_owned(), id));
            }
            let mut fence = Self {
                fd,
                boundary,
                external_files,
                directories,
                root: root.to_owned(),
                root_identity,
                expires: Instant::now() + MAX_AGE,
                valid: true,
            };
            fence.quiet().then_some(fence)
        }
        fn integrity(&self) -> bool {
            self.valid
                && Instant::now() < self.expires
                && identity(&self.root) == Some(self.root_identity)
                && self.root.canonicalize().ok().as_ref() == Some(&self.root)
                && local(&self.root)
                && self.boundary.quiet()
                && self.external_files.iter().all(|(path, id)| {
                    path.canonicalize().ok().as_ref() == Some(path)
                        && file_identity(path) == Some(*id)
                })
        }

        pub(super) fn quiet(&mut self) -> bool {
            self.valid = self.integrity() && unchanged(&self.fd);
            self.valid
        }

        /// Only an exclusively owned formerly-Ready session may call this.
        /// All events must be ordinary completed writes/attributes on ONE
        /// previously opened regular source inode. Any ambiguity is sticky.
        pub(super) fn idle_edit(&mut self, known: &[KnownDocument]) -> IdleEdit {
            let result = if self.integrity() {
                self.classify_idle(known)
            } else {
                IdleEdit::Invalid
            };
            if result == IdleEdit::Invalid || !self.integrity() {
                self.valid = false;
                IdleEdit::Invalid
            } else {
                result
            }
        }

        fn classify_idle(&self, known: &[KnownDocument]) -> IdleEdit {
            let allowed = ReadFlags::MODIFY | ReadFlags::CLOSE_WRITE | ReadFlags::ATTRIB;
            let mut changed = None::<PathBuf>;
            let mut closed = false;
            let mut buf = [MaybeUninit::uninit(); 4096];
            let mut reader = Reader::new(&self.fd, &mut buf);
            for _ in 0..1024 {
                let event = match reader.next() {
                    Err(Errno::AGAIN) => {
                        return match changed {
                            None => IdleEdit::Quiet,
                            Some(path) if closed => IdleEdit::Changed(path),
                            Some(_) => IdleEdit::Invalid,
                        };
                    }
                    Err(_) => return IdleEdit::Invalid,
                    Ok(event) => event,
                };
                let flags = event.events();
                if flags.is_empty() || !allowed.contains(flags) {
                    return IdleEdit::Invalid;
                }
                let (Some(dir), Some(name)) =
                    (self.directories.get(&event.wd()), event.file_name())
                else {
                    return IdleEdit::Invalid;
                };
                let path = dir.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
                if path.extension().and_then(|e| e.to_str()) != Some("rs")
                    || path.canonicalize().ok().as_ref() != Some(&path)
                    || !known
                        .iter()
                        .any(|doc| doc.path == path && file_identity(&path) == Some(doc.identity))
                    || changed.as_ref().is_some_and(|old| old != &path)
                {
                    return IdleEdit::Invalid;
                }
                changed = Some(path);
                if flags.contains(ReadFlags::MODIFY) {
                    closed = false;
                }
                if flags.contains(ReadFlags::CLOSE_WRITE) {
                    closed = true;
                }
            }
            IdleEdit::Invalid
        }
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        fn fence(root: &Path) -> Option<Fence> {
            if root.ancestors().any(|dir| !local(dir)) {
                eprintln!("SKIP watcher fixture: unsupported filesystem");
                return None;
            }
            Some(
                Fence::build(root, &[], None, Instant::now() + Duration::from_secs(2))
                    .expect("supported filesystem must provide complete watcher fixture"),
            )
        }
        #[test]
        fn only_completed_single_known_regular_edit_is_reusable() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let source = root.join("known.rs");
            let unseen = root.join("unseen.rs");
            fs::write(&source, "fn a() {}").unwrap();
            fs::write(&unseen, "fn b() {}").unwrap();
            let known = KnownDocument {
                path: source.clone(),
                identity: file_identity(&source).unwrap(),
            };
            let Some(mut watch) = fence(&root) else {
                return;
            };
            fs::write(&source, "fn c() {}").unwrap();
            assert_eq!(
                watch.idle_edit(std::slice::from_ref(&known)),
                IdleEdit::Changed(source.clone())
            );
            assert!(watch.quiet());
            fs::write(&unseen, "fn d() {}").unwrap();
            assert_eq!(watch.idle_edit(&[known]), IdleEdit::Invalid);
            assert!(!watch.quiet());
        }

        #[test]
        fn later_unclosed_modify_invalidates_even_after_earlier_close() {
            use std::io::Write;
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let source = root.join("known.rs");
            fs::write(&source, "fn a() {}").unwrap();
            let known = KnownDocument {
                path: source.clone(),
                identity: file_identity(&source).unwrap(),
            };
            let Some(mut watch) = fence(&root) else {
                return;
            };
            fs::write(&source, "fn b() {}").unwrap();
            let mut writer = fs::OpenOptions::new().write(true).open(&source).unwrap();
            writer.write_all(b"fn c() {}").unwrap();
            writer.flush().unwrap();
            assert_eq!(watch.idle_edit(&[known]), IdleEdit::Invalid);
            drop(writer);
        }

        #[test]
        fn known_atomic_replacement_and_active_edit_are_stale() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let source = root.join("known.rs");
            fs::write(&source, "fn a() {}").unwrap();
            let known = KnownDocument {
                path: source.clone(),
                identity: file_identity(&source).unwrap(),
            };
            let Some(mut watch) = fence(&root) else {
                return;
            };
            fs::write(root.join("new.rs"), "fn c() {}").unwrap();
            fs::rename(root.join("new.rs"), &source).unwrap();
            assert_eq!(watch.idle_edit(&[known]), IdleEdit::Invalid);
            let mut watch = fence(&root).unwrap();
            fs::write(&source, "fn d() {}").unwrap();
            assert!(!watch.quiet());
        }

        #[test]
        fn overflow_loss_and_read_failure_are_not_quiet() {
            assert!(quiet_result(Err(Errno::AGAIN)));
            assert!(!quiet_result(Ok(ReadFlags::QUEUE_OVERFLOW)));
            assert!(!quiet_result(Ok(ReadFlags::IGNORED)));
            assert!(!quiet_result(Ok(ReadFlags::UNMOUNT)));
            assert!(!quiet_result(Err(Errno::BADF)));
        }
        #[test]
        fn unseen_reexport_and_new_directory_invalidate_stickily() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            fs::create_dir(root.join("not_sampled")).unwrap();
            let unseen = root.join("not_sampled/reexport.rs");
            fs::write(&unseen, "pub use a::call;").unwrap();
            let Some(mut guard) = fence(&root) else {
                return;
            };
            assert!(guard.quiet());
            let time = fs::metadata(&unseen).unwrap().modified().unwrap();
            fs::write(&unseen, "pub use b::call;").unwrap();
            fs::File::options()
                .write(true)
                .open(unseen)
                .unwrap()
                .set_modified(time)
                .unwrap();
            assert!(!guard.quiet());
            assert!(!guard.quiet());
            let mut guard = fence(&root).unwrap();
            fs::create_dir(root.join("new_member")).unwrap();
            assert!(!guard.quiet());
        }
        #[test]
        fn lost_directory_watch_invalidates() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let dir = root.join("nested");
            fs::create_dir(&dir).unwrap();
            let Some(mut guard) = fence(&root) else {
                return;
            };
            fs::remove_dir(&dir).unwrap();
            assert!(!guard.quiet());
        }
        #[test]
        fn alias_or_incomplete_budget_refuses_fence() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            assert!(Fence::build(&root, &[], None, Instant::now()).is_none());
            fs::write(root.join("a.rs"), "fn a() {}").unwrap();
            fs::hard_link(root.join("a.rs"), root.join("b.rs")).unwrap();
            assert!(
                Fence::build(&root, &[], None, Instant::now() + Duration::from_secs(2)).is_none()
            );
        }
    }
}
pub(super) struct WorkspaceWatch {
    #[cfg(target_os = "linux")]
    inner: linux::Fence,
}
impl WorkspaceWatch {
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn fixture(root: &Path, deadline: Instant) -> Option<Self> {
        if root.ancestors().any(|dir| !linux::local(dir)) {
            eprintln!("SKIP watcher fixture: unsupported filesystem");
            return None;
        }
        Some(
            Self::build(root, &[], None, deadline)
                .expect("supported filesystem must provide watcher fixture"),
        )
    }
    pub(super) fn build(
        root: &Path,
        files: &[&Path],
        home: Option<&Path>,
        deadline: Instant,
    ) -> Option<Self> {
        #[cfg(target_os = "linux")]
        {
            Some(Self {
                inner: linux::Fence::build(root, files, home, deadline)?,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (root, files, home, deadline);
            None
        }
    }
    pub(super) fn idle_edit(&mut self, known: &[KnownDocument]) -> IdleEdit {
        #[cfg(target_os = "linux")]
        {
            self.inner.idle_edit(known)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = known;
            IdleEdit::Invalid
        }
    }
    pub(super) fn quiet(&mut self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.inner.quiet()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }
}
