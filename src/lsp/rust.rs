//! Opt-in, read-only Rust semantic navigation with a bounded lease.
//!
//! The invoking user supplies canonical ASTLENS_LSP_TRUSTED_ROOT,
//! ASTLENS_LSP_RUST_ANALYZER, ASTLENS_LSP_CARGO, ASTLENS_LSP_RUSTC and
//! dedicated ASTLENS_LSP_CARGO_HOME for bounded workspace resolution. Nothing is discovered in project configuration,
//! auto-installed, or launched on the default AST map path. This adapter
//! disables rust-analyzer's build scripts, proc macros and background cargo
//! check, and asks Cargo to stay offline with at most two jobs. These are
//! cooperative settings, NOT a sandbox: a trusted executable, workspace,
//! toolchain, and Cargo configuration are still required.

use super::client::{Client, DocumentNotification, Limits, LspError, Query, ServerCommand};
use super::position::{
    Position, PositionEncoding, PositionRange, byte_to_position, path_to_file_uri,
    workspace_file_uri,
};
use super::watch::{KnownDocument, regular_identity};
use super::watchdog::{ResourceFailure, Trip, quarantined};
use crate::index::{stamp::FileStamp, worktree::WorktreeRoot};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::Read;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[path = "pool.rs"]
mod pool;
#[path = "profile.rs"]
mod profile;
pub use pool::{
    RustLease, clear_idle_session, invalidate_workspace_epoch, semantic_epoch, shutdown_sessions,
};
use profile::Profile;

#[path = "definition.rs"]
mod definition;
pub(crate) use definition::declaration_owner;
pub use definition::{DefinitionParams, find_definition};

const MAX_SESSION_TIME: Duration = Duration::from_secs(5);
// Don't spend the entire request deadline waiting for an index and then
// issue a definition with effectively no time left to receive its answer.
// Park the passive warmup instead, leaving the next map a full query budget.
const MIN_QUERY_WINDOW: Duration = Duration::from_millis(750);
const MAX_SOURCE_BYTES: usize = 512 * 1024;
// Match the map sampler's file budget; at most 4 MiB of source text is
// synchronized across the idle lease. No semantic answers are retained.
const MAX_OPEN_DOCUMENTS: usize = 8;
const MAX_DEFINITIONS: usize = 64;
const MAX_URI_BYTES: usize = 16 * 1024;

/// All diagnostics are static text/codes. Never echo server responses,
/// filesystem paths, toolchain configuration, or environment values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AdapterError {
    #[error("Rust LSP is not enabled for this workspace")]
    Disabled,
    #[error("another language-server session is active")]
    Busy,
    #[error("language-server restart is in cooldown")]
    Backoff,
    #[error("invalid language-server configuration")]
    InvalidConfig,
    #[error("unsupported or untrusted workspace path")]
    InvalidWorkspace,
    #[error("language-server request deadline exceeded")]
    Timeout,
    #[error("language-server workspace is still warming")]
    Warming,
    #[error("requested language-server capability is unavailable")]
    Unsupported,
    #[error("language-server workspace generation is no longer fresh")]
    Stale,
    #[error("retained language-server edit was not version-confirmed")]
    EditVersionUnconfirmed,
    #[error("retained language-server edit lacks fresh readiness")]
    EditReadinessUnconfirmed,
    #[error("invalid source position")]
    InvalidPosition,
    #[error("source document exceeds language-server limit")]
    SourceLimit,
    #[error("language-server query budget exceeded")]
    QueryLimit,
    #[error("sampled language-server RSS limit exceeded")]
    ResourceLimit,
    #[error("language-server resource census unavailable")]
    ResourceUnavailable,
    #[error("language-server descendant escaped process group; launch quarantined")]
    ResourceEscape,
    #[error("invalid language-server response")]
    InvalidResponse,
    #[error("language-server transport failed")]
    Transport,
}

impl AdapterError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Busy => "busy",
            Self::Backoff => "backoff",
            Self::InvalidConfig => "invalid_config",
            Self::InvalidWorkspace => "invalid_workspace",
            Self::Timeout => "timeout",
            Self::Warming => "warming",
            Self::Unsupported => "unsupported",
            Self::Stale => "stale",
            Self::EditVersionUnconfirmed => "edit_version_unconfirmed",
            Self::EditReadinessUnconfirmed => "edit_readiness_unconfirmed",
            Self::InvalidPosition => "invalid_position",
            Self::SourceLimit => "source_limit",
            Self::QueryLimit => "query_limit",
            Self::ResourceLimit => "resource_limit",
            Self::ResourceUnavailable => "resource_unavailable",
            Self::ResourceEscape => "resource_escape",
            Self::InvalidResponse => "invalid_response",
            Self::Transport => "transport",
        }
    }
}

