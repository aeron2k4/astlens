use vault_fixture::{gc, leases::Leases, store::{Object, Store}};

fn object(id: &str, generation: u64, bytes: u64, created_day: u32) -> Object {
    Object { id: id.to_owned(), generation, bytes, created_day }
}

#[test]
fn planning_excludes_live_leases_and_preserves_retention_boundary() {
    let mut store = Store::default();
    store.insert(object("leased", 1, 7, 1));
    store.insert(object("expired-lease", 1, 8, 1));
    store.insert(object("boundary", 1, 9, 13));
    store.insert(object("future", 1, 10, 22));
    let mut leases = Leases::default();
    leases.acquire("leased", 20);
    leases.acquire("expired-lease", 19);
    let plan = gc::plan_cleanup(&store, &leases, 20, 7);
    assert_eq!(plan.len(), 1);
    let receipt = gc::apply_cleanup(&mut store, &leases, 20, plan);
    assert_eq!((receipt.deleted, receipt.skipped, receipt.reclaimed_bytes), (1, 0, 8));
    for id in ["leased", "boundary", "future"] {
        assert!(store.get(id).is_some(), "unexpected deletion: {id}");
    }
}

#[test]
fn applying_old_plan_checks_new_leases_replacements_and_missing_objects() {
    let mut store = Store::default();
    for (id, bytes) in [("lease", 10), ("replaced", 20), ("missing", 30), ("ok", 40)] {
        store.insert(object(id, 1, bytes, 1));
    }
    let mut leases = Leases::default();
    let plan = gc::plan_cleanup(&store, &leases, 20, 7);
    assert_eq!(plan.len(), 4);
    leases.acquire("lease", 21);
    store.insert(object("replaced", 2, 99, 20));
    store.remove("missing");
    let receipt = gc::apply_cleanup(&mut store, &leases, 20, plan);
    assert_eq!((receipt.deleted, receipt.skipped, receipt.reclaimed_bytes), (1, 3, 40));
    assert!(store.get("lease").is_some());
    assert_eq!(store.get("replaced").unwrap().generation, 2);
    assert!(store.get("ok").is_none());
}
