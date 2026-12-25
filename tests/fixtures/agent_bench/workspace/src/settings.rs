//! Default service configuration with independent caller overrides.
#[derive(Debug, PartialEq, Eq)]
pub struct Settings {
    pub history_days: u32,
    pub worker_timeout_seconds: u32,
}

impl Settings {
    pub fn from_overrides(history_days: Option<u32>, worker_timeout_seconds: Option<u32>) -> Self {
        let defaults = include_str!("../config/defaults.conf");
        let read = |key| {
            defaults
                .lines()
                .filter_map(|line| line.split_once('='))
                .find(|(name, _)| name.trim() == key)
                .map(|(_, value)| value.trim().parse::<u32>().unwrap())
                .unwrap()
        };
        Self {
            history_days: history_days.unwrap_or_else(|| read("history_days")),
            worker_timeout_seconds: worker_timeout_seconds
                .unwrap_or_else(|| read("worker_timeout_seconds")),
        }
    }
}
