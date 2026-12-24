//! Ownership and lifecycle of a workspace language-server session.
//!
//! The runtime creates one manager per MCP process and shares its clones.
//! This module does not launch servers, establish trust, or synchronize documents.
//! The caller must resolve/authorize the execution root, fingerprint the server
//! and its effective configuration, and invalidate on watcher changes/overflow
//! before admitting semantic results. No AST read scope or corpus belongs here.
//! The runtime must call `reap` periodically, even without incoming requests.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionIdentity {
    language: String,
    root: PathBuf,
    executable: PathBuf,
    executable_digest: [u8; 32],
    configuration_digest: [u8; 32],
    trust_authority: [u8; 32],
}

impl SessionIdentity {
    /// Inputs must be independently fingerprinted and approved by the caller.
    /// Reject noncanonical roots and aliases, rather than silently changing
    /// the authority represented by the supplied fingerprint.
    pub fn new(
        language: String,
        root: PathBuf,
        executable: PathBuf,
        executable_digest: [u8; 32],
        configuration_digest: [u8; 32],
        trust_authority: [u8; 32],
    ) -> Option<Self> {
        if language.is_empty()
            || !root.is_dir()
            || !executable.is_file()
            || root.canonicalize().ok()? != root
            || executable.canonicalize().ok()? != executable
        {
            return None;
        }
        Some(Self {
            language,
            root,
            executable,
            executable_digest,
            configuration_digest,
            trust_authority,
        })
    }

