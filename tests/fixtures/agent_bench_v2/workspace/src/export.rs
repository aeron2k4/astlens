//! Export defaults are independent of incoming archive policy.
pub const EXPORT_PARALLELISM: u32 = 4;
pub const EXPORT_VERIFY_CHECKSUMS: bool = false;

pub fn suggested_chunk_bytes(objects: usize) -> usize {
    if objects > 100 { 1024 * 1024 } else { 128 * 1024 }
}
