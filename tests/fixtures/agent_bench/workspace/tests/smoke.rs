use agent_fixture::{archive::archive_quota, limits::request_quota, queue::Queue, report, settings::Settings};

#[test]
fn valid_quota_works() {
    assert_eq!(request_quota(8, None), Ok(8));
    assert_eq!(request_quota(8, Some(3)), Ok(3));
    assert_eq!(archive_quota(100), 64);
}

#[test]
fn normal_job_lifecycle_works() {
    let mut queue = Queue::default();
    assert!(queue.submit("a"));
    assert!(!queue.submit("a"));
    assert!(queue.start("a"));
    assert!(queue.finish("a"));
    assert_eq!(report::summarize(&queue).succeeded, 1);
}

#[test]
fn explicit_settings_override_defaults() {
    let settings = Settings::from_overrides(Some(3), Some(9));
    assert_eq!(settings.history_days, 3);
    assert_eq!(settings.worker_timeout_seconds, 9);
}
