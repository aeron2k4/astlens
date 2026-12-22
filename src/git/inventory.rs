//! A bounded, disposable path inventory. The parse cache remains responsible
//! for content freshness. Inventory reuse is an optimization, never required
//! for a search: unsupported filesystems and uncertain freshness rescan.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, Default)]
pub struct InventoryStats {
    pub hits: u64,
    pub misses: u64,
    pub walks: u64,
    pub fallbacks: u64,
}

#[derive(Default)]
pub struct FileInventory {
    hits: AtomicU64,
    misses: AtomicU64,
    walks: AtomicU64,
    fallbacks: AtomicU64,
    #[cfg(target_os = "linux")]
    snapshot: std::sync::Mutex<Option<linux::Snapshot>>,
}

impl FileInventory {
    /// Same ordered relative paths as `git::list_files`. Cached paths are
    /// scoped to this exact canonical directory, not its parents or children.
    pub fn list(&self, dir: &Path, limit: usize) -> Vec<PathBuf> {
        if limit == 0 {
            return Vec::new();
        }
        #[cfg(target_os = "linux")]
        {
            let mut snapshot = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(s) = snapshot.as_ref()
                && let Some(files) = s.get(dir, limit)
            {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return files;
            }
            // Drop invalid watches before acquiring new ones.
            *snapshot = None;
            self.misses.fetch_add(1, Ordering::Relaxed);
            let (files, refreshed, walks) = linux::Snapshot::build(dir, limit);
            self.walks.fetch_add(walks, Ordering::Relaxed);
            if refreshed.is_none() {
                self.fallbacks.fetch_add(1, Ordering::Relaxed);
            }
            *snapshot = refreshed;
            files
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.misses.fetch_add(1, Ordering::Relaxed);
            self.walks.fetch_add(1, Ordering::Relaxed);
            self.fallbacks.fetch_add(1, Ordering::Relaxed);
            super::list_files(dir, limit)
        }
    }

    pub fn stats(&self) -> InventoryStats {
        InventoryStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            walks: self.walks.load(Ordering::Relaxed),
            fallbacks: self.fallbacks.load(Ordering::Relaxed),
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use rustix::fd::OwnedFd;
    use rustix::fs::inotify::{self, CreateFlags, Reader, WatchFlags};
    use rustix::fs::{Mode, OFlags};
    use rustix::io::Errno;
    use sha2::{Digest, Sha256};
    use std::collections::HashSet;
    use std::fs::{self, File};
    use std::io::{ErrorKind, Read};
    use std::mem::MaybeUninit;
    use std::os::unix::fs::MetadataExt;
    use std::time::{Duration, Instant};

    const MAX_FILES: usize = 200_001;
    const MAX_DIRS: usize = 8_192;
    const MAX_PATH_BYTES: usize = 16 * 1024 * 1024;
    const MAX_RULE_BYTES: u64 = 256 * 1024;
    /// Reconcile periodically even when the kernel event queue is quiet.
    /// Mount changes, mmap writes, and unusual filesystem behavior need not
    /// generate inotify events. Never promise a coherent filesystem snapshot.
    const RECONCILE_AFTER: Duration = Duration::from_secs(5);

    pub(super) struct Snapshot {
        dir: PathBuf,
        limit: usize,
        files: Vec<PathBuf>,
        watch: OwnedFd,
        rules: Rules,
        root_identity: (u64, u64),
        built: Instant,
    }

    /// Externally located ignore inputs (ancestors and the global excludes).
    /// Check their actual bounded contents on each reuse, not their mtimes.
    #[derive(Debug, PartialEq, Eq)]
    struct Rules {
        cwd: PathBuf,
        files: Vec<(PathBuf, Option<[u8; 32]>)>,
    }

    impl Snapshot {
        pub(super) fn get(&self, dir: &Path, limit: usize) -> Option<Vec<PathBuf>> {
            if self.dir != dir
                || (limit > self.limit && self.files.len() == self.limit)
                || self.built.elapsed() >= RECONCILE_AFTER
                || identity(dir) != Some(self.root_identity)
                || Rules::read(dir).as_ref() != Some(&self.rules)
                || !quiet(&self.watch)
            {
                return None;
            }
            Some(self.files.iter().take(limit).cloned().collect())
        }

        pub(super) fn build(dir: &Path, limit: usize) -> (Vec<PathBuf>, Option<Self>, u64) {
            let fallback = || (crate::git::list_files(dir, limit), None, 1);
            if limit > MAX_FILES
                || dir.canonicalize().ok().as_deref() != Some(dir)
                || !local_fs(dir)
            {
                return fallback();
            }
            // The first bounded walk discovers only directories needed for the
            // returned prefix; it is also our safe fallback if setup fails.
            let first = scan(dir, limit);
            if !first.reliable || !bounded(&first) {
                return (first.files, None, 1);
            }
            let Ok(watch) = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC) else {
                return (first.files, None, 1);
            };
            let Some(rules) = Rules::read(dir) else {
                return (first.files, None, 1);
            };
            let Some(root_identity) = identity(dir) else {
                return (first.files, None, 1);
            };
            for d in &first.dirs {
                if !watch_directory(&watch, d) || !watch_local_rules(&watch, d) {
                    return (first.files, None, 1);
                }
            }
            // Register before the second walk, then check that it introduced
            // no unwatched directory and that no event arrived during setup.
            // If anything raced, its result still has ordinary walk semantics,
            // but it must not become a reusable snapshot.
            let second = scan(dir, limit);
            if !second.reliable
                || !bounded(&second)
                || !second.dirs.is_subset(&first.dirs)
                || identity(dir) != Some(root_identity)
                || Rules::read(dir).as_ref() != Some(&rules)
                || !quiet(&watch)
            {
                return (second.files, None, 2);
            }
            let files = second.files.clone();
            let snapshot = Self {
                dir: dir.to_path_buf(),
                limit,
                files: second.files,
                watch,
                rules,
                root_identity,
                built: Instant::now(),
            };
            (files, Some(snapshot), 2)
        }
    }

