//! Active readers hold a lease on an object until a given day.
use std::collections::BTreeMap;

#[derive(Default)]
pub struct Leases {
    deadlines: BTreeMap<String, u32>,
}

impl Leases {
    pub fn acquire(&mut self, id: &str, until_day: u32) {
        self.deadlines
            .entry(id.to_owned())
            .and_modify(|existing| *existing = (*existing).max(until_day))
            .or_insert(until_day);
    }

    pub fn release(&mut self, id: &str) {
        self.deadlines.remove(id);
    }

    /// A lease remains active throughout its last promised day.
    pub fn active(&self, id: &str, today: u32) -> bool {
        self.deadlines.get(id).is_some_and(|until| *until >= today)
    }
}
