//! Legacy export integrity labels.
pub fn normalize_label(label: &str) -> String {
    label.trim().to_ascii_lowercase()
}

pub fn compare_labels(left: &str, right: &str) -> bool {
    normalize_label(left) == normalize_label(right)
}
