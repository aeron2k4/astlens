//! Two-level parse cache.
//!
//! 1. In memory: files are parsed on first request and served from memory
//!    only after verifying source bytes. Even Unix inode/ctime/mtime can
//!    collide during rapid rewrites on some filesystems.
//! 2. On disk (optional): a [`PersistentStore`] backed by LMDB (memory-mapped
//!    via `heed`), in a directory of its own per version of the stored
//!    format, keeps parse results across restarts, keyed by absolute path
//!    and validated by the file's git blob hash, so an unchanged file is never
//!    re-parsed even after the server restarts or the mtime is touched.
//!
//! Writes to the store are buffered and committed in bounded batches, or by
//! [`ParseCache::flush`], so searches amortize fsync without retaining every parse.
//!
//! Beside the parsed files, the cache keeps each file's [`SymbolNames`] under
//! a budget of their own, a fraction of the size, so symbol search over a
//! tree too large for the file budget still runs from memory.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use heed::types::Bytes;
use heed::{Database, Env, EnvOpenOptions};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::ast::parser::{self, Lang, ParseError, ParsedFile};
use crate::git;
use crate::index::map::RankCache;
use crate::index::names::SymbolNames;
use crate::index::stamp::FileStamp;
use crate::index::store_format;

/// Changes with the crate version so stale formats or grammar changes never
/// leak into results. Bump the `-s` suffix whenever [`ParsedFile`]'s stored
/// format or a symbol query changes between releases.
const DB_NAME: &str = concat!("parsed-v", env!("CARGO_PKG_VERSION"), "-s28");
/// Every store directory starts with this prefix.
const DB_PREFIX: &str = "parsed-v";
/// The files of an LMDB environment.
const ENV_FILES: [&str; 2] = ["data.mdb", "lock.mdb"];
/// How long the store of another version goes unwritten before it is removed.
const STALE_AFTER: Duration = Duration::from_secs(14 * 24 * 60 * 60);
const MAP_SIZE: usize = 1 << 30;
/// Pending writes that trigger an automatic flush.
const FLUSH_THRESHOLD: usize = 512;
/// Cap retained parse results even when the cache has a large memory budget.
const MAX_PENDING_BYTES: usize = 8 << 20;

#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    #[error("cannot read {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{0} is not a regular file")]
    NotAFile(PathBuf),
    #[error("{path} is {len} bytes, above the {max} byte limit")]
    TooLarge { path: PathBuf, len: u64, max: u64 },
    #[error("{0} is not valid UTF-8")]
    NotUtf8(PathBuf),
    #[error(transparent)]
    Parse(#[from] ParseError),
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("cannot create cache directory {path}: {source}")]
    Dir {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error(transparent)]
    Lmdb(#[from] heed::Error),
}

/// What the store keeps per file: the blob hash that validates it, a header
/// for the flags JSON would otherwise have to hold, and the compact parse.
/// It borrows its bytes, so a read can check the hash in place and only
/// decode an entry that is still valid.
#[derive(Debug, PartialEq, Eq)]
struct Stored<'a> {
    blob: &'a str,
    lang: Lang,
    has_errors: bool,
    incomplete: bool,
    parsed: &'a [u8],
}

/// The bytes of the header: the language, a byte of flags and the length of
/// the blob hash that follows it.
const HEADER_BYTES: usize = 3;

impl<'a> Stored<'a> {
    /// The header, then the bytes of the blob hash, then the bytes of
    /// [`store_format`].
    fn encode(&self) -> Vec<u8> {
        // A blob hash is 40 or 64 bytes. A longer one is cut, which can only
        // make the entry miss, never match another blob.
        let blob = &self.blob.as_bytes()[..self.blob.len().min(u8::MAX as usize)];
        let mut out = Vec::with_capacity(HEADER_BYTES + blob.len() + self.parsed.len());
        out.push(self.lang.index() as u8);
        out.push(u8::from(self.has_errors) | u8::from(self.incomplete) << 1);
        out.push(blob.len() as u8);
        out.extend_from_slice(blob);
        out.extend_from_slice(self.parsed);
        out
    }

    /// None when `bytes` is too short or holds an unknown language or a
    /// hash that is not text, which the caller treats as a miss.
    fn decode(bytes: &'a [u8]) -> Option<Self> {
        let (&[lang, flags, hash_len], rest) = bytes.split_first_chunk::<HEADER_BYTES>()?;
        let (hash, parsed) = rest.split_at_checked(hash_len as usize)?;
        Some(Stored {
            blob: std::str::from_utf8(hash).ok()?,
            lang: Lang::from_index(lang as usize)?,
            has_errors: flags & 1 != 0,
            incomplete: flags & 2 != 0,
            parsed,
        })
    }
}

/// Persistent, memory-mapped store of parse results. Clones share the same
/// environment.
#[derive(Clone)]
pub struct PersistentStore {
    env: Env,
    db: Database<Bytes, Bytes>,
}

impl PersistentStore {
    pub fn open(dir: &Path) -> Result<Self, StoreError> {
        Self::open_sized(dir, MAP_SIZE)
    }

    fn open_sized(dir: &Path, map_size: usize) -> Result<Self, StoreError> {
        let own = dir.join(DB_NAME);
        std::fs::create_dir_all(&own).map_err(|source| StoreError::Dir {
            path: own.clone(),
            source,
        })?;
        Self::remove_stale(dir, SystemTime::now());
        // SAFETY: the map is only accessed through heed transactions and the
        // files are never modified other than through LMDB, which handles
        // multi-process locking itself. Opening the same path more than once
        // per process is supported by heed.
        let env = unsafe { EnvOpenOptions::new().map_size(map_size).open(&own)? };
        let mut wtxn = env.write_txn()?;
        let db = env.create_database(&mut wtxn, None)?;
        wtxn.commit()?;
        Ok(PersistentStore { env, db })
    }