fn trip_error(trip: &Trip) -> Option<AdapterError> {
    trip.failure().map(|failure| match failure {
        ResourceFailure::Limit => AdapterError::ResourceLimit,
        ResourceFailure::Unobservable => AdapterError::ResourceUnavailable,
        ResourceFailure::EscapedDescendant => AdapterError::ResourceEscape,
    })
}
fn is_resource_failure(error: AdapterError) -> bool {
    matches!(
        error,
        AdapterError::ResourceLimit
            | AdapterError::ResourceUnavailable
            | AdapterError::ResourceEscape
            | AdapterError::Timeout
            | AdapterError::Transport
    )
}
impl From<LspError> for AdapterError {
    fn from(error: LspError) -> Self {
        match error {
            LspError::Timeout => Self::Timeout,
            LspError::ResourceLimit => Self::ResourceLimit,
            LspError::ResourceUnavailable => Self::ResourceUnavailable,
            LspError::ResourceEscape => Self::ResourceEscape,
            LspError::EditVersionUnconfirmed => Self::EditVersionUnconfirmed,
            LspError::EditReadinessUnconfirmed => Self::EditReadinessUnconfirmed,
            LspError::Unsupported => Self::Unsupported,
            LspError::InvalidConfig => Self::InvalidConfig,
            LspError::Busy => Self::Busy,
            LspError::Protocol(_) | LspError::MessageTooLarge => Self::InvalidResponse,
            _ => Self::Transport,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct TrustedConfig {
    root: PathBuf,
    program: PathBuf,
    root_uri: String,
}

impl TrustedConfig {
    fn from_inputs(
        root: &Path,
        trusted_root: Option<OsString>,
        binary: Option<OsString>,
        homes: &[PathBuf],
    ) -> Result<Self, AdapterError> {
        let trusted_root = PathBuf::from(trusted_root.ok_or(AdapterError::Disabled)?);
        let program = PathBuf::from(binary.ok_or(AdapterError::Disabled)?);
        if !root.is_absolute() || root.parent().is_none() {
            return Err(AdapterError::InvalidWorkspace);
        }
        let root_uri = path_to_file_uri(root).ok_or(AdapterError::InvalidWorkspace)?;
        // Compare spellings before checking metadata. This also accommodates
        // an ordinary Windows drive path vs its canonical verbatim spelling.
        if path_to_file_uri(&trusted_root).as_deref() != Some(root_uri.as_str()) {
            return Err(AdapterError::Disabled);
        }
        if root.canonicalize().ok().as_deref() != Some(root)
            || trusted_root.canonicalize().ok().as_deref() != Some(root)
            || !root.is_dir()
            || homes
                .iter()
                .any(|home| home.canonicalize().ok().as_deref() == Some(root))
        {
            return Err(AdapterError::InvalidWorkspace);
        }
        if !program.is_absolute() || !program.is_file() {
            return Err(AdapterError::InvalidConfig);
        }
        // Preserve the original program path: an explicitly chosen rustup
        // shim may dispatch by argv[0], so canonicalizing that executable
        // into a different basename would alter its behaviour.
        Ok(Self {
            root: root.to_owned(),
            program,
            root_uri,
        })
    }

    fn from_env(result_root: &Path) -> Result<Self, AdapterError> {
        let homes: Vec<_> = ["HOME", "USERPROFILE"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(PathBuf::from)
            .collect();
        let trusted = std::env::var_os("ASTLENS_LSP_TRUSTED_ROOT").ok_or(AdapterError::Disabled)?;
        let root = PathBuf::from(&trusted);
        if !result_root.starts_with(&root)
            || result_root.canonicalize().ok().as_deref() != Some(result_root)
        {
            return Err(AdapterError::InvalidWorkspace);
        }
        Self::from_inputs(
            &root,
            Some(trusted),
            std::env::var_os("ASTLENS_LSP_RUST_ANALYZER"),
            &homes,
        )
    }
}

fn settings() -> Value {
    json!({
        "cargo": {
            // A fresh analyzer needs initial workspace discovery. With
            // autoreload disabled it may report a permanently stale workspace
            // rather than index the Cargo project. Trust is explicit, Cargo
            // remains offline, and executable build/proc-macro hooks stay off.
            "autoreload": true,
            "buildScripts": { "enable": false }
        },
        "numThreads": 2,
        "procMacro": { "enable": false },
        "checkOnSave": false,
        // Make indexing readiness include the analyzer's bounded worker
        // cache priming, avoiding an expensive lazy first definition query
        // after the workspace has reported quiescence. The adapter remains
        // explicitly opt-in and owns a single idle-expiring process.
        "cachePriming": { "enable": true, "numThreads": 2 }
    })
}

fn settings_for(profile: Profile) -> Value {
    let mut value = settings();
    // Use one analysis/priming worker in low mode. Without priming, RA
    // reports ready before expensive lazy analysis: both the small real
    // fixture and Tokio timed out its first RPC under low mode. Keep
    // readiness causal and the sampled RSS guard active during priming.
    if profile.low {
        value["numThreads"] = json!(1);
        value["cachePriming"]["numThreads"] = json!(1);
    }
    value
}

fn command(config: &TrustedConfig, tools: &pool::Toolchain) -> Result<ServerCommand, AdapterError> {
    let bin = tools.cargo.parent().ok_or(AdapterError::InvalidConfig)?;
    let path = std::env::join_paths([bin]).map_err(|_| AdapterError::InvalidConfig)?;
    Ok(ServerCommand {
        program: config.program.clone(),
        cwd: config.root.clone(),
        args: Vec::new(),
        env: vec![
            ("PATH".into(), path),
            ("HOME".into(), tools.cargo_home.as_os_str().to_owned()),
            ("CARGO_HOME".into(), tools.cargo_home.as_os_str().to_owned()),
            ("RUSTC".into(), tools.rustc.as_os_str().to_owned()),
            ("CARGO_NET_OFFLINE".into(), "true".into()),
            ("CARGO_BUILD_JOBS".into(), "2".into()),
        ],
    })
}

fn remaining(deadline: Instant) -> Result<Duration, AdapterError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|duration| !duration.is_zero())
        .ok_or(AdapterError::Timeout)
}

#[derive(Clone, Copy)]
enum SyncKind {
    Full,
    Incremental,
}
fn document_sync_kind(capabilities: &Value) -> Option<SyncKind> {
    let sync = capabilities.get("textDocumentSync")?;
    let kind = if sync.is_number() {
        sync.as_u64()?
    } else {
        if sync.get("openClose").and_then(Value::as_bool) != Some(true) {
            return None;
        }
        sync.get("change")?.as_u64()?
    };
    match kind {
        1 => Some(SyncKind::Full),
        2 => Some(SyncKind::Incremental),
        _ => None,
    }
}
#[cfg(test)]
fn permits_document_sync(capabilities: &Value) -> bool {
    document_sync_kind(capabilities).is_some()
}

/// A validated, unique local definition location. Still only a candidate for
/// binding to the caller's selected corpus and source snapshot, not proof
/// that the on-disk target remains unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefinitionLocation {
    pub path: PathBuf,
    pub range: PositionRange,
    pub encoding: PositionEncoding,
    enclosing_range: Option<PositionRange>,
    origin_range: Option<PositionRange>,
}

impl DefinitionLocation {
    pub(crate) fn origin_matches(&self, source: &str, byte: usize) -> bool {
        self.origin_range.is_none_or(|range| {
            range
                .byte_range(source, self.encoding)
                .is_some_and(|range| range.contains(&byte))
        })
    }

