//! Two-step cleanup: plan from catalog snapshot, then apply after operator review.
use crate::{leases::Leases, store::Store};

pub struct Plan {
    candidates: Vec<String>,
}

impl Plan {
    pub fn len(&self) -> usize {
        self.candidates.len()
    }

    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub deleted: usize,
    pub skipped: usize,
    pub reclaimed_bytes: u64,
}

pub fn plan_cleanup(store: &Store, _leases: &Leases, today: u32, retention_days: u32) -> Plan {
    let candidates = store
        .objects()
        .filter(|object| today.saturating_sub(object.created_day) > retention_days)
        .map(|object| object.id.clone())
        .collect();
    Plan { candidates }
}

pub fn apply_cleanup(store: &mut Store, _leases: &Leases, _today: u32, plan: Plan) -> Receipt {
    let mut receipt = Receipt::default();
    for id in plan.candidates {
        if let Some(removed) = store.remove(&id) {
            receipt.deleted += 1;
            receipt.reclaimed_bytes += removed.bytes;
        } else {
            receipt.skipped += 1;
        }
    }
    receipt
}