    /// Remove the stores other versions left in `dir`, so they do not take
    /// up disk for good. Each version keeps its own environment, in a
    /// directory named after it, and a server of another version may be
    /// running on one right now: it is removed only once nothing was written
    /// to it for [`STALE_AFTER`] before `now`. Two versions used side by side
    /// therefore never remove each other's results. What cannot be removed is
    /// left for the next start.
    fn remove_stale(dir: &Path, now: SystemTime) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let path = entry.path();
            // Up to 0.5.2 one environment in `dir` itself held a database
            // per version, each start dropping those of the others.
            if ENV_FILES.contains(&&*name) {
                if path.is_file() {
                    tracing::info!(path = %path.display(), "removing parse store of an earlier layout");
                    let _ = std::fs::remove_file(&path);
                }
                continue;
            }
            if !name.starts_with(DB_PREFIX) || name == DB_NAME || !path.is_dir() {
                continue;
            }
            let written = ENV_FILES
                .iter()
                .filter_map(|file| std::fs::metadata(path.join(file)).ok()?.modified().ok())
                .max();
            let idle = written.is_none_or(|at| {
                now.duration_since(at)
                    .is_ok_and(|unused| unused > STALE_AFTER)
            });
            if idle {
                tracing::info!(%name, "removing parse store from another version");
                let _ = std::fs::remove_dir_all(&path);
            }
        }
    }

    fn key(path: &Path) -> &[u8] {
        path.as_os_str().as_encoded_bytes()
    }

    /// Stored parse for `path` if its blob hash still matches. Any storage
    /// or decoding problem is treated as a miss.
    fn load(&self, path: &Path, blob: &str) -> Option<ParsedFile> {
        let read = || -> Result<Option<ParsedFile>, StoreError> {
            let rtxn = self.env.read_txn()?;
            // The hash is compared on the mapped bytes, so a stale entry is
            // neither copied nor decoded.
            let Some(stored) = self
                .db
                .get(&rtxn, Self::key(path))?
                .and_then(Stored::decode)
                .filter(|stored| stored.blob == blob)
            else {
                return Ok(None);
            };
            match store_format::decode(
                stored.parsed,
                stored.lang,
                stored.has_errors,
                stored.incomplete,
            ) {
                Ok(parsed) => Ok(Some(parsed)),
                Err(err) => {
                    tracing::debug!(%err, path = %path.display(), "ignoring stored parse");
                    Ok(None)
                }
            }
        };
        read().unwrap_or_else(|err| {
            tracing::warn!(%err, "parse store read failed");
            None
        })
    }

    /// Persist a batch. The store is only a cache, so once real usage passes
    /// 3/4 of the map it is wiped (which also drops entries of deleted
    /// files). Clearing early matters: LMDB cannot reuse the pages freed by
    /// the clear until a later transaction, so the next write needs headroom.
    fn save(&self, items: &[(PathBuf, String, Arc<CachedFile>)]) -> Result<(), StoreError> {
        let map_size = self.env.info().map_size as u64;
        if self.env.non_free_pages_size()? > map_size / 4 * 3 {
            self.clear()?;
        }
        match self.write_batch(items) {
            Err(StoreError::Lmdb(heed::Error::Mdb(heed::MdbError::MapFull))) => {
                self.clear()?;
                self.write_batch(items)
            }
            other => other,
        }
    }

    /// Delete entries for files under `root` that no longer exist, so
    /// deleted and renamed files do not keep their results until the store
    /// fills up. Returns the number of entries removed. Paths that are not
    /// valid UTF-8 are left alone.
    pub fn prune_missing(&self, root: &Path) -> Result<usize, StoreError> {
        // Keys are the bytes of whichever `PathBuf` the caller holds, so the
        // workspace may have been opened as `C:/ws` or `C:\ws`: strip any
        // trailing separator and scan both `/` and `\` prefixes.
        let mut base = Self::key(root);
        while let Some((&last, rest)) = base.split_last() {
            if last == b'/' || last == b'\\' {
                base = rest;
            } else {
                break;
            }
        }
        let prefixes = [[base, b"/"].concat(), [base, b"\\"].concat()];
        let mut missing: Vec<Vec<u8>> = {
            let rtxn = self.env.read_txn()?;
            let mut missing = Vec::new();
            for prefix in &prefixes {
                for item in self.db.prefix_iter(&rtxn, prefix)? {
                    let (key, _) = item?;
                    if std::str::from_utf8(key).is_ok_and(|p| !Path::new(p).exists()) {
                        missing.push(key.to_vec());
                    }
                }
            }
            missing
        };
        missing.sort_unstable();
        missing.dedup();
        if missing.is_empty() {
            return Ok(0);
        }
        let mut wtxn = self.env.write_txn()?;
        for key in &missing {
            self.db.delete(&mut wtxn, key)?;
        }
        wtxn.commit()?;
        Ok(missing.len())
    }

    fn clear(&self) -> Result<(), StoreError> {
        tracing::info!("parse store nearly full, clearing it");
        let mut wtxn = self.env.write_txn()?;
        self.db.clear(&mut wtxn)?;
        wtxn.commit()?;
        Ok(())
    }

    fn write_batch(&self, items: &[(PathBuf, String, Arc<CachedFile>)]) -> Result<(), StoreError> {
        let mut wtxn = self.env.write_txn()?;
        for (path, blob, file) in items {
            let parsed = store_format::encode(&file.parsed);
            let stored = Stored {
                blob,
                lang: file.parsed.lang,
                has_errors: file.parsed.has_errors,
                incomplete: file.parsed.incomplete,
                parsed: &parsed,
            };
            self.db.put(&mut wtxn, Self::key(path), &stored.encode())?;
        }
        wtxn.commit()?;
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CacheStats {
    pub memory_hits: u64,
    pub store_hits: u64,
    pub parses: u64,
}

#[derive(Default)]
struct Counters {
    memory_hits: AtomicU64,
    store_hits: AtomicU64,
    parses: AtomicU64,
}

#[derive(Debug)]
pub struct CachedFile {
    pub source: String,
    pub parsed: ParsedFile,
}

impl CachedFile {
    /// Approximate heap size, for the memory budget.
    fn weight(&self) -> usize {
        const SYMBOL_OVERHEAD: usize = 160;
        let symbols: usize = self
            .parsed
            .symbols
            .iter()
            .map(|s| SYMBOL_OVERHEAD + s.name.len() + s.signature.len())
            .sum();
        self.source.len() + self.parsed.idents.len() * 4 + symbols
    }
}

struct Entry {
    stamp: FileStamp,
    last_used: AtomicU64,
    weight: usize,
    file: Arc<CachedFile>,
}

struct NamesEntry {
    stamp: FileStamp,
    weight: usize,
    names: Arc<SymbolNames>,
    digest: [u8; 32],
}

/// Default memory budget for cached files: enough for the 82 MB Go standard
/// library, so a workspace-wide search does not evict what it just parsed.
pub const DEFAULT_MAX_BYTES: usize = 512 << 20;

#[derive(Default)]
struct PendingWrites {
    items: Vec<(PathBuf, String, Arc<CachedFile>)>,
    bytes: usize,
}

impl PendingWrites {
    // Keep the pending mutex locked through persistence: detached batches could
    // otherwise retain an unbounded number of evicted files during slow writes.
    fn flush(&mut self, store: &PersistentStore) {
        if self.items.is_empty() {
            return;
        }
        if let Err(err) = store.save(&self.items) {
            tracing::warn!(%err, count = self.items.len(), "failed to persist parse results");
        }
        self.items.clear();
        self.bytes = 0;
    }
}

pub struct ParseCache {
    inventory: crate::git::inventory::FileInventory,
    entries: RwLock<HashMap<PathBuf, Entry>>,
    clock: AtomicU64,
    max_entries: usize,
    max_bytes: usize,
    /// Sum of the weights of `entries`; changed only under its write lock.
    used_bytes: AtomicU64,
    max_file_bytes: u64,
    store: Option<PersistentStore>,
    pending: Mutex<PendingWrites>,
    counters: Counters,
    names: RwLock<HashMap<PathBuf, NamesEntry>>,
    /// Sum of the weights of `names`; changed only under its write lock.
    names_bytes: AtomicU64,
    map_cache: RankCache,
}

impl Default for ParseCache {
    fn default() -> Self {
        Self::new(usize::MAX, 2 * 1024 * 1024)
    }
}

impl ParseCache {
    pub fn new(max_entries: usize, max_file_bytes: u64) -> Self {
        ParseCache {
            inventory: crate::git::inventory::FileInventory::default(),
            entries: RwLock::new(HashMap::new()),
            clock: AtomicU64::new(0),
            max_entries: max_entries.max(1),
            max_bytes: DEFAULT_MAX_BYTES,
            used_bytes: AtomicU64::new(0),
            max_file_bytes,
            store: None,
            pending: Mutex::new(PendingWrites::default()),
            counters: Counters::default(),
            names: RwLock::new(HashMap::new()),
            names_bytes: AtomicU64::new(0),
            map_cache: RankCache::default(),
        }
    }

    /// Memory [`SymbolNames`] may take out of the budget: half of it, which
    /// holds the names of a tree about ten times larger than the files that
    /// fit in the other half.
    fn max_names_bytes(&self) -> usize {
        self.max_bytes / 2
    }

    /// Memory left for cached files once the names have theirs.
    fn max_file_cache_bytes(&self) -> usize {
        self.max_bytes
            .saturating_sub(self.names_bytes.load(Ordering::Relaxed) as usize)
    }

    /// Keep cached files and symbol names within about `max_bytes` of memory,
    /// evicting the least recently used files beyond that.
    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Approximate memory held by cached files.
    pub fn used_bytes(&self) -> usize {
        self.used_bytes.load(Ordering::Relaxed) as usize
    }

    /// Back this cache with a persistent store.
    pub fn with_store(mut self, store: PersistentStore) -> Self {
        self.store = Some(store);
        self
    }

    /// List paths with conservative file inventory reuse, independent of parse data.
    pub fn list_inventory(&self, dir: &Path, limit: usize) -> Vec<PathBuf> {
        self.inventory.list(dir, limit)
    }

    pub fn inventory_stats(&self) -> crate::git::inventory::InventoryStats {
        self.inventory.stats()
    }

    /// (hits, builds) of the bounded map ranking cache.
    pub fn map_stats(&self) -> (u64, u64) {
        self.map_cache.stats()
    }

    pub(crate) fn map_cache(&self) -> &RankCache {
        &self.map_cache
    }

    pub(crate) fn map_cache_budget(&self) -> usize {
        (self.max_bytes / 16).min(32 << 20)
    }

    pub fn stats(&self) -> CacheStats {
        let c = &self.counters;
        CacheStats {
            memory_hits: c.memory_hits.load(Ordering::Relaxed),
            store_hits: c.store_hits.load(Ordering::Relaxed),
            parses: c.parses.load(Ordering::Relaxed),
        }
    }

    /// Commit buffered parse results to the persistent store, if any.
    pub fn flush(&self) {
        if let Some(store) = &self.store
            && let Ok(mut pending) = self.pending.lock()
        {
            pending.flush(store);
        }
    }

    fn queue_write(&self, path: &Path, blob: String, file: &Arc<CachedFile>) {
        let Some(store) = &self.store else {
            return;
        };
        let Ok(mut pending) = self.pending.lock() else {
            return;
        };
        // Pending Arcs can outlive LRU eviction. Bound that extra retention to
        // 1/8 of the cache budget, with an absolute cap for large caches.
        let budget = (self.max_bytes / 8).clamp(1, MAX_PENDING_BYTES);
        let weight = file
            .weight()
            .saturating_add(path.as_os_str().len())
            .saturating_add(blob.len());
        if pending.bytes.saturating_add(weight) > budget {
            pending.flush(store);
        }
        pending
            .items
            .push((path.to_path_buf(), blob, Arc::clone(file)));
        pending.bytes = pending.bytes.saturating_add(weight);
        // A single oversized parse is persisted synchronously, never left
        // buffered. All writes stay serialized under the pending mutex.
        if pending.bytes >= budget || pending.items.len() >= FLUSH_THRESHOLD {
            pending.flush(store);
        }
    }

    pub fn len(&self) -> usize {
        self.entries.read().map(|e| e.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Forget the in-memory entry for `path`, e.g. after writing to it, so a
    /// rewrite that keeps the same size and mtime is never served stale.
    pub fn invalidate(&self, path: &Path) {
        if let Ok(mut entries) = self.entries.write()
            && let Some(old) = entries.remove(path)
        {
            self.used_bytes
                .fetch_sub(old.weight as u64, Ordering::Relaxed);
        }
        if let Ok(mut names) = self.names.write()
            && let Some(old) = names.remove(path)
        {
            self.names_bytes
                .fetch_sub(old.weight as u64, Ordering::Relaxed);
        }
    }

    /// The symbol names of `path`, from memory after verifying source bytes.
    /// Once the names
    /// budget is full, the names of further files are not kept: a search that
    /// walks more files than fit then still finds the first ones in memory,
    /// where evicting the oldest would leave it none.
    pub fn symbol_names(&self, path: &Path) -> Result<Arc<SymbolNames>, CacheError> {
        let observed = stat(path)?;
        let (stamp, bytes) = self.read_source(path, observed)?;
        Ok(self.names_from_read(path, stamp, bytes, false)?.0)
    }

    /// Map rank reuse requires content identity, not just metadata: external
    /// edits may preserve size/mtime and unusual filesystems can have weak
    /// stamps. Consume the already-open, confined source handle.
    pub(crate) fn verified_symbol_names(
        &self,
        path: &Path,
        source: std::fs::File,
    ) -> Result<(Arc<SymbolNames>, [u8; 32]), CacheError> {
        let (stamp, bytes) = self.read_open_source(path, source)?;
        self.names_from_read(path, stamp, bytes, true)
    }

    fn names_from_read(
        &self,
        path: &Path,
        stamp: FileStamp,
        bytes: Vec<u8>,
        retry_incomplete: bool,
    ) -> Result<(Arc<SymbolNames>, [u8; 32]), CacheError> {
        let digest = content_digest(&bytes);
        let cached = self.names.read().ok().and_then(|names| {
            names
                .get(path)
                .filter(|entry| {
                    entry.digest == digest && (!retry_incomplete || !entry.names.incomplete())
                })
                .map(|entry| (entry.stamp, Arc::clone(&entry.names)))
        });
        if let Some((old, names)) = cached {
            if old != stamp
                && let Ok(mut map) = self.names.write()
                && let Some(entry) = map.get_mut(path)
                && Arc::ptr_eq(&entry.names, &names)
            {
                entry.stamp = stamp;
            }
            self.counters.memory_hits.fetch_add(1, Ordering::Relaxed);
            return Ok((names, digest));
        }
        let file = self.file_from_read(path, stamp, bytes, retry_incomplete)?;
        Ok((self.remember_names(path, stamp, &file, digest), digest))
    }

    /// Re-read a file selected for map rendering so candidates are not paired
    /// with another version of the source.
    pub(crate) fn get_verified(
        &self,
        path: &Path,
        source: std::fs::File,
    ) -> Result<Arc<CachedFile>, CacheError> {
        let (stamp, bytes) = self.read_open_source(path, source)?;
        self.file_from_read(path, stamp, bytes, true)
    }

    fn remember_names(
        &self,
        path: &Path,
        stamp: FileStamp,
        file: &CachedFile,
        digest: [u8; 32],
    ) -> Arc<SymbolNames> {
        let names = Arc::new(SymbolNames::new(&file.parsed, &file.source));
        if let Ok(mut map) = self.names.write() {
            if let Some(old) = map.remove(path) {
                self.names_bytes
                    .fetch_sub(old.weight as u64, Ordering::Relaxed);
            }
            let weight = names.weight();
            let used = self.names_bytes.load(Ordering::Relaxed) as usize;
            if used + weight <= self.max_names_bytes() {
                self.names_bytes.fetch_add(weight as u64, Ordering::Relaxed);
                map.insert(
                    path.to_path_buf(),
                    NamesEntry {
                        stamp,
                        weight,
                        names: Arc::clone(&names),
                        digest,
                    },
                );
            }
        }
        names
    }

    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed)
    }

    /// Parsed contents of `path`, served from cache when still fresh.
    pub fn get(&self, path: &Path) -> Result<Arc<CachedFile>, CacheError> {
        let observed = stat(path)?;
        let (stamp, bytes) = self.read_source(path, observed)?;
        self.file_from_read(path, stamp, bytes, false)
    }

    fn read_source(
        &self,
        path: &Path,
        observed: FileStamp,
    ) -> Result<(FileStamp, Vec<u8>), CacheError> {
        let io_err = |source| CacheError::Io {
            path: path.to_path_buf(),
            source,
        };
        // Check the path before opening, preserving the original non-file and size checks.
        if observed.len > self.max_file_bytes {
            return Err(CacheError::TooLarge {
                path: path.to_path_buf(),
                len: observed.len,
                max: self.max_file_bytes,
            });
        }
        let file = std::fs::File::open(path).map_err(io_err)?;
        self.read_open_source(path, file)
    }

    /// Read an already-open, confined regular file; the path is only its
    /// cache identity and for errors, never reopened here.
    fn read_open_source(
        &self,
        path: &Path,
        file: std::fs::File,
    ) -> Result<(FileStamp, Vec<u8>), CacheError> {
        use std::io::Read as _;
        let io_err = |source| CacheError::Io {
            path: path.to_path_buf(),
            source,
        };
        let meta = file.metadata().map_err(io_err)?;
        if !meta.is_file() {
            return Err(CacheError::NotAFile(path.to_path_buf()));
        }
        let stamp = FileStamp::from_metadata(&meta).map_err(io_err)?;
        if stamp.len > self.max_file_bytes {
            return Err(CacheError::TooLarge {
                path: path.to_path_buf(),
                len: stamp.len,
                max: self.max_file_bytes,
            });
        }
        let cap = (stamp.len as usize).min((self.max_file_bytes as usize).saturating_add(1));
        let mut bytes = Vec::with_capacity(cap);
        (&file)
            .take(self.max_file_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(io_err)?;
        if bytes.len() as u64 > self.max_file_bytes {
            return Err(CacheError::TooLarge {
                path: path.to_path_buf(),
                len: bytes.len() as u64,
                max: self.max_file_bytes,
            });
        }
        let after = FileStamp::from_metadata(&file.metadata().map_err(io_err)?).map_err(io_err)?;
        if stamp != after || stamp.len != bytes.len() as u64 {
            return Err(io_err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "file changed while reading",
            )));
        }
        Ok((stamp, bytes))
    }

    fn file_from_read(
        &self,
        path: &Path,
        stamp: FileStamp,
        bytes: Vec<u8>,
        retry_incomplete: bool,
    ) -> Result<Arc<CachedFile>, CacheError> {
        let cached = self.entries.read().ok().and_then(|entries| {
            entries
                .get(path)
                .filter(|entry| {
                    (!retry_incomplete || !entry.file.parsed.incomplete)
                        && entry.file.source.as_bytes() == bytes
                })
                .map(|entry| {
                    entry.last_used.store(self.tick(), Ordering::Relaxed);
                    (entry.stamp, Arc::clone(&entry.file))
                })
        });
        if let Some((old, file)) = cached {
            if old != stamp
                && let Ok(mut entries) = self.entries.write()
                && let Some(entry) = entries.get_mut(path)
                && Arc::ptr_eq(&entry.file, &file)
            {
                entry.stamp = stamp;
            }
            self.counters.memory_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(file);
        }
        let blob = self.store.as_ref().map(|_| git::blob_hash(&bytes));
        let source = String::from_utf8(bytes).map_err(|_| CacheError::NotUtf8(path.into()))?;

        let stored = match (&self.store, &blob) {
            (Some(store), Some(blob)) => store.load(path, blob),
            _ => None,
        };
        let file = match stored {
            Some(parsed) => {
                self.counters.store_hits.fetch_add(1, Ordering::Relaxed);
                Arc::new(CachedFile { source, parsed })
            }
            None => {
                let parsed = parser::parse_path(path, &source)?;
                self.counters.parses.fetch_add(1, Ordering::Relaxed);
                if parsed.has_errors {
                    tracing::debug!(path = %path.display(), "parsed with syntax errors");
                }
                let file = Arc::new(CachedFile { source, parsed });
                // A timeout depends on the machine and its load, not on the
                // content, so the next session gets another try.
                if let Some(blob) = blob
                    && !file.parsed.incomplete
                {
                    self.queue_write(path, blob, &file);
                }
                file
            }
        };

        if let Ok(mut entries) = self.entries.write() {
            let weight = file.weight();
            if let Some(old) = entries.remove(path) {
                self.used_bytes
                    .fetch_sub(old.weight as u64, Ordering::Relaxed);
            }
            self.make_room(&mut entries, weight);
            self.used_bytes.fetch_add(weight as u64, Ordering::Relaxed);
            entries.insert(
                path.to_path_buf(),
                Entry {
                    stamp,
                    last_used: AtomicU64::new(self.tick()),
                    weight,
                    file: Arc::clone(&file),
                },
            );
        }
        Ok(file)
    }
}

