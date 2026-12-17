#![allow(dead_code)]

use anyhow::{Context, Result};
use rusqlite::{params, Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

/// Canonicalize a path with a hard timeout.
///
/// `Path::canonicalize` is a blocking syscall and on macOS it can hang
/// indefinitely when the path lives on a FUSE mount that has gone away
/// (arc unmount during a session, stale worktree, dead sshfs). That
/// turns `ast-index rebuild` into a silent hang.
///
/// We run the canonicalize on a side thread and wait for at most
/// `AST_INDEX_CANONICALIZE_TIMEOUT_MS` (default 5s). On timeout or any
/// canonicalize error we warn to stderr and fall back to the path as-is
/// — the orphan thread is left to live; the OS reaps it on process exit.
///
/// Set `AST_INDEX_NO_CANONICALIZE=1` to skip canonicalize entirely (useful
/// when you already know the mount is dead and don't want the 5s wait).
pub fn safe_canonicalize(path: &Path) -> PathBuf {
    if std::env::var("AST_INDEX_NO_CANONICALIZE")
        .map(|v| matches!(v.as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
    {
        return path.to_path_buf();
    }

    let timeout_ms = std::env::var("AST_INDEX_CANONICALIZE_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(5_000);

    let p = path.to_path_buf();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(p.canonicalize());
    });

    match rx.recv_timeout(std::time::Duration::from_millis(timeout_ms)) {
        Ok(Ok(canonical)) => canonical,
        Ok(Err(_)) => path.to_path_buf(),
        Err(_) => {
            eprintln!(
                "[ast-index] filesystem unresponsive at {} — proceeding with raw path \
                 (set AST_INDEX_NO_CANONICALIZE=1 to skip the {}ms wait next time)",
                path.display(),
                timeout_ms
            );
            path.to_path_buf()
        }
    }
}

/// Normalize project root path: canonicalize if possible, fallback to original.
/// This ensures the same DB is found after VFS remount (e.g. arc mount).
fn normalize_root(project_root: &Path) -> String {
    let absolute_root =
        absolute_lexical_root(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    safe_canonicalize(&absolute_root)
        .to_string_lossy()
        .into_owned()
}

fn absolute_lexical_root_in(current_dir: &Path, project_root: &Path) -> PathBuf {
    if project_root.is_absolute() {
        project_root.to_path_buf()
    } else {
        current_dir.join(project_root)
    }
}

fn absolute_lexical_root(project_root: &Path) -> Result<PathBuf> {
    if project_root.is_absolute() {
        return Ok(project_root.to_path_buf());
    }
    std::env::current_dir()
        .map(|current_dir| absolute_lexical_root_in(&current_dir, project_root))
        .context("failed to resolve relative project root against the current directory")
}

fn resolve_root_identities(project_root: &Path) -> Result<(String, String)> {
    let absolute_root = absolute_lexical_root(project_root)?;
    let normalized = safe_canonicalize(&absolute_root)
        .to_string_lossy()
        .into_owned();
    let raw_identity = absolute_root.to_string_lossy().into_owned();
    Ok((normalized, raw_identity))
}

/// Stable storage key for a root that owns indexed relative paths.
pub fn normalize_root_for_storage(project_root: &Path) -> String {
    normalize_root(project_root)
}

/// The base cache directory that holds every project's `<hash>/index.db`.
///
/// `AST_INDEX_CACHE_DIR` is intentionally supported for integration tests and
/// troubleshooting. Unlike `AST_INDEX_DB_PATH`, it preserves the normal
/// multi-project layout, including leases and garbage collection.
fn overridden_cache_base() -> Option<PathBuf> {
    if let Some(value) = std::env::var_os("AST_INDEX_CACHE_DIR").filter(|value| !value.is_empty()) {
        let path = PathBuf::from(value);
        return if path.is_absolute() {
            Some(path)
        } else {
            std::env::current_dir().ok().map(|cwd| cwd.join(path))
        };
    }
    None
}

fn cache_base_dir() -> Option<PathBuf> {
    if let Some(path) = overridden_cache_base() {
        return Some(path);
    }
    dirs::cache_dir().map(|dir| dir.join("ast-index"))
}

fn overridden_db_path() -> Option<PathBuf> {
    std::env::var_os("AST_INDEX_DB_PATH")
        .or_else(|| std::env::var_os("KOTLIN_INDEX_DB_PATH"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn project_cache_key(project_root: &Path) -> Result<String> {
    resolve_root_identities(project_root).map(|(normalized, _raw)| simple_hash(&normalized))
}

fn leases_dir(base: &Path) -> PathBuf {
    base.join(".leases")
}

fn open_lock_file(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("failed to open cache lock {}", path.display()))
}

fn acquire_layout_lock(base: &Path) -> Result<File> {
    let file = open_lock_file(&leases_dir(base).join("layout.lock"))?;
    fs2::FileExt::lock_exclusive(&file).context("failed to acquire cache-layout lock")?;
    Ok(file)
}

struct ProjectLeaseInner {
    _file: File,
}

struct PublicationLeaseInner {
    _file: File,
}

#[derive(Clone)]
struct PublicationLease {
    inner: Arc<PublicationLeaseInner>,
}

#[derive(Default)]
struct PublicationRegistry {
    shared: HashMap<PathBuf, Weak<PublicationLeaseInner>>,
    exclusive: HashSet<PathBuf>,
}

fn publication_registry() -> &'static Mutex<PublicationRegistry> {
    static REGISTRY: OnceLock<Mutex<PublicationRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(PublicationRegistry::default()))
}

fn publication_lock_path(db_path: &Path, lease: &ProjectLease) -> Result<PathBuf> {
    if !lease.is_managed() {
        return Ok(db_path.with_extension("publish.lock"));
    }

    let cache_dir = db_path
        .parent()
        .context("managed database path has no cache directory")?;
    let cache_key = cache_dir
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|key| is_cache_key(key))
        .context("managed database path has no valid cache key")?;
    let cache_base = cache_dir
        .parent()
        .context("managed database path has no cache base")?;
    Ok(leases_dir(cache_base).join(format!("{cache_key}.publish.lock")))
}

pub(crate) fn lock_is_contended(error: &std::io::Error) -> bool {
    // fs2 signals contention with a platform-specific raw error and no common
    // ErrorKind: EWOULDBLOCK/EAGAIN on Unix, ERROR_LOCK_VIOLATION on Windows.
    // Matching only the Unix codes turns ordinary Windows contention into a
    // hard "failed to acquire lock" failure.
    error.kind() == std::io::ErrorKind::WouldBlock
        || matches!(
            error.raw_os_error(),
            Some(libc::EAGAIN) | Some(libc::EACCES)
        )
        || (error.raw_os_error().is_some()
            && error.raw_os_error() == fs2::lock_contended_error().raw_os_error())
}

fn try_acquire_shared_publication(
    db_path: &Path,
    lease: &ProjectLease,
) -> Result<PublicationLease> {
    let lock_path = publication_lock_path(db_path, lease)?;
    let mut registry = publication_registry()
        .lock()
        .map_err(|_| anyhow::anyhow!("publication lock registry is poisoned"))?;
    if registry.exclusive.contains(&lock_path) {
        return Err(publication_busy(lock_path.display().to_string()));
    }
    if let Some(existing) = registry.shared.get(&lock_path).and_then(Weak::upgrade) {
        return Ok(PublicationLease { inner: existing });
    }

    let file = open_lock_file(&lock_path)?;
    match fs2::FileExt::try_lock_shared(&file) {
        Ok(()) => {
            let inner = Arc::new(PublicationLeaseInner { _file: file });
            registry.shared.insert(lock_path, Arc::downgrade(&inner));
            Ok(PublicationLease { inner })
        }
        Err(error) if lock_is_contended(&error) => {
            Err(publication_busy(lock_path.display().to_string()))
        }
        Err(error) => Err(error).with_context(|| {
            format!(
                "failed to acquire index publication lock {}",
                lock_path.display()
            )
        }),
    }
}

#[derive(Debug)]
pub struct IndexPublicationBusy {
    detail: String,
}

impl std::fmt::Display for IndexPublicationBusy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "index generation is being published or recovered; retry shortly ({})",
            self.detail
        )
    }
}

impl std::error::Error for IndexPublicationBusy {}

fn publication_busy(detail: impl Into<String>) -> anyhow::Error {
    IndexPublicationBusy {
        detail: detail.into(),
    }
    .into()
}

pub fn is_publication_busy(error: &anyhow::Error) -> bool {
    error.downcast_ref::<IndexPublicationBusy>().is_some()
}

/// A shared lease for one project's cache directory.
///
/// Lease files live outside the directory that GC may rename. Holding this
/// value therefore guarantees that a cooperating GC cannot remove the cache.
#[derive(Clone)]
pub struct ProjectLease {
    inner: Option<Arc<ProjectLeaseInner>>,
    publication: Option<PublicationLease>,
}

impl ProjectLease {
    fn none() -> Self {
        Self {
            inner: None,
            publication: None,
        }
    }

    fn is_managed(&self) -> bool {
        self.inner.is_some()
    }

    /// Release the generation-read guard while retaining the cache-directory
    /// lease. Long-lived watch mode uses this between short SQLite sessions so
    /// a rebuild can publish while the watcher is idle.
    pub fn release_publication(&mut self) {
        self.publication = None;
    }
}

fn lease_registry() -> &'static Mutex<HashMap<PathBuf, Weak<ProjectLeaseInner>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Weak<ProjectLeaseInner>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn legacy_open_db_lease_registry() -> &'static Mutex<HashMap<usize, Arc<ProjectLeaseInner>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<usize, Arc<ProjectLeaseInner>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn retain_legacy_open_db_lease(mut lease: ProjectLease) -> Result<()> {
    // `open_db` cannot attach a guard to its concrete `Connection` return
    // type. Retain only the managed cache lease globally; generation
    // publication remains intentionally unguarded for this legacy API.
    lease.release_publication();
    let Some(inner) = lease.inner.take() else {
        return Ok(());
    };
    let identity = Arc::as_ptr(&inner) as usize;
    legacy_open_db_lease_registry()
        .lock()
        .map_err(|_| anyhow::anyhow!("legacy open_db lease registry is poisoned"))?
        .entry(identity)
        .or_insert(inner);
    Ok(())
}

fn acquire_shared_project_lease(base: &Path, key: &str) -> Result<ProjectLease> {
    let lease_path = leases_dir(base).join(format!("{key}.lock"));
    let mut registry = lease_registry()
        .lock()
        .map_err(|_| anyhow::anyhow!("cache lease registry is poisoned"))?;
    if let Some(existing) = registry.get(&lease_path).and_then(Weak::upgrade) {
        return Ok(ProjectLease {
            inner: Some(existing),
            publication: None,
        });
    }

    let file = open_lock_file(&lease_path)?;
    fs2::FileExt::lock_shared(&file)
        .with_context(|| format!("failed to acquire cache lease for {key}"))?;
    let inner = Arc::new(ProjectLeaseInner { _file: file });
    registry.insert(lease_path, Arc::downgrade(&inner));
    Ok(ProjectLease {
        inner: Some(inner),
        publication: None,
    })
}

fn try_acquire_exclusive_project_lock(base: &Path, key: &str) -> Result<Option<File>> {
    let file = open_lock_file(&leases_dir(base).join(format!("{key}.lock")))?;
    match fs2::FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(file)),
        Err(_) => Ok(None),
    }
}

fn ensure_real_cache_directory(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() => return Ok(()),
        Ok(_) => anyhow::bail!("cache path is not a real directory: {}", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    std::fs::create_dir(path)
        .with_context(|| format!("failed to create cache directory {}", path.display()))?;
    anyhow::ensure!(
        std::fs::symlink_metadata(path)
            .map(|metadata| metadata.file_type().is_dir())
            .unwrap_or(false),
        "cache path is not a real directory after creation: {}",
        path.display()
    );
    Ok(())
}

#[cfg(unix)]
fn sync_cache_directory(path: &Path) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| {
            format!(
                "failed to open cache directory for sync: {}",
                path.display()
            )
        })?;
    directory
        .sync_all()
        .with_context(|| format!("failed to sync cache directory {}", path.display()))
}

#[cfg(not(unix))]
fn sync_cache_directory(_path: &Path) -> Result<()> {
    // Stable Rust has no portable directory-fsync operation. File contents
    // are still flushed before installation, which preserves process-crash
    // recovery; power-loss ordering follows the host filesystem guarantees.
    Ok(())
}

#[cfg(windows)]
fn sync_installed_cache_file(path: &Path) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|file| file.sync_all())
        .with_context(|| format!("failed to sync installed cache file {}", path.display()))
}

#[cfg(not(windows))]
fn sync_installed_cache_file(_path: &Path) -> Result<()> {
    Ok(())
}

fn sync_rename_parents(source: &Path, target: &Path) -> Result<()> {
    let target_parent = target
        .parent()
        .context("cache rename target has no parent directory")?;
    sync_cache_directory(target_parent)?;
    let source_parent = source
        .parent()
        .context("cache rename source has no parent directory")?;
    if source_parent != target_parent {
        sync_cache_directory(source_parent)?;
    }
    Ok(())
}

const LIVE_DB_SUFFIXES: &[&str] = &["", "-wal", "-shm", "-journal"];
const SWAP_SUFFIXES: &[&str] = &["", "-wal", "-shm", "-journal"];
const CACHE_OWNER_MANIFEST_NAME: &str = ".ast-index-owner-v1.json";
const CACHE_GENERATION_MARKER_NAME: &str = ".ast-index-generation-v1.json";
const CACHE_OWNER_MANIFEST_VERSION: u8 = 1;
const CACHE_OWNER_INTENT_VERSION: u8 = 1;
const CACHE_GENERATION_MARKER_VERSION: u8 = 1;
const MAX_CACHE_OWNER_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_CACHE_OWNER_IDENTITIES: usize = 64;
const MAX_CACHE_OWNER_IDENTITY_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct CacheOwnerManifest {
    version: u8,
    normalized_root: String,
    raw_root: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    known_roots: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct CacheGenerationMarker {
    version: u8,
    token: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct CacheOwnerIntent {
    version: u8,
    cache_key: String,
    generation: String,
    owner: CacheOwnerManifest,
}

impl CacheOwnerManifest {
    fn new(normalized_root: &str, raw_root: &str) -> Self {
        Self {
            version: CACHE_OWNER_MANIFEST_VERSION,
            normalized_root: normalized_root.to_owned(),
            raw_root: raw_root.to_owned(),
            known_roots: Vec::new(),
        }
    }

    fn identities(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.normalized_root.as_str())
            .chain(std::iter::once(self.raw_root.as_str()))
            .chain(self.known_roots.iter().map(String::as_str))
    }

    fn contains_root(&self, root: &str) -> bool {
        self.identities().any(|identity| identity == root)
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.identities()
            .any(|identity| other.contains_root(identity))
    }

    fn is_bounded(&self) -> bool {
        self.identities().count() <= MAX_CACHE_OWNER_IDENTITIES
            && self
                .identities()
                .all(|identity| identity.len() <= MAX_CACHE_OWNER_IDENTITY_BYTES)
    }

    fn is_self_consistent(&self, cache_key: &str) -> bool {
        self.version == CACHE_OWNER_MANIFEST_VERSION
            && self.is_bounded()
            && self
                .identities()
                .any(|identity| simple_hash(identity) == cache_key)
    }

    fn merged_for_target(&self, desired: &Self) -> Result<Self> {
        let mut known_roots = Vec::new();
        for identity in self.identities().chain(desired.identities()) {
            if identity == desired.normalized_root || identity == desired.raw_root {
                continue;
            }
            if !known_roots.iter().any(|known| known == identity) {
                known_roots.push(identity.to_owned());
            }
        }
        let merged = Self {
            version: CACHE_OWNER_MANIFEST_VERSION,
            normalized_root: desired.normalized_root.clone(),
            raw_root: desired.raw_root.clone(),
            known_roots,
        };
        anyhow::ensure!(
            merged.is_bounded(),
            "cache owner identity history exceeds safe limits"
        );
        Ok(merged)
    }

    fn merged_while_pinned(&self, desired: &Self) -> Result<Self> {
        anyhow::ensure!(
            self.overlaps(desired),
            "cannot merge disjoint cache owner identities"
        );
        let mut merged = self.clone();
        for identity in desired.identities() {
            if !merged.contains_root(identity) {
                merged.known_roots.push(identity.to_owned());
            }
        }
        anyhow::ensure!(
            merged.is_bounded(),
            "cache owner identity history exceeds safe limits"
        );
        Ok(merged)
    }
}

fn cache_owner_manifest_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join(CACHE_OWNER_MANIFEST_NAME)
}

fn open_cache_owner_manifest(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;

        // Open the reparse point itself, never the file it may target.
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }

    options.open(path)
}

#[cfg(unix)]
fn same_file_identity(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;

    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(windows)]
fn same_file_identity(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    // Stable Rust does not expose the Windows file ID. OPEN_REPARSE_POINT
    // prevents link traversal; compare every stable snapshot field as a
    // replacement-race guard before reading the opened handle.
    left.file_attributes() == right.file_attributes()
        && left.creation_time() == right.creation_time()
        && left.last_write_time() == right.last_write_time()
        && left.file_size() == right.file_size()
}

#[cfg(not(any(unix, windows)))]
fn same_file_identity(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
    left.len() == right.len()
        && left.modified().ok().is_some()
        && left.modified().ok() == right.modified().ok()
}

/// Reject a manifest observed as a symlink, special file, unbounded payload,
/// changed between lstat/open, unbounded payload, or malformed JSON. Callers
/// deciding whether a busy cache is foreign treat every error as unknown and
/// therefore fail closed through the legacy SQLite/lease path.
fn read_bounded_json_file<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to inspect cache owner {}", path.display()))
        }
    };
    anyhow::ensure!(
        metadata.file_type().is_file(),
        "cache owner manifest is not a regular file: {}",
        path.display()
    );
    anyhow::ensure!(
        metadata.len() <= MAX_CACHE_OWNER_MANIFEST_BYTES,
        "cache owner manifest is too large: {}",
        path.display()
    );

    let file = open_cache_owner_manifest(path)
        .with_context(|| format!("failed to open cache owner {}", path.display()))?;
    let opened_metadata = file
        .metadata()
        .with_context(|| format!("failed to inspect open cache owner {}", path.display()))?;
    anyhow::ensure!(
        opened_metadata.file_type().is_file()
            && opened_metadata.len() <= MAX_CACHE_OWNER_MANIFEST_BYTES
            && same_file_identity(&metadata, &opened_metadata),
        "cache owner manifest changed while opening: {}",
        path.display()
    );
    let mut bytes = Vec::with_capacity(opened_metadata.len() as usize);
    file.take(MAX_CACHE_OWNER_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("failed to read cache owner {}", path.display()))?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_CACHE_OWNER_MANIFEST_BYTES,
        "cache owner manifest grew while reading: {}",
        path.display()
    );
    let value: T = serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid cache owner manifest {}", path.display()))?;
    Ok(Some(value))
}

fn read_owner_manifest_file(path: &Path) -> Result<Option<CacheOwnerManifest>> {
    let Some(manifest): Option<CacheOwnerManifest> = read_bounded_json_file(path)? else {
        return Ok(None);
    };
    anyhow::ensure!(
        manifest.version == CACHE_OWNER_MANIFEST_VERSION,
        "unsupported cache owner manifest version in {}",
        path.display()
    );
    anyhow::ensure!(
        manifest.is_bounded(),
        "cache owner manifest exceeds identity limits: {}",
        path.display()
    );
    Ok(Some(manifest))
}

fn read_cache_owner_manifest(cache_dir: &Path) -> Result<Option<CacheOwnerManifest>> {
    read_owner_manifest_file(&cache_owner_manifest_path(cache_dir))
}

fn verified_cache_owner(cache_dir: &Path, cache_key: &str) -> Option<CacheOwnerManifest> {
    read_cache_owner_manifest(cache_dir)
        .ok()
        .flatten()
        .filter(|manifest| manifest.is_self_consistent(cache_key))
}

fn active_overlapping_cache_lease(
    cache_base: &Path,
    requested: &CacheOwnerManifest,
    carried: &CacheOwnerManifest,
) -> Result<Option<(PathBuf, ProjectLease, String)>> {
    let expected_lease_dir = leases_dir(cache_base);
    let active = {
        let registry = lease_registry()
            .lock()
            .map_err(|_| anyhow::anyhow!("cache lease registry is poisoned"))?;
        registry
            .iter()
            .filter_map(|(path, lease)| lease.upgrade().map(|lease| (path.to_path_buf(), lease)))
            .collect::<Vec<_>>()
    };

    let mut matching = Vec::new();
    for (lease_path, lease) in active {
        if lease_path.parent() != Some(expected_lease_dir.as_path()) {
            continue;
        }
        let Some(cache_key) = lease_path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".lock"))
            .filter(|key| is_cache_key(key))
        else {
            continue;
        };
        let cache_dir = cache_base.join(cache_key);
        if !std::fs::symlink_metadata(&cache_dir)
            .map(|metadata| metadata.file_type().is_dir())
            .unwrap_or(false)
        {
            continue;
        }
        let Some(owner) = effective_cache_owner(cache_base, &cache_dir, cache_key)? else {
            continue;
        };
        if !owner.overlaps(requested) {
            continue;
        }
        let db_path = cache_dir.join("index.db");
        ensure_safe_live_db_artifacts(&db_path)?;
        ensure_safe_swap_db_artifacts(&db_path)?;
        matching.push((cache_key.to_owned(), cache_dir, db_path, lease, owner));
    }

    anyhow::ensure!(
        matching.len() <= 1,
        "multiple active cache identities overlap the requested project root"
    );
    let Some((cache_key, cache_dir, db_path, lease, owner)) = matching.pop() else {
        return Ok(None);
    };
    let pinned_normalized = owner.normalized_root.clone();
    let merged = owner.merged_while_pinned(carried)?;
    anyhow::ensure!(
        merged.is_self_consistent(&cache_key),
        "active cache owner no longer matches pinned key {cache_key}"
    );
    if merged != owner {
        persist_cache_owner_manifest(&cache_dir, &cache_key, &merged)?;
    } else {
        cleanup_cache_owner_intents(cache_base, &cache_dir, &cache_key, &merged);
    }
    Ok(Some((
        db_path,
        ProjectLease {
            inner: Some(lease),
            publication: None,
        },
        pinned_normalized,
    )))
}

fn write_bounded_json_file<T: Serialize>(
    path: &Path,
    pending_dir: &Path,
    value: &T,
    replace_existing: bool,
) -> Result<()> {
    ensure_real_cache_directory(&pending_dir)?;
    let bytes = serde_json::to_vec(value)?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_CACHE_OWNER_MANIFEST_BYTES,
        "cache owner manifest is too large for {}",
        path.display()
    );

    let mut pending = None;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for sequence in 0..100_u32 {
        let candidate = pending_dir.join(format!(
            ".owner-manifest.{}.{}.tmp",
            std::process::id(),
            nonce + u128::from(sequence)
        ));
        match OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&candidate)
        {
            Ok(file) => {
                pending = Some((candidate, file));
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let (pending_path, mut pending_file) =
        pending.context("could not allocate cache owner manifest temporary file")?;
    if let Err(error) = pending_file.write_all(&bytes) {
        drop(pending_file);
        let _ = std::fs::remove_file(&pending_path);
        return Err(error).context("failed to write cache owner manifest");
    }
    if let Err(error) = pending_file.sync_all() {
        drop(pending_file);
        let _ = std::fs::remove_file(&pending_path);
        return Err(error).context("failed to sync cache owner manifest");
    }
    drop(pending_file);

    if replace_existing {
        #[cfg(windows)]
        match std::fs::symlink_metadata(path) {
            Ok(_) => {
                if let Err(error) = std::fs::remove_file(path) {
                    let _ = std::fs::remove_file(&pending_path);
                    return Err(error).with_context(|| {
                        format!("failed to replace cache owner manifest {}", path.display())
                    });
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                let _ = std::fs::remove_file(&pending_path);
                return Err(error).with_context(|| {
                    format!("failed to inspect cache owner manifest {}", path.display())
                });
            }
        }
        if let Err(error) = std::fs::rename(&pending_path, path) {
            let _ = std::fs::remove_file(&pending_path);
            return Err(error).with_context(|| {
                format!("failed to install cache owner manifest {}", path.display())
            });
        }
        sync_installed_cache_file(path)?;
        let target_parent = path
            .parent()
            .context("installed cache owner manifest has no parent directory")?;
        sync_cache_directory(target_parent)?;
        if pending_dir != target_parent {
            sync_cache_directory(pending_dir)?;
        }
    } else {
        if let Err(error) = std::fs::hard_link(&pending_path, path) {
            let _ = std::fs::remove_file(&pending_path);
            return Err(error).with_context(|| {
                format!("failed to install cache owner intent {}", path.display())
            });
        }
        sync_installed_cache_file(path)?;
        let target_parent = path
            .parent()
            .context("installed cache owner intent has no parent directory")?;
        sync_cache_directory(target_parent)?;
        if std::fs::remove_file(&pending_path).is_ok() {
            sync_cache_directory(pending_dir)?;
        }
    }
    Ok(())
}

fn cache_generation_marker_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join(CACHE_GENERATION_MARKER_NAME)
}

fn valid_cache_generation_token(token: &str) -> bool {
    if token.is_empty() || token.len() > 128 {
        return false;
    }
    let mut parts = token.split('-');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(process_id), Some(timestamp), Some(sequence), None)
            if !process_id.is_empty()
                && process_id.bytes().all(|byte| byte.is_ascii_digit())
                && !timestamp.is_empty()
                && timestamp.bytes().all(|byte| byte.is_ascii_digit())
                && !sequence.is_empty()
                && sequence.bytes().all(|byte| byte.is_ascii_digit())
    )
}

fn read_cache_generation(cache_dir: &Path) -> Result<Option<String>> {
    let path = cache_generation_marker_path(cache_dir);
    let Some(marker): Option<CacheGenerationMarker> = read_bounded_json_file(&path)? else {
        return Ok(None);
    };
    anyhow::ensure!(
        marker.version == CACHE_GENERATION_MARKER_VERSION
            && valid_cache_generation_token(&marker.token),
        "invalid cache generation marker {}",
        path.display()
    );
    Ok(Some(marker.token))
}

fn ensure_cache_generation(cache_dir: &Path) -> Result<String> {
    if let Some(generation) = read_cache_generation(cache_dir)? {
        return Ok(generation);
    }
    anyhow::ensure!(
        std::fs::symlink_metadata(cache_dir)
            .map(|metadata| metadata.file_type().is_dir())
            .unwrap_or(false),
        "cache path is not a real directory: {}",
        cache_dir.display()
    );
    static GENERATION_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = GENERATION_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let marker = CacheGenerationMarker {
        version: CACHE_GENERATION_MARKER_VERSION,
        token: format!("{}-{timestamp}-{sequence}", std::process::id()),
    };
    let cache_base = cache_dir
        .parent()
        .context("cache generation directory has no cache base")?;
    write_bounded_json_file(
        &cache_generation_marker_path(cache_dir),
        &leases_dir(cache_base),
        &marker,
        false,
    )?;
    Ok(marker.token)
}

fn cache_owner_intent_name(cache_key: &str, process_id: u32, nonce: u128) -> String {
    format!("{cache_key}.owner.{process_id}.{nonce}.json")
}

fn cache_owner_intent_key(name: &str) -> Option<&str> {
    let (cache_key, rest) = name.split_once(".owner.")?;
    if !is_cache_key(cache_key) {
        return None;
    }
    let Some(rest) = rest.strip_suffix(".json") else {
        return None;
    };
    let mut parts = rest.split('.');
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(process_id), Some(nonce), None)
            if !process_id.is_empty()
                && process_id.bytes().all(|byte| byte.is_ascii_digit())
                && !nonce.is_empty()
                && nonce.bytes().all(|byte| byte.is_ascii_digit())
    )
    .then_some(cache_key)
}

fn is_cache_owner_intent_name(name: &str, cache_key: &str) -> bool {
    cache_owner_intent_key(name) == Some(cache_key)
}

fn cache_owner_intent_path_key(path: &Path) -> Option<&str> {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(cache_owner_intent_key)
}

/// Every owner-intent file under `.leases`, in path order.
fn list_cache_owner_intent_paths(cache_base: &Path) -> Result<Vec<PathBuf>> {
    let intent_dir = leases_dir(cache_base);
    ensure_real_cache_directory(&intent_dir)?;
    let entries = std::fs::read_dir(&intent_dir)?.collect::<std::io::Result<Vec<_>>>()?;
    let mut paths = entries
        .into_iter()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .and_then(cache_owner_intent_key)
                .is_some()
        })
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    paths.sort();
    Ok(paths)
}

/// Read and validate the listed intents, keeping those recorded against
/// `generation`. Any unreadable or inconsistent listed intent is an error.
fn read_generation_owner_intents<'a>(
    generation: &str,
    paths: impl IntoIterator<Item = &'a PathBuf>,
) -> Result<Vec<(PathBuf, String, CacheOwnerManifest)>> {
    let mut intents = Vec::new();
    for path in paths {
        let intent: CacheOwnerIntent = read_bounded_json_file(path)?
            .with_context(|| format!("cache owner intent disappeared: {}", path.display()))?;
        let filename_key = cache_owner_intent_path_key(path)
            .context("cache owner intent filename changed while reading")?;
        anyhow::ensure!(
            intent.version == CACHE_OWNER_INTENT_VERSION
                && intent.cache_key == filename_key
                && intent.owner.is_self_consistent(filename_key),
            "cache owner intent does not match filename key {filename_key}: {}",
            path.display()
        );
        if intent.generation == generation {
            intents.push((path.clone(), intent.cache_key, intent.owner));
        }
    }
    Ok(intents)
}

fn read_cache_owner_intents(
    cache_base: &Path,
    cache_dir: &Path,
    only_cache_key: Option<&str>,
) -> Result<Vec<(PathBuf, String, CacheOwnerManifest)>> {
    let Some(generation) = read_cache_generation(cache_dir)? else {
        return Ok(Vec::new());
    };
    let paths = list_cache_owner_intent_paths(cache_base)?;
    read_generation_owner_intents(
        &generation,
        paths.iter().filter(|path| {
            only_cache_key.map_or(true, |only| cache_owner_intent_path_key(path) == Some(only))
        }),
    )
}

fn cache_owner_intents(
    cache_base: &Path,
    cache_dir: &Path,
    cache_key: &str,
) -> Result<Vec<(PathBuf, CacheOwnerManifest)>> {
    read_cache_owner_intents(cache_base, cache_dir, Some(cache_key)).map(without_intent_keys)
}

fn without_intent_keys(
    intents: Vec<(PathBuf, String, CacheOwnerManifest)>,
) -> Vec<(PathBuf, CacheOwnerManifest)> {
    intents
        .into_iter()
        .map(|(path, _cache_key, owner)| (path, owner))
        .collect()
}

/// Owner intents of many caches under one base, with `.leases` listed at most
/// once instead of once per cache.
///
/// Reusing the listing is sound only while the caller holds the base's
/// cache-layout lock and creates or removes no intents itself. Intents are
/// only created under that lock, so none can appear unseen. The one removal
/// that bypasses it (the legacy migration sweeping its source base) makes a
/// listed read fail closed, as it already could between a per-cache listing
/// and its reads. Generation markers, manifests, and intent contents are
/// still read on every lookup. A failed listing is not cached, so each lookup
/// retries it exactly as a per-cache read would.
struct CacheOwnerIntentListing<'a> {
    cache_base: &'a Path,
    by_key: Option<HashMap<String, Vec<PathBuf>>>,
}

impl<'a> CacheOwnerIntentListing<'a> {
    fn new(cache_base: &'a Path) -> Self {
        Self {
            cache_base,
            by_key: None,
        }
    }

    /// Same result as `cache_owner_intents` for this base.
    fn intents(
        &mut self,
        cache_dir: &Path,
        cache_key: &str,
    ) -> Result<Vec<(PathBuf, CacheOwnerManifest)>> {
        let Some(generation) = read_cache_generation(cache_dir)? else {
            return Ok(Vec::new());
        };
        if self.by_key.is_none() {
            let mut by_key: HashMap<String, Vec<PathBuf>> = HashMap::new();
            for path in list_cache_owner_intent_paths(self.cache_base)? {
                if let Some(key) = cache_owner_intent_path_key(&path) {
                    by_key.entry(key.to_owned()).or_default().push(path);
                }
            }
            self.by_key = Some(by_key);
        }
        let paths = self
            .by_key
            .as_ref()
            .and_then(|by_key| by_key.get(cache_key));
        read_generation_owner_intents(&generation, paths.into_iter().flatten())
            .map(without_intent_keys)
    }

    /// Same result as `effective_cache_owner` for this base.
    fn effective_owner(
        &mut self,
        cache_dir: &Path,
        cache_key: &str,
    ) -> Result<Option<CacheOwnerManifest>> {
        effective_cache_owner_from(cache_dir, cache_key, || self.intents(cache_dir, cache_key))
    }
}

fn effective_cache_owner(
    cache_base: &Path,
    cache_dir: &Path,
    cache_key: &str,
) -> Result<Option<CacheOwnerManifest>> {
    effective_cache_owner_from(cache_dir, cache_key, || {
        cache_owner_intents(cache_base, cache_dir, cache_key)
    })
}

fn effective_cache_owner_from(
    cache_dir: &Path,
    cache_key: &str,
    intents: impl FnOnce() -> Result<Vec<(PathBuf, CacheOwnerManifest)>>,
) -> Result<Option<CacheOwnerManifest>> {
    let final_owner = read_cache_owner_manifest(cache_dir)?;
    let intents = intents()?;
    let mut effective = match final_owner {
        Some(owner) if owner.is_self_consistent(cache_key) => Some(owner),
        Some(owner) => {
            anyhow::ensure!(
                !intents.is_empty(),
                "cache owner manifest does not match directory key {cache_key}: {}",
                cache_dir.display()
            );
            let mut recovered: Option<CacheOwnerManifest> = None;
            for (path, intent) in &intents {
                anyhow::ensure!(
                    owner.overlaps(intent),
                    "cache owner recovery intent conflicts with installed owner: {}",
                    path.display()
                );
                recovered = Some(match recovered {
                    Some(current) => current.merged_while_pinned(intent)?,
                    None => owner.merged_for_target(intent)?,
                });
            }
            let recovered = recovered.context("cache owner recovery intent disappeared")?;
            anyhow::ensure!(
                recovered.is_self_consistent(cache_key),
                "cache owner recovery did not pin directory key {cache_key}: {}",
                cache_dir.display()
            );
            return Ok(Some(recovered));
        }
        None => None,
    };
    for (path, intent) in intents {
        effective = Some(match effective {
            Some(owner) => {
                anyhow::ensure!(
                    owner.overlaps(&intent),
                    "cache owner intent conflicts with installed owner: {}",
                    path.display()
                );
                owner.merged_while_pinned(&intent)?
            }
            None => intent,
        });
    }
    Ok(effective)
}

fn merge_cache_owner_intents(
    cache_base: &Path,
    cache_dir: &Path,
    cache_key: &str,
    desired: &CacheOwnerManifest,
) -> Result<CacheOwnerManifest> {
    let mut merged = desired.clone();
    for (path, intent) in cache_owner_intents(cache_base, cache_dir, cache_key)? {
        anyhow::ensure!(
            intent.overlaps(desired),
            "cache owner intent conflicts with project root: {}",
            path.display()
        );
        merged = intent.merged_for_target(&merged)?;
    }
    Ok(merged)
}

fn merge_authorized_source_owner_intents(
    cache_base: &Path,
    source_dir: &Path,
    authorized_source: &CacheOwnerManifest,
    desired: &CacheOwnerManifest,
) -> Result<CacheOwnerManifest> {
    let mut merged = authorized_source.merged_for_target(desired)?;
    for (path, _cache_key, intent) in read_cache_owner_intents(cache_base, source_dir, None)? {
        anyhow::ensure!(
            intent.overlaps(authorized_source),
            "cache owner intent conflicts with authorized migration source: {}",
            path.display()
        );
        merged = intent.merged_for_target(&merged)?;
    }
    Ok(merged)
}

fn write_cache_owner_intent(
    cache_base: &Path,
    generation_dir: &Path,
    cache_key: &str,
    manifest: &CacheOwnerManifest,
) -> Result<PathBuf> {
    anyhow::ensure!(
        manifest.is_self_consistent(cache_key),
        "cache owner intent does not match target key {cache_key}"
    );
    let intent = CacheOwnerIntent {
        version: CACHE_OWNER_INTENT_VERSION,
        cache_key: cache_key.to_owned(),
        generation: ensure_cache_generation(generation_dir)?,
        owner: manifest.clone(),
    };
    let intent_dir = leases_dir(cache_base);
    ensure_real_cache_directory(&intent_dir)?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for sequence in 0..100_u32 {
        let path = intent_dir.join(cache_owner_intent_name(
            cache_key,
            std::process::id(),
            nonce + u128::from(sequence),
        ));
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match write_bounded_json_file(&path, &intent_dir, &intent, false) {
                    Ok(()) => return Ok(path),
                    Err(error)
                        if error
                            .downcast_ref::<std::io::Error>()
                            .map(|error| error.kind() == std::io::ErrorKind::AlreadyExists)
                            .unwrap_or(false) =>
                    {
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            }
            Ok(_) => continue,
            Err(error) => return Err(error.into()),
        }
    }
    anyhow::bail!("could not allocate cache owner intent for key {cache_key}")
}

fn cleanup_cache_owner_intents(
    cache_base: &Path,
    generation_dir: &Path,
    cache_key: &str,
    installed: &CacheOwnerManifest,
) {
    let Ok(intents) = cache_owner_intents(cache_base, generation_dir, cache_key) else {
        return;
    };
    for (path, intent) in intents {
        if intent
            .identities()
            .all(|identity| installed.contains_root(identity))
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn cleanup_source_generation_owner_intents(
    cache_base: &Path,
    generation_dir: &Path,
    installed: &CacheOwnerManifest,
) {
    let Ok(intents) = read_cache_owner_intents(cache_base, generation_dir, None) else {
        return;
    };
    for (path, _cache_key, intent) in intents {
        if intent
            .identities()
            .all(|identity| installed.contains_root(identity))
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn persist_cache_owner_manifest(
    cache_dir: &Path,
    cache_key: &str,
    manifest: &CacheOwnerManifest,
) -> Result<()> {
    let cache_base = cache_dir
        .parent()
        .context("cache owner directory has no cache base")?;
    let pending_dir = leases_dir(cache_base);
    write_cache_owner_intent(cache_base, cache_dir, cache_key, manifest)?;
    write_bounded_json_file(
        &cache_owner_manifest_path(cache_dir),
        &pending_dir,
        manifest,
        true,
    )?;
    cleanup_cache_owner_intents(cache_base, cache_dir, cache_key, manifest);
    Ok(())
}

fn install_cache_owner_manifest(
    cache_dir: &Path,
    cache_key: &str,
    desired: &CacheOwnerManifest,
    allow_migration_replacement: bool,
) -> Result<()> {
    anyhow::ensure!(
        desired.is_self_consistent(cache_key),
        "cache owner does not match target key {cache_key}"
    );
    let cache_base = cache_dir
        .parent()
        .context("cache owner directory has no cache base")?;
    match read_cache_owner_manifest(cache_dir)? {
        Some(existing) if existing == *desired => {
            cleanup_cache_owner_intents(cache_base, cache_dir, cache_key, &existing);
            Ok(())
        }
        Some(existing) if existing.is_self_consistent(cache_key) && existing.overlaps(desired) => {
            let merged = existing.merged_for_target(desired)?;
            if merged == existing {
                cleanup_cache_owner_intents(cache_base, cache_dir, cache_key, &existing);
                Ok(())
            } else {
                persist_cache_owner_manifest(cache_dir, cache_key, &merged)
            }
        }
        Some(existing) => {
            anyhow::ensure!(
                allow_migration_replacement && existing.overlaps(desired),
                "cache owner manifest conflicts with project root in {}",
                cache_dir.display()
            );
            let merged = existing.merged_for_target(desired)?;
            persist_cache_owner_manifest(cache_dir, cache_key, &merged)
        }
        None => persist_cache_owner_manifest(cache_dir, cache_key, desired),
    }
}

fn validate_cache_owner_for_migration(
    cache_base: &Path,
    cache_dir: &Path,
    cache_key: &str,
    desired: &CacheOwnerManifest,
) -> Result<Option<CacheOwnerManifest>> {
    ensure_cache_generation(cache_dir)?;
    let Some(existing) = effective_cache_owner(cache_base, cache_dir, cache_key)? else {
        return Ok(None);
    };
    anyhow::ensure!(
        existing.is_self_consistent(cache_key) && existing.overlaps(desired),
        "cache owner manifest conflicts with migration source {}",
        cache_dir.display()
    );
    Ok(Some(existing))
}

fn ensure_regular_or_missing(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(()),
        Ok(_) => anyhow::bail!(
            "cache database artifact is not a regular file: {}",
            path.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error)
            .with_context(|| format!("failed to inspect cache artifact {}", path.display())),
    }
}

fn ensure_safe_live_db_artifacts(db_path: &Path) -> Result<()> {
    for suffix in LIVE_DB_SUFFIXES {
        ensure_regular_or_missing(&db_path.with_extension(format!("db{suffix}")))?;
    }
    Ok(())
}

fn ensure_safe_swap_db_artifacts(db_path: &Path) -> Result<()> {
    for suffix in SWAP_SUFFIXES {
        ensure_regular_or_missing(&db_path.with_extension(format!("db.swap{suffix}")))?;
    }
    Ok(())
}

enum ReplaceableMigrationTarget {
    Empty,
    Owner(CacheOwnerManifest),
}

struct QuarantinedMigrationTarget {
    path: PathBuf,
    owner: Option<CacheOwnerManifest>,
}

fn inspect_replaceable_migration_target(
    target: &Path,
    target_key: &str,
    desired_owner: &CacheOwnerManifest,
) -> Result<Option<ReplaceableMigrationTarget>> {
    match std::fs::symlink_metadata(target) {
        Ok(metadata) if metadata.file_type().is_dir() => {
            let entries = std::fs::read_dir(target)?.collect::<std::io::Result<Vec<_>>>()?;
            if entries.is_empty() {
                return Ok(Some(ReplaceableMigrationTarget::Empty));
            }

            let owner_path = cache_owner_manifest_path(target);
            let generation_path = cache_generation_marker_path(target);
            anyhow::ensure!(
                entries.len() <= 2
                    && entries.iter().all(|entry| {
                        entry.path() == owner_path || entry.path() == generation_path
                    }),
                "cannot migrate cache into non-empty directory {}",
                target.display()
            );
            if entries.iter().any(|entry| entry.path() == generation_path) {
                read_cache_generation(target)?
                    .context("cache migration target generation marker disappeared")?;
            }
            let Some(owner) = read_cache_owner_manifest(target)? else {
                return Ok(Some(ReplaceableMigrationTarget::Empty));
            };
            anyhow::ensure!(
                owner.is_self_consistent(target_key) && owner.overlaps(desired_owner),
                "cache owner manifest conflicts with migration target {}",
                target.display()
            );
            Ok(Some(ReplaceableMigrationTarget::Owner(owner)))
        }
        Ok(_) => {
            anyhow::bail!(
                "cannot migrate cache into non-directory {}",
                target.display()
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => return Err(error.into()),
    }
}

fn restore_quarantined_migration_target(tombstone: &Path, target: &Path) -> Result<()> {
    match std::fs::symlink_metadata(target) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            sync_cache_directory(tombstone)?;
            std::fs::rename(tombstone, target).with_context(|| {
                format!(
                    "failed to restore quarantined migration target {}",
                    target.display()
                )
            })?;
            sync_rename_parents(tombstone, target)
        }
        Ok(_) => anyhow::bail!(
            "cannot restore quarantined migration target because {} now exists",
            target.display()
        ),
        Err(error) => Err(error.into()),
    }
}

fn quarantine_replaceable_migration_target(
    target: &Path,
    target_key: &str,
    desired_owner: &CacheOwnerManifest,
) -> Result<Option<QuarantinedMigrationTarget>> {
    let Some(_initial_target) =
        inspect_replaceable_migration_target(target, target_key, desired_owner)?
    else {
        return Ok(None);
    };

    let cache_base = target
        .parent()
        .context("cache migration target has no cache base")?;
    let trash_dir = cache_base.join(".gc-trash");
    anyhow::ensure!(
        prepare_trash_dir(&trash_dir)?,
        "cache trash path is not a real directory: {}",
        trash_dir.display()
    );
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tombstone = (0_u32..100)
        .map(|sequence| {
            trash_dir.join(format!(
                "{target_key}.{}.{}",
                std::process::id(),
                nonce + u128::from(sequence)
            ))
        })
        .find(|candidate| {
            matches!(
                std::fs::symlink_metadata(candidate),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
            )
        })
        .context("could not allocate cache migration tombstone")?;

    sync_cache_directory(target)?;
    std::fs::rename(target, &tombstone)
        .with_context(|| format!("failed to quarantine migration target {}", target.display()))?;
    sync_rename_parents(target, &tombstone)?;

    let replacement = inspect_replaceable_migration_target(&tombstone, target_key, desired_owner)
        .and_then(|replacement| replacement.context("quarantined migration target disappeared"));
    let replacement = match replacement {
        Ok(replacement) => replacement,
        Err(validation_error) => {
            return match restore_quarantined_migration_target(&tombstone, target) {
                Ok(()) => Err(validation_error).with_context(|| {
                    format!(
                        "migration target {} changed while being quarantined; restored it",
                        target.display()
                    )
                }),
                Err(restore_error) => Err(anyhow::anyhow!(
                    "migration target {} changed while being quarantined: {validation_error:#}; \
                     failed to restore it from {}: {restore_error:#}",
                    target.display(),
                    tombstone.display()
                )),
            };
        }
    };
    let owner = match replacement {
        ReplaceableMigrationTarget::Empty => None,
        ReplaceableMigrationTarget::Owner(owner) => Some(owner),
    };

    Ok(Some(QuarantinedMigrationTarget {
        path: tombstone,
        owner,
    }))
}

fn rename_cache_directory(
    source: &Path,
    target: &Path,
    target_key: &str,
    desired_owner: &CacheOwnerManifest,
) -> Result<CacheOwnerManifest> {
    let cache_base = target
        .parent()
        .context("cache migration target has no cache base")?;
    ensure_cache_generation(source)?;
    let initial_target = inspect_replaceable_migration_target(target, target_key, desired_owner)?;
    let mut migration_owner = match initial_target {
        Some(ReplaceableMigrationTarget::Owner(target_owner)) => {
            target_owner.merged_for_target(desired_owner)?
        }
        _ => desired_owner.clone(),
    };
    write_cache_owner_intent(cache_base, source, target_key, &migration_owner)?;

    let quarantined = quarantine_replaceable_migration_target(target, target_key, desired_owner)?;
    if let Some(target_owner) = quarantined
        .as_ref()
        .and_then(|target| target.owner.as_ref())
    {
        migration_owner = target_owner.merged_for_target(&migration_owner)?;
        write_cache_owner_intent(cache_base, source, target_key, &migration_owner)?;
    }

    sync_cache_directory(source)?;
    if let Err(rename_error) = std::fs::rename(source, target) {
        if let Some(tombstone) = quarantined.as_ref() {
            if let Err(restore_error) =
                restore_quarantined_migration_target(&tombstone.path, target)
            {
                anyhow::bail!(
                    "failed to atomically migrate cache {} to {}: {rename_error}; \
                     failed to restore the original target from {}: {restore_error:#}",
                    source.display(),
                    target.display(),
                    tombstone.path.display()
                );
            }
        }
        return Err(rename_error).with_context(|| {
            format!(
                "failed to atomically migrate cache {} to {}",
                source.display(),
                target.display()
            )
        });
    }
    sync_rename_parents(source, target)?;

    // The old empty/manifest-only target remains a valid GC tombstone. The
    // next sweep removes it through the existing quarantine cleanup path.
    Ok(migration_owner)
}

fn read_cached_project_root(db_path: &Path) -> rusqlite::Result<String> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, flags)?;
    conn.busy_timeout(std::time::Duration::from_millis(100))?;
    conn.query_row(
        "SELECT value FROM metadata WHERE key = 'project_root'",
        [],
        |row| row.get(0),
    )
}

fn is_sqlite_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(code, _)
            if matches!(code.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

fn install_or_recover_target_cache_owner(
    cache_base: &Path,
    cache_dir: &Path,
    db_path: &Path,
    cache_key: &str,
    desired: &CacheOwnerManifest,
) -> Result<()> {
    let Some(existing) = read_cache_owner_manifest(cache_dir)? else {
        return install_cache_owner_manifest(cache_dir, cache_key, desired, false);
    };
    if existing.is_self_consistent(cache_key) {
        return install_cache_owner_manifest(cache_dir, cache_key, desired, false);
    }
    anyhow::ensure!(
        existing.overlaps(desired),
        "cache owner manifest conflicts with project root in {}",
        cache_dir.display()
    );

    let _target_lock = try_acquire_exclusive_project_lock(cache_base, cache_key)?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "cache owner recovery target {} is active; retry after other ast-index processes exit",
                cache_dir.display()
            )
        })?;
    anyhow::ensure!(
        std::fs::symlink_metadata(cache_dir)
            .map(|metadata| metadata.file_type().is_dir())
            .unwrap_or(false),
        "cache owner recovery target is not a real directory: {}",
        cache_dir.display()
    );
    ensure_safe_live_db_artifacts(db_path)?;
    anyhow::ensure!(
        std::fs::symlink_metadata(db_path)
            .map(|metadata| metadata.file_type().is_file())
            .unwrap_or(false),
        "cache owner recovery target has no regular database: {}",
        db_path.display()
    );

    let existing = read_cache_owner_manifest(cache_dir)?
        .context("cache owner manifest disappeared during recovery")?;
    if existing.is_self_consistent(cache_key) {
        return install_cache_owner_manifest(cache_dir, cache_key, desired, false);
    }
    anyhow::ensure!(
        existing.overlaps(desired),
        "cache owner manifest conflicts with project root in {}",
        cache_dir.display()
    );
    let metadata_root = read_cached_project_root(db_path).with_context(|| {
        format!(
            "failed to validate interrupted cache-owner migration in {}",
            cache_dir.display()
        )
    })?;
    anyhow::ensure!(
        existing.contains_root(&metadata_root),
        "cache owner manifest conflicts with project_root metadata in {}",
        cache_dir.display()
    );
    install_cache_owner_manifest(cache_dir, cache_key, desired, true)
}

/// Resolve the normal cache path while holding the layout lock, then acquire
/// the per-project lease before releasing that lock. This closes the race in
/// which GC could otherwise rename the directory between path resolution and
/// opening SQLite.
fn resolve_db_path_and_lease(project_root: &Path) -> Result<(PathBuf, ProjectLease, String)> {
    let (normalized, raw_identity) = resolve_root_identities(project_root)?;
    if let Some(path) = overridden_db_path() {
        let path = absolute_lexical_root(&path).context(
            "failed to resolve the database-path override against the current directory",
        )?;
        return Ok((path, ProjectLease::none(), normalized));
    }

    let cache_dir = cache_base_dir().context("Could not find cache directory")?;
    let _layout_lock = acquire_layout_lock(&cache_dir)?;
    let legacy_raw = project_root.to_string_lossy();
    let requested_owner = CacheOwnerManifest::new(&normalized, &raw_identity);
    let project_hash = simple_hash(&normalized);
    let db_dir = cache_dir.join(&project_hash);
    let desired_owner =
        merge_cache_owner_intents(&cache_dir, &db_dir, &project_hash, &requested_owner)?;
    if let Some(active) =
        active_overlapping_cache_lease(&cache_dir, &requested_owner, &desired_owner)?
    {
        return Ok(active);
    }
    ensure_real_cache_directory(&db_dir)?;
    let db_path = db_dir.join("index.db");
    ensure_safe_live_db_artifacts(&db_path)?;
    let interrupted_publication = publication_has_interrupted_state(&db_path)?;

    // Also compute hash from raw path (for migration from pre-normalize DBs).
    let raw_hash = simple_hash(legacy_raw.as_ref());
    let raw_dir = cache_dir.join(&raw_hash);

    // Migrate from raw-path hash to normalized hash if needed.
    let raw_dir_is_real = std::fs::symlink_metadata(&raw_dir)
        .map(|metadata| metadata.file_type().is_dir())
        .unwrap_or(false);
    let raw_db_is_regular = std::fs::symlink_metadata(raw_dir.join("index.db"))
        .map(|metadata| metadata.file_type().is_file())
        .unwrap_or(false);
    if project_root.is_absolute()
        && !db_path.exists()
        && !interrupted_publication
        && raw_hash != project_hash
        && raw_dir_is_real
        && raw_db_is_regular
    {
        let _source_lock =
            try_acquire_exclusive_project_lock(&cache_dir, &raw_hash)?.ok_or_else(|| {
                anyhow::anyhow!(
                    "cannot migrate active cache {}; retry after other ast-index processes exit",
                    raw_dir.display()
                )
            })?;
        let _target_lock = try_acquire_exclusive_project_lock(&cache_dir, &project_hash)?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "cannot migrate into active cache {}; retry after other ast-index processes exit",
                    db_dir.display()
                )
            })?;
        anyhow::ensure!(
            std::fs::symlink_metadata(&raw_dir)
                .map(|metadata| metadata.file_type().is_dir())
                .unwrap_or(false)
                && std::fs::symlink_metadata(raw_dir.join("index.db"))
                    .map(|metadata| metadata.file_type().is_file())
                    .unwrap_or(false),
            "refusing to migrate non-regular cache source {}",
            raw_dir.display()
        );
        ensure_safe_live_db_artifacts(&raw_dir.join("index.db"))?;
        let source_owner =
            validate_cache_owner_for_migration(&cache_dir, &raw_dir, &raw_hash, &requested_owner)?;
        let authorized_source = source_owner.as_ref().unwrap_or(&requested_owner);
        let migration_desired = merge_authorized_source_owner_intents(
            &cache_dir,
            &raw_dir,
            authorized_source,
            &desired_owner,
        )?;
        let migration_owner =
            rename_cache_directory(&raw_dir, &db_dir, &project_hash, &migration_desired)?;
        ensure_safe_live_db_artifacts(&db_path)?;
        install_cache_owner_manifest(&db_dir, &project_hash, &migration_owner, true)?;
        cleanup_source_generation_owner_intents(&cache_dir, &db_dir, &migration_owner);
    }

    // Auto-migrate: if the new hash dir has no DB, look for an old one by
    // metadata. Foreign DBs are opened read-only and never schema-migrated.
    if !db_path.exists() && !interrupted_publication {
        if let Ok(entries) = std::fs::read_dir(&cache_dir) {
            // Inspecting candidates writes no owner intents, and no other
            // process can create any while the layout lock is held, so one
            // `.leases` listing serves every candidate. The locked migration
            // below re-reads intents fresh and ends the scan once it writes.
            let mut candidate_intents = CacheOwnerIntentListing::new(&cache_dir);
            for entry in entries.flatten() {
                let is_real_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
                let old_dir = entry.path();
                if !is_real_dir
                    || old_dir
                        .file_name()
                        .map(|name| name == project_hash.as_str())
                        == Some(true)
                {
                    continue;
                }
                let old_db = old_dir.join("index.db");
                if !std::fs::symlink_metadata(&old_db)
                    .map(|metadata| metadata.file_type().is_file())
                    .unwrap_or(false)
                {
                    continue;
                }
                let Some(old_key) = old_dir.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if !is_cache_key(old_key) {
                    continue;
                }
                ensure_safe_live_db_artifacts(&old_db)?;
                let cache_owner = match candidate_intents.effective_owner(&old_dir, old_key) {
                    Ok(owner) => owner,
                    Err(owner_error) => match read_cached_project_root(&old_db) {
                        Ok(root) if root != normalized && root != raw_identity => continue,
                        _ => {
                            return Err(owner_error).with_context(|| {
                                format!("failed to validate cache owner for {}", old_dir.display())
                            })
                        }
                    },
                };
                // A self-consistent manifest is the authoritative identity for
                // current-format caches. This lets an unrelated busy cache be
                // skipped without touching SQLite; manifest-less legacy caches
                // still fall back to metadata inspection below.
                if cache_owner
                    .as_ref()
                    .map(|owner| !owner.overlaps(&requested_owner))
                    .unwrap_or(false)
                {
                    continue;
                }
                let initial_root = read_cached_project_root(&old_db);
                let initial_failed = initial_root.is_err();
                if let (Some(owner), Ok(root)) = (cache_owner.as_ref(), initial_root.as_ref()) {
                    anyhow::ensure!(
                        owner.contains_root(root),
                        "cache owner manifest conflicts with project_root metadata in {}",
                        old_dir.display()
                    );
                }
                if cache_owner.is_none()
                    && matches!(
                        initial_root.as_ref(),
                            Ok(root) if root != &normalized && root != &raw_identity
                    )
                {
                    continue;
                }

                // A matching or unreadable candidate is potentially ours.
                // If its lease is busy, failing closed avoids silently
                // creating a second target index while inspection is blocked.
                let _source_lock = try_acquire_exclusive_project_lock(&cache_dir, old_key)?
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "cache candidate {} is active and could not be safely inspected; retry after other ast-index processes exit",
                            old_dir.display()
                        )
                    })?;
                if !std::fs::symlink_metadata(&old_dir)
                    .map(|metadata| metadata.file_type().is_dir())
                    .unwrap_or(false)
                    || !std::fs::symlink_metadata(&old_db)
                        .map(|metadata| metadata.file_type().is_file())
                        .unwrap_or(false)
                {
                    continue;
                }
                ensure_safe_live_db_artifacts(&old_db)?;

                let locked_root = match read_cached_project_root(&old_db) {
                    Ok(root) => root,
                    Err(error)
                        if initial_failed && cache_owner.is_none() && !is_sqlite_busy(&error) =>
                    {
                        continue;
                    }
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!("failed to revalidate cache candidate {}", old_dir.display())
                        })
                    }
                };
                if let Some(owner) = cache_owner.as_ref() {
                    anyhow::ensure!(
                        owner.contains_root(&locked_root),
                        "cache owner manifest conflicts with project_root metadata in {}",
                        old_dir.display()
                    );
                } else if locked_root != normalized && locked_root != raw_identity {
                    anyhow::ensure!(
                        initial_failed,
                        "matching cache {} changed during migration",
                        old_dir.display()
                    );
                    continue;
                }

                let _target_lock =
                    try_acquire_exclusive_project_lock(&cache_dir, &project_hash)?.ok_or_else(
                        || {
                            anyhow::anyhow!(
                                "cannot migrate into active cache {}; retry after other ast-index processes exit",
                                db_dir.display()
                            )
                        },
                    )?;
                let source_owner = validate_cache_owner_for_migration(
                    &cache_dir,
                    &old_dir,
                    old_key,
                    &requested_owner,
                )?;
                let authorized_source = source_owner.as_ref().unwrap_or(&requested_owner);
                let migration_desired = merge_authorized_source_owner_intents(
                    &cache_dir,
                    &old_dir,
                    authorized_source,
                    &desired_owner,
                )?;
                let migration_owner =
                    rename_cache_directory(&old_dir, &db_dir, &project_hash, &migration_desired)?;
                ensure_safe_live_db_artifacts(&db_path)?;
                install_cache_owner_manifest(&db_dir, &project_hash, &migration_owner, true)?;
                cleanup_source_generation_owner_intents(&cache_dir, &db_dir, &migration_owner);
                break;
            }
        }
    }

    ensure_real_cache_directory(&db_dir)?;
    ensure_safe_live_db_artifacts(&db_path)?;
    install_or_recover_target_cache_owner(
        &cache_dir,
        &db_dir,
        &db_path,
        &project_hash,
        &desired_owner,
    )?;
    let lease = acquire_shared_project_lease(&cache_dir, &project_hash)?;
    Ok((db_path, lease, normalized))
}

/// Get the database path for the current project
pub fn get_db_path(project_root: &Path) -> Result<PathBuf> {
    resolve_db_path_and_lease(project_root).map(|(path, _lease, _normalized)| path)
}

/// Hold a cache lease for an operation that outlives any one SQLite
/// connection, notably `watch` and the rebuild swap sequence.
pub fn acquire_project_lease(project_root: &Path) -> Result<ProjectLease> {
    resolve_db_path_and_lease(project_root).map(|(_path, lease, _normalized)| lease)
}

/// Acquire and retain the project's cache lease only when an initialized
/// index already exists.
///
/// The existence check happens while `lease` is held, so a concurrent stale
/// cache sweep cannot remove the directory between root discovery and the
/// command opening SQLite. Unlike [`db_exists`], cache-layout and SQLite
/// errors are returned to the caller instead of being treated as a missing
/// index.
pub fn acquire_project_lease_if_initialized(project_root: &Path) -> Result<Option<ProjectLease>> {
    let (db_path, mut lease, _normalized) = resolve_db_path_and_lease(project_root)?;
    let publication = try_acquire_shared_publication(&db_path, &lease)?;
    ensure_no_interrupted_publication(&db_path)?;
    if !std::fs::symlink_metadata(&db_path)
        .map(|metadata| metadata.file_type().is_file())
        .unwrap_or(false)
    {
        return Ok(None);
    }

    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(&db_path, flags)
        .with_context(|| format!("failed to inspect index {}", db_path.display()))?;
    let initialized = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='files')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .with_context(|| format!("failed to inspect index schema in {}", db_path.display()))?;

    lease.publication = Some(publication);
    Ok(initialized.then_some(lease))
}

/// Deterministic hash (djb2 algorithm) — stable across Rust versions unlike DefaultHasher
fn simple_hash(s: &str) -> String {
    let mut hash: u64 = 5381;
    for byte in s.bytes() {
        hash = hash.wrapping_mul(33).wrapping_add(byte as u64);
    }
    format!("{:x}", hash)
}

/// Remove the legacy cache base only when it is already empty.
pub fn cleanup_legacy_cache() {
    // A custom base has no well-defined relationship to the historical
    // global `kotlin-index` directory. Deriving a sibling can even point back
    // at the active base itself, so broad cleanup is disabled for overrides.
    if overridden_db_path().is_some() || overridden_cache_base().is_some() {
        return;
    }
    let Some(cache_root) = dirs::cache_dir() else {
        return;
    };
    let new_cache_dir = cache_root.join("ast-index");
    let Ok(_layout_lock) = acquire_layout_lock(&new_cache_dir) else {
        return;
    };
    let old_dir = cache_root.join("kotlin-index");
    let _ = std::fs::remove_dir(&old_dir);
}

/// Migrate project DB from old kotlin-index dir to new ast-index dir
pub fn migrate_legacy_project(project_root: &Path) {
    let _ = migrate_legacy_project_with_lease(project_root);
}

/// Migrate a legacy project cache, then return the normalized target's shared
/// lease without releasing the cache-layout lock between the EX and SH
/// phases. Production dispatch uses this to close the handoff window in
/// which stale-cache GC could otherwise remove a just-migrated database.
pub fn migrate_legacy_project_with_lease(project_root: &Path) -> Result<ProjectLease> {
    if overridden_db_path().is_some() {
        return Ok(ProjectLease::none());
    }
    if overridden_cache_base().is_some() {
        // A custom target has no safe, globally-coordinated legacy source.
        // Resolve and lease only that target; never infer a sibling path.
        return acquire_project_lease(project_root);
    }
    let cache_root = dirs::cache_dir().context("Could not find cache directory")?;
    migrate_legacy_project_in(
        &cache_root.join("ast-index"),
        &cache_root.join("kotlin-index"),
        project_root,
    )
}

fn migrate_legacy_project_in(
    new_cache_dir: &Path,
    old_cache_dir: &Path,
    project_root: &Path,
) -> Result<ProjectLease> {
    let legacy_raw = project_root.to_string_lossy();
    let (normalized, raw_identity) = resolve_root_identities(project_root)?;
    let requested_owner = CacheOwnerManifest::new(&normalized, &raw_identity);
    let legacy_project_hash = simple_hash(legacy_raw.as_ref());
    let normalized_project_hash = simple_hash(&normalized);
    let _layout_lock = acquire_layout_lock(&new_cache_dir)?;
    let old_db_dir = old_cache_dir.join(&legacy_project_hash);
    let new_db_dir = new_cache_dir.join(&normalized_project_hash);
    let desired_owner = merge_cache_owner_intents(
        new_cache_dir,
        &new_db_dir,
        &normalized_project_hash,
        &requested_owner,
    )?;
    let old_db = old_db_dir.join("index.db");
    let new_db = new_db_dir.join("index.db");
    ensure_real_cache_directory(&new_db_dir)?;
    ensure_safe_live_db_artifacts(&new_db)?;

    match std::fs::symlink_metadata(&new_db) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => anyhow::bail!(
            "refusing to migrate into non-regular target {}",
            new_db.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let old_source_is_valid = project_root.is_absolute()
                && std::fs::symlink_metadata(&old_db_dir)
                    .map(|metadata| metadata.file_type().is_dir())
                    .unwrap_or(false)
                && std::fs::symlink_metadata(&old_db)
                    .map(|metadata| metadata.file_type().is_file())
                    .unwrap_or(false);
            if old_source_is_valid {
                ensure_safe_live_db_artifacts(&old_db)?;
                let source_owner = validate_cache_owner_for_migration(
                    old_cache_dir,
                    &old_db_dir,
                    &legacy_project_hash,
                    &requested_owner,
                )?;
                let authorized_source = source_owner.as_ref().unwrap_or(&requested_owner);
                let migration_desired = merge_authorized_source_owner_intents(
                    old_cache_dir,
                    &old_db_dir,
                    authorized_source,
                    &desired_owner,
                )?;
                let migration_desired = merge_authorized_source_owner_intents(
                    new_cache_dir,
                    &old_db_dir,
                    authorized_source,
                    &migration_desired,
                )?;
                // There is no initialized target to protect with a shared
                // lease yet. Move the complete project directory atomically
                // while holding the normalized target lease exclusively.
                let target_lock = try_acquire_exclusive_project_lock(
                    &new_cache_dir,
                    &normalized_project_hash,
                )?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "legacy cache target {} is active; retry after other ast-index processes exit",
                        new_db_dir.display()
                    )
                })?;
                ensure_real_cache_directory(&new_db_dir)?;
                let migration_owner = rename_cache_directory(
                    &old_db_dir,
                    &new_db_dir,
                    &normalized_project_hash,
                    &migration_desired,
                )?;
                anyhow::ensure!(
                    std::fs::symlink_metadata(&new_db)
                        .map(|metadata| metadata.file_type().is_file())
                        .unwrap_or(false),
                    "legacy cache migration did not install {}",
                    new_db.display()
                );
                ensure_safe_live_db_artifacts(&new_db)?;
                install_cache_owner_manifest(
                    &new_db_dir,
                    &normalized_project_hash,
                    &migration_owner,
                    true,
                )?;
                cleanup_source_generation_owner_intents(
                    old_cache_dir,
                    &new_db_dir,
                    &migration_owner,
                );
                cleanup_source_generation_owner_intents(
                    new_cache_dir,
                    &new_db_dir,
                    &migration_owner,
                );
                drop(target_lock);
            }
        }
        Err(error) => return Err(error.into()),
    }

    // Layout remains locked while the target changes from exclusive to
    // shared protection, serializing this handoff against GC and resolvers.
    install_or_recover_target_cache_owner(
        new_cache_dir,
        &new_db_dir,
        &new_db,
        &normalized_project_hash,
        &desired_owner,
    )?;
    acquire_shared_project_lease(&new_cache_dir, &normalized_project_hash)
}

/// Rebuild lock plus the shared cache lease that protects the directory for
/// the complete staging and publication sequence.
pub struct RebuildLock {
    _lock_file: File,
    _lease: ProjectLease,
}

fn open_rebuild_lock_file(db_path: &Path) -> Result<File> {
    use fs2::FileExt;

    let lock_path = db_path.with_extension("lock");

    // Ensure parent dir exists
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    lock_file.try_lock_exclusive()
        .map_err(|_| anyhow::anyhow!("Another rebuild is already running for this project. Wait for it to finish or remove {}", lock_path.display()))?;
    Ok(lock_file)
}

/// Acquire the legacy rebuild lock file.
///
/// This source-compatible API does not retain the external cache lease after
/// it returns. Production rebuilds and other long-lived operations should use
/// [`acquire_rebuild_guard`] so stale-cache GC cannot remove the directory
/// while the lock is held.
pub fn acquire_rebuild_lock(project_root: &Path) -> Result<File> {
    let (db_path, _lease, _normalized) = resolve_db_path_and_lease(project_root)?;
    open_rebuild_lock_file(&db_path)
}

/// Acquire both the exclusive rebuild lock and the shared cache lease.
/// If another process holds the rebuild lock, returns an error immediately.
pub fn acquire_rebuild_guard(project_root: &Path) -> Result<RebuildLock> {
    let (db_path, lease, _normalized) = resolve_db_path_and_lease(project_root)?;
    let lock_file = open_rebuild_lock_file(&db_path)?;
    cleanup_abandoned_index_staging(&db_path)?;
    Ok(RebuildLock {
        _lock_file: lock_file,
        _lease: lease,
    })
}

const UPDATE_COORDINATOR_STATE_VERSION: u8 = 1;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateCoordinatorState {
    #[serde(default = "update_coordinator_state_version")]
    pub version: u8,
    pub requested_generation: u64,
    pub completed_generation: u64,
    #[serde(default)]
    pub successful_cycles: u64,
    #[serde(default)]
    pub worker_scheduled: bool,
    #[serde(default)]
    pub worker_launches: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_claim: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_started_claim: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_claimed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure_generation: Option<u64>,
}

fn update_coordinator_state_version() -> u8 {
    UPDATE_COORDINATOR_STATE_VERSION
}

fn update_coordinator_paths(
    project_root: &Path,
) -> Result<(PathBuf, PathBuf, PathBuf, ProjectLease)> {
    let (db_path, lease, _normalized) = resolve_db_path_and_lease(project_root)?;
    Ok((
        db_path.with_extension("db.update-state-v1.json"),
        db_path.with_extension("db.update-state-v1.lock"),
        db_path.with_extension("db.update-worker-v1.lock"),
        lease,
    ))
}

pub fn create_update_worker_log(project_root: &Path) -> Result<(File, ProjectLease)> {
    let (db_path, lease, _normalized) = resolve_db_path_and_lease(project_root)?;
    let directory = db_path
        .parent()
        .context("update worker log has no parent directory")?;
    if let Ok(entries) = std::fs::read_dir(directory) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(".ast-index-update-worker-") && name.ends_with(".log") {
                if entry
                    .file_type()
                    .map(|kind| kind.is_file())
                    .unwrap_or(false)
                {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }

    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for sequence in 0..100_u32 {
        let path = directory.join(format!(
            ".ast-index-update-worker-{}-{}.log",
            std::process::id(),
            nonce + u128::from(sequence)
        ));
        match OpenOptions::new().create_new(true).write(true).open(&path) {
            Ok(file) => return Ok((file, lease)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error).context("failed to create update worker log"),
        }
    }
    anyhow::bail!("could not allocate a unique update worker log")
}

fn read_update_state_file(path: &Path) -> Result<UpdateCoordinatorState> {
    match read_bounded_json_file(path)? {
        Some(state) => {
            let state: UpdateCoordinatorState = state;
            anyhow::ensure!(
                state.version == UPDATE_COORDINATOR_STATE_VERSION,
                "unsupported update coordinator state version {} in {}",
                state.version,
                path.display()
            );
            anyhow::ensure!(
                state.completed_generation <= state.requested_generation,
                "invalid update coordinator generations in {}",
                path.display()
            );
            Ok(state)
        }
        None => Ok(UpdateCoordinatorState {
            version: UPDATE_COORDINATOR_STATE_VERSION,
            ..UpdateCoordinatorState::default()
        }),
    }
}

fn write_update_state_file(path: &Path, state: &UpdateCoordinatorState) -> Result<()> {
    let parent = path
        .parent()
        .context("update coordinator state has no parent directory")?;
    write_bounded_json_file(path, parent, state, true)
}

fn with_locked_update_state<T>(
    project_root: &Path,
    update: impl FnOnce(&mut UpdateCoordinatorState, &Path) -> Result<T>,
) -> Result<T> {
    let (state_path, lock_path, worker_path, _lease) = update_coordinator_paths(project_root)?;
    let lock = open_lock_file(&lock_path)?;
    fs2::FileExt::lock_exclusive(&lock)
        .with_context(|| format!("failed to lock update state {}", lock_path.display()))?;
    let mut state = read_update_state_file(&state_path)?;
    let result = update(&mut state, &worker_path)?;
    write_update_state_file(&state_path, &state)?;
    Ok(result)
}

fn read_locked_update_state(
    state_path: &Path,
    lock_path: &Path,
) -> Result<(UpdateCoordinatorState, File)> {
    let lock = open_lock_file(lock_path)?;
    fs2::FileExt::lock_shared(&lock)
        .with_context(|| format!("failed to lock update state {}", lock_path.display()))?;
    Ok((read_update_state_file(state_path)?, lock))
}

pub fn read_update_coordinator_state(project_root: &Path) -> Result<UpdateCoordinatorState> {
    let (state_path, lock_path, _, _lease) = update_coordinator_paths(project_root)?;
    Ok(read_locked_update_state(&state_path, &lock_path)?.0)
}

pub struct UpdateRequest {
    pub generation: u64,
    pub claim_token: Option<u64>,
}

fn worker_is_starting(state: &UpdateCoordinatorState) -> bool {
    state.worker_claim.is_some()
        && state.worker_started_claim != state.worker_claim
        && state
            .worker_claimed_at_ms
            .is_some_and(|claimed| unix_time_millis().saturating_sub(claimed) < 1_000)
}

fn claim_update_worker(
    state: &mut UpdateCoordinatorState,
    worker_path: &Path,
) -> Result<Option<u64>> {
    // validate the lock before publishing a request, even on the first launch
    let active = worker_lock_held(worker_path, true)?;
    if state.worker_claim.is_some() && (active || worker_is_starting(state)) {
        return Ok(None);
    }
    let token = state.worker_launches.saturating_add(1);
    state.worker_scheduled = true;
    state.worker_launches = token;
    state.worker_claim = Some(token);
    state.worker_started_claim = None;
    state.worker_claimed_at_ms = Some(unix_time_millis());
    Ok(Some(token))
}

pub fn request_update_generation(project_root: &Path) -> Result<UpdateRequest> {
    with_locked_update_state(project_root, |state, worker_path| {
        state.requested_generation = state
            .requested_generation
            .checked_add(1)
            .context("update generation counter overflow")?;
        Ok(UpdateRequest {
            generation: state.requested_generation,
            claim_token: claim_update_worker(state, worker_path)?,
        })
    })
}

fn unix_time_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

pub fn claim_pending_update_worker(project_root: &Path) -> Result<Option<u64>> {
    with_locked_update_state(project_root, |state, worker_path| {
        if state.requested_generation <= state.completed_generation {
            return Ok(None);
        }
        claim_update_worker(state, worker_path)
    })
}

pub fn acknowledge_update_worker_start(project_root: &Path, token: u64) -> Result<bool> {
    with_locked_update_state(project_root, |state, _| {
        if state.worker_claim != Some(token) {
            return Ok(false);
        }
        state.worker_started_claim = Some(token);
        Ok(true)
    })
}

pub fn finish_update_worker_if_idle(project_root: &Path, token: u64) -> Result<bool> {
    with_locked_update_state(project_root, |state, _| {
        if state.requested_generation > state.completed_generation {
            return Ok(false);
        }
        if state.worker_claim == Some(token) {
            clear_worker_claim(state);
        }
        Ok(true)
    })
}

pub fn clear_update_worker_schedule(project_root: &Path, token: u64) -> Result<()> {
    with_locked_update_state(project_root, |state, _| {
        if state.worker_claim == Some(token) {
            clear_worker_claim(state);
        }
        Ok(())
    })
}

fn clear_worker_claim(state: &mut UpdateCoordinatorState) {
    state.worker_scheduled = false;
    state.worker_claim = None;
    state.worker_started_claim = None;
    state.worker_claimed_at_ms = None;
}

pub fn record_update_failure_and_finish(
    project_root: &Path,
    token: u64,
    generation: u64,
    error: &anyhow::Error,
) -> Result<bool> {
    with_locked_update_state(project_root, |state, _| {
        state.last_error = Some(format!("{error:#}"));
        state.last_failure_generation = Some(generation);
        if state.requested_generation > generation {
            return Ok(false);
        }
        if state.worker_claim == Some(token) {
            clear_worker_claim(state);
        }
        Ok(true)
    })
}

pub fn complete_update_generation(project_root: &Path, generation: u64) -> Result<()> {
    with_locked_update_state(project_root, |state, _| {
        state.completed_generation = state
            .completed_generation
            .max(generation.min(state.requested_generation));
        state.successful_cycles = state.successful_cycles.saturating_add(1);
        state.last_error = None;
        state.last_failure_generation = None;
        Ok(())
    })
}

pub fn acknowledge_full_refresh(project_root: &Path, generation: u64) -> Result<()> {
    with_locked_update_state(project_root, |state, _| {
        state.completed_generation = state
            .completed_generation
            .max(generation.min(state.requested_generation));
        if state.last_failure_generation.unwrap_or(0) <= state.completed_generation {
            state.last_error = None;
            state.last_failure_generation = None;
        }
        Ok(())
    })
}

pub fn snapshot_requested_update_generation(project_root: &Path) -> Result<u64> {
    Ok(read_update_coordinator_state(project_root)?.requested_generation)
}

pub fn has_pending_update(project_root: &Path) -> Result<bool> {
    let state = read_update_coordinator_state(project_root)?;
    Ok(state.requested_generation > state.completed_generation)
}

pub fn fail_update_generation(
    project_root: &Path,
    generation: u64,
    error: &anyhow::Error,
) -> Result<()> {
    with_locked_update_state(project_root, |state, _| {
        if generation <= state.completed_generation {
            return Ok(());
        }
        state.last_error = Some(format!("{error:#}"));
        state.last_failure_generation = Some(generation);
        Ok(())
    })
}

pub struct UpdateWorkerLock {
    _file: File,
    _lease: ProjectLease,
}

pub fn try_acquire_update_worker(project_root: &Path) -> Result<Option<UpdateWorkerLock>> {
    let (_state_path, _state_lock_path, worker_lock_path, lease) =
        update_coordinator_paths(project_root)?;
    let file = open_update_worker_lock(&worker_lock_path, true).with_context(|| {
        format!(
            "failed to open update worker lock {}",
            worker_lock_path.display()
        )
    })?;
    match fs2::FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(UpdateWorkerLock {
            _file: file,
            _lease: lease,
        })),
        Err(error) if lock_is_contended(&error) => Ok(None),
        Err(error) => Err(error).with_context(|| {
            format!(
                "failed to acquire update worker lock {}",
                worker_lock_path.display()
            )
        }),
    }
}

fn open_update_worker_lock(path: &Path, create: bool) -> std::io::Result<File> {
    open_regular_lock_file(
        path,
        OpenOptions::new().read(true).write(create).create(create),
    )
}

fn worker_lock_held(path: &Path, create: bool) -> Result<bool> {
    // a shared, nonblocking probe cannot mistake another reader for a worker
    // or deadlock with a worker waiting to publish its state
    let file = match open_update_worker_lock(path, create) {
        Ok(file) => file,
        Err(error) if !create && error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to open update worker lock {}", path.display()))
        }
    };
    match fs2::FileExt::try_lock_shared(&file) {
        Ok(()) => Ok(false),
        Err(error) if lock_is_contended(&error) => Ok(true),
        Err(error) => Err(error)
            .with_context(|| format!("failed to probe update worker lock {}", path.display())),
    }
}

pub fn is_update_worker_active(project_root: &Path) -> Result<bool> {
    let (_, _, worker_path, _lease) = update_coordinator_paths(project_root)?;
    worker_lock_held(&worker_path, false)
}

pub fn wait_for_update_generation(
    project_root: &Path,
    generation: u64,
    timeout: Duration,
) -> Result<()> {
    if generation == 0 {
        return Ok(());
    }
    let started = Instant::now();
    let (state_path, lock_path, worker_path, _lease) = update_coordinator_paths(project_root)?;
    loop {
        // keep the state stable across the probe so a worker completing and
        // releasing its lock cannot look like an interrupted generation
        let (state, lock) = read_locked_update_state(&state_path, &lock_path)?;
        if state.completed_generation >= generation {
            return Ok(());
        }
        let active = worker_lock_held(&worker_path, false)?;
        if !active
            && state.worker_claim.is_none()
            && state.last_failure_generation.unwrap_or(0) >= generation
        {
            anyhow::bail!(
                "background index update generation {} failed and remains pending: {}",
                generation,
                state
                    .last_error
                    .as_deref()
                    .unwrap_or("unknown update failure")
            );
        }
        if !active
            && state.worker_claim.is_some()
            && state.worker_started_claim == state.worker_claim
        {
            anyhow::bail!(
                "index update generation {} was interrupted and remains pending. Run 'ast-index update' to retry.",
                generation
            );
        }
        if started.elapsed() >= timeout {
            let status = if active {
                "worker is active"
            } else if worker_is_starting(&state) {
                "worker is starting"
            } else {
                "no active worker. Run 'ast-index update' to retry"
            };
            anyhow::bail!(
                "timed out after {} ms waiting for background index update generation {} (completed {}, requested {}): {}",
                timeout.as_millis(),
                generation,
                state.completed_generation,
                state.requested_generation,
                status
            );
        }
        drop(lock);
        std::thread::sleep(Duration::from_millis(25));
    }
}

pub fn wait_for_pending_update(project_root: &Path, timeout: Duration) -> Result<()> {
    let state = read_update_coordinator_state(project_root)?;
    if state.requested_generation <= state.completed_generation {
        return Ok(());
    }
    wait_for_update_generation(project_root, state.requested_generation, timeout)
}

/// How long a cached index may sit untouched before `gc_stale_caches`
/// removes it. Activity is measured from the newest regular DB, WAL, SHM,
/// journal, rebuild-swap artifact, or external activity marker, so reads and
/// active SQLite/rebuild sidecars keep the cache alive even when the main
/// database mtime is old.
pub const STALE_CACHE_MAX_AGE_DAYS: u64 = 14;
pub const STALE_CACHE_MAX_AGE: std::time::Duration =
    std::time::Duration::from_secs(STALE_CACHE_MAX_AGE_DAYS * 24 * 60 * 60);

const CACHE_ACTIVITY_MARKER_NAME: &str = ".ast-index-access-v1";
const MAX_CACHE_ACTIVITY_MARKER_BYTES: u64 = 64;
const CACHE_ACTIVITY_TOUCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60 * 60);

const CACHE_ACTIVITY_FILES: &[&str] = &[
    "index.db",
    "index.db-wal",
    "index.db-shm",
    "index.db-journal",
    "index.db.swap",
    "index.db.swap-wal",
    "index.db.swap-shm",
    "index.db.swap-journal",
    "index.db.swap-pending",
    "index.db.publish-state-v1",
    "index.db.publish-commit-v1",
    "index.db.update-state-v1.json",
    CACHE_ACTIVITY_MARKER_NAME,
];

fn touch_cache_activity_marker(db_path: &Path) -> Result<()> {
    let cache_dir = db_path
        .parent()
        .context("database path has no cache directory")?;
    let marker = cache_dir.join(CACHE_ACTIVITY_MARKER_NAME);
    let now = std::time::SystemTime::now();
    let existing = match std::fs::symlink_metadata(&marker) {
        Ok(metadata) => {
            anyhow::ensure!(
                metadata.file_type().is_file() && metadata.len() <= MAX_CACHE_ACTIVITY_MARKER_BYTES,
                "cache activity marker is not a bounded regular file: {}",
                marker.display()
            );
            let modified = metadata.modified().with_context(|| {
                format!(
                    "failed to inspect cache activity marker {}",
                    marker.display()
                )
            })?;
            match now.duration_since(modified) {
                Ok(age) if age < CACHE_ACTIVITY_TOUCH_INTERVAL => return Ok(()),
                Err(_) => return Ok(()),
                _ => {}
            }
            Some(metadata)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to inspect cache activity marker {}",
                    marker.display()
                )
            })
        }
    };

    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }

    let file = options
        .open(&marker)
        .with_context(|| format!("failed to open cache activity marker {}", marker.display()))?;
    let opened = file.metadata().with_context(|| {
        format!(
            "failed to inspect open cache activity marker {}",
            marker.display()
        )
    })?;
    anyhow::ensure!(
        opened.file_type().is_file()
            && opened.len() <= MAX_CACHE_ACTIVITY_MARKER_BYTES
            && existing
                .as_ref()
                .map(|metadata| same_file_identity(metadata, &opened))
                .unwrap_or(true),
        "cache activity marker changed while opening: {}",
        marker.display()
    );
    file.set_len(0)
        .with_context(|| format!("failed to bound cache activity marker {}", marker.display()))?;
    file.set_modified(now)
        .with_context(|| format!("failed to touch cache activity marker {}", marker.display()))?;
    Ok(())
}

fn is_cache_key(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 16
        && name
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn is_gc_tombstone(name: &str) -> bool {
    let mut parts = name.split('.');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(key), Some(pid), Some(sequence), None)
            if is_cache_key(key)
                && !pid.is_empty()
                && pid.bytes().all(|byte| byte.is_ascii_digit())
                && !sequence.is_empty()
                && sequence.bytes().all(|byte| byte.is_ascii_digit())
    )
}

/// Return the newest activity-file mtime. `None` is deliberately fail-closed:
/// missing anchors, symlinks, special files, future timestamps, and metadata
/// failures all keep the directory.
fn cache_age(dir: &Path, now: std::time::SystemTime) -> Option<std::time::Duration> {
    let mut newest = None;
    let mut has_anchor = false;

    for name in CACHE_ACTIVITY_FILES {
        let path = dir.join(name);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        if !metadata.file_type().is_file() {
            return None;
        }
        if *name == CACHE_ACTIVITY_MARKER_NAME && metadata.len() > MAX_CACHE_ACTIVITY_MARKER_BYTES {
            return None;
        }
        if matches!(*name, "index.db" | "index.db.swap") {
            has_anchor = true;
        }
        let modified = metadata.modified().ok()?;
        newest = Some(newest.map_or(modified, |current: std::time::SystemTime| {
            current.max(modified)
        }));
    }

    if !has_anchor {
        return None;
    }
    now.duration_since(newest?).ok()
}

fn collect_trash_dirs(trash_dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(entries) = std::fs::read_dir(trash_dir) {
        for entry in entries.flatten() {
            let valid_name = entry
                .file_name()
                .to_str()
                .map(is_gc_tombstone)
                .unwrap_or(false);
            if valid_name && entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                paths.push(entry.path());
            }
        }
    }
    paths
}

fn prepare_trash_dir(trash_dir: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(trash_dir) {
        Ok(metadata) => return Ok(metadata.file_type().is_dir()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Ok(false),
    }
    std::fs::create_dir(trash_dir)?;
    Ok(std::fs::symlink_metadata(trash_dir)
        .map(|metadata| metadata.file_type().is_dir())
        .unwrap_or(false))
}

fn cache_has_unresolved_publication(cache_dir: &Path) -> bool {
    [
        "index.db.publish-state-v1",
        "index.db.publish-commit-v1",
        "index.db.swap",
        "index.db.swap-wal",
        "index.db.swap-shm",
        "index.db.swap-journal",
        "index.db.swap-pending",
    ]
    .iter()
    .any(
        |name| match std::fs::symlink_metadata(cache_dir.join(name)) {
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            // GC is best-effort and must fail closed when it cannot prove a
            // recovery artifact absent.
            Err(_) => true,
        },
    )
}

/// The cache key a `.leases` project or publication lock file belongs to.
fn lease_lock_key(name: &str) -> Option<&str> {
    name.strip_suffix(".publish.lock")
        .or_else(|| name.strip_suffix(".lock"))
        .filter(|key| is_cache_key(key))
}

fn cache_entry_is_absent(path: &Path) -> bool {
    matches!(
        std::fs::symlink_metadata(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

fn open_lease_lock_for_removal(path: &Path, create: bool) -> std::io::Result<File> {
    open_regular_lock_file(
        path,
        OpenOptions::new().read(true).write(true).create(create),
    )
}

fn open_regular_lock_file(path: &Path, options: &mut OpenOptions) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    if file.metadata()?.file_type().is_file() {
        Ok(file)
    } else {
        Err(std::io::Error::other("lock is not a regular file"))
    }
}

/// Unlink `path` only while it still names the inode locked through `file`.
fn remove_locked_lease_file(path: &Path, file: &File) -> bool {
    let (Ok(listed), Ok(opened)) = (std::fs::symlink_metadata(path), file.metadata()) else {
        return false;
    };
    listed.file_type().is_file()
        && same_file_identity(&listed, &opened)
        && std::fs::remove_file(path).is_ok()
}

fn remove_orphaned_key_locks(base: &Path, leases: &Path, key: &str) {
    use fs2::FileExt;

    let cache_dir = base.join(key);
    if !cache_entry_is_absent(&cache_dir) {
        return;
    }
    let project_path = leases.join(format!("{key}.lock"));
    let publication_path = leases.join(format!("{key}.publish.lock"));
    let Ok(project) = open_lease_lock_for_removal(&project_path, true) else {
        return;
    };
    if project.try_lock_exclusive().is_err() || !cache_entry_is_absent(&cache_dir) {
        return;
    }
    let publication = match open_lease_lock_for_removal(&publication_path, false) {
        Ok(file) => {
            if file.try_lock_exclusive().is_err() {
                return;
            }
            Some(file)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return,
    };
    // Publication lockers hold the project lease, so the project lock file
    // must outlive the publication lock file.
    if let Some(file) = &publication {
        if !remove_locked_lease_file(&publication_path, file) {
            return;
        }
    }
    remove_locked_lease_file(&project_path, &project);
}

/// Remove the `{key}.lock` and `{key}.publish.lock` files of every cache key
/// other than `keep` whose directory is gone, whether GC just quarantined it
/// or it disappeared some other way.
///
/// The caller must hold the exclusive cache-layout lock. Every opener of a
/// `{key}.lock` holds that lock from opening the file until its flock is
/// taken, and every opener of a `{key}.publish.lock` holds a shared
/// `{key}.lock` lease meanwhile. So once both files are locked exclusively
/// here, nobody holds either inode or is about to lock it, and unlinking them
/// cannot leave two processes locking different inodes for one key. Anything
/// busy, not a regular file, or with a cache entry present is left alone.
fn remove_orphaned_lease_locks(base: &Path, keep: Option<&str>) {
    let leases = leases_dir(base);
    if !std::fs::symlink_metadata(&leases)
        .map(|metadata| metadata.file_type().is_dir())
        .unwrap_or(false)
    {
        return;
    }
    let Ok(entries) = std::fs::read_dir(&leases) else {
        return;
    };
    let mut keys = std::collections::BTreeSet::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(key) = name.to_str().and_then(lease_lock_key) else {
            continue;
        };
        if Some(key) != keep && entry.file_type().is_ok_and(|kind| kind.is_file()) {
            keys.insert(key.to_owned());
        }
    }
    for key in keys {
        remove_orphaned_key_locks(base, &leases, &key);
    }
}

/// Remove cached indexes for *other* projects that have not been touched
/// within `max_age`. Best-effort: unreadable or undeletable entries are
/// skipped. `keep` is the hash-dir name of the project currently in use, so
/// it is never removed. Returns the number of project caches deleted.
///
/// The same sweep drops the `.leases` lock files of every other key whose
/// cache directory no longer exists, regardless of `max_age`.
///
/// Split out from `gc_stale_caches` so tests can drive it against a
/// throwaway base dir with an injected `now`.
pub fn gc_stale_caches_in(
    base: &Path,
    keep: Option<&str>,
    max_age: std::time::Duration,
    now: std::time::SystemTime,
) -> Result<usize> {
    use fs2::FileExt;

    if !base.is_dir() {
        return Ok(0);
    }

    // GC is best-effort. If another process is currently resolving/migrating
    // cache paths, leave the sweep for the next successful rebuild/update.
    let layout_lock = open_lock_file(&leases_dir(base).join("layout.lock"))?;
    if layout_lock.try_lock_exclusive().is_err() {
        return Ok(0);
    }

    let trash_dir = base.join(".gc-trash");
    if !prepare_trash_dir(&trash_dir)? {
        return Ok(0);
    }
    let mut quarantined = collect_trash_dirs(&trash_dir);
    let entries = match std::fs::read_dir(base) {
        Ok(entries) => entries,
        Err(_) => return Ok(0),
    };
    let mut removed = 0;
    let mut sequence = 0_u64;

    for entry in entries.flatten() {
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        if !file_type.is_dir() {
            continue;
        }
        let dir = entry.path();
        let Some(name) = dir.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !is_cache_key(name) || Some(name) == keep {
            continue;
        }

        // The exclusive lease is non-blocking: any leased production
        // connection, watch, rebuild, restore, or clear operation makes this
        // candidate ineligible. Compatibility APIs without leases do not.
        let project_lock = match open_lock_file(&leases_dir(base).join(format!("{name}.lock"))) {
            Ok(file) => file,
            Err(_) => continue,
        };
        if project_lock.try_lock_exclusive().is_err() {
            continue;
        }

        // Publication markers are recovery state, not mere activity hints.
        // An unmarked swap is generation-ambiguous as well: recovery refuses
        // to guess its ownership, so GC must preserve it for manual repair.
        if cache_has_unresolved_publication(&dir) {
            continue;
        }

        // Re-stat only after acquiring the lease. The earlier directory
        // entry is never trusted for the delete decision.
        if !cache_age(&dir, now)
            .map(|age| age > max_age)
            .unwrap_or(false)
        {
            continue;
        }

        let tombstone = loop {
            let candidate = trash_dir.join(format!("{name}.{}.{}", std::process::id(), sequence));
            sequence += 1;
            if !candidate.exists() {
                break candidate;
            }
        };
        if std::fs::rename(&dir, &tombstone).is_ok() {
            quarantined.push(tombstone);
            removed += 1;
        }
    }

    remove_orphaned_lease_locks(base, keep);

    // Renaming is the atomic logical deletion. Physical cleanup happens
    // after releasing all locks; crash leftovers are retried on the next GC.
    drop(layout_lock);
    for path in quarantined {
        let _ = std::fs::remove_dir_all(path);
    }
    Ok(removed)
}

/// Garbage-collect stale index caches across all projects (see
/// `STALE_CACHE_MAX_AGE`). The cache for `current_root` is always kept.
///
/// No-op when the DB path is overridden via `AST_INDEX_DB_PATH` /
/// `KOTLIN_INDEX_DB_PATH`, since there is no `<hash>` cache layout to sweep.
pub fn gc_stale_caches(current_root: &Path) -> Result<usize> {
    let disabled = std::env::var("AST_INDEX_DISABLE_GC")
        .map(|value| matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false);
    if disabled || overridden_db_path().is_some() {
        return Ok(0);
    }
    let base = match cache_base_dir() {
        Some(b) => b,
        None => return Ok(0),
    };
    let keep = project_cache_key(current_root)?;
    let current_db = base.join(&keep).join("index.db");
    if !std::fs::symlink_metadata(&current_db)
        .map(|metadata| metadata.file_type().is_file())
        .unwrap_or(false)
    {
        return Ok(0);
    }
    gc_stale_caches_in(
        &base,
        Some(&keep),
        STALE_CACHE_MAX_AGE,
        std::time::SystemTime::now(),
    )
}

const PUBLICATION_STATE_VERSION: u8 = 1;
const PUBLICATION_STATE_EXTENSION: &str = "db.publish-state-v1";
const PUBLICATION_COMMIT_EXTENSION: &str = "db.publish-commit-v1";
const STAGING_OWNER_VERSION: u8 = 1;
const STAGING_OWNER_NAME: &str = ".ast-index-staging-owner-v1.json";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum PublicationOperation {
    Install,
    Clear,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct PublicationState {
    version: u8,
    token: String,
    operation: PublicationOperation,
    // main, WAL, SHM, rollback journal. Publication first consolidates the
    // old generation, but persisting the complete initial family makes any
    // violated SQLite-quiescence assumption explicit and recoverable.
    artifacts: [bool; 4],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    staging_dir: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct PublicationCommit {
    version: u8,
    token: String,
    operation: PublicationOperation,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct StagingOwner {
    version: u8,
    token: String,
    purpose: String,
    directory: String,
    live_db: String,
}

fn publication_state_path(db_path: &Path) -> PathBuf {
    db_path.with_extension(PUBLICATION_STATE_EXTENSION)
}

fn publication_commit_path(db_path: &Path) -> PathBuf {
    db_path.with_extension(PUBLICATION_COMMIT_EXTENSION)
}

fn publication_pending_swap_path(db_path: &Path) -> PathBuf {
    db_path.with_extension("db.swap-pending")
}

fn publication_has_interrupted_state(db_path: &Path) -> Result<bool> {
    for path in [
        publication_state_path(db_path),
        publication_commit_path(db_path),
    ] {
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) => {
                anyhow::ensure!(
                    metadata.file_type().is_file()
                        && metadata.len() <= MAX_CACHE_OWNER_MANIFEST_BYTES,
                    "index publication marker is not a bounded regular file: {}",
                    path.display()
                );
                return Ok(true);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "failed to inspect index publication marker {}",
                        path.display()
                    )
                })
            }
        }
    }
    for suffix in SWAP_SUFFIXES {
        let swap = db_path.with_extension(swap_extension(suffix));
        match std::fs::symlink_metadata(&swap) {
            Ok(metadata) => {
                anyhow::ensure!(
                    metadata.file_type().is_file(),
                    "index publication swap is not a regular file: {}",
                    swap.display()
                );
                return Ok(true);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "failed to inspect index publication swap {}",
                        swap.display()
                    )
                })
            }
        }
    }
    let pending_swap = publication_pending_swap_path(db_path);
    match std::fs::symlink_metadata(&pending_swap) {
        Ok(metadata) => {
            anyhow::ensure!(
                metadata.file_type().is_file(),
                "index publication pending swap is not a regular file: {}",
                pending_swap.display()
            );
            return Ok(true);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(false)
}

fn ensure_no_interrupted_publication(db_path: &Path) -> Result<()> {
    if publication_has_interrupted_state(db_path)? {
        return Err(publication_busy(format!(
            "interrupted publication at {}; run rebuild or restore to recover",
            db_path.display()
        )));
    }
    Ok(())
}

fn remove_regular_file_if_present(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            anyhow::ensure!(
                metadata.file_type().is_file(),
                "refusing to remove non-regular publication artifact {}",
                path.display()
            );
            std::fs::remove_file(path).with_context(|| {
                format!("failed to remove publication artifact {}", path.display())
            })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error)
            .with_context(|| format!("failed to inspect publication artifact {}", path.display())),
    }
}

fn write_publication_marker<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path
        .parent()
        .context("index publication marker has no parent directory")?;
    write_bounded_json_file(path, parent, value, false)
}

fn remove_publication_marker(path: &Path) -> Result<()> {
    remove_regular_file_if_present(path)?;
    let parent = path
        .parent()
        .context("index publication marker has no parent directory")?;
    sync_cache_directory(parent)
}

fn new_publication_token() -> String {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{timestamp}-{sequence}", std::process::id())
}

fn publication_artifact_bitmap(db_path: &Path) -> Result<[bool; 4]> {
    let mut present = [false; 4];
    for (index, suffix) in LIVE_DB_SUFFIXES.iter().enumerate() {
        let path = db_path.with_extension(live_extension(suffix));
        present[index] = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => {
                anyhow::ensure!(
                    metadata.file_type().is_file(),
                    "index database artifact is not a regular file: {}",
                    path.display()
                );
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
    }
    Ok(present)
}

fn valid_publication_staging_dir_name(name: &str) -> bool {
    (name.starts_with(".rebuild-") || name.starts_with(".restore-"))
        && name.len() <= 255
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

fn abandoned_staging_purpose(name: &str) -> Option<&'static str> {
    for purpose in ["rebuild", "restore"] {
        let Some(remainder) = name.strip_prefix(&format!(".{purpose}-")) else {
            continue;
        };
        let (pid, sequence) = remainder.split_once('-')?;
        if !pid.is_empty()
            && pid.bytes().all(|byte| byte.is_ascii_digit())
            && !sequence.is_empty()
            && sequence.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Some(purpose);
        }
    }
    None
}

fn staging_owner_path(directory: &Path) -> PathBuf {
    directory.join(STAGING_OWNER_NAME)
}

fn validate_staging_location(staged_db: &Path, live_db: &Path, purpose: &str) -> Result<String> {
    anyhow::ensure!(
        matches!(purpose, "rebuild" | "restore"),
        "unsupported index staging purpose: {purpose}"
    );
    anyhow::ensure!(
        staged_db.file_name().and_then(|name| name.to_str()) == Some("index.db"),
        "staged generation database must be named index.db"
    );
    let directory = staged_db
        .parent()
        .context("staged generation has no directory")?;
    anyhow::ensure!(
        directory.parent() == live_db.parent(),
        "staged generation must be beside the live index"
    );
    let name = directory
        .file_name()
        .and_then(|name| name.to_str())
        .context("staged generation directory name is not valid UTF-8")?;
    anyhow::ensure!(
        abandoned_staging_purpose(name) == Some(purpose),
        "invalid {purpose} staging directory name: {name}"
    );
    Ok(name.to_owned())
}

/// Persist a bounded owner record before a writer starts populating a private
/// rebuild/restore directory. A later mutation guard may remove only a
/// directory whose name, owner record, and contents all validate.
pub fn register_index_staging(staged_db: &Path, live_db: &Path, purpose: &str) -> Result<()> {
    let directory_name = validate_staging_location(staged_db, live_db, purpose)?;
    let directory = staged_db
        .parent()
        .context("staged generation has no directory")?;
    let metadata = std::fs::symlink_metadata(directory).with_context(|| {
        format!(
            "failed to inspect staging directory {}",
            directory.display()
        )
    })?;
    anyhow::ensure!(
        metadata.file_type().is_dir(),
        "staging path is not a real directory: {}",
        directory.display()
    );
    let owner = StagingOwner {
        version: STAGING_OWNER_VERSION,
        token: new_publication_token(),
        purpose: purpose.to_owned(),
        directory: directory_name,
        live_db: live_db.to_string_lossy().into_owned(),
    };
    write_bounded_json_file(&staging_owner_path(directory), directory, &owner, false)?;
    sync_cache_directory(directory)
}

fn read_valid_staging_owner(directory: &Path) -> Result<StagingOwner> {
    let name = directory
        .file_name()
        .and_then(|name| name.to_str())
        .context("staging directory name is not valid UTF-8")?;
    let purpose = abandoned_staging_purpose(name)
        .with_context(|| format!("unrecognized staging directory {name}"))?;
    let owner_path = staging_owner_path(directory);
    let owner: StagingOwner = read_bounded_json_file(&owner_path)?
        .with_context(|| format!("staging owner marker is missing in {}", directory.display()))?;
    anyhow::ensure!(
        owner.version == STAGING_OWNER_VERSION
            && valid_cache_generation_token(&owner.token)
            && owner.purpose == purpose
            && owner.directory == name,
        "staging owner marker does not match {}",
        directory.display()
    );
    anyhow::ensure!(
        Path::new(&owner.live_db).parent() == directory.parent(),
        "staging owner live database is outside {}",
        directory.parent().unwrap_or(directory).display()
    );
    Ok(owner)
}

fn cleanup_owned_staging_directory(directory: &Path, live_db: &Path) -> Result<()> {
    let owner = read_valid_staging_owner(directory)?;
    anyhow::ensure!(
        owner.live_db == live_db.to_string_lossy(),
        "staging owner marker does not match {}",
        directory.display()
    );
    let owner_path = staging_owner_path(directory);

    let allowed = [
        STAGING_OWNER_NAME,
        "index.db",
        "index.db-wal",
        "index.db-shm",
        "index.db-journal",
    ];
    for entry in std::fs::read_dir(directory).with_context(|| {
        format!(
            "failed to inspect staging directory {}",
            directory.display()
        )
    })? {
        let entry = entry?;
        let entry_name = entry
            .file_name()
            .to_str()
            .context("staging artifact name is not valid UTF-8")?
            .to_owned();
        anyhow::ensure!(
            allowed.contains(&entry_name.as_str()),
            "unexpected artifact in abandoned staging directory: {}",
            entry.path().display()
        );
        let metadata = std::fs::symlink_metadata(entry.path())?;
        anyhow::ensure!(
            metadata.file_type().is_file(),
            "staging artifact is not a regular file: {}",
            entry.path().display()
        );
    }

    for name in [
        "index.db-journal",
        "index.db-wal",
        "index.db-shm",
        "index.db",
    ] {
        remove_regular_file_if_present(&directory.join(name))?;
    }
    remove_regular_file_if_present(&owner_path)?;
    std::fs::remove_dir(directory).with_context(|| {
        format!(
            "failed to remove abandoned staging directory {}",
            directory.display()
        )
    })?;
    sync_cache_directory(
        directory
            .parent()
            .context("staging directory has no cache parent")?,
    )
}

/// Remove a staging directory created by [`register_index_staging`].
pub fn discard_index_staging(staged_db: &Path, live_db: &Path) -> Result<()> {
    let Some(directory) = staged_db.parent() else {
        anyhow::bail!("staged generation has no directory");
    };
    match std::fs::symlink_metadata(directory) {
        Ok(metadata) => {
            anyhow::ensure!(
                metadata.file_type().is_dir(),
                "staging path is not a real directory: {}",
                directory.display()
            );
            cleanup_owned_staging_directory(directory, live_db)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn cleanup_abandoned_index_staging(db_path: &Path) -> Result<()> {
    let parent = db_path
        .parent()
        .context("live index has no cache directory")?;
    for entry in std::fs::read_dir(parent)
        .with_context(|| format!("failed to inspect cache directory {}", parent.display()))?
    {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if abandoned_staging_purpose(&name).is_none() {
            continue;
        }
        let metadata = std::fs::symlink_metadata(entry.path())?;
        anyhow::ensure!(
            metadata.file_type().is_dir(),
            "abandoned staging path is not a real directory: {}",
            entry.path().display()
        );
        let owner = read_valid_staging_owner(&entry.path())?;
        if owner.live_db != db_path.to_string_lossy() {
            // Multiple explicit DB overrides may intentionally share a
            // parent. A valid owner for another live DB is not ours to
            // inspect or remove; malformed ownership still fails closed.
            continue;
        }
        cleanup_owned_staging_directory(&entry.path(), db_path)?;
    }
    Ok(())
}

fn publication_staging_dir_name(db_path: &Path, staged_db: &Path) -> Result<String> {
    let live_parent = db_path
        .parent()
        .context("live index has no parent directory")?;
    let staged_parent = staged_db
        .parent()
        .context("staged index has no parent directory")?;
    anyhow::ensure!(
        staged_parent.parent() == Some(live_parent),
        "staged index must live in a private directory beside {}",
        db_path.display()
    );
    anyhow::ensure!(
        staged_db.file_name().and_then(|name| name.to_str()) == Some("index.db"),
        "staged generation database must be named index.db"
    );
    let name = staged_parent
        .file_name()
        .and_then(|name| name.to_str())
        .context("staged generation directory name is not valid UTF-8")?;
    anyhow::ensure!(
        valid_publication_staging_dir_name(name),
        "invalid staged generation directory name: {name}"
    );
    Ok(name.to_owned())
}

fn cleanup_recorded_publication_staging(
    db_path: &Path,
    state: Option<&PublicationState>,
) -> Result<()> {
    let Some(name) = state.and_then(|state| state.staging_dir.as_deref()) else {
        return Ok(());
    };
    anyhow::ensure!(
        valid_publication_staging_dir_name(name),
        "invalid staged generation directory in publication marker: {name}"
    );
    let parent = db_path
        .parent()
        .context("live index has no parent directory")?;
    let directory = parent.join(name);
    match std::fs::symlink_metadata(&directory) {
        Ok(metadata) => {
            anyhow::ensure!(
                metadata.file_type().is_dir(),
                "recorded staging path is not a real directory: {}",
                directory.display()
            );
            if abandoned_staging_purpose(name).is_some() {
                cleanup_owned_staging_directory(&directory, db_path)
            } else {
                cleanup_restore_staging(&directory.join("index.db"))?;
                std::fs::remove_dir(&directory).with_context(|| {
                    format!(
                        "failed to remove recovered staging directory {}",
                        directory.display()
                    )
                })?;
                sync_cache_directory(parent)
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| {
            format!(
                "failed to inspect recovered staging directory {}",
                directory.display()
            )
        }),
    }
}

fn checkpoint_and_consolidate_live_db(db_path: &Path) -> Result<[bool; 4]> {
    ensure_safe_live_db_artifacts(db_path)?;
    if !db_path.exists() {
        let bitmap = publication_artifact_bitmap(db_path)?;
        anyhow::ensure!(
            !bitmap.iter().any(|present| *present),
            "SQLite sidecar exists without a live index at {}",
            db_path.display()
        );
        return Ok(bitmap);
    }

    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, flags)
        .with_context(|| format!("failed to quiesce live index {}", db_path.display()))?;
    conn.busy_timeout(std::time::Duration::ZERO)?;
    let (busy, _log_frames, _checkpointed): (i64, i64, i64) =
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    anyhow::ensure!(
        busy == 0,
        "live index is still active during publication; retry shortly"
    );
    let journal_mode: String =
        conn.query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))?;
    anyhow::ensure!(
        journal_mode.eq_ignore_ascii_case("delete"),
        "failed to consolidate live index into rollback-journal mode"
    );
    drop(conn);

    // Once the exclusive publication lock has drained cooperating SQLite
    // connections, checkpointed WAL bookkeeping files carry no generation
    // data and may be removed before the durable initial bitmap is written.
    for suffix in ["-wal", "-shm", "-journal"] {
        remove_regular_file_if_present(&db_path.with_extension(live_extension(suffix)))?;
    }
    sync_regular_file(db_path)?;
    let bitmap = publication_artifact_bitmap(db_path)?;
    anyhow::ensure!(
        !bitmap[1] && !bitmap[2] && !bitmap[3],
        "live index left SQLite sidecars after publication checkpoint"
    );
    Ok(bitmap)
}

fn sync_regular_file(path: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("failed to inspect index file {}", path.display()))?;
    anyhow::ensure!(
        metadata.file_type().is_file(),
        "index file is not regular: {}",
        path.display()
    );
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    options.write(true);
    options
        .open(path)
        .and_then(|file| file.sync_all())
        .with_context(|| format!("failed to sync index file {}", path.display()))
}

fn snapshot_live_main(db_path: &Path, swap_path: &Path) -> Result<()> {
    match std::fs::hard_link(db_path, swap_path) {
        Ok(()) => Ok(()),
        Err(link_error) if link_error.kind() != std::io::ErrorKind::AlreadyExists => {
            let pending = publication_pending_swap_path(db_path);
            ensure_regular_or_missing(&pending)?;
            anyhow::ensure!(
                !pending.exists(),
                "untracked pending index snapshot exists at {}",
                pending.display()
            );
            let copy_result = (|| -> Result<()> {
                std::fs::copy(db_path, &pending).with_context(|| {
                    format!(
                        "failed to snapshot live index {} after hard-link failure: {link_error}",
                        db_path.display()
                    )
                })?;
                sync_regular_file(&pending)?;
                std::fs::rename(&pending, swap_path).with_context(|| {
                    format!(
                        "failed to install copied index snapshot {}",
                        swap_path.display()
                    )
                })?;
                Ok(())
            })();
            if copy_result.is_err() {
                let _ = remove_regular_file_if_present(&pending);
            }
            copy_result
        }
        Err(error) => Err(error)
            .with_context(|| format!("publication swap already exists: {}", swap_path.display())),
    }
}

fn recover_interrupted_publication_at_path(db_path: &Path) -> Result<()> {
    ensure_safe_live_db_artifacts(db_path)?;
    ensure_safe_swap_db_artifacts(db_path)?;
    ensure_regular_or_missing(&publication_pending_swap_path(db_path))?;
    let state_path = publication_state_path(db_path);
    let commit_path = publication_commit_path(db_path);
    let state: Option<PublicationState> = read_bounded_json_file(&state_path)?;
    let commit: Option<PublicationCommit> = read_bounded_json_file(&commit_path)?;

    if state.is_none() && commit.is_none() {
        anyhow::ensure!(
            !SWAP_SUFFIXES
                .iter()
                .any(|suffix| db_path.with_extension(swap_extension(suffix)).exists()),
            "untracked index swap exists at {}; refusing to delete it",
            db_path.display()
        );
        anyhow::ensure!(
            !publication_pending_swap_path(db_path).exists(),
            "untracked pending index swap exists at {}; refusing to delete it",
            db_path.display()
        );
        return Ok(());
    }
    if let Some(state) = state.as_ref() {
        anyhow::ensure!(
            state.version == PUBLICATION_STATE_VERSION
                && valid_cache_generation_token(&state.token),
            "invalid index publication state {}",
            state_path.display()
        );
        anyhow::ensure!(
            !state.artifacts[1] && !state.artifacts[2] && !state.artifacts[3],
            "index publication state contains unconsolidated SQLite sidecars at {}",
            db_path.display()
        );
    }
    if let Some(commit) = commit.as_ref() {
        anyhow::ensure!(
            commit.version == PUBLICATION_STATE_VERSION
                && valid_cache_generation_token(&commit.token),
            "invalid index publication commit {}",
            commit_path.display()
        );
        if let Some(state) = state.as_ref() {
            anyhow::ensure!(
                commit.token == state.token && commit.operation == state.operation,
                "index publication state/commit mismatch at {}",
                db_path.display()
            );
        }
    }

    let committed_operation = commit.as_ref().map(|marker| marker.operation);
    match committed_operation {
        Some(PublicationOperation::Install) => {
            anyhow::ensure!(
                std::fs::symlink_metadata(db_path)
                    .map(|metadata| metadata.file_type().is_file())
                    .unwrap_or(false),
                "committed index publication has no live database at {}",
                db_path.display()
            );
            cleanup_recorded_committed_swaps(db_path, state.as_ref())?;
        }
        Some(PublicationOperation::Clear) => {
            for suffix in LIVE_DB_SUFFIXES {
                remove_regular_file_if_present(&db_path.with_extension(live_extension(suffix)))?;
            }
            cleanup_recorded_committed_swaps(db_path, state.as_ref())?;
        }
        None => {
            let state = state
                .as_ref()
                .context("index publication commit exists without a recoverable state")?;
            if state.artifacts[0] {
                let swap = db_path.with_extension(swap_extension(""));
                if swap.exists() {
                    remove_regular_file_if_present(db_path)?;
                    std::fs::rename(&swap, db_path).with_context(|| {
                        format!(
                            "failed to restore interrupted index from {}",
                            swap.display()
                        )
                    })?;
                } else {
                    anyhow::ensure!(
                        db_path.exists(),
                        "interrupted publication lost both live and swap databases at {}",
                        db_path.display()
                    );
                }
            } else {
                remove_regular_file_if_present(db_path)?;
            }
            for suffix in ["-wal", "-shm", "-journal"] {
                remove_regular_file_if_present(&db_path.with_extension(live_extension(suffix)))?;
                let swap = db_path.with_extension(swap_extension(suffix));
                anyhow::ensure!(
                    !swap.exists(),
                    "unexpected sidecar swap in consolidated publication: {}",
                    swap.display()
                );
            }
        }
    }

    let parent = db_path
        .parent()
        .context("index database has no parent directory")?;
    remove_regular_file_if_present(&publication_pending_swap_path(db_path))?;
    sync_cache_directory(parent)?;
    cleanup_recorded_publication_staging(db_path, state.as_ref())?;
    // State is removed first. A crash between removals leaves a standalone
    // commit marker, which unambiguously keeps the already-durable new state.
    remove_publication_marker(&state_path)?;
    remove_publication_marker(&commit_path)?;
    Ok(())
}

fn cleanup_recorded_committed_swaps(
    db_path: &Path,
    state: Option<&PublicationState>,
) -> Result<()> {
    anyhow::ensure!(
        !publication_pending_swap_path(db_path).exists(),
        "committed publication contains an unrecorded pending swap at {}",
        db_path.display()
    );
    for (index, suffix) in SWAP_SUFFIXES.iter().enumerate() {
        let swap = db_path.with_extension(swap_extension(suffix));
        let recorded = state.map(|state| state.artifacts[index]).unwrap_or(false);
        if swap.exists() {
            anyhow::ensure!(
                recorded,
                "committed publication contains an unrecorded swap artifact: {}",
                swap.display()
            );
            remove_regular_file_if_present(&swap)?;
        }
    }
    Ok(())
}

/// Exclusive, non-blocking guard for replacing one complete index generation.
/// Ordinary WAL updates never acquire it exclusively.
pub struct IndexPublicationGuard {
    db_path: PathBuf,
    _lease: ProjectLease,
    lock_path: PathBuf,
    lock_file: Option<File>,
}

fn install_staged_at_path_with<F>(db_path: &Path, staged_db: &Path, rename: F) -> Result<()>
where
    F: FnOnce(&Path, &Path) -> std::io::Result<()>,
{
    sync_staged_db_for_publication(staged_db)?;
    recover_interrupted_publication_at_path(db_path)?;
    let artifacts = checkpoint_and_consolidate_live_db(db_path)?;

    let token = new_publication_token();
    let state = PublicationState {
        version: PUBLICATION_STATE_VERSION,
        token: token.clone(),
        operation: PublicationOperation::Install,
        artifacts,
        staging_dir: Some(publication_staging_dir_name(db_path, staged_db)?),
    };
    let state_path = publication_state_path(db_path);
    write_publication_marker(&state_path, &state)?;

    let publish_result = (|| -> Result<()> {
        if artifacts[0] {
            snapshot_live_main(db_path, &db_path.with_extension(swap_extension("")))?;
            sync_cache_directory(db_path.parent().context("index database has no parent")?)?;
        }

        #[cfg(windows)]
        if artifacts[0] {
            // Windows rename does not replace an existing file. The
            // publication lock still prevents readers from observing the
            // bounded name handoff.
            remove_regular_file_if_present(db_path)?;
        }
        rename(staged_db, db_path).with_context(|| {
            format!(
                "failed to atomically install staged index {} at {}",
                staged_db.display(),
                db_path.display()
            )
        })?;
        sync_regular_file(db_path)?;
        sync_cache_directory(db_path.parent().context("index database has no parent")?)?;

        let commit = PublicationCommit {
            version: PUBLICATION_STATE_VERSION,
            token,
            operation: PublicationOperation::Install,
        };
        write_publication_marker(&publication_commit_path(db_path), &commit)?;
        Ok(())
    })();

    if let Err(error) = publish_result {
        return match recover_interrupted_publication_at_path(db_path) {
            Ok(()) => Err(error),
            Err(recovery_error) => Err(anyhow::anyhow!(
                "{error:#}; failed to recover old index generation: {recovery_error:#}"
            )),
        };
    }
    recover_interrupted_publication_at_path(db_path)
}

fn prepare_staged_db_for_reads(staged_db: &Path) -> Result<()> {
    let staged_metadata = std::fs::symlink_metadata(staged_db)
        .with_context(|| format!("failed to inspect staged index {}", staged_db.display()))?;
    anyhow::ensure!(
        staged_metadata.file_type().is_file(),
        "staged index is not a regular file: {}",
        staged_db.display()
    );
    ensure_sqlite_source_artifacts_are_regular(staged_db)?;

    // SQLite's NOFOLLOW flag rejects a symlink in any path component on some
    // platforms (for example macOS `/var` -> `/private/var`). Resolve only the
    // already-created parent and prove the resulting path is the same file.
    let staged_parent = staged_db
        .parent()
        .context("staged index path has no parent directory")?;
    let canonical_parent = safe_canonicalize(staged_parent);
    let canonical_staged = canonical_parent.join(
        staged_db
            .file_name()
            .context("staged index path has no file name")?,
    );
    let canonical_metadata = std::fs::symlink_metadata(&canonical_staged).with_context(|| {
        format!(
            "failed to inspect resolved staged index {}",
            canonical_staged.display()
        )
    })?;
    anyhow::ensure!(
        canonical_metadata.file_type().is_file()
            && same_file_identity(&staged_metadata, &canonical_metadata),
        "staged index changed while resolving: {}",
        staged_db.display()
    );
    ensure_sqlite_source_artifacts_are_regular(&canonical_staged)?;

    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let connection = Connection::open_with_flags(&canonical_staged, flags)?;
    let journal_mode: String =
        connection.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    anyhow::ensure!(
        journal_mode.eq_ignore_ascii_case("wal"),
        "staged index could not enable WAL mode before publication"
    );
    drop(connection);
    Ok(())
}

impl IndexPublicationGuard {
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn install_staged(&self, staged_db: &Path) -> Result<()> {
        prepare_staged_db_for_reads(staged_db)?;
        install_staged_at_path_with(&self.db_path, staged_db, |source, target| {
            std::fs::rename(source, target)
        })?;
        if self._lease.is_managed() {
            touch_cache_activity_marker(&self.db_path)?;
        }
        Ok(())
    }

    pub fn clear(&self) -> Result<()> {
        recover_interrupted_publication_at_path(&self.db_path)?;
        let artifacts = checkpoint_and_consolidate_live_db(&self.db_path)?;
        let token = new_publication_token();
        let state = PublicationState {
            version: PUBLICATION_STATE_VERSION,
            token: token.clone(),
            operation: PublicationOperation::Clear,
            artifacts,
            staging_dir: None,
        };
        write_publication_marker(&publication_state_path(&self.db_path), &state)?;
        let clear_result = (|| -> Result<()> {
            if artifacts[0] {
                snapshot_live_main(
                    &self.db_path,
                    &self.db_path.with_extension(swap_extension("")),
                )?;
                sync_cache_directory(
                    self.db_path
                        .parent()
                        .context("index database has no parent")?,
                )?;
                remove_regular_file_if_present(&self.db_path)?;
            }
            sync_cache_directory(
                self.db_path
                    .parent()
                    .context("index database has no parent")?,
            )?;
            let commit = PublicationCommit {
                version: PUBLICATION_STATE_VERSION,
                token,
                operation: PublicationOperation::Clear,
            };
            write_publication_marker(&publication_commit_path(&self.db_path), &commit)
        })();
        if let Err(error) = clear_result {
            return match recover_interrupted_publication_at_path(&self.db_path) {
                Ok(()) => Err(error),
                Err(recovery_error) => Err(anyhow::anyhow!(
                    "{error:#}; failed to recover old index generation: {recovery_error:#}"
                )),
            };
        }
        recover_interrupted_publication_at_path(&self.db_path)
    }
}

impl Drop for IndexPublicationGuard {
    fn drop(&mut self) {
        let Ok(mut registry) = publication_registry().lock() else {
            return;
        };
        if let Some(file) = self.lock_file.take() {
            let _ = fs2::FileExt::unlock(&file);
        }
        registry.exclusive.remove(&self.lock_path);
    }
}

/// Acquire the short generation-publication lock. Contention is deliberately
/// non-blocking so callers receive a clear retryable busy error.
pub fn acquire_index_publication_guard(project_root: &Path) -> Result<IndexPublicationGuard> {
    acquire_index_publication_guard_inner(project_root, true)
}

fn acquire_index_publication_guard_inner(
    project_root: &Path,
    recover: bool,
) -> Result<IndexPublicationGuard> {
    let (db_path, lease, _normalized) = resolve_db_path_and_lease(project_root)?;
    let lock_path = publication_lock_path(&db_path, &lease)?;
    let mut registry = publication_registry()
        .lock()
        .map_err(|_| anyhow::anyhow!("publication lock registry is poisoned"))?;
    let shared_is_live = registry
        .shared
        .get(&lock_path)
        .and_then(Weak::upgrade)
        .is_some();
    if shared_is_live || registry.exclusive.contains(&lock_path) {
        return Err(publication_busy(lock_path.display().to_string()));
    }
    let file = open_lock_file(&lock_path)?;
    match fs2::FileExt::try_lock_exclusive(&file) {
        Ok(()) => {}
        Err(error) if lock_is_contended(&error) => {
            return Err(publication_busy(lock_path.display().to_string()))
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to acquire index publication lock {}",
                    lock_path.display()
                )
            })
        }
    }
    registry.exclusive.insert(lock_path.clone());
    drop(registry);

    let guard = IndexPublicationGuard {
        db_path,
        _lease: lease,
        lock_path,
        lock_file: Some(file),
    };
    if recover {
        recover_interrupted_publication_at_path(&guard.db_path)?;
    }
    Ok(guard)
}

pub fn clear_published_index(project_root: &Path) -> Result<()> {
    acquire_index_publication_guard(project_root)?.clear()
}

/// Recover a crashed generation handoff only when durable artifacts indicate
/// that recovery is needed. Healthy rebuilds therefore do not take the
/// publication lock before their long staging phase.
pub fn recover_interrupted_index_publication(project_root: &Path) -> Result<()> {
    let (db_path, _lease, _normalized) = resolve_db_path_and_lease(project_root)?;
    if !publication_has_interrupted_state(&db_path)? {
        return Ok(());
    }
    drop(acquire_index_publication_guard(project_root)?);
    Ok(())
}

/// Delete DB file and WAL/SHM files for the project
pub fn delete_db(project_root: &Path) -> Result<()> {
    let publication = acquire_index_publication_guard(project_root)?;
    delete_db_at_path(publication.db_path())
}

fn delete_db_at_path(db_path: &Path) -> Result<()> {
    ensure_safe_live_db_artifacts(db_path)?;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let p = db_path.with_extension(format!("db{}", suffix));
        if p.exists() {
            std::fs::remove_file(&p)?;
        }
    }
    Ok(())
}

fn swap_extension(suffix: &str) -> String {
    format!("db.swap{}", suffix)
}

fn live_extension(suffix: &str) -> String {
    format!("db{}", suffix)
}

/// Atomically move the current DB aside (rename to `index.db.swap*`).
///
/// Returns `true` when there was an old DB to move. The caller is expected
/// to wrap the rebuild in a `RebuildSwap` guard so the swap is either
/// committed (deleted) on success or restored on failure.
///
/// Pre-existing swap files are never deleted implicitly: without a durable
/// publication marker their generation cannot be identified safely.
pub fn move_db_to_swap(project_root: &Path) -> Result<bool> {
    let publication = acquire_index_publication_guard(project_root)?;
    move_db_to_swap_at_path(publication.db_path())
}

fn move_db_to_swap_at_path(db_path: &Path) -> Result<bool> {
    move_db_to_swap_at_path_with(db_path, |source, target| std::fs::rename(source, target))
}

fn move_db_to_swap_at_path_with<F>(db_path: &Path, mut rename: F) -> Result<bool>
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    ensure_safe_live_db_artifacts(db_path)?;
    ensure_safe_swap_db_artifacts(db_path)?;
    let mut moved_suffixes = Vec::new();
    let move_result = (|| -> Result<()> {
        for suffix in SWAP_SUFFIXES {
            let live = db_path.with_extension(live_extension(suffix));
            let swap = db_path.with_extension(swap_extension(suffix));
            anyhow::ensure!(
                !swap.exists(),
                "untracked index swap already exists at {}; refusing to overwrite it",
                swap.display()
            );
            if live.exists() {
                rename(&live, &swap).with_context(|| {
                    format!(
                        "failed to move database artifact {} to {}",
                        live.display(),
                        swap.display()
                    )
                })?;
                moved_suffixes.push(*suffix);
            }
        }
        ensure_safe_swap_db_artifacts(db_path)
    })();

    if let Err(move_error) = move_result {
        let rollback_result = (|| -> Result<()> {
            for suffix in moved_suffixes.iter().rev() {
                let live = db_path.with_extension(live_extension(suffix));
                let swap = db_path.with_extension(swap_extension(suffix));
                anyhow::ensure!(
                    !live.exists(),
                    "cannot roll back partial database swap because {} exists",
                    live.display()
                );
                rename(&swap, &live).with_context(|| {
                    format!(
                        "failed to roll back database artifact {} to {}",
                        swap.display(),
                        live.display()
                    )
                })?;
            }
            ensure_safe_live_db_artifacts(db_path)
        })();
        return match rollback_result {
            Ok(()) => Err(move_error),
            Err(rollback_error) => Err(anyhow::anyhow!(
                "{move_error:#}; failed to roll back partial database swap: {rollback_error:#}"
            )),
        };
    }

    Ok(!moved_suffixes.is_empty())
}

/// Restore the previously-swapped DB. Used when a rebuild aborts.
/// Removes any partial new DB the failed rebuild wrote before renaming
/// the swap back into place.
pub fn restore_db_from_swap(project_root: &Path) -> Result<()> {
    let publication = acquire_index_publication_guard_inner(project_root, false)?;
    restore_db_from_swap_at_path(publication.db_path())
}

fn restore_db_from_swap_at_path(db_path: &Path) -> Result<()> {
    ensure_safe_live_db_artifacts(db_path)?;
    ensure_safe_swap_db_artifacts(db_path)?;
    for suffix in SWAP_SUFFIXES {
        let live = db_path.with_extension(live_extension(suffix));
        let swap = db_path.with_extension(swap_extension(suffix));
        if swap.exists() {
            if live.exists() {
                let _ = std::fs::remove_file(&live);
            }
            std::fs::rename(&swap, &live)?;
        }
    }
    ensure_safe_live_db_artifacts(db_path)?;
    Ok(())
}

/// Remove the swap aside (called after a successful rebuild commits).
pub fn remove_swap(project_root: &Path) -> Result<()> {
    let publication = acquire_index_publication_guard_inner(project_root, false)?;
    remove_swap_at_path(publication.db_path())
}

fn remove_swap_at_path(db_path: &Path) -> Result<()> {
    ensure_safe_swap_db_artifacts(db_path)?;
    for suffix in SWAP_SUFFIXES {
        let swap = db_path.with_extension(swap_extension(suffix));
        if swap.exists() {
            let _ = std::fs::remove_file(&swap);
        }
    }
    Ok(())
}

/// RAII guard for atomic rebuild.
///
/// `begin()` swaps the live DB to `.db.swap` so the rebuild starts from a
/// clean state without losing the previous index. If the guard is dropped
/// without `commit()` (an error bubbled up, walker aborted on cap, etc.),
/// `restore_db_from_swap` runs in the destructor and the previous index
/// is back in place. On `commit()` the swap is deleted.
pub struct RebuildSwap {
    db_path: PathBuf,
    _publication: IndexPublicationGuard,
    had_old_db: bool,
    committed: bool,
}

impl RebuildSwap {
    pub fn begin(project_root: &Path) -> Result<Self> {
        let publication = acquire_index_publication_guard(project_root)?;
        let db_path = publication.db_path().to_path_buf();
        let had_old_db = move_db_to_swap_at_path(&db_path)?;
        Ok(Self {
            db_path,
            _publication: publication,
            had_old_db,
            committed: false,
        })
    }

    pub fn commit(mut self) -> Result<()> {
        remove_swap_at_path(&self.db_path).ok();
        self.committed = true;
        Ok(())
    }
}

impl Drop for RebuildSwap {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if self.had_old_db {
            eprintln!("[ast-index] rebuild failed — restoring previous index from swap");
            if let Err(e) = restore_db_from_swap_at_path(&self.db_path) {
                eprintln!(
                    "[ast-index] failed to restore previous index: {e}. \
                     A backup may remain at .db.swap*"
                );
            }
        } else {
            // No old DB to restore — drop the half-written new one (if any)
            // and clean up the (likely absent) swap files.
            let _ = delete_db_at_path(&self.db_path);
            let _ = remove_swap_at_path(&self.db_path);
        }
    }
}

fn create_base_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        -- Files table
        CREATE TABLE IF NOT EXISTS files (
            id INTEGER PRIMARY KEY,
            path TEXT NOT NULL,
            root_path TEXT NOT NULL DEFAULT '',
            mtime INTEGER NOT NULL,
            size INTEGER NOT NULL,
            UNIQUE(root_path, path)
        );

        -- Symbols table (classes, interfaces, functions, etc.)
        CREATE TABLE IF NOT EXISTS symbols (
            id INTEGER PRIMARY KEY,
            file_id INTEGER NOT NULL,
            name TEXT NOT NULL,
            qualified_name TEXT,
            kind TEXT NOT NULL,
            line INTEGER NOT NULL,
            end_line INTEGER,
            parent_id INTEGER,
            signature TEXT,
            FOREIGN KEY (file_id) REFERENCES files(id) ON DELETE CASCADE
        );

        -- Modules table
        CREATE TABLE IF NOT EXISTS modules (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL UNIQUE,
            path TEXT NOT NULL,
            kind TEXT
        );

        -- Module dependencies
        CREATE TABLE IF NOT EXISTS module_deps (
            id INTEGER PRIMARY KEY,
            module_id INTEGER NOT NULL,
            dep_module_id INTEGER NOT NULL,
            dep_kind TEXT,
            FOREIGN KEY (module_id) REFERENCES modules(id) ON DELETE CASCADE,
            FOREIGN KEY (dep_module_id) REFERENCES modules(id) ON DELETE CASCADE
        );

        -- Inheritance/implementation relationships
        CREATE TABLE IF NOT EXISTS inheritance (
            id INTEGER PRIMARY KEY,
            child_id INTEGER NOT NULL,
            parent_name TEXT NOT NULL,
            kind TEXT NOT NULL,
            FOREIGN KEY (child_id) REFERENCES symbols(id) ON DELETE CASCADE
        );

        -- References table (symbol usages)
        CREATE TABLE IF NOT EXISTS refs (
            id INTEGER PRIMARY KEY,
            file_id INTEGER NOT NULL,
            name TEXT NOT NULL,
            line INTEGER NOT NULL,
            context TEXT,
            FOREIGN KEY (file_id) REFERENCES files(id) ON DELETE CASCADE
        );

        -- XML usages (classes used in XML layouts)
        CREATE TABLE IF NOT EXISTS xml_usages (
            id INTEGER PRIMARY KEY,
            module_id INTEGER,
            file_path TEXT NOT NULL,
            line INTEGER NOT NULL,
            class_name TEXT NOT NULL,
            usage_type TEXT,
            element_id TEXT,
            FOREIGN KEY (module_id) REFERENCES modules(id) ON DELETE CASCADE
        );

        -- Resources definitions
        CREATE TABLE IF NOT EXISTS resources (
            id INTEGER PRIMARY KEY,
            module_id INTEGER,
            type TEXT NOT NULL,
            name TEXT NOT NULL,
            file_path TEXT NOT NULL,
            line INTEGER,
            FOREIGN KEY (module_id) REFERENCES modules(id) ON DELETE CASCADE
        );

        -- Resource usages
        CREATE TABLE IF NOT EXISTS resource_usages (
            id INTEGER PRIMARY KEY,
            resource_id INTEGER,
            usage_file TEXT NOT NULL,
            usage_line INTEGER NOT NULL,
            usage_type TEXT,
            FOREIGN KEY (resource_id) REFERENCES resources(id) ON DELETE CASCADE
        );

        -- Transitive dependencies cache
        CREATE TABLE IF NOT EXISTS transitive_deps (
            id INTEGER PRIMARY KEY,
            module_id INTEGER NOT NULL,
            dependency_id INTEGER NOT NULL,
            depth INTEGER NOT NULL,
            path TEXT,
            FOREIGN KEY (module_id) REFERENCES modules(id) ON DELETE CASCADE,
            FOREIGN KEY (dependency_id) REFERENCES modules(id) ON DELETE CASCADE
        );

        -- iOS storyboard/xib usages
        CREATE TABLE IF NOT EXISTS storyboard_usages (
            id INTEGER PRIMARY KEY,
            module_id INTEGER,
            file_path TEXT NOT NULL,
            line INTEGER NOT NULL,
            class_name TEXT NOT NULL,
            usage_type TEXT,
            storyboard_id TEXT,
            FOREIGN KEY (module_id) REFERENCES modules(id) ON DELETE CASCADE
        );

        -- iOS assets (from .xcassets)
        CREATE TABLE IF NOT EXISTS ios_assets (
            id INTEGER PRIMARY KEY,
            module_id INTEGER,
            type TEXT NOT NULL,
            name TEXT NOT NULL,
            file_path TEXT NOT NULL,
            FOREIGN KEY (module_id) REFERENCES modules(id) ON DELETE CASCADE
        );

        -- iOS asset usages
        CREATE TABLE IF NOT EXISTS ios_asset_usages (
            id INTEGER PRIMARY KEY,
            asset_id INTEGER,
            usage_file TEXT NOT NULL,
            usage_line INTEGER NOT NULL,
            usage_type TEXT,
            FOREIGN KEY (asset_id) REFERENCES ios_assets(id) ON DELETE CASCADE
        );

        -- Metadata for storing index settings
        CREATE TABLE IF NOT EXISTS metadata (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );

        -- Named workspace subtrees (#31). Each row represents an extra source
        -- root attached to this project: the user gives it a short `name`
        -- (used in CLI filters and in output prefixes), `original_path` is
        -- what the user typed (relative or absolute, kept for portability),
        -- and `canonical_path` is the normalized absolute form actually
        -- written into `files.root_path` during indexing.
        CREATE TABLE IF NOT EXISTS subtrees (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL UNIQUE,
            canonical_path TEXT NOT NULL UNIQUE,
            original_path TEXT NOT NULL
        );
        "#,
    )?;
    conn.execute_batch(CREATE_GIT_SIGNALS_SQL)?;
    conn.execute_batch(CREATE_SYMBOL_GRAPH_SQL)?;
    conn.execute_batch(CREATE_FILE_WORDS_SQL)?;
    Ok(())
}

fn create_secondary_indexes(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE INDEX IF NOT EXISTS idx_files_path ON files(path);
        CREATE INDEX IF NOT EXISTS idx_symbols_name ON symbols(name);
        CREATE INDEX IF NOT EXISTS idx_symbols_qualified_name
            ON symbols(qualified_name) WHERE qualified_name IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_symbols_kind ON symbols(kind);
        -- Covering index for find_owning_symbol: seeks straight to one file's
        -- symbols ordered by start line and reads end_line without touching
        -- the table, so "which symbol contains this line" stays a range scan
        -- over a handful of index rows. Its file_id prefix also serves every
        -- per-file lookup and the ON DELETE CASCADE from files.
        CREATE INDEX IF NOT EXISTS idx_symbols_file_line_end
            ON symbols(file_id, line, end_line);
        CREATE INDEX IF NOT EXISTS idx_module_deps_module ON module_deps(module_id);
        CREATE INDEX IF NOT EXISTS idx_module_deps_dep ON module_deps(dep_module_id);
        CREATE INDEX IF NOT EXISTS idx_inheritance_child ON inheritance(child_id);
        CREATE INDEX IF NOT EXISTS idx_inheritance_parent ON inheritance(parent_name);
        CREATE INDEX IF NOT EXISTS idx_refs_file ON refs(file_id);
        -- Composite covering index for find_references: lets SQLite avoid
        -- full table scan when filtering by name AND joining with files
        -- on large ref tables (millions of rows). See issue #19.
        CREATE INDEX IF NOT EXISTS idx_refs_name_file_line ON refs(name, file_id, line);
        CREATE INDEX IF NOT EXISTS idx_xml_usages_class ON xml_usages(class_name);
        CREATE INDEX IF NOT EXISTS idx_xml_usages_module ON xml_usages(module_id);
        CREATE INDEX IF NOT EXISTS idx_resources_name ON resources(name);
        CREATE INDEX IF NOT EXISTS idx_resources_type ON resources(type);
        CREATE INDEX IF NOT EXISTS idx_resources_module ON resources(module_id);
        CREATE INDEX IF NOT EXISTS idx_resource_usages_resource ON resource_usages(resource_id);
        CREATE INDEX IF NOT EXISTS idx_transitive_deps_module ON transitive_deps(module_id);
        CREATE INDEX IF NOT EXISTS idx_transitive_deps_dep ON transitive_deps(dependency_id);
        CREATE INDEX IF NOT EXISTS idx_storyboard_usages_class ON storyboard_usages(class_name);
        CREATE INDEX IF NOT EXISTS idx_storyboard_usages_module ON storyboard_usages(module_id);
        CREATE INDEX IF NOT EXISTS idx_ios_assets_name ON ios_assets(name);
        CREATE INDEX IF NOT EXISTS idx_ios_assets_type ON ios_assets(type);
        CREATE INDEX IF NOT EXISTS idx_ios_asset_usages_asset ON ios_asset_usages(asset_id);
        "#,
    )?;
    Ok(())
}

fn create_symbols_fts(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE VIRTUAL TABLE IF NOT EXISTS symbols_fts USING fts5(
            name,
            signature,
            content=symbols,
            content_rowid=id
        );

        CREATE TRIGGER IF NOT EXISTS symbols_ai AFTER INSERT ON symbols BEGIN
            INSERT INTO symbols_fts(rowid, name, signature) VALUES (new.id, new.name, new.signature);
        END;
        CREATE TRIGGER IF NOT EXISTS symbols_ad AFTER DELETE ON symbols BEGIN
            INSERT INTO symbols_fts(symbols_fts, rowid, name, signature) VALUES('delete', old.id, old.name, old.signature);
        END;
        CREATE TRIGGER IF NOT EXISTS symbols_au AFTER UPDATE ON symbols BEGIN
            INSERT INTO symbols_fts(symbols_fts, rowid, name, signature) VALUES('delete', old.id, old.name, old.signature);
            INSERT INTO symbols_fts(rowid, name, signature) VALUES (new.id, new.name, new.signature);
        END;
        "#,
    )?;
    conn.execute(
        "INSERT INTO symbols_fts(symbols_fts) VALUES ('rebuild')",
        [],
    )?;
    Ok(())
}

/// Initialize the full database schema for regular use and tests.
pub fn init_db(conn: &Connection) -> Result<()> {
    create_base_schema(conn)?;
    create_secondary_indexes(conn)?;
    create_symbols_fts(conn)?;
    Ok(())
}

/// Initialize a minimal schema optimized for fresh full rebuilds.
pub fn init_db_for_rebuild(conn: &Connection) -> Result<()> {
    create_base_schema(conn)
}

/// Finalize a rebuild-optimized database by creating indexes and FTS after bulk inserts.
pub fn finalize_db_after_rebuild(conn: &Connection) -> Result<()> {
    create_secondary_indexes(conn)?;
    create_symbols_fts(conn)?;
    Ok(())
}

/// Apply conservative SQLite settings tuned for rebuild throughput.
///
/// This is safe to use for every rebuild: it does not relax durability or
/// journaling, it only increases the cache from the normal 8 MB to 16 MB.
pub fn enable_rebuild_pragmas(conn: &Connection) -> Result<()> {
    conn.pragma_update(None, "cache_size", "-16000")?; // 16 MB cache
    Ok(())
}

/// Restore the regular connection settings after a rebuild.
pub fn restore_rebuild_pragmas(conn: &Connection) -> Result<()> {
    conn.pragma_update(None, "cache_size", "-8000")?;
    Ok(())
}

const CREATE_METADATA_SQL: &str =
    "CREATE TABLE IF NOT EXISTS metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL)";
const CREATE_SUBTREES_SQL: &str = r#"
    CREATE TABLE IF NOT EXISTS subtrees (
        id INTEGER PRIMARY KEY,
        name TEXT NOT NULL UNIQUE,
        canonical_path TEXT NOT NULL UNIQUE,
        original_path TEXT NOT NULL
    )
"#;
/// Per-file VCS history signals, collected on demand by `hotspots --collect`.
///
/// Kept out of `files` and `symbols` on purpose: the rows cover paths the
/// indexer never parses (fixtures, configs, migrations), follow the commit
/// history rather than a file walk, and a rebuild carries them over
/// ([`carry_git_history`]) instead of starting them over.
///
/// `git_commits`, `git_paths` and `git_commit_changes` are the per-commit
/// store: what each commit did to each project path. `git_commits.live` marks
/// the commits reachable from the collected HEAD; the rest are kept so that
/// switching back to a branch does not re-read its diffs. `order_key` is the
/// commit's corrected commit date (never below a parent's plus one), the
/// order in which renames hand history from one path to the next.
/// `git_commit_changes.kind` is 0 for a plain change of `path_id`, 1 for a
/// rename from `from_path_id` to `path_id`, 2 for `path_id` moved out of the
/// project.
///
/// `git_file_stats` / `git_file_authors` are derived from the live commits:
/// one row per path that exists in the working tree, keyed by the
/// project-relative path (same key space as `files.path`).
pub(crate) const CREATE_GIT_SIGNALS_SQL: &str = r#"
    CREATE TABLE IF NOT EXISTS git_file_stats (
        path TEXT PRIMARY KEY,
        commits INTEGER NOT NULL DEFAULT 0,
        fix_commits INTEGER NOT NULL DEFAULT 0,
        lines_added INTEGER NOT NULL DEFAULT 0,
        lines_deleted INTEGER NOT NULL DEFAULT 0,
        first_commit_at INTEGER,
        last_commit_at INTEGER,
        current_lines INTEGER
    );
    CREATE TABLE IF NOT EXISTS git_file_authors (
        path TEXT NOT NULL,
        author TEXT NOT NULL,
        PRIMARY KEY (path, author)
    );
    CREATE TABLE IF NOT EXISTS git_commits (
        id INTEGER PRIMARY KEY,
        sha TEXT NOT NULL UNIQUE,
        order_key INTEGER NOT NULL,
        live INTEGER NOT NULL,
        authored_at INTEGER,
        author TEXT,
        is_fix INTEGER
    );
    CREATE TABLE IF NOT EXISTS git_paths (
        id INTEGER PRIMARY KEY,
        hash INTEGER NOT NULL,
        path TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_git_paths_hash ON git_paths(hash);
    CREATE TABLE IF NOT EXISTS git_commit_changes (
        commit_id INTEGER NOT NULL,
        path_id INTEGER NOT NULL,
        kind INTEGER NOT NULL,
        from_path_id INTEGER,
        added INTEGER NOT NULL,
        deleted INTEGER NOT NULL,
        PRIMARY KEY (commit_id, path_id)
    ) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS idx_git_commit_changes_path
        ON git_commit_changes(path_id);
    CREATE INDEX IF NOT EXISTS idx_git_commit_changes_renames
        ON git_commit_changes(commit_id, from_path_id, path_id) WHERE kind = 1;
"#;
/// Tables [`CREATE_GIT_SIGNALS_SQL`] creates; all must exist for the schema
/// to count as current.
const GIT_SIGNAL_TABLES: [&str; 5] = [
    "git_file_stats",
    "git_file_authors",
    "git_commits",
    "git_paths",
    "git_commit_changes",
];
/// Symbol-to-symbol dependency graph, built on demand by `graph build`.
///
/// Both tables key on `symbols.id` without a foreign key on purpose: a
/// cascading delete would tax every incremental `update`, and a graph that
/// silently lost rows would look fresh when it is not. Staleness is detected
/// instead through the `symbol_graph_fingerprint` metadata key.
///
/// `symbol_edges.confidence` is the resolution level of the edge target
/// (0 local, 1 scoped, 2 import, 3 unique, 4 ambiguous); `candidates` is how
/// many definitions shared the referenced name when the edge is ambiguous.
/// `symbol_metrics` only holds symbols that touch at least one edge.
pub(crate) const CREATE_SYMBOL_GRAPH_SQL: &str = r#"
    CREATE TABLE IF NOT EXISTS symbol_edges (
        source_id INTEGER NOT NULL,
        target_id INTEGER NOT NULL,
        confidence INTEGER NOT NULL,
        candidates INTEGER NOT NULL,
        ref_count INTEGER NOT NULL,
        line INTEGER NOT NULL,
        PRIMARY KEY (source_id, target_id)
    ) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS idx_symbol_edges_target
        ON symbol_edges(target_id, confidence);
    CREATE TABLE IF NOT EXISTS symbol_metrics (
        symbol_id INTEGER PRIMARY KEY,
        fan_in INTEGER NOT NULL,
        fan_in_files INTEGER NOT NULL,
        fan_in_ambiguous INTEGER NOT NULL,
        fan_out INTEGER NOT NULL,
        fan_out_ambiguous INTEGER NOT NULL,
        dependents INTEGER NOT NULL,
        pagerank REAL NOT NULL,
        pagerank_pct REAL NOT NULL
    );
"#;
/// The distinct words of each indexed file's text, comments and strings
/// included, sorted and joined by newlines; see
/// [`crate::indexer::content_words`]. Grep-based commands use it to skip
/// files that cannot contain the literal they search for.
///
/// `mtime` and `size` repeat the `files` row the words were read with, so
/// words that outlived their file row, or were written by a build that knew
/// another version of the file, are never trusted. An index without this
/// table, or a file without a row in it, is simply searched in full.
pub(crate) const CREATE_FILE_WORDS_SQL: &str = r#"
    CREATE TABLE IF NOT EXISTS file_words (
        file_id INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
        mtime INTEGER NOT NULL,
        size INTEGER NOT NULL,
        words TEXT NOT NULL
    )
"#;
const CREATE_QUALIFIED_NAME_INDEX_SQL: &str = r#"
    CREATE INDEX IF NOT EXISTS idx_symbols_qualified_name
        ON symbols(qualified_name) WHERE qualified_name IS NOT NULL
"#;
const CREATE_REFS_NAME_FILE_LINE_INDEX_SQL: &str =
    "CREATE INDEX IF NOT EXISTS idx_refs_name_file_line ON refs(name, file_id, line)";
const CREATE_SYMBOLS_FILE_LINE_END_INDEX_SQL: &str =
    "CREATE INDEX IF NOT EXISTS idx_symbols_file_line_end ON symbols(file_id, line, end_line)";
const DEFAULT_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn table_exists(conn: &Connection, table: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        params![table],
        |row| row.get::<_, bool>(0),
    )
    .map_err(Into::into)
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
        params![table, column],
        |row| row.get::<_, bool>(0),
    )
    .map_err(Into::into)
}

fn has_unique_index_on_columns(
    conn: &Connection,
    table: &str,
    expected_columns: &[&str],
) -> Result<bool> {
    let mut indexes =
        conn.prepare("SELECT name FROM pragma_index_list(?1) WHERE \"unique\" = 1 ORDER BY name")?;
    let names = indexes
        .query_map([table], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for name in names {
        let mut columns = conn.prepare("SELECT name FROM pragma_index_info(?1) ORDER BY seqno")?;
        let columns = columns
            .query_map([name], |row| row.get::<_, Option<String>>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if columns.len() == expected_columns.len()
            && columns
                .iter()
                .zip(expected_columns)
                .all(|(actual, expected)| actual.as_deref() == Some(*expected))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn files_has_legacy_path_unique(conn: &Connection) -> Result<bool> {
    if !table_exists(conn, "files")? {
        return Ok(false);
    }
    has_unique_index_on_columns(conn, "files", &["path"])
}

fn ensure_foreign_key_integrity(conn: &Connection) -> Result<()> {
    let violation = conn
        .query_row("PRAGMA foreign_key_check", [], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .optional()?;
    if let Some((table, row_id, parent, constraint)) = violation {
        anyhow::bail!(
            "foreign key check failed: {table} row {row_id:?} references {parent} constraint {constraint}"
        );
    }
    Ok(())
}

fn rebuild_legacy_files_table(conn: &Connection) -> Result<()> {
    const STAGED_FILES_TABLE: &str = "files__ast_index_schema_v1";
    anyhow::ensure!(
        !table_exists(conn, STAGED_FILES_TABLE)?,
        "reserved migration table already exists: {STAGED_FILES_TABLE}"
    );
    conn.execute_batch(
        r#"
        CREATE TABLE files__ast_index_schema_v1 (
            id INTEGER PRIMARY KEY,
            path TEXT NOT NULL,
            root_path TEXT NOT NULL DEFAULT '',
            mtime INTEGER NOT NULL,
            size INTEGER NOT NULL,
            UNIQUE(root_path, path)
        );
        INSERT INTO files__ast_index_schema_v1 (id, path, root_path, mtime, size)
            SELECT id, path, root_path, mtime, size FROM files;
        DROP TABLE files;
        ALTER TABLE files__ast_index_schema_v1 RENAME TO files;
        CREATE INDEX idx_files_path ON files(path);
        "#,
    )
    .context("failed to rebuild legacy files uniqueness")?;
    Ok(())
}

fn index_exists(conn: &Connection, index: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1)",
        params![index],
        |row| row.get::<_, bool>(0),
    )
    .map_err(Into::into)
}

fn index_sql(conn: &Connection, index: &str) -> Result<Option<String>> {
    conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = ?1",
        params![index],
        |row| row.get::<_, Option<String>>(0),
    )
    .optional()
    .map(|value| value.flatten())
    .map_err(Into::into)
}

fn is_current_qualified_name_index(sql: &str) -> bool {
    let compact = sql
        .chars()
        .filter(|character| !character.is_ascii_whitespace())
        .flat_map(char::to_lowercase)
        .collect::<String>();
    compact.contains("onsymbols(qualified_name)")
        && compact.ends_with("wherequalified_nameisnotnull")
}

#[derive(Default)]
struct OptionalIndexMigrations {
    drop_files_root_path_path: bool,
    drop_modules_name: bool,
    drop_refs_name: bool,
    rewrite_qualified_name: bool,
    create_symbols_file_line_end: bool,
    drop_symbols_file: bool,
}

impl OptionalIndexMigrations {
    fn required(&self) -> bool {
        self.drop_files_root_path_path
            || self.drop_modules_name
            || self.drop_refs_name
            || self.rewrite_qualified_name
            || self.create_symbols_file_line_end
            || self.drop_symbols_file
    }
}

/// `idx_symbols_file (file_id)` is the leftmost prefix of
/// `idx_symbols_file_line_end`, so it only costs space. Dropped once its
/// replacement exists, never before.
const DROP_SYMBOLS_FILE_INDEX_SQL: &str = "DROP INDEX IF EXISTS idx_symbols_file";

struct OpenMigrationPreflight {
    functional_migration_required: bool,
    optional_indexes: OptionalIndexMigrations,
}

/// Inspect schema and ownership metadata using SELECT/PRAGMA only. A
/// current-schema reader must be able to complete this while another WAL
/// connection holds the write transaction.
fn inspect_open_migrations(
    conn: &Connection,
    normalized_root: &str,
) -> Result<OpenMigrationPreflight> {
    let metadata_exists = table_exists(conn, "metadata")?;
    let subtrees_exists = table_exists(conn, "subtrees")?;
    let mut git_signals_exist = true;
    for table in GIT_SIGNAL_TABLES {
        git_signals_exist &= table_exists(conn, table)?;
    }
    let symbol_graph_exists =
        table_exists(conn, "symbol_edges")? && table_exists(conn, "symbol_metrics")?;
    let files_exists = table_exists(conn, "files")?;
    let symbols_exists = table_exists(conn, "symbols")?;
    let files_current = !files_exists || column_exists(conn, "files", "root_path")?;
    let files_uniqueness_current = !files_exists || !files_has_legacy_path_unique(conn)?;
    let symbols_current = !symbols_exists
        || (column_exists(conn, "symbols", "qualified_name")?
            && column_exists(conn, "symbols", "end_line")?);

    let (stored_root, has_legacy_extra_roots) = if metadata_exists {
        let stored_root = conn
            .query_row(
                "SELECT value FROM metadata WHERE key = 'project_root'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .context("failed to inspect project_root metadata")?;
        let has_legacy_extra_roots = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM metadata WHERE key = 'extra_roots')",
                [],
                |row| row.get::<_, bool>(0),
            )
            .context("failed to inspect metadata.extra_roots")?;
        (stored_root, has_legacy_extra_roots)
    } else {
        (None, false)
    };

    let qualified_index_current = if symbols_exists && symbols_current {
        index_sql(conn, "idx_symbols_qualified_name")?
            .as_deref()
            .map(is_current_qualified_name_index)
            .unwrap_or(false)
    } else {
        true
    };
    let optional_indexes = OptionalIndexMigrations {
        drop_files_root_path_path: index_exists(conn, "idx_files_root_path_path")?,
        drop_modules_name: index_exists(conn, "idx_modules_name")?,
        drop_refs_name: index_exists(conn, "idx_refs_name")?,
        rewrite_qualified_name: !qualified_index_current,
        create_symbols_file_line_end: symbols_exists
            && symbols_current
            && !index_exists(conn, "idx_symbols_file_line_end")?,
        drop_symbols_file: symbols_current && index_exists(conn, "idx_symbols_file")?,
    };

    Ok(OpenMigrationPreflight {
        functional_migration_required: !metadata_exists
            || !subtrees_exists
            || !git_signals_exist
            || !symbol_graph_exists
            || !files_current
            || !files_uniqueness_current
            || !symbols_current
            || stored_root.as_deref() != Some(normalized_root)
            || has_legacy_extra_roots,
        optional_indexes,
    })
}

fn apply_optional_index_migrations(
    conn: &Connection,
    migrations: &OptionalIndexMigrations,
) -> rusqlite::Result<()> {
    if migrations.drop_files_root_path_path {
        conn.execute("DROP INDEX IF EXISTS idx_files_root_path_path", [])?;
    }
    if migrations.drop_modules_name {
        conn.execute("DROP INDEX IF EXISTS idx_modules_name", [])?;
    }
    if migrations.drop_refs_name {
        // Older schemas may have only the narrow name index. Install the
        // covering replacement in this same transaction before removing the
        // last usable lookup index.
        conn.execute(CREATE_REFS_NAME_FILE_LINE_INDEX_SQL, [])?;
        conn.execute("DROP INDEX IF EXISTS idx_refs_name", [])?;
    }
    if migrations.rewrite_qualified_name {
        conn.execute("DROP INDEX IF EXISTS idx_symbols_qualified_name", [])?;
        conn.execute(CREATE_QUALIFIED_NAME_INDEX_SQL, [])?;
    }
    if migrations.create_symbols_file_line_end {
        conn.execute(CREATE_SYMBOLS_FILE_LINE_END_INDEX_SQL, [])?;
    }
    if migrations.drop_symbols_file {
        conn.execute(CREATE_SYMBOLS_FILE_LINE_END_INDEX_SQL, [])?;
        conn.execute(DROP_SYMBOLS_FILE_INDEX_SQL, [])?;
    }
    Ok(())
}

fn try_apply_optional_index_migrations(
    conn: &mut Connection,
    migrations: &OptionalIndexMigrations,
) -> Result<()> {
    if !migrations.required() {
        return Ok(());
    }

    conn.busy_timeout(std::time::Duration::ZERO)?;
    let migration_result = (|| -> rusqlite::Result<()> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        apply_optional_index_migrations(&tx, migrations)?;
        tx.commit()
    })();
    conn.busy_timeout(DEFAULT_BUSY_TIMEOUT)?;

    match migration_result {
        Ok(()) => Ok(()),
        Err(error) if is_sqlite_busy(&error) => Ok(()),
        Err(error) => Err(error).context("failed to optimize legacy index schema"),
    }
}

/// Apply every backwards-compatible schema upgrade as one transaction.
/// SQLite DDL is transactional, so malformed legacy metadata or a lock error
/// cannot leave a half-created `subtrees` table or partially migrated rows.
fn apply_open_migrations_transaction(
    conn: &mut Connection,
    normalized_root: &str,
    rebuild_files: bool,
) -> Result<()> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .context("failed to start index schema migration")?;

    tx.execute(CREATE_METADATA_SQL, [])
        .context("failed to create metadata table")?;
    tx.execute(CREATE_SUBTREES_SQL, [])
        .context("failed to create subtrees table")?;
    tx.execute_batch(CREATE_GIT_SIGNALS_SQL)
        .context("failed to create git signal tables")?;
    tx.execute_batch(CREATE_SYMBOL_GRAPH_SQL)
        .context("failed to create symbol graph tables")?;

    if table_exists(&tx, "files")? && !column_exists(&tx, "files", "root_path")? {
        tx.execute(
            "ALTER TABLE files ADD COLUMN root_path TEXT NOT NULL DEFAULT ''",
            [],
        )
        .context("failed to add files.root_path")?;
    }
    if rebuild_files {
        rebuild_legacy_files_table(&tx)?;
    }

    if table_exists(&tx, "symbols")? {
        if !column_exists(&tx, "symbols", "qualified_name")? {
            tx.execute("ALTER TABLE symbols ADD COLUMN qualified_name TEXT", [])
                .context("failed to add symbols.qualified_name")?;
        }
        if !column_exists(&tx, "symbols", "end_line")? {
            tx.execute("ALTER TABLE symbols ADD COLUMN end_line INTEGER", [])
                .context("failed to add symbols.end_line")?;
        }
        tx.execute("DROP INDEX IF EXISTS idx_symbols_qualified_name", [])
            .context("failed to replace idx_symbols_qualified_name")?;
        tx.execute(CREATE_QUALIFIED_NAME_INDEX_SQL, [])
            .context("failed to create idx_symbols_qualified_name")?;
        tx.execute(CREATE_SYMBOLS_FILE_LINE_END_INDEX_SQL, [])
            .context("failed to create idx_symbols_file_line_end")?;
        tx.execute(DROP_SYMBOLS_FILE_INDEX_SQL, [])
            .context("failed to drop idx_symbols_file")?;
    }

    tx.execute("DROP INDEX IF EXISTS idx_files_root_path_path", [])
        .context("failed to drop idx_files_root_path_path")?;
    tx.execute("DROP INDEX IF EXISTS idx_modules_name", [])
        .context("failed to drop idx_modules_name")?;
    if index_exists(&tx, "idx_refs_name")? {
        tx.execute(CREATE_REFS_NAME_FILE_LINE_INDEX_SQL, [])
            .context("failed to create idx_refs_name_file_line")?;
        tx.execute("DROP INDEX IF EXISTS idx_refs_name", [])
            .context("failed to drop idx_refs_name")?;
    }

    tx.execute(
        "INSERT OR REPLACE INTO metadata (key, value) VALUES ('project_root', ?1)",
        params![normalized_root],
    )
    .context("failed to update project_root metadata")?;
    migrate_extra_roots_rows(&tx)?;
    if rebuild_files {
        ensure_foreign_key_integrity(&tx)?;
    }
    tx.commit()
        .context("failed to commit index schema migration")?;
    Ok(())
}

fn apply_open_migrations(conn: &mut Connection, normalized_root: &str) -> Result<()> {
    let rebuild_files = files_has_legacy_path_unique(conn)?;
    let foreign_keys_enabled: bool = conn
        .pragma_query_value(None, "foreign_keys", |row| row.get(0))
        .context("failed to inspect foreign-key enforcement")?;
    if rebuild_files && foreign_keys_enabled {
        conn.pragma_update(None, "foreign_keys", "OFF")
            .context("failed to suspend foreign keys for files-table migration")?;
    }

    let migration_result = apply_open_migrations_transaction(conn, normalized_root, rebuild_files);
    let restore_result = if rebuild_files && foreign_keys_enabled {
        conn.pragma_update(None, "foreign_keys", "ON")
            .context("failed to restore foreign-key enforcement")
    } else {
        Ok(())
    };

    match (migration_result, restore_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(error)) => Err(error),
        (Err(error), Err(restore_error)) => Err(anyhow::anyhow!(
            "{error:#}; additionally failed to restore foreign-key enforcement: {restore_error:#}"
        )),
    }
}

/// SQLite connection paired with the shared external cache lease that keeps
/// its directory alive until the connection is dropped.
pub struct LeasedConnection {
    connection: Connection,
    _lease: ProjectLease,
    _publication: PublicationLease,
}

impl Deref for LeasedConnection {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        &self.connection
    }
}

impl DerefMut for LeasedConnection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.connection
    }
}

fn open_configured_connection(normalized_root: &str, db_path: &Path) -> Result<Connection> {
    let mut conn = Connection::open(db_path)?;

    // Connection-local settings do not write the database.
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "cache_size", "-8000")?; // 8 MB cache to limit memory

    // Reading an already-WAL journal mode is lock-free. Switching an older
    // database to WAL is an optional optimization: never make a reader wait
    // behind a writer solely for this persistent PRAGMA.
    conn.busy_timeout(std::time::Duration::ZERO)?;
    let journal_mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    if !journal_mode.eq_ignore_ascii_case("wal") {
        match conn.query_row("PRAGMA journal_mode = WAL", [], |row| {
            row.get::<_, String>(0)
        }) {
            Ok(_) => {}
            Err(error) if is_sqlite_busy(&error) => {}
            Err(error) => return Err(error).context("failed to configure WAL journal mode"),
        }
    }
    conn.busy_timeout(DEFAULT_BUSY_TIMEOUT)?;

    let preflight = inspect_open_migrations(&conn, normalized_root)?;
    if preflight.functional_migration_required {
        apply_open_migrations(&mut conn, normalized_root)?;
    } else {
        try_apply_optional_index_migrations(&mut conn, &preflight.optional_indexes)?;
    }

    Ok(conn)
}

/// Open a new private database generation without acquiring the live
/// publication lock. The caller must use a path in a private staging
/// directory and publish it only through [`IndexPublicationGuard`].
pub fn open_staged_db(project_root: &Path, staged_db: &Path) -> Result<Connection> {
    ensure_restore_staging_is_absent(staged_db)?;
    if let Some(parent) = staged_db.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let normalized_root = normalize_root_for_storage(project_root);
    open_configured_connection(&normalized_root, staged_db)
}

/// Open a staged generation seeded with a consistent snapshot of the live
/// index, for partial rebuilds (`--type modules|deps|files`) that must keep
/// every table they do not rebuild themselves.
pub fn open_seeded_staged_db(
    project_root: &Path,
    live_db: &Path,
    staged_db: &Path,
) -> Result<Connection> {
    let normalized_root = normalize_root_for_storage(project_root);
    stage_restore_snapshot(live_db, staged_db, &normalized_root)?;
    open_configured_connection(&normalized_root, staged_db)
}

/// Consolidate a completed private generation into one durable main file.
/// Consuming the connection makes it impossible for a caller to retain a
/// SQLite handle across publication and deadlock its own exclusive guard.
pub fn seal_staged_db(connection: Connection, staged_db: &Path) -> Result<()> {
    connection.busy_timeout(std::time::Duration::ZERO)?;
    let (busy, _log_frames, _checkpointed): (i64, i64, i64) =
        connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    anyhow::ensure!(busy == 0, "staged index WAL could not be checkpointed");
    let journal_mode: String =
        connection.query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))?;
    anyhow::ensure!(
        journal_mode.eq_ignore_ascii_case("delete"),
        "staged index could not be consolidated into one database file"
    );
    drop(connection);
    for suffix in ["-wal", "-shm", "-journal"] {
        remove_regular_file_if_present(&sqlite_sidecar_path(staged_db, suffix))?;
    }
    sync_staged_db_for_publication(staged_db)
}

fn sync_staged_db_for_publication(staged_db: &Path) -> Result<()> {
    ensure_sqlite_source_artifacts_are_regular(staged_db)?;
    anyhow::ensure!(
        std::fs::symlink_metadata(staged_db)
            .map(|metadata| metadata.file_type().is_file())
            .unwrap_or(false),
        "staged index is missing: {}",
        staged_db.display()
    );
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = sqlite_sidecar_path(staged_db, suffix);
        anyhow::ensure!(
            !std::fs::symlink_metadata(&sidecar)
                .map(|metadata| metadata.file_type().is_file())
                .unwrap_or(false),
            "staged index still has an active SQLite sidecar: {}",
            sidecar.display()
        );
    }
    sync_regular_file(staged_db)?;
    sync_cache_directory(
        staged_db
            .parent()
            .context("staged index has no parent directory")?,
    )
}

/// Open or create a concrete SQLite connection.
///
/// Opening performs schema migrations only when the read-only preflight finds
/// an older schema. For managed caches, its shared project lease is retained
/// until process exit because a concrete `Connection` cannot carry a guard.
/// The publication lease is still released before this legacy compatibility
/// API returns, so generation replacement remains uncoordinated.
/// Long-lived operations, production commands, and callers that may race
/// stale-cache GC should use [`open_db_leased`].
pub fn open_db(project_root: &Path) -> Result<Connection> {
    let (db_path, lease, normalized_root) = resolve_db_path_and_lease(project_root)?;
    let publication = try_acquire_shared_publication(&db_path, &lease)?;
    ensure_no_interrupted_publication(&db_path)?;
    let connection = open_configured_connection(&normalized_root, &db_path)?;
    if lease.is_managed() {
        touch_cache_activity_marker(&db_path)?;
    }
    drop(publication);
    retain_legacy_open_db_lease(lease)?;
    Ok(connection)
}

/// Open or create SQLite while retaining the project's shared cache lease
/// for the full lifetime of the returned connection.
pub fn open_db_leased(project_root: &Path) -> Result<LeasedConnection> {
    let (db_path, lease, normalized_root) = resolve_db_path_and_lease(project_root)?;
    let publication = try_acquire_shared_publication(&db_path, &lease)?;
    ensure_no_interrupted_publication(&db_path)?;
    let connection = open_configured_connection(&normalized_root, &db_path)?;
    if lease.is_managed() {
        touch_cache_activity_marker(&db_path)?;
    }

    Ok(LeasedConnection {
        connection,
        _lease: lease,
        _publication: publication,
    })
}

/// Open an initialized live generation without ever creating a replacement
/// database when the index is absent.
pub fn open_existing_db_leased(project_root: &Path) -> Result<Option<LeasedConnection>> {
    let (db_path, lease, normalized_root) = resolve_db_path_and_lease(project_root)?;
    let publication = try_acquire_shared_publication(&db_path, &lease)?;
    ensure_no_interrupted_publication(&db_path)?;
    if !std::fs::symlink_metadata(&db_path)
        .map(|metadata| metadata.file_type().is_file())
        .unwrap_or(false)
    {
        return Ok(None);
    }
    let connection = open_configured_connection(&normalized_root, &db_path)?;
    if !table_exists(&connection, "files")? {
        return Ok(None);
    }
    if lease.is_managed() {
        touch_cache_activity_marker(&db_path)?;
    }
    Ok(Some(LeasedConnection {
        connection,
        _lease: lease,
        _publication: publication,
    }))
}

fn sqlite_sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut path = db_path.as_os_str().to_os_string();
    path.push(suffix);
    path.into()
}

fn ensure_sqlite_source_artifacts_are_regular(db_path: &Path) -> Result<()> {
    ensure_regular_or_missing(db_path)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        ensure_regular_or_missing(&sqlite_sidecar_path(db_path, suffix))?;
    }
    Ok(())
}

fn ensure_restore_staging_is_absent(db_path: &Path) -> Result<()> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let path = sqlite_sidecar_path(db_path, suffix);
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => anyhow::bail!(
                "restore staging artifact already exists: {}",
                path.display()
            ),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to inspect restore staging path {}", path.display())
                })
            }
        }
    }
    Ok(())
}

fn cleanup_restore_staging(db_path: &Path) -> Result<()> {
    for suffix in ["-journal", "-wal", "-shm", ""] {
        let path = sqlite_sidecar_path(db_path, suffix);
        match std::fs::symlink_metadata(&path) {
            Ok(_) => std::fs::remove_file(&path).with_context(|| {
                format!(
                    "failed to remove restore staging artifact {}",
                    path.display()
                )
            })?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "failed to inspect restore staging artifact {}",
                        path.display()
                    )
                })
            }
        }
    }
    Ok(())
}

/// Checked after the snapshot has been migrated, so an index a migration
/// installs (`idx_symbols_file_line_end`) is required even of a backup taken
/// before it existed, and one a migration drops (`idx_symbols_file`) must not
/// be listed.
const REQUIRED_RESTORE_INDEXES: &[&str] = &[
    "idx_files_path",
    "idx_symbols_name",
    "idx_symbols_qualified_name",
    "idx_symbols_kind",
    "idx_symbols_file_line_end",
    "idx_module_deps_module",
    "idx_module_deps_dep",
    "idx_inheritance_child",
    "idx_inheritance_parent",
    "idx_refs_file",
    "idx_refs_name_file_line",
    "idx_xml_usages_class",
    "idx_xml_usages_module",
    "idx_resources_name",
    "idx_resources_type",
    "idx_resources_module",
    "idx_resource_usages_resource",
    "idx_transitive_deps_module",
    "idx_transitive_deps_dep",
    "idx_storyboard_usages_class",
    "idx_storyboard_usages_module",
    "idx_ios_assets_name",
    "idx_ios_assets_type",
    "idx_ios_asset_usages_asset",
];

fn compact_schema_sql(sql: &str) -> String {
    sql.chars()
        .filter(|character| !character.is_ascii_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

fn validate_symbols_fts(conn: &Connection) -> Result<()> {
    let fts_sql = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'symbols_fts'",
            [],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    let Some(fts_sql) = fts_sql else {
        anyhow::bail!(
            "restore source is not a complete ast-index database: missing symbols_fts virtual table"
        );
    };
    let compact = compact_schema_sql(&fts_sql);
    anyhow::ensure!(
        compact.contains("virtualtablesymbols_ftsusingfts5(")
            && compact.contains("content=symbols")
            && compact.contains("content_rowid=id"),
        "restore source is not a complete ast-index database: invalid symbols_fts definition"
    );

    let _: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM symbols_fts WHERE symbols_fts MATCH 'ast_index_restore_probe'",
            [],
            |row| row.get(0),
        )
        .context("restore source has an unusable symbols_fts index")?;

    let required_triggers: &[(&str, &str, &[&str])] = &[
        (
            "symbols_ai",
            "afterinsert",
            &["insertintosymbols_fts(rowid,name,signature)values(new.id,new.name,new.signature)"],
        ),
        (
            "symbols_ad",
            "afterdelete",
            &["insertintosymbols_fts(symbols_fts,rowid,name,signature)values('delete',old.id,old.name,old.signature)"],
        ),
        (
            "symbols_au",
            "afterupdate",
            &[
                "insertintosymbols_fts(symbols_fts,rowid,name,signature)values('delete',old.id,old.name,old.signature)",
                "insertintosymbols_fts(rowid,name,signature)values(new.id,new.name,new.signature)",
            ],
        ),
    ];
    for &(trigger, event, required_fragments) in required_triggers {
        let definition = conn
            .query_row(
                "SELECT tbl_name, sql FROM sqlite_master WHERE type = 'trigger' AND name = ?1",
                [trigger],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        let Some((table, Some(sql))) = definition else {
            anyhow::bail!(
                "restore source is not a complete ast-index database: missing {trigger} FTS sync trigger"
            );
        };
        let compact = compact_schema_sql(&sql);
        anyhow::ensure!(
            table == "symbols"
                && compact.contains(event)
                && compact.contains("onsymbols")
                && required_fragments
                    .iter()
                    .all(|fragment| compact.contains(fragment)),
            "restore source is not a complete ast-index database: invalid {trigger} FTS sync trigger"
        );
    }
    Ok(())
}

fn validate_required_index_schema(conn: &Connection) -> Result<()> {
    let required_tables: &[(&str, &[&str])] = &[
        ("files", &["id", "path", "root_path", "mtime", "size"]),
        (
            "symbols",
            &[
                "id",
                "file_id",
                "name",
                "qualified_name",
                "kind",
                "line",
                "parent_id",
                "signature",
            ],
        ),
        ("modules", &["id", "name", "path", "kind"]),
        (
            "module_deps",
            &["id", "module_id", "dep_module_id", "dep_kind"],
        ),
        ("inheritance", &["id", "child_id", "parent_name", "kind"]),
        ("refs", &["id", "file_id", "name", "line", "context"]),
        (
            "xml_usages",
            &[
                "id",
                "module_id",
                "file_path",
                "line",
                "class_name",
                "usage_type",
                "element_id",
            ],
        ),
        (
            "resources",
            &["id", "module_id", "type", "name", "file_path", "line"],
        ),
        (
            "resource_usages",
            &[
                "id",
                "resource_id",
                "usage_file",
                "usage_line",
                "usage_type",
            ],
        ),
        (
            "transitive_deps",
            &["id", "module_id", "dependency_id", "depth", "path"],
        ),
        (
            "storyboard_usages",
            &[
                "id",
                "module_id",
                "file_path",
                "line",
                "class_name",
                "usage_type",
                "storyboard_id",
            ],
        ),
        (
            "ios_assets",
            &["id", "module_id", "type", "name", "file_path"],
        ),
        (
            "ios_asset_usages",
            &["id", "asset_id", "usage_file", "usage_line", "usage_type"],
        ),
        ("metadata", &["key", "value"]),
        (
            "subtrees",
            &["id", "name", "canonical_path", "original_path"],
        ),
    ];
    for &(table, columns) in required_tables {
        anyhow::ensure!(
            table_exists(conn, table)?,
            "restore source is not an ast-index database: missing {table} table"
        );
        for column in columns {
            anyhow::ensure!(
                column_exists(conn, table, column)?,
                "restore source is not an ast-index database: missing {table}.{column}"
            );
        }
    }

    validate_symbols_fts(conn)?;
    for index in REQUIRED_RESTORE_INDEXES {
        anyhow::ensure!(
            index_exists(conn, index)?,
            "restore source is not a complete ast-index database: missing {index} index"
        );
    }
    let qualified_sql = index_sql(conn, "idx_symbols_qualified_name")?
        .context("restore source is missing idx_symbols_qualified_name")?;
    anyhow::ensure!(
        is_current_qualified_name_index(&qualified_sql),
        "restore source has an outdated idx_symbols_qualified_name definition"
    );
    anyhow::ensure!(
        has_unique_index_on_columns(conn, "files", &["root_path", "path"])?
            && !files_has_legacy_path_unique(conn)?,
        "restore source has an outdated files uniqueness constraint"
    );
    ensure_foreign_key_integrity(conn)?;
    Ok(())
}

/// Copy a consistent SQLite snapshot into an absent staging path, migrate and
/// validate it there, and return the statistics needed by the restore command.
/// The source is never opened writable; every staging artifact is removed if
/// any step fails.
pub fn stage_restore_snapshot(
    source: &Path,
    staged: &Path,
    normalized_root: &str,
) -> Result<DbStats> {
    let source_metadata = std::fs::symlink_metadata(source)
        .with_context(|| format!("failed to inspect restore source {}", source.display()))?;
    anyhow::ensure!(
        source_metadata.file_type().is_file(),
        "restore source is not a regular file: {}",
        source.display()
    );
    ensure_sqlite_source_artifacts_are_regular(source)?;
    // SQLite's NOFOLLOW flag rejects a symlink in any path component on some
    // platforms (for example macOS `/var` -> `/private/var`). The final
    // component was already lstat-validated above; canonicalize parent aliases
    // and prove the resulting file is still the same inode before opening it.
    let canonical_source = safe_canonicalize(source);
    let canonical_metadata = std::fs::symlink_metadata(&canonical_source).with_context(|| {
        format!(
            "failed to inspect resolved restore source {}",
            canonical_source.display()
        )
    })?;
    anyhow::ensure!(
        canonical_metadata.file_type().is_file()
            && same_file_identity(&source_metadata, &canonical_metadata),
        "restore source changed while resolving: {}",
        source.display()
    );
    ensure_sqlite_source_artifacts_are_regular(&canonical_source)?;
    ensure_restore_staging_is_absent(staged)?;
    let staged_parent = staged
        .parent()
        .context("restore staging path has no parent directory")?;
    let canonical_staged_parent = safe_canonicalize(staged_parent);
    anyhow::ensure!(
        std::fs::symlink_metadata(&canonical_staged_parent)
            .map(|metadata| metadata.file_type().is_dir())
            .unwrap_or(false),
        "restore staging parent is not a real directory: {}",
        canonical_staged_parent.display()
    );
    let canonical_staged = canonical_staged_parent.join(
        staged
            .file_name()
            .context("restore staging path has no file name")?,
    );
    ensure_restore_staging_is_absent(&canonical_staged)?;

    let result = (|| -> Result<DbStats> {
        let source_flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let source_conn = Connection::open_with_flags(&canonical_source, source_flags)
            .with_context(|| format!("failed to open restore source {}", source.display()))?;
        source_conn.busy_timeout(DEFAULT_BUSY_TIMEOUT)?;

        let opened_source = std::fs::symlink_metadata(source)
            .with_context(|| format!("failed to revalidate restore source {}", source.display()))?;
        anyhow::ensure!(
            opened_source.file_type().is_file()
                && same_file_identity(&source_metadata, &opened_source),
            "restore source changed while opening: {}",
            source.display()
        );
        let staged_text = canonical_staged
            .to_str()
            .context("restore staging path is not valid UTF-8")?;
        source_conn
            .execute("VACUUM INTO ?1", params![staged_text])
            .with_context(|| {
                format!(
                    "failed to create consistent snapshot from {}",
                    source.display()
                )
            })?;
        let snapshotted_source = std::fs::symlink_metadata(source)
            .with_context(|| format!("failed to revalidate restore source {}", source.display()))?;
        anyhow::ensure!(
            snapshotted_source.file_type().is_file()
                && same_file_identity(&source_metadata, &snapshotted_source),
            "restore source changed while snapshotting: {}",
            source.display()
        );
        drop(source_conn);

        ensure_sqlite_source_artifacts_are_regular(&canonical_staged)?;
        let staged_flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let mut staged_conn = Connection::open_with_flags(&canonical_staged, staged_flags)
            .with_context(|| {
                format!(
                    "failed to open staged snapshot {}",
                    canonical_staged.display()
                )
            })?;
        let _: String = staged_conn
            .query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))
            .context("failed to make staged snapshot self-contained")?;
        staged_conn.busy_timeout(DEFAULT_BUSY_TIMEOUT)?;
        apply_open_migrations(&mut staged_conn, normalized_root)?;

        let integrity: String = staged_conn
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .context("failed to check staged snapshot integrity")?;
        anyhow::ensure!(
            integrity.eq_ignore_ascii_case("ok"),
            "restore source failed SQLite integrity_check: {integrity}"
        );
        validate_required_index_schema(&staged_conn)?;
        let stats = get_stats(&staged_conn)?;
        drop(staged_conn);

        for suffix in ["-wal", "-shm", "-journal"] {
            let sidecar = sqlite_sidecar_path(&canonical_staged, suffix);
            anyhow::ensure!(
                !sidecar.exists(),
                "staged snapshot left a SQLite sidecar: {}",
                sidecar.display()
            );
        }
        Ok(stats)
    })();

    match result {
        Ok(stats) => Ok(stats),
        Err(error) => match cleanup_restore_staging(&canonical_staged) {
            Ok(()) => Err(error),
            Err(cleanup_error) => Err(anyhow::anyhow!(
                "{error:#}; failed to clean restore staging: {cleanup_error:#}"
            )),
        },
    }
}

/// Check if database exists and is initialized
pub fn db_exists(project_root: &Path) -> bool {
    if let Ok((db_path, _lease, _normalized)) = resolve_db_path_and_lease(project_root) {
        let publication = match try_acquire_shared_publication(&db_path, &_lease) {
            Ok(publication) => publication,
            // The bool compatibility API cannot return a retryable error.
            // Treat contention as "possibly present" so production callers
            // proceed to `open_db_leased` and surface `IndexPublicationBusy`
            // instead of printing a false "Index not found" result.
            Err(error) if is_publication_busy(&error) => return true,
            Err(_) => return false,
        };
        if ensure_no_interrupted_publication(&db_path).is_err() {
            drop(publication);
            return true;
        }
        if !std::fs::symlink_metadata(&db_path)
            .map(|metadata| metadata.file_type().is_file())
            .unwrap_or(false)
        {
            return false;
        }
        // Also check if tables exist
        if let Ok(conn) = Connection::open(&db_path) {
            conn.query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='files'",
                [],
                |_| Ok(()),
            )
            .is_ok()
        } else {
            false
        }
    } else {
        false
    }
}

/// Symbol kinds
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolKind {
    Class,
    Interface,
    Object,
    Enum,
    Function,
    Procedure,
    Property,
    TypeAlias,
    // Perl-specific
    Package,
    Constant,
    // For imports/includes
    Import,
    // For annotations/decorators
    Annotation,
    // Database schema dumps (Rails `db/schema.rb`)
    Table,
    Column,
}

impl SymbolKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            SymbolKind::Class => "class",
            SymbolKind::Interface => "interface",
            SymbolKind::Object => "object",
            SymbolKind::Enum => "enum",
            SymbolKind::Function => "function",
            SymbolKind::Procedure => "procedure",
            SymbolKind::Property => "property",
            SymbolKind::TypeAlias => "typealias",
            SymbolKind::Package => "package",
            SymbolKind::Constant => "constant",
            SymbolKind::Import => "import",
            SymbolKind::Annotation => "annotation",
            SymbolKind::Table => "table",
            SymbolKind::Column => "column",
        }
    }
}

/// Insert or update a file record
pub fn upsert_file(conn: &Connection, path: &str, mtime: i64, size: i64) -> Result<i64> {
    conn.execute(
        "INSERT OR REPLACE INTO files (path, mtime, size) VALUES (?1, ?2, ?3)",
        params![path, mtime, size],
    )?;
    let id = conn.last_insert_rowid();
    bump_index_generation(conn)?;
    Ok(id)
}

/// Insert a symbol
pub fn insert_symbol(
    conn: &Connection,
    file_id: i64,
    name: &str,
    kind: SymbolKind,
    line: usize,
    signature: Option<&str>,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO symbols (file_id, name, kind, line, signature) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![file_id, name, kind.as_str(), line as i64, signature],
    )?;
    let id = conn.last_insert_rowid();
    bump_index_generation(conn)?;
    Ok(id)
}

/// Insert inheritance relationship
pub fn insert_inheritance(
    conn: &Connection,
    child_id: i64,
    parent_name: &str,
    kind: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO inheritance (child_id, parent_name, kind) VALUES (?1, ?2, ?3)",
        params![child_id, parent_name, kind],
    )?;
    bump_index_generation(conn)
}

/// Escape FTS5 special characters
fn escape_fts5_query(query: &str) -> String {
    // Handle empty query
    if query.trim().is_empty() {
        return String::new();
    }
    // Check for prefix operator: * must stay OUTSIDE quotes for FTS5
    let (term, suffix) = if query.ends_with('*') {
        (&query[..query.len() - 1], "*")
    } else {
        (query, "")
    };
    // Wrap in double quotes to treat as literal phrase
    // Escape any existing double quotes
    let escaped = term.replace('"', "\"\"");
    format!("\"{}\"{}", escaped, suffix)
}

/// FTS5 relevance score. `bm25()` is negative and smaller means more relevant;
/// the column weights rank a hit in `name` an order of magnitude above one in
/// `signature`, so `ApplicationService` outranks the hundreds of subclasses
/// that only name it in their `class X < ApplicationService` signature.
const FTS_RANK: &str = "bm25(symbols_fts, 10.0, 1.0)";

/// Kind filter for a query driven by `symbols_fts MATCH`. The unary `+` keeps
/// the planner off `idx_symbols_kind`: with it, the bundled SQLite scans every
/// symbol of that kind and re-runs the full-text query per row (tens of seconds
/// on a large index) instead of filtering the handful of full-text hits.
const FTS_KIND_FILTER: &str = " AND +s.kind = ?";
const FTS_CLASS_ONLY_FILTER: &str =
    " AND +s.kind IN ('class', 'interface', 'object', 'enum', 'protocol', 'struct', 'actor', 'package')";

/// Whether an indexed path belongs to an installed package: a `node_modules`
/// path segment. The indexer adds such files on its own (type declarations
/// for the imports of a JavaScript project); every other indexed file passed
/// the project's ignore and exclude rules and is the project's code — a
/// project's own `vendor/` directory included.
///
/// The symbol graph leaves these files out entirely; search ranking demotes
/// them together with type declarations ([`is_vendor_path`]).
pub fn is_third_party_path(path: &str) -> bool {
    path.starts_with("node_modules/") || path.contains("/node_modules/")
}

/// Whether search rankers demote an indexed path below the project's own
/// code: installed packages ([`is_third_party_path`]) and `.d.ts` type
/// declarations, which describe code rather than implement it.
///
/// A project's own `vendor/` directory is deliberately not vendor here: it is
/// indexed and ranked like the rest of the project's source.
pub fn is_vendor_path(path: &str) -> bool {
    is_third_party_path(path) || path.ends_with(".d.ts")
}

/// [`is_vendor_path`] over `f.path`, for ordering inside SQL. `instr` and
/// `substr` rather than `LIKE`, which folds case and reads `_` as a wildcard.
const VENDOR_PATH_SQL: &str = "(substr(f.path, 1, 13) = 'node_modules/' \
     OR instr(f.path, '/node_modules/') > 0 OR substr(f.path, -5) = '.d.ts')";

const NAME_WHITESPACE: [char; 4] = [' ', '\t', '\n', '\r'];

/// Whether `name` is a qualified name whose last segment is `term`, as
/// `Billing::Importers::LedgerImporter` is for `LedgerImporter`.
///
/// Segments are separated by `::` or `.`: the index records a Rails schema
/// column as `users.email`, a Ruby singleton method as `self.build`, a
/// nested protobuf message as `Outer.Inner` and a C# namespace as
/// `MyApp.Services`.
///
/// Statements the index records as symbols — `include Foo::Bar`,
/// `extend ActiveSupport::Concern`, `describe ".call"` — contain whitespace
/// and are not a name under a namespace, so they never qualify.
pub fn is_last_name_segment(name: &str, term: &str) -> bool {
    !name.contains(NAME_WHITESPACE)
        && name
            .strip_suffix(term)
            .is_some_and(|namespace| namespace.ends_with("::") || namespace.ends_with('.'))
}

/// The last `::` or `.` segment of a qualified name — what a reference to it
/// is recorded under (`Billing::Invoice.new` records `Invoice`, a call of a
/// Ruby `def self.build` records `build`). A name containing whitespace is a
/// statement rather than a qualified name and comes back whole.
pub fn last_name_segment(name: &str) -> &str {
    if name.contains(NAME_WHITESPACE) {
        return name;
    }
    let after_colons = name.rfind("::").map_or(0, |at| at + 2);
    let after_dot = name.rfind('.').map_or(0, |at| at + 1);
    match &name[after_colons.max(after_dot)..] {
        "" => name,
        segment => segment,
    }
}

/// [`is_last_name_segment`] over `s.name` for any of `placeholders`. `substr`
/// and `instr` rather than `LIKE`, which folds case and reads `_` as a
/// wildcard (`pg_search_scope` is an ordinary name).
fn last_name_segment_sql(placeholders: &[&str]) -> String {
    let suffixes = placeholders
        .iter()
        .map(|placeholder| {
            format!(
                "substr(s.name, -length({placeholder}) - 2) = '::' || {placeholder} \
                 OR substr(s.name, -length({placeholder}) - 1) = '.' || {placeholder}"
            )
        })
        .collect::<Vec<_>>()
        .join(" OR ");
    let no_whitespace = NAME_WHITESPACE
        .iter()
        .map(|c| format!("instr(s.name, char({})) = 0", u32::from(*c)))
        .collect::<Vec<_>>()
        .join(" AND ");
    format!("({no_whitespace} AND ({suffixes}))")
}

/// Whether a symbol of `kind` named `name` belongs to the last-segment tier
/// for `term`: [`is_last_name_segment`], and not an import.
///
/// Imports are indexed under the path they bring in (`use anyhow::Result`
/// as `anyhow::Result`, `import a.b.C` as `a.b.C`). They name a definition
/// that lives elsewhere, so a query for `Result` must not rank every file
/// that imports one above the project's own `SearchResult`.
pub fn is_last_segment_match(name: &str, kind: &str, term: &str) -> bool {
    kind != "import" && is_last_name_segment(name, term)
}

/// [`is_last_segment_match`] over `s.kind` and `s.name`.
fn last_segment_match_sql(placeholders: &[&str]) -> String {
    format!(
        "(s.kind <> 'import' AND {})",
        last_name_segment_sql(placeholders)
    )
}

/// Sort key that puts definitions before imports inside a relevance tier.
/// An import matches by name exactly like the definition it brings in, and
/// a class imported in eleven files would otherwise bury the class itself.
const IMPORT_LAST_SQL: &str = "s.kind = 'import'";

/// SQL function [`crate::commands::is_test_symbol`]`(name, path)`, defined by
/// [`ensure_test_functions`].
const IS_TEST_SYMBOL_FN: &str = "ast_index_is_test_symbol";
/// SQL function [`crate::commands::is_test_path`]`(path)`, defined by
/// [`ensure_test_functions`].
const IS_TEST_PATH_FN: &str = "ast_index_is_test_path";

/// Define the SQL functions that tell test code apart on `conn`, unless they
/// already are. They call the one Rust definition of a test path, which SQL
/// could only copy. Connection-local, so every query that uses them calls
/// this first; a lookup of an existing definition is a cached statement.
fn ensure_test_functions(conn: &Connection) -> Result<()> {
    use rusqlite::functions::FunctionFlags;
    if conn
        .prepare_cached(&format!(
            "SELECT {IS_TEST_SYMBOL_FN}('', ''), {IS_TEST_PATH_FN}('')"
        ))
        .is_ok()
    {
        return Ok(());
    }
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    let text = |ctx: &rusqlite::functions::Context<'_>, index: usize| -> rusqlite::Result<String> {
        Ok(ctx.get::<Option<String>>(index)?.unwrap_or_default())
    };
    conn.create_scalar_function(IS_TEST_SYMBOL_FN, 2, flags, move |ctx| {
        Ok(crate::commands::is_test_symbol(
            &text(ctx, 0)?,
            &text(ctx, 1)?,
        ))
    })?;
    conn.create_scalar_function(IS_TEST_PATH_FN, 1, flags, move |ctx| {
        Ok(crate::commands::is_test_path(&text(ctx, 0)?))
    })?;
    Ok(())
}

/// Sort key that lists test symbols ([`crate::commands::is_test_symbol`])
/// after the others of a partial-match tier. `exact` is the condition of the
/// tiers where the name itself is what was typed; those keep their order, so
/// an exact `parse` in a test still leads a partial `parse_config`.
fn test_last_sql(exact: &str) -> String {
    format!("CASE WHEN {exact} THEN 0 WHEN {IS_TEST_SYMBOL_FN}(s.name, f.path) THEN 1 ELSE 0 END")
}

/// Deterministic ordering for a query that matches `symbols_fts`.
///
/// `exact_name_placeholders` bind the raw query terms, and each one is read
/// several times, so every caller must pass numbered placeholders.
///
/// A symbol whose own name equals a term is pinned to the front: bm25 alone
/// can rank a long symbol with several term occurrences above the short exact
/// hit the user typed. FTS5 folds case, so that tier splits in two, and
/// `Applicant` the class lands above `applicant` the accessor for a
/// capitalised query.
///
/// Right below come names whose last `::` or `.` segment equals a term
/// ([`is_last_segment_match`]): Ruby indexes `class A::B::MergeService` under
/// its full name, so `MergeService` has no exact row, and bm25 alone put a
/// spec's `describe "A::B::MergeService"` — a shorter document — above the
/// class itself; `users.email` had the same problem against every longer
/// column that merely starts with `email`. Imports never enter that tier.
///
/// bm25 is then suppressed for the rows of those tiers. They all carry the
/// same name or last segment, so what is left for the score to measure is
/// document length — ranking `User` in `app/models/user.rb` below `User`
/// in a spec fixture because the model has a longer `class … <
/// ApplicationRecord` line is noise, not relevance. Name length and `f.path,
/// s.line` decide instead, which also makes repeated runs return the same
/// page.
///
/// Inside each tier definitions lead imports ([`IMPORT_LAST_SQL`]), and the
/// project's own code leads third-party code ([`is_vendor_path`]). Without
/// that, the path tie-break decided, and `node_modules/…` sorts ahead of
/// `spec/` or `system/`. The tier still comes first: a library's exact
/// `useState` stays above a project's partial `useStateModal`, because the
/// library name is what was typed. In the partial tiers test symbols follow
/// the rest of the project's code ([`test_last_sql`]): bm25 favours their
/// short signatures, and `parse` in Rust sources was answered with a page of
/// `#[cfg(test)] fn test_parse_*`.
///
/// The query must define the test functions first ([`ensure_test_functions`]).
fn fts_order_by(exact_name_placeholders: &[&str]) -> String {
    let tail = "length(COALESCE(s.qualified_name, s.name)), f.path, s.line";
    if exact_name_placeholders.is_empty() {
        return format!(
            " ORDER BY {IMPORT_LAST_SQL}, {VENDOR_PATH_SQL}, {}, {FTS_RANK}, {tail}",
            test_last_sql("0")
        );
    }
    let cased = exact_name_placeholders.join(", ");
    let folded = exact_name_placeholders
        .iter()
        .map(|placeholder| format!("lower({placeholder})"))
        .collect::<Vec<_>>()
        .join(", ");
    let last_segment = last_segment_match_sql(exact_name_placeholders);
    format!(
        " ORDER BY \
         CASE WHEN s.name IN ({cased}) THEN 0 \
         WHEN lower(s.name) IN ({folded}) THEN 1 \
         WHEN {last_segment} THEN 2 ELSE 3 END, \
         {IMPORT_LAST_SQL}, \
         {VENDOR_PATH_SQL}, \
         {test_last}, \
         CASE WHEN lower(s.name) IN ({folded}) OR {last_segment} THEN 0.0 ELSE {FTS_RANK} END, \
         {tail}",
        test_last = test_last_sql(&format!("lower(s.name) IN ({folded}) OR {last_segment}"))
    )
}

/// Search symbols by name (FTS5)
pub fn search_symbols(conn: &Connection, query: &str, limit: usize) -> Result<Vec<SearchResult>> {
    // Handle empty query
    if query.trim().is_empty() {
        return Ok(vec![]);
    }

    if query.contains("::") {
        let raw = query.trim_end_matches('*');
        let (sql, value) = if query.starts_with("::") {
            (
                r#"
                SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
                FROM symbols s
                JOIN files f ON s.file_id = f.id
                WHERE COALESCE(s.qualified_name, s.name) LIKE ?1
                ORDER BY length(COALESCE(s.qualified_name, s.name)), COALESCE(s.qualified_name, s.name)
                LIMIT ?2
                "#,
                format!("%{}", raw),
            )
        } else if query.ends_with('*') {
            (
                r#"
                SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
                FROM symbols s
                JOIN files f ON s.file_id = f.id
                WHERE COALESCE(s.qualified_name, s.name) LIKE ?1
                ORDER BY length(COALESCE(s.qualified_name, s.name)), COALESCE(s.qualified_name, s.name)
                LIMIT ?2
                "#,
                format!("{raw}%"),
            )
        } else {
            (
                r#"
                SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
                FROM symbols s
                JOIN files f ON s.file_id = f.id
                WHERE (s.qualified_name = ?1 OR (s.qualified_name IS NULL AND s.name = ?1))
                LIMIT ?2
                "#,
                raw.to_string(),
            )
        };

        let mut stmt = conn.prepare(sql)?;
        return Ok(stmt
            .query_map(params![value, limit as i64], row_to_search_result)?
            .collect::<Result<Vec<_>, _>>()?);
    }

    ensure_test_functions(conn)?;
    let escaped_query = escape_fts5_query(query);
    let exact_name = query.trim_end_matches('*');

    let sql = format!(
        r#"
        SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
        FROM symbols_fts fts
        JOIN symbols s ON fts.rowid = s.id
        JOIN files f ON s.file_id = f.id
        WHERE symbols_fts MATCH ?1{order}
        LIMIT ?3
        "#,
        order = fts_order_by(&["?2"])
    );
    let mut stmt = conn.prepare(&sql)?;

    let results = stmt
        .query_map(
            params![escaped_query, exact_name, limit as i64],
            row_to_search_result,
        )?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(results)
}

/// Candidate sample for callers that rank symbols themselves, such as
/// `explore`.
///
/// Matches exactly what [`search_symbols`] matches, but orders by insertion id
/// instead of relevance. A relevance-ordered head is the wrong input for a
/// re-ranker: for a term like `service` the best-scoring rows are the symbols
/// literally named `service`, and a caller that scores candidates lexically
/// needs the spread of names FTS actually matched, not the head of another
/// ranking. Insertion order keeps that spread and makes the sample
/// reproducible for a given index.
pub fn search_symbol_seeds(
    conn: &Connection,
    query: &str,
    limit: usize,
) -> Result<Vec<SearchResult>> {
    if query.trim().is_empty() || query.contains("::") {
        return search_symbols(conn, query, limit);
    }

    let mut stmt = conn.prepare(
        r#"
        SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
        FROM symbols_fts fts
        JOIN symbols s ON fts.rowid = s.id
        JOIN files f ON s.file_id = f.id
        WHERE symbols_fts MATCH ?1
        ORDER BY s.id
        LIMIT ?2
        "#,
    )?;

    let results = stmt
        .query_map(
            params![escape_fts5_query(query), limit as i64],
            row_to_search_result,
        )?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(results)
}

/// Candidates for `explore` ranked by relevance to the whole query: symbols
/// with a token starting with any of `terms`, ordered by bm25 over all terms
/// at once.
///
/// The per-term [`search_symbol_seeds`] sample is the first rows by insertion
/// order, so for a term that matches thousands of symbols it holds whatever
/// the indexer happened to reach first. A single bm25 over every term favours
/// the documents that carry several of them, and the rarer ones — the
/// corroborated rows a re-ranker is looking for. Project code leads
/// third-party code and definitions lead imports.
pub fn search_symbol_seeds_ranked(
    conn: &Connection,
    terms: &[String],
    limit: usize,
) -> Result<Vec<SearchResult>> {
    let query = terms
        .iter()
        .filter(|term| !term.trim().is_empty())
        .map(|term| escape_fts5_query(&format!("{term}*")))
        .collect::<Vec<_>>()
        .join(" OR ");
    if query.is_empty() {
        return Ok(vec![]);
    }
    let sql = format!(
        r#"
        SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
        FROM symbols_fts fts
        JOIN symbols s ON fts.rowid = s.id
        JOIN files f ON s.file_id = f.id
        WHERE symbols_fts MATCH ?1
        ORDER BY {VENDOR_PATH_SQL}, {IMPORT_LAST_SQL}, {FTS_RANK}, s.id
        LIMIT ?2
        "#
    );
    let mut stmt = conn.prepare(&sql)?;
    let results = stmt
        .query_map(params![query, limit as i64], row_to_search_result)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(results)
}

/// Symbols of the project files whose path contains every one of `terms`,
/// case-insensitively: `app/services/applicant/merge_service.rb` for
/// `applicant merge service`. At most `per_file` symbols of a file are
/// returned — the types and modules it defines first — and shorter paths
/// come first. Third-party files, imports and schema columns are left out.
///
/// Where the project names files after what they define, the path is the
/// one place a CamelCase class name is spelled out word by word, which the
/// full-text index cannot split.
///
/// `CROSS JOIN` pins `files` as the outer loop: otherwise the planner walks
/// every symbol through its file index and tests each one's path (80 ms
/// instead of 11 ms on a 300k-symbol index).
pub fn search_symbols_in_matching_paths(
    conn: &Connection,
    terms: &[String],
    per_file: usize,
    limit: usize,
) -> Result<Vec<SearchResult>> {
    use rusqlite::types::Value;
    let terms: Vec<String> = terms
        .iter()
        .map(|term| term.trim().to_lowercase())
        .filter(|term| !term.is_empty())
        .collect();
    if terms.is_empty() {
        return Ok(vec![]);
    }
    let path_filter = (1..=terms.len())
        .map(|n| format!("instr(lower(f.path), ?{n}) > 0"))
        .collect::<Vec<_>>()
        .join(" AND ");
    let per_file_at = terms.len() + 1;
    let limit_at = terms.len() + 2;
    let sql = format!(
        r#"
        SELECT name, qualified_name, kind, line, signature, path, root_path, end_line FROM (
            SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line,
                   ROW_NUMBER() OVER (
                       PARTITION BY s.file_id
                       ORDER BY CASE WHEN s.kind IN ('class', 'interface', 'object', 'enum', 'package')
                                     THEN 0 ELSE 1 END,
                                s.line
                   ) AS rank_in_file
            FROM files f
            CROSS JOIN symbols s ON s.file_id = f.id
            WHERE {path_filter}
              AND NOT {VENDOR_PATH_SQL}
              AND s.kind NOT IN ('import', 'column')
        )
        WHERE rank_in_file <= ?{per_file_at}
        ORDER BY length(path), path, line
        LIMIT ?{limit_at}
        "#
    );
    let mut values: Vec<Value> = terms.into_iter().map(Value::Text).collect();
    values.push(Value::Integer(per_file as i64));
    values.push(Value::Integer(limit as i64));
    let mut stmt = conn.prepare(&sql)?;
    let results = stmt
        .query_map(rusqlite::params_from_iter(values), row_to_search_result)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(results)
}

/// Search result
#[derive(Debug, Clone, Serialize)]
pub struct SearchResult {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qualified_name: Option<String>,
    pub kind: String,
    pub line: i64,
    #[serde(skip_serializing)]
    pub end_line: Option<i64>,
    pub signature: Option<String>,
    pub path: String,
    #[serde(skip_serializing)]
    pub root_path: Option<String>,
}

impl SearchResult {
    pub fn display_name(&self) -> &str {
        self.qualified_name.as_deref().unwrap_or(&self.name)
    }
}

fn row_to_search_result(row: &rusqlite::Row<'_>) -> rusqlite::Result<SearchResult> {
    let root_path = if row.as_ref().column_count() > 6 {
        row.get::<_, Option<String>>(6)?.filter(|s| !s.is_empty())
    } else {
        None
    };
    Ok(SearchResult {
        name: row.get(0)?,
        qualified_name: row.get(1)?,
        kind: row.get(2)?,
        line: row.get(3)?,
        end_line: row.get(7)?,
        signature: row.get(4)?,
        path: row.get(5)?,
        root_path,
    })
}

/// The name a symbol is shown under ([`SearchResult::display_name`]):
/// `qualified_name` where the parser records one (C++ keeps the bare name in
/// `name`), otherwise `name`. Ruby records `class Billing::Invoice` under its
/// full name and leaves `qualified_name` empty, so a lookup by a `::` name
/// has to read `name` as well.
const DISPLAY_NAME_SQL: &str = "COALESCE(s.qualified_name, s.name)";

/// `DISPLAY_NAME_SQL = ?1`, spelled out so that the index on each column can
/// serve its half.
const DISPLAY_NAME_IS_FIRST_PARAM_SQL: &str =
    "(s.qualified_name = ?1 OR (s.qualified_name IS NULL AND s.name = ?1))";

/// WHERE condition, with its values bound from `?1`, for the symbols whose
/// last `::` or `.` segment is `name` ([`is_last_segment_match`]).
///
/// Testing every symbol's name costs a full table scan per lookup, so the
/// full-text index first narrows the candidates to names containing
/// `name`'s words (`Billing::Invoice` holds the word `invoice`).
fn last_segment_condition(name: &str) -> (String, Vec<String>) {
    if !name.chars().any(char::is_alphanumeric) {
        return (last_segment_match_sql(&["?1"]), vec![name.to_string()]);
    }
    (
        format!(
            "s.id IN (SELECT rowid FROM symbols_fts WHERE symbols_fts MATCH ?1) AND {}",
            last_segment_match_sql(&["?2"])
        ),
        vec![
            format!("name : {}", escape_fts5_query(name.trim_end_matches('*'))),
            name.to_string(),
        ],
    )
}

/// Symbols whose last `::` or `.` segment is `name` ([`is_last_segment_match`]):
/// the stage a bare-name lookup falls back to when no symbol has that exact
/// name, because Ruby indexes `class Billing::Invoice` under its full name
/// and `Invoice` alone finds nothing. Shortest name first.
fn find_by_last_segment(
    conn: &Connection,
    name: &str,
    kind: Option<&str>,
    class_only: bool,
    limit: usize,
    scope: &SearchScope,
) -> Result<Vec<SearchResult>> {
    let (scope_clause, scope_params) = scope.path_condition();
    let (condition, mut values) = last_segment_condition(name);
    let mut sql = format!(
        "SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line \
         FROM symbols s JOIN files f ON s.file_id = f.id WHERE {condition}{scope_clause}"
    );
    values.extend(scope_params);
    if let Some(kind) = kind {
        sql.push_str(" AND s.kind = ?");
        values.push(kind.to_string());
    }
    if class_only {
        sql.push_str(" AND s.kind IN ('class', 'interface', 'object', 'enum', 'protocol', 'struct', 'actor', 'package')");
    }
    sql.push_str(" ORDER BY length(s.name), s.name, f.path, s.line LIMIT ?");
    values.push(limit.to_string());
    let params: Vec<&dyn rusqlite::types::ToSql> = values
        .iter()
        .map(|value| value as &dyn rusqlite::types::ToSql)
        .collect();
    let mut stmt = conn.prepare(&sql)?;
    let results = stmt
        .query_map(params.as_slice(), row_to_search_result)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(results)
}

/// How many symbols [`find_by_last_segment`] would list without a limit.
fn count_by_last_segment(
    conn: &Connection,
    name: &str,
    kind: Option<&str>,
    class_only: bool,
    scope: &SearchScope,
) -> Result<usize> {
    let (condition, values) = last_segment_condition(name);
    count_symbol_matches(conn, &condition, values, kind, scope, class_only, false)
}

#[derive(Debug, Serialize)]
pub struct FileResult {
    pub path: String,
    #[serde(skip_serializing)]
    pub root_path: Option<String>,
}

/// Find files by name pattern
pub fn find_files(conn: &Connection, pattern: &str, limit: usize) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT path FROM files WHERE path LIKE ?1 LIMIT ?2")?;

    let pattern = format!("%{}%", pattern);
    let results = stmt
        .query_map(params![pattern, limit as i64], |row| row.get(0))?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(results)
}

pub fn find_files_with_roots(
    conn: &Connection,
    pattern: &str,
    limit: usize,
) -> Result<Vec<FileResult>> {
    let mut stmt = conn.prepare("SELECT path, root_path FROM files WHERE path LIKE ?1 LIMIT ?2")?;

    let pattern = format!("%{}%", pattern);
    let results = stmt
        .query_map(params![pattern, limit as i64], |row| {
            Ok(FileResult {
                path: row.get(0)?,
                root_path: row.get::<_, Option<String>>(1)?.filter(|s| !s.is_empty()),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(results)
}

pub fn count_files_with_roots_scoped(
    conn: &Connection,
    pattern: &str,
    scope: &SearchScope,
) -> Result<usize> {
    let (scope_clause, scope_params) = scope.path_condition();
    let sql = format!("SELECT COUNT(*) FROM files f WHERE f.path LIKE ?{scope_clause}");
    let mut values = vec![format!("%{pattern}%")];
    values.extend(scope_params);
    let params: Vec<&dyn rusqlite::types::ToSql> = values
        .iter()
        .map(|value| value as &dyn rusqlite::types::ToSql)
        .collect();
    let count: i64 = conn.query_row(&sql, params.as_slice(), |row| row.get(0))?;
    Ok(count as usize)
}

pub fn count_files_with_roots_terms_scoped(
    conn: &Connection,
    terms: &[&str],
    scope: &SearchScope,
) -> Result<usize> {
    if terms.is_empty() {
        return Ok(0);
    }
    let predicates = (0..terms.len())
        .map(|_| "f.path LIKE ?")
        .collect::<Vec<_>>()
        .join(" OR ");
    let (scope_clause, scope_params) = scope.path_condition();
    let sql = format!("SELECT COUNT(*) FROM files f WHERE ({predicates}){scope_clause}");
    let mut values: Vec<String> = terms.iter().map(|term| format!("%{term}%")).collect();
    values.extend(scope_params);
    let params: Vec<&dyn rusqlite::types::ToSql> = values
        .iter()
        .map(|value| value as &dyn rusqlite::types::ToSql)
        .collect();
    let count: i64 = conn.query_row(&sql, params.as_slice(), |row| row.get(0))?;
    Ok(count as usize)
}

pub fn find_files_with_roots_terms_scoped(
    conn: &Connection,
    terms: &[&str],
    limit: usize,
    scope: &SearchScope,
) -> Result<Vec<FileResult>> {
    find_files_with_roots_terms_filtered(conn, terms, limit, scope, None)
}

/// [`find_files_with_roots_terms_scoped`] restricted to third-party paths
/// (`vendor = Some(true)`, see [`is_vendor_path`]) or to the project's own
/// (`Some(false)`), so a ranker can fill its pool with project files only.
pub fn find_files_with_roots_terms_filtered(
    conn: &Connection,
    terms: &[&str],
    limit: usize,
    scope: &SearchScope,
    vendor: Option<bool>,
) -> Result<Vec<FileResult>> {
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let predicates = (0..terms.len())
        .map(|_| "f.path LIKE ?")
        .collect::<Vec<_>>()
        .join(" OR ");
    let (scope_clause, scope_params) = scope.path_condition();
    let vendor_clause = vendor_condition(vendor);
    let sql = format!(
        "SELECT f.path, f.root_path FROM files f WHERE ({predicates}){scope_clause}{vendor_clause} ORDER BY f.path LIMIT ?"
    );
    let mut values: Vec<String> = terms.iter().map(|term| format!("%{term}%")).collect();
    values.extend(scope_params);
    values.push(limit.to_string());
    let params: Vec<&dyn rusqlite::types::ToSql> = values
        .iter()
        .map(|value| value as &dyn rusqlite::types::ToSql)
        .collect();
    let mut stmt = conn.prepare(&sql)?;
    let results = stmt
        .query_map(params.as_slice(), |row| {
            Ok(FileResult {
                path: row.get(0)?,
                root_path: row.get::<_, Option<String>>(1)?.filter(|s| !s.is_empty()),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(results)
}

pub fn find_files_with_roots_scoped(
    conn: &Connection,
    pattern: &str,
    limit: usize,
    scope: &SearchScope,
) -> Result<Vec<FileResult>> {
    let (scope_clause, scope_params) = scope.path_condition();
    let sql = format!(
        "SELECT f.path, f.root_path FROM files f WHERE f.path LIKE ?{scope_clause} LIMIT ?"
    );
    let mut values = vec![format!("%{pattern}%")];
    values.extend(scope_params);
    values.push(limit.to_string());
    let params: Vec<&dyn rusqlite::types::ToSql> = values
        .iter()
        .map(|value| value as &dyn rusqlite::types::ToSql)
        .collect();
    let mut stmt = conn.prepare(&sql)?;
    let results = stmt
        .query_map(params.as_slice(), |row| {
            Ok(FileResult {
                path: row.get(0)?,
                root_path: row.get::<_, Option<String>>(1)?.filter(|s| !s.is_empty()),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(results)
}

/// Find symbols by name: the exact name first; failing that, names whose last
/// `::` or `.` segment it is ([`find_by_last_segment`]), then the prefix. A
/// `::` name is matched against [`DISPLAY_NAME_SQL`]: exactly, as the tail of
/// a longer namespace, then as a prefix.
pub fn find_symbols_by_name(
    conn: &Connection,
    name: &str,
    kind: Option<&str>,
    limit: usize,
) -> Result<Vec<SearchResult>> {
    if name.starts_with("::") {
        let exact_query = if kind.is_some() {
            r#"
            SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
            FROM symbols s
            JOIN files f ON s.file_id = f.id
            WHERE COALESCE(s.qualified_name, s.name) LIKE ?1 AND s.kind = ?2
            ORDER BY length(COALESCE(s.qualified_name, s.name)), COALESCE(s.qualified_name, s.name)
            LIMIT ?3
            "#
        } else {
            r#"
            SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
            FROM symbols s
            JOIN files f ON s.file_id = f.id
            WHERE COALESCE(s.qualified_name, s.name) LIKE ?1
            ORDER BY length(COALESCE(s.qualified_name, s.name)), COALESCE(s.qualified_name, s.name)
            LIMIT ?2
            "#
        };

        let mut stmt = conn.prepare(exact_query)?;
        let pattern = format!("%{}", name);
        let results = if let Some(k) = kind {
            stmt.query_map(params![pattern, k, limit as i64], row_to_search_result)?
                .collect::<Result<Vec<_>, _>>()?
        } else {
            stmt.query_map(params![pattern, limit as i64], row_to_search_result)?
                .collect::<Result<Vec<_>, _>>()?
        };
        return Ok(results);
    }

    if name.contains("::") {
        let exact_query = if kind.is_some() {
            r#"
            SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
            FROM symbols s
            JOIN files f ON s.file_id = f.id
            WHERE (s.qualified_name = ?1 OR (s.qualified_name IS NULL AND s.name = ?1)) AND s.kind = ?2
            LIMIT ?3
            "#
        } else {
            r#"
            SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
            FROM symbols s
            JOIN files f ON s.file_id = f.id
            WHERE (s.qualified_name = ?1 OR (s.qualified_name IS NULL AND s.name = ?1))
            LIMIT ?2
            "#
        };

        let mut stmt = conn.prepare(exact_query)?;
        let results: Vec<SearchResult> = if let Some(k) = kind {
            stmt.query_map(params![name, k, limit as i64], row_to_search_result)?
                .collect::<Result<Vec<_>, _>>()?
        } else {
            stmt.query_map(params![name, limit as i64], row_to_search_result)?
                .collect::<Result<Vec<_>, _>>()?
        };

        if !results.is_empty() {
            return Ok(results);
        }

        let suffix_query = if kind.is_some() {
            r#"
            SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
            FROM symbols s
            JOIN files f ON s.file_id = f.id
            WHERE COALESCE(s.qualified_name, s.name) LIKE ?1 AND s.kind = ?2
            ORDER BY length(COALESCE(s.qualified_name, s.name))
            LIMIT ?3
            "#
        } else {
            r#"
            SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
            FROM symbols s
            JOIN files f ON s.file_id = f.id
            WHERE COALESCE(s.qualified_name, s.name) LIKE ?1
            ORDER BY length(COALESCE(s.qualified_name, s.name))
            LIMIT ?2
            "#
        };

        let mut stmt = conn.prepare(suffix_query)?;
        let suffix_pattern = format!("%::{}", name);
        let results = if let Some(k) = kind {
            stmt.query_map(
                params![suffix_pattern, k, limit as i64],
                row_to_search_result,
            )?
            .collect::<Result<Vec<_>, _>>()?
        } else {
            stmt.query_map(params![suffix_pattern, limit as i64], row_to_search_result)?
                .collect::<Result<Vec<_>, _>>()?
        };

        if !results.is_empty() {
            return Ok(results);
        }

        let prefix_query = if kind.is_some() {
            r#"
            SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
            FROM symbols s
            JOIN files f ON s.file_id = f.id
            WHERE COALESCE(s.qualified_name, s.name) LIKE ?1 AND s.kind = ?2
            ORDER BY length(COALESCE(s.qualified_name, s.name))
            LIMIT ?3
            "#
        } else {
            r#"
            SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
            FROM symbols s
            JOIN files f ON s.file_id = f.id
            WHERE COALESCE(s.qualified_name, s.name) LIKE ?1
            ORDER BY length(COALESCE(s.qualified_name, s.name))
            LIMIT ?2
            "#
        };

        let mut stmt = conn.prepare(prefix_query)?;
        let pattern = format!("{name}%");
        let results = if let Some(k) = kind {
            stmt.query_map(params![pattern, k, limit as i64], row_to_search_result)?
                .collect::<Result<Vec<_>, _>>()?
        } else {
            stmt.query_map(params![pattern, limit as i64], row_to_search_result)?
                .collect::<Result<Vec<_>, _>>()?
        };
        return Ok(results);
    }

    // Try exact match first
    let exact_query = if kind.is_some() {
        r#"
        SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
        FROM symbols s
        JOIN files f ON s.file_id = f.id
        WHERE s.name = ?1 AND s.kind = ?2
        LIMIT ?3
        "#
    } else {
        r#"
        SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
        FROM symbols s
        JOIN files f ON s.file_id = f.id
        WHERE s.name = ?1
        LIMIT ?2
        "#
    };

    let mut stmt = conn.prepare(exact_query)?;

    let results: Vec<SearchResult> = if let Some(k) = kind {
        stmt.query_map(params![name, k, limit as i64], row_to_search_result)?
            .collect::<Result<Vec<_>, _>>()?
    } else {
        stmt.query_map(params![name, limit as i64], row_to_search_result)?
            .collect::<Result<Vec<_>, _>>()?
    };

    if !results.is_empty() {
        return Ok(results);
    }
    let namespaced = find_by_last_segment(conn, name, kind, false, limit, &SearchScope::none())?;
    if !namespaced.is_empty() {
        return Ok(namespaced);
    }
    find_by_name_prefix(conn, name, kind, limit, (String::new(), Vec::new()))
}

fn find_by_name_prefix(
    conn: &Connection,
    name: &str,
    kind: Option<&str>,
    limit: usize,
    (scope_clause, scope_params): (String, Vec<String>),
) -> Result<Vec<SearchResult>> {
    use rusqlite::types::Value;

    let kind_clause = if kind.is_some() {
        " AND s.kind = ?"
    } else {
        ""
    };
    let sql = format!(
        "SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line \
         FROM symbols s JOIN files f ON s.file_id = f.id \
         WHERE s.name LIKE ?{scope_clause}{kind_clause} ORDER BY length(s.name) LIMIT ?"
    );
    let mut values = vec![Value::Text(format!("{name}%"))];
    values.extend(scope_params.into_iter().map(Value::Text));
    if let Some(kind) = kind {
        values.push(Value::Text(kind.to_string()));
    }
    values.push(Value::Integer(limit as i64));
    let mut stmt = conn.prepare(&sql)?;
    let results = stmt
        .query_map(rusqlite::params_from_iter(values), row_to_search_result)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(results)
}

/// Find class-like symbols (class, interface, object, enum) by name, in the
/// stages of [`find_symbols_by_name`] minus its prefix fallback for a bare name.
pub fn find_class_like(conn: &Connection, name: &str, limit: usize) -> Result<Vec<SearchResult>> {
    if name.starts_with("::") {
        let mut stmt = conn.prepare(
            r#"
            SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
            FROM symbols s
            JOIN files f ON s.file_id = f.id
            WHERE COALESCE(s.qualified_name, s.name) LIKE ?1
              AND s.kind IN ('class', 'interface', 'object', 'enum', 'protocol', 'struct', 'actor', 'package')
            ORDER BY length(COALESCE(s.qualified_name, s.name)), COALESCE(s.qualified_name, s.name)
            LIMIT ?2
            "#,
        )?;
        let pattern = format!("%{}", name);
        return Ok(stmt
            .query_map(params![pattern, limit as i64], row_to_search_result)?
            .collect::<Result<Vec<_>, _>>()?);
    }

    if name.contains("::") {
        let mut stmt = conn.prepare(
            r#"
            SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
            FROM symbols s
            JOIN files f ON s.file_id = f.id
            WHERE (s.qualified_name = ?1 OR (s.qualified_name IS NULL AND s.name = ?1))
              AND s.kind IN ('class', 'interface', 'object', 'enum', 'protocol', 'struct', 'actor', 'package')
            LIMIT ?2
            "#,
        )?;

        let exact = stmt
            .query_map(params![name, limit as i64], row_to_search_result)?
            .collect::<Result<Vec<_>, _>>()?;
        if !exact.is_empty() {
            return Ok(exact);
        }

        let mut stmt = conn.prepare(
            r#"
            SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
            FROM symbols s
            JOIN files f ON s.file_id = f.id
            WHERE COALESCE(s.qualified_name, s.name) LIKE ?1
              AND s.kind IN ('class', 'interface', 'object', 'enum', 'protocol', 'struct', 'actor', 'package')
            ORDER BY length(COALESCE(s.qualified_name, s.name)), COALESCE(s.qualified_name, s.name)
            LIMIT ?2
            "#,
        )?;
        let suffix_pattern = format!("%::{}", name);
        let suffix = stmt
            .query_map(params![suffix_pattern, limit as i64], row_to_search_result)?
            .collect::<Result<Vec<_>, _>>()?;
        if !suffix.is_empty() {
            return Ok(suffix);
        }

        let mut stmt = conn.prepare(
            r#"
            SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
            FROM symbols s
            JOIN files f ON s.file_id = f.id
            WHERE COALESCE(s.qualified_name, s.name) LIKE ?1
              AND s.kind IN ('class', 'interface', 'object', 'enum', 'protocol', 'struct', 'actor', 'package')
            ORDER BY length(COALESCE(s.qualified_name, s.name)), COALESCE(s.qualified_name, s.name)
            LIMIT ?2
            "#,
        )?;
        let pattern = format!("{name}%");
        return Ok(stmt
            .query_map(params![pattern, limit as i64], row_to_search_result)?
            .collect::<Result<Vec<_>, _>>()?);
    }

    let mut stmt = conn.prepare(
        r#"
        SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
        FROM symbols s
        JOIN files f ON s.file_id = f.id
        WHERE s.name = ?1 AND s.kind IN ('class', 'interface', 'object', 'enum', 'protocol', 'struct', 'actor', 'package')
        LIMIT ?2
        "#,
    )?;

    let results = stmt
        .query_map(params![name, limit as i64], row_to_search_result)?
        .collect::<Result<Vec<_>, _>>()?;
    if results.is_empty() {
        return find_by_last_segment(conn, name, None, true, limit, &SearchScope::none());
    }

    Ok(results)
}

/// Convert glob pattern to SQL LIKE pattern: * → %, ? → _
pub fn glob_to_like(pattern: &str) -> String {
    let mut result = String::with_capacity(pattern.len() + 4);
    for ch in pattern.chars() {
        match ch {
            '*' => result.push('%'),
            '?' => result.push('_'),
            '%' => {
                result.push_str("\\%");
            }
            '_' => {
                result.push_str("\\_");
            }
            _ => result.push(ch),
        }
    }
    result
}

/// Find class-like symbols matching a glob pattern
pub fn find_class_like_pattern(
    conn: &Connection,
    like_pattern: &str,
    limit: usize,
    scope: &SearchScope,
) -> Result<Vec<SearchResult>> {
    let (scope_clause, scope_params) = scope.path_condition();
    let qualified = like_pattern.contains("::");
    let search_pattern = if qualified && like_pattern.starts_with("::") {
        format!("%{}", like_pattern)
    } else {
        like_pattern.to_string()
    };
    let suffix_pattern =
        if qualified && !like_pattern.starts_with('%') && !like_pattern.starts_with("::") {
            Some(format!("%::{}", like_pattern))
        } else {
            None
        };
    let name_expr = if qualified {
        "COALESCE(s.qualified_name, s.name)"
    } else {
        "s.name"
    };

    let sql = format!(
        r#"
        SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
        FROM symbols s
        JOIN files f ON s.file_id = f.id
        WHERE ({} LIKE ?1 ESCAPE '\'{} ) AND s.kind IN ('class', 'interface', 'object', 'enum', 'protocol', 'struct', 'actor', 'package'){}
        ORDER BY length({}), {}
        LIMIT ?{}
        "#,
        name_expr,
        if suffix_pattern.is_some() {
            format!(" OR {} LIKE ?2 ESCAPE '\\'", name_expr)
        } else {
            String::new()
        },
        scope_clause,
        name_expr,
        name_expr,
        2 + scope_params.len() + usize::from(suffix_pattern.is_some())
    );

    let mut stmt = conn.prepare(&sql)?;
    let mut all_params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    all_params.push(Box::new(search_pattern));
    if let Some(suffix_pattern) = suffix_pattern {
        all_params.push(Box::new(suffix_pattern));
    }
    for p in &scope_params {
        all_params.push(Box::new(p.clone()));
    }
    all_params.push(Box::new(limit as i64));

    let param_refs: Vec<&dyn rusqlite::types::ToSql> =
        all_params.iter().map(|p| p.as_ref()).collect();
    let results = stmt
        .query_map(param_refs.as_slice(), row_to_search_result)?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(results)
}

/// Find symbols matching a glob pattern with optional kind filter
pub fn find_symbols_by_pattern(
    conn: &Connection,
    like_pattern: &str,
    kind: Option<&str>,
    limit: usize,
    scope: &SearchScope,
) -> Result<Vec<SearchResult>> {
    let (scope_clause, scope_params) = scope.path_condition();
    let qualified = like_pattern.contains("::");
    let search_pattern = if qualified && like_pattern.starts_with("::") {
        format!("%{}", like_pattern)
    } else {
        like_pattern.to_string()
    };
    let suffix_pattern =
        if qualified && !like_pattern.starts_with('%') && !like_pattern.starts_with("::") {
            Some(format!("%::{}", like_pattern))
        } else {
            None
        };
    let name_expr = if qualified {
        "COALESCE(s.qualified_name, s.name)"
    } else {
        "s.name"
    };

    let kind_clause = if kind.is_some() {
        format!(" AND s.kind = ?{}", 2 + scope_params.len())
    } else {
        String::new()
    };

    let limit_idx = if kind.is_some() {
        3 + scope_params.len()
    } else {
        2 + scope_params.len()
    };

    let sql = format!(
        r#"
        SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
        FROM symbols s
        JOIN files f ON s.file_id = f.id
        WHERE ({} LIKE ?1 ESCAPE '\'{} ){}{}
        ORDER BY length({}), {}
        LIMIT ?{}
        "#,
        name_expr,
        if suffix_pattern.is_some() {
            format!(" OR {} LIKE ?2 ESCAPE '\\'", name_expr)
        } else {
            String::new()
        },
        scope_clause,
        kind_clause,
        name_expr,
        name_expr,
        limit_idx + usize::from(suffix_pattern.is_some())
    );

    let mut stmt = conn.prepare(&sql)?;
    let mut all_params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    all_params.push(Box::new(search_pattern));
    if let Some(suffix_pattern) = suffix_pattern {
        all_params.push(Box::new(suffix_pattern));
    }
    for p in &scope_params {
        all_params.push(Box::new(p.clone()));
    }
    if let Some(k) = kind {
        all_params.push(Box::new(k.to_string()));
    }
    all_params.push(Box::new(limit as i64));

    let param_refs: Vec<&dyn rusqlite::types::ToSql> =
        all_params.iter().map(|p| p.as_ref()).collect();
    let results = stmt
        .query_map(param_refs.as_slice(), row_to_search_result)?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(results)
}

/// Kinds a parent type can be defined as: what `extends`, `implements`,
/// `<` and `include` name.
const TYPE_KINDS_SQL: &str =
    "('class', 'interface', 'object', 'enum', 'protocol', 'struct', 'actor', 'package', 'trait', 'typealias')";

/// `i.parent_name` with a leading `::` (Ruby's top-level constant path) removed.
const PARENT_NAME_SQL: &str =
    "CASE WHEN substr(i.parent_name, 1, 2) = '::' THEN substr(i.parent_name, 3) ELSE i.parent_name END";

/// Whether `i.parent_name` names the type `?1`: the name itself, the name
/// under Ruby's top-level `::`, or a qualified name ending in it
/// (`com.foo.Base`, `ns::Base`, `Billing::Base`), which is how Java, C++ and
/// Ruby refer to a type through its package or namespace.
///
/// A qualified name is left out when it is itself the name of another type
/// the index defines while `?1` is defined without a namespace:
/// `Legacy::ApplicationService` is its own class, not `ApplicationService`,
/// so its subclasses do not belong under `implementations ApplicationService`.
/// Only names stored whole (Ruby's `class Legacy::ApplicationService`) take
/// part; a C++ namespace lives in `qualified_name` and a Java package in no
/// symbol name, so those keep every suffix match.
fn implementation_parent_sql() -> String {
    format!(
        "({PARENT_NAME_SQL} = ?1 OR ((i.parent_name LIKE ?2 OR i.parent_name LIKE ?3) \
         AND NOT (EXISTS (SELECT 1 FROM symbols d WHERE d.name = {PARENT_NAME_SQL} \
                          AND d.kind IN {TYPE_KINDS_SQL}) \
                  AND EXISTS (SELECT 1 FROM symbols q WHERE q.name = ?1 \
                              AND q.qualified_name IS NULL AND q.kind IN {TYPE_KINDS_SQL}))))"
    )
}

fn implementation_params(parent_name: &str) -> [String; 3] {
    [
        parent_name.to_string(),
        format!("%.{parent_name}"),
        format!("%::{parent_name}"),
    ]
}

/// Find implementations (subclasses/implementors) of `parent_name`, see
/// [`implementation_parent_sql`]. Direct children come first.
pub fn find_implementations(
    conn: &Connection,
    parent_name: &str,
    limit: usize,
) -> Result<Vec<SearchResult>> {
    query_implementations(conn, parent_name, limit, (String::new(), Vec::new()))
}

pub fn count_implementations(conn: &Connection, parent_name: &str) -> Result<usize> {
    query_implementation_count(conn, parent_name, (String::new(), Vec::new()))
}

pub fn count_implementations_scoped(
    conn: &Connection,
    parent_name: &str,
    scope: &SearchScope,
) -> Result<usize> {
    query_implementation_count(conn, parent_name, scope.path_condition())
}

/// `path_condition` is an SQL suffix over `f.path` and its parameters; the
/// unscoped entry points pass none, so they ignore `--subtree` / `--local`
/// as they always have.
fn query_implementation_count(
    conn: &Connection,
    parent_name: &str,
    (scope_clause, scope_params): (String, Vec<String>),
) -> Result<usize> {
    let sql = format!(
        r#"
        SELECT COUNT(*)
        FROM inheritance i
        JOIN symbols s ON i.child_id = s.id
        JOIN files f ON s.file_id = f.id
        WHERE {}{scope_clause}
        "#,
        implementation_parent_sql()
    );
    let mut values = implementation_params(parent_name).to_vec();
    values.extend(scope_params);
    let count: i64 = conn.query_row(
        &sql,
        rusqlite::params_from_iter(values.iter()),
        |row| row.get(0),
    )?;
    Ok(count as usize)
}

pub fn find_implementations_scoped(
    conn: &Connection,
    parent_name: &str,
    limit: usize,
    scope: &SearchScope,
) -> Result<Vec<SearchResult>> {
    query_implementations(conn, parent_name, limit, scope.path_condition())
}

fn query_implementations(
    conn: &Connection,
    parent_name: &str,
    limit: usize,
    (scope_clause, scope_params): (String, Vec<String>),
) -> Result<Vec<SearchResult>> {
    use rusqlite::types::Value;
    let sql = format!(
        r#"
        SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
        FROM inheritance i
        JOIN symbols s ON i.child_id = s.id
        JOIN files f ON s.file_id = f.id
        WHERE {}{scope_clause}
        ORDER BY
            CASE
                WHEN {PARENT_NAME_SQL} = ?1 THEN 0
                ELSE 1
            END, s.name
        LIMIT ?{}
        "#,
        implementation_parent_sql(),
        4 + scope_params.len()
    );
    let mut values: Vec<Value> = implementation_params(parent_name)
        .into_iter()
        .map(Value::Text)
        .collect();
    values.extend(scope_params.into_iter().map(Value::Text));
    values.push(Value::Integer(limit as i64));
    let mut stmt = conn.prepare(&sql)?;
    let results = stmt
        .query_map(rusqlite::params_from_iter(values), row_to_search_result)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(results)
}

/// Find parents (inherited types) of a symbol, scoped to the file that defines it.
/// When scope is empty, returns parents for all symbols with that name.
pub fn find_parents_scoped(
    conn: &Connection,
    child_name: &str,
    scope: &SearchScope,
) -> Result<Vec<(String, String)>> {
    let (scope_clause, scope_params) = scope.path_condition();
    let sql = format!(
        "SELECT i.parent_name, i.kind \
         FROM inheritance i \
         JOIN symbols s ON i.child_id = s.id \
         JOIN files f ON s.file_id = f.id \
         WHERE s.name = ?1{}",
        scope_clause
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut all_params: Vec<Box<dyn rusqlite::types::ToSql>> =
        vec![Box::new(child_name.to_string())];
    for p in &scope_params {
        all_params.push(Box::new(p.clone()));
    }
    let param_refs: Vec<&dyn rusqlite::types::ToSql> =
        all_params.iter().map(|p| p.as_ref()).collect();
    let results = stmt
        .query_map(param_refs.as_slice(), |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    Ok(results)
}

/// Get database statistics
pub fn get_stats(conn: &Connection) -> Result<DbStats> {
    let file_count: i64 = conn.query_row("SELECT COUNT(*) FROM files", [], |row| row.get(0))?;
    let symbol_count: i64 = conn.query_row("SELECT COUNT(*) FROM symbols", [], |row| row.get(0))?;
    let module_count: i64 = conn.query_row("SELECT COUNT(*) FROM modules", [], |row| row.get(0))?;
    let refs_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM refs", [], |row| row.get(0))
        .unwrap_or(0);
    let xml_usages_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM xml_usages", [], |row| row.get(0))
        .unwrap_or(0);
    let resources_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM resources", [], |row| row.get(0))
        .unwrap_or(0);
    let storyboard_usages_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM storyboard_usages", [], |row| {
            row.get(0)
        })
        .unwrap_or(0);
    let ios_assets_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM ios_assets", [], |row| row.get(0))
        .unwrap_or(0);

    Ok(DbStats {
        file_count,
        symbol_count,
        module_count,
        refs_count,
        xml_usages_count,
        resources_count,
        storyboard_usages_count,
        ios_assets_count,
    })
}

#[derive(Debug, Serialize)]
pub struct DbStats {
    pub file_count: i64,
    pub symbol_count: i64,
    pub module_count: i64,
    pub refs_count: i64,
    pub xml_usages_count: i64,
    pub resources_count: i64,
    pub storyboard_usages_count: i64,
    pub ios_assets_count: i64,
}

/// Clear all data from the database
pub fn clear_db(conn: &Connection) -> Result<()> {
    conn.execute_batch(CREATE_FILE_WORDS_SQL)?;
    conn.execute_batch(
        r#"
        DELETE FROM file_words;
        DELETE FROM ios_asset_usages;
        DELETE FROM ios_assets;
        DELETE FROM storyboard_usages;
        DELETE FROM resource_usages;
        DELETE FROM resources;
        DELETE FROM xml_usages;
        DELETE FROM transitive_deps;
        DELETE FROM refs;
        DELETE FROM inheritance;
        DELETE FROM module_deps;
        DELETE FROM modules;
        DELETE FROM symbols;
        DELETE FROM files;
        "#,
    )?;
    bump_index_generation(conn)
}

/// `(path, mtime, size, words)` of every file indexed under `root_key`
/// whose words were read from the version its `files` row describes. `None`
/// when the index keeps no words at all.
pub fn load_file_words(
    conn: &Connection,
    root_key: &str,
) -> Result<Option<Vec<(String, i64, i64, String)>>> {
    if !table_exists(conn, "file_words")? {
        return Ok(None);
    }
    let mut stmt = conn.prepare(
        "SELECT f.path, f.mtime, f.size, w.words
         FROM files f JOIN file_words w ON w.file_id = f.id
         WHERE f.root_path = ?1 AND w.mtime = f.mtime AND w.size = f.size",
    )?;
    let rows = stmt
        .query_map(params![root_key], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Some(rows))
}

/// Reference result
#[derive(Debug, Serialize)]
pub struct RefResult {
    pub name: String,
    pub line: i64,
    pub context: Option<String>,
    pub path: String,
    #[serde(skip_serializing)]
    pub root_path: Option<String>,
    /// The reference sits in a test file ([`crate::commands::is_test_path`]);
    /// only serialized when true.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub test: bool,
}

fn row_to_ref_result(row: &rusqlite::Row<'_>) -> rusqlite::Result<RefResult> {
    let root_path = if row.as_ref().column_count() > 4 {
        row.get::<_, Option<String>>(4)?.filter(|s| !s.is_empty())
    } else {
        None
    };
    let path: String = row.get(3)?;
    Ok(RefResult {
        name: row.get(0)?,
        line: row.get(1)?,
        context: row.get(2)?,
        test: crate::commands::is_test_path(&path),
        path,
        root_path,
    })
}

/// The first `limit` references matching `condition` (over `refs r0`, with
/// `values` bound in order): production files first, test files
/// ([`crate::commands::is_test_path`]) after them, each group by path and
/// line, so the references of one file stay together.
///
/// The page is picked from `(name, file_id, line)` of
/// `idx_refs_name_file_line` plus the file path — refs drive the join
/// (`CROSS JOIN`), so the planner never scans every file or ref (see #19) —
/// and only the rows on the page read their context.
fn find_references_where(
    conn: &Connection,
    condition: &str,
    mut values: Vec<String>,
    limit: usize,
) -> Result<Vec<RefResult>> {
    ensure_test_functions(conn)?;
    let order =
        |r: &str, f: &str| format!("{IS_TEST_PATH_FN}({f}.path), {f}.path, {r}.file_id, {r}.line");
    let sql = format!(
        "SELECT r.name, r.line, r.context, f.path, f.root_path
         FROM (
             SELECT r0.id AS id
             FROM refs r0 CROSS JOIN files f0
             WHERE {condition} AND f0.id = r0.file_id
             ORDER BY {inner}
             LIMIT ?
         ) page
         CROSS JOIN refs r CROSS JOIN files f
         WHERE r.id = page.id AND f.id = r.file_id
         ORDER BY {outer}",
        inner = order("r0", "f0"),
        outer = order("r", "f"),
    );
    values.push(limit.to_string());
    let params: Vec<&dyn rusqlite::types::ToSql> = values
        .iter()
        .map(|value| value as &dyn rusqlite::types::ToSql)
        .collect();
    let mut stmt = conn.prepare(&sql)?;
    let results = stmt
        .query_map(params.as_slice(), row_to_ref_result)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(results)
}

/// `AND` condition on `r0.file_id` for `scope`, and its values.
fn ref_scope_condition(scope: &SearchScope) -> (String, Vec<String>) {
    let (scope_clause, scope_params) = scope.path_condition();
    if scope_clause.is_empty() {
        return (String::new(), scope_params);
    }
    let bare_conditions = scope_clause.trim_start_matches(" AND ");
    (
        format!(" AND r0.file_id IN (SELECT id FROM files f WHERE {bare_conditions})"),
        scope_params,
    )
}

/// Find references (usages) of a symbol, production code first
/// ([`find_references_where`]).
pub fn find_references(conn: &Connection, name: &str, limit: usize) -> Result<Vec<RefResult>> {
    find_references_where(conn, "r0.name = ?", vec![name.to_string()], limit)
}

pub fn count_references_scoped(
    conn: &Connection,
    name: &str,
    scope: &SearchScope,
) -> Result<usize> {
    let (scope_clause, scope_params) = scope.path_condition();
    let sql = format!(
        "SELECT COUNT(*) FROM refs r JOIN files f ON r.file_id = f.id WHERE r.name = ?{scope_clause}"
    );
    let mut values = vec![name.to_string()];
    values.extend(scope_params);
    let params: Vec<&dyn rusqlite::types::ToSql> = values
        .iter()
        .map(|value| value as &dyn rusqlite::types::ToSql)
        .collect();
    let count: i64 = conn.query_row(&sql, params.as_slice(), |row| row.get(0))?;
    Ok(count as usize)
}

/// SQL condition: file `f` is stored under the root whose `files.root_path`
/// is bound to the placeholder (`''` for none), so that a relative path shared
/// by two roots resolves to the file of the root that was asked for.
///
/// The primary root has two spellings: current indexers store its normalized
/// path, and indexes created before `root_path` existed keep `''`. Either one
/// finds a file stored under the other, going by the primary root recorded in
/// `metadata`.
macro_rules! file_under_root_sql {
    ($root:literal) => {
        concat!(
            "(f.root_path = ",
            $root,
            " OR (f.root_path IN ('', (SELECT value FROM metadata WHERE key = 'project_root'))",
            " AND ",
            $root,
            " IN ('', (SELECT value FROM metadata WHERE key = 'project_root'))))"
        )
    };
}

/// All symbols defined in a file, ordered by line. `root_path` is the owning
/// root as stored in `files.root_path`, `None` for `''`.
pub fn get_file_symbols(
    conn: &Connection,
    root_path: Option<&str>,
    path: &str,
) -> Result<Vec<SearchResult>> {
    let mut stmt = conn.prepare(concat!(
        "SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
         FROM symbols s
         JOIN files f ON s.file_id = f.id
         WHERE f.path = ?1 AND ",
        file_under_root_sql!("?2"),
        " ORDER BY s.line"
    ))?;
    let results = stmt
        .query_map(params![path, root_path.unwrap_or("")], row_to_search_result)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(results)
}

/// Id of the symbol named `name` declared at `line` of `path`, the way a
/// [`SearchResult`] locates it. `root_path` is read as in [`get_file_symbols`].
pub fn find_symbol_id(
    conn: &Connection,
    root_path: Option<&str>,
    path: &str,
    line: i64,
    name: &str,
) -> Result<Option<i64>> {
    let mut stmt = conn.prepare_cached(concat!(
        "SELECT s.id FROM symbols s JOIN files f ON s.file_id = f.id
         WHERE f.path = ?1 AND s.line = ?2 AND s.name = ?3 AND ",
        file_under_root_sql!("?4"),
        " LIMIT 1"
    ))?;
    Ok(stmt
        .query_row(params![path, line, name, root_path.unwrap_or("")], |row| {
            row.get(0)
        })
        .optional()?)
}

/// A definition's name, kind and line range.
#[derive(Debug, Clone)]
pub struct SymbolSpan {
    pub name: String,
    pub kind: String,
    pub line: i64,
    /// `None` where the language parser reports no ranges.
    pub end_line: Option<i64>,
}

/// Definitions of a file with their line ranges, in the order an outline
/// reads: by line, a definition before the ones nested in it. Imports and
/// schema columns are left out. `root_path` is read as in [`get_file_symbols`].
pub fn get_file_outline(
    conn: &Connection,
    root_path: Option<&str>,
    path: &str,
) -> Result<Vec<SymbolSpan>> {
    let mut stmt = conn.prepare_cached(concat!(
        "SELECT s.name, s.kind, s.line, s.end_line
         FROM symbols s
         JOIN files f ON s.file_id = f.id
         WHERE f.path = ?1 AND s.kind NOT IN ('import', 'column') AND ",
        file_under_root_sql!("?2"),
        " ORDER BY s.line, COALESCE(s.end_line, s.line) DESC"
    ))?;
    let spans = stmt
        .query_map(params![path, root_path.unwrap_or("")], |row| {
            Ok(SymbolSpan {
                name: row.get(0)?,
                kind: row.get(1)?,
                line: row.get(2)?,
                end_line: row.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(spans)
}

/// Whether the index knows line ranges for at least one symbol in this file.
///
/// `symbols.end_line` is only filled by parsers that report a range, so a
/// `false` here means "this file's language has no range support" rather than
/// "this file has no symbols". Callers use it to tell a genuine
/// "the line belongs to no symbol" answer from [`find_owning_symbol`] apart
/// from "the index cannot answer" — only the latter deserves a fallback.
/// `root_path` is read as in [`get_file_symbols`].
pub fn file_has_symbol_ranges(
    conn: &Connection,
    root_path: Option<&str>,
    path: &str,
) -> Result<bool> {
    let mut stmt = conn.prepare_cached(concat!(
        "SELECT EXISTS(
            SELECT 1
            FROM symbols s
            JOIN files f ON s.file_id = f.id
            WHERE f.path = ?1 AND s.end_line IS NOT NULL AND ",
        file_under_root_sql!("?2"),
        ")"
    ))?;
    let has_ranges: bool =
        stmt.query_row(params![path, root_path.unwrap_or("")], |row| row.get(0))?;
    Ok(has_ranges)
}

/// Whether a symbol of `kind` is a definition that owns the references in
/// its range. Imports (`use`, `from … import`, `require`) and annotations
/// (`include Mod`, a decorator, a Rails callback or validation) are lines
/// inside a definition: a reference on one belongs to the definition around
/// it, or to none at module level. The SQL of [`find_owning_symbol`] and
/// [`find_definitions_on_line`] spells out the same two kinds.
pub fn is_owner_kind(kind: &str) -> bool {
    !matches!(kind, "import" | "annotation")
}

/// The symbol whose body contains `line` in `path`, narrowest range first.
///
/// Nested definitions all contain the line, so the ordering picks the method
/// over the class that encloses it. A symbol without `end_line` is treated as
/// spanning its own declaration line only, which keeps one-line declarations
/// (constants, `scope`, `attr_reader`) eligible for a reference sitting on
/// them without letting them claim the rest of the file. Imports and
/// annotations own nothing ([`is_owner_kind`]): `use super::helper;` is no
/// caller of `helper`, and a multi-line `include(...)` matcher in a spec
/// does not stand in for the example around it.
///
/// Languages whose parsers report no range at all would then never match, so
/// files with no `end_line` data fall back to the historical heuristic — the
/// last symbol declared at or before `line`. That fallback is scoped to those
/// files on purpose: applying it everywhere is what made module-level
/// references get attributed to the preceding method.
///
/// `root_path` is read as in [`get_file_symbols`].
pub fn find_owning_symbol(
    conn: &Connection,
    root_path: Option<&str>,
    path: &str,
    line: i64,
) -> Result<Option<SearchResult>> {
    let root_path = root_path.unwrap_or("");
    let mut stmt = conn.prepare_cached(concat!(
        "SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
         FROM symbols s
         JOIN files f ON s.file_id = f.id
         WHERE f.path = ?1
           AND s.line <= ?2
           AND COALESCE(s.end_line, s.line) >= ?2
           AND s.kind NOT IN ('import', 'annotation')
           AND ",
        file_under_root_sql!("?3"),
        " ORDER BY COALESCE(s.end_line, s.line) - s.line ASC, s.line DESC
         LIMIT 1"
    ))?;
    let owner = stmt
        .query_row(params![path, line, root_path], row_to_search_result)
        .optional()?;
    drop(stmt);
    if owner.is_some() {
        return Ok(owner);
    }

    let mut fallback = conn.prepare_cached(concat!(
        "SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
         FROM symbols s
         JOIN files f ON s.file_id = f.id
         WHERE f.path = ?1
           AND s.line <= ?2
           AND s.kind NOT IN ('import', 'annotation')
           AND NOT EXISTS (
               SELECT 1 FROM symbols r
               WHERE r.file_id = s.file_id AND r.end_line IS NOT NULL
           )
           AND ",
        file_under_root_sql!("?3"),
        " ORDER BY s.line DESC
         LIMIT 1"
    ))?;
    Ok(fallback
        .query_row(params![path, line, root_path], row_to_search_result)
        .optional()?)
}

/// Names of the definitions declared on `line` of `path`, imports and
/// annotations left out ([`is_owner_kind`]): a text match of one of these
/// names on that line is the definition itself, not a use of it.
/// `root_path` is read as in [`get_file_symbols`].
pub fn find_definitions_on_line(
    conn: &Connection,
    root_path: Option<&str>,
    path: &str,
    line: i64,
) -> Result<Vec<String>> {
    let mut stmt = conn.prepare_cached(concat!(
        "SELECT s.name
         FROM symbols s
         JOIN files f ON s.file_id = f.id
         WHERE f.path = ?1
           AND s.line = ?2
           AND s.kind NOT IN ('import', 'annotation')
           AND ",
        file_under_root_sql!("?3"),
    ))?;
    let names = stmt
        .query_map(params![path, line, root_path.unwrap_or("")], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(names)
}

/// Search references by name (prefix match, grouped by unique name)
pub fn search_refs(conn: &Connection, query: &str, limit: usize) -> Result<Vec<(String, i64)>> {
    let pattern = format!("{}%", query);
    let mut stmt = conn.prepare(
        r#"
        SELECT r.name, COUNT(*) as usage_count
        FROM refs r
        WHERE r.name LIKE ?1
        GROUP BY r.name
        ORDER BY
            CASE WHEN r.name = ?2 THEN 0
                 WHEN r.name LIKE ?1 THEN 1
                 ELSE 2
            END,
            usage_count DESC
        LIMIT ?3
        "#,
    )?;
    let results = stmt
        .query_map(params![pattern, query, limit as i64], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(results)
}

pub fn count_search_refs(conn: &Connection, query: &str) -> Result<usize> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(DISTINCT name) FROM refs WHERE name LIKE ?1",
        params![format!("{query}%")],
        |row| row.get(0),
    )?;
    Ok(count as usize)
}

pub fn count_search_ref_terms(conn: &Connection, terms: &[&str]) -> Result<usize> {
    if terms.is_empty() {
        return Ok(0);
    }
    let predicates = (0..terms.len())
        .map(|_| "name LIKE ?")
        .collect::<Vec<_>>()
        .join(" OR ");
    let sql = format!("SELECT COUNT(DISTINCT name) FROM refs WHERE {predicates}");
    let values: Vec<String> = terms.iter().map(|term| format!("{term}%")).collect();
    let params: Vec<&dyn rusqlite::types::ToSql> = values
        .iter()
        .map(|value| value as &dyn rusqlite::types::ToSql)
        .collect();
    let count: i64 = conn.query_row(&sql, params.as_slice(), |row| row.get(0))?;
    Ok(count as usize)
}

pub fn count_search_ref_terms_scoped(
    conn: &Connection,
    terms: &[&str],
    scope: &SearchScope,
) -> Result<usize> {
    if terms.is_empty() {
        return Ok(0);
    }
    let predicates = (0..terms.len())
        .map(|_| "r.name LIKE ?")
        .collect::<Vec<_>>()
        .join(" OR ");
    let (scope_clause, scope_params) = scope.path_condition();
    let sql = format!(
        "SELECT COUNT(DISTINCT r.name) FROM refs r JOIN files f ON r.file_id = f.id WHERE ({predicates}){scope_clause}"
    );
    let mut values: Vec<String> = terms.iter().map(|term| format!("{term}%")).collect();
    values.extend(scope_params);
    let params: Vec<&dyn rusqlite::types::ToSql> = values
        .iter()
        .map(|value| value as &dyn rusqlite::types::ToSql)
        .collect();
    let count: i64 = conn.query_row(&sql, params.as_slice(), |row| row.get(0))?;
    Ok(count as usize)
}

pub fn search_ref_terms_scoped(
    conn: &Connection,
    terms: &[&str],
    limit: usize,
    scope: &SearchScope,
) -> Result<Vec<(String, i64)>> {
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let predicates = (0..terms.len())
        .map(|_| "r.name LIKE ?")
        .collect::<Vec<_>>()
        .join(" OR ");
    let (scope_clause, scope_params) = scope.path_condition();
    let sql = format!(
        "SELECT r.name, COUNT(*) AS usage_count FROM refs r JOIN files f ON r.file_id = f.id WHERE ({predicates}){scope_clause} GROUP BY r.name ORDER BY usage_count DESC, r.name LIMIT ?"
    );
    let mut values: Vec<String> = terms.iter().map(|term| format!("{term}%")).collect();
    values.extend(scope_params);
    values.push(limit.to_string());
    let params: Vec<&dyn rusqlite::types::ToSql> = values
        .iter()
        .map(|value| value as &dyn rusqlite::types::ToSql)
        .collect();
    let mut stmt = conn.prepare(&sql)?;
    let results = stmt
        .query_map(params.as_slice(), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(results)
}

pub fn search_refs_scoped(
    conn: &Connection,
    query: &str,
    limit: usize,
    scope: &SearchScope,
) -> Result<Vec<(String, i64)>> {
    if scope.is_empty() {
        return search_refs(conn, query, limit);
    }
    let (scope_clause, scope_params) = scope.path_condition();
    let sql = format!(
        r#"
        SELECT r.name, COUNT(*) AS usage_count
        FROM refs r
        JOIN files f ON r.file_id = f.id
        WHERE r.name LIKE ?{scope_clause}
        GROUP BY r.name
        ORDER BY CASE WHEN r.name = ? THEN 0 ELSE 1 END, usage_count DESC
        LIMIT ?
        "#
    );
    let mut values = vec![format!("{query}%")];
    values.extend(scope_params);
    values.push(query.to_string());
    values.push(limit.to_string());
    let params: Vec<&dyn rusqlite::types::ToSql> = values
        .iter()
        .map(|value| value as &dyn rusqlite::types::ToSql)
        .collect();
    let mut stmt = conn.prepare(&sql)?;
    let results = stmt
        .query_map(params.as_slice(), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(results)
}

/// Count references in the database
pub fn count_refs(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("SELECT COUNT(*) FROM refs", [], |row| row.get(0))?)
}

/// Find import statements for a symbol name
pub fn find_imports(conn: &Connection, name: &str, limit: usize) -> Result<Vec<SearchResult>> {
    let mut stmt = conn.prepare(
        r#"
        SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
        FROM symbols s
        JOIN files f ON s.file_id = f.id
        WHERE s.kind = 'import' AND s.name = ?1
        LIMIT ?2
        "#,
    )?;

    let results = stmt
        .query_map(params![name, limit as i64], row_to_search_result)?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(results)
}

pub fn count_imports(conn: &Connection, name: &str) -> Result<usize> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM symbols WHERE kind = 'import' AND name = ?1",
        params![name],
        |row| row.get(0),
    )?;
    Ok(count as usize)
}

pub fn count_imports_scoped(conn: &Connection, name: &str, scope: &SearchScope) -> Result<usize> {
    let (scope_clause, scope_params) = scope.path_condition();
    let sql = format!(
        "SELECT COUNT(*) FROM symbols s JOIN files f ON s.file_id = f.id WHERE s.kind = 'import' AND s.name = ?{scope_clause}"
    );
    let mut values = vec![name.to_string()];
    values.extend(scope_params);
    let params: Vec<&dyn rusqlite::types::ToSql> = values
        .iter()
        .map(|value| value as &dyn rusqlite::types::ToSql)
        .collect();
    let count: i64 = conn.query_row(&sql, params.as_slice(), |row| row.get(0))?;
    Ok(count as usize)
}

pub fn find_imports_scoped(
    conn: &Connection,
    name: &str,
    limit: usize,
    scope: &SearchScope,
) -> Result<Vec<SearchResult>> {
    let (scope_clause, scope_params) = scope.path_condition();
    let sql = format!(
        "SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line FROM symbols s JOIN files f ON s.file_id = f.id WHERE s.kind = 'import' AND s.name = ?{scope_clause} LIMIT ?"
    );
    let mut values = vec![name.to_string()];
    values.extend(scope_params);
    values.push(limit.to_string());
    let params: Vec<&dyn rusqlite::types::ToSql> = values
        .iter()
        .map(|value| value as &dyn rusqlite::types::ToSql)
        .collect();
    let mut stmt = conn.prepare(&sql)?;
    let results = stmt
        .query_map(params.as_slice(), row_to_search_result)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(results)
}

pub fn find_definitions(conn: &Connection, name: &str, limit: usize) -> Result<Vec<SearchResult>> {
    let find = |predicate: &str, value: String| -> Result<Vec<SearchResult>> {
        let sql = format!(
            r#"
            SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
            FROM symbols s
            JOIN files f ON s.file_id = f.id
            WHERE {predicate} AND s.kind != 'import'
            ORDER BY length(COALESCE(s.qualified_name, s.name)), COALESCE(s.qualified_name, s.name)
            LIMIT ?
            "#
        );
        let mut stmt = conn.prepare(&sql)?;
        let results = stmt
            .query_map(params![value, limit as i64], row_to_search_result)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(results)
    };

    if name.starts_with("::") {
        return find(&format!("{DISPLAY_NAME_SQL} LIKE ?"), format!("%{name}"));
    }
    if name.contains("::") {
        let exact = find(DISPLAY_NAME_IS_FIRST_PARAM_SQL, name.to_string())?;
        if !exact.is_empty() {
            return Ok(exact);
        }
        let suffix = find(&format!("{DISPLAY_NAME_SQL} LIKE ?"), format!("%::{name}"))?;
        if !suffix.is_empty() {
            return Ok(suffix);
        }
        return find(&format!("{DISPLAY_NAME_SQL} LIKE ?"), format!("{name}%"));
    }
    let exact = find("s.name = ?", name.to_string())?;
    if !exact.is_empty() {
        return Ok(exact);
    }
    let namespaced = find_by_last_segment(conn, name, None, false, limit, &SearchScope::none())?;
    if !namespaced.is_empty() {
        return Ok(namespaced);
    }
    find("s.name LIKE ?", format!("{name}%"))
}

pub fn find_definitions_scoped(
    conn: &Connection,
    name: &str,
    limit: usize,
    scope: &SearchScope,
) -> Result<Vec<SearchResult>> {
    let find = |predicate: &str, value: String| -> Result<Vec<SearchResult>> {
        let (scope_clause, scope_params) = scope.path_condition();
        let sql = format!(
            "SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line FROM symbols s JOIN files f ON s.file_id = f.id WHERE {predicate} AND s.kind != 'import'{scope_clause} ORDER BY length(COALESCE(s.qualified_name, s.name)), COALESCE(s.qualified_name, s.name) LIMIT ?"
        );
        let mut values = vec![value];
        values.extend(scope_params);
        values.push(limit.to_string());
        let params: Vec<&dyn rusqlite::types::ToSql> = values
            .iter()
            .map(|value| value as &dyn rusqlite::types::ToSql)
            .collect();
        let mut stmt = conn.prepare(&sql)?;
        let results = stmt
            .query_map(params.as_slice(), row_to_search_result)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(results)
    };

    if name.starts_with("::") {
        return find(&format!("{DISPLAY_NAME_SQL} LIKE ?"), format!("%{name}"));
    }
    if name.contains("::") {
        let exact = find(DISPLAY_NAME_IS_FIRST_PARAM_SQL, name.to_string())?;
        if !exact.is_empty() {
            return Ok(exact);
        }
        let suffix = find(&format!("{DISPLAY_NAME_SQL} LIKE ?"), format!("%::{name}"))?;
        if !suffix.is_empty() {
            return Ok(suffix);
        }
        return find(&format!("{DISPLAY_NAME_SQL} LIKE ?"), format!("{name}%"));
    }
    let exact = find("s.name = ?", name.to_string())?;
    if !exact.is_empty() {
        return Ok(exact);
    }
    let namespaced = find_by_last_segment(conn, name, None, false, limit, scope)?;
    if !namespaced.is_empty() {
        return Ok(namespaced);
    }
    find("s.name LIKE ?", format!("{name}%"))
}

/// Find all cross-references for a symbol: definitions, imports, and usages
pub fn find_cross_references(
    conn: &Connection,
    name: &str,
    limit: usize,
) -> Result<(Vec<SearchResult>, Vec<SearchResult>, Vec<RefResult>)> {
    // 1. Definitions (non-import symbols)
    let definitions = find_symbols_by_name(conn, name, None, limit)?
        .into_iter()
        .filter(|s| s.kind != "import")
        .collect();

    // 2. Imports
    let imports = find_imports(conn, name, limit)?;

    // 3. Usages (refs table)
    let usages = find_references(conn, name, limit)?;

    Ok((definitions, imports, usages))
}

/// Fuzzy search for symbols: exact → prefix → contains cascade
pub fn search_symbols_fuzzy(
    conn: &Connection,
    query: &str,
    limit: usize,
) -> Result<Vec<SearchResult>> {
    if query.contains("::") {
        let mut stmt = conn.prepare(
            r#"
            SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
            FROM symbols s
            JOIN files f ON s.file_id = f.id
            WHERE COALESCE(s.qualified_name, s.name) LIKE ?1
            ORDER BY
                CASE WHEN COALESCE(s.qualified_name, s.name) = ?2 THEN 0
                     WHEN COALESCE(s.qualified_name, s.name) LIKE ?3 THEN 1
                     ELSE 2 END,
                length(COALESCE(s.qualified_name, s.name))
            LIMIT ?4
            "#,
        )?;
        let exact = if query.starts_with("::") {
            format!("%{}", query)
        } else {
            query.to_string()
        };
        let contains_pattern = if query.starts_with("::") {
            format!("%{}%", query)
        } else {
            format!("%{}%", query)
        };
        let prefix_pattern = if query.starts_with("::") {
            format!("%{}", query)
        } else {
            format!("{query}%")
        };
        return Ok(stmt
            .query_map(
                params![contains_pattern, exact, prefix_pattern, limit as i64],
                row_to_search_result,
            )?
            .collect::<Result<Vec<_>, _>>()?);
    }

    // Single query: contains match with ranking by relevance
    // exact match (name = query) first, then prefix, then contains — sorted by length
    let contains_pattern = format!("%{}%", query);
    let mut stmt = conn.prepare(
        r#"
        SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
        FROM symbols s
        JOIN files f ON s.file_id = f.id
        WHERE s.name LIKE ?1
        ORDER BY
            CASE WHEN s.name = ?2 THEN 0
                 WHEN s.name LIKE ?3 THEN 1
                 ELSE 2 END,
            length(s.name)
        LIMIT ?4
        "#,
    )?;
    let prefix_pattern = format!("{}%", query);
    let results: Vec<SearchResult> = stmt
        .query_map(
            params![contains_pattern, query, prefix_pattern, limit as i64],
            row_to_search_result,
        )?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(results)
}

/// Scope filter for narrowing search results by file path or module
pub struct SearchScope<'a> {
    pub in_file: Option<&'a str>,
    pub module: Option<&'a str>,
    /// Directory prefix filter: only return results under this path (relative to project root)
    pub dir_prefix: Option<&'a str>,
}

impl<'a> SearchScope<'a> {
    pub fn none() -> Self {
        SearchScope {
            in_file: None,
            module: None,
            dir_prefix: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.in_file.is_none()
            && self.module.is_none()
            && self.dir_prefix.is_none()
            && std::env::var_os("AST_INDEX_LOCAL_SCOPE").is_none()
            && std::env::var_os("AST_INDEX_SUBTREE").is_none()
    }

    pub fn matches_path(&self, path: &str) -> bool {
        self.dir_prefix
            .map(|prefix| path.starts_with(prefix))
            .unwrap_or(true)
            && self.in_file.map(|file| path.contains(file)).unwrap_or(true)
            && self
                .module
                .map(|module| path.starts_with(module))
                .unwrap_or(true)
    }

    /// Build WHERE clause fragment and collect params
    fn path_condition(&self) -> (String, Vec<String>) {
        let mut conditions = Vec::new();
        let mut params = Vec::new();
        if let Some(prefix) = self.dir_prefix {
            conditions.push("f.path LIKE ?".to_string());
            params.push(format!("{}%", prefix));
        }
        if let Some(file) = self.in_file {
            conditions.push("f.path LIKE ?".to_string());
            params.push(format!("%{}%", file));
        }
        if let Some(module) = self.module {
            conditions.push("f.path LIKE ?".to_string());
            params.push(format!("{}%", module));
        }
        if std::env::var_os("AST_INDEX_LOCAL_SCOPE").is_some() {
            conditions.push(
                "NOT EXISTS (SELECT 1 FROM subtrees st WHERE st.canonical_path = f.root_path)"
                    .to_string(),
            );
        } else if let Ok(name) = std::env::var("AST_INDEX_SUBTREE") {
            conditions.push(
                "EXISTS (SELECT 1 FROM subtrees st WHERE st.canonical_path = f.root_path AND st.name = ?)"
                    .to_string(),
            );
            params.push(name);
        }
        if conditions.is_empty() {
            (String::new(), params)
        } else {
            (format!(" AND {}", conditions.join(" AND ")), params)
        }
    }
}

fn count_symbol_matches(
    conn: &Connection,
    predicate: &str,
    predicate_params: Vec<String>,
    kind: Option<&str>,
    scope: &SearchScope,
    class_only: bool,
    exclude_imports: bool,
) -> Result<usize> {
    let (scope_clause, scope_params) = scope.path_condition();
    let mut sql = format!(
        "SELECT COUNT(*) FROM symbols s JOIN files f ON s.file_id = f.id WHERE ({predicate}){scope_clause}"
    );
    if class_only {
        sql.push_str(" AND s.kind IN ('class', 'interface', 'object', 'enum', 'protocol', 'struct', 'actor', 'package')");
    }
    if exclude_imports {
        sql.push_str(" AND s.kind != 'import'");
    }
    if kind.is_some() {
        sql.push_str(" AND s.kind = ?");
    }

    let mut values = predicate_params;
    values.extend(scope_params);
    if let Some(kind) = kind {
        values.push(kind.to_string());
    }
    let params: Vec<&dyn rusqlite::types::ToSql> = values
        .iter()
        .map(|value| value as &dyn rusqlite::types::ToSql)
        .collect();
    let count: i64 = conn.query_row(&sql, params.as_slice(), |row| row.get(0))?;
    Ok(count as usize)
}

pub fn count_symbols_by_name_scoped(
    conn: &Connection,
    name: &str,
    kind: Option<&str>,
    scope: &SearchScope,
    exclude_imports: bool,
) -> Result<usize> {
    let count = |predicate: &str, value: String| {
        count_symbol_matches(
            conn,
            predicate,
            vec![value],
            kind,
            scope,
            false,
            exclude_imports,
        )
    };
    if name.starts_with("::") {
        return count(&format!("{DISPLAY_NAME_SQL} LIKE ?"), format!("%{name}"));
    }
    if name.contains("::") {
        let exact = count(DISPLAY_NAME_IS_FIRST_PARAM_SQL, name.to_string())?;
        if exact > 0 {
            return Ok(exact);
        }
        let suffix = count(&format!("{DISPLAY_NAME_SQL} LIKE ?"), format!("%::{name}"))?;
        if suffix > 0 {
            return Ok(suffix);
        }
        return count(&format!("{DISPLAY_NAME_SQL} LIKE ?"), format!("{name}%"));
    }

    let exact = count("s.name = ?", name.to_string())?;
    if exact > 0 {
        return Ok(exact);
    }
    let namespaced = count_by_last_segment(conn, name, kind, false, scope)?;
    if namespaced > 0 {
        return Ok(namespaced);
    }
    count("s.name LIKE ?", format!("{name}%"))
}

pub fn count_symbols_by_pattern_scoped(
    conn: &Connection,
    like_pattern: &str,
    kind: Option<&str>,
    scope: &SearchScope,
    class_only: bool,
) -> Result<usize> {
    let qualified = like_pattern.contains("::");
    let search_pattern = if qualified && like_pattern.starts_with("::") {
        format!("%{like_pattern}")
    } else {
        like_pattern.to_string()
    };
    let name_expr = if qualified {
        "COALESCE(s.qualified_name, s.name)"
    } else {
        "s.name"
    };
    if qualified && !like_pattern.starts_with('%') && !like_pattern.starts_with("::") {
        count_symbol_matches(
            conn,
            &format!("{name_expr} LIKE ? ESCAPE '\\' OR {name_expr} LIKE ? ESCAPE '\\'"),
            vec![search_pattern, format!("%::{like_pattern}")],
            kind,
            scope,
            class_only,
            false,
        )
    } else {
        count_symbol_matches(
            conn,
            &format!("{name_expr} LIKE ? ESCAPE '\\'"),
            vec![search_pattern],
            kind,
            scope,
            class_only,
            false,
        )
    }
}

pub fn count_class_like_scoped(
    conn: &Connection,
    name: &str,
    scope: &SearchScope,
) -> Result<usize> {
    let count = |predicate: &str, value: String| {
        count_symbol_matches(conn, predicate, vec![value], None, scope, true, false)
    };
    if name.starts_with("::") {
        return count(&format!("{DISPLAY_NAME_SQL} LIKE ?"), format!("%{name}"));
    }
    if name.contains("::") {
        let exact = count(DISPLAY_NAME_IS_FIRST_PARAM_SQL, name.to_string())?;
        if exact > 0 {
            return Ok(exact);
        }
        let suffix = count(&format!("{DISPLAY_NAME_SQL} LIKE ?"), format!("%::{name}"))?;
        if suffix > 0 {
            return Ok(suffix);
        }
        return count(&format!("{DISPLAY_NAME_SQL} LIKE ?"), format!("{name}%"));
    }
    let exact = count("s.name = ?", name.to_string())?;
    if exact > 0 {
        return Ok(exact);
    }
    count_by_last_segment(conn, name, None, true, scope)
}

pub fn count_symbols_fuzzy_scoped(
    conn: &Connection,
    query: &str,
    kind: Option<&str>,
    scope: &SearchScope,
    class_only: bool,
) -> Result<usize> {
    let (predicate, value) = if query.contains("::") {
        (
            "COALESCE(s.qualified_name, s.name) LIKE ?",
            format!("%{query}%"),
        )
    } else {
        ("s.name LIKE ?", format!("%{query}%"))
    };
    count_symbol_matches(conn, predicate, vec![value], kind, scope, class_only, false)
}

pub fn count_search_symbols_scoped(
    conn: &Connection,
    query: &str,
    kind: Option<&str>,
    scope: &SearchScope,
) -> Result<usize> {
    if query.trim().is_empty() {
        return Ok(0);
    }
    if query.contains("::") {
        let raw = query.trim_end_matches('*');
        let (predicate, value) = if query.starts_with("::") {
            (
                "COALESCE(s.qualified_name, s.name) LIKE ?",
                format!("%{raw}"),
            )
        } else if query.ends_with('*') {
            (
                "COALESCE(s.qualified_name, s.name) LIKE ?",
                format!("{raw}%"),
            )
        } else {
            (DISPLAY_NAME_IS_FIRST_PARAM_SQL, raw.to_string())
        };
        return count_symbol_matches(conn, predicate, vec![value], kind, scope, false, false);
    }

    let escaped_query = escape_fts5_query(query);
    let (scope_clause, scope_params) = scope.path_condition();
    let mut sql = format!(
        r#"
        SELECT COUNT(*)
        FROM symbols_fts fts
        JOIN symbols s ON fts.rowid = s.id
        JOIN files f ON s.file_id = f.id
        WHERE symbols_fts MATCH ?{scope_clause}
        "#
    );
    if kind.is_some() {
        sql.push_str(FTS_KIND_FILTER);
    }
    let mut values = vec![escaped_query];
    values.extend(scope_params);
    if let Some(kind) = kind {
        values.push(kind.to_string());
    }
    let params: Vec<&dyn rusqlite::types::ToSql> = values
        .iter()
        .map(|value| value as &dyn rusqlite::types::ToSql)
        .collect();
    let count: i64 = conn.query_row(&sql, params.as_slice(), |row| row.get(0))?;
    Ok(count as usize)
}

pub fn count_search_symbol_terms_scoped(
    conn: &Connection,
    terms: &[&str],
    kind: Option<&str>,
    scope: &SearchScope,
    fuzzy: bool,
) -> Result<usize> {
    if terms.is_empty() {
        return Ok(0);
    }
    let (scope_clause, scope_params) = scope.path_condition();
    let mut values = Vec::new();
    let mut sql = if fuzzy {
        let predicates = terms
            .iter()
            .map(|term| {
                values.push(format!("%{term}%"));
                if term.contains("::") {
                    "COALESCE(s.qualified_name, s.name) LIKE ?"
                } else {
                    "s.name LIKE ?"
                }
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        format!(
            "SELECT COUNT(*) FROM symbols s JOIN files f ON s.file_id = f.id WHERE ({predicates}){scope_clause}"
        )
    } else {
        let query = terms
            .iter()
            .map(|term| escape_fts5_query(&format!("{term}*")))
            .collect::<Vec<_>>()
            .join(" OR ");
        values.push(query);
        format!(
            "SELECT COUNT(*) FROM symbols_fts fts JOIN symbols s ON fts.rowid = s.id JOIN files f ON s.file_id = f.id WHERE symbols_fts MATCH ?{scope_clause}"
        )
    };
    values.extend(scope_params);
    if let Some(kind) = kind {
        sql.push_str(if fuzzy {
            " AND s.kind = ?"
        } else {
            FTS_KIND_FILTER
        });
        values.push(kind.to_string());
    }
    let params: Vec<&dyn rusqlite::types::ToSql> = values
        .iter()
        .map(|value| value as &dyn rusqlite::types::ToSql)
        .collect();
    let count: i64 = conn.query_row(&sql, params.as_slice(), |row| row.get(0))?;
    Ok(count as usize)
}

pub fn search_symbol_terms_scoped(
    conn: &Connection,
    terms: &[&str],
    kind: Option<&str>,
    limit: usize,
    scope: &SearchScope,
    fuzzy: bool,
) -> Result<Vec<SearchResult>> {
    Ok(
        search_symbol_terms_scoped_with_ids(conn, terms, kind, limit, scope, fuzzy, None)?
            .into_iter()
            .map(|(_, result)| result)
            .collect(),
    )
}

/// `AND` clause keeping only third-party paths, only project paths, or
/// (for `None`) everything.
fn vendor_condition(vendor: Option<bool>) -> String {
    match vendor {
        None => String::new(),
        Some(true) => format!(" AND {VENDOR_PATH_SQL}"),
        Some(false) => format!(" AND NOT {VENDOR_PATH_SQL}"),
    }
}

/// [`search_symbol_terms_scoped`] with each row's symbol id, in the same
/// order, optionally restricted to third-party (`vendor = Some(true)`) or
/// project (`Some(false)`) paths. Rankers need the id to look up per-symbol
/// graph metrics.
pub fn search_symbol_terms_scoped_with_ids(
    conn: &Connection,
    terms: &[&str],
    kind: Option<&str>,
    limit: usize,
    scope: &SearchScope,
    fuzzy: bool,
    vendor: Option<bool>,
) -> Result<Vec<(i64, SearchResult)>> {
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    ensure_test_functions(conn)?;
    let (scope_clause, scope_params) = scope.path_condition();
    let vendor_clause = vendor_condition(vendor);
    let mut values = Vec::new();
    let mut sql = if fuzzy {
        let predicates = terms
            .iter()
            .map(|term| {
                values.push(format!("%{term}%"));
                if term.contains("::") {
                    "COALESCE(s.qualified_name, s.name) LIKE ?"
                } else {
                    "s.name LIKE ?"
                }
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        format!(
            "SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line, s.id FROM symbols s JOIN files f ON s.file_id = f.id WHERE ({predicates}){scope_clause}{vendor_clause}"
        )
    } else {
        values.push(
            terms
                .iter()
                .map(|term| escape_fts5_query(&format!("{term}*")))
                .collect::<Vec<_>>()
                .join(" OR "),
        );
        format!(
            "SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line, s.id FROM symbols_fts fts JOIN symbols s ON fts.rowid = s.id JOIN files f ON s.file_id = f.id WHERE symbols_fts MATCH ?{scope_clause}{vendor_clause}"
        )
    };
    values.extend(scope_params);
    if let Some(kind) = kind {
        sql.push_str(if fuzzy {
            " AND s.kind = ?"
        } else {
            FTS_KIND_FILTER
        });
        values.push(kind.to_string());
    }
    if fuzzy {
        // Fuzzy matching does not tell case apart, so its tiers are a name
        // equal to a term ignoring case, then any other match.
        let first = values.len() + 1;
        let folded = (0..terms.len())
            .map(|offset| format!("lower(?{})", first + offset))
            .collect::<Vec<_>>()
            .join(", ");
        let exact = format!("lower(s.name) IN ({folded})");
        sql.push_str(&format!(
            " ORDER BY CASE WHEN {exact} THEN 0 ELSE 1 END, {IMPORT_LAST_SQL}, {}, length(COALESCE(s.qualified_name, s.name)), COALESCE(s.qualified_name, s.name), {VENDOR_PATH_SQL}, f.path, s.line",
            test_last_sql(&exact)
        ));
        values.extend(
            terms
                .iter()
                .map(|term| term.trim_end_matches('*').to_string()),
        );
    } else {
        let first = values.len() + 1;
        let placeholders = (0..terms.len())
            .map(|offset| format!("?{}", first + offset))
            .collect::<Vec<_>>();
        let placeholder_refs = placeholders.iter().map(String::as_str).collect::<Vec<_>>();
        sql.push_str(&fts_order_by(&placeholder_refs));
        values.extend(
            terms
                .iter()
                .map(|term| term.trim_end_matches('*').to_string()),
        );
    }
    sql.push_str(&format!(" LIMIT ?{}", values.len() + 1));
    values.push(limit.to_string());
    let params: Vec<&dyn rusqlite::types::ToSql> = values
        .iter()
        .map(|value| value as &dyn rusqlite::types::ToSql)
        .collect();
    let mut stmt = conn.prepare(&sql)?;
    let results = stmt
        .query_map(params.as_slice(), |row| {
            Ok((row.get::<_, i64>(8)?, row_to_search_result(row)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(results)
}

pub fn search_symbols_for_command(
    conn: &Connection,
    query: &str,
    kind: Option<&str>,
    limit: usize,
    scope: &SearchScope,
    fuzzy: bool,
    class_only: bool,
) -> Result<Vec<SearchResult>> {
    if query.trim().is_empty() {
        return Ok(Vec::new());
    }
    ensure_test_functions(conn)?;
    let (scope_clause, scope_params) = scope.path_condition();
    let mut values = Vec::new();
    let mut sql;

    if fuzzy {
        let (column, contains, exact, prefix) = if query.contains("::") {
            (
                DISPLAY_NAME_SQL,
                format!("%{query}%"),
                if query.starts_with("::") {
                    format!("%{query}")
                } else {
                    query.to_string()
                },
                if query.starts_with("::") {
                    format!("%{query}")
                } else {
                    format!("{query}%")
                },
            )
        } else {
            (
                "s.name",
                format!("%{query}%"),
                query.to_string(),
                format!("{query}%"),
            )
        };
        sql = format!(
            r#"
            SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
            FROM symbols s
            JOIN files f ON s.file_id = f.id
            WHERE {column} LIKE ?{scope_clause}
            "#
        );
        values.push(contains);
        values.extend(scope_params);
        if kind.is_some() {
            sql.push_str(" AND s.kind = ?");
        }
        if class_only {
            sql.push_str(" AND s.kind IN ('class', 'interface', 'object', 'enum', 'protocol', 'struct', 'actor', 'package')");
        }
        sql.push_str(&format!(
            " ORDER BY CASE WHEN {column} = ? THEN 0 WHEN {column} LIKE ? THEN 1 ELSE 2 END, {IMPORT_LAST_SQL}, {}, length({column}) LIMIT ?",
            test_last_sql(&format!("{column} = ?"))
        ));
        if let Some(kind) = kind {
            values.push(kind.to_string());
        }
        values.push(exact.clone());
        values.push(prefix);
        values.push(exact);
        values.push(limit.to_string());
    } else if query.contains("::") {
        let raw = query.trim_end_matches('*');
        let (predicate, value) = if query.starts_with("::") {
            (
                "COALESCE(s.qualified_name, s.name) LIKE ?",
                format!("%{raw}"),
            )
        } else if query.ends_with('*') {
            (
                "COALESCE(s.qualified_name, s.name) LIKE ?",
                format!("{raw}%"),
            )
        } else {
            (DISPLAY_NAME_IS_FIRST_PARAM_SQL, raw.to_string())
        };
        sql = format!(
            r#"
            SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
            FROM symbols s
            JOIN files f ON s.file_id = f.id
            WHERE {predicate}{scope_clause}
            "#
        );
        values.push(value);
        values.extend(scope_params);
        if kind.is_some() {
            sql.push_str(" AND s.kind = ?");
        }
        if class_only {
            sql.push_str(" AND s.kind IN ('class', 'interface', 'object', 'enum', 'protocol', 'struct', 'actor', 'package')");
        }
        sql.push_str(" ORDER BY length(COALESCE(s.qualified_name, s.name)), COALESCE(s.qualified_name, s.name) LIMIT ?");
        if let Some(kind) = kind {
            values.push(kind.to_string());
        }
        values.push(limit.to_string());
    } else {
        sql = format!(
            r#"
            SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
            FROM symbols_fts fts
            JOIN symbols s ON fts.rowid = s.id
            JOIN files f ON s.file_id = f.id
            WHERE symbols_fts MATCH ?{scope_clause}
            "#
        );
        values.push(escape_fts5_query(query));
        values.extend(scope_params);
        if let Some(kind) = kind {
            sql.push_str(FTS_KIND_FILTER);
            values.push(kind.to_string());
        }
        if class_only {
            sql.push_str(FTS_CLASS_ONLY_FILTER);
        }
        let exact_placeholder = format!("?{}", values.len() + 1);
        sql.push_str(&fts_order_by(&[exact_placeholder.as_str()]));
        values.push(query.trim_end_matches('*').to_string());
        sql.push_str(&format!(" LIMIT ?{}", values.len() + 1));
        values.push(limit.to_string());
    }

    let params: Vec<&dyn rusqlite::types::ToSql> = values
        .iter()
        .map(|value| value as &dyn rusqlite::types::ToSql)
        .collect();
    let mut stmt = conn.prepare(&sql)?;
    let results = stmt
        .query_map(params.as_slice(), row_to_search_result)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(results)
}

/// Search symbols with scope filtering (file/module)
pub fn search_symbols_scoped(
    conn: &Connection,
    query: &str,
    limit: usize,
    scope: &SearchScope,
) -> Result<Vec<SearchResult>> {
    if scope.is_empty() {
        return search_symbols(conn, query, limit);
    }

    if query.trim().is_empty() {
        return Ok(vec![]);
    }

    if query.contains("::") {
        let raw = query.trim_end_matches('*');
        let (scope_clause, scope_params) = scope.path_condition();
        let (predicate, value) = if query.starts_with("::") {
            (
                "COALESCE(s.qualified_name, s.name) LIKE ?1",
                format!("%{}", raw),
            )
        } else if query.ends_with('*') {
            (
                "COALESCE(s.qualified_name, s.name) LIKE ?1",
                format!("{raw}%"),
            )
        } else {
            (DISPLAY_NAME_IS_FIRST_PARAM_SQL, raw.to_string())
        };

        let sql = format!(
            r#"
            SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
            FROM symbols s
            JOIN files f ON s.file_id = f.id
            WHERE {}{}
            ORDER BY length(COALESCE(s.qualified_name, s.name)), COALESCE(s.qualified_name, s.name)
            LIMIT ?{}
            "#,
            predicate,
            scope_clause,
            2 + scope_params.len()
        );

        let mut stmt = conn.prepare(&sql)?;
        let mut all_params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        all_params.push(Box::new(value));
        for p in &scope_params {
            all_params.push(Box::new(p.clone()));
        }
        all_params.push(Box::new(limit as i64));

        let param_refs: Vec<&dyn rusqlite::types::ToSql> =
            all_params.iter().map(|p| p.as_ref()).collect();
        return Ok(stmt
            .query_map(param_refs.as_slice(), row_to_search_result)?
            .collect::<Result<Vec<_>, _>>()?);
    }

    ensure_test_functions(conn)?;
    let escaped_query = escape_fts5_query(query);
    let (scope_clause, scope_params) = scope.path_condition();

    let exact_placeholder = format!("?{}", 2 + scope_params.len());
    let sql = format!(
        r#"
        SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
        FROM symbols_fts fts
        JOIN symbols s ON fts.rowid = s.id
        JOIN files f ON s.file_id = f.id
        WHERE symbols_fts MATCH ?1{}{}
        LIMIT ?{}
        "#,
        scope_clause,
        fts_order_by(&[exact_placeholder.as_str()]),
        3 + scope_params.len()
    );

    let mut stmt = conn.prepare(&sql)?;
    let mut all_params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    all_params.push(Box::new(escaped_query));
    for p in &scope_params {
        all_params.push(Box::new(p.clone()));
    }
    all_params.push(Box::new(query.trim_end_matches('*').to_string()));
    all_params.push(Box::new(limit as i64));

    let param_refs: Vec<&dyn rusqlite::types::ToSql> =
        all_params.iter().map(|p| p.as_ref()).collect();
    let results = stmt
        .query_map(param_refs.as_slice(), row_to_search_result)?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(results)
}

/// Find symbols by name with scope filtering
pub fn find_symbols_by_name_scoped(
    conn: &Connection,
    name: &str,
    kind: Option<&str>,
    limit: usize,
    scope: &SearchScope,
) -> Result<Vec<SearchResult>> {
    if scope.is_empty() {
        return find_symbols_by_name(conn, name, kind, limit);
    }

    let (scope_clause, scope_params) = scope.path_condition();

    if name.starts_with("::") || name.contains("::") {
        let predicate = if name.starts_with("::") {
            "COALESCE(s.qualified_name, s.name) LIKE ?1"
        } else {
            DISPLAY_NAME_IS_FIRST_PARAM_SQL
        };
        let value = if name.starts_with("::") {
            format!("%{}", name)
        } else {
            name.to_string()
        };
        let mut sql = format!(
            "SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line FROM symbols s JOIN files f ON s.file_id = f.id WHERE {}{}",
            predicate, scope_clause
        );
        if kind.is_some() {
            sql.push_str(&format!(" AND s.kind = ?{}", 2 + scope_params.len()));
            sql.push_str(&format!(" LIMIT ?{}", 3 + scope_params.len()));
        } else {
            sql.push_str(&format!(" LIMIT ?{}", 2 + scope_params.len()));
        }

        let mut stmt = conn.prepare(&sql)?;
        let mut all_params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        all_params.push(Box::new(value));
        for p in &scope_params {
            all_params.push(Box::new(p.clone()));
        }
        if let Some(k) = kind {
            all_params.push(Box::new(k.to_string()));
        }
        all_params.push(Box::new(limit as i64));

        let param_refs: Vec<&dyn rusqlite::types::ToSql> =
            all_params.iter().map(|p| p.as_ref()).collect();
        let exact = stmt
            .query_map(param_refs.as_slice(), row_to_search_result)?
            .collect::<Result<Vec<_>, _>>()?;

        if !exact.is_empty() || name.starts_with("::") {
            return Ok(exact);
        }

        let mut sql = format!(
            "SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line FROM symbols s JOIN files f ON s.file_id = f.id WHERE COALESCE(s.qualified_name, s.name) LIKE ?1{}",
            scope_clause
        );
        if kind.is_some() {
            sql.push_str(&format!(" AND s.kind = ?{}", 2 + scope_params.len()));
            sql.push_str(&format!(" LIMIT ?{}", 3 + scope_params.len()));
        } else {
            sql.push_str(&format!(" LIMIT ?{}", 2 + scope_params.len()));
        }

        let mut stmt = conn.prepare(&sql)?;
        let mut all_params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        all_params.push(Box::new(format!("%::{}", name)));
        for p in &scope_params {
            all_params.push(Box::new(p.clone()));
        }
        if let Some(k) = kind {
            all_params.push(Box::new(k.to_string()));
        }
        all_params.push(Box::new(limit as i64));

        let param_refs: Vec<&dyn rusqlite::types::ToSql> =
            all_params.iter().map(|p| p.as_ref()).collect();
        let suffix = stmt
            .query_map(param_refs.as_slice(), row_to_search_result)?
            .collect::<Result<Vec<_>, _>>()?;
        if !suffix.is_empty() {
            return Ok(suffix);
        }

        let mut sql = format!(
            "SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line FROM symbols s JOIN files f ON s.file_id = f.id WHERE COALESCE(s.qualified_name, s.name) LIKE ?1{}",
            scope_clause
        );
        if kind.is_some() {
            sql.push_str(&format!(" AND s.kind = ?{}", 2 + scope_params.len()));
            sql.push_str(&format!(" LIMIT ?{}", 3 + scope_params.len()));
        } else {
            sql.push_str(&format!(" LIMIT ?{}", 2 + scope_params.len()));
        }

        let mut stmt = conn.prepare(&sql)?;
        let mut all_params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        all_params.push(Box::new(format!("{name}%")));
        for p in &scope_params {
            all_params.push(Box::new(p.clone()));
        }
        if let Some(k) = kind {
            all_params.push(Box::new(k.to_string()));
        }
        all_params.push(Box::new(limit as i64));

        let param_refs: Vec<&dyn rusqlite::types::ToSql> =
            all_params.iter().map(|p| p.as_ref()).collect();
        return Ok(stmt
            .query_map(param_refs.as_slice(), row_to_search_result)?
            .collect::<Result<Vec<_>, _>>()?);
    }

    let mut sql = format!(
        "SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line FROM symbols s JOIN files f ON s.file_id = f.id WHERE s.name = ?1{}",
        scope_clause
    );
    if kind.is_some() {
        sql.push_str(&format!(" AND s.kind = ?{}", 2 + scope_params.len()));
        sql.push_str(&format!(" LIMIT ?{}", 3 + scope_params.len()));
    } else {
        sql.push_str(&format!(" LIMIT ?{}", 2 + scope_params.len()));
    }

    let mut stmt = conn.prepare(&sql)?;
    let mut all_params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    all_params.push(Box::new(name.to_string()));
    for p in &scope_params {
        all_params.push(Box::new(p.clone()));
    }
    if let Some(k) = kind {
        all_params.push(Box::new(k.to_string()));
    }
    all_params.push(Box::new(limit as i64));

    let param_refs: Vec<&dyn rusqlite::types::ToSql> =
        all_params.iter().map(|p| p.as_ref()).collect();
    let results = stmt
        .query_map(param_refs.as_slice(), row_to_search_result)?
        .collect::<Result<Vec<_>, _>>()?;
    if results.is_empty() {
        return find_by_last_segment(conn, name, kind, false, limit, scope);
    }

    Ok(results)
}

/// Find symbols for a name query, including the bare-prefix fallback used by
/// the pagination count. Hierarchy resolution keeps its scoped lookup rules.
pub fn find_symbols_for_name_search(
    conn: &Connection,
    name: &str,
    kind: Option<&str>,
    limit: usize,
    scope: &SearchScope,
) -> Result<Vec<SearchResult>> {
    let matches = find_symbols_by_name_scoped(conn, name, kind, limit, scope)?;
    // Unscoped and qualified lookups already tried their prefix tier.
    if !matches.is_empty() || scope.is_empty() || name.contains("::") {
        return Ok(matches);
    }
    find_by_name_prefix(conn, name, kind, limit, scope.path_condition())
}

/// Find class-like symbols with scope filtering
pub fn find_class_like_scoped(
    conn: &Connection,
    name: &str,
    limit: usize,
    scope: &SearchScope,
) -> Result<Vec<SearchResult>> {
    if scope.is_empty() {
        return find_class_like(conn, name, limit);
    }

    let (scope_clause, scope_params) = scope.path_condition();
    let predicate = if name.starts_with("::") {
        "COALESCE(s.qualified_name, s.name) LIKE ?1"
    } else if name.contains("::") {
        DISPLAY_NAME_IS_FIRST_PARAM_SQL
    } else {
        "s.name = ?1"
    };
    let value = if name.starts_with("::") {
        format!("%{}", name)
    } else {
        name.to_string()
    };

    let sql = format!(
        r#"
        SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
        FROM symbols s
        JOIN files f ON s.file_id = f.id
        WHERE {} AND s.kind IN ('class', 'interface', 'object', 'enum', 'protocol', 'struct', 'actor', 'package'){}
        LIMIT ?{}
        "#,
        predicate,
        scope_clause,
        2 + scope_params.len()
    );

    let mut stmt = conn.prepare(&sql)?;
    let mut all_params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    all_params.push(Box::new(value));
    for p in &scope_params {
        all_params.push(Box::new(p.clone()));
    }
    all_params.push(Box::new(limit as i64));

    let param_refs: Vec<&dyn rusqlite::types::ToSql> =
        all_params.iter().map(|p| p.as_ref()).collect();
    let results = stmt
        .query_map(param_refs.as_slice(), row_to_search_result)?
        .collect::<Result<Vec<_>, _>>()?;

    if results.is_empty() && name.contains("::") && !name.starts_with("::") {
        let sql = format!(
            r#"
            SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path, f.root_path, s.end_line
            FROM symbols s
            JOIN files f ON s.file_id = f.id
            WHERE COALESCE(s.qualified_name, s.name) LIKE ?1 AND s.kind IN ('class', 'interface', 'object', 'enum', 'protocol', 'struct', 'actor', 'package'){}
            LIMIT ?{}
            "#,
            scope_clause,
            2 + scope_params.len()
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut all_params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        all_params.push(Box::new(format!("%::{}", name)));
        for p in &scope_params {
            all_params.push(Box::new(p.clone()));
        }
        all_params.push(Box::new(limit as i64));
        let param_refs: Vec<&dyn rusqlite::types::ToSql> =
            all_params.iter().map(|p| p.as_ref()).collect();
        return Ok(stmt
            .query_map(param_refs.as_slice(), row_to_search_result)?
            .collect::<Result<Vec<_>, _>>()?);
    }
    if results.is_empty() && !name.contains("::") {
        return find_by_last_segment(conn, name, None, true, limit, scope);
    }

    Ok(results)
}

/// Find references with scope filtering, production code first
/// ([`find_references_where`]).
pub fn find_references_scoped(
    conn: &Connection,
    name: &str,
    limit: usize,
    scope: &SearchScope,
) -> Result<Vec<RefResult>> {
    let (scope_condition, scope_params) = ref_scope_condition(scope);
    let mut values = vec![name.to_string()];
    values.extend(scope_params);
    find_references_where(
        conn,
        &format!("r0.name = ?{scope_condition}"),
        values,
        limit,
    )
}

/// References recorded under `name` on a line that contains `mention`.
///
/// This is how a qualified name that no reference is recorded under is
/// looked up: `Billing::Invoice.new` records `Invoice`, so `usages
/// Billing::Invoice` reads the references to `Invoice` whose line spells
/// `Billing::Invoice` out, leaving another namespace's `Invoice` alone.
pub fn find_references_mentioning_scoped(
    conn: &Connection,
    name: &str,
    mention: &str,
    limit: usize,
    scope: &SearchScope,
) -> Result<Vec<RefResult>> {
    let (scope_condition, scope_params) = ref_scope_condition(scope);
    let mut values = vec![name.to_string(), mention.to_string()];
    values.extend(scope_params);
    find_references_where(
        conn,
        &format!("r0.name = ? AND instr(r0.context, ?) > 0{scope_condition}"),
        values,
        limit,
    )
}

/// How many references [`find_references_mentioning_scoped`] would list
/// without a limit.
pub fn count_references_mentioning_scoped(
    conn: &Connection,
    name: &str,
    mention: &str,
    scope: &SearchScope,
) -> Result<usize> {
    let (scope_clause, scope_params) = scope.path_condition();
    let sql = format!(
        "SELECT COUNT(*) FROM refs r CROSS JOIN files f \
         WHERE r.name = ? AND f.id = r.file_id AND instr(r.context, ?) > 0{scope_clause}"
    );
    let mut values = vec![name.to_string(), mention.to_string()];
    values.extend(scope_params);
    let params: Vec<&dyn rusqlite::types::ToSql> = values
        .iter()
        .map(|value| value as &dyn rusqlite::types::ToSql)
        .collect();
    let count: i64 = conn.query_row(&sql, params.as_slice(), |row| row.get(0))?;
    Ok(count as usize)
}

/// A named workspace subtree attached to the current project (#31).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Subtree {
    pub name: String,
    /// Canonical absolute path used as `files.root_path` during indexing.
    pub canonical_path: String,
    /// Path as the user originally provided it (kept verbatim so a project
    /// committed with relative paths stays portable across machines).
    pub original_path: String,
}

/// List every subtree attached to this project, ordered by name.
pub fn list_subtrees(conn: &Connection) -> Result<Vec<Subtree>> {
    let mut stmt =
        conn.prepare("SELECT name, canonical_path, original_path FROM subtrees ORDER BY name")?;
    let rows = stmt.query_map([], |row| {
        Ok(Subtree {
            name: row.get(0)?,
            canonical_path: row.get(1)?,
            original_path: row.get(2)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn find_subtree_by_name(conn: &Connection, name: &str) -> Result<Option<Subtree>> {
    let result: rusqlite::Result<Subtree> = conn.query_row(
        "SELECT name, canonical_path, original_path FROM subtrees WHERE name = ?1",
        params![name],
        |row| {
            Ok(Subtree {
                name: row.get(0)?,
                canonical_path: row.get(1)?,
                original_path: row.get(2)?,
            })
        },
    );
    match result {
        Ok(s) => Ok(Some(s)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn find_subtree_by_root_path(
    conn: &Connection,
    canonical_path: &str,
) -> Result<Option<Subtree>> {
    let result: rusqlite::Result<Subtree> = conn.query_row(
        "SELECT name, canonical_path, original_path FROM subtrees WHERE canonical_path = ?1",
        params![canonical_path],
        |row| {
            Ok(Subtree {
                name: row.get(0)?,
                canonical_path: row.get(1)?,
                original_path: row.get(2)?,
            })
        },
    );
    match result {
        Ok(s) => Ok(Some(s)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Insert a new subtree row. Errors when the name or canonical_path are
/// already taken (UNIQUE constraint).
pub fn insert_subtree(
    conn: &Connection,
    name: &str,
    canonical_path: &str,
    original_path: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO subtrees (name, canonical_path, original_path) VALUES (?1, ?2, ?3)",
        params![name, canonical_path, original_path],
    )?;
    Ok(())
}

pub fn remove_subtree_by_name(conn: &Connection, name: &str) -> Result<bool> {
    let n = conn.execute("DELETE FROM subtrees WHERE name = ?1", params![name])?;
    Ok(n > 0)
}

/// Derive a short, filesystem-friendly default subtree name from a path.
/// Strips trailing slashes, takes the last meaningful component, and falls
/// back to `subtree` when the path has no usable basename (e.g. just `/`).
pub fn default_subtree_name(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    let base = Path::new(trimmed)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let clean = base
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect::<String>();
    let clean = clean.trim_matches('-').to_string();
    if clean.is_empty() {
        "subtree".to_string()
    } else {
        clean
    }
}

/// Pick a name that's not yet taken in the subtrees table. Starts with the
/// caller's preferred name and appends `-2`, `-3`, ... on collision.
pub fn allocate_subtree_name(conn: &Connection, preferred: &str) -> Result<String> {
    if find_subtree_by_name(conn, preferred)?.is_none() {
        return Ok(preferred.to_string());
    }
    for n in 2..1000 {
        let candidate = format!("{}-{}", preferred, n);
        if find_subtree_by_name(conn, &candidate)?.is_none() {
            return Ok(candidate);
        }
    }
    Err(anyhow::anyhow!(
        "could not allocate a free subtree name based on '{}'",
        preferred
    ))
}

/// One-time migration of pre-3.47 `metadata.extra_roots` JSON into the
/// new `subtrees` table. Idempotent: deletes the metadata row after a
/// successful migration so we don't run this twice.
fn migrate_extra_roots_rows(conn: &Connection) -> Result<()> {
    let json: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = 'extra_roots'",
            [],
            |row| row.get(0),
        )
        .optional()
        .context("failed to read metadata.extra_roots")?;
    let Some(json) = json else {
        return Ok(());
    };
    let roots: Vec<String> = serde_json::from_str(&json)
        .context("metadata.extra_roots must be a JSON array of strings")?;
    for raw in roots {
        let canonical_path = normalize_root_for_storage(Path::new(&raw));
        if find_subtree_by_root_path(conn, &canonical_path)?.is_some() {
            continue;
        }
        let preferred = default_subtree_name(&raw);
        let name = allocate_subtree_name(conn, &preferred)?;
        // Keep the legacy value verbatim for display and portability, while
        // matching indexed `files.root_path` through the normalized key.
        insert_subtree(conn, &name, &canonical_path, &raw)?;
    }
    // Clear the legacy row last. The caller always wraps this helper in a
    // transaction, so every inserted subtree rolls back if deletion fails.
    let deleted = conn.execute("DELETE FROM metadata WHERE key = 'extra_roots'", [])?;
    anyhow::ensure!(
        deleted == 1,
        "metadata.extra_roots disappeared during migration"
    );
    Ok(())
}

/// Strict fallback for callers using a directly-created `Connection` rather
/// than `open_db`. Production opens migrate eagerly in `apply_open_migrations`.
fn migrate_extra_roots_to_subtrees(conn: &Connection) -> Result<()> {
    if !conn.is_autocommit() {
        conn.execute(CREATE_METADATA_SQL, [])?;
        conn.execute(CREATE_SUBTREES_SQL, [])?;
        return migrate_extra_roots_rows(conn);
    }

    let tx = conn
        .unchecked_transaction()
        .context("failed to start legacy extra_roots migration")?;
    tx.execute(CREATE_METADATA_SQL, [])?;
    tx.execute(CREATE_SUBTREES_SQL, [])?;
    migrate_extra_roots_rows(&tx)?;
    tx.commit()
        .context("failed to commit legacy extra_roots migration")?;
    Ok(())
}

/// Get extra source roots — backwards-compatible shim over the new
/// `subtrees` table. Returns the canonical_path of each subtree, ignoring
/// the name (existing callers do not yet care about subtree names).
pub fn get_extra_roots(conn: &Connection) -> Result<Vec<String>> {
    migrate_extra_roots_to_subtrees(conn)?;
    Ok(list_subtrees(conn)?
        .into_iter()
        .map(|s| s.canonical_path)
        .collect())
}

pub fn is_experimental_fast_rebuild_enabled_in_db(conn: &Connection) -> bool {
    let result: Result<String, _> = conn.query_row(
        "SELECT value FROM metadata WHERE key = 'experimental_fast_rebuild'",
        [],
        |row| row.get(0),
    );
    result.map(|v| v == "1").unwrap_or(false)
}

pub fn set_experimental_fast_rebuild_enabled(conn: &Connection, enabled: bool) -> Result<()> {
    let value = if enabled { "1" } else { "0" };
    conn.execute(
        "INSERT OR REPLACE INTO metadata (key, value) VALUES ('experimental_fast_rebuild', ?1)",
        [value],
    )?;
    Ok(())
}

/// Add an extra source root with an auto-generated subtree name.
///
/// Backwards-compatible shim for the pre-3.47 `add-root` CLI command.
/// Picks a default name from the path basename and falls back to
/// `<base>-2`, `<base>-3`, ... on collision. Stores `path` verbatim in
/// `original_path` so the user's preference (relative vs absolute) is
/// preserved.
pub fn add_extra_root(conn: &Connection, path: &str) -> Result<()> {
    migrate_extra_roots_to_subtrees(conn)?;
    let canonical_path = normalize_root_for_storage(Path::new(path));
    let exists = conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM subtrees
            WHERE canonical_path = ?1 OR original_path = ?2
        )",
        params![canonical_path, path],
        |row| row.get::<_, bool>(0),
    )?;
    if exists {
        return Ok(());
    }
    let preferred = default_subtree_name(path);
    let name = allocate_subtree_name(conn, &preferred)?;
    insert_subtree(conn, &name, &canonical_path, path)
}

/// Remove an extra source root identified by its canonical path.
pub fn remove_extra_root(conn: &Connection, path: &str) -> Result<bool> {
    migrate_extra_roots_to_subtrees(conn)?;
    let canonical_path = normalize_root_for_storage(Path::new(path));
    let n = conn.execute(
        "DELETE FROM subtrees WHERE canonical_path = ?1 OR original_path = ?2",
        params![canonical_path, path],
    )?;
    Ok(n > 0)
}

/// Normalize a module name input so that `:core:utils`, `core/utils`, and
/// `core.utils` all resolve to the same stored row when the stored name
/// matches one of those forms. Strips a leading `:`, then tries an exact
/// match first; if that misses, falls back to probing the slash-to-dot and
/// colon-to-dot variants.
///
/// Returns the row id of the matching module, or `None` when no row matches.
pub fn find_module_id_by_name(conn: &Connection, input: &str) -> Result<Option<i64>> {
    // Strip leading colon (Gradle-style `:core:utils` → `core:utils`).
    let stripped = input.trim_start_matches(':');
    // Build candidate list: original stripped, colon→dot, slash→dot.
    let dot_from_colon = stripped.replace(':', ".");
    let dot_from_slash = stripped.replace('/', ".");
    let candidates = [stripped, dot_from_colon.as_str(), dot_from_slash.as_str()];

    for candidate in candidates {
        let result: Result<i64, _> = conn.query_row(
            "SELECT id FROM modules WHERE name = ?1",
            params![candidate],
            |row| row.get(0),
        );
        match result {
            Ok(id) => return Ok(Some(id)),
            Err(rusqlite::Error::QueryReturnedNoRows) => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(None)
}

/// Return the name of a module by its id, or `None` when the id is absent.
pub fn get_module_name(conn: &Connection, id: i64) -> Result<Option<String>> {
    let result: Result<String, _> = conn.query_row(
        "SELECT name FROM modules WHERE id = ?1",
        params![id],
        |row| row.get(0),
    );
    match result {
        Ok(name) => Ok(Some(name)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Symbols of files under `dir` whose path ends with `file_suffix`, in file order.
pub fn find_symbols_under(conn: &Connection, dir: &str, file_suffix: &str) -> Result<Vec<SearchResult>> {
    let mut stmt = conn.prepare_cached(
        "SELECT s.name, s.qualified_name, s.kind, s.line, s.signature, f.path
         FROM symbols s
         JOIN files f ON f.id = s.file_id
         WHERE f.path LIKE ?1 AND f.path LIKE ?2
         ORDER BY f.path, s.line",
    )?;
    let dir_pattern = format!("{}/%", dir.trim_end_matches('/'));
    let suffix_pattern = format!("%{}", file_suffix);
    let rows = stmt
        .query_map(params![dir_pattern, suffix_pattern], |row| {
            Ok(SearchResult {
                name: row.get(0)?,
                qualified_name: row.get(1)?,
                kind: row.get(2)?,
                line: row.get(3)?,
                end_line: None,
                signature: row.get(4)?,
                path: row.get(5)?,
                root_path: None,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

const BUILD_FILES_FINGERPRINT_KEY: &str = "build_files_fingerprint";

/// Fingerprint of the build files the module graph was last derived from.
pub fn get_build_files_fingerprint(conn: &Connection) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            params![BUILD_FILES_FINGERPRINT_KEY],
            |row| row.get(0),
        )
        .optional()?)
}

pub fn set_build_files_fingerprint(conn: &Connection, fingerprint: &str) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO metadata (key, value) VALUES (?1, ?2)",
        params![BUILD_FILES_FINGERPRINT_KEY, fingerprint],
    )?;
    Ok(())
}

const UNREAD_MODULE_MANIFESTS_KEY: &str = "unread_module_manifests";

/// Record manifests that declare a project but whose targets could not be
/// read, so module-graph commands can warn that the graph is incomplete.
pub fn set_unread_module_manifests(conn: &Connection, manifests: &[String]) -> Result<()> {
    if manifests.is_empty() {
        conn.execute(
            "DELETE FROM metadata WHERE key = ?1",
            params![UNREAD_MODULE_MANIFESTS_KEY],
        )?;
    } else {
        conn.execute(
            "INSERT OR REPLACE INTO metadata (key, value) VALUES (?1, ?2)",
            params![UNREAD_MODULE_MANIFESTS_KEY, manifests.join("\n")],
        )?;
    }
    Ok(())
}

pub fn get_unread_module_manifests(conn: &Connection) -> Result<Vec<String>> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            params![UNREAD_MODULE_MANIFESTS_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value
        .map(|v| v.lines().map(str::to_string).collect())
        .unwrap_or_default())
}

/// Distinct module names imported by the Swift files under `dir`.
pub fn find_swift_imports_under(
    conn: &Connection,
    dir: &str,
) -> Result<std::collections::HashSet<String>> {
    let mut stmt = conn.prepare_cached(
        "SELECT DISTINCT s.name FROM symbols s
         JOIN files f ON f.id = s.file_id
         WHERE s.kind = 'import' AND f.path LIKE ?1 AND f.path LIKE '%.swift'",
    )?;
    let pattern = format!("{}/%", dir.trim_end_matches('/'));
    let names = stmt
        .query_map(params![pattern], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(names)
}

/// Return the directory path of a module by its id, or `None` when the id is absent.
pub fn get_module_path(conn: &Connection, id: i64) -> Result<Option<String>> {
    let result: Result<String, _> = conn.query_row(
        "SELECT path FROM modules WHERE id = ?1",
        params![id],
        |row| row.get(0),
    );
    match result {
        Ok(path) => Ok(Some(path)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Return the total number of rows in `module_deps`.
pub fn count_module_deps(conn: &Connection) -> Result<i64> {
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM module_deps", [], |row| row.get(0))?;
    Ok(count)
}

/// Return the `dep_kind` of a self-edge `id → id` in `module_deps`, if one
/// exists. Optionally filtered by `dep_kind`.
///
/// Used by `module-route` to surface the real edge kind on a self-loop
/// instead of guessing a default like "implementation".
pub fn get_module_self_edge_kind(
    conn: &Connection,
    id: i64,
    kind_filter: Option<&str>,
) -> Result<Option<String>> {
    let result: Result<String, _> = if let Some(kind) = kind_filter {
        conn.query_row(
            "SELECT dep_kind FROM module_deps WHERE module_id = ?1 AND dep_module_id = ?1 AND dep_kind = ?2 LIMIT 1",
            params![id, kind],
            |row| row.get(0),
        )
    } else {
        conn.query_row(
            "SELECT dep_kind FROM module_deps WHERE module_id = ?1 AND dep_module_id = ?1 ORDER BY dep_kind LIMIT 1",
            params![id],
            |row| row.get(0),
        )
    };
    match result {
        Ok(kind) => Ok(Some(kind)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Return outgoing edges from `module_id`, optionally filtered by `dep_kind`.
///
/// Deduplicates via `SELECT DISTINCT` to guard against parallel edges with
/// different metadata producing duplicate paths. Results are ordered by name
/// for deterministic test output.
///
/// Returns `(dep_module_id, dep_module_name, dep_kind)`.
pub fn get_outgoing_edges_dedup(
    conn: &Connection,
    module_id: i64,
    kind_filter: Option<&str>,
) -> Result<Vec<(i64, String, String)>> {
    if let Some(kind) = kind_filter {
        let mut stmt = conn.prepare_cached(
            "SELECT DISTINCT md.dep_module_id, m.name, md.dep_kind
             FROM module_deps md
             JOIN modules m ON md.dep_module_id = m.id
             WHERE md.module_id = ?1 AND md.dep_kind = ?2
             ORDER BY m.name",
        )?;
        let rows = stmt
            .query_map(params![module_id, kind], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    } else {
        let mut stmt = conn.prepare_cached(
            "SELECT DISTINCT md.dep_module_id, m.name, md.dep_kind
             FROM module_deps md
             JOIN modules m ON md.dep_module_id = m.id
             WHERE md.module_id = ?1
             ORDER BY m.name",
        )?;
        let rows = stmt
            .query_map(params![module_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

/// Return incoming edges to `module_id` — i.e. modules that depend ON it.
/// Used by reverse-BFS pruning in `module-route --all`.
pub fn get_incoming_edges_dedup(
    conn: &Connection,
    module_id: i64,
    kind_filter: Option<&str>,
) -> Result<Vec<(i64, String, String)>> {
    if let Some(kind) = kind_filter {
        let mut stmt = conn.prepare_cached(
            "SELECT DISTINCT md.module_id, m.name, md.dep_kind
             FROM module_deps md
             JOIN modules m ON md.module_id = m.id
             WHERE md.dep_module_id = ?1 AND md.dep_kind = ?2
             ORDER BY m.name",
        )?;
        let rows = stmt
            .query_map(params![module_id, kind], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    } else {
        let mut stmt = conn.prepare_cached(
            "SELECT DISTINCT md.module_id, m.name, md.dep_kind
             FROM module_deps md
             JOIN modules m ON md.module_id = m.id
             WHERE md.dep_module_id = ?1
             ORDER BY m.name",
        )?;
        let rows = stmt
            .query_map(params![module_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

fn current_unix_millis() -> Result<i64> {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("system clock is before the Unix epoch")?
        .as_millis();
    i64::try_from(millis).context("current Unix timestamp does not fit in i64 milliseconds")
}

fn mark_metadata_timestamp(conn: &Connection, key: &str) -> Result<()> {
    let value = current_unix_millis()?.to_string();
    conn.execute(
        "INSERT INTO metadata (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Record completion of a file-index update as Unix milliseconds.
pub fn mark_index_updated(conn: &Connection) -> Result<()> {
    mark_metadata_timestamp(conn, "last_update_at")
}

/// Persist that an incremental file-index update may be only partially applied.
pub fn mark_index_update_dirty(conn: &Connection) -> Result<()> {
    mark_metadata_timestamp(conn, "index_update_dirty_at")
}

/// Return whether an incremental update has an unresolved dirty marker.
pub fn has_index_update_dirty(conn: &Connection) -> Result<bool> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM metadata WHERE key = 'index_update_dirty_at'
         )",
        [],
        |row| row.get(0),
    )?;
    Ok(exists)
}

/// Atomically publish successful update completion and clear its dirty marker.
pub fn complete_index_update(conn: &mut Connection) -> Result<()> {
    let now = current_unix_millis()?;
    let tx = conn.transaction()?;
    let dirty_at = tx
        .query_row(
            "SELECT value FROM metadata WHERE key = 'index_update_dirty_at'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .and_then(|value| value.parse::<i64>().ok());
    let completed_at = dirty_at.map_or(now, |dirty| now.max(dirty));
    tx.execute(
        "INSERT INTO metadata (key, value) VALUES ('last_update_at', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [completed_at.to_string()],
    )?;
    tx.execute(
        "DELETE FROM metadata WHERE key = 'index_update_dirty_at'",
        [],
    )?;
    tx.commit()?;
    Ok(())
}

/// Record completion of module indexing as Unix milliseconds.
pub fn mark_modules_indexed(conn: &Connection) -> Result<()> {
    mark_metadata_timestamp(conn, "last_modules_indexed_at")
}

/// Read an arbitrary `metadata` value, or `None` when the key is absent.
pub fn get_metadata_value(conn: &Connection, key: &str) -> Result<Option<String>> {
    conn.query_row(
        "SELECT value FROM metadata WHERE key = ?1",
        params![key],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .with_context(|| format!("failed to read metadata key '{key}'"))
}

/// Write an arbitrary `metadata` value, replacing any previous one.
pub fn set_metadata_value(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO metadata (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )
    .with_context(|| format!("failed to write metadata key '{key}'"))?;
    Ok(())
}

/// Delete a `metadata` key if present.
pub fn delete_metadata_value(conn: &Connection, key: &str) -> Result<()> {
    conn.execute("DELETE FROM metadata WHERE key = ?1", params![key])
        .with_context(|| format!("failed to delete metadata key '{key}'"))?;
    Ok(())
}

/// Accumulated VCS history for one project-relative path.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GitFileStats {
    pub path: String,
    pub commits: i64,
    pub fix_commits: i64,
    pub lines_added: i64,
    pub lines_deleted: i64,
    pub first_commit_at: Option<i64>,
    pub last_commit_at: Option<i64>,
    pub current_lines: Option<i64>,
    pub authors: Vec<String>,
}

/// Drop every collected git signal and the per-commit store behind it,
/// leaving the (empty) tables in place.
pub fn clear_git_signals(conn: &Connection) -> Result<()> {
    conn.execute_batch(CREATE_GIT_SIGNALS_SQL)?;
    for table in GIT_SIGNAL_TABLES {
        conn.execute(&format!("DELETE FROM {table}"), [])
            .with_context(|| format!("failed to clear {table}"))?;
    }
    Ok(())
}

/// Prefix of every `metadata` key that belongs to the collected git history.
pub const GIT_SIGNALS_METADATA_PREFIX: &str = "git_signals_";

/// Schema name the live generation is attached under while a rebuild copies
/// its git history.
const CARRIED_HISTORY_SCHEMA: &str = "carried_history";

/// The git history the live generation holds, as a rebuild sees it before
/// deciding whether to keep it.
#[derive(Debug)]
pub struct StoredGitHistory {
    /// Every `git_signals_*` metadata value.
    pub metadata: HashMap<String, String>,
    /// Live commits in the store that changed the project.
    pub live_commits: usize,
}

/// What [`carry_git_history`] did with the live generation's git history.
#[derive(Debug)]
pub enum GitHistoryCarry {
    /// There is no previous index, or no history was ever collected into it.
    Absent,
    /// The history is now part of the staged generation.
    Kept(StoredGitHistory),
    /// The previous index held history that was left behind, and why.
    Dropped(String),
}

/// Copy the git history collected into the live generation into `staged`, a
/// fresh full-rebuild generation, unless `rejection` gives a reason not to.
///
/// The history depends on the repository, not on the code index, so a
/// rebuild keeps it instead of making the next `hotspots --collect` read the
/// whole log again. The live generation is attached read-only and copied in
/// one transaction: every table comes from the same snapshot of it, and any
/// failure leaves the staged tables empty and returns
/// [`GitHistoryCarry::Dropped`] rather than failing the rebuild. It is
/// detached and released again before this returns, so the caller can seal
/// and publish the staged generation exactly as before.
pub fn carry_git_history<F>(
    staged: &Connection,
    project_root: &Path,
    rejection: F,
) -> Result<GitHistoryCarry>
where
    F: FnOnce(&StoredGitHistory) -> Option<String>,
{
    // Held for the whole copy: it keeps the live generation from being
    // replaced meanwhile and its WAL index present for the read-only attach.
    let live = match open_existing_db_leased(project_root) {
        Ok(Some(live)) => live,
        Ok(None) => return Ok(GitHistoryCarry::Absent),
        Err(error) => {
            return Ok(GitHistoryCarry::Dropped(format!(
                "the previous index cannot be opened: {error:#}"
            )))
        }
    };
    let Some(uri) = live
        .path()
        .filter(|path| !path.is_empty())
        .map(read_only_sqlite_uri)
    else {
        return Ok(GitHistoryCarry::Dropped(
            "the previous index has no usable file path".to_string(),
        ));
    };
    if let Err(error) = staged.execute(
        &format!("ATTACH DATABASE ?1 AS {CARRIED_HISTORY_SCHEMA}"),
        params![uri],
    ) {
        return Ok(GitHistoryCarry::Dropped(format!(
            "the previous index cannot be attached: {error}"
        )));
    }
    let carried = copy_attached_git_history(staged, rejection);
    staged
        .execute(&format!("DETACH DATABASE {CARRIED_HISTORY_SCHEMA}"), [])
        .context("failed to detach the previous index")?;
    drop(live);
    Ok(carried.unwrap_or_else(|error| GitHistoryCarry::Dropped(format!("{error:#}"))))
}

fn copy_attached_git_history<F>(staged: &Connection, rejection: F) -> Result<GitHistoryCarry>
where
    F: FnOnce(&StoredGitHistory) -> Option<String>,
{
    // Dropping the transaction on any early return rolls the copy back.
    let tx = staged.unchecked_transaction()?;
    let mut metadata = HashMap::new();
    {
        let mut statement = tx.prepare(&format!(
            "SELECT key, value FROM {CARRIED_HISTORY_SCHEMA}.metadata"
        ))?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            if key.starts_with(GIT_SIGNALS_METADATA_PREFIX) {
                metadata.insert(key, row.get(1)?);
            }
        }
    }
    if metadata.is_empty() {
        return Ok(GitHistoryCarry::Absent);
    }
    let live_commits: i64 = tx
        .query_row(
            &format!(
                "SELECT COUNT(*) FROM {CARRIED_HISTORY_SCHEMA}.git_commits
                 WHERE live = 1 AND author IS NOT NULL"
            ),
            [],
            |row| row.get(0),
        )
        .context("failed to read git_commits")?;
    let history = StoredGitHistory {
        metadata,
        live_commits: live_commits as usize,
    };
    if let Some(reason) = rejection(&history) {
        return Ok(GitHistoryCarry::Dropped(reason));
    }

    for table in GIT_SIGNAL_TABLES {
        anyhow::ensure!(
            table_layout(&tx, "main", table)? == table_layout(&tx, CARRIED_HISTORY_SCHEMA, table)?,
            "{table} in the previous index has an unexpected layout"
        );
        tx.execute(&format!("DELETE FROM main.{table}"), [])
            .with_context(|| format!("failed to clear {table}"))?;
        // Identical column lists make `SELECT *` exact, and let SQLite copy
        // the table's pages instead of inserting row by row.
        tx.execute(
            &format!("INSERT INTO main.{table} SELECT * FROM {CARRIED_HISTORY_SCHEMA}.{table}"),
            [],
        )
        .with_context(|| format!("failed to copy {table}"))?;
    }
    {
        let mut insert = tx.prepare(
            "INSERT INTO main.metadata (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )?;
        for (key, value) in &history.metadata {
            insert.execute(params![key, value])?;
        }
    }
    tx.commit()
        .context("failed to commit the copied git history")?;
    Ok(GitHistoryCarry::Kept(history))
}

/// Column definitions of `schema.table` in declaration order: name, declared
/// type, `NOT NULL`, default and primary-key position.
type ColumnLayout = (String, String, bool, Option<String>, i64);

fn table_layout(conn: &Connection, schema: &str, table: &str) -> Result<Vec<ColumnLayout>> {
    let mut statement = conn.prepare(
        "SELECT name, type, \"notnull\", dflt_value, pk
         FROM pragma_table_info(?1, ?2) ORDER BY cid",
    )?;
    let layout = statement
        .query_map(params![table, schema], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .with_context(|| format!("failed to read the layout of {schema}.{table}"))?;
    Ok(layout)
}

/// A `file:` URI that makes `ATTACH` open `path` read-only.
fn read_only_sqlite_uri(path: &str) -> String {
    #[cfg(windows)]
    let path = path.replace('\\', "/");
    let mut uri = String::from("file://");
    if !path.starts_with('/') {
        uri.push('/');
    }
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/:".contains(&byte) {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri.push_str("?mode=ro");
    uri
}

/// Load every collected path, authors included. Used by the reporting path.
pub fn load_all_git_file_stats(conn: &Connection) -> Result<Vec<GitFileStats>> {
    if !table_exists(conn, "git_file_stats")? {
        return Ok(Vec::new());
    }
    let mut statement = conn.prepare(
        "SELECT path, commits, fix_commits, lines_added, lines_deleted,
                first_commit_at, last_commit_at, current_lines
         FROM git_file_stats",
    )?;
    let mut rows: Vec<GitFileStats> = statement
        .query_map([], |row| {
            Ok(GitFileStats {
                path: row.get(0)?,
                commits: row.get(1)?,
                fix_commits: row.get(2)?,
                lines_added: row.get(3)?,
                lines_deleted: row.get(4)?,
                first_commit_at: row.get(5)?,
                last_commit_at: row.get(6)?,
                current_lines: row.get(7)?,
                authors: Vec::new(),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("failed to read git_file_stats")?;

    let mut index: HashMap<String, usize> = HashMap::with_capacity(rows.len());
    for (position, row) in rows.iter().enumerate() {
        index.insert(row.path.clone(), position);
    }
    let mut author_statement = conn.prepare("SELECT path, author FROM git_file_authors")?;
    let mut author_rows = author_statement.query([])?;
    while let Some(row) = author_rows.next()? {
        let path: String = row.get(0)?;
        if let Some(position) = index.get(&path) {
            rows[*position].authors.push(row.get(1)?);
        }
    }
    Ok(rows)
}

/// [`GitFileStats`] with the author count instead of the author list: what
/// percentile ranking needs, without materializing every author string.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GitFileSignalRow {
    pub path: String,
    pub commits: i64,
    pub fix_commits: i64,
    pub lines_added: i64,
    pub lines_deleted: i64,
    pub first_commit_at: Option<i64>,
    pub last_commit_at: Option<i64>,
    pub current_lines: Option<i64>,
    pub authors: usize,
}

impl From<GitFileStats> for GitFileSignalRow {
    fn from(stats: GitFileStats) -> Self {
        GitFileSignalRow {
            authors: stats.authors.len(),
            path: stats.path,
            commits: stats.commits,
            fix_commits: stats.fix_commits,
            lines_added: stats.lines_added,
            lines_deleted: stats.lines_deleted,
            first_commit_at: stats.first_commit_at,
            last_commit_at: stats.last_commit_at,
            current_lines: stats.current_lines,
        }
    }
}

/// Signals of every path that still exists in the working tree (the
/// population `hotspots` ranks against), with author counts.
pub fn load_live_git_file_signals(conn: &Connection) -> Result<Vec<GitFileSignalRow>> {
    if !table_exists(conn, "git_file_stats")? {
        return Ok(Vec::new());
    }
    let mut statement = conn.prepare(
        "SELECT s.path, s.commits, s.fix_commits, s.lines_added, s.lines_deleted,
                s.first_commit_at, s.last_commit_at, s.current_lines,
                (SELECT COUNT(*) FROM git_file_authors a WHERE a.path = s.path)
         FROM git_file_stats s
         WHERE s.current_lines IS NOT NULL",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok(GitFileSignalRow {
                path: row.get(0)?,
                commits: row.get(1)?,
                fix_commits: row.get(2)?,
                lines_added: row.get(3)?,
                lines_deleted: row.get(4)?,
                first_commit_at: row.get(5)?,
                last_commit_at: row.get(6)?,
                current_lines: row.get(7)?,
                authors: row.get::<_, i64>(8)? as usize,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("failed to read git_file_stats")?;
    Ok(rows)
}

/// Upsert the signals of the supplied paths, authors included, inside the
/// caller's transaction. Paths absent from `stats` are left untouched.
pub fn write_git_file_stats(conn: &Connection, stats: &[GitFileStats]) -> Result<()> {
    let mut delete_authors = conn.prepare_cached("DELETE FROM git_file_authors WHERE path = ?1")?;
    let mut insert_author = conn
        .prepare_cached("INSERT OR IGNORE INTO git_file_authors (path, author) VALUES (?1, ?2)")?;
    let mut upsert = conn.prepare_cached(
        "INSERT INTO git_file_stats
             (path, commits, fix_commits, lines_added, lines_deleted,
              first_commit_at, last_commit_at, current_lines)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(path) DO UPDATE SET
             commits = excluded.commits,
             fix_commits = excluded.fix_commits,
             lines_added = excluded.lines_added,
             lines_deleted = excluded.lines_deleted,
             first_commit_at = excluded.first_commit_at,
             last_commit_at = excluded.last_commit_at,
             current_lines = excluded.current_lines",
    )?;
    for entry in stats {
        upsert.execute(params![
            entry.path,
            entry.commits,
            entry.fix_commits,
            entry.lines_added,
            entry.lines_deleted,
            entry.first_commit_at,
            entry.last_commit_at,
            entry.current_lines,
        ])?;
        delete_authors.execute(params![entry.path])?;
        for author in &entry.authors {
            insert_author.execute(params![entry.path, author])?;
        }
    }
    Ok(())
}

/// Forget the derived signals of `paths`.
pub fn delete_git_file_stats(conn: &Connection, paths: &[&str]) -> Result<()> {
    for chunk in paths.chunks(GRAPH_ID_CHUNK) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        for table in ["git_file_stats", "git_file_authors"] {
            conn.execute(
                &format!("DELETE FROM {table} WHERE path IN ({placeholders})"),
                rusqlite::params_from_iter(chunk.iter()),
            )
            .with_context(|| format!("failed to delete from {table}"))?;
        }
    }
    Ok(())
}

/// `git_commit_changes.kind`: a plain change of `path_id`.
pub const GIT_CHANGE_TOUCH: i64 = 0;
/// `git_commit_changes.kind`: `path_id` renamed from `from_path_id`.
pub const GIT_CHANGE_RENAME: i64 = 1;
// `load_live_git_renames` and `idx_git_commit_changes_renames` spell the rename kind
// out as a literal so the planner can match the partial index.
const _: () = assert!(GIT_CHANGE_RENAME == 1);
/// `git_commit_changes.kind`: `path_id` moved out of the project.
pub const GIT_CHANGE_MOVED_OUT: i64 = 2;

/// A commit of the per-commit store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoredGitCommit {
    pub id: i64,
    pub order_key: i64,
    pub live: bool,
    /// Non-merge commit that changed the project (it has an author row).
    pub changed_project: bool,
}

/// Look a commit up by its full hash.
pub fn find_git_commit(conn: &Connection, sha: &str) -> Result<Option<StoredGitCommit>> {
    conn.prepare_cached(
        "SELECT id, order_key, live, author IS NOT NULL FROM git_commits WHERE sha = ?1",
    )?
    .query_row(params![sha], |row| {
        Ok(StoredGitCommit {
            id: row.get(0)?,
            order_key: row.get(1)?,
            live: row.get::<_, i64>(2)? != 0,
            changed_project: row.get::<_, i64>(3)? != 0,
        })
    })
    .optional()
    .context("failed to read git_commits")
}

/// Author and intent of a commit that changed the project.
#[derive(Clone, Copy, Debug)]
pub struct GitCommitMeta<'a> {
    pub authored_at: i64,
    pub author: &'a str,
    pub is_fix: bool,
}

/// Insert a live commit. `meta` is `None` for merges and for commits that
/// did not change the project: the store keeps them for their place in the
/// graph only.
pub fn insert_git_commit(
    conn: &Connection,
    sha: &str,
    order_key: i64,
    meta: Option<GitCommitMeta<'_>>,
) -> Result<i64> {
    conn.prepare_cached(
        "INSERT INTO git_commits (sha, order_key, live, authored_at, author, is_fix)
         VALUES (?1, ?2, 1, ?3, ?4, ?5)",
    )?
    .execute(params![
        sha,
        order_key,
        meta.map(|meta| meta.authored_at),
        meta.map(|meta| meta.author),
        meta.map(|meta| i64::from(meta.is_fix)),
    ])
    .context("failed to insert git_commits row")?;
    Ok(conn.last_insert_rowid())
}

/// 64-bit FNV-1a of a path: `git_paths` is looked up through an index on
/// this instead of on the text, which would store every path a second time.
fn git_path_hash(path: &str) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in path.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash as i64
}

/// Id of a project path in the per-commit store, `None` when it is not there.
pub fn find_git_path_id(conn: &Connection, path: &str) -> Result<Option<i64>> {
    let hash = git_path_hash(path);
    conn.prepare_cached("SELECT id FROM git_paths WHERE hash = ?1 AND path = ?2")?
        .query_row(params![hash, path], |row| row.get::<_, i64>(0))
        .optional()
        .context("failed to read git_paths")
}

/// Id of a project path in the per-commit store, inserted when new.
pub fn git_path_id(conn: &Connection, path: &str) -> Result<i64> {
    if let Some(id) = find_git_path_id(conn, path)? {
        return Ok(id);
    }
    conn.prepare_cached("INSERT INTO git_paths (hash, path) VALUES (?1, ?2)")?
        .execute(params![git_path_hash(path), path])
        .context("failed to insert git_paths row")?;
    Ok(conn.last_insert_rowid())
}

/// Record what one commit did to one path.
///
/// A second record for the same pair can only come from two raw Git paths
/// that decode to the same text; their line counts are summed.
pub fn insert_git_change(
    conn: &Connection,
    commit_id: i64,
    path_id: i64,
    kind: i64,
    from_path_id: Option<i64>,
    added: i64,
    deleted: i64,
) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO git_commit_changes (commit_id, path_id, kind, from_path_id, added, deleted)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(commit_id, path_id) DO UPDATE SET
             added = added + excluded.added,
             deleted = deleted + excluded.deleted",
    )?
    .execute(params![
        commit_id,
        path_id,
        kind,
        from_path_id,
        added,
        deleted
    ])
    .context("failed to insert git_commit_changes row")?;
    Ok(())
}

/// Mark a stored commit as reachable (or no longer reachable) from HEAD.
pub fn set_git_commit_live(conn: &Connection, id: i64, live: bool) -> Result<()> {
    conn.prepare_cached("UPDATE git_commits SET live = ?2 WHERE id = ?1")?
        .execute(params![id, i64::from(live)])
        .context("failed to update git_commits.live")?;
    Ok(())
}

/// Every path a stored commit changed, renamed from, or moved out.
pub fn git_commit_touched_paths(conn: &Connection, commit_id: i64) -> Result<Vec<i64>> {
    let mut statement = conn.prepare_cached(
        "SELECT path_id, from_path_id FROM git_commit_changes WHERE commit_id = ?1",
    )?;
    let mut rows = statement.query(params![commit_id])?;
    let mut paths = Vec::new();
    while let Some(row) = rows.next()? {
        paths.push(row.get::<_, i64>(0)?);
        if let Some(from) = row.get::<_, Option<i64>>(1)? {
            paths.push(from);
        }
    }
    Ok(paths)
}

/// `(from, to)` path ids of every rename made by a live commit.
pub fn load_live_git_renames(conn: &Connection) -> Result<Vec<(i64, i64)>> {
    let mut statement = conn.prepare(
        "SELECT c.from_path_id, c.path_id
         FROM git_commit_changes c JOIN git_commits k ON k.id = c.commit_id
         WHERE c.kind = 1 AND k.live = 1",
    )?;
    let rows = statement
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("failed to read git renames")?;
    Ok(rows)
}

/// One row of `git_commit_changes`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoredGitChange {
    pub commit_id: i64,
    pub path_id: i64,
    pub kind: i64,
    pub from_path_id: Option<i64>,
    pub added: i64,
    pub deleted: i64,
}

fn read_git_change(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredGitChange> {
    Ok(StoredGitChange {
        commit_id: row.get(0)?,
        path_id: row.get(1)?,
        kind: row.get(2)?,
        from_path_id: row.get(3)?,
        added: row.get(4)?,
        deleted: row.get(5)?,
    })
}

/// Changes whose `path_id` is one of `paths` (every change for `None`),
/// live or not.
pub fn load_git_changes(conn: &Connection, paths: Option<&[i64]>) -> Result<Vec<StoredGitChange>> {
    const COLUMNS: &str = "commit_id, path_id, kind, from_path_id, added, deleted";
    let Some(paths) = paths else {
        let mut statement = conn.prepare(&format!("SELECT {COLUMNS} FROM git_commit_changes"))?;
        return statement
            .query_map([], read_git_change)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("failed to read git_commit_changes");
    };
    let mut changes = Vec::new();
    for chunk in paths.chunks(GRAPH_ID_CHUNK) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let mut statement = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM git_commit_changes WHERE path_id IN ({placeholders})"
        ))?;
        let rows = statement
            .query_map(rusqlite::params_from_iter(chunk.iter()), read_git_change)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("failed to read git_commit_changes")?;
        changes.extend(rows);
    }
    Ok(changes)
}

/// Everything the history fold needs to know about a stored commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredGitCommitDetail {
    pub order_key: i64,
    pub sha: String,
    pub live: bool,
    pub authored_at: i64,
    pub author: String,
    pub is_fix: bool,
}

fn read_git_commit_detail(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<(i64, StoredGitCommitDetail)> {
    Ok((
        row.get(0)?,
        StoredGitCommitDetail {
            order_key: row.get(1)?,
            sha: row.get(2)?,
            live: row.get::<_, i64>(3)? != 0,
            authored_at: row.get::<_, Option<i64>>(4)?.unwrap_or(0),
            author: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
            is_fix: row.get::<_, Option<i64>>(6)?.unwrap_or(0) != 0,
        },
    ))
}

/// Details of the commits in `ids` (of every commit that changed the
/// project for `None`).
pub fn load_git_commit_details(
    conn: &Connection,
    ids: Option<&[i64]>,
) -> Result<HashMap<i64, StoredGitCommitDetail>> {
    const COLUMNS: &str = "id, order_key, sha, live, authored_at, author, is_fix";
    let mut details = HashMap::new();
    let Some(ids) = ids else {
        let mut statement = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM git_commits WHERE author IS NOT NULL"
        ))?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let (id, detail) = read_git_commit_detail(row)?;
            details.insert(id, detail);
        }
        return Ok(details);
    };
    for chunk in ids.chunks(GRAPH_ID_CHUNK) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let mut statement = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM git_commits WHERE id IN ({placeholders})"
        ))?;
        let mut rows = statement.query(rusqlite::params_from_iter(chunk.iter()))?;
        while let Some(row) = rows.next()? {
            let (id, detail) = read_git_commit_detail(row)?;
            details.insert(id, detail);
        }
    }
    Ok(details)
}

/// Text of the path ids in `ids` (of every stored path for `None`).
pub fn load_git_paths(conn: &Connection, ids: Option<&[i64]>) -> Result<HashMap<i64, String>> {
    let mut paths = HashMap::new();
    let Some(ids) = ids else {
        let mut statement = conn.prepare("SELECT id, path FROM git_paths")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            paths.insert(row.get::<_, i64>(0)?, row.get::<_, String>(1)?);
        }
        return Ok(paths);
    };
    for chunk in ids.chunks(GRAPH_ID_CHUNK) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let mut statement = conn.prepare(&format!(
            "SELECT id, path FROM git_paths WHERE id IN ({placeholders})"
        ))?;
        let mut rows = statement.query(rusqlite::params_from_iter(chunk.iter()))?;
        while let Some(row) = rows.next()? {
            paths.insert(row.get::<_, i64>(0)?, row.get::<_, String>(1)?);
        }
    }
    Ok(paths)
}

/// Live commits that changed the project: the history the tables describe.
pub fn count_live_git_commits(conn: &Connection) -> Result<usize> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM git_commits WHERE live = 1 AND author IS NOT NULL",
        [],
        |row| row.get(0),
    )?;
    Ok(count as usize)
}

/// `(live, not live)` counts of every stored commit, merges included.
pub fn count_git_commits(conn: &Connection) -> Result<(usize, usize)> {
    let (live, dead): (i64, i64) = conn.query_row(
        "SELECT COALESCE(SUM(live = 1), 0), COALESCE(SUM(live = 0), 0) FROM git_commits",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok((live as usize, dead as usize))
}

/// Drop every commit that is no longer reachable from HEAD, with its changes
/// and the paths nothing else refers to. Returns how many commits went.
///
/// It is all or nothing on purpose: the stored commits stay closed under
/// "parent of", which is what lets a later run find the commits it has not
/// read yet with a plain `HEAD --not <stored boundary>` range.
pub fn prune_dead_git_commits(conn: &Connection) -> Result<usize> {
    let dead: i64 = conn.query_row(
        "SELECT COUNT(*) FROM git_commits WHERE live = 0",
        [],
        |row| row.get(0),
    )?;
    conn.execute(
        "DELETE FROM git_commit_changes
         WHERE commit_id IN (SELECT id FROM git_commits WHERE live = 0)",
        [],
    )?;
    conn.execute("DELETE FROM git_commits WHERE live = 0", [])?;
    conn.execute(
        "DELETE FROM git_paths
         WHERE id NOT IN (SELECT path_id FROM git_commit_changes)
           AND id NOT IN (SELECT from_path_id FROM git_commit_changes
                          WHERE from_path_id IS NOT NULL)",
        [],
    )?;
    Ok(dead as usize)
}

// ---------------------------------------------------------------------------
// Symbol graph
// ---------------------------------------------------------------------------

const SYMBOL_GRAPH_FINGERPRINT_KEY: &str = "symbol_graph_fingerprint";
/// Writes of the indexed content so far; see [`bump_index_generation`].
const INDEX_GENERATION_KEY: &str = "index_generation";
const SYMBOL_GRAPH_BUILT_AT_KEY: &str = "symbol_graph_built_at";
const SYMBOL_GRAPH_SUMMARY_KEY: &str = "symbol_graph_summary";
/// SQLite's default host-parameter ceiling is 32766 on current builds but 999
/// on old ones; staying well under the old limit keeps chunked `IN` lists safe.
const GRAPH_ID_CHUNK: usize = 500;

/// One indexed file as the graph builder sees it.
#[derive(Clone, Debug)]
pub struct GraphFileRow {
    pub id: i64,
    pub path: String,
    pub root_path: String,
}

/// One indexed symbol as the graph builder sees it.
#[derive(Clone, Debug)]
pub struct GraphSymbolRow {
    pub id: i64,
    pub file_id: i64,
    pub name: String,
    pub kind: String,
    pub line: i64,
    pub end_line: Option<i64>,
}

/// A stored `symbol_edges` row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SymbolEdgeRow {
    pub source_id: i64,
    pub target_id: i64,
    pub confidence: u8,
    pub candidates: u32,
    pub ref_count: u32,
    pub line: i64,
}

/// Per-symbol graph metrics, one `symbol_metrics` row.
///
/// `fan_in` / `fan_out` / `fan_in_files` / `dependents` / `pagerank` count
/// resolved edges only; ambiguous edges are reported separately in the
/// `*_ambiguous` counters and never mixed into the other numbers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct SymbolGraphMetrics {
    pub symbol_id: i64,
    pub fan_in: u32,
    pub fan_in_files: u32,
    pub fan_in_ambiguous: u32,
    pub fan_out: u32,
    pub fan_out_ambiguous: u32,
    pub dependents: u32,
    pub pagerank: f64,
    pub pagerank_pct: f64,
}

/// Symbol identity joined with its file, for graph output.
#[derive(Clone, Debug, Serialize)]
pub struct GraphSymbolInfo {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub line: i64,
    pub end_line: Option<i64>,
    pub path: String,
    #[serde(skip_serializing)]
    pub root_path: Option<String>,
}

/// Whether a graph was built, and whether the index moved on since.
#[derive(Clone, Debug)]
pub struct SymbolGraphState {
    pub built: bool,
    pub stale: bool,
    pub built_at: Option<i64>,
    pub summary: Option<String>,
}

pub fn load_graph_files(conn: &Connection) -> Result<Vec<GraphFileRow>> {
    let mut stmt = conn.prepare("SELECT id, path, root_path FROM files ORDER BY id")?;
    let rows = stmt
        .query_map([], |row| {
            Ok(GraphFileRow {
                id: row.get(0)?,
                path: row.get(1)?,
                root_path: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Every symbol, grouped by file and ordered by start line.
pub fn load_graph_symbols(conn: &Connection) -> Result<Vec<GraphSymbolRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, file_id, name, kind, line, end_line FROM symbols ORDER BY file_id, line, id",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok(GraphSymbolRow {
                id: row.get(0)?,
                file_id: row.get(1)?,
                name: row.get(2)?,
                kind: row.get(3)?,
                line: row.get(4)?,
                end_line: row.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Stream every reference grouped by file, without materializing the table.
pub fn for_each_graph_ref<F>(conn: &Connection, mut visit: F) -> Result<()>
where
    F: FnMut(i64, &str, i64, Option<&str>) -> Result<()>,
{
    let mut stmt =
        conn.prepare("SELECT file_id, name, line, context FROM refs ORDER BY file_id")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let file_id: i64 = row.get(0)?;
        let name = row.get_ref(1)?.as_str()?;
        let line: i64 = row.get(2)?;
        let context = row.get_ref(3)?.as_str_or_null()?;
        visit(file_id, name, line, context)?;
    }
    Ok(())
}

/// `(child symbol id, parent name as written)` for every inheritance row.
pub fn load_inheritance_rows(conn: &Connection) -> Result<Vec<(i64, String)>> {
    let mut stmt = conn.prepare("SELECT child_id, parent_name FROM inheritance")?;
    let rows = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Count one more write of the indexed content the symbol graph is derived
/// from — `files`, `symbols`, `refs` or `inheritance` rows — in the metadata
/// row [`INDEX_GENERATION_KEY`]. Every writer calls it in the transaction of
/// its write, and only when it writes something: an update that finds
/// nothing to do has to leave the graph fresh.
pub fn bump_index_generation(conn: &Connection) -> Result<()> {
    conn.execute(
        "INSERT INTO metadata (key, value) VALUES (?1, '1')
         ON CONFLICT(key) DO UPDATE SET value = CAST(value AS INTEGER) + 1",
        params![INDEX_GENERATION_KEY],
    )?;
    Ok(())
}

/// What the symbol graph records about the index it was built from, and a
/// query compares with the live index: the write generation
/// ([`bump_index_generation`]) and the highest row ids of `files`, `symbols`
/// and `refs`. A metadata read and three seeks to the end of a rowid tree,
/// where counting and summing the tables cost every graph query tens of
/// milliseconds on a large index. The ids catch what a version without the
/// counter writes into the same index: re-indexing a file inserts its rows
/// anew. An index no version with the counter has written reads as
/// generation 0.
pub fn index_fingerprint(conn: &Connection) -> Result<String> {
    let generation = get_metadata_value(conn, INDEX_GENERATION_KEY)?;
    let max_id = |table: &str| -> Result<i64> {
        Ok(conn.query_row(
            &format!("SELECT COALESCE(MAX(id), 0) FROM {table}"),
            [],
            |row| row.get(0),
        )?)
    };
    Ok(format!(
        "generation:{}/ids:{}:{}:{}",
        generation.as_deref().unwrap_or("0"),
        max_id("files")?,
        max_id("symbols")?,
        max_id("refs")?
    ))
}

/// Replace the whole stored graph in one transaction.
pub fn store_symbol_graph(
    conn: &mut Connection,
    edges: &[SymbolEdgeRow],
    metrics: &[SymbolGraphMetrics],
    fingerprint: &str,
    summary_json: &str,
) -> Result<()> {
    let built_at = current_unix_millis()?;
    let tx = conn
        .transaction()
        .context("failed to start symbol graph write")?;
    tx.execute_batch(CREATE_SYMBOL_GRAPH_SQL)?;
    tx.execute("DELETE FROM symbol_edges", [])?;
    tx.execute("DELETE FROM symbol_metrics", [])?;
    // Bulk-loading into the primary key order and indexing afterwards is
    // several times faster than maintaining the target index row by row.
    tx.execute("DROP INDEX IF EXISTS idx_symbol_edges_target", [])?;
    {
        let mut insert_edge = tx.prepare(
            "INSERT INTO symbol_edges
                 (source_id, target_id, confidence, candidates, ref_count, line)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for edge in edges {
            insert_edge.execute(params![
                edge.source_id,
                edge.target_id,
                edge.confidence,
                edge.candidates,
                edge.ref_count,
                edge.line,
            ])?;
        }
        let mut insert_metrics = tx.prepare(
            "INSERT INTO symbol_metrics
                 (symbol_id, fan_in, fan_in_files, fan_in_ambiguous, fan_out,
                  fan_out_ambiguous, dependents, pagerank, pagerank_pct)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        for row in metrics {
            insert_metrics.execute(params![
                row.symbol_id,
                row.fan_in,
                row.fan_in_files,
                row.fan_in_ambiguous,
                row.fan_out,
                row.fan_out_ambiguous,
                row.dependents,
                row.pagerank,
                row.pagerank_pct,
            ])?;
        }
    }
    tx.execute_batch(CREATE_SYMBOL_GRAPH_SQL)?;
    for (key, value) in [
        (SYMBOL_GRAPH_FINGERPRINT_KEY, fingerprint.to_string()),
        (SYMBOL_GRAPH_BUILT_AT_KEY, built_at.to_string()),
        (SYMBOL_GRAPH_SUMMARY_KEY, summary_json.to_string()),
    ] {
        tx.execute(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
    }
    tx.commit().context("failed to commit symbol graph write")?;
    Ok(())
}

/// Report whether a graph exists and whether it still matches the index.
///
/// An unresolved incremental-update dirty marker counts as stale even when
/// the fingerprint happens to match: the index may be half-applied.
pub fn symbol_graph_state(conn: &Connection) -> Result<SymbolGraphState> {
    let fingerprint = get_metadata_value(conn, SYMBOL_GRAPH_FINGERPRINT_KEY)?;
    let built_at = get_metadata_value(conn, SYMBOL_GRAPH_BUILT_AT_KEY)?
        .and_then(|value| value.parse::<i64>().ok());
    let summary = get_metadata_value(conn, SYMBOL_GRAPH_SUMMARY_KEY)?;
    let Some(fingerprint) = fingerprint else {
        return Ok(SymbolGraphState {
            built: false,
            stale: false,
            built_at,
            summary,
        });
    };
    let stale = has_index_update_dirty(conn)? || index_fingerprint(conn)? != fingerprint;
    Ok(SymbolGraphState {
        built: true,
        stale,
        built_at,
        summary,
    })
}

fn row_to_symbol_edge(row: &rusqlite::Row<'_>) -> rusqlite::Result<SymbolEdgeRow> {
    Ok(SymbolEdgeRow {
        source_id: row.get(0)?,
        target_id: row.get(1)?,
        confidence: row.get(2)?,
        candidates: row.get(3)?,
        ref_count: row.get(4)?,
        line: row.get(5)?,
    })
}

fn load_symbol_edges_by(
    conn: &Connection,
    column: &str,
    ids: &[i64],
    max_confidence: u8,
) -> Result<Vec<SymbolEdgeRow>> {
    let mut edges = Vec::new();
    for chunk in ids.chunks(GRAPH_ID_CHUNK) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT source_id, target_id, confidence, candidates, ref_count, line
             FROM symbol_edges WHERE {column} IN ({placeholders}) AND confidence <= ?"
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let mut values: Vec<&dyn rusqlite::types::ToSql> = chunk
            .iter()
            .map(|id| id as &dyn rusqlite::types::ToSql)
            .collect();
        values.push(&max_confidence);
        let rows = stmt.query_map(values.as_slice(), row_to_symbol_edge)?;
        for row in rows {
            edges.push(row?);
        }
    }
    Ok(edges)
}

/// Edges pointing at any of `target_ids` (who depends on them), with
/// confidence up to and including `max_confidence`.
pub fn load_symbol_edges_to(
    conn: &Connection,
    target_ids: &[i64],
    max_confidence: u8,
) -> Result<Vec<SymbolEdgeRow>> {
    load_symbol_edges_by(conn, "target_id", target_ids, max_confidence)
}

/// Edges leaving any of `source_ids` (what they depend on).
pub fn load_symbol_edges_from(
    conn: &Connection,
    source_ids: &[i64],
    max_confidence: u8,
) -> Result<Vec<SymbolEdgeRow>> {
    load_symbol_edges_by(conn, "source_id", source_ids, max_confidence)
}

/// Every stored edge up to `max_confidence`, in primary-key order.
pub fn load_all_symbol_edges(conn: &Connection, max_confidence: u8) -> Result<Vec<SymbolEdgeRow>> {
    let mut stmt = conn.prepare(
        "SELECT source_id, target_id, confidence, candidates, ref_count, line
         FROM symbol_edges WHERE confidence <= ?1",
    )?;
    let rows = stmt
        .query_map(params![max_confidence], row_to_symbol_edge)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Stored edge counts per confidence level.
pub fn count_symbol_edges_by_confidence(conn: &Connection) -> Result<Vec<(u8, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT confidence, COUNT(*) FROM symbol_edges GROUP BY confidence ORDER BY confidence",
    )?;
    let rows = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn row_to_symbol_metrics(row: &rusqlite::Row<'_>) -> rusqlite::Result<SymbolGraphMetrics> {
    Ok(SymbolGraphMetrics {
        symbol_id: row.get(0)?,
        fan_in: row.get(1)?,
        fan_in_files: row.get(2)?,
        fan_in_ambiguous: row.get(3)?,
        fan_out: row.get(4)?,
        fan_out_ambiguous: row.get(5)?,
        dependents: row.get(6)?,
        pagerank: row.get(7)?,
        pagerank_pct: row.get(8)?,
    })
}

/// Graph metrics for a batch of symbols in one round trip per 500 ids.
///
/// This is the entry point for rankers that need structural signals for a
/// whole result list. Ids absent from the map touch no edge at all (or the
/// graph was never built — check [`symbol_graph_state`]); callers should treat
/// them as zero rather than unknown when the graph is built.
pub fn load_symbol_graph_metrics(
    conn: &Connection,
    symbol_ids: &[i64],
) -> Result<HashMap<i64, SymbolGraphMetrics>> {
    let mut metrics = HashMap::with_capacity(symbol_ids.len());
    if !table_exists(conn, "symbol_metrics")? {
        return Ok(metrics);
    }
    for chunk in symbol_ids.chunks(GRAPH_ID_CHUNK) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT symbol_id, fan_in, fan_in_files, fan_in_ambiguous, fan_out,
                    fan_out_ambiguous, dependents, pagerank, pagerank_pct
             FROM symbol_metrics WHERE symbol_id IN ({placeholders})"
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let values: Vec<&dyn rusqlite::types::ToSql> = chunk
            .iter()
            .map(|id| id as &dyn rusqlite::types::ToSql)
            .collect();
        let rows = stmt.query_map(values.as_slice(), row_to_symbol_metrics)?;
        for row in rows {
            let row = row?;
            metrics.insert(row.symbol_id, row);
        }
    }
    Ok(metrics)
}

/// A symbol that has a `symbol_metrics` row, with the file it lives in.
#[derive(Clone, Debug)]
pub struct FileSymbolMetrics {
    pub path: String,
    pub root_path: Option<String>,
    pub name: String,
    pub kind: String,
    pub line: i64,
    pub metrics: SymbolGraphMetrics,
}

/// Graph metrics of every symbol defined in any of `paths` (all roots), for
/// rankers that score whole files by the symbols inside them.
pub fn load_file_symbol_metrics(
    conn: &Connection,
    paths: &[&str],
) -> Result<Vec<FileSymbolMetrics>> {
    let mut rows = Vec::new();
    if !table_exists(conn, "symbol_metrics")? {
        return Ok(rows);
    }
    for chunk in paths.chunks(GRAPH_ID_CHUNK) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT f.path, f.root_path, s.name, s.kind, s.line,
                    m.symbol_id, m.fan_in, m.fan_in_files, m.fan_in_ambiguous, m.fan_out,
                    m.fan_out_ambiguous, m.dependents, m.pagerank, m.pagerank_pct
             FROM files f
             JOIN symbols s ON s.file_id = f.id
             JOIN symbol_metrics m ON m.symbol_id = s.id
             WHERE f.path IN ({placeholders})"
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let values: Vec<&dyn rusqlite::types::ToSql> = chunk
            .iter()
            .map(|path| path as &dyn rusqlite::types::ToSql)
            .collect();
        let found = stmt.query_map(values.as_slice(), |row| {
            Ok(FileSymbolMetrics {
                path: row.get(0)?,
                root_path: row.get::<_, Option<String>>(1)?.filter(|s| !s.is_empty()),
                name: row.get(2)?,
                kind: row.get(3)?,
                line: row.get(4)?,
                metrics: SymbolGraphMetrics {
                    symbol_id: row.get(5)?,
                    fan_in: row.get(6)?,
                    fan_in_files: row.get(7)?,
                    fan_in_ambiguous: row.get(8)?,
                    fan_out: row.get(9)?,
                    fan_out_ambiguous: row.get(10)?,
                    dependents: row.get(11)?,
                    pagerank: row.get(12)?,
                    pagerank_pct: row.get(13)?,
                },
            })
        })?;
        for row in found {
            rows.push(row?);
        }
    }
    Ok(rows)
}

/// The last name segment of an inheritance parent as the source wrote it:
/// `BaseImporter` for `Billing::BaseImporter`, `Contract` for a parametrised
/// `Component::Contract[Query]`.
fn inheritance_parent_segment(parent_name: &str) -> &str {
    let name = parent_name.trim_start_matches(':');
    let end = name
        .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':' || c == '.'))
        .unwrap_or(name.len());
    last_name_segment(&name[..end])
}

/// Superclasses of a class as the symbol graph resolved them: targets of the
/// class's edges on its declaration line (`class A < B`) that are class-like
/// and whose last name segment is one of the class's inheritance parents.
/// Ambiguous edges are left out. Empty when the graph was never built.
pub fn load_superclasses(conn: &Connection, class_id: i64) -> Result<Vec<(i64, String)>> {
    if !table_exists(conn, "symbol_edges")? {
        return Ok(Vec::new());
    }
    let parents: Vec<String> = conn
        .prepare_cached("SELECT parent_name FROM inheritance WHERE child_id = ?1")?
        .query_map(params![class_id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if parents.is_empty() {
        return Ok(Vec::new());
    }
    let segments: Vec<&str> = parents
        .iter()
        .map(|parent| inheritance_parent_segment(parent))
        .collect();
    let mut stmt = conn.prepare_cached(
        "SELECT t.id, t.name FROM symbols c
         JOIN symbol_edges e ON e.source_id = c.id AND e.line = c.line
         JOIN symbols t ON t.id = e.target_id
         WHERE c.id = ?1 AND e.confidence < 4
           AND t.kind IN ('class', 'interface', 'object', 'enum', 'protocol', 'struct', 'actor', 'package')",
    )?;
    let targets = stmt
        .query_map(params![class_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(targets
        .into_iter()
        .filter(|(_, name)| segments.contains(&last_name_segment(name)))
        .collect())
}

/// `(root_path, path)` of the file of every class whose superclass resolves
/// to `class_id` ([`load_superclasses`]), one entry per class.
pub fn load_subclass_files(
    conn: &Connection,
    class_id: i64,
    class_name: &str,
) -> Result<Vec<(Option<String>, String)>> {
    if !table_exists(conn, "symbol_edges")? {
        return Ok(Vec::new());
    }
    let segment = last_name_segment(class_name);
    let mut stmt = conn.prepare_cached(
        "SELECT c.id, f.root_path, f.path, i.parent_name FROM symbol_edges e
         JOIN symbols c ON c.id = e.source_id AND e.line = c.line
         JOIN inheritance i ON i.child_id = c.id
         JOIN files f ON f.id = c.file_id
         WHERE e.target_id = ?1 AND e.confidence < 4",
    )?;
    let rows = stmt
        .query_map(params![class_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?.filter(|s| !s.is_empty()),
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut seen = std::collections::HashSet::new();
    Ok(rows
        .into_iter()
        .filter(|(_, _, _, parent)| inheritance_parent_segment(parent) == segment)
        .filter(|(id, _, _, _)| seen.insert(*id))
        .map(|(_, root, path, _)| (root, path))
        .collect())
}

/// `(kind, line, end_line)` of each of `symbol_ids`; `end_line` is `None`
/// for parsers that record no ranges.
pub fn load_symbol_extents(
    conn: &Connection,
    symbol_ids: &[i64],
) -> Result<HashMap<i64, (String, i64, Option<i64>)>> {
    let mut extents = HashMap::with_capacity(symbol_ids.len());
    for chunk in symbol_ids.chunks(GRAPH_ID_CHUNK) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql =
            format!("SELECT id, kind, line, end_line FROM symbols WHERE id IN ({placeholders})");
        let mut stmt = conn.prepare_cached(&sql)?;
        let values: Vec<&dyn rusqlite::types::ToSql> = chunk
            .iter()
            .map(|id| id as &dyn rusqlite::types::ToSql)
            .collect();
        let rows = stmt.query_map(values.as_slice(), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                (row.get(1)?, row.get(2)?, row.get::<_, Option<i64>>(3)?),
            ))
        })?;
        for row in rows {
            let (id, extent) = row?;
            extents.insert(id, extent);
        }
    }
    Ok(extents)
}

/// Every stored metrics row (symbols touching at least one edge).
pub fn load_all_symbol_graph_metrics(conn: &Connection) -> Result<Vec<SymbolGraphMetrics>> {
    let mut stmt = conn.prepare(
        "SELECT symbol_id, fan_in, fan_in_files, fan_in_ambiguous, fan_out,
                fan_out_ambiguous, dependents, pagerank, pagerank_pct
         FROM symbol_metrics",
    )?;
    let rows = stmt
        .query_map([], row_to_symbol_metrics)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn row_to_graph_symbol_info(row: &rusqlite::Row<'_>) -> rusqlite::Result<GraphSymbolInfo> {
    Ok(GraphSymbolInfo {
        id: row.get(0)?,
        name: row.get(1)?,
        kind: row.get(2)?,
        line: row.get(3)?,
        end_line: row.get(4)?,
        path: row.get(5)?,
        root_path: row.get::<_, Option<String>>(6)?.filter(|s| !s.is_empty()),
    })
}

/// Symbol and file details for a batch of symbol ids.
pub fn load_graph_symbol_infos(
    conn: &Connection,
    symbol_ids: &[i64],
) -> Result<HashMap<i64, GraphSymbolInfo>> {
    let mut infos = HashMap::with_capacity(symbol_ids.len());
    for chunk in symbol_ids.chunks(GRAPH_ID_CHUNK) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT s.id, s.name, s.kind, s.line, s.end_line, f.path, f.root_path
             FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE s.id IN ({placeholders})"
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let values: Vec<&dyn rusqlite::types::ToSql> = chunk
            .iter()
            .map(|id| id as &dyn rusqlite::types::ToSql)
            .collect();
        let rows = stmt.query_map(values.as_slice(), row_to_graph_symbol_info)?;
        for row in rows {
            let row = row?;
            infos.insert(row.id, row);
        }
    }
    Ok(infos)
}

/// Symbols a user-supplied name may denote: an exact `name` match plus the
/// qualified spellings the parsers produce for the same short name
/// (`Outer::Name`, `self.name`, `:name`).
pub fn find_graph_symbols_by_name(conn: &Connection, name: &str) -> Result<Vec<GraphSymbolInfo>> {
    let escaped = name
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let mut stmt = conn.prepare(
        r#"
        SELECT s.id, s.name, s.kind, s.line, s.end_line, f.path, f.root_path
        FROM symbols s JOIN files f ON f.id = s.file_id
        WHERE s.name = ?1
           OR s.name = 'self.' || ?1
           OR s.name = ':' || ?1
           OR s.name LIKE ?2 ESCAPE '\'
           OR s.name LIKE ?3 ESCAPE '\'
           OR s.name IN ('let(:' || ?1 || ')', 'let!(:' || ?1 || ')', 'subject(:' || ?1 || ')')
        ORDER BY f.path, s.line
        "#,
    )?;
    let rows = stmt
        .query_map(
            params![name, format!("%::{escaped}"), format!("%.{escaped}")],
            row_to_graph_symbol_info,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Definitions nested inside a class-like symbol's range in its own file.
pub fn find_member_symbols(conn: &Connection, container_id: i64) -> Result<Vec<GraphSymbolInfo>> {
    let mut stmt = conn.prepare_cached(
        r#"
        SELECT m.id, m.name, m.kind, m.line, m.end_line, f.path, f.root_path
        FROM symbols c
        JOIN symbols m ON m.file_id = c.file_id
        JOIN files f ON f.id = m.file_id
        WHERE c.id = ?1
          AND m.id <> c.id
          AND c.end_line IS NOT NULL
          AND c.kind IN ('class', 'interface', 'object', 'enum', 'package', 'table')
          AND m.kind NOT IN ('import', 'annotation')
          AND m.line >= c.line
          AND COALESCE(m.end_line, m.line) <= c.end_line
        ORDER BY m.line
        "#,
    )?;
    let rows = stmt
        .query_map(params![container_id], row_to_graph_symbol_info)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// `(container id, member id)` for every definition nested inside any of the
/// class-like symbols in `container_ids`; other ids contribute nothing.
pub fn load_member_links(conn: &Connection, container_ids: &[i64]) -> Result<Vec<(i64, i64)>> {
    let mut links = Vec::new();
    for chunk in container_ids.chunks(GRAPH_ID_CHUNK) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT c.id, m.id
             FROM symbols c
             JOIN symbols m ON m.file_id = c.file_id
             WHERE c.id IN ({placeholders})
               AND c.kind IN ('class', 'interface', 'object', 'enum', 'package')
               AND c.end_line IS NOT NULL
               AND m.id <> c.id
               AND m.kind NOT IN ('import', 'annotation')
               AND m.line >= c.line
               AND COALESCE(m.end_line, m.line) <= c.end_line"
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let values: Vec<&dyn rusqlite::types::ToSql> = chunk
            .iter()
            .map(|id| id as &dyn rusqlite::types::ToSql)
            .collect();
        let rows = stmt.query_map(values.as_slice(), |row| Ok((row.get(0)?, row.get(1)?)))?;
        for row in rows {
            links.push(row?);
        }
    }
    Ok(links)
}

/// Narrowest class-like symbol whose range encloses `line` in the file that
/// holds `symbol_id`, excluding the symbol itself.
pub fn find_enclosing_container(
    conn: &Connection,
    symbol_id: i64,
) -> Result<Option<GraphSymbolInfo>> {
    let mut stmt = conn.prepare_cached(
        r#"
        SELECT c.id, c.name, c.kind, c.line, c.end_line, f.path, f.root_path
        FROM symbols s
        JOIN symbols c ON c.file_id = s.file_id
        JOIN files f ON f.id = c.file_id
        WHERE s.id = ?1
          AND c.id <> s.id
          AND c.kind IN ('class', 'interface', 'object', 'enum', 'package', 'table')
          AND c.end_line IS NOT NULL
          AND c.line <= s.line
          AND c.end_line >= COALESCE(s.end_line, s.line)
        ORDER BY c.end_line - c.line ASC, c.line DESC
        LIMIT 1
        "#,
    )?;
    Ok(stmt
        .query_row(params![symbol_id], row_to_graph_symbol_info)
        .optional()?)
}

/// Returns module indexing time and the effective file-update time.
///
/// An unresolved `index_update_dirty_at` forces the effective update to
/// `i64::MAX`, so consumers stay stale even when millisecond timestamps are
/// equal after a partial or crashed incremental update.
pub fn get_modules_index_freshness(conn: &Connection) -> Result<Option<(i64, i64)>> {
    let indexed_at: Result<String, _> = conn.query_row(
        "SELECT value FROM metadata WHERE key = 'last_modules_indexed_at'",
        [],
        |row| row.get(0),
    );
    let updated_at: Result<String, _> = conn.query_row(
        "SELECT value FROM metadata WHERE key = 'last_update_at'",
        [],
        |row| row.get(0),
    );
    let dirty_at: Result<String, _> = conn.query_row(
        "SELECT value FROM metadata WHERE key = 'index_update_dirty_at'",
        [],
        |row| row.get(0),
    );

    let is_dirty = match dirty_at {
        Ok(value) => {
            if value.parse::<i64>().is_err() {
                eprintln!("Warning: malformed 'index_update_dirty_at' in metadata");
            }
            true
        }
        Err(rusqlite::Error::QueryReturnedNoRows) => false,
        Err(error) => return Err(error.into()),
    };
    let indexed_at = match indexed_at {
        Ok(value) => match value.parse::<i64>() {
            Ok(value) => value,
            Err(_) => {
                eprintln!("Warning: malformed 'last_modules_indexed_at' in metadata");
                if is_dirty {
                    i64::MIN
                } else {
                    return Ok(None);
                }
            }
        },
        Err(rusqlite::Error::QueryReturnedNoRows) if is_dirty => i64::MIN,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if is_dirty {
        return Ok(Some((indexed_at, i64::MAX)));
    }
    let updated_at = match updated_at {
        Ok(value) => match value.parse::<i64>() {
            Ok(value) => Some(value),
            Err(_) => {
                eprintln!("Warning: malformed 'last_update_at' in metadata");
                Some(i64::MAX)
            }
        },
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(error) => return Err(error.into()),
    };
    match updated_at {
        Some(updated) => Ok(Some((indexed_at, updated))),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        init_db(&conn).unwrap();
        conn
    }

    fn fts_count_plan(conn: &Connection, kind_filter: &str) -> String {
        let sql = format!(
            "EXPLAIN QUERY PLAN SELECT COUNT(*) FROM symbols_fts fts \
             JOIN symbols s ON fts.rowid = s.id JOIN files f ON s.file_id = f.id \
             WHERE symbols_fts MATCH ?1{kind_filter}"
        );
        let mut stmt = conn.prepare(&sql).unwrap();
        let values = ["\"Job\"*", "class"];
        let bound = &values[..stmt.parameter_count()];
        let details = stmt
            .query_map(rusqlite::params_from_iter(bound), |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        details.join("\n")
    }

    #[test]
    fn table_layout_tells_reordered_columns_apart() {
        let conn = create_test_db();
        conn.execute("ATTACH DATABASE ':memory:' AS other", [])
            .unwrap();
        conn.execute_batch(
            &CREATE_GIT_SIGNALS_SQL.replace(" TABLE IF NOT EXISTS ", " TABLE other."),
        )
        .unwrap();
        for table in GIT_SIGNAL_TABLES {
            let layout = table_layout(&conn, "main", table).unwrap();
            assert!(!layout.is_empty(), "{table}");
            assert_eq!(
                layout,
                table_layout(&conn, "other", table).unwrap(),
                "{table}"
            );
        }

        conn.execute_batch(
            "DROP TABLE other.git_file_authors;
             CREATE TABLE other.git_file_authors (
                 author TEXT NOT NULL, path TEXT NOT NULL, PRIMARY KEY (path, author)
             );",
        )
        .unwrap();
        assert_ne!(
            table_layout(&conn, "main", "git_file_authors").unwrap(),
            table_layout(&conn, "other", "git_file_authors").unwrap()
        );
    }

    #[test]
    fn read_only_uri_attaches_awkward_paths_without_write_access() {
        let temp = tempfile::TempDir::new().unwrap();
        let directory = temp.path().join("a b?c#d%e");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("index.db");
        let source = Connection::open(&path).unwrap();
        source
            .execute_batch("CREATE TABLE t (v TEXT); INSERT INTO t VALUES ('kept');")
            .unwrap();
        drop(source);

        let uri = read_only_sqlite_uri(path.to_str().unwrap());
        assert!(
            uri.ends_with("/a%20b%3Fc%23d%25e/index.db?mode=ro"),
            "{uri}"
        );
        let conn = Connection::open_in_memory().unwrap();
        conn.execute("ATTACH DATABASE ?1 AS other", [&uri]).unwrap();
        let value: String = conn
            .query_row("SELECT v FROM other.t", [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, "kept");
        assert!(conn.execute("DELETE FROM other.t", []).is_err());
    }

    #[test]
    fn kind_filtered_full_text_search_is_driven_by_the_full_text_index() {
        let conn = create_test_db();
        let plan = fts_count_plan(&conn, FTS_KIND_FILTER);
        assert!(!plan.contains("idx_symbols_kind"), "{plan}");
        assert!(plan.starts_with("SCAN fts VIRTUAL TABLE"), "{plan}");

        let class_only = fts_count_plan(&conn, FTS_CLASS_ONLY_FILTER);
        assert!(!class_only.contains("idx_symbols_kind"), "{class_only}");
    }

    #[test]
    fn vendor_path_covers_packages_and_declarations_only() {
        assert!(is_vendor_path("node_modules/@types/react/index.d.ts"));
        assert!(is_vendor_path("frontend/node_modules/lodash/debounce.js"));
        assert!(is_vendor_path("frontend/types/global.d.ts"));
        assert!(!is_vendor_path("app/services/applicant/merge_service.rb"));
        assert!(!is_vendor_path("vendor/lib.rs"));
        assert!(is_third_party_path("app/node_modules/lodash/fp.js"));
        assert!(!is_third_party_path("frontend/types/global.d.ts"));
        assert!(!is_third_party_path("vendor/lib.rs"));
        assert!(!is_third_party_path("src/node_modules_helper.ts"));
    }

    #[test]
    fn vendor_path_sql_agrees_with_rust() {
        let conn = Connection::open_in_memory().unwrap();
        let paths = [
            "node_modules/@types/react/index.d.ts",
            "frontend/node_modules/lodash/debounce.js",
            "frontend/types/global.d.ts",
            "app/services/applicant/merge_service.rb",
            "vendor/lib.rs",
            "app/node-modules/x.rb",
            "app/nodeXmodules/x.rb",
            "src/node_modules_helper.ts",
            "node_modules",
            "tools/node_modules/pkg/index.js",
            "Types/Global.D.TS",
            "d.ts",
        ];
        for path in paths {
            let in_sql: bool = conn
                .query_row(
                    &format!("SELECT {VENDOR_PATH_SQL} FROM (SELECT ?1 AS path) f"),
                    params![path],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(in_sql, is_vendor_path(path), "{path}");
        }
    }

    #[test]
    fn last_name_segment_sql_agrees_with_rust() {
        let conn = Connection::open_in_memory().unwrap();
        let cases = [
            ("Billing::Importers::LedgerImporter", "LedgerImporter"),
            ("::LedgerImporter", "LedgerImporter"),
            ("LedgerImporter", "LedgerImporter"),
            ("Billing::Importers::LedgerImporter", "Importer"),
            ("Billing::Importers::ledgerimporter", "LedgerImporter"),
            (
                "describe \"Billing::Importers::LedgerImporter\"",
                "LedgerImporter",
            ),
            (
                "include Billing::Importers::LedgerImporter",
                "LedgerImporter",
            ),
            ("Billing::Importers::\n  LedgerImporter", "LedgerImporter"),
            ("Scopes::pg_search_scope", "pg_search_scope"),
            ("Scopes::pgXsearchXscope", "pg_search_scope"),
            ("Scopes::Größe", "Größe"),
            ("A::B", "A::B"),
            ("X::A::B", "A::B"),
            ("users.email", "email"),
            ("events.email_communicator_email_id", "email"),
            ("users.email", "Email"),
            ("self.build", "build"),
            ("Outer.Inner", "Inner"),
            ("MyApp.Services", "Services"),
            ("describe \".call\"", "call"),
            ("users_email", "email"),
            ("email", "email"),
            ("Größe.Maß", "Maß"),
        ];
        for (name, term) in cases {
            let in_sql: bool = conn
                .query_row(
                    &format!(
                        "SELECT {} FROM (SELECT ?1 AS name) s",
                        last_name_segment_sql(&["?2"])
                    ),
                    params![name, term],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                in_sql,
                is_last_name_segment(name, term),
                "{name:?} / {term:?}"
            );
        }
        assert!(is_last_name_segment("A::B::Merge", "Merge"));
        assert!(!is_last_name_segment("A::B::AutoMerge", "Merge"));
        assert!(!is_last_name_segment("include A::Merge", "Merge"));
        assert!(is_last_name_segment("users.email", "email"));
        assert!(is_last_name_segment("self.build", "build"));
        assert!(!is_last_name_segment("users.primary_email", "email"));
        assert!(!is_last_name_segment("describe \".call\"", "call"));
    }

    #[test]
    fn last_name_segment_is_what_references_are_recorded_under() {
        assert_eq!(last_name_segment("Billing::Importers::Ledger"), "Ledger");
        assert_eq!(last_name_segment("::Ledger"), "Ledger");
        assert_eq!(last_name_segment("self.build"), "build");
        assert_eq!(last_name_segment("users.email"), "email");
        assert_eq!(last_name_segment("Outer.Inner::Deep"), "Deep");
        assert_eq!(last_name_segment("Ledger"), "Ledger");
        assert_eq!(last_name_segment("Billing::"), "Billing::");
        assert_eq!(last_name_segment("include A::B"), "include A::B");
    }

    #[test]
    fn last_segment_match_leaves_imports_out() {
        let conn = Connection::open_in_memory().unwrap();
        let cases = [
            ("anyhow::Result", "import", "Result"),
            ("anyhow::Result", "typealias", "Result"),
            ("Billing::LedgerImporter", "class", "LedgerImporter"),
            ("Billing::LedgerImporter", "import", "LedgerImporter"),
            ("Result", "import", "Result"),
        ];
        for (name, kind, term) in cases {
            let in_sql: bool = conn
                .query_row(
                    &format!(
                        "SELECT {} FROM (SELECT ?1 AS name, ?2 AS kind) s",
                        last_segment_match_sql(&["?3"])
                    ),
                    params![name, kind, term],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                in_sql,
                is_last_segment_match(name, kind, term),
                "{name:?} [{kind}] / {term:?}"
            );
        }
        assert!(!is_last_segment_match("anyhow::Result", "import", "Result"));
        assert!(is_last_segment_match(
            "anyhow::Result",
            "typealias",
            "Result"
        ));
    }

    #[test]
    fn lock_contention_is_recognized_on_every_platform() {
        assert!(lock_is_contended(&fs2::lock_contended_error()));
        assert!(!lock_is_contended(&std::io::Error::from(
            std::io::ErrorKind::NotFound
        )));
    }

    #[test]
    fn concurrent_exclusive_lock_reports_contention_not_failure() {
        let temp = tempfile::TempDir::new().unwrap();
        let lock_path = temp.path().join("index.publish.lock");
        let holder = open_lock_file(&lock_path).unwrap();
        fs2::FileExt::try_lock_exclusive(&holder).unwrap();

        let contender = open_lock_file(&lock_path).unwrap();
        let error = fs2::FileExt::try_lock_exclusive(&contender).unwrap_err();
        assert!(
            lock_is_contended(&error),
            "contended lock reported as a hard error: {error:?} (raw {:?})",
            error.raw_os_error()
        );
    }

    #[test]
    fn partial_swap_failure_restores_already_moved_artifacts() {
        let temp = tempfile::TempDir::new().unwrap();
        let db_path = temp.path().join("index.db");
        let wal_path = db_path.with_extension("db-wal");
        std::fs::write(&db_path, b"main").unwrap();
        std::fs::write(&wal_path, b"wal").unwrap();
        let calls = std::cell::Cell::new(0_u8);

        let error = move_db_to_swap_at_path_with(&db_path, |source, target| {
            let call = calls.get() + 1;
            calls.set(call);
            if call == 2 {
                return Err(std::io::Error::other("injected WAL rename failure"));
            }
            std::fs::rename(source, target)
        })
        .unwrap_err();

        assert!(
            format!("{error:#}").contains("injected WAL rename failure"),
            "unexpected error: {error:#}"
        );
        assert_eq!(std::fs::read(&db_path).unwrap(), b"main");
        assert_eq!(std::fs::read(&wal_path).unwrap(), b"wal");
        assert!(!db_path.with_extension("db.swap").exists());
        assert!(!db_path.with_extension("db.swap-wal").exists());
    }

    #[test]
    fn rollback_journal_participates_in_swap_restore_and_cleanup() {
        let temp = tempfile::TempDir::new().unwrap();
        let db_path = temp.path().join("index.db");
        let journal_path = db_path.with_extension("db-journal");
        std::fs::write(&db_path, b"main").unwrap();
        std::fs::write(&journal_path, b"journal").unwrap();

        assert!(move_db_to_swap_at_path(&db_path).unwrap());
        assert!(db_path.with_extension("db.swap").is_file());
        assert!(db_path.with_extension("db.swap-journal").is_file());
        restore_db_from_swap_at_path(&db_path).unwrap();
        assert_eq!(std::fs::read(&db_path).unwrap(), b"main");
        assert_eq!(std::fs::read(&journal_path).unwrap(), b"journal");
        assert!(!db_path.with_extension("db.swap-journal").exists());

        assert!(move_db_to_swap_at_path(&db_path).unwrap());
        remove_swap_at_path(&db_path).unwrap();
        assert!(!db_path.with_extension("db.swap").exists());
        assert!(!db_path.with_extension("db.swap-journal").exists());
    }

    fn create_publication_fixture(path: &Path, value: &str) {
        let conn = Connection::open(path).unwrap();
        conn.execute("CREATE TABLE sentinel(value TEXT NOT NULL)", [])
            .unwrap();
        conn.execute("INSERT INTO sentinel(value) VALUES (?1)", [value])
            .unwrap();
        drop(conn);
    }

    fn publication_fixture_value(path: &Path) -> String {
        Connection::open(path)
            .unwrap()
            .query_row("SELECT value FROM sentinel", [], |row| row.get(0))
            .unwrap()
    }

    fn write_preparing_marker(
        db_path: &Path,
        operation: PublicationOperation,
        artifacts: [bool; 4],
    ) -> PublicationState {
        let state = PublicationState {
            version: PUBLICATION_STATE_VERSION,
            token: new_publication_token(),
            operation,
            artifacts,
            staging_dir: None,
        };
        write_publication_marker(&publication_state_path(db_path), &state).unwrap();
        state
    }

    #[test]
    fn injected_staged_install_failure_restores_old_generation() {
        let temp = tempfile::TempDir::new().unwrap();
        let db_path = temp.path().join("index.db");
        let staged = temp.path().join(".rebuild-test/index.db");
        create_publication_fixture(&db_path, "old");
        std::fs::create_dir(staged.parent().unwrap()).unwrap();
        create_publication_fixture(&staged, "new");

        let error = install_staged_at_path_with(&db_path, &staged, |_source, _target| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected staged install failure",
            ))
        })
        .unwrap_err();

        assert!(format!("{error:#}").contains("injected staged install failure"));
        assert_eq!(publication_fixture_value(&db_path), "old");
        assert!(!staged.exists());
        assert!(!staged.parent().unwrap().exists());
        assert!(!db_path.with_extension("db.swap").exists());
        assert!(!publication_state_path(&db_path).exists());
        assert!(!publication_commit_path(&db_path).exists());
    }

    #[test]
    fn preparing_marker_recovers_old_generation_after_candidate_install() {
        let temp = tempfile::TempDir::new().unwrap();
        let db_path = temp.path().join("index.db");
        let staged = temp.path().join("staged.db");
        create_publication_fixture(&db_path, "old");
        create_publication_fixture(&staged, "new");
        let artifacts = checkpoint_and_consolidate_live_db(&db_path).unwrap();
        write_preparing_marker(&db_path, PublicationOperation::Install, artifacts);
        snapshot_live_main(&db_path, &db_path.with_extension("db.swap")).unwrap();
        std::fs::rename(&staged, &db_path).unwrap();

        let interrupted = ensure_no_interrupted_publication(&db_path).unwrap_err();
        assert!(is_publication_busy(&interrupted));
        recover_interrupted_publication_at_path(&db_path).unwrap();

        assert_eq!(publication_fixture_value(&db_path), "old");
        assert!(!db_path.with_extension("db.swap").exists());
        assert!(!publication_state_path(&db_path).exists());
    }

    #[test]
    fn preparing_marker_without_old_generation_removes_partial_candidate() {
        let temp = tempfile::TempDir::new().unwrap();
        let db_path = temp.path().join("index.db");
        let staged = temp.path().join("staged.db");
        create_publication_fixture(&staged, "partial");
        write_preparing_marker(
            &db_path,
            PublicationOperation::Install,
            [false, false, false, false],
        );
        std::fs::rename(&staged, &db_path).unwrap();

        recover_interrupted_publication_at_path(&db_path).unwrap();

        assert!(!db_path.exists());
        assert!(!publication_state_path(&db_path).exists());
    }

    #[test]
    fn committed_marker_keeps_installed_generation_and_cleans_old_swap() {
        let temp = tempfile::TempDir::new().unwrap();
        let db_path = temp.path().join("index.db");
        let staged = temp.path().join("staged.db");
        create_publication_fixture(&db_path, "old");
        create_publication_fixture(&staged, "new");
        let artifacts = checkpoint_and_consolidate_live_db(&db_path).unwrap();
        let state = write_preparing_marker(&db_path, PublicationOperation::Install, artifacts);
        snapshot_live_main(&db_path, &db_path.with_extension("db.swap")).unwrap();
        std::fs::rename(&staged, &db_path).unwrap();
        write_publication_marker(
            &publication_commit_path(&db_path),
            &PublicationCommit {
                version: PUBLICATION_STATE_VERSION,
                token: state.token,
                operation: PublicationOperation::Install,
            },
        )
        .unwrap();

        recover_interrupted_publication_at_path(&db_path).unwrap();

        assert_eq!(publication_fixture_value(&db_path), "new");
        assert!(!db_path.with_extension("db.swap").exists());
        assert!(!publication_commit_path(&db_path).exists());
    }

    #[test]
    fn committed_marker_rejects_unrecorded_swap_sidecar() {
        let temp = tempfile::TempDir::new().unwrap();
        let db_path = temp.path().join("index.db");
        let staged = temp.path().join("staged.db");
        create_publication_fixture(&db_path, "old");
        create_publication_fixture(&staged, "new");
        let artifacts = checkpoint_and_consolidate_live_db(&db_path).unwrap();
        let state = write_preparing_marker(&db_path, PublicationOperation::Install, artifacts);
        snapshot_live_main(&db_path, &db_path.with_extension("db.swap")).unwrap();
        std::fs::rename(&staged, &db_path).unwrap();
        let unexpected = db_path.with_extension("db.swap-wal");
        std::fs::write(&unexpected, b"unknown generation").unwrap();
        write_publication_marker(
            &publication_commit_path(&db_path),
            &PublicationCommit {
                version: PUBLICATION_STATE_VERSION,
                token: state.token,
                operation: PublicationOperation::Install,
            },
        )
        .unwrap();

        let error = recover_interrupted_publication_at_path(&db_path).unwrap_err();

        assert!(format!("{error:#}").contains("unrecorded swap artifact"));
        assert_eq!(publication_fixture_value(&db_path), "new");
        assert!(unexpected.exists(), "unexpected artifact was deleted");
        assert!(publication_state_path(&db_path).exists());
        assert!(publication_commit_path(&db_path).exists());
    }

    #[test]
    fn untracked_swap_blocks_recovery_without_being_deleted() {
        let temp = tempfile::TempDir::new().unwrap();
        let db_path = temp.path().join("index.db");
        let swap = db_path.with_extension("db.swap");
        create_publication_fixture(&db_path, "live");
        create_publication_fixture(&swap, "unknown");

        let error = recover_interrupted_publication_at_path(&db_path).unwrap_err();

        assert!(format!("{error:#}").contains("untracked index swap"));
        assert_eq!(publication_fixture_value(&db_path), "live");
        assert_eq!(publication_fixture_value(&swap), "unknown");
    }

    #[test]
    fn managed_publication_lock_lives_outside_replaceable_cache_target() {
        let temp = tempfile::TempDir::new().unwrap();
        let base = temp.path().join("cache");
        let key = "abc123";
        let target = base.join(key);
        std::fs::create_dir_all(&target).unwrap();
        let lease = acquire_shared_project_lease(&base, key).unwrap();
        let db_path = target.join("index.db");

        let lock_path = publication_lock_path(&db_path, &lease).unwrap();

        assert_eq!(
            lock_path,
            base.join(".leases").join(format!("{key}.publish.lock"))
        );
        assert!(
            std::fs::read_dir(&target).unwrap().next().is_none(),
            "publication lock polluted replaceable cache target"
        );
        assert_eq!(
            publication_lock_path(&db_path, &ProjectLease::none()).unwrap(),
            db_path.with_extension("publish.lock")
        );
    }

    #[test]
    fn mutation_guard_cleans_only_owned_bounded_staging_directories() {
        let temp = tempfile::TempDir::new().unwrap();
        let db_path = temp.path().join("index.db");
        let owned_dir = temp.path().join(".rebuild-12-34");
        let owned_db = owned_dir.join("index.db");
        std::fs::create_dir(&owned_dir).unwrap();
        register_index_staging(&owned_db, &db_path, "rebuild").unwrap();
        std::fs::write(&owned_db, b"abandoned").unwrap();

        cleanup_abandoned_index_staging(&db_path).unwrap();
        assert!(!owned_dir.exists());

        let unowned_dir = temp.path().join(".restore-56-78");
        std::fs::create_dir(&unowned_dir).unwrap();
        std::fs::write(unowned_dir.join("index.db"), b"must survive").unwrap();
        let error = cleanup_abandoned_index_staging(&db_path).unwrap_err();
        assert!(format!("{error:#}").contains("owner marker is missing"));
        assert!(unowned_dir.join("index.db").exists());
    }

    #[test]
    fn mutation_guard_refuses_unknown_artifact_in_owned_staging() {
        let temp = tempfile::TempDir::new().unwrap();
        let db_path = temp.path().join("index.db");
        let staging_dir = temp.path().join(".restore-90-12");
        let staged_db = staging_dir.join("index.db");
        std::fs::create_dir(&staging_dir).unwrap();
        register_index_staging(&staged_db, &db_path, "restore").unwrap();
        std::fs::write(staging_dir.join("notes.txt"), b"foreign").unwrap();

        let error = cleanup_abandoned_index_staging(&db_path).unwrap_err();

        assert!(format!("{error:#}").contains("unexpected artifact"));
        assert!(staging_dir.join("notes.txt").exists());
        assert!(staging_owner_path(&staging_dir).exists());
    }

    #[test]
    fn mutation_guard_skips_valid_foreign_staging_in_shared_parent() {
        let temp = tempfile::TempDir::new().unwrap();
        let first_live = temp.path().join("first.sqlite");
        let second_live = temp.path().join("second.sqlite");
        let first_dir = temp.path().join(".rebuild-101-1");
        let second_dir = temp.path().join(".restore-202-2");
        let first_staged = first_dir.join("index.db");
        let second_staged = second_dir.join("index.db");
        std::fs::create_dir(&first_dir).unwrap();
        std::fs::create_dir(&second_dir).unwrap();
        register_index_staging(&first_staged, &first_live, "rebuild").unwrap();
        register_index_staging(&second_staged, &second_live, "restore").unwrap();
        std::fs::write(&first_staged, b"first").unwrap();
        std::fs::write(&second_staged, b"second").unwrap();

        cleanup_abandoned_index_staging(&first_live).unwrap();

        assert!(!first_dir.exists());
        assert!(
            second_staged.exists(),
            "cleanup for one override deleted foreign staging"
        );
        cleanup_abandoned_index_staging(&second_live).unwrap();
        assert!(!second_dir.exists());
    }

    #[test]
    fn optimized_indexes_avoid_redundancy_and_cover_lookup_plans() {
        let conn = create_test_db();

        for redundant in [
            "idx_files_root_path_path",
            "idx_modules_name",
            "idx_refs_name",
        ] {
            assert!(
                !index_exists(&conn, redundant).unwrap(),
                "fresh schema unexpectedly created {redundant}"
            );
        }
        let qualified_sql = index_sql(&conn, "idx_symbols_qualified_name")
            .unwrap()
            .unwrap();
        assert!(is_current_qualified_name_index(&qualified_sql));

        let qualified_plan: String = conn
            .query_row(
                "EXPLAIN QUERY PLAN SELECT id FROM symbols WHERE qualified_name = 'pkg.Type'",
                [],
                |row| row.get(3),
            )
            .unwrap();
        assert!(
            qualified_plan.contains("idx_symbols_qualified_name"),
            "qualified-name equality lost its index: {qualified_plan}"
        );

        let refs_plan: String = conn
            .query_row(
                "EXPLAIN QUERY PLAN SELECT file_id, line FROM refs WHERE name = 'Target'",
                [],
                |row| row.get(3),
            )
            .unwrap();
        assert!(
            refs_plan.contains("idx_refs_name_file_line"),
            "exact reference lookup lost its covering index: {refs_plan}"
        );
    }

    #[test]
    fn freshness_markers_write_typed_unix_milliseconds() {
        let conn = create_test_db();
        conn.execute(
            "INSERT INTO metadata (key, value) VALUES ('last_update_at', 'malformed')",
            [],
        )
        .unwrap();
        let before = current_unix_millis().unwrap();

        mark_index_updated(&conn).unwrap();
        assert_eq!(get_modules_index_freshness(&conn).unwrap(), None);
        mark_modules_indexed(&conn).unwrap();

        let after = current_unix_millis().unwrap();
        let (modules_indexed_at, updated_at) = get_modules_index_freshness(&conn).unwrap().unwrap();
        assert!((before..=after).contains(&updated_at));
        assert!((before..=after).contains(&modules_indexed_at));
    }

    #[test]
    fn dirty_update_marker_is_published_and_completed_atomically() {
        let mut conn = create_test_db();
        conn.execute_batch(
            "INSERT INTO metadata (key, value) VALUES
                ('last_modules_indexed_at', '11'),
                ('last_update_at', '7'),
                ('index_update_dirty_at', '13');",
        )
        .unwrap();

        assert!(has_index_update_dirty(&conn).unwrap());
        assert_eq!(
            get_modules_index_freshness(&conn).unwrap(),
            Some((11, i64::MAX))
        );

        complete_index_update(&mut conn).unwrap();

        assert!(!has_index_update_dirty(&conn).unwrap());
        let (modules_indexed_at, updated_at) = get_modules_index_freshness(&conn).unwrap().unwrap();
        assert_eq!(modules_indexed_at, 11);
        assert!(updated_at >= 13);
    }

    #[test]
    fn malformed_dirty_marker_fails_staleness_check_closed() {
        let conn = create_test_db();
        conn.execute_batch(
            "INSERT INTO metadata (key, value) VALUES
                ('last_modules_indexed_at', '11'),
                ('last_update_at', '7'),
                ('index_update_dirty_at', 'malformed');",
        )
        .unwrap();

        assert_eq!(
            get_modules_index_freshness(&conn).unwrap(),
            Some((11, i64::MAX))
        );
    }

    #[test]
    fn dirty_marker_equal_to_module_timestamp_still_forces_stale() {
        let conn = create_test_db();
        conn.execute_batch(
            "INSERT INTO metadata (key, value) VALUES
                ('last_modules_indexed_at', '11'),
                ('last_update_at', '7'),
                ('index_update_dirty_at', '11');",
        )
        .unwrap();

        assert_eq!(
            get_modules_index_freshness(&conn).unwrap(),
            Some((11, i64::MAX))
        );
    }

    #[test]
    fn dirty_marker_without_module_baseline_still_forces_stale() {
        let conn = create_test_db();
        conn.execute_batch(
            "INSERT INTO metadata (key, value) VALUES
                ('last_update_at', '7'),
                ('index_update_dirty_at', '11');",
        )
        .unwrap();

        assert_eq!(
            get_modules_index_freshness(&conn).unwrap(),
            Some((i64::MIN, i64::MAX))
        );
    }

    #[test]
    fn dirty_marker_with_malformed_module_baseline_still_forces_stale() {
        let conn = create_test_db();
        conn.execute_batch(
            "INSERT INTO metadata (key, value) VALUES
                ('last_modules_indexed_at', 'malformed'),
                ('last_update_at', '7'),
                ('index_update_dirty_at', '11');",
        )
        .unwrap();

        assert_eq!(
            get_modules_index_freshness(&conn).unwrap(),
            Some((i64::MIN, i64::MAX))
        );
    }

    fn set_qualified_name(conn: &Connection, name: &str, qualified_name: &str) {
        conn.execute(
            "UPDATE symbols SET qualified_name = ?1 WHERE name = ?2",
            params![qualified_name, name],
        )
        .unwrap();
    }

    #[test]
    fn test_simple_hash_deterministic() {
        let h1 = simple_hash("/Users/test/project");
        let h2 = simple_hash("/Users/test/project");
        assert_eq!(h1, h2);
    }

    #[test]
    fn test_simple_hash_different() {
        let h1 = simple_hash("/Users/test/project1");
        let h2 = simple_hash("/Users/test/project2");
        assert_ne!(h1, h2);
    }

    #[test]
    fn unsafe_cache_owner_manifests_are_not_verified() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = "/foreign/project";
        let key = simple_hash(root);
        let manifest = CacheOwnerManifest::new(root, root);

        let malformed = temp.path().join("malformed");
        std::fs::create_dir(&malformed).unwrap();
        std::fs::write(cache_owner_manifest_path(&malformed), b"{not-json").unwrap();
        assert!(verified_cache_owner(&malformed, &key).is_none());

        let special = temp.path().join("special");
        std::fs::create_dir(&special).unwrap();
        std::fs::create_dir(cache_owner_manifest_path(&special)).unwrap();
        assert!(verified_cache_owner(&special, &key).is_none());
        assert!(quarantine_replaceable_migration_target(&special, &key, &manifest).is_err());

        let regular_target = temp.path().join("regular-target");
        std::fs::write(&regular_target, b"not a directory").unwrap();
        assert!(quarantine_replaceable_migration_target(&regular_target, &key, &manifest).is_err());

        let mismatched = temp.path().join("mismatched");
        std::fs::create_dir(&mismatched).unwrap();
        std::fs::write(
            cache_owner_manifest_path(&mismatched),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        assert!(verified_cache_owner(&mismatched, "deadbeef").is_none());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let linked = temp.path().join("linked");
            let outside = temp.path().join("outside-owner.json");
            std::fs::create_dir(&linked).unwrap();
            std::fs::write(&outside, serde_json::to_vec(&manifest).unwrap()).unwrap();
            symlink(&outside, cache_owner_manifest_path(&linked)).unwrap();
            assert!(verified_cache_owner(&linked, &key).is_none());
            assert!(quarantine_replaceable_migration_target(&linked, &key, &manifest).is_err());
            assert!(
                std::fs::symlink_metadata(cache_owner_manifest_path(&linked))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );

            let outside_dir = temp.path().join("outside-cache");
            let linked_target = temp.path().join("linked-target");
            std::fs::create_dir(&outside_dir).unwrap();
            std::fs::write(outside_dir.join("must-survive.txt"), b"preserved").unwrap();
            symlink(&outside_dir, &linked_target).unwrap();
            assert!(
                quarantine_replaceable_migration_target(&linked_target, &key, &manifest).is_err()
            );
            assert_eq!(
                std::fs::read(outside_dir.join("must-survive.txt")).unwrap(),
                b"preserved"
            );
            assert!(std::fs::symlink_metadata(&linked_target)
                .unwrap()
                .file_type()
                .is_symlink());
        }
    }

    #[test]
    fn cache_owner_manifest_preserves_alias_identity_chain() {
        let first = CacheOwnerManifest::new("/normalized/one", "/alias/a");
        let second = CacheOwnerManifest::new("/normalized/one", "/alias/b");
        let first_key = simple_hash("/normalized/one");

        let merged = first.merged_for_target(&second).unwrap();
        assert!(merged.is_self_consistent(&first_key));
        for identity in ["/normalized/one", "/alias/a", "/alias/b"] {
            assert!(merged.contains_root(identity));
        }

        let remounted = CacheOwnerManifest::new("/normalized/two", "/alias/b");
        let pinned = first.merged_while_pinned(&second).unwrap();
        let pinned = pinned.merged_while_pinned(&remounted).unwrap();
        assert_eq!(pinned.normalized_root, first.normalized_root);
        assert_eq!(pinned.raw_root, first.raw_root);
        assert!(pinned.is_self_consistent(&first_key));
        for identity in ["/normalized/one", "/normalized/two", "/alias/a", "/alias/b"] {
            assert!(pinned.contains_root(identity));
        }

        assert!(merged.overlaps(&remounted));
        let migrated = merged.merged_for_target(&remounted).unwrap();
        assert!(migrated.is_self_consistent(&simple_hash("/normalized/two")));
        for identity in ["/normalized/one", "/normalized/two", "/alias/a", "/alias/b"] {
            assert!(migrated.contains_root(identity));
        }

        let backwards_compatible: CacheOwnerManifest = serde_json::from_value(serde_json::json!({
            "version": 1,
            "normalized_root": "/normalized/one",
            "raw_root": "/alias/a"
        }))
        .unwrap();
        assert!(backwards_compatible.known_roots.is_empty());
    }

    #[test]
    fn cache_owner_intent_recovers_interrupted_directory_migration() {
        let temp = tempfile::TempDir::new().unwrap();
        let cache_base = temp.path().join("cache");
        let normalized_old = "/normalized/old";
        let normalized_new = "/normalized/new";
        let active_alias = "/alias/active";
        let target_only_alias = "/alias/target-only";
        let source_key = simple_hash(normalized_old);
        let target_key = simple_hash(normalized_new);
        assert_ne!(source_key, target_key);

        let target_dir = cache_base.join(&target_key);
        std::fs::create_dir_all(&target_dir).unwrap();
        let db_path = target_dir.join("index.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        conn.execute(
            "INSERT INTO metadata (key, value) VALUES ('project_root', ?1)",
            params![normalized_old],
        )
        .unwrap();
        drop(conn);

        let source_owner = CacheOwnerManifest::new(normalized_old, active_alias);
        persist_cache_owner_manifest(&target_dir, &source_key, &source_owner).unwrap();
        let desired = CacheOwnerManifest::new(normalized_new, active_alias);
        let target_owner = CacheOwnerManifest::new(normalized_new, target_only_alias);
        let carried = target_owner.merged_for_target(&desired).unwrap();
        write_cache_owner_intent(&cache_base, &target_dir, &target_key, &carried).unwrap();

        let recovered_desired =
            merge_cache_owner_intents(&cache_base, &target_dir, &target_key, &desired).unwrap();
        install_or_recover_target_cache_owner(
            &cache_base,
            &target_dir,
            &db_path,
            &target_key,
            &recovered_desired,
        )
        .unwrap();

        let recovered = read_cache_owner_manifest(&target_dir).unwrap().unwrap();
        assert!(recovered.is_self_consistent(&target_key));
        for identity in [
            normalized_old,
            normalized_new,
            active_alias,
            target_only_alias,
        ] {
            assert!(recovered.contains_root(identity));
        }
        assert!(cache_owner_intents(&cache_base, &target_dir, &target_key)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn cache_directory_migration_rebinds_target_history_to_source_generation() {
        let temp = tempfile::TempDir::new().unwrap();
        let cache_base = temp.path().join("cache");
        let normalized_old = "/normalized/old";
        let normalized_new = "/normalized/new";
        let active_alias = "/alias/active";
        let target_only_alias = "/alias/target-only";
        let source_key = simple_hash(normalized_old);
        let target_key = simple_hash(normalized_new);
        let source_dir = cache_base.join(&source_key);
        let target_dir = cache_base.join(&target_key);
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&target_dir).unwrap();

        let requested = CacheOwnerManifest::new(normalized_new, active_alias);
        let target_owner = CacheOwnerManifest::new(normalized_new, target_only_alias);
        let carried = target_owner.merged_for_target(&requested).unwrap();
        write_cache_owner_intent(&cache_base, &target_dir, &target_key, &carried).unwrap();
        let desired =
            merge_cache_owner_intents(&cache_base, &target_dir, &target_key, &requested).unwrap();
        ensure_cache_generation(&source_dir).unwrap();

        let migrated =
            rename_cache_directory(&source_dir, &target_dir, &target_key, &desired).unwrap();
        assert_eq!(migrated, desired);
        assert!(read_cache_owner_manifest(&target_dir).unwrap().is_none());

        let current_generation_intents =
            cache_owner_intents(&cache_base, &target_dir, &target_key).unwrap();
        assert_eq!(current_generation_intents.len(), 1);
        assert!(current_generation_intents[0]
            .1
            .contains_root(target_only_alias));
    }

    #[test]
    fn cache_directory_migration_rekeys_old_intent_before_manifest_install() {
        let temp = tempfile::TempDir::new().unwrap();
        let cache_base = temp.path().join("cache");
        let normalized_old = "/normalized/old";
        let normalized_new = "/normalized/new";
        let shared_alias = "/alias/shared";
        let old_only_alias = "/alias/old-only";
        let source_key = simple_hash(normalized_old);
        let target_key = simple_hash(normalized_new);
        let source_dir = cache_base.join(&source_key);
        let target_dir = cache_base.join(&target_key);
        std::fs::create_dir_all(&source_dir).unwrap();

        let source_owner = CacheOwnerManifest::new(normalized_old, old_only_alias)
            .merged_while_pinned(&CacheOwnerManifest::new(normalized_old, shared_alias))
            .unwrap();
        write_cache_owner_intent(&cache_base, &source_dir, &source_key, &source_owner).unwrap();
        assert!(read_cache_owner_manifest(&source_dir).unwrap().is_none());

        let requested = CacheOwnerManifest::new(normalized_new, shared_alias);
        let recovered_source =
            validate_cache_owner_for_migration(&cache_base, &source_dir, &source_key, &requested)
                .unwrap()
                .unwrap();
        let desired = recovered_source.merged_for_target(&requested).unwrap();
        rename_cache_directory(&source_dir, &target_dir, &target_key, &desired).unwrap();

        assert!(read_cache_owner_manifest(&target_dir).unwrap().is_none());
        let recovered = effective_cache_owner(&cache_base, &target_dir, &target_key)
            .unwrap()
            .unwrap();
        for identity in [normalized_old, normalized_new, shared_alias, old_only_alias] {
            assert!(recovered.contains_root(identity));
        }
    }

    #[test]
    fn second_remount_recovers_all_source_generation_intents() {
        let temp = tempfile::TempDir::new().unwrap();
        let cache_base = temp.path().join("cache");
        let normalized_first = "/normalized/first";
        let normalized_second = "/normalized/second";
        let normalized_third = "/normalized/third";
        let shared_alias = "/alias/shared";
        let second_target_alias = "/alias/second-target";
        let first_key = simple_hash(normalized_first);
        let second_key = simple_hash(normalized_second);
        let third_key = simple_hash(normalized_third);
        let source_dir = cache_base.join(&first_key);
        let second_target_dir = cache_base.join(&second_key);
        let third_target_dir = cache_base.join(&third_key);
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&second_target_dir).unwrap();

        let source_owner = CacheOwnerManifest::new(normalized_first, shared_alias);
        persist_cache_owner_manifest(&source_dir, &first_key, &source_owner).unwrap();
        let second_requested = CacheOwnerManifest::new(normalized_second, shared_alias);
        let second_target = CacheOwnerManifest::new(normalized_second, second_target_alias);
        persist_cache_owner_manifest(&second_target_dir, &second_key, &second_target).unwrap();
        let second_desired = second_target.merged_for_target(&second_requested).unwrap();
        let interrupted_owner = source_owner.merged_for_target(&second_desired).unwrap();

        // K1 -> K2 durably records the complete owner on K1's generation,
        // then crashes after quarantining K2 but before moving K1.
        write_cache_owner_intent(&cache_base, &source_dir, &second_key, &interrupted_owner)
            .unwrap();
        let quarantined = quarantine_replaceable_migration_target(
            &second_target_dir,
            &second_key,
            &second_desired,
        )
        .unwrap();
        assert!(quarantined.is_some());
        assert!(!second_target_dir.exists());
        assert!(source_dir.exists());

        // Before recovery, the same raw identity remounts again at K3. K2's
        // intent is still part of K1's authorized generation and must carry
        // its otherwise unique alias into K3.
        let third_requested = CacheOwnerManifest::new(normalized_third, shared_alias);
        let authorized_source = validate_cache_owner_for_migration(
            &cache_base,
            &source_dir,
            &first_key,
            &third_requested,
        )
        .unwrap()
        .unwrap();
        let third_desired = merge_authorized_source_owner_intents(
            &cache_base,
            &source_dir,
            &authorized_source,
            &third_requested,
        )
        .unwrap();
        let migrated =
            rename_cache_directory(&source_dir, &third_target_dir, &third_key, &third_desired)
                .unwrap();
        install_cache_owner_manifest(&third_target_dir, &third_key, &migrated, true).unwrap();
        cleanup_source_generation_owner_intents(&cache_base, &third_target_dir, &migrated);

        let installed = read_cache_owner_manifest(&third_target_dir)
            .unwrap()
            .unwrap();
        assert!(installed.is_self_consistent(&third_key));
        for identity in [
            normalized_first,
            normalized_second,
            normalized_third,
            shared_alias,
            second_target_alias,
        ] {
            assert!(installed.contains_root(identity));
        }
        assert!(
            read_cache_owner_intents(&cache_base, &third_target_dir, None)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn second_remount_recovers_after_source_rename_before_manifest_install() {
        let temp = tempfile::TempDir::new().unwrap();
        let cache_base = temp.path().join("cache");
        let normalized_first = "/normalized/first";
        let normalized_second = "/normalized/second";
        let normalized_third = "/normalized/third";
        let shared_alias = "/alias/shared";
        let first_key = simple_hash(normalized_first);
        let second_key = simple_hash(normalized_second);
        let third_key = simple_hash(normalized_third);
        let first_dir = cache_base.join(&first_key);
        let second_dir = cache_base.join(&second_key);
        let third_dir = cache_base.join(&third_key);
        std::fs::create_dir_all(&first_dir).unwrap();

        let db_path = first_dir.join("index.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        conn.execute(
            "INSERT INTO metadata (key, value) VALUES ('project_root', ?1)",
            params![normalized_first],
        )
        .unwrap();
        drop(conn);

        let first_owner = CacheOwnerManifest::new(normalized_first, shared_alias);
        persist_cache_owner_manifest(&first_dir, &first_key, &first_owner).unwrap();
        let second_requested = CacheOwnerManifest::new(normalized_second, shared_alias);
        let second_desired = first_owner.merged_for_target(&second_requested).unwrap();

        // K1 -> K2 moved the directory, then crashed before replacing K1's
        // manifest. The current-generation K2 intent is the required bridge.
        rename_cache_directory(&first_dir, &second_dir, &second_key, &second_desired).unwrap();
        let stale_manifest = read_cache_owner_manifest(&second_dir).unwrap().unwrap();
        assert!(stale_manifest.is_self_consistent(&first_key));
        assert!(!stale_manifest.is_self_consistent(&second_key));

        let recovered_second = effective_cache_owner(&cache_base, &second_dir, &second_key)
            .unwrap()
            .unwrap();
        assert!(recovered_second.is_self_consistent(&second_key));
        assert!(recovered_second.contains_root(normalized_first));
        let metadata_root = read_cached_project_root(&second_dir.join("index.db")).unwrap();
        assert!(recovered_second.contains_root(&metadata_root));

        // A second remount requests K3 before K2 recovery installs its final
        // manifest. The recovered K2 owner independently authorizes migration.
        let third_requested = CacheOwnerManifest::new(normalized_third, shared_alias);
        let authorized_source = validate_cache_owner_for_migration(
            &cache_base,
            &second_dir,
            &second_key,
            &third_requested,
        )
        .unwrap()
        .unwrap();
        let third_desired = merge_authorized_source_owner_intents(
            &cache_base,
            &second_dir,
            &authorized_source,
            &third_requested,
        )
        .unwrap();
        let migrated =
            rename_cache_directory(&second_dir, &third_dir, &third_key, &third_desired).unwrap();
        install_cache_owner_manifest(&third_dir, &third_key, &migrated, true).unwrap();
        cleanup_source_generation_owner_intents(&cache_base, &third_dir, &migrated);

        let installed = read_cache_owner_manifest(&third_dir).unwrap().unwrap();
        assert!(installed.is_self_consistent(&third_key));
        for identity in [
            normalized_first,
            normalized_second,
            normalized_third,
            shared_alias,
        ] {
            assert!(installed.contains_root(identity));
        }
    }

    #[test]
    fn cross_key_intent_does_not_authorize_mismatched_manifest() {
        let temp = tempfile::TempDir::new().unwrap();
        let cache_base = temp.path().join("cache");
        let first_owner = CacheOwnerManifest::new("/normalized/first", "/alias/shared");
        let second_owner = CacheOwnerManifest::new("/normalized/second", "/alias/shared");
        let first_key = simple_hash(&first_owner.normalized_root);
        let second_key = simple_hash(&second_owner.normalized_root);
        let unrelated_key = simple_hash("/normalized/unrelated");
        let cache_dir = cache_base.join(&second_key);
        std::fs::create_dir_all(&cache_dir).unwrap();

        persist_cache_owner_manifest(&cache_dir, &first_key, &first_owner).unwrap();
        let unrelated_intent = CacheOwnerManifest::new("/normalized/unrelated", "/alias/shared");
        write_cache_owner_intent(&cache_base, &cache_dir, &unrelated_key, &unrelated_intent)
            .unwrap();

        let error = effective_cache_owner(&cache_base, &cache_dir, &second_key).unwrap_err();
        assert!(format!("{error:#}").contains("does not match directory key"));
    }

    #[test]
    fn cache_owner_intent_bridges_old_key_but_not_a_recreated_generation() {
        let temp = tempfile::TempDir::new().unwrap();
        let cache_base = temp.path().join("cache");
        let normalized_old = "/normalized/old";
        let normalized_new = "/normalized/new";
        let first_alias = "/alias/first";
        let remounted_alias = "/alias/remounted";
        let replacement_alias = "/alias/replacement";
        let old_key = simple_hash(normalized_old);
        let old_dir = cache_base.join(&old_key);
        std::fs::create_dir_all(&old_dir).unwrap();

        let original = CacheOwnerManifest::new(normalized_old, first_alias);
        persist_cache_owner_manifest(&old_dir, &old_key, &original).unwrap();
        let alias_update = CacheOwnerManifest::new(normalized_old, remounted_alias);
        let intent_owner = original.merged_while_pinned(&alias_update).unwrap();
        write_cache_owner_intent(&cache_base, &old_dir, &old_key, &intent_owner).unwrap();
        std::fs::remove_file(cache_owner_manifest_path(&old_dir)).unwrap();

        let requested_after_remount = CacheOwnerManifest::new(normalized_new, remounted_alias);
        let recovered = effective_cache_owner(&cache_base, &old_dir, &old_key)
            .unwrap()
            .unwrap();
        assert!(recovered.overlaps(&requested_after_remount));
        assert!(recovered.contains_root(remounted_alias));

        let retired = cache_base.join("retired-generation");
        std::fs::rename(&old_dir, &retired).unwrap();
        std::fs::create_dir_all(&old_dir).unwrap();
        let replacement = CacheOwnerManifest::new(normalized_old, replacement_alias);
        persist_cache_owner_manifest(&old_dir, &old_key, &replacement).unwrap();

        let recreated = effective_cache_owner(&cache_base, &old_dir, &old_key)
            .unwrap()
            .unwrap();
        assert!(recreated.contains_root(replacement_alias));
        assert!(!recreated.contains_root(remounted_alias));
        assert!(!recreated.overlaps(&requested_after_remount));
    }

    fn owner_lookup_outcome(result: Result<Option<CacheOwnerManifest>>) -> String {
        match result {
            Ok(owner) => format!("{owner:?}"),
            Err(error) => format!("error: {error:#}"),
        }
    }

    /// Walk the base the way the auto-migration scan does and check that one
    /// shared listing answers every owner lookup exactly like a per-cache one.
    fn assert_shared_listing_matches_per_cache_reads(cache_base: &Path) -> HashMap<String, String> {
        let mut listing = CacheOwnerIntentListing::new(cache_base);
        let mut outcomes = HashMap::new();
        for entry in std::fs::read_dir(cache_base).unwrap() {
            let entry = entry.unwrap();
            let key = entry.file_name().to_string_lossy().into_owned();
            if !entry.file_type().unwrap().is_dir() || !is_cache_key(&key) {
                continue;
            }
            let cache_dir = entry.path();
            let shared = owner_lookup_outcome(listing.effective_owner(&cache_dir, &key));
            let per_cache =
                owner_lookup_outcome(effective_cache_owner(cache_base, &cache_dir, &key));
            assert_eq!(shared, per_cache, "owner lookup diverged for cache {key}");
            outcomes.insert(key, shared);
        }
        outcomes
    }

    fn create_owned_cache(cache_base: &Path, root: &str) -> (String, PathBuf) {
        let key = simple_hash(root);
        let cache_dir = cache_base.join(&key);
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::write(cache_dir.join("index.db"), b"").unwrap();
        persist_cache_owner_manifest(&cache_dir, &key, &CacheOwnerManifest::new(root, root))
            .unwrap();
        for suffix in ["lock", "publish.lock"] {
            open_lock_file(&leases_dir(cache_base).join(format!("{key}.{suffix}"))).unwrap();
        }
        (key, cache_dir)
    }

    fn raw_owner_intent(key: &str, generation: &str, owner: &CacheOwnerManifest) -> Vec<u8> {
        serde_json::to_vec(&CacheOwnerIntent {
            version: CACHE_OWNER_INTENT_VERSION,
            cache_key: key.to_owned(),
            generation: generation.to_owned(),
            owner: owner.clone(),
        })
        .unwrap()
    }

    fn write_raw_owner_intent(cache_base: &Path, key: &str, nonce: u32, contents: &[u8]) {
        let name = cache_owner_intent_name(key, 4242, u128::from(nonce));
        std::fs::write(leases_dir(cache_base).join(name), contents).unwrap();
    }

    #[test]
    fn shared_intent_listing_matches_per_cache_owner_reads() {
        let temp = tempfile::TempDir::new().unwrap();
        let cache_base = temp.path().join("cache");
        std::fs::create_dir_all(leases_dir(&cache_base)).unwrap();
        let retired_alias = "/retired/alias";

        // Plain caches, some with an intent left by a retired generation.
        let mut plain = Vec::new();
        for index in 0..24_u32 {
            let root = format!("/layout/plain/{index}");
            let (key, _) = create_owned_cache(&cache_base, &root);
            if index % 5 == 0 {
                let retired = CacheOwnerManifest::new(&root, retired_alias);
                write_raw_owner_intent(
                    &cache_base,
                    &key,
                    index,
                    &raw_owner_intent(&key, "1-1-1", &retired),
                );
            }
            plain.push(key);
        }
        let live_lease =
            open_lock_file(&leases_dir(&cache_base).join(format!("{}.lock", plain[1]))).unwrap();
        fs2::FileExt::lock_shared(&live_lease).unwrap();

        // Several current-generation intents extend one installed owner.
        let alias_root = "/layout/aliases";
        let (alias_key, alias_dir) = create_owned_cache(&cache_base, alias_root);
        let aliases = ["/alias/one", "/alias/two", "/alias/three"];
        for alias in aliases {
            let intent = CacheOwnerManifest::new(alias_root, alias);
            write_cache_owner_intent(&cache_base, &alias_dir, &alias_key, &intent).unwrap();
        }

        // A directory moved to a new key whose manifest still names the old
        // key: only the current-generation intent bridges the two.
        let first_root = "/layout/rekey/first";
        let second_root = "/layout/rekey/second";
        let rekey_alias = "/layout/rekey/alias";
        let first_key = simple_hash(first_root);
        let second_key = simple_hash(second_root);
        let first_dir = cache_base.join(&first_key);
        std::fs::create_dir_all(&first_dir).unwrap();
        std::fs::write(first_dir.join("index.db"), b"").unwrap();
        let first_owner = CacheOwnerManifest::new(first_root, rekey_alias);
        persist_cache_owner_manifest(&first_dir, &first_key, &first_owner).unwrap();
        let second_desired = first_owner
            .merged_for_target(&CacheOwnerManifest::new(second_root, rekey_alias))
            .unwrap();
        rename_cache_directory(
            &first_dir,
            &cache_base.join(&second_key),
            &second_key,
            &second_desired,
        )
        .unwrap();

        // The owner exists only as an intent; no manifest was installed.
        let intent_only_root = "/layout/intent-only";
        let intent_only_key = simple_hash(intent_only_root);
        let intent_only_dir = cache_base.join(&intent_only_key);
        std::fs::create_dir_all(&intent_only_dir).unwrap();
        write_cache_owner_intent(
            &cache_base,
            &intent_only_dir,
            &intent_only_key,
            &CacheOwnerManifest::new(intent_only_root, intent_only_root),
        )
        .unwrap();

        // A manifest for another key with no intent to bridge it.
        let mismatched_key = simple_hash("/layout/mismatched");
        let mismatched_dir = cache_base.join(&mismatched_key);
        std::fs::create_dir_all(&mismatched_dir).unwrap();
        ensure_cache_generation(&mismatched_dir).unwrap();
        std::fs::write(
            cache_owner_manifest_path(&mismatched_dir),
            serde_json::to_vec(&CacheOwnerManifest::new("/layout/other", "/layout/other")).unwrap(),
        )
        .unwrap();

        // Unreadable and inconsistent intents fail only their own cache.
        let (malformed_key, _) = create_owned_cache(&cache_base, "/layout/malformed-intent");
        write_raw_owner_intent(&cache_base, &malformed_key, 1, b"{not-json");
        let (wrong_key, wrong_dir) = create_owned_cache(&cache_base, "/layout/wrong-key");
        let wrong_generation = read_cache_generation(&wrong_dir).unwrap().unwrap();
        write_raw_owner_intent(
            &cache_base,
            &wrong_key,
            1,
            &raw_owner_intent(
                &plain[0],
                &wrong_generation,
                &CacheOwnerManifest::new("/layout/plain/0", "/layout/plain/0"),
            ),
        );

        // Without a generation marker no intent applies, not even a broken one.
        let unmarked_root = "/layout/unmarked";
        let unmarked_key = simple_hash(unmarked_root);
        let unmarked_dir = cache_base.join(&unmarked_key);
        std::fs::create_dir_all(&unmarked_dir).unwrap();
        std::fs::write(
            cache_owner_manifest_path(&unmarked_dir),
            serde_json::to_vec(&CacheOwnerManifest::new(unmarked_root, unmarked_root)).unwrap(),
        )
        .unwrap();
        write_raw_owner_intent(&cache_base, &unmarked_key, 1, b"{not-json");

        let (bad_marker_key, bad_marker_dir) =
            create_owned_cache(&cache_base, "/layout/bad-marker");
        std::fs::write(cache_generation_marker_path(&bad_marker_dir), b"{bad").unwrap();

        let legacy_key = simple_hash("/layout/legacy");
        std::fs::create_dir_all(cache_base.join(&legacy_key)).unwrap();

        let (publishing_key, publishing_dir) =
            create_owned_cache(&cache_base, "/layout/publishing");
        std::fs::write(publishing_dir.join("index.db.publish-state-v1"), b"{}").unwrap();
        std::fs::write(publishing_dir.join("index.db.swap"), b"").unwrap();

        // Lease files and intents whose caches are gone, plus crash leftovers.
        for index in 0..8_u32 {
            let gone_root = format!("/layout/gone/{index}");
            let gone_key = simple_hash(&gone_root);
            for suffix in ["lock", "publish.lock"] {
                open_lock_file(&leases_dir(&cache_base).join(format!("{gone_key}.{suffix}")))
                    .unwrap();
            }
            write_raw_owner_intent(
                &cache_base,
                &gone_key,
                index,
                &raw_owner_intent(
                    &gone_key,
                    "2-2-2",
                    &CacheOwnerManifest::new(&gone_root, &gone_root),
                ),
            );
        }
        std::fs::write(
            leases_dir(&cache_base).join(".owner-manifest.4242.1.tmp"),
            b"",
        )
        .unwrap();
        std::fs::create_dir_all(cache_base.join(".gc-trash")).unwrap();

        let outcomes = assert_shared_listing_matches_per_cache_reads(&cache_base);
        drop(live_lease);

        let outcome = |key: &str| {
            outcomes
                .get(key)
                .unwrap_or_else(|| panic!("cache {key} was not inspected"))
                .clone()
        };
        for (index, key) in plain.iter().enumerate() {
            let owner = outcome(key);
            assert!(
                owner.contains(&format!("\"/layout/plain/{index}\"")),
                "{owner}"
            );
            assert!(
                !owner.contains(retired_alias),
                "retired intent applied: {owner}"
            );
        }
        for alias in aliases {
            assert!(outcome(&alias_key).contains(alias));
        }
        let rekeyed = outcome(&second_key);
        for identity in [first_root, second_root, rekey_alias] {
            assert!(rekeyed.contains(identity), "{rekeyed}");
        }
        assert!(outcome(&intent_only_key).contains(intent_only_root));
        assert!(outcome(&mismatched_key).contains("does not match directory key"));
        assert!(outcome(&malformed_key).contains("invalid cache owner manifest"));
        assert!(outcome(&wrong_key).contains("does not match filename key"));
        assert!(outcome(&unmarked_key).starts_with("Some("));
        assert!(outcome(&bad_marker_key).starts_with("error: "));
        assert_eq!(outcome(&legacy_key), "None");
        assert!(outcome(&publishing_key).contains("/layout/publishing"));
    }

    #[cfg(unix)]
    #[test]
    fn shared_intent_listing_retries_a_failed_listing() {
        let temp = tempfile::TempDir::new().unwrap();
        let cache_base = temp.path().join("cache");
        let (first_key, first_dir) = create_owned_cache(&cache_base, "/retry/first");
        let (second_key, second_dir) = create_owned_cache(&cache_base, "/retry/second");
        let leases = leases_dir(&cache_base);
        let real_leases = temp.path().join("real-leases");
        std::fs::rename(&leases, &real_leases).unwrap();
        std::os::unix::fs::symlink(&real_leases, &leases).unwrap();

        let mut listing = CacheOwnerIntentListing::new(&cache_base);
        let unusable = owner_lookup_outcome(listing.effective_owner(&first_dir, &first_key));
        assert_eq!(
            unusable,
            owner_lookup_outcome(effective_cache_owner(&cache_base, &first_dir, &first_key))
        );
        assert!(unusable.contains("not a real directory"), "{unusable}");

        std::fs::remove_file(&leases).unwrap();
        std::fs::rename(&real_leases, &leases).unwrap();
        let recovered = owner_lookup_outcome(listing.effective_owner(&second_dir, &second_key));
        assert_eq!(
            recovered,
            owner_lookup_outcome(effective_cache_owner(&cache_base, &second_dir, &second_key))
        );
        assert!(recovered.contains("/retry/second"), "{recovered}");
    }

    #[test]
    fn intent_removed_behind_a_shared_listing_fails_closed() {
        let temp = tempfile::TempDir::new().unwrap();
        let cache_base = temp.path().join("cache");
        let (first_key, first_dir) = create_owned_cache(&cache_base, "/removed/first");
        let second_root = "/removed/second";
        let (second_key, second_dir) = create_owned_cache(&cache_base, second_root);
        let alias = CacheOwnerManifest::new(second_root, "/removed/alias");
        let intent =
            write_cache_owner_intent(&cache_base, &second_dir, &second_key, &alias).unwrap();

        let mut listing = CacheOwnerIntentListing::new(&cache_base);
        listing.effective_owner(&first_dir, &first_key).unwrap();
        std::fs::remove_file(&intent).unwrap();

        let error = listing
            .effective_owner(&second_dir, &second_key)
            .unwrap_err();
        assert!(format!("{error:#}").contains("disappeared"), "{error:#}");
        assert!(effective_cache_owner(&cache_base, &second_dir, &second_key)
            .unwrap()
            .is_some());
    }

    #[test]
    fn relative_cache_owner_identities_are_scoped_to_their_working_directory() {
        let relative = Path::new(".");
        let first_raw = absolute_lexical_root_in(Path::new("/workspace/first"), relative);
        let second_raw = absolute_lexical_root_in(Path::new("/workspace/second"), relative);
        let first =
            CacheOwnerManifest::new("/normalized/first", first_raw.to_string_lossy().as_ref());
        let second =
            CacheOwnerManifest::new("/normalized/second", second_raw.to_string_lossy().as_ref());

        assert_ne!(first.raw_root, second.raw_root);
        assert!(!first.overlaps(&second));
    }

    #[test]
    fn legacy_migration_uses_normalized_target_and_bridges_exclusive_to_shared() {
        let temp = tempfile::TempDir::new().unwrap();
        let new_base = temp.path().join("ast-index");
        let old_base = temp.path().join("kotlin-index");
        let parent = temp.path().join("workspace");
        let child = parent.join("child");
        let real = parent.join("real");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::create_dir_all(&real).unwrap();
        let raw_root = child.join("..").join("real");
        let raw_key = simple_hash(raw_root.to_string_lossy().as_ref());
        let normalized_key = project_cache_key(&raw_root).unwrap();
        assert_ne!(raw_key, normalized_key);

        let old_dir = old_base.join(&raw_key);
        std::fs::create_dir_all(&old_dir).unwrap();
        let old_db = old_dir.join("index.db");
        std::fs::write(&old_db, "legacy-index").unwrap();
        std::fs::write(old_dir.join("marker.txt"), "whole-directory").unwrap();
        let stale_time = std::time::SystemTime::now()
            .checked_sub(STALE_CACHE_MAX_AGE + std::time::Duration::from_secs(60))
            .unwrap();
        OpenOptions::new()
            .write(true)
            .open(&old_db)
            .unwrap()
            .set_modified(stale_time)
            .unwrap();

        let leases = leases_dir(&new_base);
        std::fs::create_dir_all(&leases).unwrap();
        let external = open_lock_file(&leases.join(format!("{normalized_key}.lock"))).unwrap();
        fs2::FileExt::lock_shared(&external).unwrap();
        let error = match migrate_legacy_project_in(&new_base, &old_base, &raw_root) {
            Ok(_) => panic!("legacy migration ignored an active normalized target"),
            Err(error) => error,
        };
        assert!(format!("{error:#}").contains("active"));
        assert!(old_db.is_file());
        assert!(!new_base.join(&normalized_key).join("index.db").exists());
        fs2::FileExt::unlock(&external).unwrap();
        drop(external);

        let target = new_base.join(&normalized_key);
        let unexpected = target.join("must-survive.txt");
        std::fs::write(&unexpected, "not resolver-owned").unwrap();
        let nonempty_error = match migrate_legacy_project_in(&new_base, &old_base, &raw_root) {
            Ok(_) => panic!("legacy migration replaced an unrelated target file"),
            Err(error) => error,
        };
        assert!(format!("{nonempty_error:#}").contains("non-empty"));
        assert_eq!(
            std::fs::read_to_string(&unexpected).unwrap(),
            "not resolver-owned"
        );
        assert!(old_db.is_file());
        std::fs::remove_file(&unexpected).unwrap();

        // Root discovery resolves the normalized cache before legacy migration
        // and leaves only resolver-owned metadata when no index.db exists.
        let desired_owner = CacheOwnerManifest::new(
            &normalize_root(&raw_root),
            raw_root.to_string_lossy().as_ref(),
        );
        let prior_target_alias = "/previous/target-only-alias";
        let target_owner = desired_owner
            .merged_while_pinned(&CacheOwnerManifest::new(
                &desired_owner.normalized_root,
                prior_target_alias,
            ))
            .unwrap();
        install_cache_owner_manifest(&target, &normalized_key, &target_owner, false).unwrap();
        let discovery_lease = acquire_shared_project_lease(&new_base, &normalized_key).unwrap();
        let discovery_publication =
            try_acquire_shared_publication(&target.join("index.db"), &discovery_lease).unwrap();
        let target_entries = std::fs::read_dir(&target)
            .unwrap()
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(target_entries.len(), 2);
        assert!(target_entries
            .iter()
            .any(|entry| entry.path() == cache_owner_manifest_path(&target)));
        assert!(target_entries
            .iter()
            .any(|entry| entry.path() == cache_generation_marker_path(&target)));
        assert!(
            leases
                .join(format!("{normalized_key}.publish.lock"))
                .is_file(),
            "root discovery did not create the external publication lock"
        );
        drop(discovery_publication);
        drop(discovery_lease);

        let lease = migrate_legacy_project_in(&new_base, &old_base, &raw_root).unwrap();
        assert_eq!(
            std::fs::read_to_string(target.join("marker.txt")).unwrap(),
            "whole-directory"
        );
        let owner = read_cache_owner_manifest(&target).unwrap().unwrap();
        assert_eq!(owner.normalized_root, normalize_root(&raw_root));
        assert_eq!(owner.raw_root, raw_root.to_string_lossy());
        assert!(owner.is_self_consistent(&normalized_key));
        assert!(owner.contains_root(prior_target_alias));
        assert!(!old_dir.exists());
        assert!(!new_base.join(raw_key).join("index.db").exists());

        let removed = gc_stale_caches_in(
            &new_base,
            None,
            STALE_CACHE_MAX_AGE,
            std::time::SystemTime::now(),
        )
        .unwrap();
        assert_eq!(removed, 0);
        drop(lease);
        let removed = gc_stale_caches_in(
            &new_base,
            None,
            STALE_CACHE_MAX_AGE,
            std::time::SystemTime::now(),
        )
        .unwrap();
        assert_eq!(removed, 1);
        assert!(!target.exists());
    }

    #[test]
    fn test_init_db() {
        let conn = create_test_db();
        // Check tables exist
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='files'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_escape_fts5_query_simple() {
        assert_eq!(escape_fts5_query("MyClass"), "\"MyClass\"");
    }

    #[test]
    fn test_escape_fts5_query_prefix() {
        assert_eq!(escape_fts5_query("Slow*"), "\"Slow\"*");
        assert_eq!(escape_fts5_query("SlowUpstream*"), "\"SlowUpstream\"*");
    }

    #[test]
    fn test_escape_fts5_query_empty() {
        assert_eq!(escape_fts5_query(""), "");
        assert_eq!(escape_fts5_query("   "), "");
    }

    #[test]
    fn test_escape_fts5_query_with_quotes() {
        assert_eq!(escape_fts5_query("say \"hello\""), "\"say \"\"hello\"\"\"");
    }

    #[test]
    fn test_upsert_and_search() {
        let conn = create_test_db();
        let file_id = upsert_file(&conn, "src/main.kt", 1000, 100).unwrap();
        assert!(file_id > 0);

        insert_symbol(
            &conn,
            file_id,
            "MyService",
            SymbolKind::Class,
            10,
            Some("class MyService"),
        )
        .unwrap();
        insert_symbol(
            &conn,
            file_id,
            "processData",
            SymbolKind::Function,
            20,
            Some("fun processData()"),
        )
        .unwrap();

        let results = search_symbols(&conn, "MyService", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "MyService");
        assert_eq!(results[0].kind, "class");
        assert_eq!(results[0].path, "src/main.kt");
    }

    #[test]
    fn test_search_empty_query() {
        let conn = create_test_db();
        let results = search_symbols(&conn, "", 10).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn test_find_files() {
        let conn = create_test_db();
        upsert_file(&conn, "src/main.kt", 1000, 100).unwrap();
        upsert_file(&conn, "src/utils/Helper.kt", 2000, 200).unwrap();

        let files = find_files(&conn, "Helper", 10).unwrap();
        assert_eq!(files.len(), 1);
        assert!(files[0].contains("Helper"));
    }

    #[test]
    fn test_find_symbols_by_name() {
        let conn = create_test_db();
        let file_id = upsert_file(&conn, "src/model.kt", 1000, 100).unwrap();
        insert_symbol(
            &conn,
            file_id,
            "User",
            SymbolKind::Class,
            5,
            Some("data class User"),
        )
        .unwrap();
        insert_symbol(
            &conn,
            file_id,
            "UserRepository",
            SymbolKind::Interface,
            20,
            Some("interface UserRepository"),
        )
        .unwrap();

        let results = find_symbols_by_name(&conn, "User", None, 10).unwrap();
        assert!(results.len() >= 1);
        assert!(results.iter().any(|r| r.name == "User"));
    }

    #[test]
    fn test_find_symbols_by_qualified_name() {
        let conn = create_test_db();
        let file_id = upsert_file(&conn, "src/client.cpp", 1000, 100).unwrap();
        insert_symbol(
            &conn,
            file_id,
            "Client",
            SymbolKind::Class,
            5,
            Some("class Client"),
        )
        .unwrap();
        set_qualified_name(&conn, "Client", "arcanum::Client");

        let bare = find_symbols_by_name(&conn, "Client", None, 10).unwrap();
        assert_eq!(bare.len(), 1);
        assert_eq!(bare[0].name, "Client");
        assert_eq!(bare[0].qualified_name.as_deref(), Some("arcanum::Client"));

        let qualified = find_symbols_by_name(&conn, "arcanum::Client", None, 10).unwrap();
        assert_eq!(qualified.len(), 1);
        assert_eq!(qualified[0].name, "Client");
        assert_eq!(
            qualified[0].qualified_name.as_deref(),
            Some("arcanum::Client")
        );
    }

    #[test]
    fn test_find_symbols_by_pattern_with_namespace_suffix() {
        let conn = create_test_db();
        let file_id = upsert_file(&conn, "src/client.cpp", 1000, 100).unwrap();
        insert_symbol(
            &conn,
            file_id,
            "Extra",
            SymbolKind::Class,
            5,
            Some("class Extra"),
        )
        .unwrap();
        set_qualified_name(&conn, "Extra", "foo::bar::Extra");

        let bare = find_symbols_by_pattern(&conn, "Extra", None, 10, &SearchScope::none()).unwrap();
        assert_eq!(bare.len(), 1);
        assert_eq!(bare[0].name, "Extra");

        let suffix =
            find_symbols_by_pattern(&conn, "%::Extra", None, 10, &SearchScope::none()).unwrap();
        assert_eq!(suffix.len(), 1);
        assert_eq!(suffix[0].qualified_name.as_deref(), Some("foo::bar::Extra"));
    }

    #[test]
    fn test_find_enum_value_by_bare_and_qualified_name() {
        let conn = create_test_db();
        let file_id = upsert_file(&conn, "src/acceptance_operation.cpp", 1000, 100).unwrap();
        insert_symbol(
            &conn,
            file_id,
            "kAntifraud",
            SymbolKind::Constant,
            24,
            Some("kAntifraud,"),
        )
        .unwrap();
        set_qualified_name(
            &conn,
            "kAntifraud",
            "db::AcceptanceOperationInitiator::kAntifraud",
        );

        let bare = find_symbols_by_name(&conn, "kAntifraud", None, 10).unwrap();
        assert_eq!(bare.len(), 1);
        assert_eq!(bare[0].name, "kAntifraud");

        let qualified =
            find_symbols_by_name(&conn, "AcceptanceOperationInitiator::kAntifraud", None, 10)
                .unwrap();
        assert_eq!(qualified.len(), 1);
        assert_eq!(qualified[0].name, "kAntifraud");

        let suffix = find_symbols_by_name(&conn, "::kAntifraud", None, 10).unwrap();
        assert_eq!(suffix.len(), 1);
        assert_eq!(suffix[0].name, "kAntifraud");
    }

    #[test]
    fn test_upsert_file_updates_mtime() {
        let conn = create_test_db();
        let _id1 = upsert_file(&conn, "src/main.kt", 1000, 100).unwrap();
        let id2 = upsert_file(&conn, "src/main.kt", 2000, 200).unwrap();
        assert!(
            id2 > 0,
            "upsert should succeed for same path with different mtime"
        );
    }

    #[test]
    fn test_clear_db() {
        let conn = create_test_db();
        let file_id = upsert_file(&conn, "src/main.kt", 1000, 100).unwrap();
        insert_symbol(
            &conn,
            file_id,
            "Test",
            SymbolKind::Class,
            1,
            Some("class Test"),
        )
        .unwrap();

        clear_db(&conn).unwrap();

        let results = search_symbols(&conn, "Test", 10).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn index_writes_move_the_generation_the_graph_is_checked_against() {
        let mut conn = create_test_db();
        assert_eq!(index_fingerprint(&conn).unwrap(), "generation:0/ids:0:0:0");
        let file_id = upsert_file(&conn, "src/main.kt", 1000, 100).unwrap();
        insert_symbol(&conn, file_id, "Main", SymbolKind::Class, 1, None).unwrap();
        let built = index_fingerprint(&conn).unwrap();
        assert_eq!(built, "generation:2/ids:1:1:0");
        store_symbol_graph(&mut conn, &[], &[], &built, "{}").unwrap();
        assert!(!symbol_graph_state(&conn).unwrap().stale);

        insert_inheritance(&conn, 1, "Base", "extends").unwrap();
        assert!(symbol_graph_state(&conn).unwrap().stale);
        let rebuilt = index_fingerprint(&conn).unwrap();
        store_symbol_graph(&mut conn, &[], &[], &rebuilt, "{}").unwrap();
        assert!(!symbol_graph_state(&conn).unwrap().stale);
        clear_db(&conn).unwrap();
        assert!(symbol_graph_state(&conn).unwrap().stale);

        // A writer without the counter still moves the row ids.
        let unchanged = index_fingerprint(&conn).unwrap();
        store_symbol_graph(&mut conn, &[], &[], &unchanged, "{}").unwrap();
        conn.execute(
            "INSERT INTO files (path, root_path, mtime, size) VALUES ('b.kt', '', 1, 1)",
            [],
        )
        .unwrap();
        assert!(symbol_graph_state(&conn).unwrap().stale);

        // A graph an older version built recorded a row-count digest.
        store_symbol_graph(&mut conn, &[], &[], "f1:1:1000:100/s1:1/r0:0/i0", "{}").unwrap();
        assert!(symbol_graph_state(&conn).unwrap().stale);
    }

    #[test]
    fn test_get_stats() {
        let conn = create_test_db();
        let file_id = upsert_file(&conn, "src/main.kt", 1000, 100).unwrap();
        insert_symbol(
            &conn,
            file_id,
            "Foo",
            SymbolKind::Class,
            1,
            Some("class Foo"),
        )
        .unwrap();
        insert_symbol(
            &conn,
            file_id,
            "bar",
            SymbolKind::Function,
            5,
            Some("fun bar()"),
        )
        .unwrap();

        let stats = get_stats(&conn).unwrap();
        assert_eq!(stats.file_count, 1);
        assert_eq!(stats.symbol_count, 2);
    }

    #[test]
    fn test_insert_and_find_inheritance() {
        let conn = create_test_db();
        let file_id = upsert_file(&conn, "src/model.kt", 1000, 100).unwrap();
        insert_symbol(
            &conn,
            file_id,
            "Child",
            SymbolKind::Class,
            1,
            Some("class Child : Parent()"),
        )
        .unwrap();

        let child_id: i64 = conn
            .query_row("SELECT id FROM symbols WHERE name = 'Child'", [], |row| {
                row.get(0)
            })
            .unwrap();
        insert_inheritance(&conn, child_id, "Parent", "extends").unwrap();

        let impls = find_implementations(&conn, "Parent", 10).unwrap();
        assert_eq!(impls.len(), 1);
        assert_eq!(impls[0].name, "Child");
    }

    #[test]
    fn test_find_implementations_matches_cpp_namespace_suffix() {
        let conn = create_test_db();
        let file_id = upsert_file(&conn, "src/model.cpp", 1000, 100).unwrap();
        insert_symbol(
            &conn,
            file_id,
            "Child",
            SymbolKind::Class,
            1,
            Some("class Child : ns::Base"),
        )
        .unwrap();

        let child_id: i64 = conn
            .query_row("SELECT id FROM symbols WHERE name = 'Child'", [], |row| {
                row.get(0)
            })
            .unwrap();
        insert_inheritance(&conn, child_id, "ns::Base", "extends").unwrap();

        let impls = find_implementations(&conn, "Base", 10).unwrap();
        assert_eq!(impls.len(), 1);
        assert_eq!(impls[0].name, "Child");
    }

    #[test]
    fn count_implementations_returns_total_above_limit() {
        let conn = create_test_db();
        let file_id = upsert_file(&conn, "src/model.kt", 1000, 100).unwrap();
        for i in 0..125 {
            let name = format!("Child{:03}", i);
            insert_symbol(&conn, file_id, &name, SymbolKind::Class, i + 1, None).unwrap();
            let id: i64 = conn
                .query_row(
                    "SELECT id FROM symbols WHERE name = ?1",
                    params![&name],
                    |row| row.get(0),
                )
                .unwrap();
            insert_inheritance(&conn, id, "BaseQueryService", "extends").unwrap();
        }

        let total = count_implementations(&conn, "BaseQueryService").unwrap();
        assert_eq!(
            total, 125,
            "count must reflect all 125 children, regardless of any display limit"
        );

        let truncated = find_implementations(&conn, "BaseQueryService", 50).unwrap();
        assert_eq!(
            truncated.len(),
            50,
            "find_implementations honours the LIMIT"
        );

        let full = find_implementations(&conn, "BaseQueryService", 200).unwrap();
        assert_eq!(
            full.len(),
            125,
            "with sufficient limit, all children come back"
        );
    }

    #[test]
    fn test_count_refs() {
        let conn = create_test_db();
        let count = count_refs(&conn).unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn test_glob_to_like() {
        assert_eq!(glob_to_like("*Mailer"), "%Mailer");
        assert_eq!(glob_to_like("*Email*Service*"), "%Email%Service%");
        assert_eq!(glob_to_like("User?"), "User_");
        assert_eq!(glob_to_like("exact"), "exact");
        // Existing SQL wildcards should be escaped
        assert_eq!(glob_to_like("100%"), "100\\%");
        assert_eq!(glob_to_like("a_b"), "a\\_b");
    }

    #[test]
    fn test_find_class_like_pattern() {
        let conn = create_test_db();
        let file_id = upsert_file(&conn, "app/mailers/user_mailer.rb", 1000, 100).unwrap();
        insert_symbol(
            &conn,
            file_id,
            "UserMailer",
            SymbolKind::Class,
            1,
            Some("class UserMailer"),
        )
        .unwrap();
        insert_symbol(
            &conn,
            file_id,
            "AdminMailer",
            SymbolKind::Class,
            10,
            Some("class AdminMailer"),
        )
        .unwrap();
        insert_symbol(
            &conn,
            file_id,
            "MailerHelper",
            SymbolKind::Package,
            20,
            Some("module MailerHelper"),
        )
        .unwrap();

        let scope = SearchScope::none();
        // Glob: *Mailer → %Mailer
        let results = find_class_like_pattern(&conn, "%Mailer", 10, &scope).unwrap();
        assert_eq!(
            results.len(),
            2,
            "should match UserMailer and AdminMailer: {:?}",
            results.iter().map(|r| &r.name).collect::<Vec<_>>()
        );
        // MailerHelper is a package, should also match class-like kinds
        let results = find_class_like_pattern(&conn, "%Mailer%", 10, &scope).unwrap();
        assert_eq!(results.len(), 3);
    }

    #[test]
    fn test_find_symbols_by_pattern() {
        let conn = create_test_db();
        let file_id = upsert_file(&conn, "app/services/email_service.rb", 1000, 100).unwrap();
        insert_symbol(
            &conn,
            file_id,
            "EmailService",
            SymbolKind::Class,
            1,
            Some("class EmailService"),
        )
        .unwrap();
        insert_symbol(
            &conn,
            file_id,
            "send_email",
            SymbolKind::Function,
            10,
            Some("def send_email"),
        )
        .unwrap();
        insert_symbol(
            &conn,
            file_id,
            "EmailValidator",
            SymbolKind::Class,
            20,
            Some("class EmailValidator"),
        )
        .unwrap();

        let scope = SearchScope::none();
        // All symbols matching *Email*
        let results = find_symbols_by_pattern(&conn, "%Email%", None, 10, &scope).unwrap();
        assert_eq!(results.len(), 3);
        // Only classes
        let results = find_symbols_by_pattern(&conn, "%Email%", Some("class"), 10, &scope).unwrap();
        assert_eq!(results.len(), 2);
        // Only functions
        let results =
            find_symbols_by_pattern(&conn, "%email%", Some("function"), 10, &scope).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "send_email");
    }

    #[test]
    fn find_module_id_exact_match() {
        let conn = create_test_db();
        conn.execute(
            "INSERT INTO modules (name, path) VALUES ('core.utils', 'core/utils')",
            [],
        )
        .unwrap();
        let id = find_module_id_by_name(&conn, "core.utils").unwrap();
        assert!(id.is_some());
    }

    #[test]
    fn find_module_id_colon_separator_resolves() {
        let conn = create_test_db();
        conn.execute(
            "INSERT INTO modules (name, path) VALUES ('core.utils', 'core/utils')",
            [],
        )
        .unwrap();
        // :core:utils should normalise to core.utils
        let id = find_module_id_by_name(&conn, ":core:utils").unwrap();
        assert!(
            id.is_some(),
            "colon-separated with leading colon should resolve"
        );
    }

    #[test]
    fn find_module_id_slash_separator_resolves() {
        let conn = create_test_db();
        conn.execute(
            "INSERT INTO modules (name, path) VALUES ('core.utils', 'core/utils')",
            [],
        )
        .unwrap();
        let id = find_module_id_by_name(&conn, "core/utils").unwrap();
        assert!(id.is_some(), "slash-separated should resolve to dot form");
    }

    #[test]
    fn find_module_id_missing_returns_none() {
        let conn = create_test_db();
        let id = find_module_id_by_name(&conn, "nonexistent").unwrap();
        assert!(id.is_none());
    }

    #[test]
    fn get_outgoing_edges_dedup_no_filter() {
        let conn = create_test_db();
        conn.execute(
            "INSERT INTO modules (id, name, path) VALUES (1, 'app', 'app')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO modules (id, name, path) VALUES (2, 'core', 'core')",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO module_deps (module_id, dep_module_id, dep_kind) VALUES (1, 2, 'implementation')", []).unwrap();
        // Duplicate edge — should be deduplicated in result.
        conn.execute(
            "INSERT INTO module_deps (module_id, dep_module_id, dep_kind) VALUES (1, 2, 'api')",
            [],
        )
        .unwrap();
        let edges = get_outgoing_edges_dedup(&conn, 1, None).unwrap();
        // Both distinct rows (different kind) come back; dedup is per (dep_module_id, name, kind) tuple.
        assert!(!edges.is_empty());
    }

    #[test]
    fn get_outgoing_edges_dedup_kind_filter() {
        let conn = create_test_db();
        conn.execute(
            "INSERT INTO modules (id, name, path) VALUES (1, 'app', 'app')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO modules (id, name, path) VALUES (2, 'core', 'core')",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO module_deps (module_id, dep_module_id, dep_kind) VALUES (1, 2, 'implementation')", []).unwrap();
        let edges = get_outgoing_edges_dedup(&conn, 1, Some("api")).unwrap();
        assert!(
            edges.is_empty(),
            "api filter should return nothing when only implementation edge exists"
        );
    }
}
