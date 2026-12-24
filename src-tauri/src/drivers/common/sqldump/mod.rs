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
    Quote {
        end: u8,
        escape: bool,
    },
    LineComment,
    /// Depth — PostgreSQL allows nested `/* */` comments.
    BlockComment(usize),
    DollarQuote,
}

// SQLite closes a trigger at the first END following a body statement's
// semicolon. In particular, a CASE ... END inside the body is not that END.
#[derive(Clone, Copy, Default)]
enum SqliteTrigger {
    #[default]
    Start,
    Create,
    CreateTemp,
    Header,
    Body,
    AfterBodyStatement,
    End,
    Other,
}

impl SqliteTrigger {
    fn token(self, token: &[u8]) -> Self {
        let keyword = |word: &[u8]| token.eq_ignore_ascii_case(word);
        match self {
            Self::Start if keyword(b"CREATE") => Self::Create,
            Self::Create if keyword(b"TEMP") || keyword(b"TEMPORARY") => Self::CreateTemp,
            Self::Create | Self::CreateTemp if keyword(b"TRIGGER") => Self::Header,
            Self::Header if keyword(b"BEGIN") => Self::Body,
            Self::Header => Self::Header,
            Self::AfterBodyStatement if keyword(b"END") => Self::End,
            Self::Body | Self::AfterBodyStatement | Self::End => Self::Body,
            _ => Self::Other,
        }
    }

    fn ends_at_semicolon(&mut self) -> bool {
        match self {
            Self::Body | Self::AfterBodyStatement => {
                *self = Self::AfterBodyStatement;
                false
            }
            _ => true,
        }
    }
}

// PostgreSQL 14+ SQL-standard routine bodies (`BEGIN ATOMIC ...; END;`)
// contain inner semicolons and close at the first `END` that starts a body
// statement (not a `CASE ... END` inside one). `begin` and `atomic` are legal
// names elsewhere, so only `CREATE [OR REPLACE] FUNCTION|PROCEDURE` counts.
#[derive(Clone, Copy, Default)]
enum PgAtomic {
    #[default]
    Start,
    Create,
    Routine,
    SawBegin,
    Body,
    BodyStatementStart,
    Other,
}

impl PgAtomic {
    fn token(self, token: &[u8]) -> Self {
        let keyword = |word: &[u8]| token.eq_ignore_ascii_case(word);
        match self {
            Self::Start if keyword(b"CREATE") => Self::Create,
            Self::Create if keyword(b"OR") || keyword(b"REPLACE") => Self::Create,
            Self::Create if keyword(b"FUNCTION") || keyword(b"PROCEDURE") => Self::Routine,
            Self::Routine | Self::SawBegin if keyword(b"BEGIN") => Self::SawBegin,
            Self::SawBegin if keyword(b"ATOMIC") => Self::BodyStatementStart,
            Self::Routine | Self::SawBegin => Self::Routine,
            Self::BodyStatementStart if keyword(b"END") => Self::Other,
            Self::Body | Self::BodyStatementStart => Self::Body,
            Self::Start | Self::Create | Self::Other => Self::Other,
        }
    }

    fn ends_at_semicolon(&mut self) -> bool {
        match self {
            Self::Body | Self::BodyStatementStart => {
                *self = Self::BodyStatementStart;
                false
            }
            _ => true,
        }
    }
}

fn ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || !b.is_ascii()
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
    let lower = trimmed.to_ascii_lowercase();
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
    executable_comment: bool,
    dollar_tag: Vec<u8>,
    /// True while the current line has only produced whitespace — a
    /// `DELIMITER`/`\`-directive may still follow.
    line_start: bool,
    done: bool,
    first_read: bool,
    sqlite_trigger: SqliteTrigger,
    pg_atomic: PgAtomic,
    mysql_backslash_escapes: bool,
    mysql_ansi_quotes: bool,
    /// Raw file bytes consumed (compressed side) for progress reporting.
    bytes_read: Arc<AtomicU64>,
    total_bytes: u64,
}

