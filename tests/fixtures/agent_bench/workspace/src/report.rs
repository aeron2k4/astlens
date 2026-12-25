//! Reporting counts per queue state.
use crate::queue::{Queue, State};

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Summary {
    pub queued: usize,
    pub running: usize,
    pub succeeded: usize,
    pub failed: usize,
}

pub fn summarize(queue: &Queue) -> Summary {
    let mut summary = Summary::default();
    for job in queue.jobs() {
        match job.state {
            State::Queued => summary.queued += 1,
            State::Running => summary.running += 1,
            State::Succeeded => summary.succeeded += 1,
            State::Failed => summary.failed += 1,
        }
    }
    summary
}
