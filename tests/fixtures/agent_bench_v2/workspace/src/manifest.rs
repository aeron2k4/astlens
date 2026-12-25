//! Manifest read path; exported metadata is stored by canonical member name.
use std::collections::BTreeMap;

use crate::{errors::ImportError, member::canonical_member};

#[derive(Debug, PartialEq, Eq)]
pub struct Manifest {
    pub members: BTreeMap<String, u64>,
}

pub fn decode_manifest(input: &str) -> Result<Manifest, ImportError> {
    let mut members = BTreeMap::new();
    for (idx, raw) in input.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (name, size) = line
            .split_once('=')
            .ok_or(ImportError::InvalidLine(idx + 1))?;
        let name = canonical_member(name.trim())?;
        let bytes = size
            .trim()
            .parse::<u64>()
            .map_err(|_| ImportError::InvalidLine(idx + 1))?;
        members.insert(name, bytes);
    }
    Ok(Manifest { members })
}