    struct Scan {
        files: Vec<PathBuf>,
        dirs: HashSet<PathBuf>,
        reliable: bool,
    }

    fn scan(dir: &Path, limit: usize) -> Scan {
        let mut dirs = HashSet::new();
        let mut bounded = true;
        let (files, reliable) = super::super::ordered_walk(dir, limit, |entry| {
            if entry.file_type().is_some_and(|kind| kind.is_dir()) {
                if dirs.len() >= MAX_DIRS {
                    bounded = false;
                } else {
                    dirs.insert(entry.path().to_path_buf());
                }
            }
        });
        Scan {
            files,
            dirs,
            reliable: reliable && bounded,
        }
    }

    fn bounded(scan: &Scan) -> bool {
        let size = scan
            .files
            .iter()
            .chain(&scan.dirs)
            .fold(0usize, |total, p| {
                total.saturating_add(p.as_os_str().as_encoded_bytes().len() + 64)
            });
        size <= MAX_PATH_BYTES
    }

    fn identity(path: &Path) -> Option<(u64, u64)> {
        let m = fs::symlink_metadata(path).ok()?;
        m.is_dir().then_some((m.dev(), m.ino()))
    }

    fn local_fs(path: &Path) -> bool {
        // Only use inotify on common local filesystems. NFS, CIFS, FUSE,
        // procfs, overlayfs and unknown types take the regular walk path.
        rustix::fs::statfs(path).is_ok_and(|s| {
            matches!(
                s.f_type as u64,
                0xef53 | 0x9123683e | 0x58465342 | 0x01021994
            )
        })
    }

    fn watch_directory(watch: &OwnedFd, dir: &Path) -> bool {
        local_fs(dir)
            && inotify::add_watch(
                watch,
                dir,
                WatchFlags::CREATE
                    | WatchFlags::DELETE
                    | WatchFlags::MOVED_FROM
                    | WatchFlags::MOVED_TO
                    | WatchFlags::MODIFY
                    | WatchFlags::CLOSE_WRITE
                    | WatchFlags::ATTRIB
                    | WatchFlags::DELETE_SELF
                    | WatchFlags::MOVE_SELF
                    | WatchFlags::ONLYDIR
                    | WatchFlags::DONT_FOLLOW,
            )
            .is_ok()
    }