    pub fn byte_range(&self, source: &str) -> Option<Range<usize>> {
        if let Some(range) = self.enclosing_range {
            range.byte_range(source, self.encoding)?;
        }
        self.range.byte_range(source, self.encoding)
    }
}

fn parse_range(value: Option<&Value>) -> Result<PositionRange, AdapterError> {
    let range: PositionRange =
        serde_json::from_value(value.ok_or(AdapterError::InvalidResponse)?.clone())
            .map_err(|_| AdapterError::InvalidResponse)?;
    range
        .is_ordered()
        .then_some(range)
        .ok_or(AdapterError::InvalidResponse)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DefinitionOutcome {
    Located(DefinitionLocation),
    Ambiguous,
    Unresolved,
    OutOfScope,
}

impl DefinitionOutcome {
    fn location(self) -> Option<DefinitionLocation> {
        match self {
            Self::Located(location) => Some(location),
            _ => None,
        }
    }
}

fn parse_definition_outcome(
    root: &Path,
    value: &Value,
    encoding: PositionEncoding,
) -> Result<DefinitionOutcome, AdapterError> {
    let location = match value {
        Value::Null => return Ok(DefinitionOutcome::Unresolved),
        Value::Array(items) => match items.as_slice() {
            // Even repeated or seemingly equivalent results are not a
            // uniquely resolved target. Never pick the first alternative.
            [single] => single,
            [] => return Ok(DefinitionOutcome::Unresolved),
            _ => return Ok(DefinitionOutcome::Ambiguous),
        },
        Value::Object(_) => value,
        _ => return Err(AdapterError::InvalidResponse),
    };

    let (uri, range, enclosing_range, origin_range) = if location.get("targetUri").is_some() {
        if location.get("uri").is_some() || location.get("range").is_some() {
            return Err(AdapterError::InvalidResponse);
        }
        let uri = location.get("targetUri").and_then(Value::as_str);
        let outer = parse_range(location.get("targetRange"))?;
        let selection = parse_range(location.get("targetSelectionRange"))?;
        if selection.start < outer.start || selection.end > outer.end {
            return Err(AdapterError::InvalidResponse);
        }
        let origin = location
            .get("originSelectionRange")
            .map(|value| parse_range(Some(value)))
            .transpose()?;
        (uri, selection, Some(outer), origin)
    } else {
        if location.get("targetRange").is_some()
            || location.get("targetSelectionRange").is_some()
            || location.get("originSelectionRange").is_some()
        {
            return Err(AdapterError::InvalidResponse);
        }
        let uri = location.get("uri").and_then(Value::as_str);
        (uri, parse_range(location.get("range"))?, None, None)
    };

    let uri = uri
        .filter(|uri| uri.len() <= MAX_URI_BYTES && !uri.is_empty())
        .ok_or(AdapterError::InvalidResponse)?;
    let Some(path) = workspace_file_uri(root, uri) else {
        // Dependency/virtual/external locations cannot become local edges.
        return Ok(DefinitionOutcome::OutOfScope);
    };
    Ok(DefinitionOutcome::Located(DefinitionLocation {
        path,
        range,
        encoding,
        enclosing_range,
        origin_range,
    }))
}

#[cfg(test)]
fn parse_definition(
    root: &Path,
    value: &Value,
    encoding: PositionEncoding,
) -> Result<Option<DefinitionLocation>, AdapterError> {
    parse_definition_outcome(root, value, encoding).map(DefinitionOutcome::location)
}

fn document_change(sync: SyncKind, old_end: Position, source: &str) -> Value {
    match sync {
        SyncKind::Full => json!({"text": source}),
        SyncKind::Incremental => json!({
            "range": PositionRange { start: Position { line: 0, character: 0 }, end: old_end },
            "text": source,
        }),
    }
}

struct OpenDocument {
    uri: String,
    known: KnownDocument,
    digest: [u8; 32],
    end: Position,
    version: i32,
}

struct PendingEdit {
    document: OpenDocument,
    old_end: Position,
    source: String,
}

fn read_open_snapshot(
    root: &Path,
    path: &Path,
    deadline: Instant,
) -> Result<(String, KnownDocument), AdapterError> {
    remaining(deadline)?;
    let relative = path
        .strip_prefix(root)
        .map_err(|_| AdapterError::InvalidWorkspace)?;
    if path.canonicalize().ok().as_deref() != Some(path) {
        return Err(AdapterError::InvalidWorkspace);
    }
    let anchor = WorktreeRoot::new(root).ok_or(AdapterError::InvalidWorkspace)?;
    let mut file = anchor
        .open_for_verified_read(relative)
        .ok_or(AdapterError::InvalidWorkspace)?;
    let meta = file.metadata().map_err(|_| AdapterError::Stale)?;
    let identity = regular_identity(&meta).ok_or(AdapterError::Stale)?;
    let before = FileStamp::from_metadata(&meta).map_err(|_| AdapterError::Stale)?;
    if before.len > MAX_SOURCE_BYTES as u64 {
        return Err(AdapterError::SourceLimit);
    }
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_SOURCE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| AdapterError::Stale)?;
    remaining(deadline)?;
    if bytes.len() as u64 != before.len
        || FileStamp::from_metadata(&file.metadata().map_err(|_| AdapterError::Stale)?)
            .map_err(|_| AdapterError::Stale)?
            != before
    {
        return Err(AdapterError::Stale);
    }
    let current = anchor.open(relative).ok_or(AdapterError::Stale)?;
    let current_meta = current.metadata().map_err(|_| AdapterError::Stale)?;
    if regular_identity(&current_meta) != Some(identity)
        || FileStamp::from_metadata(&current_meta).map_err(|_| AdapterError::Stale)? != before
    {
        return Err(AdapterError::Stale);
    }
    let source = String::from_utf8(bytes).map_err(|_| AdapterError::Stale)?;
    Ok((
        source,
        KnownDocument {
            path: path.to_owned(),
            identity,
        },
    ))
}

#[derive(Default)]
struct OpenDocuments(VecDeque<OpenDocument>);

impl OpenDocuments {
    /// Reuse only exactly identical bytes, with LRU ordering.
    fn touch(&mut self, uri: &str, digest: [u8; 32]) -> bool {
        let Some(index) = self
            .0
            .iter()
            .position(|doc| doc.uri == uri && doc.digest == digest)
        else {
            return false;
        };
        let doc = self.0.remove(index).expect("known document index");
        self.0.push_back(doc);
        true
    }

