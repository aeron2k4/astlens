//! Synchronous LSP stdio client for the MCP blocking workers.
//!
//! A client has one outstanding request. Bounded reader and writer queues let
//! the caller enforce a deadline even when a server stops reading or writing.
//! Protocol failures and timeouts close the session rather than reusing a
//! possibly stale stream. The child is started without a shell or inherited
//! environment. It is owned by the client and killed/reaped on abort.
//!
//! The server binary and workspace must already be trusted by the caller.
//! Resource/authorization policies for a running language server (including
//! its possible child processes) belong to the adapter and host sandbox.

use super::watchdog::{ResourceFailure, Trip, Watchdog, quarantined};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::thread;
use std::time::{Duration, Instant};

const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_MESSAGES: usize = 4096;
const MAX_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const CANCEL_GRACE: Duration = Duration::from_millis(20);
// A short drain/settle interval prevents a queued ready→pending transition
// from being ignored. A status is informational, not an immutable snapshot;
// later updates are checked again before accepting semantic responses.
const READY_SETTLE: Duration = Duration::from_millis(20);

/// The client makes no implicit PATH lookup or environment inheritance.
/// The executable and workspace directory must be absolute paths.
#[derive(Clone)]
pub struct ServerCommand {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    /// Explicit environment overrides, restricted to non-secret toolchain
    /// and platform variables. Credential and process-wrapper keys are denied.
    pub env: Vec<(OsString, OsString)>,
}

/// Limits apply in both directions, including initialize and shutdown.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_message_bytes: usize,
    pub max_header_bytes: usize,
    pub max_messages_per_request: usize,
    pub max_request_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_message_bytes: 4 * 1024 * 1024,
            max_header_bytes: 8 * 1024,
            max_messages_per_request: 1024,
            max_request_timeout: Duration::from_secs(5),
        }
    }
}

impl Limits {
    fn validate(self) -> Result<Self, LspError> {
        if !(1..=MAX_FRAME_BYTES).contains(&self.max_message_bytes)
            || !(32..=MAX_HEADER_BYTES).contains(&self.max_header_bytes)
            || !(1..=MAX_MESSAGES).contains(&self.max_messages_per_request)
            || self.max_request_timeout.is_zero()
            || self.max_request_timeout > MAX_REQUEST_TIMEOUT
        {
            return Err(LspError::InvalidConfig);
        }
        Ok(self)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LspError {
    #[error("invalid language server configuration")]
    InvalidConfig,
    #[error("language server I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("language server message exceeds configured limit")]
    MessageTooLarge,
    #[error("invalid language server protocol: {0}")]
    Protocol(&'static str),
    #[error("language server request timed out")]
    Timeout,
    #[error("document version acknowledgement missing")]
    EditVersionUnconfirmed,
    #[error("fresh readiness after document acknowledgement missing")]
    EditReadinessUnconfirmed,
    #[error("language server session closed")]
    Closed,
    #[error("another language server process is still active")]
    Busy,
    #[error("language server exceeded sampled RSS budget")]
    ResourceLimit,
    #[error("language server process-tree resource census unavailable")]
    ResourceUnavailable,
    #[error(
        "language server descendant escaped its owned process group; further launches disabled"
    )]
    ResourceEscape,
    #[error("language server capability unavailable")]
    Unsupported,
    // Never expose untrusted server error messages, data, or source.
    #[error("language server returned error code {0}")]
    Remote(i64),
}

impl From<ResourceFailure> for LspError {
    fn from(failure: ResourceFailure) -> Self {
        match failure {
            ResourceFailure::Limit => Self::ResourceLimit,
            ResourceFailure::Unobservable => Self::ResourceUnavailable,
            ResourceFailure::EscapedDescendant => Self::ResourceEscape,
        }
    }
}
/// An allowlist, not an arbitrary JSON-RPC command interface.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Query {
    Definition,
    References,
    PrepareCallHierarchy,
    IncomingCalls,
    OutgoingCalls,
    DocumentSymbol,
}

impl Query {
    fn method(self) -> &'static str {
        match self {
            Self::Definition => "textDocument/definition",
            Self::References => "textDocument/references",
            Self::PrepareCallHierarchy => "textDocument/prepareCallHierarchy",
            Self::IncomingCalls => "callHierarchy/incomingCalls",
            Self::OutgoingCalls => "callHierarchy/outgoingCalls",
            Self::DocumentSymbol => "textDocument/documentSymbol",
        }
    }

    fn capability(self) -> &'static str {
        match self {
            Self::Definition => "definitionProvider",
            Self::References => "referencesProvider",
            Self::PrepareCallHierarchy | Self::IncomingCalls | Self::OutgoingCalls => {
                "callHierarchyProvider"
            }
            Self::DocumentSymbol => "documentSymbolProvider",
        }
    }
}

/// Notifications synchronize caller-provided documents, not workspace edits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DocumentNotification {
    DidOpen,
    DidChange,
    DidClose,
}

impl DocumentNotification {
    fn method(self) -> &'static str {
        match self {
            Self::DidOpen => "textDocument/didOpen",
            Self::DidChange => "textDocument/didChange",
            Self::DidClose => "textDocument/didClose",
        }
    }
}

fn remaining(deadline: Instant) -> Result<Duration, LspError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or(LspError::Timeout)
}

fn recv_before<T>(rx: &Receiver<T>, deadline: Instant) -> Result<T, LspError> {
    rx.recv_timeout(remaining(deadline)?).map_err(|e| match e {
        RecvTimeoutError::Timeout => LspError::Timeout,
        RecvTimeoutError::Disconnected => LspError::Closed,
    })
}

fn bounded_line(reader: &mut impl BufRead, cap: usize) -> Result<Option<Vec<u8>>, LspError> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Err(LspError::Protocol("truncated header"))
            };
        }
        let end = available.iter().position(|b| *b == b'\n');
        let count = end.map_or(available.len(), |i| i + 1);
        if count > cap.saturating_sub(line.len()) {
            return Err(LspError::MessageTooLarge);
        }
        line.extend_from_slice(&available[..count]);
        reader.consume(count);
        if end.is_some() {
            return Ok(Some(line));
        }
    }
}

fn read_frame(reader: &mut impl BufRead, limits: Limits) -> Result<Option<Value>, LspError> {
    let mut remaining_headers = limits.max_header_bytes;
    let mut length = None;
    loop {
        let Some(line) = bounded_line(reader, remaining_headers)? else {
            return if remaining_headers == limits.max_header_bytes {
                Ok(None)
            } else {
                Err(LspError::Protocol("truncated header"))
            };
        };
        remaining_headers -= line.len();
        let Some(header) = line.strip_suffix(b"\r\n") else {
            return Err(LspError::Protocol("header must end in CRLF"));
        };
        if header.is_empty() {
            break;
        }
        if !header.is_ascii() {
            return Err(LspError::Protocol("non-ASCII header"));
        }
        let Some(colon) = header.iter().position(|b| *b == b':') else {
            return Err(LspError::Protocol("malformed header"));
        };
        let (name, value) = (&header[..colon], &header[colon + 1..]);
        if name.is_empty() || !name.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-') {
            return Err(LspError::Protocol("malformed header name"));
        }
        if name.eq_ignore_ascii_case(b"Content-Length") {
            let value = value.trim_ascii();
            if length.is_some() || value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
                return Err(LspError::Protocol("invalid Content-Length"));
            }
            let mut n = 0usize;
            for digit in value {
                n = n
                    .checked_mul(10)
                    .and_then(|n| n.checked_add(usize::from(*digit - b'0')))
                    .ok_or(LspError::MessageTooLarge)?;
                if n > limits.max_message_bytes {
                    return Err(LspError::MessageTooLarge);
                }
            }
            if n == 0 {
                return Err(LspError::Protocol("empty message"));
            }
            length = Some(n);
        }
    }
    let length = length.ok_or(LspError::Protocol("missing Content-Length"))?;
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes)?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| LspError::Protocol("invalid JSON"))
}

