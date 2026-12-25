//! Archive member names are portable slash-separated relative paths.
use crate::errors::ImportError;

pub fn canonical_member(input: &str) -> Result<String, ImportError> {
    if input.starts_with('/') || input.contains('\\') || input.is_empty() {
        return Err(ImportError::InvalidMember(input.to_owned()));
    }
    let mut clean = Vec::new();
    for part in input.split('/') {
        match part {
            "" | "." => continue,
            ".." => return Err(ImportError::InvalidMember(input.to_owned())),
            name => clean.push(name),
        }
    }
    if clean.is_empty() {
        return Err(ImportError::InvalidMember(input.to_owned()));
    }
    Ok(clean.join("/"))
}