    /// If the URI changed, close the old snapshot, not an unrelated file.
    /// Otherwise evict the least-recently-used document at the fixed limit.
    fn take_uri(&mut self, uri: &str) -> Option<OpenDocument> {
        let index = self.0.iter().position(|doc| doc.uri == uri)?;
        self.0.remove(index)
    }

    fn evict_for(&mut self, uri: &str) -> Option<OpenDocument> {
        if let Some(index) = self.0.iter().position(|doc| doc.uri == uri) {
            self.0.remove(index)
        } else if self.0.len() >= MAX_OPEN_DOCUMENTS {
            self.0.pop_front()
        } else {
            None
        }
    }

    fn push(&mut self, doc: OpenDocument) {
        debug_assert!(self.0.len() < MAX_OPEN_DOCUMENTS);
        self.0.push_back(doc);
    }
}

/// One owned analyzer process. At most one session is permitted globally
/// (active or retained by a bounded idle slot). Up to eight exact document
/// snapshots may remain open while workspace authority/freshness matches.
/// RustLease starts a fresh deadline and query count per request; there is
/// no semantic result cache.
pub struct RustSession {
    client: Client,
    root: PathBuf,
    encoding: PositionEncoding,
    sync: SyncKind,
    next_document_version: i32,
    open: OpenDocuments,
    check_ready_on_query: bool,
    pending_since: Option<Instant>,
    deadline: Instant,
    definitions: usize,
    query_window: Duration,
}

impl RustSession {
    fn start_with(
        config: TrustedConfig,
        server: ServerCommand,
        deadline: Instant,
    ) -> Result<Self, AdapterError> {
        let deadline = deadline.min(Instant::now() + MAX_SESSION_TIME);
        remaining(deadline)?;
        let options = settings_for(Profile::enabled()?);
        let params = json!({
            "processId": std::process::id(),
            "clientInfo": {"name": "astlens", "version": env!("CARGO_PKG_VERSION")},
            "rootUri": config.root_uri,
            "workspaceFolders": [{"uri": config.root_uri, "name": "workspace"}],
            "capabilities": {
                "general": {"positionEncodings": ["utf-8", "utf-16", "utf-32"]},
                "experimental": {"serverStatusNotification": true},
                "workspace": {"configuration": true, "workspaceFolders": true, "applyEdit": false},
                "textDocument": {
                    "synchronization": {"dynamicRegistration": false},
                    "publishDiagnostics": {"versionSupport": true},
                    "definition": {"dynamicRegistration": false, "linkSupport": true}
                }
            },
            "initializationOptions": options
        });
        let configuration = json!({"rust-analyzer": options});
        let limits = Limits {
            max_request_timeout: remaining(deadline)?,
            ..Limits::default()
        };
        let client = Client::launch(
            server,
            params,
            configuration,
            limits,
            Profile::enabled()?.rss_mib,
        )?;
        if let Some(error) = trip_error(&client.resource_trip()) {
            return Err(error);
        }
        remaining(deadline)?;
        if !client.supports(Query::Definition) {
            return Err(AdapterError::Unsupported);
        }
        let sync = document_sync_kind(client.capabilities()).ok_or(AdapterError::Unsupported)?;
        let encoding = PositionEncoding::from_server(client.capabilities().get("positionEncoding"))
            .ok_or(AdapterError::Unsupported)?;
        Ok(Self {
            client,
            root: config.root,
            encoding,
            sync,
            next_document_version: 1,
            open: OpenDocuments::default(),
            check_ready_on_query: true,
            pending_since: None,
            deadline,
            definitions: 0,
            query_window: MIN_QUERY_WINDOW,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.client.is_closed()
    }
    fn resource_trip(&self) -> Trip {
        self.client.resource_trip()
    }
    fn resource_error(&self) -> Option<AdapterError> {
        trip_error(&self.resource_trip())
    }

    fn close_document(&mut self, doc: OpenDocument, deadline: Instant) -> Result<(), AdapterError> {
        self.client.document(
            DocumentNotification::DidClose,
            json!({"textDocument": {"uri": doc.uri}}),
            remaining(deadline)?,
        )?;
        Ok(())
    }

    fn close_documents(&mut self, deadline: Instant) -> Result<(), AdapterError> {
        while let Some(doc) = self.open.0.pop_front() {
            self.close_document(doc, deadline)?;
        }
        Ok(())
    }

    fn known_documents(&self) -> Vec<KnownDocument> {
        self.open.0.iter().map(|doc| doc.known.clone()).collect()
    }

    fn allocate_version(&mut self) -> Result<i32, AdapterError> {
        let version = self.next_document_version;
        self.next_document_version = version.checked_add(1).ok_or(AdapterError::SourceLimit)?;
        Ok(version)
    }

    fn capture_idle_edit(
        &mut self,
        path: &Path,
        deadline: Instant,
    ) -> Result<PendingEdit, AdapterError> {
        let uri = path_to_file_uri(path).ok_or(AdapterError::InvalidWorkspace)?;
        let old = self.open.take_uri(&uri).ok_or(AdapterError::Stale)?;
        let (source, known) = read_open_snapshot(&self.root, path, deadline)?;
        if known != old.known {
            return Err(AdapterError::Stale);
        }
        let end = byte_to_position(&source, source.len(), self.encoding)
            .ok_or(AdapterError::InvalidPosition)?;
        let digest = Sha256::digest(source.as_bytes()).into();
        let version = self.allocate_version()?;
        debug_assert!(version > old.version);
        Ok(PendingEdit {
            document: OpenDocument {
                uri,
                known,
                digest,
                end,
                version,
            },
            old_end: old.end,
            source,
        })
    }

    fn apply_idle_edit(
        &mut self,
        edit: PendingEdit,
        deadline: Instant,
    ) -> Result<(), AdapterError> {
        let doc = edit.document;
        let change = document_change(self.sync, edit.old_end, &edit.source);
        self.client
            .confirm_document_change(&doc.uri, doc.version, change, remaining(deadline)?)?;
        let (current, known) = read_open_snapshot(&self.root, &doc.known.path, deadline)?;
        let digest: [u8; 32] = Sha256::digest(current.as_bytes()).into();
        if known != doc.known || digest != doc.digest {
            return Err(AdapterError::Stale);
        }
        self.open.push(doc);
        self.pending_since = None;
        Ok(())
    }

    fn sync_document(
        &mut self,
        path: &Path,
        uri: &str,
        source: &str,
        deadline: Instant,
    ) -> Result<bool, AdapterError> {
        let digest: [u8; 32] = Sha256::digest(source.as_bytes()).into();
        if self.open.touch(uri, digest) {
            return Ok(false);
        }
        // Changes to an already open document require the classified idle
        // path and version acknowledgement, never caller-supplied stale bytes.
        if self.open.0.iter().any(|doc| doc.uri == uri) {
            return Err(AdapterError::Stale);
        }
        let (actual, known) = read_open_snapshot(&self.root, path, deadline)?;
        if actual != source {
            return Err(AdapterError::Stale);
        }
        let end = byte_to_position(source, source.len(), self.encoding)
            .ok_or(AdapterError::InvalidPosition)?;
        let version = self.allocate_version()?;
        if let Some(doc) = self.open.evict_for(uri) {
            self.close_document(doc, deadline)?;
        }
        self.client.document(
            DocumentNotification::DidOpen,
            json!({"textDocument":{"uri":uri,"languageId":"rust","version":version,"text":source}}),
            remaining(deadline)?,
        )?;
        self.open.push(OpenDocument {
            uri: uri.to_owned(),
            known,
            digest,
            end,
            version,
        });
        Ok(true)
    }

    /// Resolve one Rust source position. Empty/ambiguous/external results
    /// are unresolved (None), never verified. The caller must match the
    /// returned path/range to exactly one symbol in its nonstale corpus.
    fn prepare_definition(
        &mut self,
        path: &Path,
        source: &str,
        byte_offset: usize,
        deadline: Instant,
    ) -> Result<(String, Position), AdapterError> {
        let deadline = self.deadline.min(deadline);
        remaining(deadline)?;
        if self.definitions >= MAX_DEFINITIONS {
            return Err(AdapterError::QueryLimit);
        }
        if source.len() > MAX_SOURCE_BYTES {
            return Err(AdapterError::SourceLimit);
        }
        if !path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("rs"))
        {
            return Err(AdapterError::Unsupported);
        }
        let position = byte_to_position(source, byte_offset, self.encoding)
            .ok_or(AdapterError::InvalidPosition)?;
        let uri = path_to_file_uri(path)
            .filter(|uri| uri.len() <= MAX_URI_BYTES)
            .ok_or(AdapterError::InvalidWorkspace)?;
        workspace_file_uri(&self.root, &uri).ok_or(AdapterError::InvalidWorkspace)?;

        if self.sync_document(path, &uri, source, deadline)? || self.check_ready_on_query {
            // Even unchanged open documents require a fresh readiness poll
            // at the start of each lease to drain queued status changes.
            self.check_ready_on_query = false;
            // Initialize acknowledgement is not workspace index readiness.
            // Keep the same pending timestamp until the server has actually
            // settled, even when a subsequent request changes focus.
            self.pending_since.get_or_insert_with(Instant::now);
        }
        if self.pending_since.is_some() {
            // A retained pending document with identical contents needs no
            // second didOpen, but it MUST complete readiness before any
            // semantic query. A passive receive timeout is not an RPC
            // failure; it may be parked by an explicitly permitting caller.
            let wait = remaining(deadline)?.saturating_sub(self.query_window);
            if wait.is_zero() || !self.client.poll_rust_analyzer_ready(wait)? {
                return Err(AdapterError::Warming);
            }
            self.pending_since = None;
        }
        Ok((uri, position))
    }

    fn document_version(&self, uri: &str) -> Option<i32> {
        self.open
            .0
            .iter()
            .find(|document| document.uri == uri)
            .map(|document| document.version)
    }

    fn query_definition(
        &mut self,
        uri: String,
        position: Position,
        deadline: Instant,
    ) -> Result<DefinitionOutcome, AdapterError> {
        let deadline = self.deadline.min(deadline);
        self.definitions += 1;
        let result = self.client.request(
            Query::Definition,
            json!({"textDocument": {"uri": uri}, "position": position}),
            remaining(deadline)?,
        )?;
        remaining(deadline)?;
        parse_definition_outcome(&self.root, &result, self.encoding)
    }

    /// Close the synchronized document and request graceful termination
    /// within the original map deadline. Dropping at any point instead
    /// delegates forced termination to the owned transport.
    pub fn shutdown(mut self, deadline: Instant) -> Result<(), AdapterError> {
        let deadline = self.deadline.min(deadline);
        self.close_documents(deadline)?;
        self.client.shutdown(remaining(deadline)?)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_documents_reuse_exact_bytes_and_evict_lru() {
        let mut open = OpenDocuments::default();
        for i in 0..MAX_OPEN_DOCUMENTS {
            let uri = format!("file:///file{i}.rs");
            assert!(open.evict_for(&uri).is_none());
            open.push(OpenDocument {
                known: KnownDocument {
                    path: PathBuf::from(&uri),
                    identity: (0, i as u64),
                },
                uri,
                digest: [i as u8; 32],
                end: Position {
                    line: 0,
                    character: 0,
                },
                version: i as i32 + 1,
            });
        }
        assert!(open.touch("file:///file0.rs", [0; 32]));
        assert!(!open.touch("file:///file0.rs", [99; 32]));
        let evicted = open.evict_for("file:///new.rs").unwrap();
        assert_eq!(evicted.uri, "file:///file1.rs");
        open.push(OpenDocument {
            uri: "file:///new.rs".into(),
            known: KnownDocument {
                path: PathBuf::from("new.rs"),
                identity: (0, 17),
            },
            digest: [17; 32],
            end: Position {
                line: 0,
                character: 0,
            },
            version: 20,
        });
        assert_eq!(open.0.len(), MAX_OPEN_DOCUMENTS);

        // A same-length rewrite must replace the matching URI even when it
        // is not the oldest; never reuse the old digest or evict twice.
        let replaced = open.evict_for("file:///file0.rs").unwrap();
        assert_eq!(replaced.digest, [0; 32]);
        open.push(OpenDocument {
            uri: replaced.uri,
            known: replaced.known,
            digest: [99; 32],
            end: Position {
                line: 0,
                character: 0,
            },
            version: 21,
        });
        assert!(!open.touch("file:///file0.rs", [0; 32]));
        assert!(open.touch("file:///file0.rs", [99; 32]));
        assert_eq!(open.0.len(), MAX_OPEN_DOCUMENTS);
    }

    #[test]
    fn full_replacement_uses_negotiated_previous_document_range() {
        let end = byte_to_position("a🦀", "a🦀".len(), PositionEncoding::Utf16).unwrap();
        assert_eq!(end.character, 3);
        assert_eq!(
            document_change(SyncKind::Full, end, "new"),
            json!({"text":"new"})
        );
        assert_eq!(
            document_change(SyncKind::Incremental, end, "new"),
            json!({"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":3}},"text":"new"})
        );
    }

