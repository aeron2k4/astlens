use vault_fixture::{export, settings::ImportPolicy};

#[test]
fn installed_policy_defaults_and_independent_overrides() {
    let p = ImportPolicy::resolve(None, None);
    assert_eq!((p.max_parallel_imports, p.verify_checksums), (2, true));
    let p = ImportPolicy::resolve(Some(7), None);
    assert_eq!((p.max_parallel_imports, p.verify_checksums), (7, true));
    let p = ImportPolicy::resolve(None, Some(false));
    assert_eq!((p.max_parallel_imports, p.verify_checksums), (2, false));
    assert_eq!(export::EXPORT_PARALLELISM, 4);
    assert!(!export::EXPORT_VERIFY_CHECKSUMS);
}

#[test]
fn configuration_and_operator_runbook_agree() {
    let cfg = include_str!("../config/service.conf");
    let docs = include_str!("../docs/import-operations.md");
    assert!(cfg.lines().any(|line| line.split_once('=').is_some_and(|(k, v)| k.trim() == "max_parallel_imports" && v.trim() == "2")));
    assert!(cfg.lines().any(|line| line.split_once('=').is_some_and(|(k, v)| k.trim() == "verify_checksums" && v.trim() == "true")));
    assert!(docs.contains("2 parallel imports"));
    assert!(docs.contains("enabled by default"));
    assert!(!docs.contains("4 parallel imports"));
    assert!(!docs.contains("disabled by default"));
}
