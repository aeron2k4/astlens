//! Sampled Linux process-group RSS supervisor, not a hard memory limit.
//! Trusted peers are expected to keep children in their inherited group.
//! A missing/broken observation is fail-closed. Only the owned, unreaped
//! group leader's PID can be signaled; disarm before any child wait/reap.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

static QUARANTINED: AtomicBool = AtomicBool::new(false);
pub(super) fn quarantined() -> bool {
    QUARANTINED.load(Ordering::Acquire)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) enum ResourceFailure {
    Limit = 1,
    Unobservable = 2,
    EscapedDescendant = 3,
}
#[derive(Clone, Default)]
pub(super) struct Trip(Arc<AtomicU8>);
impl Trip {
    pub(super) fn failure(&self) -> Option<ResourceFailure> {
        match self.0.load(Ordering::Acquire) {
            1 => Some(ResourceFailure::Limit),
            2 => Some(ResourceFailure::Unobservable),
            3 => Some(ResourceFailure::EscapedDescendant),
            _ => None,
        }
    }
    #[cfg(target_os = "linux")]
    fn set(&self, failure: ResourceFailure) {
        let _ = self
            .0
            .compare_exchange(0, failure as u8, Ordering::AcqRel, Ordering::Acquire);
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::fs::{self, File};
    use std::io::{self, Read};
    use std::sync::{Mutex, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    const PERIOD: Duration = Duration::from_millis(100);
    const SCAN_BUDGET: Duration = Duration::from_millis(200);
    const MAX_PROCESSES: usize = 16_384;
    const MAX_STAT_BYTES: usize = 16 * 1024;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct Stat {
        pid: u32,
        parent: u32,
        group: u32,
        start: u64,
        rss_pages: u64,
        dead: bool,
    }
    fn parse(pid: u32, line: &str) -> Option<Stat> {
        // Linux comm may itself contain spaces and ')'. The last ')' is
        // the delimiter before state (stat field 3).
        let (head, rest) = line.rsplit_once(") ")?;
        if head.split_once(" (")?.0.parse::<u32>().ok()? != pid {
            return None;
        }
        let mut fields = rest.split_whitespace();
        let state = fields.next()?;
        let parent = fields.next()?.parse().ok()?;
        let group = fields.next()?.parse().ok()?;
        let start = fields.nth(16)?.parse().ok()?;
        let rss_pages = fields.nth(1)?.parse().ok()?;
        Some(Stat {
            pid,
            parent,
            group,
            start,
            rss_pages,
            dead: matches!(state, "Z" | "X" | "x"),
        })
    }
    fn read(pid: u32) -> io::Result<Stat> {
        let file = File::open(format!("/proc/{pid}/stat"))?;
        let mut bytes = Vec::new();
        file.take((MAX_STAT_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_STAT_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // comm is an arbitrary byte string; numeric fields are ASCII.
        parse(pid, &String::from_utf8_lossy(&bytes)).ok_or(io::ErrorKind::InvalidData.into())
    }
    fn census(
        leader: Stat,
        page_size: u64,
        known: &mut HashMap<u32, u64>,
    ) -> Result<u64, ResourceFailure> {
        let invalid = ResourceFailure::Unobservable;
        let deadline = Instant::now() + SCAN_BUDGET;
        let mut procs = HashMap::new();
        for entry in fs::read_dir("/proc").map_err(|_| invalid)? {
            if Instant::now() >= deadline || procs.len() >= MAX_PROCESSES {
                return Err(invalid);
            }
            let entry = entry.map_err(|_| invalid)?;
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            match read(pid) {
                Ok(stat) => {
                    procs.insert(pid, stat);
                }
                // Processes may exit between enumerating and opening stat.
                Err(e)
                    if e.kind() == io::ErrorKind::NotFound
                        || e.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()) => {}
                Err(_) if !std::path::Path::new(&format!("/proc/{pid}")).exists() => {}
                Err(_) => return Err(invalid),
            }
        }
        // Previously seen group members may have been reparented. Check
        // identity, not PID alone, before treating a new group as escape.
        if known.iter().any(|(pid, start)| {
            procs
                .get(pid)
                .is_some_and(|p| p.start == *start && p.group != leader.pid)
        }) {
            return Err(ResourceFailure::EscapedDescendant);
        }
        let head = procs.get(&leader.pid).ok_or(invalid)?;
        if head.group != leader.pid || head.start != leader.start || head.dead {
            return Err(invalid);
        }
        // All members of the owned group (including reparented helpers)
        // are counted. Detect observable descendants that leave it, rather
        // than silently claiming complete tree coverage.
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        let mut queue = VecDeque::new();
        let mut rss = 0u64;
        for p in procs.values() {
            if Instant::now() >= deadline {
                return Err(invalid);
            }
            children.entry(p.parent).or_default().push(p.pid);
            if p.group == leader.pid {
                rss = rss
                    .checked_add(p.rss_pages.checked_mul(page_size).ok_or(invalid)?)
                    .ok_or(invalid)?;
                queue.push_back(p.pid);
            }
        }
        let mut seen = HashSet::new();
        while let Some(pid) = queue.pop_front() {
            if Instant::now() >= deadline {
                return Err(invalid);
            }
            if !seen.insert(pid) {
                continue;
            }
            if procs.get(&pid).is_none_or(|p| p.group != leader.pid) {
                return Err(ResourceFailure::EscapedDescendant);
            }
            if let Some(children) = children.get(&pid) {
                queue.extend(children);
            }
        }
        let after = read(leader.pid).map_err(|_| invalid)?;
        if after.start != leader.start
            || after.group != leader.pid
            || after.dead
            || Instant::now() >= deadline
        {
            return Err(invalid);
        }
        // Retain only currently observed group identities. Bounded by the
        // same census cap, and reused PIDs do not inherit authority.
        *known = procs
            .values()
            .filter(|p| p.group == leader.pid)
            .map(|p| (p.pid, p.start))
            .collect();
        Ok(rss)
    }

    pub(in crate::lsp) struct Watchdog {
        // Gate closes before OwnedChild signals and reaps. A scan may finish
        // after disarm, but cannot signal a group after the leader is reaped.
        armed: Arc<Mutex<bool>>,
        stop: mpsc::Sender<()>,
    }
    impl Watchdog {
        pub(in crate::lsp) fn start(
            pid: u32,
            rss_mib: u64,
            trip: Trip,
        ) -> Result<Self, ResourceFailure> {
            let invalid = ResourceFailure::Unobservable;
            let leader = read(pid).map_err(|_| invalid)?;
            let page_size = u64::try_from(rustix::param::page_size()).map_err(|_| invalid)?;
            let limit = rss_mib.checked_mul(1024 * 1024).ok_or(invalid)?;
            let group = i32::try_from(pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
                .filter(|pid| *pid != rustix::process::Pid::INIT)
                .ok_or(invalid)?;
            if leader.group != pid || leader.dead || page_size == 0 || limit == 0 {
                return Err(invalid);
            }
            let armed = Arc::new(Mutex::new(true));
            let worker_gate = Arc::clone(&armed);
            let (stop, rx) = mpsc::channel();
            thread::Builder::new()
                .name("astlens-lsp-rss".into())
                .spawn(move || {
                    let mut known = HashMap::new();
                    loop {
                        let failure = match census(leader, page_size, &mut known) {
                            Ok(rss) if rss > limit => Some(ResourceFailure::Limit),
                            Ok(_) => None,
                            Err(error) => Some(error),
                        };
                        if let Some(failure) = failure {
                            // Hold the same gate used by disarm. The Child
                            // remains owned and unreaped throughout this call.
                            let guard = worker_gate
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if *guard {
                                if failure == ResourceFailure::EscapedDescendant {
                                    // A trusted peer violated group ownership. We
                                    // cannot safely signal an arbitrary escaped
                                    // process; prevent another launch in this MCP
                                    // process instead of accumulating peers.
                                    QUARANTINED.store(true, Ordering::Release);
                                }
                                trip.set(failure);
                                let _ = rustix::process::kill_process_group(
                                    group,
                                    rustix::process::Signal::KILL,
                                );
                            }
                            drop(guard);
                            break;
                        }
                        if rx.recv_timeout(PERIOD) != Err(mpsc::RecvTimeoutError::Timeout) {
                            break;
                        }
                    }
                })
                .map_err(|_| invalid)?;
            Ok(Self { armed, stop })
        }
    }
    impl Drop for Watchdog {
        fn drop(&mut self) {
            *self
                .armed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
            let _ = self.stop.send(());
        }
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn proc_stat_fields_and_comm_delimiter() {
            let pid = std::process::id();
            let direct = read(pid).unwrap();
            assert_eq!(direct.pid, pid);
            assert!(direct.start > 0 && direct.rss_pages > 0);
            let line = "42 (odd ) command) S 1 42 42 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 123 456 789";
            let p = parse(42, line).unwrap();
            assert_eq!((p.parent, p.group, p.start, p.rss_pages), (1, 42, 123, 789));
        }
    }
}
#[cfg(target_os = "linux")]
pub(super) use linux::Watchdog;

#[cfg(not(target_os = "linux"))]
pub(in crate::lsp) struct Watchdog;
#[cfg(not(target_os = "linux"))]
impl Watchdog {
    pub(in crate::lsp) fn start(_: u32, _: u64, _: Trip) -> Result<Self, ResourceFailure> {
        Err(ResourceFailure::Unobservable)
    }
}
