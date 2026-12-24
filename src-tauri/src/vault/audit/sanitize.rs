//! Conservative SQL secret redaction and size bounding for audit logs
//! (both on-disk `audit.jsonl` and the in-memory SQL console).
//!
//! Redaction is SQL-token-aware and statement-scoped:
//! - Only credential-bearing statements (`CREATE/ALTER USER`, `CREATE/ALTER ROLE`,
//!   `GRANT ... IDENTIFIED BY`, `SET PASSWORD`, `PRAGMA key/rekey`,
//!   `CHANGE MASTER / REPLICATION SOURCE`, `CREATE/ALTER SERVER`,
//!   `CREATE/ALTER SUBSCRIPTION`) have their secret literals replaced with
//!   `'[REDACTED]'`.
//! - Ordinary queries (`SELECT`, `INSERT`, `UPDATE`, `DELETE`, etc.) — including
//!   string literals that happen to contain words like `IDENTIFIED BY` or
//!   `PASSWORD` — are left untouched.
//! - Redaction runs *before* truncation so a secret straddling the size limit
//!   cannot be partially preserved.

/// Maximum stored byte length of a single audited SQL statement.
pub(crate) const MAX_AUDIT_QUERY_BYTES: usize = 16 * 1024;

/// Maximum stored byte length of a single audited error message.
pub(crate) const MAX_AUDIT_ERROR_BYTES: usize = 4 * 1024;

const REDACTED_LITERAL: &str = "'[REDACTED]'";

/// Redact credential literals and bound the stored byte size of an audited SQL statement.
pub(crate) fn sanitize_sql_for_audit(sql: &str) -> String {
    let redacted = redact_sql_secrets(sql);
    truncate_with_marker(&redacted, MAX_AUDIT_QUERY_BYTES)
}

/// Bound an audited error message, removing credentials the server echoed back
/// from `sql`. Syntax errors quote a (possibly cut-off) piece of the statement
/// after "near", so for credential-bearing statements that part is dropped.
pub(crate) fn sanitize_error_for_audit(sql: &str, err: &str) -> String {
    let ranges = secret_ranges(sql);
    if ranges.is_empty() {
        return truncate_with_marker(err, MAX_AUDIT_ERROR_BYTES);
    }
    let mut out = match err.find(" near ") {
        Some(at) => format!("{} near [REDACTED]", &err[..at]),
        None => err.to_string(),
    };
    for (start, end) in ranges {
        let literal = &sql[start..end];
        let inner = literal
            .trim_start_matches(['E', 'e', 'N', 'n'])
            .trim_matches(['\'', '"', '$']);
        if !inner.is_empty() {
            out = out.replace(inner, "[REDACTED]");
        }
    }
    truncate_with_marker(&out, MAX_AUDIT_ERROR_BYTES)
}