    #[test]
    fn low_profile_primes_with_one_worker_and_no_build_execution() {
        let settings = settings_for(Profile {
            rss_mib: 640,
            idle_secs: 20,
            low: true,
        });
        assert_eq!(settings["cachePriming"]["enable"], true);
        assert_eq!(settings["cachePriming"]["numThreads"], 1);
        assert_eq!(settings["numThreads"], 1);
        assert_eq!(settings["cargo"]["buildScripts"]["enable"], false);
        assert_eq!(settings["procMacro"]["enable"], false);
    }
    #[test]
    fn priming_is_bounded_and_build_execution_stays_disabled() {
        let config = settings();
        assert_eq!(config["numThreads"], 2);
        assert_eq!(config["cachePriming"]["numThreads"], 2);
        assert_eq!(config["cachePriming"]["enable"], true);
        assert_eq!(config["cargo"]["buildScripts"]["enable"], false);
        assert_eq!(config["procMacro"]["enable"], false);
        assert_eq!(config["checkOnSave"], false);
    }

    #[test]
    fn configuration_requires_explicit_trust_and_absolute_binary() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let binary = root.join("rust-analyzer");
        std::fs::write(&binary, "").unwrap();
        let trusted = Some(root.clone().into_os_string());
        let program = Some(binary.clone().into_os_string());

