use agent_fixture::{archive, settings::Settings};

#[test]
fn effective_defaults_and_independent_overrides() {
    let defaults = Settings::from_overrides(None, None);
    assert_eq!((defaults.history_days, defaults.worker_timeout_seconds), (7, 25));
    let overrides = Settings::from_overrides(Some(30), None);
    assert_eq!((overrides.history_days, overrides.worker_timeout_seconds), (30, 25));
    let overrides = Settings::from_overrides(None, Some(60));
    assert_eq!((overrides.history_days, overrides.worker_timeout_seconds), (7, 60));
    assert_eq!((archive::LEGACY_HISTORY_DAYS, archive::LEGACY_WORKER_TIMEOUT_SECONDS), (90, 45));
}

#[test]
fn operations_documentation_matches_configuration() {
    let config = include_str!("../config/defaults.conf");
    let ops = include_str!("../docs/operations.md");
    assert!(config.lines().any(|line| line.split_once('=').is_some_and(|(k,v)| k.trim()=="history_days" && v.trim()=="7")));
    assert!(config.lines().any(|line| line.split_once('=').is_some_and(|(k,v)| k.trim()=="worker_timeout_seconds" && v.trim()=="25")));
    assert!(ops.contains("7 days"));
    assert!(ops.contains("25 seconds"));
    assert!(!ops.contains("14 days"));
    assert!(!ops.contains("45 seconds"));
}