/// Serialize through a bounded buffer, not an uncapped temporary JSON Vec.
struct BoundedBytes {
    bytes: Vec<u8>,
    cap: usize,
    overflow: bool,
}

impl Write for BoundedBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.cap.saturating_sub(self.bytes.len()) {
            self.overflow = true;
            return Err(io::Error::other("message limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode_body(message: &Value, limits: Limits) -> Result<Vec<u8>, LspError> {
    let mut buffer = BoundedBytes {
        bytes: Vec::new(),
        cap: limits.max_message_bytes,
        overflow: false,
    };
    if serde_json::to_writer(&mut buffer, message).is_err() {
        return if buffer.overflow {
            Err(LspError::MessageTooLarge)
        } else {
            Err(LspError::Protocol("could not encode JSON"))
        };
    }
    Ok(buffer.bytes)
}

struct SendFrame {
    body: Vec<u8>,
    done: SyncSender<Result<(), LspError>>,
}

struct Transport {
    input: Receiver<Result<Value, LspError>>,
    output: SyncSender<SendFrame>,
}

impl Transport {
    fn start(
        reader: impl Read + Send + 'static,
        mut writer: impl Write + Send + 'static,
        limits: Limits,
    ) -> Result<Self, LspError> {
        // Two inbound frames and one pending outbound frame bound queued
        // memory even if a server floods stdout or refuses to read stdin.
        let (input_tx, input) = mpsc::sync_channel(2);
        let (output, output_rx) = mpsc::sync_channel::<SendFrame>(1);
        thread::Builder::new()
            .name("astlens-lsp-read".into())
            .spawn(move || {
                let mut reader = BufReader::new(reader);
                loop {
                    let message = match read_frame(&mut reader, limits) {
                        Ok(Some(message)) => Ok(message),
                        Ok(None) => Err(LspError::Closed),
                        Err(e) => Err(e),
                    };
                    let terminal = message.is_err();
                    if input_tx.send(message).is_err() || terminal {
                        break;
                    }
                }
            })?;
        thread::Builder::new()
            .name("astlens-lsp-write".into())
            .spawn(move || {
                while let Ok(frame) = output_rx.recv() {
                    let result = (|| -> Result<(), LspError> {
                        write!(writer, "Content-Length: {}\r\n\r\n", frame.body.len())?;
                        writer.write_all(&frame.body)?;
                        writer.flush()?;
                        Ok(())
                    })();
                    let terminal = result.is_err();
                    let _ = frame.done.send(result);
                    if terminal {
                        break;
                    }
                }
            })?;
        Ok(Self { input, output })
    }

    fn send(&self, message: &Value, limits: Limits, deadline: Instant) -> Result<(), LspError> {
        remaining(deadline)?;
        let body = encode_body(message, limits)?;
        remaining(deadline)?;
        let (done, ack) = mpsc::sync_channel(1);
        self.output
            .try_send(SendFrame { body, done })
            .map_err(|e| match e {
                TrySendError::Full(_) => LspError::Protocol("writer queue is full"),
                TrySendError::Disconnected(_) => LspError::Closed,
            })?;
        recv_before(&ack, deadline)?
    }
}

/// Own the process even if pipe/thread setup or initialization fails.
static PROCESS_ACTIVE: AtomicBool = AtomicBool::new(false);
struct ProcessPermit;
impl ProcessPermit {
    fn take() -> Result<Self, LspError> {
        if quarantined() {
            return Err(LspError::ResourceEscape);
        }
        PROCESS_ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| Self)
            .map_err(|_| LspError::Busy)
    }
}
impl Drop for ProcessPermit {
    fn drop(&mut self) {
        PROCESS_ACTIVE.store(false, Ordering::Release);
    }
}

struct OwnedChild {
    child: Option<(Child, ProcessPermit)>,
    watchdog: Option<Watchdog>,
    trip: Trip,
}

impl OwnedChild {
    fn new(child: Child, permit: ProcessPermit, rss_mib: u64) -> Result<Self, LspError> {
        let pid = child.id();
        let mut owned = Self {
            child: Some((child, permit)),
            watchdog: None,
            trip: Trip::default(),
        };
        owned.watchdog = Some(Watchdog::start(pid, rss_mib, owned.trip.clone())?);
        Ok(owned)
    }
    #[cfg(test)]
    fn unmonitored(child: Option<(Child, ProcessPermit)>) -> Self {
        Self {
            child,
            watchdog: None,
            trip: Trip::default(),
        }
    }
    fn kill_and_reap(&mut self) {
        // Disarm synchronizes with the watchdog's signal gate first.
        // The worker can finish scanning but cannot signal after reap.
        drop(self.watchdog.take());
        let Some((mut child, permit)) = self.child.take() else {
            return;
        };
        // The process group was created at spawn. Signal it before reaping
        // its leader, while the group's id cannot be reused as another PID.
        #[cfg(unix)]
        if let Some(pid) = i32::try_from(child.id())
            .ok()
            .and_then(rustix::process::Pid::from_raw)
            .filter(|pid| *pid != rustix::process::Pid::INIT)
        {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
        let _ = child.kill();
        // Don't block a deadline-bound caller waiting indefinitely for an
        // OS process to terminate. Reap on a separate thread if necessary.
        if !matches!(child.try_wait(), Ok(Some(_))) {
            // Keep the process gate until asynchronous reaping succeeds.
            // A failed spawn/wait must never allow a duplicate process.
            std::mem::forget(permit);
            let _ = thread::Builder::new()
                .name("astlens-lsp-reap".into())
                .spawn(move || {
                    if child.wait().is_ok() {
                        PROCESS_ACTIVE.store(false, Ordering::Release);
                    }
                });
        }
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

fn allowed_env(key: &str) -> bool {
    matches!(
        key,
        "PATH"
            | "HOME"
            | "USERPROFILE"
            | "SYSTEMROOT"
            | "WINDIR"
            | "TEMP"
            | "TMP"
            | "TMPDIR"
            | "CARGO_HOME"
            | "RUSTC"
            | "CARGO_NET_OFFLINE"
            | "CARGO_BUILD_JOBS"
            | "RUSTUP_HOME"
            | "RUSTUP_TOOLCHAIN"
            | "GOROOT"
            | "GOPATH"
            | "GOMODCACHE"
            | "GOCACHE"
            | "XDG_CACHE_HOME"
    )
}

impl ServerCommand {
    fn spawn(&self) -> Result<Child, LspError> {
        if !self.program.is_absolute() || !self.cwd.is_absolute() {
            return Err(LspError::InvalidConfig);
        }
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .current_dir(&self.cwd)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Server logs may include source or credentials; never forward
            // them, and don't create an unread stderr pipe.
            .stderr(Stdio::null());
        let mut names = std::collections::HashSet::new();
        for (key, value) in &self.env {
            let name = key.to_str().ok_or(LspError::InvalidConfig)?;
            #[cfg(windows)]
            let name = name.to_ascii_uppercase();
            #[cfg(windows)]
            let name = name.as_str();
            if !allowed_env(name) || !names.insert(name.to_owned()) {
                return Err(LspError::InvalidConfig);
            }
            command.env(key, value);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        Ok(command.spawn()?)
    }
}

/// Only retain the typed status, never the server's explanatory message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RustAnalyzerStatus {
    Missing,
    Pending,
    Ready,
    Unhealthy,
    Invalid,
}

impl RustAnalyzerStatus {
    fn from_params(params: Option<&Value>) -> Self {
        let Some(params) = params else {
            return Self::Invalid;
        };
        match (
            params.get("health").and_then(Value::as_str),
            params.get("quiescent").and_then(Value::as_bool),
        ) {
            (Some("ok"), Some(true)) => Self::Ready,
            (Some("ok"), Some(false)) => Self::Pending,
            (Some("warning" | "error"), Some(_)) => Self::Unhealthy,
            _ => Self::Invalid,
        }
    }

    fn check(self) -> Result<(), LspError> {
        match self {
            Self::Ready => Ok(()),
            Self::Pending | Self::Missing => Err(LspError::Protocol("rust-analyzer not ready")),
            Self::Unhealthy => Err(LspError::Protocol("rust-analyzer unhealthy")),
            Self::Invalid => Err(LspError::Protocol("invalid rust-analyzer status")),
        }
    }
}

/// A serial language-server session. The caller must serialize ownership
/// across workspace requests; do not share one session among different roots.
pub struct Client {
    child: OwnedChild,
    transport: Option<Transport>,
    limits: Limits,
    next_id: u64,
    capabilities: Value,
    configuration: Value,
    workspace_folders: Value,
    rust_analyzer_status: RustAnalyzerStatus,
    require_rust_analyzer_ready: bool,
    rust_analyzer_ready_accepted: bool,
}

impl Client {
    /// Launch a trusted, explicitly configured language server and negotiate
    /// its capabilities. `configuration` is the adapter's explicit settings
    /// object (e.g. {"rust-analyzer": {...}}), never inherited workspace or
    /// environment values. The adapter supplies initialize params and document
    /// positions/URIs; it is responsible for validating workspace containment.
    pub fn launch(
        server: ServerCommand,
        initialize_params: Value,
        configuration: Value,
        limits: Limits,
        rss_mib: u64,
    ) -> Result<Self, LspError> {
        let limits = limits.validate()?;
        // Reject oversized/invalid inputs before a process is started.
        Self::validate_initialize(&initialize_params, &configuration, limits)?;
        let permit = ProcessPermit::take()?;
        let mut child = OwnedChild::new(server.spawn()?, permit, rss_mib)?;
        let (process, _) = child.child.as_mut().ok_or(LspError::Closed)?;
        let input = process.stdout.take().ok_or(LspError::Closed)?;
        let output = process.stdin.take().ok_or(LspError::Closed)?;
        let transport = Transport::start(input, output, limits)?;
        Self::initialize(child, transport, initialize_params, configuration, limits)
    }

    fn validate_initialize(
        params: &Value,
        configuration: &Value,
        limits: Limits,
    ) -> Result<(), LspError> {
        if !params.is_object() || !configuration.is_object() {
            return Err(LspError::InvalidConfig);
        }
        encode_body(params, limits)?;
        encode_body(configuration, limits)?;
        if let Some(folders) = params.get("workspaceFolders")
            && !(folders.is_null() || folders.is_array())
        {
            return Err(LspError::InvalidConfig);
        }
        Ok(())
    }

    fn initialize(
        child: OwnedChild,
        transport: Transport,
        params: Value,
        configuration: Value,
        limits: Limits,
    ) -> Result<Self, LspError> {
        let workspace_folders = params
            .get("workspaceFolders")
            .cloned()
            .unwrap_or(Value::Null);
        let mut client = Self {
            child,
            transport: Some(transport),
            limits,
            next_id: 1,
            capabilities: Value::Null,
            configuration,
            workspace_folders,
            rust_analyzer_status: RustAnalyzerStatus::Missing,
            require_rust_analyzer_ready: false,
            rust_analyzer_ready_accepted: false,
        };
        let deadline = client.deadline(limits.max_request_timeout)?;
        let response = client.request_inner("initialize", params, deadline)?;
        let caps = response
            .get("capabilities")
            .filter(|v| v.is_object())
            .ok_or(LspError::Protocol("initialize missing capabilities"))?;
        client.capabilities = caps.clone();
        client.send_notification("initialized", json!({}), deadline)?;
        client.check_resource()?;
        Ok(client)
    }

    pub(super) fn resource_trip(&self) -> Trip {
        self.child.trip.clone()
    }

    fn check_resource(&self) -> Result<(), LspError> {
        self.child
            .trip
            .failure()
            .map_or(Ok(()), |failure| Err(failure.into()))
    }

    pub fn capabilities(&self) -> &Value {
        &self.capabilities
    }

    pub fn supports(&self, query: Query) -> bool {
        self.capabilities
            .get(query.capability())
            .is_some_and(|v| v == &Value::Bool(true) || v.is_object())
    }

    pub fn is_closed(&self) -> bool {
        self.transport.is_none()
    }

    fn deadline(&self, timeout: Duration) -> Result<Instant, LspError> {
        if timeout.is_zero() {
            return Err(LspError::Timeout);
        }
        Instant::now()
            .checked_add(timeout.min(self.limits.max_request_timeout))
            .ok_or(LspError::InvalidConfig)
    }

    fn transport(&self) -> Result<&Transport, LspError> {
        self.check_resource()?;
        self.transport.as_ref().ok_or(LspError::Closed)
    }

    fn send(&self, value: &Value, deadline: Instant) -> Result<(), LspError> {
        self.transport()?.send(value, self.limits, deadline)
    }

    fn send_notification(
        &self,
        method: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<(), LspError> {
        self.send(
            &json!({"jsonrpc":"2.0","method":method,"params":params}),
            deadline,
        )
    }

    /// Wait for rust-analyzer's documented experimental/serverStatus
    /// notification, after advertising experimental.serverStatusNotification
    /// during initialize. Require health=ok and quiescent=true, and keep
    /// servicing bounded server requests while waiting. Missing, unhealthy,
    /// malformed, or timed-out status closes the session. No probes or extra
    /// semantic requests are sent. Later observed pending/unhealthy status
    /// also prevents accepting semantic results from this session.
    ///
    /// See <https://rust-analyzer.github.io/book/contributing/lsp-extensions.html#server-status>.
    pub fn wait_for_rust_analyzer_ready(&mut self, timeout: Duration) -> Result<(), LspError> {
        if self.poll_rust_analyzer_ready(timeout)? {
            Ok(())
        } else {
            self.abort();
            Err(LspError::Timeout)
        }
    }

    /// Bounded passive readiness polling for a background warm-up lease.
    ///
    /// Unlike the strict wait, a receive deadline while the status is still
    /// missing, pending or not settled returns false without closing the
    /// session. No semantic request is in flight, and each server-method
    /// reply must be fully written and acknowledged before the next receive.
    /// All other errors (including a blocked server-method reply) terminate
    /// the session. Semantic requests stay disabled until a poll returns true.
    /// The caller owns the process lease, idle TTL and global resource limits.
    pub fn poll_rust_analyzer_ready(&mut self, timeout: Duration) -> Result<bool, LspError> {
        self.require_rust_analyzer_ready = true;
        self.rust_analyzer_ready_accepted = false;
        let result = self.deadline(timeout).and_then(|deadline| {
            self.transport()?;
            self.poll_ready_inner(deadline)
        });
        let result = self.check_resource().and(result);
        match result {
            Ok(ready) => {
                self.rust_analyzer_ready_accepted = ready;
                Ok(ready)
            }
            Err(error) => {
                self.abort();
                Err(error)
            }
        }
    }

    fn poll_ready_inner(&mut self, deadline: Instant) -> Result<bool, LspError> {
        for _ in 0..self.limits.max_messages_per_request {
            let settle_deadline = match self.rust_analyzer_status {
                RustAnalyzerStatus::Ready => Some(Instant::now() + READY_SETTLE),
                RustAnalyzerStatus::Pending | RustAnalyzerStatus::Missing => None,
                status => return status.check().map(|()| true),
            };
            let wait_until = settle_deadline.map_or(deadline, |settle| settle.min(deadline));
            let received = recv_before(&self.transport()?.input, wait_until);
            let message = match received {
                Err(LspError::Timeout)
                    if settle_deadline.is_some_and(|settle| {
                        let now = Instant::now();
                        settle <= now && now <= deadline
                    }) =>
                {
                    // Nothing else arrived during the settle interval.
                    return self.rust_analyzer_status.check().map(|()| true);
                }
                // This receive, and only this receive, may time out without
                // terminating the process. No pending request/reply exists.
                Err(LspError::Timeout) => return Ok(false),
                other => other??,
            };
            let map = rpc_object(&message)?;
            if !self.handle_server_method(map, deadline)? {
                return Err(LspError::Protocol(
                    "unexpected response while awaiting status",
                ));
            }
        }
        Err(LspError::Protocol("message count exceeded"))
    }

    /// Request only read-only LSP methods advertised by this server. Remote
    /// JSON-RPC errors are returned without leaking payloads. A timeout or
    /// malformed message poisons and terminates the session.
    pub fn request(
        &mut self,
        query: Query,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, LspError> {
        if self.is_closed() {
            return Err(LspError::Closed);
        }
        if self.require_rust_analyzer_ready && !self.rust_analyzer_ready_accepted {
            return Err(LspError::Protocol("rust-analyzer readiness not confirmed"));
        }
        if !self.supports(query) {
            return Err(LspError::Unsupported);
        }
        if !params.is_object() {
            return Err(LspError::InvalidConfig);
        }
        let deadline = self.deadline(timeout)?;
        self.request_inner(query.method(), params, deadline)
    }

    pub fn document(
        &mut self,
        kind: DocumentNotification,
        params: Value,
        timeout: Duration,
    ) -> Result<(), LspError> {
        if !params.is_object() {
            return Err(LspError::InvalidConfig);
        }
        let deadline = self.deadline(timeout)?;
        let result = self.send_notification(kind.method(), params, deadline);
        let result = self.check_resource().and(result);
        if result.is_err() {
            self.abort();
        }
        result
    }

    /// A retained-process edit requires an exact document version
    /// acknowledgement AND a fresh quiescent status after that acknowledgement.
    /// Cached readiness, an unversioned notification or a different version
    /// cannot authorize navigation. A missing acknowledgement closes the peer.
    pub(super) fn confirm_document_change(
        &mut self,
        uri: &str,
        version: i32,
        change: Value,
        timeout: Duration,
    ) -> Result<(), LspError> {
        let result = (|| {
            let deadline = self.deadline(timeout)?;
            self.wait_for_rust_analyzer_ready(remaining(deadline)?)
                .map_err(|e| {
                    if matches!(e, LspError::Timeout) {
                        LspError::EditReadinessUnconfirmed
                    } else {
                        e
                    }
                })?;
            self.rust_analyzer_ready_accepted = false;
            self.rust_analyzer_status = RustAnalyzerStatus::Missing;
            self.send_notification(
                "textDocument/didChange",
                json!({
                    "textDocument": {"uri": uri, "version": version},
                    "contentChanges": [change],
                }),
                deadline,
            )?;
            let mut acknowledged = false;
            for _ in 0..self.limits.max_messages_per_request {
                let message = match recv_before(&self.transport()?.input, deadline) {
                    Err(LspError::Timeout) => {
                        return Err(if acknowledged {
                            LspError::EditReadinessUnconfirmed
                        } else {
                            LspError::EditVersionUnconfirmed
                        });
                    }
                    other => other??,
                };
                let map = rpc_object(&message)?;
                if map.get("method").and_then(Value::as_str)
                    == Some("textDocument/publishDiagnostics")
                    && map.get("params").is_some_and(|p| {
                        p.get("uri").and_then(Value::as_str) == Some(uri)
                            && p.get("version")
                                .and_then(Value::as_i64)
                                .is_some_and(|v| v > i64::from(version))
                    })
                {
                    return Err(LspError::Protocol("future diagnostic version"));
                }
                if !acknowledged && versioned_diagnostics(map, uri, version) {
                    acknowledged = true;
                    // Require a readiness event observed AFTER this exact
                    // version acknowledgement. Never reuse queued/cached Ready.
                    self.rust_analyzer_status = RustAnalyzerStatus::Missing;
                }
                if !self.handle_server_method(map, deadline)? {
                    return Err(LspError::Protocol(
                        "unexpected response during edit acknowledgement",
                    ));
                }
                match self.rust_analyzer_status {
                    RustAnalyzerStatus::Unhealthy | RustAnalyzerStatus::Invalid => {
                        return Err(LspError::Protocol(
                            "invalid status during edit acknowledgement",
                        ));
                    }
                    RustAnalyzerStatus::Ready if acknowledged => {
                        if self.poll_ready_inner(deadline)? {
                            self.rust_analyzer_ready_accepted = true;
                            return Ok(());
                        }
                        return Err(LspError::EditReadinessUnconfirmed);
                    }
                    _ => {}
                }
            }
            Err(LspError::Protocol(
                "edit acknowledgement message budget exceeded",
            ))
        })();
        let result = self.check_resource().and(result);
        if result.is_err() {
            self.abort();
        }
        result
    }

    fn request_inner(
        &mut self,
        method: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, LspError> {
        let id = self.next_id;
        self.next_id = id.checked_add(1).ok_or(LspError::Closed)?;
        let result = self.exchange(method, params, id, deadline);
        let mut result = self.check_resource().and(result);
        if self.require_rust_analyzer_ready
            && method != "shutdown"
            && let Err(status) = self.rust_analyzer_status.check()
        {
            // A newly observed status means a response may be partial. Never
            // reuse a response from a server known to be loading or unhealthy.
            if result.is_ok() || matches!(result, Err(LspError::Remote(_))) {
                result = Err(status);
            }
        }
        if matches!(result, Err(LspError::Timeout)) {
            // Reserve a tiny bounded cleanup grace to attempt cancellation.
            // We still close and kill; a late response can never be reused.
            let _ = self.send_notification(
                "$/cancelRequest",
                json!({"id":id}),
                Instant::now() + CANCEL_GRACE,
            );
        }
        if result.is_err() && !matches!(result, Err(LspError::Remote(_))) {
            self.abort();
        }
        result
    }

    fn exchange(
        &mut self,
        method: &str,
        params: Value,
        id: u64,
        deadline: Instant,
    ) -> Result<Value, LspError> {
        self.send(
            &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
            deadline,
        )?;
        for _ in 0..self.limits.max_messages_per_request {
            let message = recv_before(&self.transport()?.input, deadline)??;
            let map = rpc_object(&message)?;
            if self.handle_server_method(map, deadline)? {
                if self.require_rust_analyzer_ready && method != "shutdown" {
                    // Do not accept an in-flight semantic response after a
                    // known non-ready transition, even if a later status says
                    // the server became quiescent again.
                    self.rust_analyzer_status.check()?;
                }
                continue;
            }
            if map.get("id").and_then(Value::as_u64) != Some(id) {
                return Err(LspError::Protocol("unexpected response id"));
            }
            match (map.get("result"), map.get("error")) {
                (Some(value), None) => return Ok(value.clone()),
                (None, Some(error)) => {
                    let code = error
                        .get("code")
                        .and_then(Value::as_i64)
                        .ok_or(LspError::Protocol("invalid error code"))?;
                    return Err(LspError::Remote(code));
                }
                _ => return Err(LspError::Protocol("invalid response")),
            }
        }
        Err(LspError::Protocol("message count exceeded"))
    }

    /// Consume a server request/notification, returning false for a
    /// response. Both exchange and readiness wait share validation, allowlist
    /// and the typed rust-analyzer status handling.
    fn handle_server_method(
        &mut self,
        map: &serde_json::Map<String, Value>,
        deadline: Instant,
    ) -> Result<bool, LspError> {
        let Some(method) = map.get("method") else {
            return Ok(false);
        };
        let method = method
            .as_str()
            .filter(|m| !m.is_empty())
            .ok_or(LspError::Protocol("invalid method"))?;
        if map.contains_key("result") || map.contains_key("error") {
            return Err(LspError::Protocol("mixed request/response"));
        }
        if let Some(server_id) = map.get("id") {
            if !(server_id.is_string()
                || server_id.as_i64().is_some()
                || server_id.as_u64().is_some())
            {
                return Err(LspError::Protocol("invalid server request id"));
            }
            let reply = self.server_reply(method, server_id, map.get("params"));
            self.send(&reply, deadline)?;
        } else if method == "experimental/serverStatus" {
            self.rust_analyzer_status = RustAnalyzerStatus::from_params(map.get("params"));
        }
        // Other progress, diagnostics, logs, and unknown notifications are
        // not accumulated or executed.
        Ok(true)
    }

    fn server_reply(&self, method: &str, id: &Value, params: Option<&Value>) -> Value {
        let result = match method {
            "workspace/configuration" => {
                let Some(items) = params
                    .and_then(|p| p.get("items"))
                    .and_then(Value::as_array)
                    .filter(|items| items.len() <= 64)
                else {
                    return json!({"jsonrpc":"2.0","id":id,"error":{
                        "code":-32602,"message":"Invalid params"
                    }});
                };
                // Only named, explicitly supplied configuration sections.
                // No lookup using scopeUri, environment, or project files.
                let mut result = Vec::with_capacity(items.len());
                let mut bytes = 2usize; // array brackets
                for item in items {
                    let section = item.get("section").and_then(Value::as_str);
                    let value = section
                        .filter(|s| !s.is_empty() && s.len() <= 256)
                        .and_then(|section| {
                            self.configuration.get(section).or_else(|| {
                                section
                                    .split('.')
                                    .try_fold(&self.configuration, |v, key| v.get(key))
                            })
                        })
                        .unwrap_or(&Value::Null);
                    // Bound repeated requests for a large configuration
                    // value before cloning it into the response. Account
                    // for separators and the array wrapper.
                    let added = encode_body(value, self.limits)
                        .map(|body| body.len().saturating_add(usize::from(!result.is_empty())))
                        .unwrap_or(usize::MAX);
                    bytes = bytes.saturating_add(added);
                    if bytes > self.limits.max_message_bytes {
                        return json!({"jsonrpc":"2.0","id":id,"error":{
                            "code":-32602,"message":"Configuration exceeds limit"
                        }});
                    }
                    result.push(value.clone());
                }
                Value::Array(result)
            }
            "workspace/workspaceFolders" => self.workspace_folders.clone(),
            "window/workDoneProgress/create" | "window/showMessageRequest" => Value::Null,
            "workspace/applyEdit" => {
                // The map/navigation client is read-only. Never apply edits
                // from a server, even when its parameters look valid.
                json!({"applied":false,"failureReason":"astlens is read-only"})
            }
            _ => {
                return json!({"jsonrpc":"2.0","id":id,"error":{
                    "code":-32601,"message":"Method not found"
                }});
            }
        };
        json!({"jsonrpc":"2.0","id":id,"result":result})
    }

    /// Send shutdown/exit within one deadline, then terminate the owned
    /// process group before reaping its leader; keep the gate until reaped.
    pub fn shutdown(&mut self, timeout: Duration) -> Result<(), LspError> {
        if self.is_closed() {
            return Ok(());
        }
        let result = (|| {
            let deadline = self.deadline(timeout)?;
            self.request_inner("shutdown", Value::Null, deadline)?;
            self.send_notification("exit", Value::Null, deadline)?;
            self.transport = None;
            self.child.kill_and_reap();
            Ok(())
        })();
        if result.is_err() {
            self.abort();
        }
        result
    }

    fn abort(&mut self) {
        // Close queues before terminating the subprocess; any blocked
        // receive/send finishes when the pipe closes or queue disconnects.
        self.transport = None;
        self.child.kill_and_reap();
    }
}

fn versioned_diagnostics(map: &serde_json::Map<String, Value>, uri: &str, version: i32) -> bool {
    map.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
        && !map.contains_key("id")
        && map.get("params").is_some_and(|p| {
            p.get("uri").and_then(Value::as_str) == Some(uri)
                && p.get("version").and_then(Value::as_i64) == Some(i64::from(version))
                && p.get("diagnostics").is_some_and(Value::is_array)
        })
}

fn rpc_object(message: &Value) -> Result<&serde_json::Map<String, Value>, LspError> {
    let map = message
        .as_object()
        .ok_or(LspError::Protocol("expected JSON-RPC object"))?;
    if map.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(LspError::Protocol("invalid JSON-RPC version"));
    }
    Ok(map)
}

impl Drop for Client {
    fn drop(&mut self) {
        self.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    #[test]
    fn single_process_permit_releases() {
        let permit = ProcessPermit::take().unwrap();
        assert!(matches!(ProcessPermit::take(), Err(LspError::Busy)));
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            let mut child = Command::new("/bin/sh")
                .args(["-c", "sleep 30 & echo $!"])
                .process_group(0)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut line = String::new();
            BufReader::new(child.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            let helper: u32 = line.trim().parse().unwrap();
            let mut owned = OwnedChild::unmonitored(Some((child, permit)));
            owned.kill_and_reap();
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let running =
                    std::fs::read_to_string(format!("/proc/{helper}/stat")).is_ok_and(|stat| {
                        stat.rsplit_once(") ").is_some_and(|(_, rest)| {
                            !matches!(rest.as_bytes().first(), Some(b'Z' | b'X'))
                        })
                    });
                if !running {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "helper survived group termination"
                );
                thread::sleep(Duration::from_millis(10));
            }
            loop {
                if let Ok(new_permit) = ProcessPermit::take() {
                    drop(new_permit);
                    break;
                }
                assert!(Instant::now() < deadline, "gate did not release after reap");
                thread::sleep(Duration::from_millis(10));
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            drop(permit);
            ProcessPermit::take().unwrap();
        }
    }

    fn frame(value: &Value) -> Vec<u8> {
        let body = serde_json::to_vec(value).unwrap();
        let mut result = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        result.extend_from_slice(&body);
        result
    }

    fn decode_all(bytes: &[u8]) -> Vec<Value> {
        let mut reader = Cursor::new(bytes);
        let mut messages = Vec::new();
        while let Some(message) = read_frame(&mut reader, Limits::default()).unwrap() {
            messages.push(message);
        }
        messages
    }

    fn initialize_response() -> Value {
        json!({
            "jsonrpc": "2.0", "id": 1,
            "result": {"capabilities": {
                "definitionProvider": true,
                "referencesProvider": {},
                "callHierarchyProvider": false,
                "positionEncoding": "utf-16"
            }}
        })
    }

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Capture {
        fn messages(&self) -> Vec<Value> {
            decode_all(&self.0.lock().unwrap())
        }
    }

    impl Write for Capture {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn fake_client(reader: impl Read + Send + 'static, limits: Limits) -> (Client, Capture) {
        let capture = Capture::default();
        let transport = Transport::start(reader, capture.clone(), limits).unwrap();
        let client = Client::initialize(
            OwnedChild::unmonitored(None),
            transport,
            json!({"workspaceFolders":[{"uri":"file:///demo","name":"demo"}]}),
            json!({"rust-analyzer":{"cargo":{"buildScripts":{"enable":false}}}}),
            limits,
        )
        .unwrap();
        (client, capture)
    }

    #[test]
    fn frame_uses_byte_length_and_multiple_messages() {
        let one = json!({"label":"你好🦀"});
        let two = json!({"method":"example"});
        let mut input = frame(&one);
        input.extend_from_slice(&frame(&two));
        assert_eq!(decode_all(&input), vec![one, two]);
    }

    #[test]
    fn framing_rejects_invalid_headers_and_oversize_before_body_read() {
        let limits = Limits {
            max_header_bytes: 64,
            max_message_bytes: 32,
            ..Limits::default()
        };
        for malformed in [
            "Content-Length: 1\n\n0",
            "Content-Type: application/json\r\n\r\n0",
            "Content-Length: 1\r\nContent-Length: 1\r\n\r\n0",
            "Content-Length: x\r\n\r\n",
            "Content-Length: 0\r\n\r\n",
            "Content-Length: 2\r\n", // Missing blank line.
            "Content-Length: 1\r\n\r\n[",
        ] {
            assert!(
                matches!(
                    read_frame(&mut Cursor::new(malformed), limits),
                    Err(LspError::Protocol(_))
                ),
                "{malformed:?}"
            );
        }
        for huge in [
            "Content-Length: 33\r\n\r\n",
            "Content-Length: 999999999999999999999\r\n\r\n",
            "X-Long: zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz\r\n",
        ] {
            assert!(matches!(
                read_frame(&mut Cursor::new(huge), limits),
                Err(LspError::MessageTooLarge)
            ));
        }
        assert!(matches!(
            read_frame(&mut Cursor::new("Content-Length: 4\r\n\r\n{}"), limits),
            Err(LspError::Io(_))
        ));
        assert!(matches!(
            encode_body(&json!({"body":"x".repeat(100)}), limits),
            Err(LspError::MessageTooLarge)
        ));
    }

    #[test]
    fn handshake_queries_capabilities_and_server_requests_are_read_only() {
        let messages = [
            initialize_response(),
            json!({"jsonrpc":"2.0","method":"$/progress","params":{"value":{}}}),
            json!({"jsonrpc":"2.0","id":"config","method":"workspace/configuration",
                "params":{"items":[{"section":"rust-analyzer.cargo.buildScripts.enable"},
                                  {"section":"not-configured"}]}}),
            json!({"jsonrpc":"2.0","id":"edit","method":"workspace/applyEdit",
                "params":{"edit":{"changes":{"file:///demo/file.rs":[]}}}}),
            json!({"jsonrpc":"2.0","id":"command","method":"workspace/executeCommand",
                "params":{"command":"do-not-run"}}),
            json!({"jsonrpc":"2.0","id":"folders","method":"workspace/workspaceFolders"}),
            json!({"jsonrpc":"2.0","id":"progress","method":"window/workDoneProgress/create"}),
            json!({"jsonrpc":"2.0","id":2,"result":{"uri":"file:///demo/file.rs"}}),
            json!({"jsonrpc":"2.0","id":3,"result":null}),
        ];
        let input: Vec<u8> = messages.iter().flat_map(frame).collect();
        let (mut client, capture) = fake_client(Cursor::new(input), Limits::default());
        assert_eq!(client.capabilities()["positionEncoding"], "utf-16");
        assert!(client.supports(Query::Definition));
        assert!(client.supports(Query::References));
        assert!(!client.supports(Query::PrepareCallHierarchy));
        assert!(matches!(
            client.request(
                Query::PrepareCallHierarchy,
                json!({}),
                Duration::from_secs(1)
            ),
            Err(LspError::Unsupported)
        ));
        client
            .document(
                DocumentNotification::DidOpen,
                json!({"textDocument":{"uri":"file:///demo/file.rs","text":"fn foo() {}"}}),
                Duration::from_secs(1),
            )
            .unwrap();
        let definition = client
            .request(Query::Definition, json!({}), Duration::from_secs(1))
            .unwrap();
        assert_eq!(definition["uri"], "file:///demo/file.rs");
        client.shutdown(Duration::from_secs(1)).unwrap();
        assert!(client.is_closed());
        let sent = capture.messages();
        assert_eq!(sent[0]["method"], "initialize");
        assert_eq!(sent[0]["id"], 1);
        assert_eq!(sent[1]["method"], "initialized");
        assert_eq!(sent[2]["method"], "textDocument/didOpen");
        assert_eq!(sent[3]["method"], "textDocument/definition");
        assert_eq!(sent[3]["id"], 2);
        let response = |id: &str| sent.iter().find(|m| m["id"] == id).unwrap();
        assert_eq!(response("config")["result"], json!([false, null]));
        assert_eq!(response("edit")["result"]["applied"], false);
        assert_eq!(response("command")["error"]["code"], -32601);
        assert_eq!(response("folders")["result"][0]["uri"], "file:///demo");
        assert!(response("progress")["result"].is_null());
        assert_eq!(sent[sent.len() - 2]["method"], "shutdown");
        assert_eq!(sent[sent.len() - 1]["method"], "exit");
    }

    #[test]
    fn remote_error_is_redacted_and_next_request_uses_new_id() {
        let input: Vec<u8> = [
            initialize_response(),
            json!({"jsonrpc":"2.0","id":2,"error":{"code":-32603,"message":"secret data","data":"secret"}}),
            json!({"jsonrpc":"2.0","id":3,"result":[]}),
        ]
        .iter()
        .flat_map(frame)
        .collect();
        let (mut client, capture) = fake_client(Cursor::new(input), Limits::default());
        let error = client
            .request(Query::References, json!({}), Duration::from_secs(1))
            .unwrap_err();
        assert!(matches!(error, LspError::Remote(-32603)));
        assert!(!error.to_string().contains("secret"));
        assert!(
            client
                .request(Query::Definition, json!({}), Duration::from_secs(1))
                .unwrap()
                .is_array()
        );
        assert_eq!(capture.messages()[3]["id"], 3);
    }

    #[test]
    fn unexpected_response_id_and_noise_limit_poison_session() {
        let input: Vec<u8> = [
            initialize_response(),
            json!({"jsonrpc":"2.0","id":99,"result":null}),
        ]
        .iter()
        .flat_map(frame)
        .collect();
        let (mut client, _) = fake_client(Cursor::new(input), Limits::default());
        assert!(matches!(
            client.request(Query::Definition, json!({}), Duration::from_secs(1)),
            Err(LspError::Protocol("unexpected response id"))
        ));
        assert!(client.is_closed());

        let noise = json!({"jsonrpc":"2.0","method":"window/logMessage"});
        let input: Vec<u8> = [initialize_response(), noise.clone(), noise]
            .iter()
            .flat_map(frame)
            .collect();
        let limits = Limits {
            max_messages_per_request: 2,
            ..Limits::default()
        };
        let (mut client, _) = fake_client(Cursor::new(input), limits);
        assert!(matches!(
            client.request(Query::Definition, json!({}), Duration::from_secs(1)),
            Err(LspError::Protocol("message count exceeded"))
        ));
        assert!(client.is_closed());
    }

    // A blocked in-memory reader stands in for a server that never replies.
    // Release it after the timeout to avoid retaining the test's worker.
    struct StallReader {
        prefix: Cursor<Vec<u8>>,
        release: Receiver<()>,
    }

    impl Read for StallReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let read = self.prefix.read(buf)?;
            if read == 0 {
                let _ = self.release.recv();
            }
            Ok(read)
        }
    }

    fn status(health: &str, quiescent: bool) -> Value {
        json!({
            "jsonrpc":"2.0",
            "method":"experimental/serverStatus",
            "params":{"health":health,"quiescent":quiescent,"message":"private source detail"}
        })
    }

    #[test]
    fn rust_analyzer_ready_is_remembered_during_initialize() {
        let (release, rx) = mpsc::sync_channel(1);
        let input = [status("ok", true), initialize_response()]
            .iter()
            .flat_map(frame)
            .collect();
        let (mut client, capture) = fake_client(
            StallReader {
                prefix: Cursor::new(input),
                release: rx,
            },
            Limits::default(),
        );
        client
            .wait_for_rust_analyzer_ready(Duration::from_secs(1))
            .unwrap();
        assert!(!client.is_closed());
        // No health query or other arbitrary method was sent.
        assert_eq!(capture.messages().len(), 2);
        drop(release);
    }

    #[test]
    fn rust_analyzer_readiness_drains_pending_transition_and_handles_server_requests() {
        let (release, rx) = mpsc::sync_channel(1);
        let input = [
            status("ok", true),
            initialize_response(),
            status("ok", false),
            json!({"jsonrpc":"2.0","id":"during-load","method":"workspace/configuration",
                "params":{"items":[{"section":"rust-analyzer.cargo.buildScripts.enable"}]}}),
            status("ok", true),
        ]
        .iter()
        .flat_map(frame)
        .collect();
        let (mut client, capture) = fake_client(
            StallReader {
                prefix: Cursor::new(input),
                release: rx,
            },
            Limits::default(),
        );
        client
            .wait_for_rust_analyzer_ready(Duration::from_secs(1))
            .unwrap();
        // The old ready status must not skip work queued after it.
        assert_eq!(capture.messages()[2]["id"], "during-load");
        assert_eq!(capture.messages()[2]["result"], json!([false]));
        assert!(!client.is_closed());
        drop(release);
    }

    #[test]
    fn rust_analyzer_bad_health_or_malformed_status_fails_closed_and_redacts() {
        for notification in [
            status("warning", true),
            status("error", false),
            status("unknown", true),
            json!({"jsonrpc":"2.0","method":"experimental/serverStatus",
                "params":{"health":"ok"}}),
        ] {
            let (release, rx) = mpsc::sync_channel(1);
            let input = [initialize_response(), notification]
                .iter()
                .flat_map(frame)
                .collect();
            let (mut client, _) = fake_client(
                StallReader {
                    prefix: Cursor::new(input),
                    release: rx,
                },
                Limits::default(),
            );
            let error = client
                .wait_for_rust_analyzer_ready(Duration::from_secs(1))
                .unwrap_err();
            assert!(matches!(error, LspError::Protocol(_)));
            assert!(!error.to_string().contains("private source detail"));
            assert!(client.is_closed());
            drop(release);
        }
    }

    #[test]
    fn rust_analyzer_missing_or_pending_status_times_out() {
        for notification in [
            json!({"jsonrpc":"2.0","method":"window/logMessage"}),
            status("ok", false),
        ] {
            let (release, rx) = mpsc::sync_channel(1);
            let input = [initialize_response(), notification]
                .iter()
                .flat_map(frame)
                .collect();
            let (mut client, capture) = fake_client(
                StallReader {
                    prefix: Cursor::new(input),
                    release: rx,
                },
                Limits::default(),
            );
            assert!(matches!(
                client.wait_for_rust_analyzer_ready(Duration::from_millis(40)),
                Err(LspError::Timeout)
            ));
            assert!(client.is_closed());
            assert_eq!(capture.messages().len(), 2);
            drop(release);
        }
    }

    // A synthetic reader that feeds messages on demand and otherwise waits.
    // It represents the still-indexing server without launching a subprocess.
    struct FeedReader {
        bytes: Cursor<Vec<u8>>,
        feed: Receiver<Vec<u8>>,
    }

    impl Read for FeedReader {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            if output.is_empty() {
                return Ok(0);
            }
            loop {
                let read = self.bytes.read(output)?;
                if read > 0 {
                    return Ok(read);
                }
                let Ok(bytes) = self.feed.recv() else {
                    return Ok(0);
                };
                self.bytes = Cursor::new(bytes);
            }
        }
    }

    #[test]
    fn edit_ack_requires_exact_version_then_fresh_ready() {
        for (version, fresh_ready, accepted) in [
            (Some(7), true, true),
            (Some(6), true, false),
            (None, true, false),
            (Some(7), false, false),
        ] {
            let (feed, rx) = mpsc::sync_channel(1);
            let reader = FeedReader {
                bytes: Cursor::new(
                    [initialize_response(), status("ok", true)]
                        .iter()
                        .flat_map(frame)
                        .collect(),
                ),
                feed: rx,
            };
            let (mut client, capture) = fake_client(reader, Limits::default());
            let send = feed.clone();
            let sender = thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    let saw_change = capture
                        .0
                        .lock()
                        .unwrap()
                        .windows(b"textDocument/didChange".len())
                        .any(|w| w == b"textDocument/didChange");
                    if saw_change {
                        break;
                    }
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(2));
                }
                let mut params = json!({"uri":"file:///demo/known.rs","diagnostics":[]});
                if let Some(version) = version {
                    params["version"] = json!(version);
                }
                let mut messages = vec![
                    status("ok", true),
                    json!({"jsonrpc":"2.0",
                    "method":"textDocument/publishDiagnostics","params":params}),
                ];
                if fresh_ready {
                    messages.push(status("ok", true));
                }
                send.send(messages.iter().flat_map(frame).collect())
                    .unwrap();
            });
            let result = client.confirm_document_change(
                "file:///demo/known.rs",
                7,
                json!({"text":"new"}),
                if accepted {
                    Duration::from_secs(2)
                } else {
                    Duration::from_millis(300)
                },
            );
            sender.join().unwrap();
            assert_eq!(result.is_ok(), accepted);
            if !accepted {
                if version == Some(7) {
                    assert!(matches!(result, Err(LspError::EditReadinessUnconfirmed)));
                } else {
                    assert!(matches!(result, Err(LspError::EditVersionUnconfirmed)));
                }
            }
            assert_eq!(client.is_closed(), !accepted);
            drop(feed);
        }
    }

