//! Exact-position, read-only Rust navigation. A trusted analyzer supplies
//! semantic source locations; we validate current source and target snapshots
//! and the exclusive workspace generation before returning them.
use super::*;
use crate::ast::parser::{self, Lang, SymbolKind};
use crate::index::{navigation, slash_path};
use crate::lsp::position::position_to_byte;
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::path::Component;
use std::sync::{Arc, Mutex, OnceLock};

const VALIDATION_RESERVE: Duration = Duration::from_millis(250);
const MAX_TOKEN_BYTES: usize = 512;
const MAX_PATH_BYTES: usize = 4096;
const MAX_FOCUS_ENTRIES: usize = 4096;

#[derive(Debug, Clone, Copy, Default, Deserialize, schemars::JsonSchema)]
pub enum InputEncoding {
    #[default]
    #[serde(rename = "utf-8")]
    Utf8,
    #[serde(rename = "utf-16")]
    Utf16,
    #[serde(rename = "utf-32")]
    Utf32,
}
impl From<InputEncoding> for PositionEncoding {
    fn from(value: InputEncoding) -> Self {
        match value {
            InputEncoding::Utf8 => Self::Utf8,
            InputEncoding::Utf16 => Self::Utf16,
            InputEncoding::Utf32 => Self::Utf32,
        }
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DefinitionParams {
    /// Exact Rust source file inside the workspace, relative or canonical absolute path.
    pub path: String,
    /// One-based line number of the identifier token to resolve.
    pub line: u32,
    /// One-based column in the specified encoding. Position must be within the
    /// identifier token, not whitespace or its exclusive end.
    pub column: u32,
    /// Coordinate encoding; UTF-8 byte column by default.
    #[serde(default)]
    pub encoding: InputEncoding,
    /// Optional directory restricting both source and returned definition.
    /// Does not expand execution trust or permit external libraries.
    pub dir: Option<String>,
}

#[derive(Serialize)]
struct Endpoint {
    path: String,
    /// Zero-based byte offsets in exact UTF-8 snapshot, end exclusive.
    start_byte: usize,
    end_byte: usize,
    /// One-based lines and UTF-8 byte columns (end exclusive).
    start_line: u32,
    start_column: u32,
    end_line: u32,
    end_column: u32,
    source_sha256: String,
    /// Identity is bound to this file snapshot and range, not a compiler ID.
    identity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    symbol: Option<navigation::SymbolIdentity>,
}

#[derive(Serialize)]
struct Reply {
    provider: &'static str,
    status: &'static str,
    scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<Endpoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<Endpoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    document_version: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reused: Option<bool>,
}
impl Reply {
    fn new() -> Self {
        Self {
            provider: "rust-analyzer",
            status: "unresolved",
            scope: ".".into(),
            source: None,
            target: None,
            generation: None,
            document_version: None,
            reused: None,
        }
    }
    fn failure(mut self, status: &'static str) -> Self {
        self.status = status;
        self.target = None;
        self
    }
}

fn checked_path(root: &Path, raw: &str, directory: bool) -> Option<PathBuf> {
    if raw.is_empty() || raw.len() > MAX_PATH_BYTES || raw.contains('\0') {
        return None;
    }
    let path = root.join(raw);
    if !path.starts_with(root)
        || path.components().any(|c| matches!(c, Component::ParentDir))
        || path.canonicalize().ok().as_deref() != Some(&path)
    {
        return None;
    }
    let meta = path.symlink_metadata().ok()?;
    if meta.file_type().is_symlink()
        || if directory {
            !meta.is_dir()
        } else {
            !meta.is_file()
        }
    {
        return None;
    }
    Some(path)
}

fn relative_label(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    relative.to_str()?;
    Some(if relative.as_os_str().is_empty() {
        ".".into()
    } else {
        slash_path(relative)
    })
}

/// Use the same targeted ignore-aware inventory rules as AST map focus.
/// Direct navigation does not depend on a global file-count cutoff; a
/// server-provided ignored path cannot become an automatic file read.
pub(super) fn visible(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    let (found, incomplete) = crate::git::list_focus_files(
        root,
        &[relative.to_owned()],
        false,
        1,
        MAX_FOCUS_ENTRIES,
        |_| true,
    );
    !incomplete && found.as_slice() == [relative.to_owned()]
}

fn identifier_at(tree: &tree_sitter::Tree, byte: usize) -> Option<Range<usize>> {
    let token = tree
        .root_node()
        .descendant_for_byte_range(byte, byte.checked_add(1)?)?;
    let range = token.byte_range();
    // Comments, strings, keywords and punctuation never become requests.
    // Refuse error recovery; generated/macro expansions are outside the
    // local source-level guarantee.
    (!tree.root_node().has_error()
        && token.child_count() == 0
        && matches!(
            token.kind(),
            "identifier" | "field_identifier" | "type_identifier"
        )
        && range.contains(&byte)
        && range.len() <= MAX_TOKEN_BYTES)
        .then_some(range)
}

/// Admit only an exact declaration name or an unambiguous simple local
/// binding. A server response that points to a call, import use or type
/// reference is not a verified definition merely because it is an identifier.
pub(crate) fn declaration_owner(
    tree: &tree_sitter::Tree,
    range: &Range<usize>,
) -> Option<Range<usize>> {
    if identifier_at(tree, range.start).as_ref() != Some(range) {
        return None;
    }
    let token = tree
        .root_node()
        .descendant_for_byte_range(range.start, range.end)?;
    let parent = token.parent()?;
    let named = matches!(
        parent.kind(),
        "function_item"
            | "function_signature_item"
            | "struct_item"
            | "enum_item"
            | "union_item"
            | "trait_item"
            | "mod_item"
            | "const_item"
            | "static_item"
            | "type_item"
            | "associated_type"
            | "macro_definition"
            | "field_declaration"
            | "enum_variant"
            | "type_parameter"
            | "const_parameter"
    );
    if named && parent.child_by_field_name("name") == Some(token) {
        return Some(parent.byte_range());
    }
    // Simple patterns only: a bare identifier in an arbitrary Rust pattern
    // could denote a constant or enum variant rather than a new binding.
    if matches!(parent.kind(), "let_declaration" | "parameter")
        && parent.child_by_field_name("pattern") == Some(token)
        && parent
            .named_children(&mut parent.walk())
            .any(|child| child.kind() == "mutable_specifier")
    {
        return Some(parent.byte_range());
    }
    None
}

fn parse_at(
    source: &str,
    deadline: Instant,
) -> Result<(tree_sitter::Tree, Vec<parser::Symbol>), AdapterError> {
    let (tree, symbols, incomplete) =
        parser::navigation_tree(Lang::Rust, source, remaining(deadline)?)
            .map_err(|_| AdapterError::Unsupported)?;
    remaining(deadline)?;
    if incomplete || tree.root_node().has_error() {
        return Err(AdapterError::Unsupported);
    }
    Ok((tree, symbols))
}

// Keep a small exact-byte syntax LRU solely for direct navigation. It
// stores no semantic answers, path authority, document version or generation.
// Every caller still independently reads and verifies current disk bytes.
const MAX_SYNTAX_ENTRIES: usize = 4;
const MAX_SYNTAX_WEIGHT: usize = 16 * 1024 * 1024;
struct DefinitionSyntax {
    source: String,
    tree: tree_sitter::Tree,
    symbols: Vec<parser::Symbol>,
    weight: usize,
}
#[derive(Default)]
struct SyntaxCache {
    entries: VecDeque<Arc<DefinitionSyntax>>,
    weight: usize,
}
impl SyntaxCache {
    fn get(&mut self, source: &str) -> Option<Arc<DefinitionSyntax>> {
        let index = self
            .entries
            .iter()
            .position(|entry| entry.source == source)?;
        let entry = self.entries.remove(index)?;
        self.entries.push_back(Arc::clone(&entry));
        Some(entry)
    }
    fn insert(&mut self, entry: Arc<DefinitionSyntax>) {
        if entry.weight > MAX_SYNTAX_WEIGHT {
            return;
        }
        if let Some(index) = self
            .entries
            .iter()
            .position(|old| old.source == entry.source)
            && let Some(old) = self.entries.remove(index)
        {
            self.weight = self.weight.saturating_sub(old.weight);
        }
        while self.entries.len() >= MAX_SYNTAX_ENTRIES
            || self.weight.saturating_add(entry.weight) > MAX_SYNTAX_WEIGHT
        {
            let Some(old) = self.entries.pop_front() else {
                break;
            };
            self.weight = self.weight.saturating_sub(old.weight);
        }
        self.weight = self.weight.saturating_add(entry.weight);
        self.entries.push_back(entry);
    }
}
static SYNTAX_CACHE: OnceLock<Mutex<SyntaxCache>> = OnceLock::new();
pub(super) fn clear_syntax_cache() {
    if let Some(cache) = SYNTAX_CACHE.get() {
        *cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SyntaxCache::default();
    }
}
fn parse_cached(source: &str, deadline: Instant) -> Result<Arc<DefinitionSyntax>, AdapterError> {
    remaining(deadline)?;
    let epoch = semantic_epoch();
    let cache = SYNTAX_CACHE.get_or_init(|| Mutex::new(SyntaxCache::default()));
    if let Ok(mut cache) = cache.try_lock()
        && let Some(hit) = cache.get(source)
    {
        remaining(deadline)?;
        return Ok(hit);
    }
    let (tree, symbols) = parse_at(source, deadline)?;
    // Tree-sitter storage is opaque; bound retained entries and source size
    // and use a conservative estimated node/symbol weight, not a hard RSS cap.
    let mut weight = source
        .len()
        .saturating_add(tree.root_node().descendant_count().saturating_mul(128));
    for symbol in &symbols {
        weight = weight
            .saturating_add(size_of::<parser::Symbol>())
            .saturating_add(symbol.name.len())
            .saturating_add(symbol.signature.len())
            .saturating_add(symbol.parent.as_ref().map_or(0, String::len));
    }
    let syntax = Arc::new(DefinitionSyntax {
        source: source.to_owned(),
        tree,
        symbols,
        weight,
    });
    if let Ok(mut cache) = cache.try_lock()
        && semantic_epoch() == epoch
    {
        cache.insert(Arc::clone(&syntax));
    }
    remaining(deadline)?;
    Ok(syntax)
}

fn hex(bytes: &[u8]) -> String {
    let mut value = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(value, "{byte:02x}");
    }
    value
}

fn endpoint(
    root: &Path,
    path: &Path,
    source: &str,
    range: Range<usize>,
    symbols: &[parser::Symbol],
    owner: Option<Range<usize>>,
) -> Option<Endpoint> {
    let relative = path.strip_prefix(root).ok()?;
    let label = relative_label(root, path)?;
    let token = source.get(range.clone())?;
    let start = byte_to_position(source, range.start, PositionEncoding::Utf8)?;
    let end = byte_to_position(source, range.end, PositionEncoding::Utf8)?;
    let source_hash = Sha256::digest(source.as_bytes());
    let mut fingerprint = Sha256::new();
    fingerprint.update(b"astlens-definition-v1\0");
    fingerprint.update((label.len() as u64).to_le_bytes());
    fingerprint.update(label.as_bytes());
    fingerprint.update(source_hash);
    fingerprint.update((range.start as u64).to_le_bytes());
    fingerprint.update((range.end as u64).to_le_bytes());

    // Optional structural symbol identity only for a unique matching
    // declaration, not for local bindings or ambiguous enclosing symbols.
    let name = token.strip_prefix("r#").unwrap_or(token);
    let mut matching = symbols.iter().filter(|symbol| {
        symbol.kind != SymbolKind::Impl
            && symbol.name == name
            && owner.as_ref().is_some_and(|owner| {
                symbol.start_byte == owner.start && symbol.end_byte == owner.end
            })
    });
    let symbol = matching
        .next()
        .filter(|_| matching.next().is_none())
        .and_then(|symbol| navigation::symbol_identity(relative, Lang::Rust, symbol, source));

    Some(Endpoint {
        path: label,
        start_byte: range.start,
        end_byte: range.end,
        start_line: start.line.checked_add(1)?,
        start_column: start.character.checked_add(1)?,
        end_line: end.line.checked_add(1)?,
        end_column: end.character.checked_add(1)?,
        source_sha256: hex(&source_hash),
        identity: hex(&fingerprint.finalize()),
        symbol,
    })
}

#[derive(Clone)]
struct Snapshot {
    source: String,
    known: KnownDocument,
}
impl Snapshot {
    fn read(root: &Path, path: &Path, deadline: Instant) -> Result<Self, AdapterError> {
        let (source, known) = read_open_snapshot(root, path, deadline)?;
        Ok(Self { source, known })
    }
    fn matches(&self, root: &Path, path: &Path, deadline: Instant) -> bool {
        Self::read(root, path, deadline)
            .is_ok_and(|now| self.source == now.source && self.known == now.known)
    }
}

pub fn find_definition(
    root: &Path,
    p: &DefinitionParams,
    current_root: impl Fn() -> bool,
) -> String {
    // Serialize structured statuses as the MCP text payload, matching the
    // existing tool transport. No unverified server text or absolute target
    // path is included in output.
    serde_json::to_string(&lookup(root, p, current_root)).expect("serializable definition response")
}

fn lookup(root: &Path, p: &DefinitionParams, current_root: impl Fn() -> bool) -> Reply {
    let epoch = semantic_epoch();
    let current_root = || current_root() && semantic_epoch() == epoch;
    let deadline = Instant::now() + MAX_SESSION_TIME;
    let query_deadline = deadline - VALIDATION_RESERVE;
    let mut result = Reply::new();
    let Some(line) = p.line.checked_sub(1) else {
        return result.failure("invalid_position");
    };
    let Some(character) = p.column.checked_sub(1) else {
        return result.failure("invalid_position");
    };
    let scope = match p.dir.as_deref() {
        Some(dir) => match checked_path(root, dir, true) {
            Some(scope) => scope,
            None => return result.failure("invalid_workspace"),
        },
        None => root.to_owned(),
    };
    result.scope = relative_label(root, &scope).unwrap_or_else(|| ".".into());
    let Some(path) = checked_path(root, &p.path, false).filter(|path| path.starts_with(&scope))
    else {
        return result.failure("invalid_workspace");
    };
    if Lang::from_path(&path) != Some(Lang::Rust) {
        return result.failure("unsupported");
    }
    if let Err(error) = Profile::enabled() {
        return result.failure(error.code());
    }
    if let Err(error) = TrustedConfig::from_env(&scope) {
        return result.failure(error.code());
    }
    if !cfg!(target_os = "linux") {
        return result.failure("unsupported");
    }
    if !visible(root, &path) {
        return result.failure("out_of_scope");
    }
    if remaining(query_deadline).is_err() {
        return result.failure("timeout");
    }
    let source = match Snapshot::read(root, &path, query_deadline) {
        Ok(source) => source,
        Err(error) => return result.failure(error.code()),
    };
    let Some(byte) = position_to_byte(
        &source.source,
        Position { line, character },
        p.encoding.into(),
    )
    .filter(|byte| *byte < source.source.len()) else {
        return result.failure("invalid_position");
    };
    let syntax = match parse_cached(&source.source, query_deadline) {
        Ok(syntax) => syntax,
        Err(error) => return result.failure(error.code()),
    };
    let Some(token) = identifier_at(&syntax.tree, byte) else {
        return result.failure("invalid_position");
    };
    result.source = endpoint(root, &path, &source.source, token, &[], None);
    if result.source.is_none() || !current_root() {
        return result.failure("stale");
    }

    let mut lease = match RustLease::checkout_at_epoch(&scope, &path, query_deadline, epoch) {
        Ok(lease) => lease,
        Err(error) => return result.failure(error.code()),
    };
    result.generation = Some(lease.generation());
    result.reused = Some(lease.reused());
    // Source eligibility may change before cold watcher creation; never
    // submit a query based on the earlier, unchecked inventory snapshot.
    if !current_root() || !visible(root, &path) || remaining(query_deadline).is_err() {
        let _ = lease.finish(false, deadline);
        return result.failure("stale");
    }
    let outcome = lease.definition_exact(&path, &source.source, byte, query_deadline);
    let (status, target, healthy) = match outcome {
        Ok((outcome, version)) => {
            result.document_version = version;
            let (status, endpoint) = match outcome {
                DefinitionOutcome::Located(loc) => validate_target(
                    root,
                    SourceSyntax {
                        path: &path,
                        snapshot: &source,
                        syntax: &syntax,
                        byte,
                    },
                    &lease,
                    loc,
                    deadline,
                ),
                DefinitionOutcome::Ambiguous => ("ambiguous", None),
                DefinitionOutcome::Unresolved => ("unresolved", None),
                DefinitionOutcome::OutOfScope => ("out_of_scope", None),
            };
            (
                status,
                endpoint,
                !matches!(status, "stale" | "invalid_response" | "timeout"),
            )
        }
        Err(error) => (error.code(), None, error == AdapterError::Warming),
    };
    let source_fresh =
        visible(root, &path) && source.matches(root, &path, deadline) && current_root();
    let target_fresh = target.as_ref().is_none_or(|(target_path, snapshot, _)| {
        // Same-file source and target validation share the exact same
        // independently reread snapshot. Distinct files still reread both.
        if target_path == &path {
            source_fresh
        } else {
            visible(root, target_path) && snapshot.matches(root, target_path, deadline)
        }
    });
    let fresh = source_fresh && target_fresh;
    let finished = lease.finish(healthy && fresh, deadline);
    if !fresh || !current_root() {
        return result.failure("stale");
    }
    // Warming and all successful RPC outcomes must pass the final authority
    // gate. For errors already denying evidence, retain the specific cause.
    if healthy && let Err(error) = finished {
        return result.failure(error.code());
    }
    result.status = status;
    if status == "resolved" {
        result.target = target.map(|(_, _, endpoint)| endpoint);
    }
    result
}

type CheckedTarget = (PathBuf, Snapshot, Endpoint);
struct SourceSyntax<'a> {
    path: &'a Path,
    snapshot: &'a Snapshot,
    syntax: &'a Arc<DefinitionSyntax>,
    byte: usize,
}
fn validate_target(
    root: &Path,
    source: SourceSyntax<'_>,
    lease: &RustLease,
    loc: DefinitionLocation,
    deadline: Instant,
) -> (&'static str, Option<CheckedTarget>) {
    if !loc.origin_matches(&source.snapshot.source, source.byte) {
        return ("invalid_response", None);
    }
    if Lang::from_path(&loc.path) != Some(Lang::Rust)
        || !lease.covers_target(&loc.path)
        || !visible(root, &loc.path)
    {
        return ("out_of_scope", None);
    }
    let (snapshot, syntax) = if loc.path == source.path {
        // The exact source snapshot/tree remains a valid candidate for
        // same-file declaration verification. Final byte/identity and
        // workspace generation checks still gate the whole RPC result.
        (source.snapshot.clone(), Arc::clone(source.syntax))
    } else {
        let snapshot = match Snapshot::read(root, &loc.path, deadline) {
            Ok(snapshot) => snapshot,
            Err(error) => return (error.code(), None),
        };
        let syntax = match parse_cached(&snapshot.source, deadline) {
            Ok(syntax) => syntax,
            Err(error) => return (error.code(), None),
        };
        (snapshot, syntax)
    };
    let Some(range) = loc
        .byte_range(&snapshot.source)
        .filter(|range| !range.is_empty())
    else {
        return ("invalid_response", None);
    };
    let Some(owner) = declaration_owner(&syntax.tree, &range) else {
        return ("unresolved", None);
    };
    let Some(endpoint) = endpoint(
        root,
        &loc.path,
        &snapshot.source,
        range,
        &syntax.symbols,
        Some(owner),
    ) else {
        return ("invalid_response", None);
    };
    ("resolved", Some((loc.path, snapshot, endpoint)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn syntax_cache_requires_exact_bytes_and_bounded_weight() {
        let mut cache = SyntaxCache::default();
        let build = |text: &str, weight| {
            let (tree, symbols) = parse_at(text, Instant::now() + Duration::from_secs(1)).unwrap();
            Arc::new(DefinitionSyntax {
                source: text.into(),
                tree,
                symbols,
                weight,
            })
        };
        let first = build("fn alpha() {}", 1);
        cache.insert(Arc::clone(&first));
        assert!(Arc::ptr_eq(&first, &cache.get("fn alpha() {}").unwrap()));
        assert!(cache.get("fn bravo() {}").is_none());
        for text in [
            "fn one() {}",
            "fn two() {}",
            "fn three() {}",
            "fn four() {}",
        ] {
            cache.insert(build(text, 1));
        }
        assert_eq!(cache.entries.len(), MAX_SYNTAX_ENTRIES);
        assert!(cache.get("fn alpha() {}").is_none());
        cache.insert(build("fn huge() {}", MAX_SYNTAX_WEIGHT + 1));
        assert!(cache.get("fn huge() {}").is_none());
    }
    #[test]
    fn exact_token_and_unicode_coordinates() {
        let text = "fn run() { let café = \"🦀\"; café; }\r\n";
        let (tree, _) = parse_at(text, Instant::now() + Duration::from_secs(1)).unwrap();
        let start = text.rfind("café").unwrap();
        for encoding in [
            PositionEncoding::Utf8,
            PositionEncoding::Utf16,
            PositionEncoding::Utf32,
        ] {
            let pos = byte_to_position(text, start, encoding).unwrap();
            assert_eq!(position_to_byte(text, pos, encoding), Some(start));
            assert_eq!(
                identifier_at(&tree, start),
                Some(start..start + "café".len())
            );
        }
        assert_eq!(identifier_at(&tree, start + "café".len()), None);
        assert_eq!(identifier_at(&tree, text.find('🦀').unwrap()), None);
    }

    #[test]
    fn only_exact_declaration_tokens_are_targets() {
        let text = "fn foo(mut foo: Foo) { let mut value = foo; bar(value); }";
        let (tree, _) = parse_at(text, Instant::now() + Duration::from_secs(1)).unwrap();
        assert!(declaration_owner(&tree, &(3..6)).is_some());
        let param = text.find("foo:").unwrap();
        assert!(declaration_owner(&tree, &(param..param + 3)).is_some());
        let type_use = text.find("Foo").unwrap();
        assert!(declaration_owner(&tree, &(type_use..type_use + 3)).is_none());
        let call = text.find("bar").unwrap();
        assert!(declaration_owner(&tree, &(call..call + 3)).is_none());
        let binding = text.find("value").unwrap();
        assert!(declaration_owner(&tree, &(binding..binding + 5)).is_some());
    }

    #[test]
    fn canonical_scope_and_ignore_gate() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::write(root.join("ok.rs"), "fn ok() {}").unwrap();
        std::fs::write(root.join(".ignore"), "hidden.rs\n").unwrap();
        std::fs::write(root.join("hidden.rs"), "fn hidden() {}").unwrap();
        assert!(checked_path(&root, "ok.rs", false).is_some());
        assert!(checked_path(&root, "../outside", false).is_none());
        assert!(visible(&root, &root.join("ok.rs")));
        assert!(!visible(&root, &root.join("hidden.rs")));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("ok.rs"), root.join("alias.rs")).unwrap();
            assert!(checked_path(&root, "alias.rs", false).is_none());
            assert!(!visible(&root, &root.join("alias.rs")));
        }
    }
}
