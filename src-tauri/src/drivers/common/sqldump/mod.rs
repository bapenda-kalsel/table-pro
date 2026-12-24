//! Streaming reader for SQL dump files (`.sql` / `.sql.gz`).
//!
//! Splits the input into executable statements without loading the whole
//! dump into memory. Handles per-dialect quoting and comment rules, the
//! mysql-client `DELIMITER` directive (Adminer/mysqldump routine dumps),
//! and PostgreSQL dollar-quoted strings. `.gz` input is detected by magic
//! bytes, not by file extension.

use crate::errors::{AppError, AppResult};
use crate::models::RestoreReport;
use flate2::read::MultiGzDecoder;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const READ_CHUNK: usize = 64 * 1024;
/// Max bytes scanned forward to recognize a `$tag$` dollar-quote opener.
const MAX_DOLLAR_TAG: usize = 32;
/// Lookahead needed for multi-byte openers (`-- `, `/*`, `/*!`).
const MAX_TOKEN: usize = 4;

/// Which engine wrote the dump — controls quote/comment/escape rules.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DumpDialect {
    Mysql,
    Postgres,
    Sqlite,
}

/// One parsed statement; `index` is its 1-based position in the dump.
pub struct DumpStatement {
    pub index: usize,
    pub sql: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Normal,
    SingleQuote,
    DoubleQuote,
    Backtick,
    LineComment,
    /// Depth — PostgreSQL allows nested `/* */` comments.
    BlockComment(u8),
    DollarQuote,
}

fn read_err(e: std::io::Error) -> AppError {
    AppError::storage(format!("Dump read failed: {}", e))
}

/// Counts raw (compressed) bytes flowing through the file layer so restore
/// can report progress even when the decompressed size is unknown.
struct CountReader<R> {
    inner: R,
    count: Arc<AtomicU64>,
}

impl<R: Read> Read for CountReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

/// Progress callback: (file bytes consumed, file size, statements executed).
pub type RestoreProgressFn = Arc<dyn Fn(u64, u64, u64) + Send + Sync>;

/// Strip Adminer's legacy `WITH (oids = false)` trailer — PostgreSQL 12+
/// rejects `oids` as a storage parameter, so pg dumps from Adminer would
/// otherwise fail on every `CREATE TABLE`.
pub fn strip_pg_oids_clause(sql: &str) -> String {
    let trimmed = sql.trim_end_matches(|c: char| c == ';' || c.is_whitespace());
    let lower = trimmed.to_lowercase();
    if let Some(wpos) = lower.rfind("with") {
        let compact: String = lower[wpos..]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        if compact == "with(oids=false)" {
            return trimmed[..wpos].trim_end().to_string();
        }
    }
    sql.to_string()
}

/// Execution tuning for [`execute_dump`].
#[derive(Default)]
pub struct ExecOpts {
    /// Skip mysql `USE` statements — the dump always restores into the
    /// connection's own database (running `USE` on a pooled connection
    /// would poison it for later queries).
    pub skip_use: bool,
    /// Per-statement normalization applied before execution (e.g.
    /// [`strip_pg_oids_clause`]).
    pub transform: Option<fn(&str) -> String>,
    /// Throttled progress callback.
    pub progress: Option<RestoreProgressFn>,
}

/// Incrementally pulls bytes and yields statements. Comments stay in the
/// emitted statement text — `/*!...*/` version comments are real code on
/// MySQL and harmless comments elsewhere.
pub struct StatementReader {
    rdr: BufReader<Box<dyn Read + Send>>,
    dialect: DumpDialect,
    compressed: bool,
    delim: Vec<u8>,
    chunk: Vec<u8>,
    pos: usize,
    eof: bool,
    stmt: Vec<u8>,
    next_index: usize,
    state: State,
    dollar_tag: Vec<u8>,
    /// True while the current line has only produced whitespace — a
    /// `DELIMITER`/`\`-directive may still follow.
    line_start: bool,
    done: bool,
    /// Raw file bytes consumed (compressed side) for progress reporting.
    bytes_read: Arc<AtomicU64>,
    total_bytes: u64,
}