        assert!(matches!(
            TrustedConfig::from_inputs(&root, None, program.clone(), &[]),
            Err(AdapterError::Disabled)
        ));
        assert!(matches!(
            TrustedConfig::from_inputs(&root, trusted.clone(), None, &[]),
            Err(AdapterError::Disabled)
        ));
        assert!(matches!(
            TrustedConfig::from_inputs(
                &root,
                Some(root.join("elsewhere").into_os_string()),
                program.clone(),
                &[]
            ),
            Err(AdapterError::Disabled)
        ));
        assert!(matches!(
            TrustedConfig::from_inputs(&root, trusted.clone(), Some("rust-analyzer".into()), &[]),
            Err(AdapterError::InvalidConfig)
        ));
        assert!(matches!(
            TrustedConfig::from_inputs(
                &root,
                trusted.clone(),
                program.clone(),
                std::slice::from_ref(&root)
            ),
            Err(AdapterError::InvalidWorkspace)
        ));
        assert!(matches!(
            TrustedConfig::from_inputs(
                root.parent().unwrap().ancestors().last().unwrap(),
                trusted.clone(),
                program.clone(),
                &[]
            ),
            Err(AdapterError::InvalidWorkspace)
        ));
        let config = TrustedConfig::from_inputs(&root, trusted, program, &[]).unwrap();
        assert_eq!(config.root, root);
        assert_eq!(config.program, binary);
        let tools = pool::Toolchain {
            cargo: config.program.clone(),
            rustc: config.program.clone(),
            cargo_home: root.clone(),
        };
        let command = command(&config, &tools).unwrap();
        assert!(
            command
                .env
                .iter()
                .any(|(key, value)| key == "CARGO_NET_OFFLINE" && value == "true")
        );
        assert!(
            command
                .env
                .iter()
                .any(|(key, value)| key == "CARGO_BUILD_JOBS" && value == "2")
        );
        assert_eq!(settings()["cargo"]["buildScripts"]["enable"], false);
        assert_eq!(settings()["procMacro"]["enable"], false);
    }

