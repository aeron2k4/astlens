//! One process-wide workspace session; trusted offline metadata and a complete
//! freshness fence establish authority. Scope and AST corpus never key reuse.
use super::*;
use crate::index::{stamp::FileStamp, worktree::WorktreeRoot};
use crate::lsp::session::{
    Reservation, SessionIdentity, SessionLimits, SessionManager, SessionState,
};
use crate::lsp::watch::{IdleEdit, WorkspaceWatch};
use crate::lsp::workspace::{MetadataToolchain, ResolvedWorkspace, WorkspaceResolver};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, TryLockError, mpsc};
use std::thread;

const MAX_EXECUTABLE_BYTES: u64 = 256 * 1024 * 1024;
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Toolchain {
    pub(super) cargo: PathBuf,
    pub(super) rustc: PathBuf,
    pub(super) cargo_home: PathBuf,
}
impl Toolchain {
    fn from_env() -> Result<Self, AdapterError> {
        let required = |key: &str| {
            std::env::var_os(key)
                .map(PathBuf::from)
                .ok_or(AdapterError::Disabled)
        };
        let tools = Self {
            cargo: required("ASTLENS_LSP_CARGO")?,
            rustc: required("ASTLENS_LSP_RUSTC")?,
            cargo_home: required("ASTLENS_LSP_CARGO_HOME")?,
        };
        if !tools.cargo.is_file()
            || !tools.rustc.is_file()
            || !tools.cargo_home.is_dir()
            || tools.cargo.parent() != tools.rustc.parent()
            || [&tools.cargo, &tools.rustc, &tools.cargo_home]
                .iter()
                .any(|p| p.canonicalize().ok().as_deref() != Some(p.as_path()))
            || !tools.home_clear()
        {
            return Err(AdapterError::InvalidConfig);
        }
        Ok(tools)
    }
    fn home_clear(&self) -> bool {
        ["config", "config.toml", "credentials", "credentials.toml"]
            .iter()
            .all(|name| missing(&self.cargo_home.join(name)))
    }
}
fn missing(path: &Path) -> bool {
    matches!(path.symlink_metadata(),Err(e) if e.kind()==ErrorKind::NotFound)
}
fn binary_digest(path: &Path, deadline: Instant) -> Option<[u8; 32]> {
    let anchor = WorktreeRoot::new(path.parent()?)?;
    let relative = Path::new(path.file_name()?);
    let mut file: File = anchor.open(relative)?;
    let before = FileStamp::from_metadata(&file.metadata().ok()?).ok()?;
    if before.len > MAX_EXECUTABLE_BYTES {
        return None;
    }
    let mut digest = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0; 32 * 1024];
    loop {
        remaining(deadline).ok()?;
        let n = file.read(&mut buffer).ok()?;
        if n == 0 {
            break;
        }
        total = total.checked_add(n as u64)?;
        if total > before.len {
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
    Some(digest.finalize().into())
}
fn hash_part(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}
fn config_absent_above(root: &Path) -> bool {
    root.ancestors().skip(1).all(|ancestor| {
        let cargo = ancestor.join(".cargo");
        (missing(&cargo)
            || fs::symlink_metadata(&cargo)
                .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink()))
            && [
                "Cargo.toml",
                ".cargo/config",
                ".cargo/config.toml",
                "rust-toolchain",
                "rust-toolchain.toml",
            ]
            .iter()
            .all(|name| missing(&ancestor.join(name)))
    })
}
// Bound resolver startup by the remaining request budget.
fn resolve_before(
    resolver: &WorkspaceResolver,
    source: &Path,
    tools: &MetadataToolchain,
    deadline: Instant,
) -> Result<ResolvedWorkspace, AdapterError> {
    let wait = remaining(deadline)?;
    let cancelled = AtomicBool::new(false);
    thread::scope(|scope| {
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let cancel = &cancelled;
        let timer = thread::Builder::new()
            .name("astlens-metadata-deadline".into())
            .spawn_scoped(scope, move || {
                if done_rx.recv_timeout(wait).is_err() {
                    cancel.store(true, Ordering::Release);
                }
            })
            .map_err(|_| AdapterError::Transport)?;
        let resolved = resolver.resolve(source, tools, &cancelled);
        let _ = done_tx.send(());
        let _ = timer.join();
        remaining(deadline)?;
        resolved.map_err(|_| AdapterError::InvalidWorkspace)
    })
}
struct Authority {
    service_epoch: u64,
    trusted: TrustedConfig,
    tools: Toolchain,
    resolved: ResolvedWorkspace,
    identity: SessionIdentity,
    watch: Mutex<WorkspaceWatch>,
}
impl Authority {
    fn build(
        trusted: TrustedConfig,
        tools: Toolchain,
        service_epoch: u64,
        scope: &Path,
        source: &Path,
        deadline: Instant,
    ) -> Result<Self, AdapterError> {
        let mut watch = WorkspaceWatch::build(
            &trusted.root,
            &[&trusted.program, &tools.cargo, &tools.rustc],
            Some(&tools.cargo_home),
            deadline,
        )
        .ok_or(AdapterError::Unsupported)?;
        let resolver =
            WorkspaceResolver::new(trusted.root.clone(), scope.to_owned(), tools.cargo.clone())
                .map_err(|_| AdapterError::InvalidWorkspace)?;
        let metadata_tools = MetadataToolchain::new(tools.rustc.clone(), tools.cargo_home.clone())
            .map_err(|_| AdapterError::InvalidConfig)?;
        let resolved = resolve_before(&resolver, source, &metadata_tools, deadline)?;
        // Metadata --no-deps cannot prove transitive nonmember local graphs.
        if resolved
            .dependency_manifests
            .iter()
            .any(|p| !resolved.manifests.contains(p))
        {
            return Err(AdapterError::Unsupported);
        }
        let binary =
            binary_digest(&trusted.program, deadline).ok_or(AdapterError::InvalidConfig)?;
        let mut config = Sha256::new();
        config.update(resolved.config_fingerprint);
        config.update(binary_digest(&tools.cargo, deadline).ok_or(AdapterError::InvalidConfig)?);
        config.update(binary_digest(&tools.rustc, deadline).ok_or(AdapterError::InvalidConfig)?);
        for p in [&tools.cargo, &tools.rustc, &tools.cargo_home] {
            hash_part(&mut config, p.as_os_str().as_encoded_bytes());
        }
        let profile = Profile::enabled()?;
        hash_part(&mut config, settings_for(profile).to_string().as_bytes());
        config.update(profile.rss_mib.to_le_bytes());
        config.update(profile.idle_secs.to_le_bytes());
        let mut authority = Sha256::new();
        hash_part(&mut authority, trusted.root.as_os_str().as_encoded_bytes());
        hash_part(
            &mut authority,
            trusted.program.as_os_str().as_encoded_bytes(),
        );
        let identity = SessionIdentity::new(
            "rust".into(),
            resolved.workspace_root.clone(),
            trusted.program.clone(),
            binary,
            config.finalize().into(),
            authority.finalize().into(),
        )
        .ok_or(AdapterError::InvalidConfig)?;
        if !watch.quiet() || !tools.home_clear() || !config_absent_above(&trusted.root) {
            return Err(AdapterError::Stale);
        }
        Ok(Self {
            service_epoch,
            trusted,
            tools,
            resolved,
            identity,
            watch: Mutex::new(watch),
        })
    }
    fn config_current(&self, scope: &Path) -> bool {
        TrustedConfig::from_env(scope).ok().as_ref() == Some(&self.trusted)
            && Toolchain::from_env().ok().as_ref() == Some(&self.tools)
            && config_absent_above(&self.trusted.root)
    }
    fn current(&self, scope: &Path) -> bool {
        self.config_current(scope) && self.watch.lock().is_ok_and(|mut watch| watch.quiet())
    }
    fn idle_edit(&self, known: &[KnownDocument]) -> IdleEdit {
        self.watch
            .lock()
            .map_or(IdleEdit::Invalid, |mut watch| watch.idle_edit(known))
    }
    fn covers_source(&self, scope: &Path, source: &Path) -> bool {
        let Ok(resolver) = WorkspaceResolver::new(
            self.trusted.root.clone(),
            scope.to_owned(),
            self.tools.cargo.clone(),
        ) else {
            return false;
        };
        resolver
            .discover_manifest(source)
            .is_ok_and(|p| self.resolved.manifests.contains(&p))
    }
    fn server(&self) -> Result<(TrustedConfig, ServerCommand), AdapterError> {
        let root = self.resolved.workspace_root.clone();
        let root_uri = path_to_file_uri(&root).ok_or(AdapterError::InvalidWorkspace)?;
        let config = TrustedConfig {
            root,
            root_uri,
            program: self.trusted.program.clone(),
        };
        let server = command(&config, &self.tools)?;
        Ok((config, server))
    }
}
struct Service {
    manager: SessionManager<RustSession>,
    authority: Mutex<Option<Arc<Authority>>>,
}
impl Service {
    fn track_idle<T>(&self, action: impl FnOnce() -> T) -> T {
        let marker = self.manager.idle_marker(RustSession::resource_trip);
        let result = action();
        if let Some((identity, trip)) = marker
            && trip.failure().is_some()
        {
            self.manager
                .record_resource_failure(identity, Instant::now());
        }
        result
    }
    fn select(&self, identity: Option<SessionIdentity>) {
        self.track_idle(|| self.manager.select(identity));
    }
    fn reap(&self, now: Instant) -> SessionState {
        self.track_idle(|| self.manager.reap(now))
    }
    fn checkout(
        &self,
        now: Instant,
        readiness: bool,
    ) -> Result<Reservation<RustSession>, SessionState> {
        self.track_idle(|| self.manager.checkout(now, readiness))
    }
}
static SERVICE: OnceLock<Service> = OnceLock::new();
// Independent of lazy service creation: root switch and EOF must also
// revoke requests that have not yet reached semantic execution.
static WORKSPACE_EPOCH: AtomicU64 = AtomicU64::new(0);
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
pub fn semantic_epoch() -> u64 {
    WORKSPACE_EPOCH.load(Ordering::Acquire)
}
pub fn invalidate_workspace_epoch() {
    WORKSPACE_EPOCH.fetch_add(1, Ordering::AcqRel);
}