impl StatementReader {
    /// Open a dump file; gzip is sniffed via the `1f 8b` magic.
    pub fn open(path: &Path, dialect: DumpDialect) -> AppResult<Self> {
        let file = File::open(path).map_err(|e| {
            AppError::storage_at(path, format!("Cannot open dump file: {}", e))
        })?;
        let total_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
        let bytes_read = Arc::new(AtomicU64::new(0));
        let counted = CountReader {
            inner: file,
            count: bytes_read.clone(),
        };
        let mut peek = BufReader::with_capacity(READ_CHUNK, counted);
        let compressed = peek
            .fill_buf()
            .map_err(|e| AppError::storage_at(path, format!("Cannot read dump file: {}", e)))?
            .starts_with(&[0x1f, 0x8b]);
        // MultiGzDecoder: Adminer emits one gzip member per streamed chunk —
        // a single-member decoder would stop after the first ~150KB.
        let inner: Box<dyn Read + Send> = if compressed {
            Box::new(MultiGzDecoder::new(peek))
        } else {
            Box::new(peek)
        };
        Ok(Self {
            rdr: BufReader::with_capacity(READ_CHUNK, inner),
            dialect,
            compressed,
            delim: vec![b';'],
            chunk: Vec::with_capacity(READ_CHUNK),
            pos: 0,
            eof: false,
            stmt: Vec::with_capacity(4096),
            next_index: 0,
            state: State::Normal,
            dollar_tag: Vec::new(),
            line_start: true,
            done: false,
            bytes_read,
            total_bytes,
        })
    }

    pub fn compressed(&self) -> bool {
        self.compressed
    }

    /// (file bytes consumed, total file bytes) — compressed side, so the
    /// fraction is meaningful even for gzip input.
    pub fn progress_bytes(&self) -> (u64, u64) {
        (self.bytes_read.load(Ordering::Relaxed), self.total_bytes)
    }

    /// Next executable statement, or `None` at end of input. A trailing
    /// statement without a terminator is still emitted.
    pub fn next_statement(&mut self) -> AppResult<Option<DumpStatement>> {
        if self.done {
            return Ok(None);
        }
        loop {
            if self.state == State::Normal
                && self.line_start
                && (self.delimiter_directive()? || self.meta_directive()?)
            {
                continue;
            }
            if !self.ensure(1).map_err(read_err)? {
                self.done = true;
                return Ok(self.take_statement());
            }
            match self.state {
                State::Normal => {
                    if let Some(s) = self.step_normal()? {
                        return Ok(Some(s));
                    }
                }
                State::SingleQuote | State::DoubleQuote | State::Backtick => {
                    self.step_quote()?;
                }
                State::LineComment => self.step_line_comment(),
                State::BlockComment(_) => self.step_block_comment()?,
                State::DollarQuote => self.step_dollar()?,
            }
        }
    }

    // ---- input buffer -------------------------------------------------

    fn fill(&mut self) -> std::io::Result<()> {
        if self.eof {
            return Ok(());
        }
        if self.pos > READ_CHUNK {
            self.chunk.drain(..self.pos);
            self.pos = 0;
        }
        let mut tmp = [0u8; 8192];
        let n = self.rdr.read(&mut tmp)?;
        if n == 0 {
            self.eof = true;
        } else {
            self.chunk.extend_from_slice(&tmp[..n]);
        }
        Ok(())
    }

    /// Ensure at least `n` unconsumed bytes (or EOF). True when satisfied.
    fn ensure(&mut self, n: usize) -> std::io::Result<bool> {
        while self.chunk.len() - self.pos < n && !self.eof {
            self.fill()?;
        }
        Ok(self.chunk.len() - self.pos >= n)
    }

    fn avail(&self) -> &[u8] {
        &self.chunk[self.pos..]
    }

    fn push(&mut self, b: u8) {
        self.stmt.push(b);
        self.pos += 1;
        if b == b'\n' {
            self.line_start = true;
        } else if !b.is_ascii_whitespace() {
            self.line_start = false;
        }
    }

