//! Object metadata in the local archive catalog.
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    pub id: String,
    pub generation: u64,
    pub bytes: u64,
    pub created_day: u32,
}

#[derive(Default)]
pub struct Store {
    objects: BTreeMap<String, Object>,
}

impl Store {
    pub fn insert(&mut self, object: Object) -> Option<Object> {
        self.objects.insert(object.id.clone(), object)
    }

    pub fn get(&self, id: &str) -> Option<&Object> {
        self.objects.get(id)
    }

    pub fn remove(&mut self, id: &str) -> Option<Object> {
        self.objects.remove(id)
    }

    pub fn objects(&self) -> impl Iterator<Item = &Object> {
        self.objects.values()
    }
}