static REAPER: OnceLock<bool> = OnceLock::new();

// Until real peers provide a version-bound causal barrier reliably, an
// ordinary disk edit keeps the conservative default (immediate restart).
fn incremental_edits_enabled_value(value: Option<&std::ffi::OsStr>) -> bool {
    value == Some(std::ffi::OsStr::new("1"))
}

fn incremental_edits_enabled() -> bool {
    incremental_edits_enabled_value(std::env::var_os("ASTLENS_LSP_INCREMENTAL_EDITS").as_deref())
}

fn service() -> &'static Service {
    SERVICE.get_or_init(|| Service {
        manager: SessionManager::new(SessionLimits {
            idle: Profile::enabled().expect("enabled profile").idle(),
            ..SessionLimits::default()
        }),
        authority: Mutex::new(None),
    })
}
fn ensure_reaper() -> bool {
    *REAPER.get_or_init(|| {
        thread::Builder::new()
            .name("astlens-lsp-idle".into())
            .spawn(|| {
                loop {
                    thread::sleep(Duration::from_secs(1));
                    let service = service();
                    // Preserve lock order authority -> lifecycle.
                    if let Ok(mut authority) = service.authority.try_lock() {
                        let now = Instant::now();
                        service
                            .manager
                            .retire_failed_idle(now, RustSession::resource_error);
                        let state = service.reap(now);
                        // A Ready owned idle process has no in-flight reply.
                        // Preserve its queued events for exclusive checkout
                        // classification. Other states remain fail-closed.
                        if authority.as_ref().is_some_and(|a| {
                            a.service_epoch != semantic_epoch()
                                || !a.config_current(&a.trusted.root)
                                || ((state != SessionState::Ready || !incremental_edits_enabled())
                                    && !a.current(&a.trusted.root))
                        }) {
                            service.select(None);
                            *authority = None;
                        }
                        if state == SessionState::Disabled {
                            *authority = None;
                        }
                        if matches!(
                            state,
                            SessionState::Disabled
                                | SessionState::Stopped
                                | SessionState::Backoff
                                | SessionState::Stale
                        ) && !service.manager.has_slot()
                        {
                            super::definition::clear_syntax_cache();
                        }
                    }
                }
            })
            .is_ok()
    })
}
pub fn clear_idle_session() {
    invalidate_workspace_epoch();
    super::definition::clear_syntax_cache();
    if let Some(service) = SERVICE.get() {
        service
            .manager
            .retire_failed_idle(Instant::now(), RustSession::resource_error);
        service.select(None);
        if let Ok(mut authority) = service.authority.try_lock() {
            *authority = None;
        }
    }
}
#[derive(Default)]
struct WarmState {
    worker: Option<thread::JoinHandle<()>>,
    failure: Option<(u64, Instant, AdapterError)>,
}
static WARM: OnceLock<Mutex<WarmState>> = OnceLock::new();
fn warm_state() -> &'static Mutex<WarmState> {
    WARM.get_or_init(|| Mutex::new(WarmState::default()))
}