    /// Fill until a `\n` is available or EOF; returns the newline's index
    /// in `avail()` (or the remaining length at EOF).
    fn fill_to_line_end(&mut self) -> AppResult<usize> {
        loop {
            if let Some(nl) = self.avail().iter().position(|&b| b == b'\n') {
                return Ok(nl);
            }
            if self.eof {
                return Ok(self.avail().len());
            }
            self.fill().map_err(read_err)?;
        }
    }

    // ---- statement emission -------------------------------------------

    /// Emit the buffered statement if it holds more than whitespace and
    /// non-executable comments.
    fn take_statement(&mut self) -> Option<DumpStatement> {
        let raw = std::mem::take(&mut self.stmt);
        self.line_start = true;
        if !has_content(&raw) {
            return None;
        }
        self.next_index += 1;
        Some(DumpStatement {
            index: self.next_index,
            sql: String::from_utf8_lossy(&raw).trim().to_string(),
        })
    }

    // ---- Normal state ---------------------------------------------------

    fn step_normal(&mut self) -> AppResult<Option<DumpStatement>> {
        // Statement terminator (may be multi-byte after a DELIMITER
        // directive, e.g. `;;` or `//`).
        if self.avail()[0] == self.delim[0] {
            if self.avail().len() < self.delim.len() && !self.eof {
                self.ensure(self.delim.len()).map_err(read_err)?;
            }
            if self.avail().starts_with(&self.delim) {
                self.pos += self.delim.len();
                return Ok(self.take_statement());
            }
        }

        let b = self.avail()[0];

        // Multi-byte openers may straddle the read boundary — refill so
        // `--`, `/*`, `/*!` and `$tag$` are never inspected half-visible.
        if (b == b'-' || b == b'/' || (b == b'$' && self.dialect == DumpDialect::Postgres))
            && self.avail().len() < MAX_TOKEN
            && !self.eof
        {
            self.ensure(MAX_TOKEN).map_err(read_err)?;
            return Ok(None);
        }

        match b {
            b'\'' => self.state = State::SingleQuote,
            b'"' => self.state = State::DoubleQuote,
            b'`' if self.dialect == DumpDialect::Mysql => self.state = State::Backtick,
            b'#' if self.dialect == DumpDialect::Mysql => self.state = State::LineComment,
            b'-' if self.avail().get(1) == Some(&b'-') => {
                // MySQL only treats `-- ` as a comment (whitespace required);
                // `--x` is an expression there but a comment elsewhere.
                let is_comment = self.dialect != DumpDialect::Mysql
                    || self
                        .avail()
                        .get(2)
                        .map_or(true, |c| c.is_ascii_whitespace());
                if is_comment {
                    self.state = State::LineComment;
                }
            }
            b'/' if self.avail().get(1) == Some(&b'*') => {
                // `/*!...*/` is EXECUTABLE code on MySQL — scan it as normal
                // text so a `;` inside still terminates the statement.
                let versioned =
                    self.dialect == DumpDialect::Mysql && self.avail().get(2) == Some(&b'!');
                if !versioned {
                    self.state = State::BlockComment(1);
                }
            }
            b'$' if self.dialect == DumpDialect::Postgres => {
                if let Some(tag) = self.match_dollar_tag()? {
                    // Consume the opening tag into the statement here —
                    // from now on only a matching closing tag exits.
                    self.stmt.extend_from_slice(&tag);
                    self.pos += tag.len();
                    self.dollar_tag = tag;
                    self.state = State::DollarQuote;
                    return Ok(None);
                }
            }
            _ => {}
        }

        let b = self.avail()[0];
        self.push(b);
        Ok(None)
    }

    // ---- line-start DELIMITER directive ---------------------------------