    #[test]
    fn readiness_poll_preserves_pending_session_then_allows_queries_only_when_ready() {
        let (feed, rx) = mpsc::sync_channel(1);
        let reader = FeedReader {
            bytes: Cursor::new(
                [initialize_response(), status("ok", false)]
                    .iter()
                    .flat_map(frame)
                    .collect(),
            ),
            feed: rx,
        };
        let (mut client, capture) = fake_client(reader, Limits::default());
        assert!(
            !client
                .poll_rust_analyzer_ready(Duration::from_millis(40))
                .unwrap()
        );
        assert!(!client.is_closed());
        assert!(matches!(
            client.request(Query::Definition, json!({}), Duration::from_secs(1)),
            Err(LspError::Protocol("rust-analyzer readiness not confirmed"))
        ));
        assert_eq!(capture.messages().len(), 2); // no semantic query or retry
        feed.send(frame(&status("ok", true))).unwrap();
        assert!(
            client
                .poll_rust_analyzer_ready(Duration::from_secs(1))
                .unwrap()
        );
        assert!(!client.is_closed());
        assert_eq!(capture.messages().len(), 2);
        feed.send(frame(&json!({"jsonrpc":"2.0","id":2,"result":[]})))
            .unwrap();
        assert!(
            client
                .request(Query::Definition, json!({}), Duration::from_secs(1))
                .unwrap()
                .is_array()
        );
        assert_eq!(capture.messages()[2]["method"], "textDocument/definition");
        assert_eq!(capture.messages()[2]["id"], 2); // only actual semantic query
        drop(feed);
    }

