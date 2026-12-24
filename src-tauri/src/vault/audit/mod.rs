//! Persistent query audit log (`audit.jsonl`) — append-only JSONL with
//! locked atomic compaction, secret redaction, statement size bounding,
//! in-memory filtering, stats aggregation, and safe CSV/JSON export.
//!
//! Core logic is path-parametrized so it can be unit-tested against temp
//! files without touching the real `~/.tablepro` directory.

mod sanitize;

pub(crate) use sanitize::{
    redact_sql_secrets, sanitize_error_for_audit, sanitize_sql_for_audit, truncate_with_marker,
};

use super::{file_in_config_dir, get_exports_dir, json_file};
use crate::errors::{AppError, AppResult};
use crate::models::{AuditStats, SqlLogEntry};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

/// Max audit entries retained when the log file is compacted.
const AUDIT_MAX_ENTRIES: usize = 20_000;

/// Byte threshold above which compaction triggers (~320 bytes/entry * cap).
/// Compaction trims down to `3/4` of this threshold (and at most
/// `AUDIT_MAX_ENTRIES`) so long entries never cause per-append rewrites.
const AUDIT_MAX_BYTES: u64 = (AUDIT_MAX_ENTRIES as u64) * 320;

fn get_audit_file() -> PathBuf {
    file_in_config_dir("audit.jsonl")
}

fn corrupt_quarantine_path(file: &Path) -> PathBuf {
    let mut p = file.as_os_str().to_os_string();
    p.push(".corrupt");
    PathBuf::from(p)
}

fn sanitize_entry(entry: &SqlLogEntry) -> SqlLogEntry {
    let mut clean = entry.clone();
    if let Some(ref err) = clean.error_message {
        clean.error_message = Some(sanitize_error_for_audit(&clean.query, err));
    }
    clean.query = sanitize_sql_for_audit(&clean.query);
    clean
}

/// Read raw bytes line-by-line so a single invalid UTF-8 byte or corrupt JSON
/// line never prevents valid lines from being recovered.
///
/// Missing file => `Ok((vec![], vec![]))`.
/// Real I/O error => `Err` (so compaction never wipes the log on read failure).
fn read_audit_lines_raw(file: &Path) -> AppResult<(Vec<SqlLogEntry>, Vec<Vec<u8>>)> {
    let bytes = match fs::read(file) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        Err(e) => return Err(AppError::storage_at(file, e.to_string())),
    };

    let mut valid = Vec::new();
    let mut corrupt = Vec::new();
    for raw_line in bytes.split(|&b| b == b'\n') {
        let raw_line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if raw_line.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        match std::str::from_utf8(raw_line)
            .ok()
            .and_then(|s| serde_json::from_str::<SqlLogEntry>(s).ok())
        {
            Some(entry) => valid.push(entry),
            None => corrupt.push(raw_line.to_vec()),
        }
    }
    Ok((valid, corrupt))
}

/// Persist any unparseable / invalid-UTF-8 lines into `<file>.corrupt` (owner-only)
/// before compaction replaces `<file>`, so corrupt data is never silently dropped.
fn quarantine_corrupt_lines(file: &Path, corrupt: &[Vec<u8>]) -> AppResult<()> {
    if corrupt.is_empty() {
        return Ok(());
    }
    let qpath = corrupt_quarantine_path(file);
    let mut opts = fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(&qpath)
        .map_err(|e| AppError::storage_at(&qpath, e.to_string()))?;
    json_file::restrict_file_permissions(&qpath);
    for line in corrupt {
        f.write_all(line)
            .and_then(|_| f.write_all(b"\n"))
            .map_err(|e| AppError::storage_at(&qpath, e.to_string()))?;
    }
    f.sync_all()
        .map_err(|e| AppError::storage_at(&qpath, e.to_string()))?;
    Ok(())
}