    /// Consume a `DELIMITER <tok>` directive line (mysql client / Adminer
    /// routine dumps). Returns true when a directive was consumed.
    fn delimiter_directive(&mut self) -> AppResult<bool> {
        const KW: &[u8] = b"delimiter";
        if self.avail().len() < 32 && !self.eof {
            self.ensure(32).map_err(read_err)?;
        }
        let a = self.avail();
        let mut i = 0;
        while i < a.len() && (a[i] == b' ' || a[i] == b'\t') {
            i += 1;
        }
        if a.len() - i < KW.len() + 1
            || !a[i..i + KW.len()].eq_ignore_ascii_case(KW)
            || !matches!(a[i + KW.len()], b' ' | b'\t')
        {
            return Ok(false);
        }

        // It's a directive: copy the line out, parse the new terminator
        // token, then consume the line without adding it to the statement.
        let nl = self.fill_to_line_end()?;
        let consume = nl + usize::from(nl < self.avail().len());
        let line = self.avail()[..nl].to_vec();
        let mut j = i + KW.len();
        while j < line.len() && (line[j] == b' ' || line[j] == b'\t') {
            j += 1;
        }
        let tok_start = j;
        while j < line.len() && !line[j].is_ascii_whitespace() {
            j += 1;
        }
        let token = &line[tok_start..j];
        if !token.is_empty() {
            self.delim = token.to_vec();
        }
        self.pos += consume;
        Ok(true)
    }

    /// Consume a psql-style `\` meta-command line (`\connect`, `\i`, `\.`)
    /// — Adminer pg dumps start with one. Not server SQL: skipped.
    fn meta_directive(&mut self) -> AppResult<bool> {
        if self.dialect != DumpDialect::Postgres {
            return Ok(false);
        }
        let a = self.avail();
        let mut i = 0;
        while i < a.len() && (a[i] == b' ' || a[i] == b'\t') {
            i += 1;
        }
        if a.get(i) != Some(&b'\\') {
            return Ok(false);
        }
        let nl = self.fill_to_line_end()?;
        self.pos += nl + usize::from(nl < self.avail().len());
        Ok(true)
    }

    // ---- quoted / comment states ----------------------------------------

    fn step_quote(&mut self) -> AppResult<()> {
        let (q, backslash_esc) = match self.state {
            // Only MySQL treats `\` as an escape inside strings.
            State::SingleQuote => (b'\'', self.dialect == DumpDialect::Mysql),
            State::DoubleQuote => (b'"', self.dialect == DumpDialect::Mysql),
            _ => (b'`', false),
        };
        let b = self.avail()[0];
        self.push(b);
        if backslash_esc && b == b'\\' {
            if self.avail().is_empty() && !self.eof {
                self.ensure(1).map_err(read_err)?;
            }
            if let Some(&n) = self.avail().first() {
                self.push(n);
            }
            return Ok(());
        }
        if b == q {
            // Refill so a `''`/`""` pair straddling the boundary is seen.
            if self.avail().is_empty() && !self.eof {
                self.ensure(1).map_err(read_err)?;
            }
            if self.avail().first() == Some(&q) {
                self.push(q);
            } else {
                self.state = State::Normal;
            }
        }
        Ok(())
    }

    fn step_line_comment(&mut self) {
        match self.avail().iter().position(|&b| b == b'\n') {
            Some(i) => {
                let n = i + 1;
                self.stmt.extend_from_slice(&self.chunk[self.pos..self.pos + n]);
                self.pos += n;
                self.line_start = true;
                self.state = State::Normal;
            }
            None => {
                let n = self.avail().len();
                self.stmt.extend_from_slice(&self.chunk[self.pos..self.pos + n]);
                self.pos += n;
            }
        }
    }

    fn step_block_comment(&mut self) -> AppResult<()> {
        let depth = match self.state {
            State::BlockComment(d) => d,
            _ => return Ok(()),
        };
        if self.avail().len() < 2 && !self.eof {
            self.ensure(2).map_err(read_err)?;
            return Ok(());
        }
        let a = self.avail();
        let (b, next) = (a[0], a.get(1).copied());
        if b == b'/' && next == Some(b'*') && self.dialect == DumpDialect::Postgres {
            self.push(b'/');
            self.push(b'*');
            self.state = State::BlockComment(depth.saturating_add(1));
        } else if b == b'*' && next == Some(b'/') {
            self.push(b'*');
            self.push(b'/');
            self.state = if depth <= 1 {
                State::Normal
            } else {
                State::BlockComment(depth - 1)
            };
        } else {
            self.push(b);
        }
        Ok(())
    }