fn schedule_warmup(
    root: &Path,
    scope: &Path,
    source: &Path,
    epoch: u64,
) -> Result<RustLease, AdapterError> {
    // Fast trust check: no child starts if explicit trust is absent.
    TrustedConfig::from_env(scope)?;
    if SHUTTING_DOWN.load(Ordering::Acquire) || semantic_epoch() != epoch {
        return Err(AdapterError::Stale);
    }
    let mut state = warm_state().try_lock().map_err(|e| match e {
        TryLockError::WouldBlock => AdapterError::Warming,
        TryLockError::Poisoned(_) => AdapterError::Transport,
    })?;
    if SHUTTING_DOWN.load(Ordering::Acquire) || semantic_epoch() != epoch {
        return Err(AdapterError::Stale);
    }
    if state
        .worker
        .as_ref()
        .is_some_and(|worker| !worker.is_finished())
    {
        return Err(AdapterError::Warming);
    }
    if let Some(worker) = state.worker.take() {
        let _ = worker.join();
    }
    if let Some((previous, until, error)) = state.failure
        && previous == epoch
        && Instant::now() < until
    {
        return Err(error);
    }
    state.failure = None;
    let root = root.to_owned();
    let scope = scope.to_owned();
    let source = source.to_owned();
    state.worker = Some(
        thread::Builder::new()
            .name("astlens-lsp-warm".into())
            .spawn(move || {
                let result = warm_background(&root, &scope, &source, epoch);
                if let Err(error) = result
                    && let Ok(mut state) = warm_state().lock()
                {
                    // A root change supersedes this failure. Other failures
                    // are sticky briefly, preventing repeated cold metadata or
                    // startup when every map arrives while the peer is invalid.
                    let delay = match error {
                        AdapterError::Busy | AdapterError::Stale => Duration::from_secs(1),
                        _ => Duration::from_secs(60),
                    };
                    state.failure = Some((epoch, Instant::now() + delay, error));
                }
            })
            .map_err(|_| AdapterError::Transport)?,
    );
    Err(AdapterError::Warming)
}