/// Fingerprint exactly the bytes used to construct a parsed entry.
pub(crate) fn content_digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

impl Drop for ParseCache {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Size and modification time of `path`, which must be a regular file:
/// reading a FIFO would block until something writes to it.
fn stat(path: &Path) -> Result<FileStamp, CacheError> {
    let io_err = |source| CacheError::Io {
        path: path.to_path_buf(),
        source,
    };
    let meta = std::fs::metadata(path).map_err(io_err)?;
    if !meta.is_file() {
        return Err(CacheError::NotAFile(path.to_path_buf()));
    }
    FileStamp::from_metadata(&meta).map_err(io_err)
}

impl ParseCache {
    /// Evict the least recently used entries until one of `incoming` bytes
    /// fits. Past the budget, it evicts down to 7/8 of it at once: a search
    /// walking more files than fit would otherwise scan the whole map for
    /// every file it adds, under the write lock.
    fn make_room(&self, entries: &mut HashMap<PathBuf, Entry>, incoming: usize) {
        let over = |entries: &HashMap<PathBuf, Entry>, max_entries: usize, max_bytes: usize| {
            entries.len() >= max_entries || self.used_bytes() + incoming > max_bytes
        };
        let budget = self.max_file_cache_bytes();
        if entries.is_empty() || !over(entries, self.max_entries, budget) {
            return;
        }
        let max_entries = self.max_entries - self.max_entries / 8;
        let max_bytes = budget - budget / 8;
        let mut by_age: Vec<(u64, PathBuf)> = entries
            .iter()
            .map(|(p, e)| (e.last_used.load(Ordering::Relaxed), p.clone()))
            .collect();
        by_age.sort_unstable_by_key(|(used, _)| *used);
        for (_, path) in by_age {
            if entries.is_empty() || !over(entries, max_entries, max_bytes) {
                break;
            }
            if let Some(old) = entries.remove(&path) {
                self.used_bytes
                    .fetch_sub(old.weight as u64, Ordering::Relaxed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn caches_until_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        fs::write(&path, "fn a() {}").unwrap();

        let cache = ParseCache::default();
        let first = cache.get(&path).unwrap();
        let second = cache.get(&path).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.parsed.symbols[0].name, "a");

        fs::write(&path, "fn bb() {}").unwrap();
        let third = cache.get(&path).unwrap();
        assert!(!Arc::ptr_eq(&first, &third));
        assert_eq!(third.parsed.symbols[0].name, "bb");
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn validates_same_length_rewrites_with_restored_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.rs");
        fs::write(&path, "fn old() {}").unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        let cache = ParseCache::default();
        let first = cache.get(&path).unwrap();
        let names = cache.symbol_names(&path).unwrap();
        assert_eq!(first.parsed.symbols[0].name, "old");
        fs::write(&path, "fn new() {}").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);
        let changed = cache.get(&path).unwrap();
        assert_eq!(changed.parsed.symbols[0].name, "new");
        let changed_names = cache.symbol_names(&path).unwrap();
        assert!(!Arc::ptr_eq(&names, &changed_names));
        assert!(Arc::ptr_eq(&changed, &cache.get(&path).unwrap()));
        assert!(Arc::ptr_eq(
            &changed_names,
            &cache.symbol_names(&path).unwrap()
        ));
    }

    #[test]
    fn metadata_collision_cannot_reuse_a_stale_parse_or_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.rs");
        fs::write(&path, "fn old() {}").unwrap();
        let cache = ParseCache::default();
        let old_file = cache.get(&path).unwrap();
        let old_names = cache.symbol_names(&path).unwrap();
        fs::write(&path, "fn new() {}").unwrap();
        // Simulate a metadata collision deterministically on every filesystem.
        let stamp = stat(&path).unwrap();
        cache.entries.write().unwrap().get_mut(&path).unwrap().stamp = stamp;
        cache.names.write().unwrap().get_mut(&path).unwrap().stamp = stamp;
        let names = cache.symbol_names(&path).unwrap();
        assert!(!Arc::ptr_eq(&old_names, &names));
        let file = cache.get(&path).unwrap();
        assert!(!Arc::ptr_eq(&old_file, &file));
        assert_eq!(file.parsed.symbols[0].name, "new");
        assert!(Arc::ptr_eq(&names, &cache.symbol_names(&path).unwrap()));
        assert!(Arc::ptr_eq(&file, &cache.get(&path).unwrap()));
    }