    #[test]
    fn unsettled_ready_poll_is_not_accepted_until_a_later_poll() {
        let (release, rx) = mpsc::sync_channel(1);
        let (mut client, capture) = fake_client(
            StallReader {
                prefix: Cursor::new(
                    [status("ok", true), initialize_response()]
                        .iter()
                        .flat_map(frame)
                        .collect(),
                ),
                release: rx,
            },
            Limits::default(),
        );
        // A poll shorter than the readiness settle window is not proof.
        assert!(
            !client
                .poll_rust_analyzer_ready(Duration::from_millis(2))
                .unwrap()
        );
        assert!(!client.is_closed());
        assert!(matches!(
            client.request(Query::Definition, json!({}), Duration::from_secs(1)),
            Err(LspError::Protocol("rust-analyzer readiness not confirmed"))
        ));
        assert!(
            client
                .poll_rust_analyzer_ready(Duration::from_secs(1))
                .unwrap()
        );
        assert_eq!(capture.messages().len(), 2);
        drop(release);
    }

    #[test]
    fn readiness_poll_does_not_preserve_a_session_with_a_blocked_reply() {
        let (release_read, read_rx) = mpsc::sync_channel(1);
        let (release_write, write_rx) = mpsc::sync_channel(1);
        let stalled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let limits = Limits::default();
        let transport = Transport::start(
            StallReader {
                prefix: Cursor::new(
                    [
                        initialize_response(),
                        json!({"jsonrpc":"2.0","id":"server-request",
                               "method":"workspace/configuration","params":{"items":[]}}),
                    ]
                    .iter()
                    .flat_map(frame)
                    .collect(),
                ),
                release: read_rx,
            },
            StallWriter {
                capture: Capture::default(),
                stalled: stalled.clone(),
                release: write_rx,
            },
            limits,
        )
        .unwrap();
        let mut client = Client::initialize(
            OwnedChild::unmonitored(None),
            transport,
            json!({}),
            json!({}),
            limits,
        )
        .unwrap();
        stalled.store(true, std::sync::atomic::Ordering::Release);
        assert!(matches!(
            client.poll_rust_analyzer_ready(Duration::from_millis(100)),
            Err(LspError::Timeout)
        ));
        assert!(client.is_closed());
        drop(release_read);
        drop(release_write);
    }