/// Truncate `s` to at most `max_bytes` UTF-8 bytes, appending a clear marker
/// when truncated. Always preserves valid UTF-8 boundaries and is idempotent.
pub(crate) fn truncate_with_marker(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let marker = format!("... [truncated, {} bytes total]", s.len());
    if max_bytes <= marker.len() {
        let mut end = max_bytes;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        return s[..end].to_string();
    }
    let mut prefix_end = max_bytes - marker.len();
    while prefix_end > 0 && !s.is_char_boundary(prefix_end) {
        prefix_end -= 1;
    }
    let mut out = String::with_capacity(prefix_end + marker.len());
    out.push_str(&s[..prefix_end]);
    out.push_str(&marker);
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokKind {
    Word,
    SingleQuoted,
    DoubleQuoted,
    DollarQuoted,
    BacktickQuoted,
    Semicolon,
    Symbol(u8),
}

#[derive(Debug, Clone, Copy)]
struct Token {
    kind: TokKind,
    start: usize,
    end: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CredentialStmt {
    UserRoleOrGrant,
    SetPassword,
    PragmaKey,
    ChangeReplication,
    ServerFdw,
    Subscription,
    DoBlock,
}

/// Conservatively redact secret literals from credential-bearing SQL statements.
pub(crate) fn redact_sql_secrets(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut cursor = 0;
    for (start, end) in secret_ranges(sql) {
        out.push_str(&sql[cursor..start]);
        out.push_str(REDACTED_LITERAL);
        cursor = end;
    }
    out.push_str(&sql[cursor..]);
    out
}

/// Sorted, non-overlapping byte ranges of the secret literals in `sql`.
///
/// The dialect is unknown here and `\'` ends a string in standard SQL but not
/// in MySQL, so the statement is read both ways and the results are merged:
/// whichever reading is right, its secrets are covered.
fn secret_ranges(sql: &str) -> Vec<(usize, usize)> {
    let mut found = collect_secrets(sql, false);
    found.extend(collect_secrets(sql, true));
    found.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in found {
        match merged.last_mut() {
            Some(last) if start < last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

fn collect_secrets(sql: &str, backslash: bool) -> Vec<(usize, usize)> {
    let mut replacements: Vec<(usize, usize)> = Vec::new();
    let bytes = sql.as_bytes();
    let mut pos = 0;

    while pos < bytes.len() {
        pos = skip_ws_and_comments(bytes, pos);
        if pos >= bytes.len() {
            break;
        }
        if bytes[pos] == b';' {
            pos += 1;
            continue;
        }

        // Peek leading tokens of this statement to decide if it can carry credentials.
        let stmt_start = pos;
        let Some((t0, next0)) = next_token(bytes, stmt_start, backslash) else {
            break;
        };
        if t0.kind == TokKind::Semicolon {
            pos = next0;
            continue;
        }

        let t1_opt = next_token(bytes, next0, backslash);
        let stmt_kind =
            classify_statement(sql, t0, t1_opt.map(|(t, _)| t), bytes, next0, backslash);

        match stmt_kind {
            None => {
                // Ordinary statement: skip cleanly to the end of this statement.
                pos = skip_to_statement_end(bytes, next0, backslash);
            }
            Some(kind) => {
                pos = scan_credential_statement(
                    sql,
                    bytes,
                    stmt_start,
                    kind,
                    backslash,
                    &mut replacements,
                );
            }
        }
    }

    replacements
}

fn word_eq(sql: &str, tok: Token, kw: &str) -> bool {
    tok.kind == TokKind::Word && sql[tok.start..tok.end].eq_ignore_ascii_case(kw)
}

fn is_secret_lit(kind: TokKind) -> bool {
    matches!(
        kind,
        TokKind::SingleQuoted | TokKind::DoubleQuoted | TokKind::DollarQuoted
    )
}

fn classify_statement(
    sql: &str,
    t0: Token,
    t1: Option<Token>,
    bytes: &[u8],
    after_t0: usize,
    backslash: bool,
) -> Option<CredentialStmt> {
    if word_eq(sql, t0, "DO") {
        return Some(CredentialStmt::DoBlock);
    }
    if word_eq(sql, t0, "GRANT") || word_eq(sql, t0, "CLONE") {
        return Some(CredentialStmt::UserRoleOrGrant);
    }
    let t1 = t1?;
    if word_eq(sql, t0, "CREATE") || word_eq(sql, t0, "ALTER") {
        // MariaDB: `CREATE OR REPLACE USER ...`
        let t1 = if word_eq(sql, t1, "OR") {
            let (_, after_or) = next_token(bytes, after_t0, backslash)?;
            let (_, after_replace) = next_token(bytes, after_or, backslash)?;
            next_token(bytes, after_replace, backslash)?.0
        } else {
            t1
        };
        if word_eq(sql, t1, "USER") || word_eq(sql, t1, "ROLE") {
            return Some(CredentialStmt::UserRoleOrGrant);
        }
        if word_eq(sql, t1, "SERVER") {
            return Some(CredentialStmt::ServerFdw);
        }
        if word_eq(sql, t1, "SUBSCRIPTION") {
            return Some(CredentialStmt::Subscription);
        }
        return None;
    }
    if word_eq(sql, t0, "SET") && word_eq(sql, t1, "PASSWORD") {
        return Some(CredentialStmt::SetPassword);
    }
    if word_eq(sql, t0, "CHANGE") && (word_eq(sql, t1, "MASTER") || word_eq(sql, t1, "REPLICATION"))
    {
        return Some(CredentialStmt::ChangeReplication);
    }
    if word_eq(sql, t0, "PRAGMA") {
        // Matches `PRAGMA key ...`, `PRAGMA rekey ...`, `PRAGMA main.key ...`, `PRAGMA main.rekey ...`
        if word_eq(sql, t1, "KEY") || word_eq(sql, t1, "REKEY") {
            return Some(CredentialStmt::PragmaKey);
        }
        if let Some((_, after_t1)) = next_token(bytes, after_t0, backslash) {
            if let Some((dot, after_dot)) = next_token(bytes, after_t1, backslash) {
                if dot.kind == TokKind::Symbol(b'.') {
                    if let Some((t3, _)) = next_token(bytes, after_dot, backslash) {
                        if word_eq(sql, t3, "KEY") || word_eq(sql, t3, "REKEY") {
                            return Some(CredentialStmt::PragmaKey);
                        }
                    }
                }
            }
        }
    }
    None
}

/// Scan a single credential-bearing statement up to `;` (or EOF), pushing
/// `(start, end)` byte ranges of secret literals into `replacements`.
/// Returns the byte position immediately after the statement.
fn scan_credential_statement(
    sql: &str,
    bytes: &[u8],
    stmt_start: usize,
    kind: CredentialStmt,
    backslash: bool,
    replacements: &mut Vec<(usize, usize)>,
) -> usize {
    let mut pos = stmt_start;
    let mut identified = false;

    // Helper: consume the next token if it's a secret literal and record it.
    let try_redact_next_lit = |p: usize, reps: &mut Vec<(usize, usize)>| -> Option<usize> {
        let (tok, next_p) = next_token(bytes, p, backslash)?;
        if is_secret_lit(tok.kind) {
            reps.push((tok.start, tok.end));
            Some(next_p)
        } else {
            None
        }
    };

    while pos < bytes.len() {
        let Some((tok, next_pos)) = next_token(bytes, pos, backslash) else {
            return bytes.len();
        };
        if tok.kind == TokKind::Semicolon {
            return next_pos;
        }

        match kind {
            CredentialStmt::UserRoleOrGrant => {
                // `IDENTIFIED [WITH | VIA <plugin>] (BY | AS | USING) <secret>`,
                // `PASSWORD [=] <secret>`, `REPLACE <old_secret>`
                identified |= word_eq(sql, tok, "IDENTIFIED");
                let introduces_secret = word_eq(sql, tok, "PASSWORD")
                    || word_eq(sql, tok, "REPLACE")
                    || (identified && ["BY", "AS", "USING"].iter().any(|kw| word_eq(sql, tok, kw)));
                if introduces_secret {
                    // Step over `=` and `(` so `PASSWORD('x')` is covered too.
                    let mut p = next_pos;
                    while let Some((t, after)) = next_token(bytes, p, backslash) {
                        if !matches!(t.kind, TokKind::Symbol(b'=' | b'(')) {
                            break;
                        }
                        p = after;
                    }
                    if let Some(after_secret) = try_redact_next_lit(p, replacements) {
                        pos = after_secret;
                        continue;
                    }
                }
            }
            CredentialStmt::SetPassword => {
                // `= <secret>` or `= PASSWORD(<secret>)` or `= OLD_PASSWORD(<secret>)`
                if tok.kind == TokKind::Symbol(b'=') {
                    if let Some(after_secret) = try_redact_next_lit(next_pos, replacements) {
                        pos = after_secret;
                        continue;
                    }
                    if let Some((fn_tok, after_fn)) = next_token(bytes, next_pos, backslash) {
                        if word_eq(sql, fn_tok, "PASSWORD") || word_eq(sql, fn_tok, "OLD_PASSWORD")
                        {
                            if let Some((lparen, after_lparen)) =
                                next_token(bytes, after_fn, backslash)
                            {
                                if lparen.kind == TokKind::Symbol(b'(') {
                                    if let Some(after_secret) =
                                        try_redact_next_lit(after_lparen, replacements)
                                    {
                                        pos = after_secret;
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                }
                if word_eq(sql, tok, "REPLACE") {
                    if let Some(after_secret) = try_redact_next_lit(next_pos, replacements) {
                        pos = after_secret;
                        continue;
                    }
                }
            }
            CredentialStmt::PragmaKey => {
                // `PRAGMA [schema.]key = <secret>` or `PRAGMA [schema.]key(<secret>)`
                if tok.kind == TokKind::Symbol(b'=') || tok.kind == TokKind::Symbol(b'(') {
                    if let Some(after_secret) = try_redact_next_lit(next_pos, replacements) {
                        pos = after_secret;
                        continue;
                    }
                }
            }
            CredentialStmt::ChangeReplication => {
                if word_eq(sql, tok, "MASTER_PASSWORD") || word_eq(sql, tok, "SOURCE_PASSWORD") {
                    if let Some((eq_tok, after_eq)) = next_token(bytes, next_pos, backslash) {
                        if eq_tok.kind == TokKind::Symbol(b'=') {
                            if let Some(after_secret) = try_redact_next_lit(after_eq, replacements)
                            {
                                pos = after_secret;
                                continue;
                            }
                        }
                    }
                }
            }
            CredentialStmt::ServerFdw => {
                if word_eq(sql, tok, "PASSWORD") {
                    if let Some(after_secret) = try_redact_next_lit(next_pos, replacements) {
                        pos = after_secret;
                        continue;
                    }
                }
            }
            // Credentials in a code block may sit in nested or concatenated
            // strings, so a body that mentions one is hidden as a whole.
            CredentialStmt::DoBlock => {
                if is_secret_lit(tok.kind) {
                    let body = sql[tok.start..tok.end].to_ascii_lowercase();
                    if body.contains("password") || body.contains("identified") {
                        replacements.push((tok.start, tok.end));
                    }
                }
            }
            CredentialStmt::Subscription => {
                if word_eq(sql, tok, "CONNECTION") {
                    if let Some(after_secret) = try_redact_next_lit(next_pos, replacements) {
                        pos = after_secret;
                        continue;
                    }
                }
            }
        }

        pos = next_pos;
    }

    bytes.len()
}

fn skip_to_statement_end(bytes: &[u8], mut pos: usize, backslash: bool) -> usize {
    while pos < bytes.len() {
        let Some((tok, next_pos)) = next_token(bytes, pos, backslash) else {
            return bytes.len();
        };
        pos = next_pos;
        if tok.kind == TokKind::Semicolon {
            return pos;
        }
    }
    bytes.len()
}

fn skip_ws_and_comments(bytes: &[u8], mut pos: usize) -> usize {
    loop {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos + 1 < bytes.len() && bytes[pos] == b'-' && bytes[pos + 1] == b'-' {
            pos += 2;
            while pos < bytes.len() && bytes[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        if pos + 1 < bytes.len() && bytes[pos] == b'/' && bytes[pos + 1] == b'*' {
            // `/*!50000 ... */` and `/*M! ... */` are executed by MySQL/MariaDB:
            // skip only the opener and read the contents as SQL.
            let marker = pos + 2 + usize::from(bytes.get(pos + 2) == Some(&b'M'));
            if bytes.get(marker) == Some(&b'!') {
                pos = marker + 1;
                while bytes.get(pos).is_some_and(u8::is_ascii_digit) {
                    pos += 1;
                }
                continue;
            }
            pos += 2;
            let mut depth = 1usize;
            while pos + 1 < bytes.len() && depth > 0 {
                if bytes[pos] == b'/' && bytes[pos + 1] == b'*' {
                    depth += 1;
                    pos += 2;
                } else if bytes[pos] == b'*' && bytes[pos + 1] == b'/' {
                    depth -= 1;
                    pos += 2;
                } else {
                    pos += 1;
                }
            }
            if depth > 0 {
                return bytes.len();
            }
            continue;
        }
        break;
    }
    pos
}

/// Lex the next SQL token starting at or after `pos`.
/// When `backslash_escape` is true, `\'` / `\"` / `\\` are treated as escapes
/// inside quoted string literals (for MySQL-style secret literals).
fn next_token(bytes: &[u8], pos: usize, backslash_escape: bool) -> Option<(Token, usize)> {
    let start = skip_ws_and_comments(bytes, pos);
    if start >= bytes.len() {
        return None;
    }
    let b = bytes[start];

    if b == b';' {
        return Some((
            Token {
                kind: TokKind::Semicolon,
                start,
                end: start + 1,
            },
            start + 1,
        ));
    }

    // Single-quoted string literal: `'...'`
    if b == b'\'' {
        let end = scan_quoted(bytes, start + 1, b'\'', backslash_escape);
        return Some((
            Token {
                kind: TokKind::SingleQuoted,
                start,
                end,
            },
            end,
        ));
    }

    // Double-quoted identifier or MySQL string literal: `"..."`
    if b == b'"' {
        let end = scan_quoted(bytes, start + 1, b'"', backslash_escape);
        return Some((
            Token {
                kind: TokKind::DoubleQuoted,
                start,
                end,
            },
            end,
        ));
    }

    // MySQL backtick-quoted identifier: `` `...` ``
    if b == b'`' {
        let end = scan_quoted(bytes, start + 1, b'`', false);
        return Some((
            Token {
                kind: TokKind::BacktickQuoted,
                start,
                end,
            },
            end,
        ));
    }

    // PostgreSQL dollar-quoted string: `$$...$$` or `$tag$...$tag$`
    if b == b'$' {
        if let Some(end) = try_scan_dollar_quoted(bytes, start) {
            return Some((
                Token {
                    kind: TokKind::DollarQuoted,
                    start,
                    end,
                },
                end,
            ));
        }
    }

    // Prefixed single-quoted string literals: PostgreSQL `E'...'` / `e'...'`
    // (always backslash-escaped) and SQL national string `N'...'` / `n'...'`.
    if matches!(b, b'E' | b'e' | b'N' | b'n')
        && start + 1 < bytes.len()
        && bytes[start + 1] == b'\''
    {
        let use_bs = matches!(b, b'E' | b'e') || backslash_escape;
        let end = scan_quoted(bytes, start + 2, b'\'', use_bs);
        return Some((
            Token {
                kind: TokKind::SingleQuoted,
                start,
                end,
            },
            end,
        ));
    }

    // Bare word / identifier / keyword.
    if b.is_ascii_alphabetic() || b == b'_' {
        let mut end = start + 1;
        while end < bytes.len()
            && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'$')
        {
            end += 1;
        }
        return Some((
            Token {
                kind: TokKind::Word,
                start,
                end,
            },
            end,
        ));
    }

    // Single punctuation / operator character (preserve valid UTF-8 boundaries).
    let step = if b < 0x80 {
        1
    } else if b < 0xE0 {
        2
    } else if b < 0xF0 {
        3
    } else {
        4
    };
    let end = (start + step).min(bytes.len());
    Some((
        Token {
            kind: TokKind::Symbol(b),
            start,
            end,
        },
        end,
    ))
}

fn scan_quoted(bytes: &[u8], mut i: usize, quote: u8, backslash_escape: bool) -> usize {
    while i < bytes.len() {
        if backslash_escape && bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == quote {
            if i + 1 < bytes.len() && bytes[i + 1] == quote {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn try_scan_dollar_quoted(bytes: &[u8], start: usize) -> Option<usize> {
    let mut tag_end = start + 1;
    if tag_end < bytes.len() && bytes[tag_end] != b'$' {
        if !(bytes[tag_end].is_ascii_alphabetic() || bytes[tag_end] == b'_') {
            return None;
        }
        tag_end += 1;
        while tag_end < bytes.len()
            && (bytes[tag_end].is_ascii_alphanumeric() || bytes[tag_end] == b'_')
        {
            tag_end += 1;
        }
    }
    if tag_end >= bytes.len() || bytes[tag_end] != b'$' {
        return None;
    }
    let delim = &bytes[start..=tag_end];
    let mut i = tag_end + 1;
    while i + delim.len() <= bytes.len() {
        if &bytes[i..i + delim.len()] == delim {
            return Some(i + delim.len());
        }
        i += 1;
    }
    Some(bytes.len())
}
