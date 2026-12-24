//! Trusted workspace discovery and validation for a future Rust LSP adapter.
//!
//! The user-approved execution root is independent of the AST read scope.
//! Cargo metadata is cooperative, not a sandbox. Actual execution requires
//! explicit toolchain authority; the resolver never launches an LSP.

use crate::index::{stamp::FileStamp, worktree::WorktreeRoot};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicBool;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::sync::atomic::Ordering;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::time::{Duration, Instant};

#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_INVENTORY_ENTRIES: usize = 32_768;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_EXECUTABLE_BYTES: u64 = 256 * 1024 * 1024;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_META_DEPTH: usize = 64;

/// The caller explicitly approves these paths and trusts the binaries and
/// their dynamically loaded toolchain. No rustup proxy, PATH probing or host
/// environment is inferred. The dedicated Cargo home must have no config.
#[derive(Debug, Clone)]
pub struct MetadataToolchain {
    rustc: PathBuf,
    cargo_home: PathBuf,
}

impl MetadataToolchain {
    pub fn new(rustc: PathBuf, cargo_home: PathBuf) -> Result<Self, ResolveError> {
        Ok(Self {
            rustc: canonical_existing(&rustc, false)?,
            cargo_home: canonical_existing(&cargo_home, true)?,
        })
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug, PartialEq, Eq)]
struct ExecutionSnapshot {
    manifests: BTreeSet<PathBuf>,
    fingerprint: [u8; 32],
    cargo_identity: [u8; 32],
    rustc_identity: [u8; 32],
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn abort_if_cancelled(cancelled: &AtomicBool) -> Result<(), ResolveError> {
    if cancelled.load(Ordering::Acquire) {
        Err(ResolveError::Cancelled)
    } else {
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn reject_existing(path: &Path) -> Result<(), ResolveError> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        _ => Err(ResolveError::Unsupported),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn executable_identity(path: &Path, cancelled: &AtomicBool) -> Result<[u8; 32], ResolveError> {
    let canonical = canonical_existing(path, false)?;
    let root = WorktreeRoot::new(canonical.parent().ok_or(ResolveError::InvalidPath)?)
        .ok_or(ResolveError::InvalidPath)?;
    let name = Path::new(canonical.file_name().ok_or(ResolveError::InvalidPath)?);
    let mut file = root.open(name).ok_or(ResolveError::InvalidPath)?;
    let stamp = FileStamp::from_metadata(&file.metadata().map_err(|_| ResolveError::Execution)?)
        .map_err(|_| ResolveError::Execution)?;
    if stamp.len > MAX_EXECUTABLE_BYTES {
        return Err(ResolveError::Limit);
    }
    let mut hash = Sha256::new();
    let mut buffer = [0_u8; 32 * 1024];
    let mut total = 0_u64;
    loop {
        abort_if_cancelled(cancelled)?;
        let n = file
            .read(&mut buffer)
            .map_err(|_| ResolveError::Execution)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > stamp.len {
            return Err(ResolveError::Changed);
        }
        hash.update(&buffer[..n]);
    }
    let current = root.open(name).ok_or(ResolveError::Changed)?;
    let before_after_equal =
        FileStamp::from_metadata(&file.metadata().map_err(|_| ResolveError::Changed)?)
            .map_err(|_| ResolveError::Changed)?
            == stamp
            && FileStamp::from_metadata(&current.metadata().map_err(|_| ResolveError::Changed)?)
                .map_err(|_| ResolveError::Changed)?
                == stamp;
    if !before_after_equal || total != stamp.len {
        return Err(ResolveError::Changed);
    }
    Ok(hash.finalize().into())
}

const MAX_METADATA_BYTES: usize = 4 * 1024 * 1024;
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_CONFIG_FILES: usize = 1024;
const MAX_TOTAL_CONFIG_BYTES: usize = 16 * 1024 * 1024;
const MAX_PACKAGES: usize = 256;
const MAX_PATHS: usize = 4096;
pub const METADATA_TIMEOUT_MS: u64 = 5_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ResolveError {
    #[error("path is outside the trusted scope")]
    Outside,
    #[error("path is missing, aliased, or not of the expected kind")]
    InvalidPath,
    #[error("no Cargo manifest within the trusted scope")]
    NoManifest,
    #[error("workspace limits exceeded")]
    Limit,
    #[error("invalid or incomplete Cargo metadata")]
    Metadata,
    #[error("metadata execution policy is unsupported")]
    Unsupported,
    #[error("metadata execution failed")]
    Execution,
    #[error("metadata execution cancelled")]
    Cancelled,
    #[error("metadata execution deadline expired")]
    Timeout,
    #[error("workspace or toolchain changed during metadata")]
    Changed,
    #[error("a metadata process is already active")]
    Busy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataPlan {
    pub program: PathBuf,
    pub args: Vec<std::ffi::OsString>,
    pub cwd: PathBuf,
    /// An eventual executor MUST clear the inherited environment. This minimal
    /// plan declares no additional environment. Platform/toolchain-specific
    /// allowlists and isolation belong to the execution layer.
    pub clear_environment: bool,
    pub deadline_ms: u64,
    pub max_stdout_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWorkspace {
    pub workspace_root: PathBuf,
    pub manifests: Vec<PathBuf>,
    pub dependency_manifests: Vec<PathBuf>,
    pub config_fingerprint: [u8; 32],
}

pub struct WorkspaceResolver {
    trust_root: PathBuf,
    result_root: PathBuf,
    cargo: PathBuf,
}

#[derive(Deserialize)]
struct Metadata {
    workspace_root: PathBuf,
    workspace_members: Vec<String>,
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    id: String,
    manifest_path: PathBuf,
    dependencies: Vec<Dependency>,
    targets: Vec<Target>,
}

#[derive(Deserialize)]
struct Dependency {
    path: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Target {
    src_path: PathBuf,
}

/// Explicit paths must already be canonical. Windows junctions count as
/// aliases too. No project-supplied executable or PATH lookup is used.
fn alias(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn canonical_existing(path: &Path, directory: bool) -> Result<PathBuf, ResolveError> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(ResolveError::InvalidPath);
    }
    for ancestor in path.ancestors() {
        let info = ancestor
            .symlink_metadata()
            .map_err(|_| ResolveError::InvalidPath)?;
        if alias(&info) {
            return Err(ResolveError::InvalidPath);
        }
    }
    let info = path
        .symlink_metadata()
        .map_err(|_| ResolveError::InvalidPath)?;
    let canonical = path.canonicalize().map_err(|_| ResolveError::InvalidPath)?;
    // Cargo can report an ordinary Windows drive path while canonicalize
    // returns the verbatim equivalent. Keep alias checks above and compare
    // the URI spelling rather than relaxing the verified path boundary.
    let canonical_uri =
        super::position::path_to_file_uri(&canonical).ok_or(ResolveError::InvalidPath)?;
    if Some(canonical_uri) != super::position::path_to_file_uri(path)
        || if directory {
            !info.is_dir()
        } else {
            !info.is_file()
        }
    {
        return Err(ResolveError::InvalidPath);
    }
    Ok(canonical)
}

fn in_scope(path: &Path, root: &Path) -> Result<(), ResolveError> {
    if let Ok(relative) = path.strip_prefix(root)
        && relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Ok(());
    }
    #[cfg(windows)]
    {
        // Accept only an equivalent ordinary/verbatim component spelling,
        // not case guessing, drive changes, aliases, or traversal.
        let root_path = crate::index::slash_path(root);
        let path = crate::index::slash_path(path);
        if let Some(suffix) = path.strip_prefix(&root_path) {
            let relative = if suffix.is_empty() {
                Some("")
            } else {
                suffix.strip_prefix('/')
            };
            if let Some(relative) = relative
                && relative.split('/').all(|part| part != ".." && part != ".")
                && Path::new(relative)
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
            {
                return Ok(());
            }
        }
    }
    Err(ResolveError::Outside)
}

impl WorkspaceResolver {
    /// Both roots are explicit, canonical, existing directories. The accepted
    /// result root can narrow, never expand, the execution root. The AST read
    /// scope is deliberately not inferred from either of these values.
    pub fn new(
        trust_root: PathBuf,
        result_root: PathBuf,
        cargo: PathBuf,
    ) -> Result<Self, ResolveError> {
        let trust_root = canonical_existing(&trust_root, true)?;
        if trust_root.parent().is_none() {
            return Err(ResolveError::Outside);
        }
        in_scope(&result_root, &trust_root)?;
        let result_root = canonical_existing(&result_root, true)?;
        let cargo = canonical_existing(&cargo, false)?;
        Ok(Self {
            trust_root,
            result_root,
            cargo,
        })
    }

    /// Find the nearest real Cargo.toml for an existing source file. Never
    /// search a parent above the execution root or follow internal aliases.
    pub fn discover_manifest(&self, source: &Path) -> Result<PathBuf, ResolveError> {
        in_scope(source, &self.result_root)?;
        let source = canonical_existing(source, false)?;
        in_scope(&source, &self.result_root)?;
        let mut dir = source.parent().ok_or(ResolveError::InvalidPath)?;
        loop {
            let candidate = dir.join("Cargo.toml");
            match candidate.symlink_metadata() {
                Ok(_) => {
                    return canonical_existing(&candidate, false);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return Err(ResolveError::InvalidPath),
            }
            if dir == self.trust_root {
                return Err(ResolveError::NoManifest);
            }
            dir = dir.parent().ok_or(ResolveError::NoManifest)?;
        }
    }

    /// Validate an LSP-returned file separately from the Cargo workspace
    /// root. A narrowed result scope may use a broader *already trusted*
    /// workspace, but must never accept a definition outside that scope.
    pub fn accept_result_path(&self, path: &Path) -> Result<PathBuf, ResolveError> {
        in_scope(path, &self.result_root)?;
        let canonical = canonical_existing(path, false)?;
        in_scope(&canonical, &self.result_root)?;
        Ok(canonical)
    }

    /// Plans exactly a bounded, read-only metadata query. This is a data
    /// structure, NOT permission to launch arbitrary project executables.
    pub fn metadata_plan(&self, manifest: &Path) -> Result<MetadataPlan, ResolveError> {
        in_scope(manifest, &self.trust_root)?;
        let manifest = canonical_existing(manifest, false)?;
        in_scope(&manifest, &self.trust_root)?;
        if manifest.file_name().and_then(|n| n.to_str()) != Some("Cargo.toml") {
            return Err(ResolveError::InvalidPath);
        }
        // Cargo also checks configuration in ancestor directories. Reject any
        // visible config outside the explicit execution scope, including
        // aliases. No external config contents are read.
        for ancestor in self
            .trust_root
            .parent()
            .into_iter()
            .flat_map(Path::ancestors)
        {
            match ancestor.join(".cargo").symlink_metadata() {
                Ok(info) if info.is_dir() && !alias(&info) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                _ => return Err(ResolveError::Outside),
            }
            for name in [
                "Cargo.toml",
                ".cargo/config",
                ".cargo/config.toml",
                "rust-toolchain",
                "rust-toolchain.toml",
            ] {
                match ancestor.join(name).symlink_metadata() {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    _ => return Err(ResolveError::Outside),
                }
            }
        }
        let mut args = [
            "metadata",
            "--offline",
            "--locked",
            "--no-deps",
            "--format-version",
            "1",
            "--manifest-path",
        ]
        .into_iter()
        .map(std::ffi::OsString::from)
        .collect::<Vec<_>>();
        args.push(manifest.as_os_str().to_owned());
        Ok(MetadataPlan {
            program: self.cargo.clone(),
            args,
            cwd: manifest
                .parent()
                .ok_or(ResolveError::InvalidPath)?
                .to_path_buf(),
            clear_environment: true,
            deadline_ms: METADATA_TIMEOUT_MS,
            max_stdout_bytes: MAX_METADATA_BYTES,
        })
    }

    /// Resolve with one explicitly approved toolchain. Before launching, a
    /// bounded, conservative manifest inventory is captured; changed bytes
    /// (even with restored timestamps) or newly discovered members invalidate
    /// the reply. Filesystem races and dynamic loading are not a sandbox.
    pub fn resolve(
        &self,
        source: &Path,
        toolchain: &MetadataToolchain,
        cancelled: &AtomicBool,
    ) -> Result<ResolvedWorkspace, ResolveError> {
        // Until a Windows Job Object or equivalent is implemented, refuse to
        // launch rather than leave an uncontrolled Cargo subprocess tree.
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (source, &toolchain.rustc, &toolchain.cargo_home, cancelled);
            Err(ResolveError::Unsupported)
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.resolve_with(source, toolchain, cancelled, run_metadata)
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn execution_snapshot(
        &self,
        toolchain: &MetadataToolchain,
        cancelled: &AtomicBool,
    ) -> Result<ExecutionSnapshot, ResolveError> {
        abort_if_cancelled(cancelled)?;
        canonical_existing(&self.trust_root, true)?;
        canonical_existing(&self.result_root, true)?;
        // Cargo and rustc must be from the explicitly selected toolchain bin
        // directory. No arbitrary PATH list and no inherited wrapper variables.
        if self.cargo.parent() != toolchain.rustc.parent() {
            return Err(ResolveError::Unsupported);
        }
        canonical_existing(&toolchain.cargo_home, true)?;
        if in_scope(&toolchain.cargo_home, &self.trust_root).is_ok()
            || in_scope(&self.trust_root, &toolchain.cargo_home).is_ok()
        {
            return Err(ResolveError::Unsupported);
        }
        reject_existing(&toolchain.cargo_home.join("config"))?;
        reject_existing(&toolchain.cargo_home.join("config.toml"))?;
        reject_existing(&toolchain.cargo_home.join("credentials"))?;
        reject_existing(&toolchain.cargo_home.join("credentials.toml"))?;
        // The metadata result alone cannot reveal all manifests present before
        // the query (workspace globs). Walk bounded trusted directories without
        // following links. Directory enumeration is not atomic against renames.
        // Exclude only root build/git internals, never accept metadata manifests
        // which appeared in those excluded locations.
        let mut pending = vec![(self.trust_root.clone(), 0)];
        let mut manifests = BTreeSet::new();
        let mut entries = 0;
        while let Some((dir, depth)) = pending.pop() {
            abort_if_cancelled(cancelled)?;
            if depth > MAX_META_DEPTH {
                return Err(ResolveError::Limit);
            }
            canonical_existing(&dir, true)?;
            // Reject Cargo config rather than interpret arbitrary paths,
            // source replacements or executable wrappers. Rust-analyzer
            // alternate project and toolchain selection are likewise refused.
            for name in [
                ".cargo/config",
                ".cargo/config.toml",
                "rust-project.json",
                "rust-toolchain",
                "rust-toolchain.toml",
                "rust-analyzer.toml",
                ".rust-analyzer.toml",
            ] {
                reject_existing(&dir.join(name))?;
            }
            for entry in fs::read_dir(&dir).map_err(|_| ResolveError::InvalidPath)? {
                abort_if_cancelled(cancelled)?;
                entries += 1;
                if entries > MAX_INVENTORY_ENTRIES {
                    return Err(ResolveError::Limit);
                }
                let entry = entry.map_err(|_| ResolveError::InvalidPath)?;
                let path = entry.path();
                let info = path
                    .symlink_metadata()
                    .map_err(|_| ResolveError::InvalidPath)?;
                if alias(&info) {
                    return Err(ResolveError::InvalidPath);
                }
                if info.is_dir() {
                    if dir == self.trust_root
                        && matches!(entry.file_name().to_str(), Some(".git" | "target"))
                    {
                        continue;
                    }
                    pending.push((path, depth + 1));
                } else if entry.file_name() == "Cargo.toml" {
                    if !info.is_file() {
                        return Err(ResolveError::InvalidPath);
                    }
                    manifests.insert(path);
                    if manifests.len() > MAX_CONFIG_FILES {
                        return Err(ResolveError::Limit);
                    }
                }
            }
        }
        Ok(ExecutionSnapshot {
            fingerprint: self.configuration_fingerprint(&manifests)?,
            manifests,
            cargo_identity: executable_identity(&self.cargo, cancelled)?,
            rustc_identity: executable_identity(&toolchain.rustc, cancelled)?,
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn resolve_with(
        &self,
        source: &Path,
        toolchain: &MetadataToolchain,
        cancelled: &AtomicBool,
        runner: impl FnOnce(
            &MetadataPlan,
            &MetadataToolchain,
            &AtomicBool,
        ) -> Result<Vec<u8>, ResolveError>,
    ) -> Result<ResolvedWorkspace, ResolveError> {
        abort_if_cancelled(cancelled)?;
        let manifest = self.discover_manifest(source)?;
        let plan = self.metadata_plan(&manifest)?;
        let before = self.execution_snapshot(toolchain, cancelled)?;
        if !before.manifests.contains(&manifest) {
            return Err(ResolveError::Changed);
        }
        let bytes = runner(&plan, toolchain, cancelled)?;
        abort_if_cancelled(cancelled)?;
        let result = self.validate_metadata(&manifest, &bytes)?;
        if result
            .manifests
            .iter()
            .chain(&result.dependency_manifests)
            .any(|path| !before.manifests.contains(path))
        {
            return Err(ResolveError::Changed);
        }
        if self.discover_manifest(source)? != manifest
            || self.metadata_plan(&manifest)? != plan
            || self.execution_snapshot(toolchain, cancelled)? != before
        {
            return Err(ResolveError::Changed);
        }
        Ok(result)
    }

    /// Validate a bounded successful response (e.g. from a fake runner). All
    /// metadata paths must stay inside the execution scope. Result
    /// URIs are validated separately with accept_result_path. An inaccessible local
    /// dependency, external member, symlink, or missing target is an error.
    /// This does not establish that Cargo itself never accessed other files.
    pub fn validate_metadata(
        &self,
        manifest: &Path,
        bytes: &[u8],
    ) -> Result<ResolvedWorkspace, ResolveError> {
        if bytes.len() > MAX_METADATA_BYTES {
            return Err(ResolveError::Limit);
        }
        in_scope(manifest, &self.trust_root)?;
        let manifest = canonical_existing(manifest, false)?;
        let mut data: Metadata =
            serde_json::from_slice(bytes).map_err(|_| ResolveError::Metadata)?;
        if data.packages.is_empty()
            || data.packages.len() > MAX_PACKAGES
            || data.workspace_members.len() > MAX_PACKAGES
        {
            return Err(ResolveError::Limit);
        }
        in_scope(&data.workspace_root, &self.trust_root)?;
        data.workspace_root = canonical_existing(&data.workspace_root, true)?;
        in_scope(&data.workspace_root, &self.trust_root)?;
        in_scope(&manifest, &data.workspace_root)?;

        let members: BTreeSet<_> = data.workspace_members.iter().collect();
        if members.len() != data.workspace_members.len() || members.len() != data.packages.len() {
            return Err(ResolveError::Metadata);
        }

        let mut actual = BTreeSet::new();
        let mut manifests = BTreeSet::new();
        let mut dependencies = BTreeSet::new();
        let mut count = 0_usize;
        for pkg in &data.packages {
            if !members.contains(&pkg.id) || !actual.insert(&pkg.id) {
                return Err(ResolveError::Metadata);
            }
            in_scope(&pkg.manifest_path, &data.workspace_root)?;
            let member_manifest = canonical_existing(&pkg.manifest_path, false)?;
            in_scope(&member_manifest, &data.workspace_root)?;
            if member_manifest.file_name().and_then(|n| n.to_str()) != Some("Cargo.toml")
                || !manifests.insert(member_manifest)
            {
                return Err(ResolveError::Metadata);
            }
            count = count
                .saturating_add(pkg.dependencies.len())
                .saturating_add(pkg.targets.len());
            if count > MAX_PATHS {
                return Err(ResolveError::Limit);
            }
            for target in &pkg.targets {
                in_scope(&target.src_path, &self.trust_root)?;
                let target_path = canonical_existing(&target.src_path, false)?;
                in_scope(&target_path, &self.trust_root)?;
            }
            for dep in &pkg.dependencies {
                if let Some(path) = &dep.path {
                    in_scope(path, &self.trust_root)?;
                    let path = canonical_existing(path, true)?;
                    in_scope(&path, &self.trust_root)?;
                    let dep_manifest = canonical_existing(&path.join("Cargo.toml"), false)?;
                    in_scope(&dep_manifest, &self.trust_root)?;
                    dependencies.insert(dep_manifest);
                }
            }
        }
        let workspace_manifest = data.workspace_root.join("Cargo.toml");
        if manifest != workspace_manifest && !manifests.contains(&manifest) {
            return Err(ResolveError::Metadata);
        }
        manifests.insert(workspace_manifest);
        let fingerprint = self.configuration_fingerprint(manifests.iter().chain(&dependencies))?;
        Ok(ResolvedWorkspace {
            workspace_root: data.workspace_root,
            manifests: manifests.into_iter().collect(),
            dependency_manifests: dependencies.into_iter().collect(),
            config_fingerprint: fingerprint,
        })
    }

    /// Byte-derived identity for known configuration paths, including absent
    /// optional files. This intentionally doesn't cache resolved metadata:
    /// workspace globs/new members require a complete inventory generation.
    pub fn configuration_fingerprint<'a>(
        &self,
        manifests: impl IntoIterator<Item = &'a PathBuf>,
    ) -> Result<[u8; 32], ResolveError> {
        let mut paths = BTreeMap::new();
        for manifest in manifests {
            in_scope(manifest, &self.trust_root)?;
            paths.insert(manifest.clone(), true);
            let mut dir = manifest.parent().ok_or(ResolveError::InvalidPath)?;
            loop {
                for name in [
                    "Cargo.lock",
                    ".cargo/config",
                    ".cargo/config.toml",
                    "rust-toolchain",
                    "rust-toolchain.toml",
                    "rust-analyzer.toml",
                    ".rust-analyzer.toml",
                    "rust-project.json",
                ] {
                    paths.entry(dir.join(name)).or_insert(false);
                }
                if paths.len() > MAX_CONFIG_FILES {
                    return Err(ResolveError::Limit);
                }
                if dir == self.trust_root {
                    break;
                }
                dir = dir.parent().ok_or(ResolveError::Outside)?;
            }
        }
        let root = WorktreeRoot::new(&self.trust_root).ok_or(ResolveError::InvalidPath)?;
        let mut digest = Sha256::new();
        let mut total_bytes = 0_usize;
        for (path, required) in paths {
            let relative = path
                .strip_prefix(&self.trust_root)
                .map_err(|_| ResolveError::Outside)?;
            let encoded = relative.as_os_str().as_encoded_bytes();
            digest.update(encoded.len().to_le_bytes());
            digest.update(encoded);
            // Missing optional parent must not conceal a symlink. Check the
            // .cargo directory separately before accepting a missing config.
            for ancestor in path
                .ancestors()
                .skip(1)
                .take_while(|p| *p != self.trust_root)
            {
                match ancestor.symlink_metadata() {
                    Ok(info) if info.is_dir() && !alias(&info) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    _ => return Err(ResolveError::InvalidPath),
                }
            }
            match path.symlink_metadata() {
                Err(e) if !required && e.kind() == io::ErrorKind::NotFound => digest.update([0]),
                Ok(info) if info.is_file() && !alias(&info) => {
                    if path.file_name().and_then(|n| n.to_str()) == Some("rust-project.json") {
                        return Err(ResolveError::Metadata);
                    }
                    let mut file = root.open(relative).ok_or(ResolveError::InvalidPath)?;
                    let before = FileStamp::from_metadata(
                        &file.metadata().map_err(|_| ResolveError::InvalidPath)?,
                    )
                    .map_err(|_| ResolveError::InvalidPath)?;
                    if before.len > MAX_CONFIG_BYTES {
                        return Err(ResolveError::Limit);
                    }
                    let mut bytes = Vec::new();
                    (&mut file)
                        .take(MAX_CONFIG_BYTES + 1)
                        .read_to_end(&mut bytes)
                        .map_err(|_| ResolveError::InvalidPath)?;
                    total_bytes = total_bytes.saturating_add(bytes.len());
                    if bytes.len() as u64 > MAX_CONFIG_BYTES || total_bytes > MAX_TOTAL_CONFIG_BYTES
                    {
                        return Err(ResolveError::Limit);
                    }
                    let final_stamp = FileStamp::from_metadata(
                        &file.metadata().map_err(|_| ResolveError::InvalidPath)?,
                    )
                    .map_err(|_| ResolveError::InvalidPath)?;
                    let reopened = root.open(relative).ok_or(ResolveError::InvalidPath)?;
                    let current = FileStamp::from_metadata(
                        &reopened.metadata().map_err(|_| ResolveError::InvalidPath)?,
                    )
                    .map_err(|_| ResolveError::InvalidPath)?;
                    if before != final_stamp
                        || before != current
                        || before.len != bytes.len() as u64
                    {
                        return Err(ResolveError::InvalidPath);
                    }
                    digest.update([1]);
                    digest.update(bytes.len().to_le_bytes());
                    digest.update(bytes);
                }
                _ => return Err(ResolveError::InvalidPath),
            }
        }
        Ok(digest.finalize().into())
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
static METADATA_ACTIVE: AtomicBool = AtomicBool::new(false);

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct MetadataPermit;

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl MetadataPermit {
    fn acquire() -> Result<Self, ResolveError> {
        METADATA_ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| Self)
            .map_err(|_| ResolveError::Busy)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for MetadataPermit {
    fn drop(&mut self) {
        METADATA_ACTIVE.store(false, Ordering::Release);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct MetadataChild {
    child: Option<std::process::Child>,
    permit: Option<MetadataPermit>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for MetadataChild {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        // Signal the group while we still own an unreaped group leader. This
        // covers cooperative descendants; setsid/daemonisation is not sandboxed.
        if let Some(pid) = i32::try_from(child.id())
            .ok()
            .and_then(rustix::process::Pid::from_raw)
            .filter(|pid| *pid != rustix::process::Pid::INIT)
        {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
        let _ = child.kill();
        if !matches!(child.try_wait(), Ok(Some(_))) {
            let permit = self.permit.take();
            // Keep the global permit while a killed child awaits OS reaping.
            // OS-level uninterruptible I/O cannot be given a hard timeout.
            let _ = std::thread::Builder::new()
                .name("astlens-metadata-reap".into())
                .spawn(move || {
                    let _permit = permit;
                    let _ = child.wait();
                });
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_metadata(
    plan: &MetadataPlan,
    toolchain: &MetadataToolchain,
    cancelled: &AtomicBool,
) -> Result<Vec<u8>, ResolveError> {
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    abort_if_cancelled(cancelled)?;
    let permit = MetadataPermit::acquire()?;
    let deadline = Instant::now() + Duration::from_millis(plan.deadline_ms);
    let toolchain_bin = plan.program.parent().ok_or(ResolveError::InvalidPath)?;
    let path = std::env::join_paths([toolchain_bin]).map_err(|_| ResolveError::InvalidPath)?;
    // Exact argv, explicit environment, no shell interpolation. stderr is
    // suppressed to avoid leaking host/project details and pipe backpressure.
    let child = Command::new(&plan.program)
        .args(&plan.args)
        .current_dir(&plan.cwd)
        .env_clear()
        .env("PATH", path)
        .env("HOME", &toolchain.cargo_home)
        .env("CARGO_HOME", &toolchain.cargo_home)
        .env("RUSTC", &toolchain.rustc)
        .env("CARGO_NET_OFFLINE", "true")
        .env("CARGO_BUILD_JOBS", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|_| ResolveError::Execution)?;
    let mut owned = MetadataChild {
        child: Some(child),
        permit: Some(permit),
    };
    let mut stdout = owned
        .child
        .as_mut()
        .and_then(|c| c.stdout.take())
        .ok_or(ResolveError::Execution)?;
    let flags = fcntl_getfl(&stdout).map_err(|_| ResolveError::Execution)?;
    fcntl_setfl(&stdout, flags | OFlags::NONBLOCK).map_err(|_| ResolveError::Execution)?;
    let mut output = Vec::new();
    let mut buffer = [0_u8; 8192];
    let mut eof = false;
    loop {
        abort_if_cancelled(cancelled)?;
        if Instant::now() >= deadline {
            return Err(ResolveError::Timeout);
        }
        if !eof {
            match stdout.read(&mut buffer) {
                Ok(0) => eof = true,
                Ok(n) => {
                    if n > plan.max_stdout_bytes.saturating_sub(output.len()) {
                        return Err(ResolveError::Limit);
                    }
                    output.extend_from_slice(&buffer[..n]);
                    continue;
                }
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return Err(ResolveError::Execution),
            }
        }
        // Reap only after EOF so timeout/non-cooperative descendants holding
        // the pipe can still be signalled as a group before leader PID reuse.
        if eof {
            use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
            let child = owned.child.as_mut().ok_or(ResolveError::Execution)?;
            let pid = i32::try_from(child.id())
                .ok()
                .and_then(Pid::from_raw)
                .filter(|pid| *pid != Pid::INIT)
                .ok_or(ResolveError::Execution)?;
            let exited = waitid(
                WaitId::Pid(pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
            )
            .map_err(|_| ResolveError::Execution)?;
            if exited.is_some() {
                // Retain the exited group leader's PID until group cleanup;
                // descendants may have closed stdout yet still be running.
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
                let status = child
                    .try_wait()
                    .map_err(|_| ResolveError::Execution)?
                    .ok_or(ResolveError::Execution)?;
                owned.child = None;
                abort_if_cancelled(cancelled)?;
                return if status.success() {
                    Ok(output)
                } else {
                    Err(ResolveError::Execution)
                };
            }
        }
        std::thread::sleep(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(5)),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    struct Fixture {
        _dir: TempDir,
        root: PathBuf,
        source: PathBuf,
        manifest: PathBuf,
        resolver: WorkspaceResolver,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap().join("root");
            fs::create_dir_all(root.join("src")).unwrap();
            let source = root.join("src/lib.rs");
            let manifest = root.join("Cargo.toml");
            let cargo = root.parent().unwrap().join("cargo");
            fs::write(&source, "pub fn example() {}").unwrap();
            fs::write(&manifest, "[package]\nname = 'old'\n").unwrap();
            fs::write(&cargo, "never executed").unwrap();
            let resolver = WorkspaceResolver::new(root.clone(), root.clone(), cargo).unwrap();
            Self {
                _dir: dir,
                root,
                source,
                manifest,
                resolver,
            }
        }

        fn metadata(&self) -> serde_json::Value {
            json!({
                "workspace_root": self.root,
                "workspace_members": ["crate"],
                "packages": [{
                    "id": "crate",
                    "manifest_path": self.manifest,
                    "dependencies": [],
                    "targets": [{"src_path": self.source}]
                }]
            })
        }

        fn validate(&self, data: &serde_json::Value) -> Result<ResolvedWorkspace, ResolveError> {
            self.resolver
                .validate_metadata(&self.manifest, &serde_json::to_vec(data).unwrap())
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn fake_toolchain(f: &Fixture) -> MetadataToolchain {
        let directory = f.root.parent().unwrap();
        let rustc = directory.join("rustc");
        let home = directory.join("cargo-home");
        fs::write(&rustc, "never executed").unwrap();
        fs::create_dir(&home).unwrap();
        MetadataToolchain::new(rustc, home).unwrap()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn checked_exchange_rejects_same_size_manifest_mutation_and_new_members() {
        let f = Fixture::new();
        let toolchain = fake_toolchain(&f);
        let cancelled = AtomicBool::new(false);
        let data = serde_json::to_vec(&f.metadata()).unwrap();
        let verified = f
            .resolver
            .resolve_with(
                &f.source,
                &toolchain,
                &cancelled,
                |_, _, _| Ok(data.clone()),
            )
            .unwrap();
        assert_eq!(verified.workspace_root, f.root);
        let modified = fs::metadata(&f.manifest).unwrap().modified().unwrap();
        let changed = f
            .resolver
            .resolve_with(&f.source, &toolchain, &cancelled, |_, _, _| {
                fs::write(&f.manifest, "[package]\nname = 'new'\n").unwrap();
                fs::File::options()
                    .write(true)
                    .open(&f.manifest)
                    .unwrap()
                    .set_times(fs::FileTimes::new().set_modified(modified))
                    .unwrap();
                Ok(data.clone())
            });
        assert_eq!(changed, Err(ResolveError::Changed));
        let changed = f
            .resolver
            .resolve_with(&f.source, &toolchain, &cancelled, |_, _, _| {
                fs::create_dir(f.root.join("new-member")).unwrap();
                fs::write(
                    f.root.join("new-member/Cargo.toml"),
                    "[package]\nname = 'new'",
                )
                .unwrap();
                Ok(data.clone())
            });
        assert_eq!(changed, Err(ResolveError::Changed));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn checked_exchange_refuses_uninterpreted_config_before_launch() {
        let f = Fixture::new();
        let toolchain = fake_toolchain(&f);
        fs::create_dir(f.root.join(".cargo")).unwrap();
        fs::write(
            f.root.join(".cargo/config.toml"),
            "[build]\nrustc-wrapper = '/outside'",
        )
        .unwrap();
        assert_eq!(
            f.resolver
                .resolve_with(&f.source, &toolchain, &AtomicBool::new(false), |_, _, _| {
                    panic!("must not launch with unsupported config")
                }),
            Err(ResolveError::Unsupported)
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn bounded_process_rejects_oversized_output_and_timeout() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new();
        let toolchain = fake_toolchain(&f);
        // This private runner fixture does not call the host's Cargo or
        // rustc. Production argv can only be constructed by the resolver.
        let script = f.resolver.cargo.clone();
        fs::write(&script, "#!/bin/sh\nprintf 12345\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let mut plan = f.resolver.metadata_plan(&f.manifest).unwrap();
        plan.max_stdout_bytes = 4;
        let cancelled = AtomicBool::new(false);
        assert_eq!(
            run_metadata(&plan, &toolchain, &cancelled),
            Err(ResolveError::Limit)
        );
        // An asynchronously reaping killed process retains the permit.
        let wait = Instant::now() + Duration::from_secs(2);
        while METADATA_ACTIVE.load(Ordering::Acquire) && Instant::now() < wait {
            std::thread::sleep(Duration::from_millis(5));
        }
        fs::write(&script, "#!/bin/sh\nwhile :; do :; done\n").unwrap();
        plan.deadline_ms = 50;
        assert_eq!(
            run_metadata(&plan, &toolchain, &cancelled),
            Err(ResolveError::Timeout)
        );
        cancelled.store(true, Ordering::Release);
        assert_eq!(
            run_metadata(&plan, &toolchain, &cancelled),
            Err(ResolveError::Cancelled)
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    #[ignore = "requires explicit approved toolchain and pinned disposable workspace"]
    fn live_bounded_workspace_resolver() {
        let root = std::fs::canonicalize(
            std::env::var_os("ASTLENS_METADATA_CORPUS").expect("ASTLENS_METADATA_CORPUS"),
        )
        .unwrap();
        let source = root
            .join(std::env::var_os("ASTLENS_METADATA_SOURCE").expect("ASTLENS_METADATA_SOURCE"));
        let cargo = PathBuf::from(
            std::env::var_os("ASTLENS_METADATA_CARGO").expect("ASTLENS_METADATA_CARGO"),
        );
        let rustc = PathBuf::from(
            std::env::var_os("ASTLENS_METADATA_RUSTC").expect("ASTLENS_METADATA_RUSTC"),
        );
        let home = std::fs::canonicalize(
            std::env::var_os("ASTLENS_METADATA_HOME").expect("ASTLENS_METADATA_HOME"),
        )
        .unwrap();
        let resolver = WorkspaceResolver::new(root.clone(), root.clone(), cargo).unwrap();
        let tools = MetadataToolchain::new(rustc, home).unwrap();
        let t = Instant::now();
        let result = resolver
            .resolve(&source, &tools, &AtomicBool::new(false))
            .unwrap();
        assert_eq!(result.workspace_root, root);
        assert!(result.manifests.len() > 1);
        println!(
            "METADATA_BENCH manifests={} dependencies={} ms={:.2}",
            result.manifests.len(),
            result.dependency_manifests.len(),
            t.elapsed().as_secs_f64() * 1000.0
        );
    }

    #[test]
    fn discovers_nearest_manifest_within_explicit_scope() {
        let f = Fixture::new();
        assert_eq!(f.resolver.discover_manifest(&f.source).unwrap(), f.manifest);
        let nested = f.root.join("member");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("Cargo.toml"), "").unwrap();
        let file = nested.join("main.rs");
        fs::write(&file, "").unwrap();
        assert_eq!(
            f.resolver.discover_manifest(&file).unwrap(),
            nested.join("Cargo.toml")
        );
        fs::remove_file(&f.manifest).unwrap();
        fs::write(f.root.parent().unwrap().join("Cargo.toml"), "").unwrap();
        assert_eq!(
            f.resolver.discover_manifest(&f.source),
            Err(ResolveError::NoManifest)
        );
    }

    #[test]
    fn validates_fake_metadata_and_rejects_outside_results() {
        let f = Fixture::new();
        let mut data = f.metadata();
        assert_eq!(
            f.validate(&data).unwrap().manifests,
            vec![f.manifest.clone()]
        );
        data["packages"][0]["dependencies"] = json!([{"path": f.root.parent().unwrap()}]);
        assert_eq!(f.validate(&data), Err(ResolveError::Outside));
        data = f.metadata();
        data["workspace_root"] = json!(f.root.parent().unwrap());
        assert_eq!(f.validate(&data), Err(ResolveError::Outside));
        data = f.metadata();
        data["workspace_members"] = json!(["different"]);
        assert_eq!(f.validate(&data), Err(ResolveError::Metadata));
        assert_eq!(
            f.resolver
                .validate_metadata(&f.manifest, &vec![0; MAX_METADATA_BYTES + 1]),
            Err(ResolveError::Limit)
        );
    }

    #[test]
    fn known_config_fingerprint_uses_bytes_and_detects_new_config() {
        let f = Fixture::new();
        let before = f.validate(&f.metadata()).unwrap().config_fingerprint;
        let modified = fs::metadata(&f.manifest).unwrap().modified().unwrap();
        fs::write(&f.manifest, "[package]\nname = 'new'\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&f.manifest)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
        let after = f.validate(&f.metadata()).unwrap().config_fingerprint;
        assert_ne!(before, after);
        fs::create_dir(f.root.join(".cargo")).unwrap();
        fs::write(f.root.join(".cargo/config.toml"), "[net]\noffline = true").unwrap();
        assert_ne!(after, f.validate(&f.metadata()).unwrap().config_fingerprint);
    }

    #[test]
    fn external_cargo_config_prevents_metadata_plan() {
        let f = Fixture::new();
        let external = f.root.parent().unwrap().join(".cargo");
        fs::create_dir(&external).unwrap();
        fs::write(external.join("config.toml"), "[net]\noffline = false").unwrap();
        assert_eq!(
            f.resolver.metadata_plan(&f.manifest),
            Err(ResolveError::Outside)
        );
    }

    #[test]
    fn result_scope_cannot_expand_trust_root() {
        let f = Fixture::new();
        assert!(matches!(
            WorkspaceResolver::new(
                f.root.clone(),
                f.root.parent().unwrap().to_owned(),
                f.resolver.cargo.clone()
            ),
            Err(ResolveError::Outside)
        ));
    }

    #[test]
    fn scoped_query_can_reuse_broader_explicit_workspace_but_not_external_results() {
        let f = Fixture::new();
        let scoped =
            WorkspaceResolver::new(f.root.clone(), f.root.join("src"), f.resolver.cargo.clone())
                .unwrap();
        let outside_scope = f.root.join("other.rs");
        fs::write(&outside_scope, "").unwrap();
        assert_eq!(scoped.discover_manifest(&f.source).unwrap(), f.manifest);
        assert_eq!(
            scoped
                .validate_metadata(&f.manifest, &serde_json::to_vec(&f.metadata()).unwrap())
                .unwrap()
                .workspace_root,
            f.root
        );
        assert_eq!(scoped.accept_result_path(&f.source).unwrap(), f.source);
        assert_eq!(
            scoped.accept_result_path(&outside_scope),
            Err(ResolveError::Outside)
        );
    }

    #[test]
    fn ancestor_manifest_blocks_predictably_wider_metadata_execution() {
        let f = Fixture::new();
        fs::write(f.root.parent().unwrap().join("Cargo.toml"), "[workspace]\n").unwrap();
        assert_eq!(
            f.resolver.metadata_plan(&f.manifest),
            Err(ResolveError::Outside)
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn rejects_unrepresentable_file_uri() {
        #[cfg(target_os = "macos")]
        use rustix::io::Errno;
        use std::os::unix::ffi::OsStringExt;
        let f = Fixture::new();
        let path = f.root.join(std::ffi::OsString::from_vec(vec![0xff]));
        // Invalid UTF-8 cannot represent a file URI, regardless of whether
        // the filesystem allows creating such a filename. macOS may reject
        // invalid UTF-8 directory entries with EILSEQ.
        assert_eq!(super::super::position::path_to_file_uri(&path), None);
        match fs::write(&path, "") {
            Ok(()) => {}
            #[cfg(target_os = "macos")]
            Err(error) if error.raw_os_error() == Some(Errno::ILSEQ.raw_os_error()) => {}
            Err(error) => panic!("unexpected invalid-filename creation error: {error}"),
        }
        assert_eq!(
            f.resolver.accept_result_path(&path),
            Err(ResolveError::InvalidPath)
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn rejects_even_internal_aliases() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        symlink(f.root.join("src"), f.root.join("alias")).unwrap();
        assert_eq!(
            f.resolver.discover_manifest(&f.root.join("alias/lib.rs")),
            Err(ResolveError::InvalidPath)
        );
        let mut data = f.metadata();
        data["packages"][0]["targets"][0]["src_path"] = json!(f.root.join("alias/lib.rs"));
        assert_eq!(f.validate(&data), Err(ResolveError::InvalidPath));
        symlink(f.root.join("src"), f.root.join(".cargo")).unwrap();
        assert_eq!(f.validate(&f.metadata()), Err(ResolveError::InvalidPath));
    }
}
