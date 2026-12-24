//! Keep at most one idle analyzer process, never cached semantic answers.
//!
//! Reuse is conditional on the caller's complete root-corpus content key,
//! an independently verified root/project configuration key, the explicit
//! executable's identity and contents, and exactly the same command env.
//! If any discriminator cannot be read safely/boundedly, use a fresh
//! transient session. Known external Cargo/toolchain configuration makes
//! the session transient as well rather than reading outside the workspace.
//! This is not an assertion that rust-analyzer's internal index or external
//! dependencies are transactional: each request synchronizes its source,
//! waits for readiness, asks fresh questions and revalidates its endpoints.

use super::*;
use crate::index::stamp::FileStamp;
use crate::index::worktree::WorktreeRoot;
#[cfg(test)]
use std::fs;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::sync::atomic::AtomicU64;
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;

const IDLE_TTL: Duration = Duration::from_secs(45);
const KEY_BUDGET: Duration = Duration::from_millis(200);
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_EXECUTABLE_BYTES: u64 = 128 * 1024 * 1024;
const CONFIG_FILES: &[(&str, bool)] = &[
    ("Cargo.toml", true),
    ("Cargo.lock", false),
    (".cargo/config", false),
    (".cargo/config.toml", false),
    ("rust-toolchain", false),
    ("rust-toolchain.toml", false),
];

#[derive(Clone, PartialEq, Eq)]
struct RetentionKey {
    digest: [u8; 32],
    root_stamp: FileStamp,
    executable_stamp: FileStamp,
}

fn hash_part(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

// Do not follow unknown aliases, read a FIFO, or read past a fixed budget.
// WorktreeRoot already supplies a no-symlink confined file handle; compare
// identities before/after the content hash and check the directory entry
// again in case of a replacement while the original handle was open.
fn file_digest(
    anchor: &WorktreeRoot,
    relative: &Path,
    limit: u64,
    deadline: Instant,
) -> Option<(FileStamp, [u8; 32])> {
    let mut file: File = anchor.open(relative)?;
    let before = FileStamp::from_metadata(&file.metadata().ok()?).ok()?;
    if before.len > limit {
        return None;
    }
    let mut digest = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        remaining(deadline).ok()?;
        let n = file.read(&mut buffer).ok()?;
        if n == 0 {
            break;
        }
        total = total.checked_add(n as u64)?;
        if total > limit || total > before.len {
            return None;
        }
        digest.update(&buffer[..n]);
    }
    if total != before.len
        || FileStamp::from_metadata(&file.metadata().ok()?).ok()? != before
        || FileStamp::from_metadata(&anchor.open(relative)?.metadata().ok()?).ok()? != before
    {
        return None;
    }
    Some((before, digest.finalize().into()))
}

fn missing(path: &Path) -> Option<bool> {
    match path.symlink_metadata() {
        Ok(_) => Some(false),
        Err(error) if error.kind() == ErrorKind::NotFound => Some(true),
        Err(_) => None,
    }
}

fn configuration_digest(root: &Path, deadline: Instant) -> Option<[u8; 32]> {
    let anchor = WorktreeRoot::new(root)?;
    let mut digest = Sha256::new();
    // A dangling or aliased .cargo directory is not evidence of absence.
    let cargo = root.join(".cargo");
    if !missing(&cargo)? && (!cargo.is_dir() || cargo.canonicalize().ok()? != cargo) {
        return None;
    }
    // A separate rust-project.json can declare arbitrary extra roots;
    // the Cargo-specific discriminator does not establish its scope.
    if !missing(&root.join("rust-project.json"))? {
        return None;
    }
    for &(relative, required) in CONFIG_FILES {
        remaining(deadline).ok()?;
        hash_part(&mut digest, relative.as_bytes());
        let path = root.join(relative);
        if missing(&path)? {
            if required {
                return None;
            }
            digest.update([0]);
        } else {
            let (_, bytes) = file_digest(&anchor, Path::new(relative), MAX_CONFIG_BYTES, deadline)?;
            digest.update([1]);
            digest.update(bytes);
        }
    }
    Some(digest.finalize().into())
}

