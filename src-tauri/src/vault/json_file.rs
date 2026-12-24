//! Atomic JSON-list persistence with a cross-process advisory lock.
//!
//! Rules enforced here:
//! - A missing file is an empty collection (first run).
//! - A file that exists but cannot be read or parsed is a hard error —
//!   never silently treated as empty, otherwise the next save would
//!   destroy the user's real data.
//! - Writes go to a sibling temp file and are renamed over the target,
//!   so readers never observe a torn write.
//! - Read-modify-write cycles hold an OS-level lock on a `.lock` sibling,
//!   so two TablePro processes cannot lose each other's updates.

use crate::errors::{AppError, AppResult};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::collections::HashMap;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

fn lock_path_for(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_os_string();
    p.push(".lock");
    PathBuf::from(p)
}

/// Per-path in-process mutex registry. Combined with `fd_lock`, this
/// guarantees mutual exclusion both across threads within the same process
/// (even on platforms where OS advisory locks are per-process) and across
/// separate TablePro processes.
fn process_mutex_for(lock_path: &Path) -> Arc<Mutex<()>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let registry = REGISTRY.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = registry.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(lock_path.to_path_buf())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Run `f` while holding an in-process mutex and an OS advisory file lock
/// on `<path>.lock`. `exclusive == true` acquires a write lock; `false`
/// acquires a shared OS read lock (still serialized in-process).
pub(crate) fn with_file_lock<T, F>(path: &Path, exclusive: bool, f: F) -> AppResult<T>
where
    F: FnOnce() -> AppResult<T>,
{
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    if !dir.as_os_str().is_empty() {
        std::fs::create_dir_all(dir).map_err(|e| AppError::storage_at(dir, e.to_string()))?;
    }

    let lock_path = lock_path_for(path);
    let proc_mutex = process_mutex_for(&lock_path);
    let _proc_guard = proc_mutex.lock().unwrap_or_else(|e| e.into_inner());

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let lock_file = opts
        .open(&lock_path)
        .map_err(|e| AppError::storage_at(&lock_path, e.to_string()))?;
    restrict_file_permissions(&lock_path);

    let mut lock = fd_lock::RwLock::new(lock_file);
    if exclusive {
        let _guard = lock
            .write()
            .map_err(|e| AppError::storage(format!("vault file lock failed: {}", e)))?;
        f()
    } else {
        let _guard = lock
            .read()
            .map_err(|e| AppError::storage(format!("vault file lock failed: {}", e)))?;
        f()
    }
}

/// Write raw bytes to `path` atomically (sibling temp file, fsync,
/// owner-only permissions, rename).
pub(crate) fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> AppResult<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    if !dir.as_os_str().is_empty() {
        std::fs::create_dir_all(dir).map_err(|e| AppError::storage_at(dir, e.to_string()))?;
    }

    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(AppError::from)?;
    restrict_file_permissions(tmp.path());
    tmp.write_all(bytes).map_err(AppError::from)?;
    tmp.as_file().sync_all().map_err(AppError::from)?;
    // Persist replaces the destination on all supported platforms.
    tmp.persist(path)
        .map_err(|e| AppError::storage_at(path, e.error.to_string()))?;
    restrict_file_permissions(path);
    Ok(())
}

/// Read UTF-8 text from `path`.
/// Missing => `Ok(None)`; invalid UTF-8 => `Err(StorageCorrupt)`; I/O error => `Err(Storage)`.
fn read_utf8_optional(path: &Path) -> AppResult<Option<String>> {
    match std::fs::read(path) {
        Ok(bytes) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|e| AppError::storage_corrupt(path, format!("invalid UTF-8: {}", e))),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(AppError::storage_at(path, e.to_string())),
    }
}

/// Load a JSON list file.
/// Missing => `Ok(vec![])`; unreadable/corrupt => `Err` (never data loss).
pub fn load_list<T: DeserializeOwned>(path: &Path) -> AppResult<Vec<T>> {
    let Some(content) = read_utf8_optional(path)? else {
        return Ok(Vec::new());
    };
    serde_json::from_str(&content).map_err(|e| AppError::storage_corrupt(path, e.to_string()))
}

/// Replace `path` with `items` serialized as pretty JSON, atomically.
pub fn write_list_atomic<T: Serialize>(path: &Path, items: &[T]) -> AppResult<()> {
    let json = serde_json::to_string_pretty(items).map_err(AppError::from)?;
    write_bytes_atomic(path, json.as_bytes())
}

/// Run a read-modify-write cycle on `path` under the process + OS advisory lock.
pub fn update_list<T, F>(path: &Path, f: F) -> AppResult<()>
where
    T: DeserializeOwned + Serialize,
    F: FnOnce(&mut Vec<T>) -> AppResult<()>,
{
    with_file_lock(path, true, || {
        let mut items = load_list(path)?;
        f(&mut items)?;
        write_list_atomic(path, &items)
    })
}

/// Load a single JSON document.
/// Missing => `Ok(None)`; unreadable/corrupt => `Err`.
pub fn load_doc<T: DeserializeOwned>(path: &Path) -> AppResult<Option<T>> {
    let Some(content) = read_utf8_optional(path)? else {
        return Ok(None);
    };
    serde_json::from_str(&content)
        .map(Some)
        .map_err(|e| AppError::storage_corrupt(path, e.to_string()))
}

/// Write a single JSON document atomically (temp file + rename).
pub fn write_doc_atomic<T: Serialize>(path: &Path, value: &T) -> AppResult<()> {
    let json = serde_json::to_string_pretty(value).map_err(AppError::from)?;
    write_bytes_atomic(path, json.as_bytes())
}

/// Owner-only permissions on Unix; ACLs govern on Windows.
#[cfg(unix)]
pub(crate) fn restrict_file_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}
#[cfg(not(unix))]
pub(crate) fn restrict_file_permissions(_path: &Path) {}

/// Owner-only directory permissions (`0o700`) on Unix; ACLs govern on Windows.
#[cfg(unix)]
pub(crate) fn restrict_dir_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
}
#[cfg(not(unix))]
pub(crate) fn restrict_dir_permissions(_path: &Path) {}

#[cfg(test)]
mod tests;