/// Append a single audit entry to `file`, serialized across threads and
/// processes. Compacts atomically when `file` exceeds `max_bytes`, trimming
/// to at most `max_entries` AND at most `3/4 * max_bytes` (always keeping at
/// least the newest entry) so long entries do not re-trigger compaction on
/// every append.
fn append_audit_to_with_limits(
    file: &Path,
    entry: &SqlLogEntry,
    max_entries: usize,
    max_bytes: u64,
) -> AppResult<()> {
    let sanitized = sanitize_entry(entry);
    let line = serde_json::to_string(&sanitized).map_err(AppError::from)?;

    json_file::with_file_lock(file, true, || {
        let current_len = match fs::metadata(file) {
            Ok(meta) => meta.len(),
            Err(e) if e.kind() == ErrorKind::NotFound => 0,
            Err(e) => return Err(AppError::storage_at(file, e.to_string())),
        };

        if current_len > max_bytes {
            let (mut entries, corrupt_lines) = read_audit_lines_raw(file)?;
            entries.push(sanitized);

            let target_bytes = ((max_bytes * 3) / 4).max(1) as usize;
            let cap_entries = max_entries.max(1);
            let mut kept_rev: Vec<String> = Vec::new();
            let mut kept_bytes: usize = 0;

            for e in entries.iter().rev() {
                let Ok(serialized) = serde_json::to_string(e) else {
                    continue;
                };
                let needed = serialized.len() + 1; // +1 for trailing '\n'
                if !kept_rev.is_empty()
                    && (kept_rev.len() >= cap_entries || kept_bytes + needed > target_bytes)
                {
                    break;
                }
                kept_bytes += needed;
                kept_rev.push(serialized);
            }
            kept_rev.reverse();

            quarantine_corrupt_lines(file, &corrupt_lines)?;

            let mut out = String::with_capacity(kept_bytes);
            for l in &kept_rev {
                out.push_str(l);
                out.push('\n');
            }
            json_file::write_bytes_atomic(file, out.as_bytes())?;
            return Ok(());
        }

        let mut opts = fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(file)
            .map_err(|e| AppError::storage_at(file, e.to_string()))?;
        json_file::restrict_file_permissions(file);
        writeln!(f, "{}", line).map_err(|e| AppError::storage_at(file, e.to_string()))
    })
}

pub(crate) fn append_audit_to(file: &Path, entry: &SqlLogEntry) -> AppResult<()> {
    append_audit_to_with_limits(file, entry, AUDIT_MAX_ENTRIES, AUDIT_MAX_BYTES)
}

pub(crate) fn load_audit_entries_from(file: &Path) -> Vec<SqlLogEntry> {
    if !file.exists() {
        return Vec::new();
    }
    let locked = json_file::with_file_lock(file, false, || read_audit_lines_raw(file));
    match locked {
        Ok((entries, _)) => entries,
        Err(_) => read_audit_lines_raw(file)
            .map(|(e, _)| e)
            .unwrap_or_default(),
    }
}

fn clear_audit_at(file: &Path) -> AppResult<()> {
    if !file.exists() {
        return Ok(());
    }
    json_file::with_file_lock(file, true, || json_file::write_bytes_atomic(file, b""))
}

/// In-memory filtering of audit entries (kept pure for testability).
fn filter_audit_entries(
    entries: Vec<SqlLogEntry>,
    limit: Option<usize>,
    connection_id: Option<&str>,
    text: Option<&str>,
    errors_only: bool,
    statement_type: Option<&str>,
) -> Vec<SqlLogEntry> {
    let text_lc = text.map(|t| t.to_lowercase());
    let type_uc = statement_type.map(|t| t.to_uppercase());
    let mut out: Vec<SqlLogEntry> = entries
        .into_iter()
        .filter(|e| {
            if errors_only && !e.is_error {
                return false;
            }
            if let Some(cid) = connection_id {
                if e.connection_id.as_deref() != Some(cid) {
                    return false;
                }
            }
            if let Some(ref t) = type_uc {
                if e.statement_type.as_deref().unwrap_or("OTHER") != t.as_str() {
                    return false;
                }
            }
            if let Some(ref needle) = text_lc {
                let in_query = e.query.to_lowercase().contains(needle);
                let in_err = e
                    .error_message
                    .as_ref()
                    .map(|m| m.to_lowercase().contains(needle))
                    .unwrap_or(false);
                if !in_query && !in_err {
                    return false;
                }
            }
            true
        })
        .collect();

    if let Some(n) = limit {
        if out.len() > n {
            out = out[out.len() - n..].to_vec();
        }
    }
    out
}

fn audit_stats_of(entries: &[SqlLogEntry]) -> AuditStats {
    let total = entries.len();
    let error_count = entries.iter().filter(|e| e.is_error).count();
    let mut sum = 0.0;
    let mut max_ms = 0.0_f64;
    let mut slowest_query: Option<String> = None;
    let mut by_type: HashMap<String, usize> = HashMap::new();

    for e in entries {
        sum += e.duration_ms;
        if e.duration_ms > max_ms {
            max_ms = e.duration_ms;
            slowest_query = Some(e.query.clone());
        }
        let key = e
            .statement_type
            .clone()
            .unwrap_or_else(|| "OTHER".to_string());
        *by_type.entry(key).or_insert(0) += 1;
    }

    AuditStats {
        total,
        error_count,
        avg_duration_ms: if total > 0 { sum / total as f64 } else { 0.0 },
        max_duration_ms: max_ms,
        slowest_query,
        by_statement_type: by_type,
    }
}