    #[test]
    fn unique_location_and_location_link_are_validated() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let target = root.join("source.rs");
        std::fs::write(&target, "a🦀b\r\n").unwrap();
        let uri = path_to_file_uri(&target).unwrap();
        let range = json!({"start":{"line":0,"character":1},"end":{"line":0,"character":3}});
        let location = json!({"uri":uri,"range":range});
        let parsed = parse_definition(&root, &location, PositionEncoding::Utf16)
            .unwrap()
            .unwrap();
        assert_eq!(parsed.path, target.canonicalize().unwrap());
        assert_eq!(parsed.byte_range("a🦀b\r\n"), Some(1..5));
        assert!(
            parse_definition(&root, &json!([location, location]), PositionEncoding::Utf16)
                .unwrap()
                .is_none()
        );
        assert!(
            parse_definition(&root, &Value::Null, PositionEncoding::Utf16)
                .unwrap()
                .is_none()
        );
        assert!(
            parse_definition(&root, &json!([]), PositionEncoding::Utf16)
                .unwrap()
                .is_none()
        );
        let link = json!({
            "targetUri":uri,
            "targetSelectionRange":range,
            "targetRange":{"start":{"line":0,"character":0},"end":{"line":0,"character":4}}
        });
        let linked = parse_definition(&root, &json!([link]), PositionEncoding::Utf16)
            .unwrap()
            .unwrap();
        assert_eq!(linked.byte_range("a🦀b\r\n"), Some(1..5));
        // The enclosing range, not only the selection, must fit the actual
        // caller-verified source.
        assert_eq!(linked.byte_range("a🦀"), None);
        let invalid = json!({"targetUri":uri,"targetSelectionRange":range,"targetRange":{"start":{"line":0,"character":0},"end":{"line":0,"character":1}}});
        assert_eq!(
            parse_definition(&root, &invalid, PositionEncoding::Utf16),
            Err(AdapterError::InvalidResponse)
        );
        let external = tempfile::NamedTempFile::new().unwrap();
        let uri = path_to_file_uri(&external.path().canonicalize().unwrap()).unwrap();
        assert!(
            parse_definition(
                &root,
                &json!({"uri":uri,"range":range}),
                PositionEncoding::Utf16
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn sync_capability_is_explicit() {
        assert!(permits_document_sync(
            &json!({"textDocumentSync": {"openClose": true, "change": 2}})
        ));
        assert!(permits_document_sync(&json!({"textDocumentSync": 1})));
        assert!(!permits_document_sync(&json!({"textDocumentSync": 0})));
        assert!(!permits_document_sync(
            &json!({"textDocumentSync": {"openClose": false, "change": 2}})
        ));
        assert!(!permits_document_sync(&json!({})));
    }
}