    /// Watch all changes, including unexpected events/queue overflow. Reading
    /// even one event invalidates the inventory; the descriptor is dropped.
    fn quiet(watch: &OwnedFd) -> bool {
        let mut buf = [MaybeUninit::uninit(); 4096];
        matches!(Reader::new(watch, &mut buf).next(), Err(Errno::AGAIN))
    }

    /// Ignore files with symlinks or external hardlink aliases can change
    /// without an event on the directory. Refuse reuse when those are present.
    fn watch_rule(watch: &OwnedFd, path: &Path) -> bool {
        match fs::symlink_metadata(path) {
            Ok(m) if m.is_file() && m.nlink() == 1 => {
                local_fs(path)
                    && inotify::add_watch(
                        watch,
                        path,
                        WatchFlags::MODIFY
                            | WatchFlags::ATTRIB
                            | WatchFlags::CLOSE_WRITE
                            | WatchFlags::MOVE_SELF
                            | WatchFlags::DELETE_SELF
                            | WatchFlags::DONT_FOLLOW,
                    )
                    .is_ok()
            }
            Err(e) => e.kind() == ErrorKind::NotFound,
            _ => false,
        }
    }

    fn watch_local_rules(watch: &OwnedFd, dir: &Path) -> bool {
        if !watch_rule(watch, &dir.join(".ignore")) || !watch_rule(watch, &dir.join(".gitignore")) {
            return false;
        }
        let git = dir.join(".git");
        match fs::symlink_metadata(&git) {
            Err(e) => e.kind() == ErrorKind::NotFound,
            Ok(m) if m.is_dir() => {
                if !watch_directory(watch, &git) {
                    return false;
                }
                let info = git.join("info");
                match fs::symlink_metadata(&info) {
                    Err(e) => e.kind() == ErrorKind::NotFound,
                    Ok(m) if m.is_dir() => {
                        watch_directory(watch, &info) && watch_rule(watch, &info.join("exclude"))
                    }
                    Ok(_) => false,
                }
            }
            // A worktree/submodule gitdir pointer may reference external
            // common directories; the general uncached walker handles it.
            Ok(_) => false,
        }
    }

    impl Rules {
        fn read(dir: &Path) -> Option<Self> {
            let cwd = std::env::current_dir().ok()?;
            let mut files = Vec::new();
            if let Some(path) = ignore::gitignore::gitconfig_excludes_path() {
                files.push((path.clone(), rule(&path)?));
            }
            for parent in dir.ancestors().skip(1) {
                for name in [".ignore", ".gitignore"] {
                    let path = parent.join(name);
                    files.push((path.clone(), rule(&path)?));
                }
                let git = parent.join(".git");
                match fs::symlink_metadata(&git) {
                    Err(e) if e.kind() == ErrorKind::NotFound => files.push((git, None)),
                    Ok(m) if m.is_dir() => {
                        let path = git.join("info/exclude");
                        files.push((path.clone(), rule(&path)?));
                    }
                    _ => return None,
                }
            }
            Some(Self { cwd, files })
        }
    }