    #[test]
    fn byte_verified_ordinary_reads_reuse_incomplete_parses_but_maps_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        let source = "fn a() {}";
        fs::write(&path, source).unwrap();
        let cache = ParseCache::default();
        drop(cache.get(&path).unwrap());
        // Seed a timeout without depending on machine timing.
        {
            let mut entries = cache.entries.write().unwrap();
            Arc::get_mut(&mut entries.get_mut(&path).unwrap().file)
                .unwrap()
                .parsed
                .incomplete = true;
        }
        let stamp = stat(&path).unwrap();
        let bytes = source.as_bytes().to_vec();
        let file = cache
            .file_from_read(&path, stamp, bytes.clone(), false)
            .unwrap();
        assert!(file.parsed.incomplete);
        let (names, _) = cache
            .names_from_read(&path, stamp, bytes.clone(), false)
            .unwrap();
        assert!(names.incomplete());
        let (again, _) = cache.names_from_read(&path, stamp, bytes, false).unwrap();
        assert!(Arc::ptr_eq(&names, &again));
        let (retried, _) = cache
            .verified_symbol_names(&path, fs::File::open(&path).unwrap())
            .unwrap();
        assert!(!retried.incomplete());
    }

    #[cfg(unix)]
    #[test]
    fn confined_verified_reads_reject_non_regular_handles() {
        use crate::index::worktree::WorktreeRoot;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pipe.rs");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let root = WorktreeRoot::new(dir.path()).unwrap();
        let file = root.open_for_verified_read(Path::new("pipe.rs")).unwrap();
        let cache = ParseCache::default();
        assert!(matches!(
            cache.verified_symbol_names(&path, file),
            Err(CacheError::NotAFile(_))
        ));
        let file = root.open_for_verified_read(Path::new("pipe.rs")).unwrap();
        assert!(matches!(
            cache.get_verified(&path, file),
            Err(CacheError::NotAFile(_))
        ));
    }