impl StatementReader {
    /// Open a dump file; gzip is sniffed via the `1f 8b` magic.
    pub fn open(path: &Path, dialect: DumpDialect) -> AppResult<Self> {
        let file = File::open(path)
            .map_err(|e| AppError::storage_at(path, format!("Cannot open dump file: {}", e)))?;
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
            executable_comment: false,
            dollar_tag: Vec::new(),
            line_start: true,
            done: false,
            first_read: true,
            sqlite_trigger: SqliteTrigger::Start,
            pg_atomic: PgAtomic::Start,
            mysql_backslash_escapes: true,
            mysql_ansi_quotes: false,
            bytes_read,
            total_bytes,
        })
    }

    pub fn compressed(&self) -> bool {
        self.compressed
    }

    fn set_mysql_sql_mode(&mut self, mode: &str) {
        self.mysql_backslash_escapes = !mode.split(',').any(|m| m == "NO_BACKSLASH_ESCAPES");
        self.mysql_ansi_quotes = mode.split(',').any(|m| m == "ANSI_QUOTES");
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
        if self.first_read {
            self.first_read = false;
            self.ensure(3).map_err(read_err)?;
            if self.avail().starts_with(b"\xef\xbb\xbf") {
                self.pos += 3;
            }
        }
        loop {
            if self.state == State::Normal
                && self.line_start
                && self.ensure(1).map_err(read_err)?
                && (self.delimiter_directive()? || self.meta_directive()?)
            {
                continue;
            }
            if !self.ensure(1).map_err(read_err)? {
                self.done = true;
                return self.take_statement();
            }
            match self.state {
                State::Normal => {
                    if let Some(s) = self.step_normal()? {
                        return Ok(Some(s));
                    }
                }
                State::Quote { end, escape } => {
                    self.step_quote(end, escape)?;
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
    fn take_statement(&mut self) -> AppResult<Option<DumpStatement>> {
        let raw = std::mem::take(&mut self.stmt);
        self.sqlite_trigger = SqliteTrigger::Start;
        self.pg_atomic = PgAtomic::Start;
        self.executable_comment = false;
        let code = leading_code(&raw, self.dialect);
        if code.is_empty() {
            return Ok(None);
        }
        self.next_index += 1;
        let sql = String::from_utf8(raw).map_err(|_| {
            AppError::validation(format!(
                "SQL dump statement {} is not valid UTF-8{}",
                self.next_index,
                if self.dialect == DumpDialect::Mysql {
                    ". Re-export with mysqldump --hex-blob and a UTF-8 character set."
                } else {
                    ""
                }
            ))
        })?;
        if self.dialect == DumpDialect::Postgres && postgres_copy_from_stdin(sql.trim()) {
            self.done = true;
            return Err(AppError::unsupported(
                "PostgreSQL COPY FROM STDIN dumps are unsupported. Re-export with pg_dump --inserts.",
            ));
        }
        Ok(Some(DumpStatement {
            index: self.next_index,
            sql: sql.trim().to_string(),
        }))
    }

    // ---- Normal state ---------------------------------------------------

    fn step_normal(&mut self) -> AppResult<Option<DumpStatement>> {
        if self.avail()[0] == self.delim[0] {
            self.ensure(self.delim.len()).map_err(read_err)?;
            if self.avail().starts_with(&self.delim) {
                let ends = match self.dialect {
                    DumpDialect::Sqlite => self.sqlite_trigger.ends_at_semicolon(),
                    DumpDialect::Postgres => self.pg_atomic.ends_at_semicolon(),
                    DumpDialect::Mysql => true,
                };
                if ends {
                    self.pos += self.delim.len();
                    return self.take_statement();
                }
                self.push(b';');
                return Ok(None);
            }
        }

        let b = self.avail()[0];
        if b == b'-' || b == b'/' {
            self.ensure(MAX_TOKEN + 1).map_err(read_err)?;
        }
        let mysql = self.dialect == DumpDialect::Mysql;
        let mut comment = true;
        match b {
            b'#' if mysql => self.state = State::LineComment,
            b'-' if self.avail().get(1) == Some(&b'-')
                && (!mysql || self.avail().get(2).is_none_or(u8::is_ascii_whitespace)) =>
            {
                self.state = State::LineComment;
            }
            b'/' if self.avail().get(1) == Some(&b'*') => {
                // Preserve MySQL executable comments as a whole, including
                // any semicolons inside the comment wrapper.
                self.executable_comment = mysql && mysql_executable_comment(self.avail()).is_some();
                self.state = State::BlockComment(1);
            }
            _ => comment = false,
        }
        if comment {
            // Consume both opener bytes so an opener's '*' cannot be
            // mistaken for the first byte of the closer.
            self.push(b);
            if self.state == State::BlockComment(1) {
                self.push(b'*');
            }
            return Ok(None);
        }

        if self.dialect == DumpDialect::Sqlite && !b.is_ascii_whitespace() {
            let start = self.stmt.len();
            while self.ensure(1).map_err(read_err)? && ident_byte(self.avail()[0]) {
                self.push(self.avail()[0]);
            }
            self.sqlite_trigger = self.sqlite_trigger.token(&self.stmt[start..]);
            if self.stmt.len() != start {
                return Ok(None);
            }
        } else if self.dialect == DumpDialect::Postgres && !b.is_ascii_whitespace() && b != b'$' {
            let start = self.stmt.len();
            while self.ensure(1).map_err(read_err)? && ident_byte(self.avail()[0]) {
                self.push(self.avail()[0]);
            }
            self.pg_atomic = self.pg_atomic.token(&self.stmt[start..]);
            if self.stmt.len() != start {
                return Ok(None);
            }
        }

        match b {
            b'\'' => {
                let escape = if mysql {
                    self.mysql_backslash_escapes
                } else {
                    self.dialect == DumpDialect::Postgres
                        && self
                            .stmt
                            .last()
                            .is_some_and(|c| c.eq_ignore_ascii_case(&b'e'))
                        && !self
                            .stmt
                            .iter()
                            .rev()
                            .nth(1)
                            .copied()
                            .is_some_and(ident_byte)
                };
                self.state = State::Quote { end: b, escape };
            }
            b'"' => {
                self.state = State::Quote {
                    end: b,
                    escape: mysql && self.mysql_backslash_escapes && !self.mysql_ansi_quotes,
                };
            }
            b'`' if self.dialect != DumpDialect::Postgres => {
                self.state = State::Quote {
                    end: b,
                    escape: false,
                };
            }
            b'[' if self.dialect == DumpDialect::Sqlite => {
                self.state = State::Quote {
                    end: b']',
                    escape: false,
                };
            }
            b'$' if self.dialect == DumpDialect::Postgres
                && !self.stmt.last().copied().is_some_and(ident_byte) =>
            {
                if let Some(tag) = self.match_dollar_tag()? {
                    self.stmt.extend_from_slice(&tag);
                    self.pos += tag.len();
                    self.dollar_tag = tag;
                    self.state = State::DollarQuote;
                    self.line_start = false;
                    return Ok(None);
                }
            }
            _ => {}
        }

        self.push(b);
        Ok(None)
    }

    // ---- line-start DELIMITER directive ---------------------------------

    /// Consume a `DELIMITER <tok>` directive line (mysql client / Adminer
    /// routine dumps). Returns true when a directive was consumed.
    fn delimiter_directive(&mut self) -> AppResult<bool> {
        const KW: &[u8] = b"delimiter";
        if self.dialect != DumpDialect::Mysql
            || !self.avail()[0].eq_ignore_ascii_case(&b'd')
            || !self.ensure(KW.len() + 1).map_err(read_err)?
            || !self.avail()[..KW.len()].eq_ignore_ascii_case(KW)
            || !matches!(self.avail()[KW.len()], b' ' | b'\t')
        {
            return Ok(false);
        }

        // It's a directive: copy the line out, parse the new terminator
        // token, then consume the line without adding it to the statement.
        let nl = self.fill_to_line_end()?;
        let consume = nl + usize::from(nl < self.avail().len());
        let line = self.avail()[..nl].to_vec();
        let mut j = KW.len();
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
        if self.dialect != DumpDialect::Postgres || self.avail()[0] != b'\\' {
            return Ok(false);
        }
        self.ensure(6).map_err(read_err)?;
        if starts_with_keyword(&self.avail()[1..], b"copy") {
            self.done = true;
            return Err(AppError::unsupported(
                "PostgreSQL psql \\copy directives are unsupported. Re-export with pg_dump --inserts.",
            ));
        }
        let nl = self.fill_to_line_end()?;
        self.pos += nl + usize::from(nl < self.avail().len());
        Ok(true)
    }

    // ---- quoted / comment states ----------------------------------------

    fn step_quote(&mut self, end: u8, escape: bool) -> AppResult<()> {
        let b = self.avail()[0];
        self.push(b);
        if escape && b == b'\\' {
            if self.avail().is_empty() && !self.eof {
                self.ensure(1).map_err(read_err)?;
            }
            if let Some(&n) = self.avail().first() {
                self.push(n);
            }
            return Ok(());
        }
        if b == end {
            // Refill so a `''`/`""` pair straddling the boundary is seen.
            if self.avail().is_empty() && !self.eof {
                self.ensure(1).map_err(read_err)?;
            }
            if end != b']' && self.avail().first() == Some(&end) {
                self.push(end);
            } else {
                self.state = if self.executable_comment {
                    State::BlockComment(1)
                } else {
                    State::Normal
                };
            }
        }
        Ok(())
    }

    fn step_line_comment(&mut self) {
        match self.avail().iter().position(|&b| b == b'\n') {
            Some(i) => {
                let n = i + 1;
                self.stmt
                    .extend_from_slice(&self.chunk[self.pos..self.pos + n]);
                self.pos += n;
                self.line_start = true;
                self.state = if self.executable_comment {
                    State::BlockComment(1)
                } else {
                    State::Normal
                };
            }
            None => {
                let n = self.avail().len();
                self.stmt
                    .extend_from_slice(&self.chunk[self.pos..self.pos + n]);
                self.pos += n;
            }
        }
    }

    fn step_block_comment(&mut self) -> AppResult<()> {
        let depth = match self.state {
            State::BlockComment(d) => d,
            _ => return Ok(()),
        };
        let need = if self.executable_comment { 3 } else { 2 };
        if self.avail().len() < need && !self.eof {
            self.ensure(need).map_err(read_err)?;
            return Ok(());
        }
        let a = self.avail();
        let (b, next) = (a[0], a.get(1).copied());
        if self.executable_comment && matches!(b, b'\'' | b'"' | b'`') {
            self.push(b);
            self.state = State::Quote {
                end: b,
                escape: self.mysql_backslash_escapes
                    && (b == b'\'' || (b == b'"' && !self.mysql_ansi_quotes)),
            };
        } else if self.executable_comment
            && (b == b'#'
                || (b == b'-'
                    && next == Some(b'-')
                    && a.get(2).is_none_or(u8::is_ascii_whitespace)))
        {
            self.push(b);
            self.state = State::LineComment;
        } else if b == b'/' && next == Some(b'*') && self.dialect == DumpDialect::Postgres {
            self.push(b'/');
            self.push(b'*');
            self.state = State::BlockComment(depth + 1);
        } else if b == b'*' && next == Some(b'/') {
            self.push(b'*');
            self.push(b'/');
            self.executable_comment = false;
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
            self.line_start = false;
            self.state = State::Normal;
        } else {
            let b = self.avail()[0];
            self.push(b);
        }
        Ok(())
    }

    /// Try to match a `$tag$` opener at the current position.
    fn match_dollar_tag(&mut self) -> AppResult<Option<Vec<u8>>> {
        let mut i = 1;
        while self.ensure(i + 1).map_err(read_err)? {
            let c = self.avail()[i];
            if c == b'$' {
                return Ok(Some(self.avail()[..=i].to_vec()));
            }
            if !ident_byte(c) || (i == 1 && c.is_ascii_digit()) {
                break;
            }
            i += 1;
        }
        Ok(None)
    }
}

/// Strip leading whitespace and non-executable comments.
fn leading_code(mut sql: &[u8], dialect: DumpDialect) -> &[u8] {
    loop {
        let Some(start) = sql.iter().position(|b| !b.is_ascii_whitespace()) else {
            return &[];
        };
        sql = &sql[start..];
        if (sql.starts_with(b"--")
            && (dialect != DumpDialect::Mysql || sql.get(2).is_none_or(u8::is_ascii_whitespace)))
            || (dialect == DumpDialect::Mysql && sql.starts_with(b"#"))
        {
            sql = sql
                .iter()
                .position(|&b| b == b'\n')
                .map_or(&[], |i| &sql[i + 1..]);
        } else if sql.starts_with(b"/*")
            && !(dialect == DumpDialect::Mysql && mysql_executable_comment(sql).is_some())
        {
            sql = &sql[2..];
            let mut depth = 1;
            while depth > 0 && sql.len() >= 2 {
                if sql.starts_with(b"*/") {
                    depth -= 1;
                    sql = &sql[2..];
                } else if dialect == DumpDialect::Postgres && sql.starts_with(b"/*") {
                    depth += 1;
                    sql = &sql[2..];
                } else {
                    sql = &sql[1..];
                }
            }
            if depth > 0 {
                return &[];
            }
        } else {
            return sql;
        }
    }
}

fn mysql_executable_comment(sql: &[u8]) -> Option<&[u8]> {
    sql.strip_prefix(b"/*!")
        .or_else(|| sql.strip_prefix(b"/*M!"))
}

fn mysql_use_statement(sql: &[u8], dialect: DumpDialect) -> bool {
    let code = leading_code(sql, dialect);
    let code = if let Some(comment) = mysql_executable_comment(code) {
        let start = comment
            .iter()
            .position(|b| !b.is_ascii_digit())
            .unwrap_or(comment.len());
        leading_code(&comment[start..], dialect)
    } else {
        code
    };
    starts_with_keyword(code, b"USE")
}

fn starts_with_keyword(sql: &[u8], keyword: &[u8]) -> bool {
    sql.get(..keyword.len())
        .is_some_and(|s| s.eq_ignore_ascii_case(keyword))
        && !sql.get(keyword.len()).copied().is_some_and(ident_byte)
}

fn postgres_copy_from_stdin(sql: &str) -> bool {
    use sqlparser::keywords::Keyword;
    use sqlparser::tokenizer::{Token, Tokenizer};

    if !starts_with_keyword(leading_code(sql.as_bytes(), DumpDialect::Postgres), b"COPY") {
        return false;
    }
    let Ok(tokens) = Tokenizer::new(&sqlparser::dialect::PostgreSqlDialect {}, sql).tokenize()
    else {
        return false;
    };
    let mut depth = 0usize;
    let mut after_from = false;
    for token in tokens {
        match token {
            Token::Whitespace(_) => continue,
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Word(w) if depth == 0 => {
                if after_from && w.keyword == Keyword::STDIN {
                    return true;
                }
                after_from = w.keyword == Keyword::FROM;
                continue;
            }
            _ => {}
        }
        after_from = false;
    }
    false
}

type ReadSqlMode<DB> = for<'a> fn(
    &'a mut <DB as sqlx::Database>::Connection,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<String, sqlx::Error>> + Send + 'a>,
>;

fn mysql_sql_mode(
    conn: &mut sqlx::MySqlConnection,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, sqlx::Error>> + Send + '_>> {
    Box::pin(sqlx::query_scalar("SELECT @@SESSION.sql_mode").fetch_one(conn))
}

pub async fn execute_mysql_dump(
    reader: &mut StatementReader,
    conn: &mut sqlx::pool::PoolConnection<sqlx::MySql>,
    report: &mut RestoreReport,
    opts: &ExecOpts,
) -> AppResult<()> {
    reader.set_mysql_sql_mode(&mysql_sql_mode(conn).await?);
    execute_statements(reader, conn, report, opts, Some(mysql_sql_mode)).await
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
    for<'e> &'e mut DB::Connection: sqlx::Executor<'e, Database = DB>,
{
    execute_statements(reader, conn, report, opts, None).await
}

async fn execute_statements<DB>(
    reader: &mut StatementReader,
    conn: &mut sqlx::pool::PoolConnection<DB>,
    report: &mut RestoreReport,
    opts: &ExecOpts,
    read_mode: Option<ReadSqlMode<DB>>,
) -> AppResult<()>
where
    DB: sqlx::Database,
    for<'e> &'e mut DB::Connection: sqlx::Executor<'e, Database = DB>,
{
    use sqlx::Executor;
    let mut last_bytes = 0u64;
    while let Some(stmt) = reader.next_statement()? {
        report.statements_total += 1;
        if opts.skip_use && mysql_use_statement(stmt.sql.as_bytes(), reader.dialect) {
            report.statements_skipped += 1;
            continue;
        }
        let sql = match opts.transform {
            Some(f) => f(&stmt.sql),
            None => stmt.sql,
        };
        match (&mut **conn).execute(sqlx::raw_sql(&sql)).await {
            Ok(_) => {
                report.statements_ok += 1;
                // Includes mysqldump's executable save/restore directives,
                // such as SET sql_mode = @saved_mode.
                if let Some(read_mode) = read_mode {
                    if sql
                        .as_bytes()
                        .windows(8)
                        .any(|word| word.eq_ignore_ascii_case(b"sql_mode"))
                    {
                        reader.set_mysql_sql_mode(&read_mode(conn).await?);
                    }
                }
            }
            Err(e) => report.record_error(stmt.index, &sql, e.to_string()),
        }
        if let Some(emit) = &opts.progress {
            let (done, total) = reader.progress_bytes();
            let bucket = (total / 200).max(1);
            if done.saturating_sub(last_bytes) >= bucket
                || report.statements_total.is_multiple_of(100)
            {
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
