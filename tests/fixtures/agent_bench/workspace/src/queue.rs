//! State transitions for in-memory jobs.
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Queued,
    Running,
    Succeeded,
    Failed,
}

#[derive(Clone, Debug)]
pub struct Job {
    pub id: String,
    pub state: State,
    pub attempt: u32,
    pub last_error: Option<String>,
}

#[derive(Default)]
pub struct Queue {
    jobs: BTreeMap<String, Job>,
}

impl Queue {
    pub fn submit(&mut self, id: &str) -> bool {
        if self.jobs.contains_key(id) {
            return false;
        }
        self.jobs.insert(
            id.to_owned(),
            Job {
                id: id.to_owned(),
                state: State::Queued,
                attempt: 1,
                last_error: None,
            },
        );
        true
    }

    pub fn start(&mut self, id: &str) -> bool {
        self.transition(id, State::Queued, State::Running)
    }

    pub fn finish(&mut self, id: &str) -> bool {
        self.transition(id, State::Running, State::Succeeded)
    }

    pub fn fail(&mut self, id: &str, reason: &str) -> bool {
        if !self.transition(id, State::Running, State::Failed) {
            return false;
        }
        self.jobs.get_mut(id).unwrap().last_error = Some(reason.to_owned());
        true
    }

    pub fn retry(&mut self, id: &str) -> bool {
        self.transition(id, State::Failed, State::Queued)
    }

    fn transition(&mut self, id: &str, before: State, after: State) -> bool {
        let Some(job) = self.jobs.get_mut(id) else {
            return false;
        };
        if job.state != before {
            return false;
        }
        job.state = after;
        true
    }

    pub fn get(&self, id: &str) -> Option<&Job> {
        self.jobs.get(id)
    }

    pub fn jobs(&self) -> impl Iterator<Item = &Job> {
        self.jobs.values()
    }
}
