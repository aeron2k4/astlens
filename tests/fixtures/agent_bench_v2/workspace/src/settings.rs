//! Read installed import policy with independently optional overrides.
#[derive(Debug, PartialEq, Eq)]
pub struct ImportPolicy {
    pub max_parallel_imports: u32,
    pub verify_checksums: bool,
}

impl ImportPolicy {
    pub fn resolve(parallel: Option<u32>, verify: Option<bool>) -> Self {
        let config = include_str!("../config/service.conf");
        let get = |key| {
            config
                .lines()
                .filter_map(|line| line.split_once('='))
                .find(|(name, _)| name.trim() == key)
                .map(|(_, value)| value.trim())
                .unwrap()
        };
        Self {
            max_parallel_imports: parallel
                .unwrap_or_else(|| get("max_parallel_imports").parse().unwrap()),
            verify_checksums: verify
                .unwrap_or_else(|| get("verify_checksums").parse().unwrap()),
        }
    }
}