/// Do not consume arbitrary home/ancestor config contents to build a
/// cache key. If one of those known overrides is present (or cannot be
/// inspected), use a transient server; root config is hashed separately.
fn external_config_clear(root: &Path, server: &ServerCommand, deadline: Instant) -> Option<()> {
    for ancestor in root.ancestors().skip(1) {
        remaining(deadline).ok()?;
        for relative in [
            ".cargo/config",
            ".cargo/config.toml",
            "rust-toolchain",
            "rust-toolchain.toml",
        ] {
            if !missing(&ancestor.join(relative))? {
                return None;
            }
        }
    }
    let home = |key: &str| {
        server
            .env
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| PathBuf::from(value))
    };
    let cargo_home = home("CARGO_HOME").or_else(|| {
        home("HOME")
            .or_else(|| home("USERPROFILE"))
            .map(|p| p.join(".cargo"))
    });
    if let Some(cargo_home) = cargo_home {
        if !cargo_home.is_absolute() {
            return None;
        }
        // The only known, content-verified Cargo home config is the one
        // already covered by the root key.
        if cargo_home != root.join(".cargo") {
            for name in ["config", "config.toml"] {
                remaining(deadline).ok()?;
                if !missing(&cargo_home.join(name))? {
                    return None;
                }
            }
        }
    }
    Some(())
}

fn retention_key(
    config: &TrustedConfig,
    server: &ServerCommand,
    corpus: Option<[u8; 32]>,
    deadline: Instant,
) -> Option<RetentionKey> {
    let corpus = corpus?;
    let deadline = deadline.min(Instant::now() + KEY_BUDGET);
    external_config_clear(&config.root, server, deadline)?;
    local_retention_key(config, server, Some(corpus), deadline)
}

fn local_retention_key(
    config: &TrustedConfig,
    server: &ServerCommand,
    corpus: Option<[u8; 32]>,
    deadline: Instant,
) -> Option<RetentionKey> {
    let corpus = corpus?;
    remaining(deadline).ok()?;
    let root = &config.root;
    let root_stamp = FileStamp::from_metadata(&root.metadata().ok()?).ok()?;
    let project = configuration_digest(root, deadline)?;

    // Direct binary only for retention: a rustup shim or other symlink
    // may dispatch to a different toolchain with identical shim bytes.
    // Such explicit program paths still work, but are transient.
    let executable = config.program.canonicalize().ok()?;
    if path_to_file_uri(&executable)? != path_to_file_uri(&config.program)? {
        return None;
    }
    let bin_root = WorktreeRoot::new(executable.parent()?)?;
    let (executable_stamp, binary_digest) = file_digest(
        &bin_root,
        Path::new(executable.file_name()?),
        MAX_EXECUTABLE_BYTES,
        deadline,
    )?;
    let mut digest = Sha256::new();
    hash_part(&mut digest, b"astlens-rust-lease-v1");
    hash_part(&mut digest, root.as_os_str().as_encoded_bytes());
    hash_part(&mut digest, config.program.as_os_str().as_encoded_bytes());
    digest.update(corpus);
    digest.update(project);
    digest.update(binary_digest);
    for (name, value) in &server.env {
        hash_part(&mut digest, name.as_encoded_bytes());
        hash_part(&mut digest, value.as_encoded_bytes());
    }
    remaining(deadline).ok()?;
    if FileStamp::from_metadata(&root.metadata().ok()?).ok()? != root_stamp {
        return None;
    }
    Some(RetentionKey {
        digest: digest.finalize().into(),
        root_stamp,
        executable_stamp,
    })
}

struct IdleEntry<T> {
    key: RetentionKey,
    expires: Instant,
    session: T,
}

impl<T> IdleEntry<T> {
    fn matches(&self, key: Option<&RetentionKey>, now: Instant) -> bool {
        now < self.expires && key == Some(&self.key)
    }
}

struct IdlePool {
    slot: Mutex<Option<IdleEntry<RustSession>>>,
    changed: Condvar,
    worker: OnceLock<bool>,
    epoch: AtomicU64,
}

static IDLE: IdlePool = IdlePool {
    slot: Mutex::new(None),
    changed: Condvar::new(),
    worker: OnceLock::new(),
    epoch: AtomicU64::new(0),
};