    fn step_dollar(&mut self) -> AppResult<()> {
        let tlen = self.dollar_tag.len();
        let a = self.avail();
        if a.len() < tlen && self.dollar_tag.starts_with(a) && !self.eof {
            self.ensure(tlen).map_err(read_err)?;
            return Ok(());
        }
        if self.avail().starts_with(&self.dollar_tag) {
            let tag = std::mem::take(&mut self.dollar_tag);
            self.stmt.extend_from_slice(&tag);
            self.pos += tlen;
            self.state = State::Normal;
        } else {
            let b = self.avail()[0];
            self.push(b);
        }
        Ok(())
    }

    /// Try to match a `$tag$` opener at the current position.
    fn match_dollar_tag(&mut self) -> AppResult<Option<Vec<u8>>> {
        let _ = self.ensure(MAX_DOLLAR_TAG + 2).map_err(read_err)?;
        let a = self.avail();
        let mut i = 1;
        while i < a.len() && i <= MAX_DOLLAR_TAG {
            let c = a[i];
            if c == b'$' {
                return Ok(Some(a[..=i].to_vec()));
            }
            let valid = c.is_ascii_alphanumeric() || c == b'_';
            if !valid || (i == 1 && c.is_ascii_digit()) {
                return Ok(None);
            }
            i += 1;
        }
        Ok(None)
    }
}

/// True when the buffer holds anything besides whitespace and
/// non-executable comments (`/*!...*/` counts — it is real code on MySQL).
fn has_content(buf: &[u8]) -> bool {
    let mut i = 0;
    while i < buf.len() {
        let b = buf[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'-' && buf.get(i + 1) == Some(&b'-') {
            while i < buf.len() && buf[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'#' {
            while i < buf.len() && buf[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && buf.get(i + 1) == Some(&b'*') {
            if buf.get(i + 2) == Some(&b'!') {
                return true;
            }
            i += 2;
            while i + 1 < buf.len() && !(buf[i] == b'*' && buf[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(buf.len());
            continue;
        }
        return true;
    }
    false
}

/// Execute every statement from `reader` on one dedicated connection.
/// Per-statement failures are collected into `report` (restore continues).
pub async fn execute_dump<DB>(
    reader: &mut StatementReader,
    conn: &mut sqlx::pool::PoolConnection<DB>,
    report: &mut RestoreReport,
    opts: &ExecOpts,
) -> AppResult<()>
where
    DB: sqlx::Database,
    for<'q> DB::Arguments<'q>: sqlx::IntoArguments<'q, DB>,
    for<'e> &'e mut DB::Connection: sqlx::Executor<'e, Database = DB>,
{
    let mut last_bytes = 0u64;
    while let Some(stmt) = reader.next_statement()? {
        report.statements_total += 1;
        if opts.skip_use && crate::models::detect_statement_type(&stmt.sql) == "USE" {
            report.statements_skipped += 1;
            continue;
        }
        let sql = match opts.transform {
            Some(f) => f(&stmt.sql),
            None => stmt.sql,
        };
        match sqlx::query(&sql).execute(&mut **conn).await {
            Ok(_) => report.statements_ok += 1,
            Err(e) => report.record_error(stmt.index, &sql, e.to_string()),
        }
        if let Some(emit) = &opts.progress {
            let (done, total) = reader.progress_bytes();
            let bucket = (total / 200).max(1);
            if done.saturating_sub(last_bytes) >= bucket || report.statements_total % 100 == 0 {
                emit(done, total, report.statements_total as u64);
                last_bytes = done;
            }
        }
    }
    if let Some(emit) = &opts.progress {
        let (done, total) = reader.progress_bytes();
        emit(done, total, report.statements_total as u64);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
