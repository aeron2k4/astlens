use vault_fixture::{
    checksum, gc, leases::Leases, manifest::decode_manifest, settings::ImportPolicy,
    stats, store::{Object, Store},
};

#[test]
fn valid_manifest_and_export_labels() {
    let parsed = decode_manifest("# members\na/./item = 12\nb = 4").unwrap();
    assert_eq!(parsed.members["a/item"], 12);
    assert_eq!(parsed.members["b"], 4);
    assert!(checksum::compare_labels(" ABC ", "abc"));
}

#[test]
fn old_unleased_item_is_reclaimed() {
    let mut store = Store::default();
    store.insert(Object {
        id: "x".to_owned(), generation: 1, bytes: 12, created_day: 1,
    });
    let leases = Leases::default();
    let plan = gc::plan_cleanup(&store, &leases, 20, 7);
    assert_eq!(plan.len(), 1);
    let receipt = gc::apply_cleanup(&mut store, &leases, 20, plan);
    assert_eq!((receipt.deleted, receipt.skipped, receipt.reclaimed_bytes), (1, 0, 12));
    assert_eq!(stats::snapshot(&store).count, 0);
}

#[test]
fn caller_overrides_independent_import_defaults() {
    let policy = ImportPolicy::resolve(Some(1), Some(true));
    assert_eq!(policy.max_parallel_imports, 1);
    assert!(policy.verify_checksums);
}
