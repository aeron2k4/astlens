//! Catalog statistics used by the display layer.
use crate::store::Store;

#[derive(Debug, PartialEq, Eq)]
pub struct CatalogStats {
    pub count: usize,
    pub bytes: u64,
}

pub fn snapshot(store: &Store) -> CatalogStats {
    CatalogStats {
        count: store.objects().count(),
        bytes: store.objects().map(|object| object.bytes).sum(),
    }
}