    #[test]
    fn readiness_poll_unhealthy_and_unexpected_responses_abort() {
        for message in [
            status("warning", true),
            status("error", false),
            json!({"jsonrpc":"2.0","id":99,"result":"private source detail"}),
        ] {
            let (release, rx) = mpsc::sync_channel(1);
            let (mut client, _) = fake_client(
                StallReader {
                    prefix: Cursor::new(
                        [initialize_response(), message]
                            .iter()
                            .flat_map(frame)
                            .collect(),
                    ),
                    release: rx,
                },
                Limits::default(),
            );
            let error = client
                .poll_rust_analyzer_ready(Duration::from_secs(1))
                .unwrap_err();
            assert!(matches!(error, LspError::Protocol(_)));
            assert!(!error.to_string().contains("private source detail"));
            assert!(client.is_closed());
            drop(release);
        }
    }

    struct GatedFrames {
        prefix: Cursor<Vec<u8>>,
        suffix: Cursor<Vec<u8>>,
        gate: Option<Receiver<()>>,
    }

    impl Read for GatedFrames {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let read = self.prefix.read(buf)?;
            if read > 0 {
                return Ok(read);
            }
            if let Some(gate) = self.gate.take() {
                let _ = gate.recv();
            }
            self.suffix.read(buf)
        }
    }