fn warm_background(
    root: &Path,
    scope: &Path,
    source: &Path,
    epoch: u64,
) -> Result<(), AdapterError> {
    let until = Instant::now() + SessionLimits::default().startup;
    let mut generation = None;
    loop {
        if SHUTTING_DOWN.load(Ordering::Acquire) || semantic_epoch() != epoch {
            return Err(AdapterError::Stale);
        }
        remaining(until)?;
        if !super::definition::visible(root, source) {
            return Err(AdapterError::Stale);
        }
        let deadline = until.min(Instant::now() + MAX_SESSION_TIME);
        let mut lease =
            RustLease::checkout_internal(scope, source, deadline, Some(epoch), generation)?;
        let current = lease.generation();
        if generation.is_some_and(|old| old != current) {
            let _ = lease.finish(false, deadline);
            return Err(AdapterError::Stale);
        }
        generation = Some(current);
        let query_until = deadline
            .checked_sub(Duration::from_millis(100))
            .ok_or(AdapterError::Timeout)?;
        let result = lease.warm_document(root, source, query_until);
        let pending = result == Err(AdapterError::Warming);
        let finished = lease.finish(result.is_ok() || pending, deadline);
        if pending {
            finished?;
            thread::sleep(Duration::from_millis(25));
        } else {
            result?;
            return finished;
        }
    }
}

/// MCP exit (not a root switch) waits for the one background warm job to
/// relinquish its owned child before process teardown. The job's request
/// deadlines and revoked epoch remain bounded; no new work is admitted.
pub fn shutdown_sessions() {
    SHUTTING_DOWN.store(true, Ordering::Release);
    clear_idle_session();
    let worker = WARM.get().and_then(|state| {
        state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .worker
            .take()
    });
    if let Some(worker) = worker {
        let _ = worker.join();
    }
    clear_idle_session();
}

