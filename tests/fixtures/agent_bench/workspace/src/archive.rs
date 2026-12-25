//! Archived imports use their own independent policy.
pub const LEGACY_HISTORY_DAYS: u32 = 90;
pub const LEGACY_WORKER_TIMEOUT_SECONDS: u32 = 45;

/// Old archive formats clamp quotas; requests are validated separately.
pub fn archive_quota(v: u32) -> u32 {
    v.clamp(1, 64)
}