    #[test]
    fn rust_analyzer_later_pending_status_invalidates_semantic_result() {
        let (go, gate) = mpsc::sync_channel(1);
        let reader = GatedFrames {
            prefix: Cursor::new(
                [initialize_response(), status("ok", true)]
                    .iter()
                    .flat_map(frame)
                    .collect(),
            ),
            suffix: Cursor::new(
                [
                    status("ok", false),
                    status("ok", true),
                    json!({"jsonrpc":"2.0","id":2,"result":[]}),
                ]
                .iter()
                .flat_map(frame)
                .collect(),
            ),
            gate: Some(gate),
        };
        let (mut client, _) = fake_client(reader, Limits::default());
        client
            .wait_for_rust_analyzer_ready(Duration::from_secs(1))
            .unwrap();
        go.send(()).unwrap();
        assert!(matches!(
            client.request(Query::Definition, json!({}), Duration::from_secs(1)),
            Err(LspError::Protocol("rust-analyzer not ready"))
        ));
        assert!(client.is_closed());
    }

    #[test]
    fn timeout_cancels_and_closes_instead_of_reusing_session() {
        let (release, rx) = mpsc::sync_channel(1);
        let reader = StallReader {
            prefix: Cursor::new(frame(&initialize_response())),
            release: rx,
        };
        let (mut client, capture) = fake_client(reader, Limits::default());
        let start = Instant::now();
        assert!(matches!(
            client.request(Query::Definition, json!({}), Duration::from_millis(30)),
            Err(LspError::Timeout)
        ));
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(client.is_closed());
        assert_eq!(capture.messages()[3]["method"], "$/cancelRequest");
        assert_eq!(capture.messages()[3]["params"]["id"], 2);
        assert!(matches!(
            client.request(Query::Definition, json!({}), Duration::from_secs(1)),
            Err(LspError::Closed)
        ));
        drop(release);
    }

