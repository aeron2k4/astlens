//! Checked byte/LSP coordinate conversion and local file URI validation.
//!
//! LSP positions are zero-based and use the negotiated encoding, which may
//! differ from the byte offsets used by Tree-sitter. Out-of-range positions
//! and positions inside UTF-8 code points or UTF-16 surrogate pairs are
//! rejected rather than clamped. URI decoding is intentionally conservative:
//! it accepts local absolute paths only, with no query, fragment, or traversal.

use serde::{Deserialize, Serialize};
use std::ops::Range;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PositionEncoding {
    Utf8,
    Utf16,
    Utf32,
}

impl PositionEncoding {
    /// LSP defaults to UTF-16 if the server does not advertise an encoding.
    pub fn from_server(value: Option<&serde_json::Value>) -> Option<Self> {
        match value {
            None => Some(Self::Utf16),
            Some(value) => match value.as_str()? {
                "utf-8" => Some(Self::Utf8),
                "utf-16" => Some(Self::Utf16),
                "utf-32" => Some(Self::Utf32),
                _ => None,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Position {
    pub line: u32,
    pub character: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PositionRange {
    pub start: Position,
    pub end: Position,
}

impl PositionRange {
    pub fn is_ordered(self) -> bool {
        self.start <= self.end
    }

    pub fn byte_range(self, source: &str, encoding: PositionEncoding) -> Option<Range<usize>> {
        if !self.is_ordered() {
            return None;
        }
        let start = position_to_byte(source, self.start, encoding)?;
        let end = position_to_byte(source, self.end, encoding)?;
        Some(start..end)
    }
}

// LSP recognises LF, CRLF and bare CR as line separators. Return the end of
// the content plus the start of the next line, if there is a separator.
fn line_end(bytes: &[u8], start: usize) -> (usize, Option<usize>) {
    let Some(offset) = bytes[start..]
        .iter()
        .position(|&b| b == b'\n' || b == b'\r')
    else {
        return (bytes.len(), None);
    };
    let end = start + offset;
    let length = if bytes[end] == b'\r' && bytes.get(end + 1) == Some(&b'\n') {
        2
    } else {
        1
    };
    (end, Some(end + length))
}

pub fn byte_to_position(source: &str, byte: usize, encoding: PositionEncoding) -> Option<Position> {
    if byte > source.len() || !source.is_char_boundary(byte) {
        return None;
    }
    let (mut start, mut line) = (0, 0u32);
    loop {
        let (end, next) = line_end(source.as_bytes(), start);
        if byte <= end {
            let prefix = source.get(start..byte)?;
            let units = match encoding {
                PositionEncoding::Utf8 => prefix.len(),
                PositionEncoding::Utf16 => prefix.encode_utf16().count(),
                PositionEncoding::Utf32 => prefix.chars().count(),
            };
            return Some(Position {
                line,
                character: u32::try_from(units).ok()?,
            });
        }
        let next = next?;
        // In particular, the LF inside a CRLF pair is not an LSP position.
        if byte < next {
            return None;
        }
        start = next;
        line = line.checked_add(1)?;
    }
}

pub fn position_to_byte(
    source: &str,
    position: Position,
    encoding: PositionEncoding,
) -> Option<usize> {
    let mut start = 0;
    for _ in 0..position.line {
        start = line_end(source.as_bytes(), start).1?;
    }
    let (end, _) = line_end(source.as_bytes(), start);
    let line = source.get(start..end)?;
    let target = usize::try_from(position.character).ok()?;
    if encoding == PositionEncoding::Utf8 {
        return (target <= line.len() && line.is_char_boundary(target)).then(|| start + target);
    }

    let mut units = 0usize;
    for (byte, ch) in line.char_indices() {
        if units == target {
            return Some(start + byte);
        }
        units = units.checked_add(match encoding {
            PositionEncoding::Utf16 => ch.len_utf16(),
            PositionEncoding::Utf32 => 1,
            PositionEncoding::Utf8 => unreachable!(),
        })?;
        if units > target {
            return None;
        }
    }
    (units == target).then_some(end)
}

/// Encode an absolute local path as a file URI. Reject non-UTF-8 and UNC
/// paths instead of making a lossy path that could name a different file.
pub fn path_to_file_uri(path: &Path) -> Option<String> {
    if !path.is_absolute() {
        return None;
    }
    let raw = path.to_str()?;
    #[cfg(windows)]
    let raw = {
        // canonicalize() on Windows returns a verbatim drive path.
        let raw = raw.strip_prefix(r"\\?\").unwrap_or(raw).replace('\\', "/");
        let bytes = raw.as_bytes();
        if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || bytes[1..3] != *b":/" {
            return None;
        }
        format!("/{raw}")
    };
    #[cfg(not(windows))]
    let raw = raw.to_owned();

    if !valid_uri_path(&raw) {
        return None;
    }
    let mut uri = String::from("file://");
    for (i, b) in raw.bytes().enumerate() {
        let drive_colon = cfg!(windows) && i == 2 && b == b':';
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') || drive_colon
        {
            uri.push(char::from(b));
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            uri.push('%');
            uri.push(char::from(HEX[usize::from(b >> 4)]));
            uri.push(char::from(HEX[usize::from(b & 0xf)]));
        }
    }
    Some(uri)
}

fn valid_uri_path(path: &str) -> bool {
    if !path.starts_with('/') || path.starts_with("//") || path.contains(['\\', '\0']) {
        return false;
    }
    if path.split('/').any(|part| matches!(part, "." | "..")) {
        return false;
    }
    #[cfg(windows)]
    {
        let bytes = path.as_bytes();
        if bytes.len() < 4
            || !bytes[1].is_ascii_alphabetic()
            || bytes[2..4] != *b":/"
            || path[3..].contains(':')
        {
            return false;
        }
    }
    true
}

/// Decode file:// or file://localhost/ only; never accept a remote host,
/// percent-encoded slash/backslash, a parent component, or a URL fragment.
pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    if !uri.is_ascii()
        || uri.contains(['?', '#', '\\'])
        || uri.bytes().any(|b| b.is_ascii_control() || b == b' ')
    {
        return None;
    }
    let prefix = uri.get(..7)?;
    if !prefix.eq_ignore_ascii_case("file://") {
        return None;
    }
    let rest = &uri[7..];
    let raw = if rest.starts_with('/') {
        rest
    } else if rest.get(..9)?.eq_ignore_ascii_case("localhost") {
        rest.get(9..)?.strip_prefix('/').map(|_| &rest[9..])?
    } else {
        return None;
    };
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            let high = char::from(*bytes.get(i + 1)?).to_digit(16)?;
            let low = char::from(*bytes.get(i + 2)?).to_digit(16)?;
            let decoded_byte = ((high << 4) | low) as u8;
            if matches!(decoded_byte, b'/' | b'\\' | b'\0') {
                return None;
            }
            decoded.push(decoded_byte);
            i += 3;
        } else {
            decoded.push(b);
            i += 1;
        }
    }
    let path = String::from_utf8(decoded).ok()?;
    if !valid_uri_path(&path) {
        return None;
    }
    #[cfg(windows)]
    let path = path[1..].replace('/', "\\");
    let path = PathBuf::from(path);
    path.is_absolute().then_some(path)
}

/// Canonicalize a returned location and require an existing regular file
/// under the selected canonical workspace. Symbol/byte/snapshot validation
/// is a separate caller responsibility. No source contents are read here.
pub fn workspace_file_uri(root: &Path, uri: &str) -> Option<PathBuf> {
    let decoded = file_uri_to_path(uri)?;
    // Compare normalized URI spellings before any filesystem lookup. On
    // Windows this also compares ordinary drive paths to canonical verbatim
    // drive paths without treating a UNC location as local.
    let spelling = path_to_file_uri(&decoded)?;
    let root_uri = path_to_file_uri(root)?;
    let before = root_uri.trim_end_matches('/');
    if !spelling
        .strip_prefix(before)
        .is_some_and(|tail| tail.starts_with('/') && tail.len() > 1)
    {
        return None;
    }
    let path = decoded.canonicalize().ok()?;
    // Reject aliases (including a symlink to a different file inside root)
    // rather than attaching their locations to another corpus identity.
    (path != root
        && path.starts_with(root)
        && path_to_file_uri(&path)? == spelling
        && path.is_file())
    .then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(line: u32, character: u32) -> Position {
        Position { line, character }
    }

    #[test]
    fn checked_unicode_coordinates() {
        let source = "aé🦀漢\r\nβ\n";
        for (encoding, character) in [
            (PositionEncoding::Utf8, 7),
            (PositionEncoding::Utf16, 4),
            (PositionEncoding::Utf32, 3),
        ] {
            assert_eq!(byte_to_position(source, 7, encoding), Some(p(0, character)));
            assert_eq!(position_to_byte(source, p(0, character), encoding), Some(7));
            assert_eq!(byte_to_position(source, 12, encoding), Some(p(1, 0)));
            assert_eq!(
                position_to_byte(source, p(2, 0), encoding),
                Some(source.len())
            );
            assert_eq!(position_to_byte(source, p(3, 0), encoding), None);
            assert_eq!(byte_to_position(source, 11, encoding), None);
            assert_eq!(byte_to_position(source, 2, encoding), None);
        }
        assert_eq!(
            position_to_byte(source, p(0, 3), PositionEncoding::Utf16),
            None
        );
        assert_eq!(
            position_to_byte(source, p(0, 2), PositionEncoding::Utf8),
            None
        );
        assert_eq!(
            position_to_byte(source, p(0, 5), PositionEncoding::Utf32),
            None
        );
        assert_eq!(
            byte_to_position(source, 10, PositionEncoding::Utf8),
            Some(p(0, 10))
        );
    }

    #[test]
    fn empty_range_and_line_endings() {
        for encoding in [
            PositionEncoding::Utf8,
            PositionEncoding::Utf16,
            PositionEncoding::Utf32,
        ] {
            assert_eq!(byte_to_position("", 0, encoding), Some(p(0, 0)));
            assert_eq!(position_to_byte("", p(0, 1), encoding), None);
            assert_eq!(byte_to_position("x\ry", 2, encoding), Some(p(1, 0)));
            assert_eq!(position_to_byte("x\r\ny", p(1, 0), encoding), Some(3));
            assert_eq!(position_to_byte("x\r\ny", p(0, 2), encoding), None);
            assert_eq!(
                PositionRange {
                    start: p(1, 0),
                    end: p(0, 0)
                }
                .byte_range("x\ny", encoding),
                None
            );
            assert_eq!(
                PositionRange {
                    start: p(0, 0),
                    end: p(0, 0)
                }
                .byte_range("", encoding),
                Some(0..0)
            );
        }
    }

    #[test]
    fn uri_roundtrip_and_containment() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        // '?' is disallowed in filenames on Windows; '#' exercises URI escaping
        // on both platforms, not a fragment in a path.
        let file = root.join("tiếng việt #.rs");
        std::fs::write(&file, "").unwrap();
        let file = file.canonicalize().unwrap();
        let uri = path_to_file_uri(&file).unwrap();
        assert!(uri.contains("%20"));
        assert!(uri.contains("%23"));
        assert_eq!(workspace_file_uri(&root, &uri), Some(file));
        let outside = tempfile::NamedTempFile::new().unwrap();
        let other = outside.path().canonicalize().unwrap();
        assert_eq!(
            workspace_file_uri(&root, &path_to_file_uri(&other).unwrap()),
            None
        );
        assert!(path_to_file_uri(Path::new("relative.rs")).is_none());
        for bad in [
            "file://remote/home/repo/a.rs",
            "file:///tmp/../a.rs",
            "file:///tmp/%2e%2e/a.rs",
            "file:///tmp/a%2fb.rs",
            "file:///tmp/a%5Cb.rs",
            "file:///tmp/a%00b.rs",
            "file:///tmp/a%GG.rs",
            "file:///tmp/a.rs#position",
            "file:///tmp/a.rs?query",
            "file:///tmp/with space.rs",
            "https://example.com/a.rs",
        ] {
            assert!(file_uri_to_path(bad).is_none(), "{bad}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_to_outside_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        let alias = root.join("outside.rs");
        std::os::unix::fs::symlink(outside.path(), &alias).unwrap();
        assert_eq!(
            workspace_file_uri(&root, &path_to_file_uri(&alias).unwrap()),
            None
        );
        let inside = root.join("inside.rs");
        std::fs::write(&inside, "").unwrap();
        let inside_alias = root.join("inside_alias.rs");
        std::os::unix::fs::symlink(&inside, &inside_alias).unwrap();
        assert_eq!(
            workspace_file_uri(&root, &path_to_file_uri(&inside_alias).unwrap()),
            None
        );
    }
}