impl IdlePool {
    fn lock(&self) -> MutexGuard<'_, Option<IdleEntry<RustSession>>> {
        self.slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn take(&self) -> Option<IdleEntry<RustSession>> {
        let entry = self.lock().take();
        self.changed.notify_one();
        entry
    }

    fn put(&'static self, entry: IdleEntry<RustSession>, epoch: u64) {
        if !*self.worker.get_or_init(|| {
            thread::Builder::new()
                .name("astlens-lsp-idle".into())
                .spawn(|| IDLE.reap())
                .is_ok()
        }) {
            // No reaper => no idle process.
            return;
        }
        let mut slot = self.lock();
        if self.epoch.load(Ordering::Acquire) != epoch {
            drop(slot);
            return;
        }
        let old = slot.replace(entry);
        drop(slot);
        self.changed.notify_one();
        drop(old);
    }

    // Exactly one reaper for the service, not one sleeping thread per
    // lease. Hold the mutex only while selecting the slot, never while
    // terminating a child process.
    fn reap(&self) {
        let mut slot = self.lock();
        loop {
            let Some(expires) = slot.as_ref().map(|entry| entry.expires) else {
                slot = self
                    .changed
                    .wait(slot)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                continue;
            };
            if let Some(wait) = expires
                .checked_duration_since(Instant::now())
                .filter(|wait| !wait.is_zero())
            {
                slot = self
                    .changed
                    .wait_timeout(slot, wait)
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .0;
                continue;
            }
            let expired = slot.take();
            drop(slot);
            drop(expired);
            slot = self.lock();
        }
    }
}

/// Stop the idle analyzer immediately on server shutdown or workspace root
/// change. An in-flight lease from the previous epoch cannot repopulate it.
pub fn clear_idle_session() {
    IDLE.epoch.fetch_add(1, Ordering::AcqRel);
    drop(IDLE.take());
}

// A passive readiness timeout alone can be parked; every other error is
// sticky for the whole lease, even if a later query succeeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeaseState {
    Healthy,
    Warming,
    Failed,
}

impl LeaseState {
    fn observe<T>(&mut self, result: &Result<T, AdapterError>) {
        if *self != Self::Failed {
            *self = match result {
                Ok(_) => Self::Healthy,
                Err(AdapterError::Warming) => Self::Warming,
                Err(_) => Self::Failed,
            };
        }
    }
}

fn idle_expiry(now: Instant, pending_since: Option<Instant>) -> Option<Instant> {
    // Do not turn repeated warming requests into an indefinitely retained
    // pending process. Once ready, an ordinary idle period starts afresh.
    let expires = pending_since.unwrap_or(now) + IDLE_TTL;
    (expires > now).then_some(expires)
}

fn idle_document_valid(open: bool, pending: bool) -> bool {
    // A warming session must retain its synchronized document. Healthy
    // sessions may keep bounded exact snapshots: the retained corpus key
    // is verified at every checkout, and every source digest is rechecked.
    !pending || open
}

/// A fresh per-request query budget and deadline over either a new or
/// identical, healthy idle analyzer. Dropping a lease without finishing
/// always terminates the process.
pub struct RustLease {
    session: RustSession,
    key: Option<RetentionKey>,
    corpus: Option<[u8; 32]>,
    reused: bool,
    resumed_warming: bool,
    state: LeaseState,
    epoch: u64,
}

impl RustLease {
    pub fn checkout(
        root: &Path,
        corpus_fingerprint: Option<[u8; 32]>,
        deadline: Instant,
    ) -> Result<Self, AdapterError> {
        let deadline = deadline.min(Instant::now() + MAX_SESSION_TIME);
        let epoch = IDLE.epoch.load(Ordering::Acquire);
        let config = match TrustedConfig::from_env(root) {
            Ok(config) => config,
            Err(error) => {
                // Revocation, root switch, or invalid configuration must
                // discard the idle session, even when no new one starts.
                drop(IDLE.take());
                return Err(error);
            }
        };
        let server = command(&config);
        let key = retention_key(&config, &server, corpus_fingerprint, deadline);
        let idle = IDLE.take();
        remaining(deadline)?;
        if let Some(mut entry) = idle {
            if entry.matches(key.as_ref(), Instant::now())
                && !entry.session.is_closed()
                && idle_document_valid(
                    !entry.session.open.is_empty(),
                    entry.session.pending_since.is_some(),
                )
            {
                entry.session.deadline = deadline;
                entry.session.definitions = 0;
                entry.session.check_ready_on_query = true;
                let state = if entry.session.pending_since.is_some() {
                    LeaseState::Warming
                } else {
                    LeaseState::Healthy
                };
                return Ok(Self {
                    session: entry.session,
                    key,
                    corpus: corpus_fingerprint,
                    reused: true,
                    resumed_warming: state == LeaseState::Warming,
                    state,
                    epoch,
                });
            }
            drop(entry);
        }
        let session = RustSession::start_with(config, server, deadline)?;
        Ok(Self {
            session,
            key,
            corpus: corpus_fingerprint,
            reused: false,
            resumed_warming: false,
            state: LeaseState::Healthy,
            epoch,
        })
    }

