//! Request capacity validation.
pub const MAX_LIMIT: u32 = 64;

#[derive(Debug, PartialEq, Eq)]
pub enum LimitError {
    InvalidDefault,
    InvalidOverride,
}

impl std::fmt::Display for LimitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidDefault => write!(f, "default quota must be in 1..=64"),
            Self::InvalidOverride => write!(f, "explicit quota must be in 1..=64"),
        }
    }
}

pub fn request_quota(default: u32, explicit: Option<u32>) -> Result<u32, LimitError> {
    if default == 0 || default > MAX_LIMIT {
        return Err(LimitError::InvalidDefault);
    }
    Ok(explicit.filter(|v| (1..=MAX_LIMIT).contains(v)).unwrap_or(default))
}