    #[test]
    fn evicts_least_recently_used() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..3)
            .map(|i| {
                let p = dir.path().join(format!("f{i}.py"));
                fs::write(&p, format!("def f{i}(): pass\n")).unwrap();
                p
            })
            .collect();

        let cache = ParseCache::new(2, 1024);
        let f0 = cache.get(&paths[0]).unwrap();
        cache.get(&paths[1]).unwrap();
        // Touch f0 so f1 becomes the eviction victim.
        assert!(Arc::ptr_eq(&f0, &cache.get(&paths[0]).unwrap()));
        cache.get(&paths[2]).unwrap();
        assert_eq!(cache.len(), 2);
        assert!(Arc::ptr_eq(&f0, &cache.get(&paths[0]).unwrap()));
    }

    #[test]
    fn evicts_to_stay_within_the_memory_budget() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..4)
            .map(|i| {
                let p = dir.path().join(format!("f{i}.py"));
                fs::write(&p, format!("def f{i}(): pass\n{}", "#\n".repeat(500))).unwrap();
                p
            })
            .collect();
        let one = ParseCache::default();
        one.get(&paths[0]).unwrap();
        let weight = one.used_bytes();
        assert!(weight > 1000, "{weight}");

        let cache = ParseCache::default().with_max_bytes(weight * 2 + weight / 2);
        for p in &paths {
            cache.get(p).unwrap();
        }
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.used_bytes(), weight * 2);
        cache.invalidate(&paths[3]);
        assert_eq!((cache.len(), cache.used_bytes()), (1, weight));
    }

    #[test]
    fn pending_writes_do_not_retain_evicted_files_beyond_the_byte_budget() {
        let dir = tempfile::tempdir().unwrap();
        let source = format!("fn f() {{}}\n{}", "// padding\n".repeat(100));
        let weight = CachedFile {
            parsed: parser::parse_source(Lang::Rust, &source).unwrap(),
            source: source.clone(),
        }
        .weight();
        let budget = weight * 32;
        let cache = ParseCache::new(1, 4096)
            .with_max_bytes(budget)
            .with_store(PersistentStore::open(&dir.path().join("store")).unwrap());
        let mut files = Vec::new();
        for i in 0..12 {
            let path = dir.path().join(format!("f{i}.rs"));
            fs::write(&path, &source).unwrap();
            let file = cache.get(&path).unwrap();
            files.push((path, Arc::downgrade(&file)));
            drop(file);
            let retained: usize = files
                .iter()
                .take(files.len() - 1)
                .filter_map(|(_, file)| file.upgrade())
                .map(|file| file.weight())
                .sum();
            assert!(retained <= budget / 8, "pending retains {retained} bytes");
        }
        // Byte-triggered batches reach disk before the 512-entry threshold.
        let blob = git::blob_hash(source.as_bytes());
        let store = cache.store.as_ref().unwrap();
        assert!(store.load(&files[0].0, &blob).is_some());
        cache.flush();
        for (path, _) in &files {
            assert!(store.load(path, &blob).is_some());
        }
        assert!(
            files[..files.len() - 1]
                .iter()
                .all(|(_, file)| file.upgrade().is_none())
        );
    }

    #[test]
    fn oversized_pending_writes_are_persisted_without_retention() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.rs");
        let source = "fn f() {}\n";
        fs::write(&path, source).unwrap();
        for budget in [0, 1, 1024] {
            let cache = ParseCache::default().with_max_bytes(budget).with_store(
                PersistentStore::open(&dir.path().join(format!("store{budget}"))).unwrap(),
            );
            let file = cache.get(&path).unwrap();
            let weak = Arc::downgrade(&file);
            drop(file);
            cache.invalidate(&path);
            assert!(weak.upgrade().is_none());
            let pending = cache.pending.lock().unwrap();
            assert!(pending.items.is_empty());
            assert_eq!(pending.bytes, 0);
            assert!(
                cache
                    .store
                    .as_ref()
                    .unwrap()
                    .load(&path, &git::blob_hash(source.as_bytes()))
                    .is_some()
            );
        }
    }

    #[test]
    fn pending_writes_still_flush_at_the_count_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ParseCache::default()
            .with_store(PersistentStore::open(&dir.path().join("store")).unwrap());
        let source = "fn f() {}\n".to_string();
        let file = Arc::new(CachedFile {
            parsed: parser::parse_source(Lang::Rust, &source).unwrap(),
            source,
        });
        for i in 0..FLUSH_THRESHOLD {
            cache.queue_write(Path::new(&format!("f{i}.rs")), format!("blob{i}"), &file);
            if i == FLUSH_THRESHOLD - 2 {
                let pending = cache.pending.lock().unwrap();
                assert_eq!(pending.items.len(), FLUSH_THRESHOLD - 1);
                assert!(pending.bytes > 0);
            }
        }
        let pending = cache.pending.lock().unwrap();
        assert!(pending.items.is_empty());
        assert_eq!(pending.bytes, 0);
        assert_eq!(Arc::strong_count(&file), 1);
        assert!(
            cache
                .store
                .as_ref()
                .unwrap()
                .load(Path::new("f0.rs"), "blob0")
                .is_some()
        );
    }

    #[test]
    fn a_stored_file_round_trips_through_its_header() {
        let parsed = parser::parse_source(parser::Lang::Rust, "struct S;\nfn f() {}\n").unwrap();
        let blob = "ce013625030ba8dba906f756967f9e9ca394464a";
        let encoded = store_format::encode(&parsed);
        for (lang, has_errors, incomplete) in [
            (parser::Lang::Rust, false, false),
            (parser::Lang::Tsx, true, false),
            (parser::Lang::CSharp, false, true),
            (parser::Lang::Cpp, true, true),
        ] {
            let stored = Stored {
                blob,
                lang,
                has_errors,
                incomplete,
                parsed: &encoded,
            };
            assert_eq!(Stored::decode(&stored.encode()), Some(stored));
        }

        // Too short for a header, a hash length longer than the record, and
        // an unknown language: all are a miss, never a partial file.
        for damaged in [
            &[0x01][..],
            &[0x01, 0x02],
            &[0x01, 0x00, 0xff, 0x00],
            &[0xff, 0x00, 0x01, b'a'],
        ] {
            assert_eq!(Stored::decode(damaged), None);
        }
    }

    #[test]
    fn persistent_store_survives_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("store");
        let path = dir.path().join("lib.rs");
        fs::write(&path, "struct S;\nfn f() {}\n").unwrap();

        let first = ParseCache::default().with_store(PersistentStore::open(&store_dir).unwrap());
        let parsed = first.get(&path).unwrap().parsed.symbols.clone();
        assert_eq!(first.stats().parses, 1);
        drop(first); // flushes pending writes

        let second = ParseCache::default().with_store(PersistentStore::open(&store_dir).unwrap());
        let file = second.get(&path).unwrap();
        assert_eq!(
            second.stats(),
            CacheStats {
                memory_hits: 0,
                store_hits: 1,
                parses: 0
            }
        );
        assert_eq!(file.parsed.symbols, parsed);
        second.get(&path).unwrap();
        assert_eq!(second.stats().memory_hits, 1);
    }

    #[test]
    fn opening_removes_only_the_unused_stores_of_other_versions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // The layout up to 0.5.2, another version's store and someone else's
        // directory.
        for file in ENV_FILES {
            fs::write(root.join(file), "old").unwrap();
        }
        for name in ["parsed-v0.0.1-s1", "unrelated"] {
            fs::create_dir(root.join(name)).unwrap();
            fs::write(root.join(name).join("data.mdb"), "x").unwrap();
        }
        fs::create_dir(root.join("parsed-v0.0.2-s1")).unwrap();

        let store = PersistentStore::open(root).unwrap();
        let left = |root: &Path| {
            let mut names: Vec<String> = fs::read_dir(root)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        // Written a moment ago, so a server of that version may be running;
        // the empty one holds nothing to keep.
        assert_eq!(left(root), ["parsed-v0.0.1-s1", DB_NAME, "unrelated"]);

        let later = SystemTime::now() + STALE_AFTER + Duration::from_secs(60);
        PersistentStore::remove_stale(root, later);
        assert_eq!(left(root), [DB_NAME, "unrelated"]);
        // This version's own store is never removed, however long unused.
        drop(store);
        assert!(PersistentStore::open(root).is_ok());
    }

    #[test]
    fn prune_removes_only_missing_files_under_root() {
        let dir = tempfile::tempdir().unwrap();
        let store = PersistentStore::open(&dir.path().join("store")).unwrap();
        let root = dir.path().join("ws");
        let other = dir.path().join("ws-other");
        for d in [&root, &other] {
            fs::create_dir_all(d).unwrap();
        }
        let (kept, gone, outside) = (root.join("a.rs"), root.join("b.rs"), other.join("c.rs"));
        let cache = ParseCache::default().with_store(store.clone());
        for p in [&kept, &gone, &outside] {
            fs::write(p, "fn f() {}\n").unwrap();
            cache.get(p).unwrap();
        }
        cache.flush();
        fs::remove_file(&gone).unwrap();
        fs::remove_file(&outside).unwrap();

        assert_eq!(store.prune_missing(&root).unwrap(), 1);
        assert_eq!(store.prune_missing(&root).unwrap(), 0);
        let rtxn = store.env.read_txn().unwrap();
        let key = |p: &Path| {
            store
                .db
                .get(&rtxn, PersistentStore::key(p))
                .unwrap()
                .is_some()
        };
        assert!(key(&kept));
        assert!(!key(&gone));
        // Outside the root, even though `ws` is a prefix of `ws-other`.
        assert!(key(&outside));
    }

    #[test]
    fn persistent_store_detects_content_change() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("store");
        let path = dir.path().join("a.py");
        fs::write(&path, "def old(): pass\n").unwrap();
        let cache = ParseCache::default().with_store(PersistentStore::open(&store_dir).unwrap());
        cache.get(&path).unwrap();
        cache.flush();
        drop(cache);

        fs::write(&path, "def new(): pass\n").unwrap();
        let cache = ParseCache::default().with_store(PersistentStore::open(&store_dir).unwrap());
        let file = cache.get(&path).unwrap();
        assert_eq!(file.parsed.symbols[0].name, "new");
        assert_eq!(cache.stats().parses, 1);
        assert_eq!(cache.stats().store_hits, 0);
    }

    #[test]
    fn full_store_is_cleared_and_keeps_working() {
        let dir = tempfile::tempdir().unwrap();
        let store = PersistentStore::open_sized(&dir.path().join("store"), 1024 * 1024).unwrap();
        // ~8 KB per entry, so the 1 MiB map fills several times over.
        let source: String = (0..50)
            .map(|i| format!("fn function_{i}() {{}}\n"))
            .collect();
        let parsed = parser::parse_source(parser::Lang::Rust, &source).unwrap();
        let file = Arc::new(CachedFile { source, parsed });

        for i in 0..300 {
            let path = PathBuf::from(format!("/virtual/f{i}.rs"));
            store
                .save(&[(path, format!("blob{i}"), Arc::clone(&file))])
                .unwrap_or_else(|e| panic!("batch {i}: {e}"));
        }
        // The latest entry survives; the oldest was dropped by the wipe.
        assert!(
            store
                .load(Path::new("/virtual/f299.rs"), "blob299")
                .is_some()
        );
        assert!(store.load(Path::new("/virtual/f0.rs"), "blob0").is_none());
    }

    #[test]
    fn rejects_large_and_binary_files() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.rs");
        fs::write(&big, "x".repeat(100)).unwrap();
        let bin = dir.path().join("bin.rs");
        fs::write(&bin, [0xff, 0xfe, 0x00]).unwrap();

        let cache = ParseCache::new(8, 50);
        assert!(matches!(cache.get(&big), Err(CacheError::TooLarge { .. })));
        assert!(matches!(cache.get(&bin), Err(CacheError::NotUtf8(_))));
        assert!(matches!(
            cache.get(&dir.path().join("missing.rs")),
            Err(CacheError::Io { .. })
        ));
        assert!(cache.is_empty());
    }

    #[test]
    fn symbol_names_keep_the_first_files_that_fit() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..4)
            .map(|i| {
                let p = dir.path().join(format!("f{i}.py"));
                fs::write(&p, format!("def f{i}(): pass\n")).unwrap();
                p
            })
            .collect();
        let file = ParseCache::default().get(&paths[0]).unwrap();
        let weight = SymbolNames::new(&file.parsed, &file.source).weight();
        // Half the budget goes to names: room for two files' names.
        let cache = ParseCache::default().with_max_bytes(4 * weight + 4);
        let names_bytes = || cache.names_bytes.load(Ordering::Relaxed) as usize;
        let first: Vec<_> = paths
            .iter()
            .map(|p| cache.symbol_names(p).unwrap())
            .collect();
        assert_eq!(first[3].name(0), Some("f3"));
        // A second scan finds the first two in memory, rather than each file
        // evicting the one the scan needs next.
        for (i, p) in paths.iter().enumerate() {
            let again = cache.symbol_names(p).unwrap();
            assert_eq!(Arc::ptr_eq(&first[i], &again), i < 2, "file {i}");
        }
        assert_eq!(names_bytes(), 2 * weight);

        // A changed file gets new names in place of the old ones.
        fs::write(&paths[0], "def gg0(): pass\n").unwrap();
        assert_eq!(cache.symbol_names(&paths[0]).unwrap().name(0), Some("gg0"));
        assert_eq!(names_bytes(), 2 * weight + 1);
        cache.invalidate(&paths[0]);
        assert_eq!(names_bytes(), weight);
    }

    #[test]
    fn prune_handles_both_slash_and_backslash_keys() {
        let dir = tempfile::tempdir().unwrap();
        let store = PersistentStore::open(&dir.path().join("store")).unwrap();
        let root = dir.path().join("ws");
        let other = dir.path().join("ws-other");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&other).unwrap();

        let kept = root.join("kept.rs");
        fs::write(&kept, "fn k() {}\n").unwrap();
        let slash_missing = format!("{}/missing_unix.rs", root.display());
        let backslash_missing = format!("{}\\missing_win.rs", root.display());
        let outside_slash = format!("{}/missing.rs", other.display());
        let outside_backslash = format!("{}\\missing.rs", other.display());

        let mut wtxn = store.env.write_txn().unwrap();
        for key in [
            kept.to_string_lossy().as_bytes(),
            slash_missing.as_bytes(),
            backslash_missing.as_bytes(),
            outside_slash.as_bytes(),
            outside_backslash.as_bytes(),
        ] {
            store.db.put(&mut wtxn, key, b"stub").unwrap();
        }
        wtxn.commit().unwrap();

        assert_eq!(store.prune_missing(&root).unwrap(), 2);
        let rtxn = store.env.read_txn().unwrap();
        assert!(
            store
                .db
                .get(&rtxn, PersistentStore::key(&kept))
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .db
                .get(&rtxn, slash_missing.as_bytes())
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .db
                .get(&rtxn, backslash_missing.as_bytes())
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .db
                .get(&rtxn, outside_slash.as_bytes())
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .db
                .get(&rtxn, outside_backslash.as_bytes())
                .unwrap()
                .is_some()
        );
    }
}