fn adapter_state(state: SessionState) -> AdapterError {
    match state {
        SessionState::Disabled => AdapterError::Disabled,
        SessionState::Starting | SessionState::Indexing => AdapterError::Warming,
        SessionState::Busy => AdapterError::Busy,
        SessionState::Backoff => AdapterError::Backoff,
        SessionState::Stale | SessionState::Stopped | SessionState::Ready => AdapterError::Stale,
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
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
// Exact post-RPC/final gate, shared with deterministic in-flight tests.
fn generation_fresh<S>(
    manager: &SessionManager<S>,
    reservation: &Reservation<S>,
    evidence_fence: impl FnOnce() -> bool,
) -> bool {
    if reservation.is_current(Instant::now())
        && evidence_fence()
        && reservation.is_current(Instant::now())
    {
        return true;
    }
    manager.invalidate_if(reservation.stamp());
    false
}
pub struct RustLease {
    reservation: Reservation<RustSession>,
    authority: Arc<Authority>,
    scope: PathBuf,
    reused: bool,
    resumed_warming: bool,
    synchronized_edit: bool,
    state: LeaseState,
    resource_failed: Option<AdapterError>,
    trip: Trip,
}
impl RustLease {
    pub(crate) fn checkout_at_epoch(
        scope: &Path,
        source: &Path,
        deadline: Instant,
        epoch: u64,
    ) -> Result<Self, AdapterError> {
        Self::checkout_internal(scope, source, deadline, Some(epoch), None)
    }

    fn checkout_internal(
        scope: &Path,
        source: &Path,
        deadline: Instant,
        expected_epoch: Option<u64>,
        expected_generation: Option<u64>,
    ) -> Result<Self, AdapterError> {
        Profile::enabled()?;
        if SHUTTING_DOWN.load(Ordering::Acquire) {
            return Err(AdapterError::Stale);
        }
        if quarantined() {
            return Err(AdapterError::ResourceEscape);
        }
        let deadline = deadline.min(Instant::now() + MAX_SESSION_TIME);
        remaining(deadline)?;
        let service = service();
        let mut cached = service.authority.try_lock().map_err(|e| match e {
            TryLockError::WouldBlock => AdapterError::Busy,
            TryLockError::Poisoned(_) => AdapterError::Transport,
        })?;
        if expected_generation.is_some_and(|generation| !service.manager.has_generation(generation))
        {
            return Err(AdapterError::Stale);
        }
        if let Some(error) = service
            .manager
            .retire_failed_idle(Instant::now(), RustSession::resource_error)
        {
            return Err(error);
        }
        let epoch = semantic_epoch();
        if SHUTTING_DOWN.load(Ordering::Acquire) || expected_epoch.is_some_and(|e| e != epoch) {
            return Err(AdapterError::Stale);
        }
        if expected_generation.is_some() && service.reap(Instant::now()) == SessionState::Ready {
            // A direct request completed readiness while the warm worker
            // was parked. Do not touch/rebind that now-ready process.
            return Err(AdapterError::Busy);
        }
        let trusted = TrustedConfig::from_env(scope).inspect_err(|_| {
            service.select(None);
            *cached = None;
        })?;
        let tools = Toolchain::from_env().inspect_err(|_| {
            service.select(None);
            *cached = None;
        })?;
        if cached.as_ref().is_some_and(|a| {
            a.service_epoch != epoch
                || a.trusted != trusted
                || a.tools != tools
                || !a.config_current(scope)
                || !a.covers_source(scope, source)
        }) {
            service.select(None);
            *cached = None;
        }
        let mut prepared = None;
        let mut synchronized_edit = false;
        if let Some(authority) = cached.as_ref().cloned() {
            let now = Instant::now();
            if service.reap(now) == SessionState::Ready && incremental_edits_enabled() {
                // Reserve before consuming any events. No mutable access to
                // the process, reaper or other requester can race this idle
                // classification while the authority lock is held.
                let mut candidate = service.checkout(now, false).map_err(adapter_state)?;
                let known = candidate
                    .session(Instant::now())
                    .ok_or(AdapterError::Stale)?
                    .known_documents();
                match authority.idle_edit(&known) {
                    IdleEdit::Quiet => {
                        if !candidate.is_current(Instant::now()) || !authority.current(scope) {
                            service.manager.invalidate_if(candidate.stamp());
                            return Err(AdapterError::Stale);
                        }
                        prepared = Some(candidate);
                    }
                    IdleEdit::Changed(path) => {
                        let result = (|| {
                            if !candidate.rebind_idle_for_sync(Instant::now()) {
                                return Err(AdapterError::Stale);
                            }
                            let edit = candidate
                                .session_mut(Instant::now())
                                .ok_or(AdapterError::Stale)?
                                .capture_idle_edit(&path, deadline)?;
                            // Verify all queued changes after the confined
                            // read and before touching the analyzer.
                            if !generation_fresh(&service.manager, &candidate, || {
                                authority.service_epoch == semantic_epoch()
                                    && authority.current(scope)
                            }) {
                                return Err(AdapterError::Stale);
                            }
                            candidate
                                .session_mut(Instant::now())
                                .ok_or(AdapterError::Stale)?
                                .apply_idle_edit(edit, deadline)?;
                            if !generation_fresh(&service.manager, &candidate, || {
                                authority.service_epoch == semantic_epoch()
                                    && authority.current(scope)
                            }) || !candidate.mark_ready(Instant::now())
                            {
                                return Err(AdapterError::Stale);
                            }
                            Ok(())
                        })();
                        // The consumed event cannot be forgotten. Every
                        // failure retires this process and drops authority;
                        // the next call must establish a fresh generation.
                        if let Err(error) = result {
                            if is_resource_failure(error) {
                                candidate.resource_failure(Instant::now());
                            } else {
                                service.manager.invalidate_if(candidate.stamp());
                                drop(candidate);
                            }
                            service.select(None);
                            *cached = None;
                            return Err(error);
                        }
                        synchronized_edit = true;
                        prepared = Some(candidate);
                    }
                    IdleEdit::Invalid => {
                        service.manager.invalidate_if(candidate.stamp());
                        drop(candidate);
                        service.select(None);
                        *cached = None;
                    }
                }
            } else if !authority.current(scope) {
                service.select(None);
                *cached = None;
            }
        }
        if cached.is_none() {
            if expected_generation.is_some() {
                return Err(AdapterError::Stale);
            }
            if service.manager.has_slot() {
                return Err(AdapterError::Busy);
            }
            if !ensure_reaper() {
                return Err(AdapterError::Transport);
            }
            let authority = Authority::build(trusted, tools, epoch, scope, source, deadline)?;
            if authority.service_epoch != semantic_epoch() || !authority.current(scope) {
                return Err(AdapterError::Stale);
            }
            service.select(Some(authority.identity.clone()));
            *cached = Some(Arc::new(authority));
        }
        let authority = cached.as_ref().expect("established authority").clone();
        if authority.service_epoch != semantic_epoch() {
            service.select(None);
            *cached = None;
            return Err(AdapterError::Stale);
        }
        let now = Instant::now();
        let mut state = service.reap(now);
        let reused =
            prepared.is_some() || matches!(state, SessionState::Ready | SessionState::Indexing);
        let resumed_warming = prepared.is_none() && state == SessionState::Indexing;
        if prepared.is_none() && matches!(state, SessionState::Stopped | SessionState::Stale) {
            if expected_generation.is_some()
                || SHUTTING_DOWN.load(Ordering::Acquire)
                || semantic_epoch() != epoch
            {
                return Err(AdapterError::Stale);
            }
            let mut start = service.manager.start(now).map_err(adapter_state)?;
            let (config, server) = authority.server()?;
            let session = match RustSession::start_with(config, server, deadline) {
                Ok(session) => session,
                Err(error) => {
                    if is_resource_failure(error) {
                        start.resource_failure(Instant::now());
                    }
                    return Err(error);
                }
            };
            if start.attach(session).is_err()
                || authority.service_epoch != semantic_epoch()
                || !authority.current(scope)
            {
                return Err(AdapterError::Stale);
            }
            if !start.release(Instant::now(), false) {
                return Err(AdapterError::Stale);
            }
            state = SessionState::Indexing;
        }
        let mut reservation = if let Some(prepared) = prepared {
            prepared
        } else {
            service
                .checkout(
                    Instant::now(),
                    match state {
                        SessionState::Indexing => true,
                        SessionState::Ready => false,
                        other => return Err(adapter_state(other)),
                    },
                )
                .map_err(adapter_state)?
        };
        let session = reservation
            .session_mut(Instant::now())
            .ok_or(AdapterError::Stale)?;
        if let Some(error) = session.resource_error() {
            reservation.resource_failure(Instant::now());
            return Err(error);
        }
        if session.is_closed() {
            reservation.resource_failure(Instant::now());
            return Err(AdapterError::Transport);
        }
        let trip = session.resource_trip();
        session.deadline = deadline;
        session.query_window = MIN_QUERY_WINDOW;
        session.definitions = 0;
        session.check_ready_on_query = true;
        Ok(Self {
            reservation,
            authority,
            scope: scope.to_owned(),
            reused,
            resumed_warming,
            synchronized_edit,
            state: LeaseState::Warming,
            resource_failed: None,
            trip,
        })
    }
    /// Hybrid maps may borrow an already-Ready peer only. No cold
    /// metadata, executable hashing, startup or edit acknowledgement waits
    /// run on the caller. A single background worker warms explicit focus.
    pub fn checkout_hybrid(
        root: &Path,
        scope: &Path,
        source: &Path,
        deadline: Instant,
        epoch: u64,
    ) -> Result<Self, AdapterError> {
        Profile::enabled()?;
        if quarantined() {
            return Err(AdapterError::ResourceEscape);
        }
        if semantic_epoch() != epoch || SHUTTING_DOWN.load(Ordering::Acquire) {
            return Err(AdapterError::Stale);
        }
        match Self::checkout_ready(scope, source, deadline, epoch) {
            Err(AdapterError::Warming | AdapterError::Stale) => {
                schedule_warmup(root, scope, source, epoch)
            }
            other => other,
        }
    }
    fn checkout_ready(
        scope: &Path,
        source: &Path,
        deadline: Instant,
        epoch: u64,
    ) -> Result<Self, AdapterError> {
        remaining(deadline)?;
        let service = service();
        if SHUTTING_DOWN.load(Ordering::Acquire) {
            return Err(AdapterError::Stale);
        }
        let cached = service.authority.try_lock().map_err(|e| match e {
            TryLockError::WouldBlock => AdapterError::Busy,
            TryLockError::Poisoned(_) => AdapterError::Transport,
        })?;
        let Some(authority) = cached.as_ref().cloned() else {
            return Err(AdapterError::Warming);
        };
        if let Some(error) = service
            .manager
            .retire_failed_idle(Instant::now(), RustSession::resource_error)
        {
            return Err(error);
        }
        if semantic_epoch() != epoch {
            return Err(AdapterError::Stale);
        }
        let state = service.reap(Instant::now());
        if state != SessionState::Ready {
            return Err(match state {
                SessionState::Stopped | SessionState::Stale | SessionState::Disabled => {
                    AdapterError::Warming
                }
                other => adapter_state(other),
            });
        }
        if authority.service_epoch != epoch
            || !authority.current(scope)
            || !authority.covers_source(scope, source)
        {
            // The background/direct path retires or synchronizes. Never
            // consume edit acknowledgement time on the map request.
            return Err(AdapterError::Stale);
        }
        remaining(deadline)?;
        let mut reservation = service
            .checkout(Instant::now(), false)
            .map_err(adapter_state)?;
        let session = reservation
            .session_mut(Instant::now())
            .ok_or(AdapterError::Stale)?;
        if let Some(error) = session.resource_error() {
            reservation.resource_failure(Instant::now());
            return Err(error);
        }
        if session.is_closed() {
            reservation.resource_failure(Instant::now());
            return Err(AdapterError::Transport);
        }
        let trip = session.resource_trip();
        session.deadline = deadline;
        session.query_window = Duration::from_millis(25);
        session.definitions = 0;
        session.check_ready_on_query = true;
        Ok(Self {
            reservation,
            authority,
            scope: scope.to_owned(),
            reused: true,
            resumed_warming: false,
            synchronized_edit: false,
            state: LeaseState::Healthy,
            resource_failed: None,
            trip,
        })
    }

    /// Background work synchronizes an approved focused source and confirms
    /// readiness, but never sends a definition RPC or returns semantic evidence.
    fn warm_document(
        &mut self,
        root: &Path,
        path: &Path,
        deadline: Instant,
    ) -> Result<(), AdapterError> {
        let result = (|| {
            if let Some(error) = trip_error(&self.trip) {
                return Err(error);
            }
            if !self.fresh()
                || !self.authority.covers_source(&self.scope, path)
                || !super::definition::visible(root, path)
            {
                return Err(AdapterError::Stale);
            }
            let (source, _) =
                read_open_snapshot(&self.authority.resolved.workspace_root, path, deadline)?;
            if !self.fresh() || !self.reservation.begin_indexing(Instant::now()) {
                return Err(AdapterError::Stale);
            }
            let session = self
                .reservation
                .session_mut(Instant::now())
                .ok_or(AdapterError::Stale)?;
            session.prepare_definition(path, &source, 0, deadline)?;
            if !self.fresh() || !self.reservation.mark_ready(Instant::now()) {
                return Err(AdapterError::Stale);
            }
            Ok(())
        })();
        let result = trip_error(&self.trip).map_or(result, Err);
        self.state.observe(&result);
        if let Err(error) = result.as_ref()
            && is_resource_failure(*error)
        {
            self.resource_failed = Some(*error);
        }
        result
    }

    pub fn reused(&self) -> bool {
        self.reused
    }
    pub fn synchronized_edit(&self) -> bool {
        self.synchronized_edit
    }

    pub fn resumed_warming(&self) -> bool {
        self.resumed_warming
    }
    fn fresh(&self) -> bool {
        generation_fresh(&service().manager, &self.reservation, || {
            self.authority.service_epoch == semantic_epoch() && self.authority.current(&self.scope)
        })
    }
    fn invalidate(&self) {
        service().manager.invalidate_if(self.reservation.stamp());
    }
    pub fn definition(
        &mut self,
        path: &Path,
        source: &str,
        byte_offset: usize,
        deadline: Instant,
    ) -> Result<Option<DefinitionLocation>, AdapterError> {
        self.definition_exact(path, source, byte_offset, deadline)
            .map(|(outcome, _)| outcome.location())
    }

    pub(crate) fn generation(&self) -> u64 {
        self.reservation.stamp().generation
    }

    pub(crate) fn covers_target(&self, target: &Path) -> bool {
        self.authority.covers_source(&self.scope, target)
    }

    pub(crate) fn definition_exact(
        &mut self,
        path: &Path,
        source: &str,
        byte_offset: usize,
        deadline: Instant,
    ) -> Result<(DefinitionOutcome, Option<i32>), AdapterError> {
        let result = if let Some(error) = trip_error(&self.trip) {
            Err(error)
        } else {
            self.definition_inner(path, source, byte_offset, deadline)
        };
        let result = trip_error(&self.trip).map_or(result, Err);
        self.state.observe(&result);
        if let Err(error) = result.as_ref()
            && is_resource_failure(*error)
        {
            self.resource_failed = Some(*error);
        }
        result
    }
    fn definition_inner(
        &mut self,
        path: &Path,
        source: &str,
        byte_offset: usize,
        deadline: Instant,
    ) -> Result<(DefinitionOutcome, Option<i32>), AdapterError> {
        if !self.fresh() {
            self.invalidate();
            return Err(AdapterError::Stale);
        }
        if !self.authority.covers_source(&self.scope, path) {
            return Ok((DefinitionOutcome::OutOfScope, None));
        }
        if !self.reservation.begin_indexing(Instant::now()) {
            return Err(AdapterError::Stale);
        }
        let (uri, position) = self
            .reservation
            .session_mut(Instant::now())
            .ok_or(AdapterError::Stale)?
            .prepare_definition(path, source, byte_offset, deadline)?;
        if !self.fresh() || !self.reservation.mark_ready(Instant::now()) {
            self.invalidate();
            return Err(AdapterError::Stale);
        }
        let session = self
            .reservation
            .session_mut(Instant::now())
            .ok_or(AdapterError::Stale)?;
        let version = session.document_version(&uri).ok_or(AdapterError::Stale)?;
        let result = session.query_definition(uri, position, deadline)?;
        if !self.fresh() {
            self.invalidate();
            return Err(AdapterError::Stale);
        }
        self.reservation
            .with_reply(Instant::now(), || {
                let result = match result {
                    DefinitionOutcome::Located(loc) if !loc.path.starts_with(&self.scope) => {
                        DefinitionOutcome::OutOfScope
                    }
                    other => other,
                };
                (result, Some(version))
            })
            .ok_or(AdapterError::Stale)
    }
    /// Every semantic edge must be discarded on failure, even when endpoint
    /// bytes match, because an unseen module may have changed.
    pub fn finish(mut self, healthy: bool, deadline: Instant) -> Result<(), AdapterError> {
        if let Some(error) = trip_error(&self.trip).or(self.resource_failed) {
            self.reservation.resource_failure(Instant::now());
            return Err(error);
        }
        remaining(deadline)?;
        if !self.fresh() {
            self.invalidate();
            return Err(AdapterError::Stale);
        }
        if !healthy || self.state == LeaseState::Failed {
            return Err(AdapterError::Stale);
        }
        let ready = self.state == LeaseState::Healthy;
        if ready {
            let result = self
                .reservation
                .session_mut(Instant::now())
                .ok_or(AdapterError::Stale)?
                .client
                .wait_for_rust_analyzer_ready(remaining(deadline)?)
                .map_err(AdapterError::from);
            if let Err(error) = trip_error(&self.trip).map_or(result, Err) {
                if is_resource_failure(error) {
                    self.reservation.resource_failure(Instant::now());
                }
                return Err(error);
            }
        }
        if let Some(error) = trip_error(&self.trip) {
            self.reservation.resource_failure(Instant::now());
            return Err(error);
        }
        if !self.fresh() {
            self.invalidate();
            return Err(AdapterError::Stale);
        }
        if let Some(error) = trip_error(&self.trip) {
            self.reservation.resource_failure(Instant::now());
            return Err(error);
        }
        if self.reservation.release(Instant::now(), ready) {
            Ok(())
        } else {
            Err(AdapterError::Stale)
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incremental_edits_require_explicit_opt_in() {
        assert!(!incremental_edits_enabled_value(None));
        for value in ["", "0", "true", "1 "] {
            assert!(!incremental_edits_enabled_value(Some(
                std::ffi::OsStr::new(value)
            )));
        }
        assert!(incremental_edits_enabled_value(Some(std::ffi::OsStr::new(
            "1"
        ))));
    }

    #[test]
    fn passive_warming_is_not_healthy_and_rpc_errors_are_sticky() {
        let mut state = LeaseState::Healthy;
        state.observe(&Err::<(), _>(AdapterError::Warming));
        assert!(state == LeaseState::Warming);
        state.observe(&Ok(()));
        assert!(state == LeaseState::Healthy);
        state.observe(&Err::<(), _>(AdapterError::Timeout));
        state.observe(&Err::<(), _>(AdapterError::Warming));
        state.observe(&Ok(()));
        assert!(state == LeaseState::Failed);
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn unseen_edit_during_inflight_rpc_rejects_late_reply_and_old_generation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let facade = root.join("unseen.rs");
        let source = root.join("source.rs");
        let target = root.join("target.rs");
        fs::write(&facade, "pub use a::call;").unwrap();
        fs::write(&source, "fn source() { call(); }").unwrap();
        fs::write(&target, "fn call() {}").unwrap();
        let now = Instant::now();
        let Some(mut fence) = WorkspaceWatch::fixture(&root, now + Duration::from_secs(1)) else {
            return;
        };
        let identity = SessionIdentity::new(
            "rust".into(),
            root,
            std::env::current_exe().unwrap().canonicalize().unwrap(),
            [1; 32],
            [2; 32],
            [3; 32],
        )
        .unwrap();
        let manager = SessionManager::new(SessionLimits::default());
        manager.select(Some(identity));
        let mut start = manager.start(now).ok().unwrap();
        assert!(start.attach(()).is_ok());
        assert!(start.release(now, false));
        let mut lease = manager.checkout(now, true).ok().unwrap();
        assert!(lease.mark_ready(now));
        assert!(generation_fresh(&manager, &lease, || fence.quiet()));
        // Mutate only the unseen re-export between send and synthetic reply.
        let same_time = fs::metadata(&facade).unwrap().modified().unwrap();
        let source_before = fs::read(&source).unwrap();
        let target_before = fs::read(&target).unwrap();
        fs::write(&facade, "pub use b::call;").unwrap();
        File::options()
            .write(true)
            .open(facade)
            .unwrap()
            .set_modified(same_time)
            .unwrap();
        assert_eq!(fs::read(source).unwrap(), source_before);
        assert_eq!(fs::read(target).unwrap(), target_before);
        assert!(!generation_fresh(&manager, &lease, || fence.quiet()));
        assert_eq!(
            lease.with_reply(Instant::now(), || panic!("must reject late reply")),
            None::<()>
        );
        assert_eq!(
            manager.start(Instant::now()).err(),
            Some(SessionState::Stale)
        );
        let old = lease.stamp();
        drop(lease);
        assert_ne!(manager.start(Instant::now()).ok().unwrap().stamp(), old);
    }
    #[test]
    fn executable_content_identity_detects_same_length_restored_timestamp() {
        let temp = tempfile::tempdir().unwrap();
        let binary = temp.path().join("server");
        fs::write(&binary, b"server-v1").unwrap();
        let deadline = || Instant::now() + Duration::from_secs(1);
        let before = binary_digest(&binary, deadline()).unwrap();
        let modified = fs::metadata(&binary).unwrap().modified().unwrap();
        fs::write(&binary, b"server-v2").unwrap();
        File::options()
            .write(true)
            .open(&binary)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert_ne!(before, binary_digest(&binary, deadline()).unwrap());
    }
}