    fn rule(path: &Path) -> Option<Option<[u8; 32]>> {
        match fs::symlink_metadata(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Some(None),
            Ok(m) if m.is_file() && m.len() <= MAX_RULE_BYTES => {}
            _ => return None,
        }
        let mut bytes = Vec::new();
        let file = File::from(
            rustix::fs::open(
                path,
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .ok()?,
        );
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > MAX_RULE_BYTES {
            return None;
        }
        file.take(MAX_RULE_BYTES + 1).read_to_end(&mut bytes).ok()?;
        (bytes.len() as u64 <= MAX_RULE_BYTES).then(|| Some(Sha256::digest(bytes).into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn inventory_tracks_add_remove_rename_ignore_and_scope() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join("a.rs"), "").unwrap();
        fs::write(root.join("sub/b.rs"), "").unwrap();
        let cache = FileInventory::default();
        let expected = |limit| crate::git::list_files(&root, limit);
        assert_eq!(cache.list(&root, 100), expected(100));
        assert_eq!(cache.list(&root, 1), expected(1));
        fs::write(root.join("a_new.rs"), "").unwrap();
        assert_eq!(cache.list(&root, 100), expected(100));
        fs::rename(root.join("sub/b.rs"), root.join("sub/c.rs")).unwrap();
        assert_eq!(cache.list(&root, 100), expected(100));
        fs::remove_file(root.join("a.rs")).unwrap();
        assert_eq!(cache.list(&root, 100), expected(100));
        fs::write(root.join(".gitignore"), "a_new.rs\n").unwrap();
        assert_eq!(cache.list(&root, 100), expected(100));
        fs::write(root.join(".gitignore"), "sub/\n").unwrap();
        assert_eq!(cache.list(&root, 100), expected(100));
        assert_eq!(
            cache.list(&root.join("sub"), 100),
            crate::git::list_files(&root.join("sub"), 100)
        );
        assert_eq!(cache.list(&root, 100), expected(100));
    }

    #[test]
    fn inventory_rebuilds_when_a_capped_prefix_is_extended() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        for name in ["c", "b", "a"] {
            fs::write(root.join(name), "").unwrap();
        }
        let cache = FileInventory::default();
        assert_eq!(cache.list(&root, 1), [PathBuf::from("a")]);
        assert_eq!(
            cache.list(&root, 3),
            [PathBuf::from("a"), PathBuf::from("b"), PathBuf::from("c")]
        );
        fs::write(root.join("0"), "").unwrap();
        assert_eq!(cache.list(&root, 1), [PathBuf::from("0")]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn symlinked_rule_uses_uncached_fallback() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        fs::create_dir(&root).unwrap();
        let rule = temp.path().join("rule");
        fs::write(&rule, "a\n").unwrap();
        symlink(&rule, root.join(".gitignore")).unwrap();
        fs::write(root.join("a"), "").unwrap();
        let cache = FileInventory::default();
        assert_eq!(cache.list(&root, 10), crate::git::list_files(&root, 10));
        fs::write(rule, "").unwrap();
        assert_eq!(cache.list(&root, 10), crate::git::list_files(&root, 10));
        assert_eq!(cache.stats().hits, 0);
        assert_eq!(cache.stats().fallbacks, 2);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;
    use std::fs;

    #[test]
    fn warm_inventory_skips_walk_on_supported_filesystem_and_reconciles() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("keep.rs"), "fn before() {}").unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        fs::create_dir(root.join(".git/info")).unwrap();
        fs::write(root.join(".git/info/exclude"), "").unwrap();
        let cache = FileInventory::default();
        assert_eq!(cache.list(&root, 100), [PathBuf::from("keep.rs")]);
        let cold = cache.stats();
        // A runner can lack usable inotify or have unsupported filesystem
        // or global ignore settings. Do not insist on an optimization there.
        if cold.fallbacks != 0 {
            eprintln!("inventory unavailable on this test runner");
            return;
        }
        assert_eq!(cold.walks, 2);
        assert_eq!(cache.list(&root, 100), [PathBuf::from("keep.rs")]);
        assert_eq!(cache.stats().hits, 1);
        assert_eq!(cache.stats().walks, 2);
        fs::write(root.join("keep.rs"), "fn after_() {}").unwrap();
        assert_eq!(cache.list(&root, 100), [PathBuf::from("keep.rs")]);
        assert!(cache.stats().walks > cold.walks);
        fs::write(root.join(".git/info/exclude"), "keep.rs\n").unwrap();
        assert!(cache.list(&root, 100).is_empty());
    }

    #[test]
    fn ancestor_ignore_change_is_seen_without_index_change() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().canonicalize().unwrap();
        let root = parent.join("scope");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a"), "").unwrap();
        fs::write(parent.join(".gitignore"), "").unwrap();
        let cache = FileInventory::default();
        assert_eq!(cache.list(&root, 100), [PathBuf::from("a")]);
        fs::write(parent.join(".gitignore"), "a\n").unwrap();
        assert_eq!(cache.list(&root, 100), crate::git::list_files(&root, 100));
    }

    #[test]
    fn replacing_the_root_via_ancestor_rename_invalidates() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().canonicalize().unwrap().join("parent");
        fs::create_dir(&parent).unwrap();
        let root = parent.join("scope");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a"), "").unwrap();
        let cache = FileInventory::default();
        assert_eq!(cache.list(&root, 100), [PathBuf::from("a")]);
        fs::rename(&parent, parent.with_extension("old")).unwrap();
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("b"), "").unwrap();
        assert_eq!(cache.list(&root, 100), [PathBuf::from("b")]);
    }
}
