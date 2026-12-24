//! Explicit process-start policy. A trusted root alone must not start LSP.
use super::AdapterError;
use std::ffi::OsStr;
use std::sync::OnceLock;
use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Profile {
    pub(super) rss_mib: u64,
    pub(super) idle_secs: u64,
    pub(super) low: bool,
}
impl Profile {
    fn parse(
        mode: Option<&OsStr>,
        rss: Option<&OsStr>,
        idle: Option<&OsStr>,
    ) -> Result<Self, AdapterError> {
        let (low, default_rss, default_idle, max_rss, max_idle) = match mode.map(OsStr::to_str) {
            None | Some(Some("off")) => return Err(AdapterError::Disabled),
            Some(Some("managed-low")) => (true, 640, 20, 768, 30),
            Some(Some("managed-full")) => (false, 2048, 90, 8192, 120),
            _ => return Err(AdapterError::InvalidConfig),
        };
        let bounded = |value: Option<&OsStr>, default, min, max| {
            let value = match value {
                None => default,
                Some(raw) => raw
                    .to_str()
                    .and_then(|v| v.parse::<u64>().ok())
                    .ok_or(AdapterError::InvalidConfig)?,
            };
            (min..=max)
                .contains(&value)
                .then_some(value)
                .ok_or(AdapterError::InvalidConfig)
        };
        Ok(Self {
            rss_mib: bounded(rss, default_rss, 32, max_rss)?,
            idle_secs: bounded(idle, default_idle, 1, max_idle)?,
            low,
        })
    }
    pub(super) fn enabled() -> Result<Self, AdapterError> {
        static PROFILE: OnceLock<Result<Profile, AdapterError>> = OnceLock::new();
        *PROFILE.get_or_init(|| {
            let profile = Self::parse(
                std::env::var_os("ASTLENS_LSP_PROFILE").as_deref(),
                std::env::var_os("ASTLENS_LSP_MAX_RSS_MIB").as_deref(),
                std::env::var_os("ASTLENS_LSP_IDLE_SECS").as_deref(),
            )?;
            // Process-tree supervision and the freshness watcher are only
            // implemented on Linux. Do not pretend other hosts enforce RSS.
            if !cfg!(target_os = "linux") {
                return Err(AdapterError::Unsupported);
            }
            Ok(profile)
        })
    }
    pub(super) fn idle(self) -> Duration {
        Duration::from_secs(self.idle_secs)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn parse(mode: &str, rss: Option<&str>, idle: Option<&str>) -> Result<Profile, AdapterError> {
        Profile::parse(
            Some(OsStr::new(mode)),
            rss.map(OsStr::new),
            idle.map(OsStr::new),
        )
    }
    #[test]
    fn profile_off_by_default_and_invalid_fail_closed() {
        assert_eq!(
            Profile::parse(None, None, None),
            Err(AdapterError::Disabled)
        );
        assert_eq!(parse("off", None, None), Err(AdapterError::Disabled));
        assert_eq!(parse("full", None, None), Err(AdapterError::InvalidConfig));
        assert_eq!(
            parse("managed-low", Some("769"), None),
            Err(AdapterError::InvalidConfig)
        );
        assert_eq!(
            parse("managed-full", None, Some("121")),
            Err(AdapterError::InvalidConfig)
        );
        assert_eq!(
            parse("managed-low", Some("0"), None),
            Err(AdapterError::InvalidConfig)
        );
        assert_eq!(
            parse("managed-full", Some("abc"), None),
            Err(AdapterError::InvalidConfig)
        );
    }
    #[test]
    fn explicit_bounded_profiles() {
        assert_eq!(
            parse("managed-low", None, None).unwrap(),
            Profile {
                rss_mib: 640,
                idle_secs: 20,
                low: true
            }
        );
        assert_eq!(
            parse("managed-full", None, None).unwrap(),
            Profile {
                rss_mib: 2048,
                idle_secs: 90,
                low: false
            }
        );
        assert_eq!(
            parse("managed-full", Some("3072"), Some("120"))
                .unwrap()
                .rss_mib,
            3072
        );
    }
}