    pub fn reused(&self) -> bool {
        self.reused
    }

    pub fn resumed_warming(&self) -> bool {
        self.resumed_warming
    }

    pub fn definition(
        &mut self,
        path: &Path,
        source: &str,
        byte_offset: usize,
        deadline: Instant,
    ) -> Result<Option<DefinitionLocation>, AdapterError> {
        let result = self.session.definition(path, source, byte_offset, deadline);
        self.state.observe(&result);
        result
    }

    pub fn finish(self, healthy: bool, deadline: Instant) -> Result<(), AdapterError> {
        let Self {
            mut session,
            key,
            corpus,
            state,
            epoch,
            ..
        } = self;
        let Some(key) =
            key.filter(|_| healthy && state != LeaseState::Failed && !session.is_closed())
        else {
            return Ok(()); // Drop terminates transient or unhealthy sessions.
        };
        // The caller reserves a small portion of the overall map deadline
        // for cleanup/revalidation after the query deadline has elapsed.
        match state {
            LeaseState::Healthy => {
                // Keep the bounded synchronized snapshots, but settle any
                // queued state before parking a healthy process.
                session
                    .client
                    .wait_for_rust_analyzer_ready(remaining(deadline)?)?;
            }
            LeaseState::Warming => {
                // No semantic RPC is outstanding. Closing/reopening here
                // could restart indexing; preserve the pending document and
                // let the next lease poll readiness. Any failed identity
                // check below still drops the entire process.
                if session.pending_since.is_none() || session.open.is_empty() {
                    return Ok(());
                }
            }
            LeaseState::Failed => return Ok(()),
        }
        let config = TrustedConfig::from_env(&session.root)?;
        let server = command(&config);
        let current = retention_key(&config, &server, corpus, deadline);
        if current.as_ref() == Some(&key)
            && !session.is_closed()
            && idle_document_valid(!session.open.is_empty(), session.pending_since.is_some())
            && let Some(expires) = idle_expiry(Instant::now(), session.pending_since)
        {
            IDLE.put(
                IdleEntry {
                    key,
                    expires,
                    session,
                },
                epoch,
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configured() -> (tempfile::TempDir, TrustedConfig, ServerCommand) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='fixture'\nversion='0.1.0'\n",
        )
        .unwrap();
        let binary = root.join("rust-analyzer");
        fs::write(&binary, b"server-v1").unwrap();
        let config = TrustedConfig::from_inputs(
            &root,
            Some(root.clone().into_os_string()),
            Some(binary.into_os_string()),
            &[],
        )
        .unwrap();
        let server = ServerCommand {
            program: config.program.clone(),
            cwd: root,
            args: Vec::new(),
            env: Vec::new(),
        };
        (temp, config, server)
    }

    fn key(
        config: &TrustedConfig,
        server: &ServerCommand,
        corpus: Option<[u8; 32]>,
    ) -> Option<RetentionKey> {
        // These tests use isolated synthetic root config and deliberately
        // ignore the machine-specific external Cargo config discriminator.
        local_retention_key(
            config,
            server,
            corpus,
            Instant::now() + Duration::from_secs(1),
        )
    }

    #[test]
    fn passive_warming_is_not_healthy_and_rpc_errors_are_sticky() {
        let mut state = LeaseState::Healthy;
        state.observe(&Err::<(), _>(AdapterError::Warming));
        assert_eq!(state, LeaseState::Warming);
        state.observe(&Ok(()));
        assert_eq!(state, LeaseState::Healthy);
        state.observe(&Err::<(), _>(AdapterError::Timeout));
        assert_eq!(state, LeaseState::Failed);
        state.observe(&Err::<(), _>(AdapterError::Warming));
        state.observe(&Ok(()));
        assert_eq!(state, LeaseState::Failed);
    }

    #[test]
    fn pending_document_requires_pending_state_and_has_fixed_expiry() {
        assert!(idle_document_valid(true, true));
        assert!(idle_document_valid(false, false));
        assert!(idle_document_valid(true, false));
        assert!(!idle_document_valid(false, true));
        let now = Instant::now();
        let later = now + Duration::from_secs(10);
        assert_eq!(idle_expiry(later, Some(now)), Some(now + IDLE_TTL));
        assert_eq!(idle_expiry(now + IDLE_TTL, Some(now)), None);
        assert_eq!(idle_expiry(later, None), Some(later + IDLE_TTL));
    }

    #[test]
    fn idle_matching_requires_exact_key_and_unexpired_lease() {
        let (_temp, config, server) = configured();
        let first = key(&config, &server, Some([1; 32])).unwrap();
        let other = key(&config, &server, Some([2; 32])).unwrap();
        let now = Instant::now();
        let entry = IdleEntry {
            key: first.clone(),
            expires: now + IDLE_TTL,
            session: (),
        };
        assert!(entry.matches(Some(&first), now));
        assert!(!entry.matches(Some(&other), now));
        assert!(!entry.matches(None, now));
        assert!(!entry.matches(Some(&first), now + IDLE_TTL));
        assert!(key(&config, &server, None).is_none());
    }

    #[test]
    fn configuration_content_presence_and_binary_changes_invalidate() {
        let (_temp, config, server) = configured();
        let before = key(&config, &server, Some([0; 32])).unwrap();
        fs::write(config.root.join("Cargo.lock"), "version=3").unwrap();
        let added = key(&config, &server, Some([0; 32])).unwrap();
        assert!(before != added);
        fs::write(config.root.join("Cargo.lock"), "version=4").unwrap();
        let changed = key(&config, &server, Some([0; 32])).unwrap();
        assert!(added != changed);
        fs::write(&config.program, b"server-v2").unwrap();
        assert!(changed != key(&config, &server, Some([0; 32])).unwrap());
    }

    #[test]
    fn same_length_rewrite_with_restored_mtime_invalidates_retention() {
        let (_temp, config, server) = configured();
        let before = key(&config, &server, Some([0; 32])).unwrap();
        let modified = fs::metadata(&config.program).unwrap().modified().unwrap();
        fs::write(&config.program, b"server-v2").unwrap();
        File::options()
            .write(true)
            .open(&config.program)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let after = key(&config, &server, Some([0; 32])).unwrap();
        assert_ne!(before.digest, after.digest);
    }

    #[test]
    fn missing_root_or_unknown_configuration_refuse_retention() {
        let (_temp, config, _server) = configured();
        let deadline = || Instant::now() + Duration::from_secs(1);
        fs::write(config.root.join("rust-project.json"), "{}").unwrap();
        assert!(configuration_digest(&config.root, deadline()).is_none());
        fs::remove_file(config.root.join("rust-project.json")).unwrap();
        fs::write(
            config.root.join("Cargo.lock"),
            vec![0; MAX_CONFIG_BYTES as usize + 1],
        )
        .unwrap();
        assert!(configuration_digest(&config.root, deadline()).is_none());
        fs::remove_file(config.root.join("Cargo.lock")).unwrap();
        fs::remove_file(config.root.join("Cargo.toml")).unwrap();
        assert!(configuration_digest(&config.root, deadline()).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_configuration_is_not_absence_or_content() {
        let (_temp, config, _server) = configured();
        std::os::unix::fs::symlink("missing", config.root.join("rust-toolchain")).unwrap();
        assert!(
            configuration_digest(&config.root, Instant::now() + Duration::from_secs(1)).is_none()
        );
        fs::remove_file(config.root.join("rust-toolchain")).unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), config.root.join(".cargo")).unwrap();
        assert!(
            configuration_digest(&config.root, Instant::now() + Duration::from_secs(1)).is_none()
        );
    }
}
