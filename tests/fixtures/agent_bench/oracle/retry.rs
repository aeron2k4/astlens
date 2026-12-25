use agent_fixture::{queue::{Queue, State}, report};

#[test]
fn retry_updates_job_and_report_without_double_counting() {
    let mut queue = Queue::default();
    assert!(queue.submit("a"));
    assert!(!queue.retry("a"));
    assert!(!queue.retry("missing"));
    assert!(queue.start("a"));
    assert!(!queue.retry("a"));
    assert!(queue.fail("a", "temporary"));
    assert_eq!(report::summarize(&queue).retried, 0);
    assert!(queue.retry("a"));
    assert!(!queue.retry("a"));
    let job = queue.get("a").unwrap();
    assert_eq!(job.state, State::Queued);
    assert_eq!(job.attempt, 2);
    assert_eq!(job.last_error, None);
    let summary = report::summarize(&queue);
    assert_eq!(summary.queued, 1);
    assert_eq!(summary.failed, 0);
    assert_eq!(summary.retried, 1);
    assert!(queue.start("a"));
    assert!(queue.fail("a", "again"));
    assert!(queue.retry("a"));
    assert_eq!(queue.get("a").unwrap().attempt, 3);
    assert_eq!(report::summarize(&queue).retried, 1);
    assert!(queue.start("a"));
    assert!(queue.finish("a"));
    assert!(!queue.retry("a"));
    assert_eq!(report::summarize(&queue).retried, 1);
}

#[test]
fn report_counts_distinct_retried_jobs() {
    let mut queue = Queue::default();
    for id in ["a", "b"] {
        assert!(queue.submit(id));
        assert!(queue.start(id));
        assert!(queue.fail(id, "retry"));
        assert!(queue.retry(id));
    }
    assert_eq!(report::summarize(&queue).retried, 2);
}