    fn same_workspace(&self, other: &Self) -> bool {
        self.language == other.language && self.root == other.root
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionState {
    Disabled,
    Starting,
    Indexing,
    Ready,
    Busy,
    Stale,
    Backoff,
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionStamp {
    pub generation: u64,
    pub epoch: u64,
}

#[derive(Clone, Copy)]
pub struct SessionLimits {
    pub startup: Duration,
    pub idle: Duration,
    pub busy: Duration,
    pub cooldown: Duration,
}

impl Default for SessionLimits {
    fn default() -> Self {
        Self {
            startup: Duration::from_secs(45),
            idle: Duration::from_secs(60),
            busy: Duration::from_secs(5),
            cooldown: Duration::from_secs(60),
        }
    }
}

struct Slot<S> {
    stamp: SessionStamp,
    phase: SessionState,
    until: Instant,
    // An empty value means the startup/lease owns the only slot. Even when
    // invalidated, it stays reserved until the owner destroys its session.
    value: Option<S>,
}

struct Inner<S> {
    limits: SessionLimits,
    identity: Option<SessionIdentity>,
    epoch: u64,
    generation: u64,
    slot: Option<Slot<S>>,
    vacant: SessionState,
    cooldowns: VecDeque<(SessionIdentity, Instant)>,
    // Bound cooldown storage without letting churn erase live cooldowns.
    saturated_until: Option<Instant>,
}

pub struct SessionManager<S> {
    inner: Arc<Mutex<Inner<S>>>,
}

impl<S> Clone for SessionManager<S> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<S> SessionManager<S> {
    pub fn new(limits: SessionLimits) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                limits,
                identity: None,
                epoch: 0,
                generation: 0,
                slot: None,
                vacant: SessionState::Disabled,
                cooldowns: VecDeque::new(),
                saturated_until: None,
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner<S>> {
        self.inner.lock().expect("workspace session poisoned")
    }

    /// The caller explicitly supplies fresh authority. Passing None revokes it.
    pub fn select(&self, identity: Option<SessionIdentity>) {
        let mut inner = self.lock();
        if inner.identity == identity {
            return;
        }
        inner.retire();
        inner.identity = identity;
        inner.vacant = if inner.identity.is_some() {
            SessionState::Stopped
        } else {
            SessionState::Disabled
        };
    }

    /// Any relevant watched change or overflow invalidates the entire lease
    /// epoch; a later document-sync stage can establish a fresh session.
    pub fn invalidate(&self) {
        let mut inner = self.lock();
        inner.retire();
        if inner.identity.is_some() {
            inner.vacant = SessionState::Stale;
        }
    }

    pub fn invalidate_if(&self, stamp: SessionStamp) {
        let mut inner = self.lock();
        if inner.slot.as_ref().is_some_and(|slot| slot.stamp == stamp) && inner.epoch == stamp.epoch
        {
            inner.retire();
            if inner.identity.is_some() {
                inner.vacant = SessionState::Stale;
            }
        }
    }

    pub fn has_generation(&self, generation: u64) -> bool {
        self.lock()
            .slot
            .as_ref()
            .is_some_and(|slot| slot.stamp.generation == generation)
    }

    pub fn has_slot(&self) -> bool {
        self.lock().slot.is_some()
    }

    pub fn reap(&self, now: Instant) -> SessionState {
        self.lock().state(now)
    }

    /// Snapshot the exact identity and sticky process marker before an
    /// operation that could implicitly retire an idle session. The marker
    /// outlives process destruction, so a concurrent watchdog trip between
    /// a precheck and disarm is still observable after the operation.
    pub fn idle_marker<M>(&self, mark: impl FnOnce(&S) -> M) -> Option<(SessionIdentity, M)> {
        let inner = self.lock();
        Some((
            inner.identity.clone()?,
            mark(inner.slot.as_ref()?.value.as_ref()?),
        ))
    }

    pub fn record_resource_failure(&self, identity: SessionIdentity, now: Instant) {
        self.lock().cooldown_for(identity, now);
    }

    /// Inspect an idle stored process before expiry or reselection can
    /// discard its sticky resource trip. Active reservations own their
    /// process and report independently. Preserve the original workspace
    /// cooldown before terminating the process.
    pub fn retire_failed_idle<E>(
        &self,
        now: Instant,
        check: impl FnOnce(&S) -> Option<E>,
    ) -> Option<E> {
        let mut inner = self.lock();
        let error = inner.slot.as_ref()?.value.as_ref().and_then(check)?;
        if let Some(identity) = inner.identity.clone() {
            inner.cooldown_for(identity, now);
        }
        inner.retire();
        inner.vacant = if inner.identity.is_some() {
            SessionState::Stopped
        } else {
            SessionState::Disabled
        };
        Some(error)
    }

    /// Reserve the only process slot. Simultaneous calls see Starting instead
    /// of launching duplicates. A permit may not spawn twice.
    pub fn start(&self, now: Instant) -> Result<Reservation<S>, SessionState> {
        let mut inner = self.lock();
        let state = inner.state(now);
        if !matches!(state, SessionState::Stopped | SessionState::Stale) || inner.slot.is_some() {
            return Err(state);
        }
        inner.generation = inner
            .generation
            .checked_add(1)
            .expect("generation exhausted");
        let stamp = SessionStamp {
            generation: inner.generation,
            epoch: inner.epoch,
        };
        let until = now + inner.limits.startup;
        inner.slot = Some(Slot {
            stamp,
            phase: SessionState::Starting,
            until,
            value: None,
        });
        Ok(Reservation::new(
            self.clone(),
            inner.identity.clone().expect("selected workspace"),
            stamp,
            None,
            SessionState::Starting,
            false,
        ))
    }

    /// Exclusive ownership for readiness polling or semantic operations.
    /// Indexing reservations are never authorized to return semantic results.
    pub fn checkout(
        &self,
        now: Instant,
        readiness_poll: bool,
    ) -> Result<Reservation<S>, SessionState> {
        let mut inner = self.lock();
        let state = inner.state(now);
        let expected = if readiness_poll {
            SessionState::Indexing
        } else {
            SessionState::Ready
        };
        if state != expected {
            return Err(state);
        }
        let busy_until = now + inner.limits.busy;
        let identity = inner.identity.clone().expect("selected workspace");
        let slot = inner.slot.as_mut().expect("session slot missing");
        let Some(value) = slot.value.take() else {
            return Err(SessionState::Busy);
        };
        if !readiness_poll {
            slot.phase = SessionState::Busy;
            slot.until = busy_until;
        }
        Ok(Reservation::new(
            self.clone(),
            identity,
            slot.stamp,
            Some(value),
            slot.phase,
            !readiness_poll,
        ))
    }
}

impl<S> Inner<S> {
    fn retire(&mut self) {
        self.epoch = self.epoch.checked_add(1).expect("epoch exhausted");
        if let Some(slot) = self.slot.as_mut() {
            if slot.value.is_none() {
                // Keep the exclusive reservation until its actual owner drops.
                slot.phase = SessionState::Stale;
            } else {
                // Destruction is serialized; session Drop must kill/reap before
                // returning and must not call into this manager.
                self.slot = None;
            }
        }
    }

    fn state(&mut self, now: Instant) -> SessionState {
        self.cooldowns.retain(|(_, until)| now < *until);
        if self.saturated_until.is_some_and(|until| now >= until) {
            self.saturated_until = None;
        }
        if self
            .slot
            .as_ref()
            .is_some_and(|slot| slot.phase != SessionState::Stale && now >= slot.until)
        {
            self.retire();
            self.vacant = SessionState::Stopped;
        }
        if self.identity.is_none() {
            return SessionState::Disabled;
        }
        if let Some(slot) = &self.slot {
            return slot.phase;
        }
        if self.saturated_until.is_some()
            || self.identity.as_ref().is_some_and(|identity| {
                self.cooldowns
                    .iter()
                    .any(|(key, _)| key.same_workspace(identity))
            })
        {
            return SessionState::Backoff;
        }
        self.vacant
    }

    fn cooldown_for(&mut self, identity: SessionIdentity, now: Instant) {
        let until = now + self.limits.cooldown;
        self.cooldowns
            .retain(|(key, expiry)| now < *expiry && !key.same_workspace(&identity));
        if self.cooldowns.len() < 16 {
            self.cooldowns.push_back((identity, until));
        } else {
            self.saturated_until = Some(until);
        }
    }

    fn current(&self, stamp: SessionStamp, now: Instant) -> bool {
        self.identity.is_some()
            && stamp.epoch == self.epoch
            && self.slot.as_ref().is_some_and(|slot| {
                slot.stamp == stamp && slot.phase != SessionState::Stale && now < slot.until
            })
    }
}

/// Owns the unique startup/lease slot. The session remains owned until a
/// successful handoff or destruction; dropping an abandoned reservation
/// destroys its process before clearing the slot.
pub struct Reservation<S> {
    manager: SessionManager<S>,
    identity: SessionIdentity,
    stamp: SessionStamp,
    value: Option<S>,
    phase: SessionState,
    released: bool,
    fresh_idle_checkout: bool,
}

impl<S> Reservation<S> {
    fn new(
        manager: SessionManager<S>,
        identity: SessionIdentity,
        stamp: SessionStamp,
        value: Option<S>,
        phase: SessionState,
        fresh_idle_checkout: bool,
    ) -> Self {
        Self {
            manager,
            identity,
            stamp,
            value,
            phase,
            released: false,
            fresh_idle_checkout,
        }
    }

    pub fn stamp(&self) -> SessionStamp {
        self.stamp
    }

    /// A successful startup must attach its newly launched session exactly
    /// once, before handing it back for readiness polling.
    pub fn attach(&mut self, session: S) -> Result<(), S> {
        if self.phase != SessionState::Starting || self.value.is_some() {
            return Err(session);
        }
        self.value = Some(session);
        Ok(())
    }

    /// Inspect owned documents before touching the process. The eligibility
    /// to rebind is lost as soon as mutable process access is granted.
    pub fn session(&self, now: Instant) -> Option<&S> {
        self.manager.lock().current(self.stamp, now).then_some(())?;
        self.value.as_ref()
    }

    /// Advance the generation only for a never-used exclusive checkout of
    /// a previously Ready process, after classifying an idle known edit.
    pub fn rebind_idle_for_sync(&mut self, now: Instant) -> bool {
        let mut inner = self.manager.lock();
        if !self.fresh_idle_checkout
            || self.phase != SessionState::Busy
            || self.value.is_none()
            || !inner.current(self.stamp, now)
        {
            return false;
        }
        inner.epoch = inner.epoch.checked_add(1).expect("epoch exhausted");
        inner.generation = inner
            .generation
            .checked_add(1)
            .expect("generation exhausted");
        let stamp = SessionStamp {
            generation: inner.generation,
            epoch: inner.epoch,
        };
        let until = now + inner.limits.busy;
        let slot = inner.slot.as_mut().expect("session slot missing");
        slot.stamp = stamp;
        slot.phase = SessionState::Indexing;
        slot.until = until;
        self.stamp = stamp;
        self.phase = SessionState::Indexing;
        self.fresh_idle_checkout = false;
        true
    }

    /// Borrow the process only while the reservation is current. Callers
    /// must also enforce transport deadlines and revalidate any reply.
    pub fn session_mut(&mut self, now: Instant) -> Option<&mut S> {
        if !self.manager.lock().current(self.stamp, now) {
            return None;
        }
        self.fresh_idle_checkout = false;
        self.value.as_mut()
    }

    /// Readiness after synchronization is not semantic readiness.
    pub fn begin_indexing(&mut self, now: Instant) -> bool {
        self.fresh_idle_checkout = false;
        let mut inner = self.manager.lock();
        if self.value.is_none() || !inner.current(self.stamp, now) {
            return false;
        }
        let until = now + inner.limits.startup;
        let slot = inner.slot.as_mut().expect("session slot missing");
        if self.phase == SessionState::Busy {
            slot.phase = SessionState::Indexing;
            slot.until = until;
            self.phase = SessionState::Indexing;
        }
        self.phase == SessionState::Indexing
    }

    /// Promote the exclusive reservation only after confirmed readiness.
    pub fn mark_ready(&mut self, now: Instant) -> bool {
        self.fresh_idle_checkout = false;
        let mut inner = self.manager.lock();
        if self.value.is_none() || !inner.current(self.stamp, now) {
            return false;
        }
        let until = now + inner.limits.busy;
        let slot = inner.slot.as_mut().expect("session slot missing");
        if self.phase == SessionState::Indexing {
            slot.phase = SessionState::Busy;
            slot.until = until;
            self.phase = SessionState::Busy;
        }
        self.phase == SessionState::Busy
    }

    pub fn is_current(&self, now: Instant) -> bool {
        self.manager.lock().current(self.stamp, now)
    }

    /// Validate *after* an RPC returns, before admitting semantic evidence.
    pub fn admits_reply(&self, now: Instant) -> bool {
        self.phase == SessionState::Busy
            && self.value.is_some()
            && self.manager.lock().current(self.stamp, now)
    }

    /// Admit evidence while holding the lifecycle lock to avoid a race
    /// between validation and handing it to the caller. Keep this callback
    /// short, synchronous and non-reentrant; do not perform I/O here.
    pub fn with_reply<T>(&self, now: Instant, admit: impl FnOnce() -> T) -> Option<T> {
        let inner = self.manager.lock();
        if self.phase != SessionState::Busy
            || self.value.is_none()
            || !inner.current(self.stamp, now)
        {
            return None;
        }
        Some(admit())
    }

    /// Return a session to the manager. Startup must first enter Indexing;
    /// only readiness polling may mark Ready. Polling preserves the original
    /// startup deadline rather than restarting the warmup clock.
    pub fn release(mut self, now: Instant, ready: bool) -> bool {
        let mut inner = self.manager.lock();
        if self.value.is_none()
            || !inner.current(self.stamp, now)
            || (self.phase == SessionState::Starting && ready)
            || (self.phase == SessionState::Busy && !ready)
        {
            return false;
        }
        let idle_until = now + inner.limits.idle;
        let slot = inner.slot.as_mut().expect("session slot missing");
        slot.value = self.value.take();
        slot.phase = if ready {
            SessionState::Ready
        } else {
            SessionState::Indexing
        };
        if ready {
            slot.until = idle_until;
        }
        self.released = true;
        true
    }

    /// Resource failure is scoped to execution workspace, not query scope.
    /// A stale owner cannot penalize the newly selected workspace.
    pub fn resource_failure(self, now: Instant) {
        let mut inner = self.manager.lock();
        if inner
            .slot
            .as_ref()
            .is_some_and(|slot| slot.stamp == self.stamp)
        {
            // A concurrent root switch must not erase a trip on the old
            // process, nor apply its cooldown to the newly selected root.
            inner.cooldown_for(self.identity.clone(), now);
        }
    }
}

impl<S> Drop for Reservation<S> {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        // Drop the owned process before releasing the gate.
        drop(self.value.take());
        let mut inner = self.manager.lock();
        if inner
            .slot
            .as_ref()
            .is_some_and(|slot| slot.stamp == self.stamp)
        {
            inner.slot = None;
            if inner.identity.is_some() && inner.vacant != SessionState::Stale {
                inner.vacant = SessionState::Stopped;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fake(Arc<AtomicUsize>);

    impl Drop for Fake {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn identity(root: &std::path::Path) -> SessionIdentity {
        SessionIdentity::new(
            "rust".into(),
            root.canonicalize().unwrap(),
            std::env::current_exe().unwrap().canonicalize().unwrap(),
            [1; 32],
            [2; 32],
            [3; 32],
        )
        .unwrap()
    }

    fn fixture() -> (SessionManager<Fake>, SessionIdentity, Arc<AtomicUsize>) {
        (
            SessionManager::new(SessionLimits::default()),
            identity(&std::env::current_dir().unwrap()),
            Arc::new(AtomicUsize::new(0)),
        )
    }

    fn ready(manager: &SessionManager<Fake>, count: &Arc<AtomicUsize>, now: Instant) {
        let mut start = manager.start(now).ok().unwrap();
        assert!(start.attach(Fake(count.clone())).is_ok());
        assert!(start.release(now, false));
        let poll = manager.checkout(now, true).ok().unwrap();
        assert!(!poll.admits_reply(now));
        assert!(poll.release(now, true));
    }

    #[test]
    fn cloned_managers_coalesce_startup_and_reserve_busy_slot() {
        let (manager, key, count) = fixture();
        let now = Instant::now();
        manager.select(Some(key));
        let mut start = manager.start(now).ok().unwrap();
        assert_eq!(
            manager.clone().start(now).err(),
            Some(SessionState::Starting)
        );
        assert!(start.attach(Fake(count.clone())).is_ok());
        assert!(start.release(now, false));
        assert_eq!(
            manager.checkout(now, false).err(),
            Some(SessionState::Indexing)
        );
        let poll = manager.checkout(now, true).ok().unwrap();
        assert_eq!(manager.checkout(now, true).err(), Some(SessionState::Busy));
        assert!(poll.release(now, true));
        let lease = manager.checkout(now, false).ok().unwrap();
        assert!(lease.admits_reply(now));
        assert_eq!(manager.start(now).err(), Some(SessionState::Busy));
        assert_eq!(manager.checkout(now, false).err(), Some(SessionState::Busy));
        assert!(lease.release(now, true));
        assert_eq!(manager.reap(now), SessionState::Ready);
        assert_eq!(count.load(Ordering::SeqCst), 0);
        manager.select(None);
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn semantic_lease_requires_readiness_and_pending_polls_do_not_extend_expiry() {
        let (manager, key, count) = fixture();
        let now = Instant::now();
        manager.select(Some(key));
        let mut start = manager.start(now).ok().unwrap();
        assert!(start.attach(Fake(count.clone())).is_ok());
        assert!(start.release(now, false));
        let mut poll = manager.checkout(now, true).ok().unwrap();
        assert!(poll.begin_indexing(now));
        assert!(!poll.admits_reply(now));
        assert!(poll.mark_ready(now));
        assert!(poll.admits_reply(now));
        assert!(poll.begin_indexing(now));
        assert!(!poll.admits_reply(now));
        assert!(poll.release(now, false));
        let late = now + Duration::from_secs(44);
        let mut poll = manager.checkout(late, true).ok().unwrap();
        assert!(poll.begin_indexing(late));
        assert!(!poll.mark_ready(now + Duration::from_secs(45)));
        drop(poll);
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn idle_edit_rebinds_generation_before_any_mutable_process_access() {
        let (manager, key, count) = fixture();
        let now = Instant::now();
        manager.select(Some(key));
        ready(&manager, &count, now);
        let mut lease = manager.checkout(now, false).ok().unwrap();
        let old = lease.stamp();
        assert!(lease.session(now).is_some());
        assert!(lease.rebind_idle_for_sync(now));
        assert_ne!(lease.stamp(), old);
        assert!(!lease.admits_reply(now));
        manager.invalidate_if(old);
        assert!(lease.is_current(now));
        assert!(!lease.rebind_idle_for_sync(now));
        assert!(lease.mark_ready(now));
        assert!(lease.release(now, true));
        let mut active = manager.checkout(now, false).ok().unwrap();
        assert!(active.session_mut(now).is_some());
        assert!(!active.rebind_idle_for_sync(now));
    }

    #[test]
    fn revoked_trust_and_new_identity_reject_late_replies_without_duplicate() {
        let (manager, key, count) = fixture();
        let now = Instant::now();
        manager.select(Some(key.clone()));
        ready(&manager, &count, now);
        let lease = manager.checkout(now, false).ok().unwrap();
        let old_stamp = lease.stamp();
        manager.select(None);
        assert!(!lease.admits_reply(now));
        assert_eq!(manager.start(now).err(), Some(SessionState::Disabled));
        let mut new_key = key;
        new_key.trust_authority = [4; 32];
        manager.select(Some(new_key));
        assert_eq!(manager.start(now).err(), Some(SessionState::Stale));
        assert!(!lease.release(now, true));
        assert_eq!(count.load(Ordering::SeqCst), 1);
        let new = manager.start(now).ok().unwrap();
        assert_ne!(old_stamp.generation, new.stamp().generation);
        assert_ne!(old_stamp.epoch, new.stamp().epoch);
    }

    #[test]
    fn root_switch_rejects_reply_and_keeps_slot_until_old_owner_drains() {
        let (manager, key, count) = fixture();
        let now = Instant::now();
        manager.select(Some(key));
        ready(&manager, &count, now);
        let mut lease = manager.checkout(now, false).ok().unwrap();
        assert_eq!(lease.with_reply(now, || 42), Some(42));
        manager.select(Some(identity(&std::env::temp_dir())));
        assert!(lease.session_mut(now).is_none());
        assert_eq!(lease.with_reply(now, || panic!("stale reply")), None::<()>);
        assert_eq!(manager.start(now).err(), Some(SessionState::Stale));
        drop(lease);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(manager.start(now).is_ok());
    }

    #[test]
    fn watched_change_invalidates_busy_and_starting_generations() {
        let (manager, key, count) = fixture();
        let now = Instant::now();
        manager.select(Some(key));
        let mut start = manager.start(now).ok().unwrap();
        manager.invalidate();
        assert_eq!(manager.start(now).err(), Some(SessionState::Stale));
        assert!(start.attach(Fake(count.clone())).is_ok());
        assert!(!start.release(now, false));
        assert_eq!(count.load(Ordering::SeqCst), 1);
        ready(&manager, &count, now);
        let lease = manager.checkout(now, false).ok().unwrap();
        manager.invalidate();
        assert!(!lease.admits_reply(now));
        drop(lease);
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert_eq!(manager.reap(now), SessionState::Stale);
    }

    #[test]
    fn startup_expiry_includes_readiness_polls_idle_expiry_reaps() {
        let (manager, key, count) = fixture();
        let now = Instant::now();
        manager.select(Some(key));
        let mut start = manager.start(now).ok().unwrap();
        assert!(start.attach(Fake(count.clone())).is_ok());
        assert!(start.release(now, false));
        let later = now + Duration::from_secs(44);
        let poll = manager.checkout(later, true).ok().unwrap();
        assert!(poll.release(later, false));
        let expired = now + Duration::from_secs(45);
        assert_eq!(manager.reap(expired), SessionState::Stopped);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        ready(&manager, &count, expired);
        assert_eq!(
            manager.reap(expired + Duration::from_secs(60)),
            SessionState::Stopped
        );
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn resource_cooldown_survives_workspace_reselection_and_config_change() {
        let (manager, key, count) = fixture();
        let now = Instant::now();
        manager.select(Some(key.clone()));
        ready(&manager, &count, now);
        manager
            .checkout(now, false)
            .ok()
            .unwrap()
            .resource_failure(now);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(manager.start(now).err(), Some(SessionState::Backoff));
        manager.select(None);
        let mut new_key = key;
        new_key.configuration_digest = [9; 32];
        manager.select(Some(new_key));
        assert_eq!(manager.start(now).err(), Some(SessionState::Backoff));
        assert!(manager.start(now + Duration::from_secs(60)).is_ok());
    }

    #[test]
    fn timed_out_busy_lease_keeps_slot_until_destroyed() {
        let (manager, key, count) = fixture();
        let now = Instant::now();
        manager.select(Some(key));
        ready(&manager, &count, now);
        let lease = manager.checkout(now, false).ok().unwrap();
        let later = now + Duration::from_secs(5);
        assert!(!lease.admits_reply(later));
        assert_eq!(manager.start(later).err(), Some(SessionState::Stale));
        drop(lease);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(manager.start(later).is_ok());
    }
}