    struct StallWriter {
        capture: Capture,
        stalled: Arc<std::sync::atomic::AtomicBool>,
        release: Receiver<()>,
    }

    impl Write for StallWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.stalled.load(std::sync::atomic::Ordering::Acquire) {
                let _ = self.release.recv();
            }
            self.capture.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn deadline_also_bounds_a_server_that_does_not_read_stdin() {
        let (release_read, read_rx) = mpsc::sync_channel(1);
        let (release_write, write_rx) = mpsc::sync_channel(1);
        let stalled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let limits = Limits::default();
        let transport = Transport::start(
            StallReader {
                prefix: Cursor::new(frame(&initialize_response())),
                release: read_rx,
            },
            StallWriter {
                capture: Capture::default(),
                stalled: stalled.clone(),
                release: write_rx,
            },
            limits,
        )
        .unwrap();
        let mut client = Client::initialize(
            OwnedChild::unmonitored(None),
            transport,
            json!({}),
            json!({}),
            limits,
        )
        .unwrap();
        stalled.store(true, std::sync::atomic::Ordering::Release);
        let before = Instant::now();
        assert!(matches!(
            client.request(Query::Definition, json!({}), Duration::from_millis(30)),
            Err(LspError::Timeout)
        ));
        assert!(before.elapsed() < Duration::from_secs(2));
        assert!(client.is_closed());
        drop(release_read);
        drop(release_write);
    }

    #[test]
    fn environment_allowlist_rejects_credentials_and_wrappers() {
        for key in [
            "GITHUB_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "SSH_AUTH_SOCK",
            "RUSTC_WRAPPER",
            "LD_PRELOAD",
            "NODE_OPTIONS",
            "CARGO_REGISTRIES_CRATES_IO_TOKEN",
        ] {
            assert!(!allowed_env(key));
        }
        assert!(allowed_env("PATH"));
        assert!(allowed_env("CARGO_BUILD_JOBS"));
        assert!(allowed_env("CARGO_NET_OFFLINE"));
        assert!(matches!(
            ServerCommand {
                program: PathBuf::from("relative-binary"),
                args: vec![],
                cwd: std::env::temp_dir(),
                env: vec![],
            }
            .spawn(),
            Err(LspError::InvalidConfig)
        ));
    }
}