/// Neutralize spreadsheet formula injection (`=`, `+`, `-`, `@`, `\t`, `\r`,
/// or leading whitespace followed by `=`, `+`, `-`, `@`) by prepending `'`.
fn neutralize_csv_formula(s: &str) -> Cow<'_, str> {
    let is_trigger = |c: char| matches!(c, '=' | '+' | '-' | '@' | '\t' | '\r');
    let first_bad = s.chars().next().is_some_and(is_trigger);
    let trimmed_bad = s.trim_start().chars().next().is_some_and(is_trigger);
    if first_bad || trimmed_bad {
        Cow::Owned(format!("'{}", s))
    } else {
        Cow::Borrowed(s)
    }
}

/// Quote a CSV cell per RFC 4180 after neutralizing spreadsheet formula triggers.
fn quote_csv_field(s: &str) -> String {
    let safe = neutralize_csv_formula(s);
    format!("\"{}\"", safe.replace('"', "\"\""))
}

fn serialize_audit(entries: &[SqlLogEntry], format: &str) -> AppResult<String> {
    match format {
        "csv" => {
            let mut out = String::from(
                "id,timestamp,connection,environment,statement_type,duration_ms,is_error,error_message,query\n",
            );
            for e in entries {
                let dur = e.duration_ms.to_string();
                let is_err = e.is_error.to_string();
                out.push_str(&format!(
                    "{},{},{},{},{},{},{},{},{}\n",
                    quote_csv_field(&e.id),
                    quote_csv_field(&e.timestamp),
                    quote_csv_field(e.connection_name.as_deref().unwrap_or("")),
                    quote_csv_field(e.environment.as_deref().unwrap_or("")),
                    quote_csv_field(e.statement_type.as_deref().unwrap_or("OTHER")),
                    quote_csv_field(&dur),
                    quote_csv_field(&is_err),
                    quote_csv_field(e.error_message.as_deref().unwrap_or("")),
                    quote_csv_field(&e.query),
                ));
            }
            Ok(out)
        }
        "json" => serde_json::to_string_pretty(entries).map_err(AppError::from),
        other => Err(AppError::validation(format!(
            "Unsupported audit export format '{}' (expected 'csv' or 'json')",
            other
        ))),
    }
}

fn export_audit_to(audit_file: &Path, exports_dir: &Path, format: &str) -> AppResult<String> {
    let ext = match format {
        "csv" => "csv",
        "json" => "json",
        other => {
            return Err(AppError::validation(format!(
                "Unsupported audit export format '{}' (expected 'csv' or 'json')",
                other
            )));
        }
    };
    let entries = load_audit_entries_from(audit_file);
    let content = serialize_audit(&entries, format)?;
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let path = exports_dir.join(format!("audit-{}.{}", ts, ext));
    json_file::write_bytes_atomic(&path, content.as_bytes())?;
    Ok(path.to_string_lossy().to_string())
}

// ---- Public API used by services (wired to the real ~/.tablepro paths) ----

/// Append a single audit entry.
/// Returns an error instead of swallowing it: the service layer decides
/// whether to degrade gracefully or surface a warning to the user.
pub fn append_audit(entry: &SqlLogEntry) -> AppResult<()> {
    append_audit_to(&get_audit_file(), entry)
}

/// Load audit entries filtered by connection / text / error-only / statement type.
/// `text` matches query or error message (case-insensitive substring).
pub fn load_audit_filtered(
    limit: Option<usize>,
    connection_id: Option<&str>,
    text: Option<&str>,
    errors_only: bool,
    statement_type: Option<&str>,
) -> Vec<SqlLogEntry> {
    filter_audit_entries(
        load_audit_entries_from(&get_audit_file()),
        limit,
        connection_id,
        text,
        errors_only,
        statement_type,
    )
}

pub fn clear_audit() -> AppResult<()> {
    clear_audit_at(&get_audit_file())
}

pub fn audit_stats() -> AuditStats {
    audit_stats_of(&load_audit_entries_from(&get_audit_file()))
}

/// Serialize audit entries to a CSV or JSON export file inside `~/.tablepro/exports/`.
pub fn export_audit(format: &str) -> AppResult<String> {
    export_audit_to(&get_audit_file(), &get_exports_dir(), format)
}

#[cfg(test)]
mod tests;
