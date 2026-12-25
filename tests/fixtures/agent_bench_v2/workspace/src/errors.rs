//! Public diagnostics emitted by the archive import boundary.
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportError {
    InvalidLine(usize),
    InvalidMember(String),
    DuplicateMember(String),
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLine(line) => write!(f, "invalid manifest record at line {line}"),
            Self::InvalidMember(name) => write!(f, "unsafe archive member: {name}"),
            Self::DuplicateMember(name) => write!(f, "duplicate archive member: {name}"),
        }
    }
}

impl std::error::Error for ImportError {}
