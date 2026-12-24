//! Write-risk analysis and production approval.
//!
//! Policy:
//! - Every mutating entry point calls `ApprovalStore::require` — the guard
//!   is backend-enforced, not a UI hint.
//! - Approvals are one-shot tokens bound to (connection id, session
//!   generation, exact request). Reconnecting or changing the request
//!   invalidates them; a used token cannot replay.
//! - `analyze_sql` parses the WHOLE batch with a dialect parser. Anything
//!   unparseable or unclassified is `Unknown`, and `Unknown` requires
//!   confirmation exactly like `Write` — fail safe, never fail open.
//! - This is accidental-write protection for a trusted desktop UI, not an
//!   authorization boundary: database roles remain authoritative.

use crate::errors::{AppError, AppResult, ConfirmationChallenge};
use crate::models::DatabaseDriverType;
use crate::services::connections::LiveConnection;
use sqlparser::ast::Statement;
use sqlparser::dialect::{Dialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect};
use sqlparser::keywords::Keyword;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, Tokenizer, Whitespace};
use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlRisk {
    /// Every statement in the batch is provably read-only.
    Read,
    /// At least one statement is a known mutating operation.
    Write,
    /// Parse failed or a statement type we do not classify — treat as write
    /// for policy purposes.
    Unknown,
}

fn dialect_for(engine: &DatabaseDriverType) -> Box<dyn Dialect> {
    match engine {
        DatabaseDriverType::SQLite => Box::new(SQLiteDialect {}),
        DatabaseDriverType::MySQL => Box::new(MySqlDialect {}),
        DatabaseDriverType::PostgreSQL => Box::new(PostgreSqlDialect {}),
    }
}

/// Parse `sql` in the engine's dialect and classify the entire batch.
/// Returns the worst risk across all statements.
pub fn analyze_sql(sql: &str, engine: &DatabaseDriverType) -> SqlRisk {
    if sql.trim().is_empty() {
        return SqlRisk::Read;
    }
    let dialect = dialect_for(engine);
    let statements = match Parser::parse_sql(dialect.as_ref(), sql) {
        Ok(s) => s,
        // Unparseable batch: could contain anything (dialect-specific DML,
        // multi-statement tricks). Fail closed.
        Err(_) => return SqlRisk::Unknown,
    };
    let risk = statements
        .iter()
        .map(stmt_risk)
        .max_by_key(|r| match r {
            SqlRisk::Read => 0,
            SqlRisk::Write => 1,
            SqlRisk::Unknown => 2,
        })
        .unwrap_or(SqlRisk::Read);
    if risk == SqlRisk::Read {
        hidden_write_risk(dialect.as_ref(), sql)
    } else {
        risk
    }
}

/// Built-in functions that change state from inside a plain `SELECT`.
/// User-defined functions can write too and cannot be recognised by name;
/// the approval prompt does not cover those.
const WRITING_FUNCTIONS: &[&str] = &[
    "nextval",
    "setval",
    "pg_terminate_backend",
    "pg_cancel_backend",
    "pg_reload_conf",
    "pg_switch_wal",
    "lo_import",
    "lo_export",
    "lo_unlink",
    "lo_create",
    "lo_creat",
    "lo_put",
    "lo_from_bytea",
    "dblink",
    "dblink_exec",
    "load_extension",
    "writefile",
];

/// A statement that parses as a query can still write: data-modifying CTEs,
/// `SELECT ... INTO`, `WITH ... INSERT`. Look for the keywords anywhere in
/// the batch instead of walking every AST position that can nest a query.
/// Literals, quoted identifiers and comments are separate token kinds, so
/// only real keywords (or an unquoted column of that name) match; a false
/// positive costs one confirmation.
fn hidden_write_risk(dialect: &dyn Dialect, sql: &str) -> SqlRisk {
    let Ok(tokens) = Tokenizer::new(dialect, sql).tokenize() else {
        return SqlRisk::Unknown;
    };
    let significant: Vec<&Token> = tokens
        .iter()
        .filter(|t| !matches!(t, Token::Whitespace(_)))
        .collect();
    if significant.windows(2).any(|pair| {
        matches!(pair, [Token::Word(w), Token::LParen]
            if WRITING_FUNCTIONS.iter().any(|f| w.value.eq_ignore_ascii_case(f)))
    }) {
        return SqlRisk::Write;
    }
    for token in &tokens {
        match token {
            Token::Word(w)
                if w.quote_style.is_none()
                    && matches!(
                        w.keyword,
                        Keyword::INSERT
                            | Keyword::UPDATE
                            | Keyword::DELETE
                            | Keyword::MERGE
                            | Keyword::INTO
                    ) =>
            {
                return SqlRisk::Write
            }
            // MariaDB executes `/*M! ... */`, but the parser skips it as a
            // comment. (`/*! ... */` is already tokenized as SQL for MySQL.)
            Token::Whitespace(Whitespace::MultiLineComment(c))
                if c.starts_with("M!") || c.starts_with('!') =>
            {
                return SqlRisk::Unknown
            }
            _ => {}
        }
    }
    SqlRisk::Read
}

/// Classify one parsed statement. Anything not on the read whitelist or
/// the explicit write list falls back to `Unknown` — new statement kinds
/// added by sqlparser upgrades stay conservative automatically.
fn stmt_risk(stmt: &Statement) -> SqlRisk {
    use sqlparser::ast::Statement as S;
    match stmt {
        S::Query(_) => SqlRisk::Read,

        // EXPLAIN without ANALYZE only plans; with ANALYZE it executes.
        S::Explain { analyze, .. } => {
            if *analyze {
                SqlRisk::Write
            } else {
                SqlRisk::Read
            }
        }

        // Metadata reads.
        S::ShowVariable { .. }
        | S::ShowVariables { .. }
        | S::ShowTables { .. }
        | S::ShowColumns { .. }
        | S::ShowCreate { .. }
        | S::ShowDatabases { .. } => SqlRisk::Read,

        // Explicit mutations and side-effecting commands.
        S::Insert(_)
        | S::Update { .. }
        | S::Delete(_)
        | S::Merge { .. }
        | S::Copy { .. }
        | S::CopyIntoSnowflake { .. }
        | S::CreateTable(_)
        | S::CreateView { .. }
        | S::CreateIndex(_)
        | S::AlterTable { .. }
        | S::Drop { .. }
        | S::Truncate(_)
        | S::Grant { .. }
        | S::Revoke { .. }
        | S::Comment { .. }
        | S::Call(_)
        | S::Execute { .. }
        | S::Prepare { .. }
        | S::Deallocate { .. }
        | S::Pragma { .. }
        | S::Analyze { .. }
        | S::Vacuum { .. }
        | S::Kill { .. }
        | S::Use { .. } => SqlRisk::Write,

        _ => SqlRisk::Unknown,
    }
}

/// Entry points that skip the approval gate splice user SQL into a single
/// read. The SQLite driver runs every statement in a string, so a second
/// statement there would execute unreviewed. Refuse it on all engines.
fn single_statement_tokens(sql: &str, engine: &DatabaseDriverType) -> AppResult<Vec<Token>> {
    let mut tokens = Tokenizer::new(dialect_for(engine).as_ref(), sql)
        .tokenize()
        .map_err(|e| AppError::validation(format!("Invalid SQL: {}", e)))?;
    while matches!(
        tokens.last(),
        Some(Token::Whitespace(_) | Token::SemiColon | Token::EOF)
    ) {
        tokens.pop();
    }
    if tokens.contains(&Token::SemiColon) {
        return Err(AppError::validation(
            "Only a single statement is allowed here. Select one statement and try again.",
        ));
    }
    Ok(tokens)
}

/// Validate a raw `WHERE` filter from the grid or an export. The filter runs
/// without an approval prompt, so it must stay a condition: balanced
/// parentheses, no set operation outside them, and nothing that can write.
pub fn check_filter(filter: Option<&str>, engine: &DatabaseDriverType) -> AppResult<()> {
    let Some(filter) = filter else {
        return Ok(());
    };
    let tokens = single_statement_tokens(filter, engine)?;
    let mut depth = 0i32;
    for token in &tokens {
        match token {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            Token::Word(w)
                if depth == 0
                    && w.quote_style.is_none()
                    && matches!(
                        w.keyword,
                        Keyword::UNION | Keyword::EXCEPT | Keyword::INTERSECT | Keyword::MINUS
                    ) =>
            {
                return Err(AppError::validation(
                    "A filter can only be a condition. Run UNION, EXCEPT or INTERSECT from the editor.",
                ))
            }
            _ => {}
        }
        if depth < 0 {
            break;
        }
    }
    if depth != 0 {
        return Err(AppError::validation(
            "The filter has unbalanced parentheses.",
        ));
    }
    if hidden_write_risk(dialect_for(engine).as_ref(), filter) != SqlRisk::Read {
        return Err(AppError::validation(
            "The filter contains a word or function that can modify data. \
             Quote it if it is a column name, or run the query from the editor.",
        ));
    }
    Ok(())
}

/// Validate SQL for the plan view, which must never execute the statement.
pub fn check_explain(sql: &str, engine: &DatabaseDriverType) -> AppResult<()> {
    let tokens = single_statement_tokens(sql, engine)?;
    // ANALYZE only matters as an option, before the statement itself starts;
    // later on it is an ordinary column name. PostgreSQL accepts it quoted.
    let runs = tokens
        .iter()
        .filter_map(|t| match t {
            Token::Word(w) => Some(w),
            _ => None,
        })
        .take_while(|w| {
            !matches!(
                w.keyword,
                Keyword::SELECT
                    | Keyword::WITH
                    | Keyword::VALUES
                    | Keyword::TABLE
                    | Keyword::INSERT
                    | Keyword::UPDATE
                    | Keyword::DELETE
                    | Keyword::REPLACE
                    | Keyword::MERGE
            )
        })
        .any(|w| {
            w.value.eq_ignore_ascii_case("ANALYZE") || w.value.eq_ignore_ascii_case("ANALYSE")
        });
    if runs {
        return Err(AppError::validation(
            "ANALYZE executes the statement. Run EXPLAIN ANALYZE from the editor instead.",
        ));
    }
    Ok(())
}

struct Approval {
    connection_id: String,
    generation: u64,
    request_sig: String,
    used: bool,
}

/// One-shot production approvals, bound to connection+session+request.
pub struct ApprovalStore {
    inner: Mutex<HashMap<String, Approval>>,
}

/// Cap before a stale-token flood forces a clear — fail closed either way.
const MAX_PENDING: usize = 512;

impl ApprovalStore {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    /// Gate a mutating operation on a possibly-production session.
    ///
    /// `request_sig` must uniquely identify the exact request (e.g. the SQL
    /// text or the canonical staged payload). Returns `ConfirmationRequired`
    /// carrying a one-shot token when approval is needed but absent, and
    /// `ConfirmationInvalid` when a supplied token doesn't match.
    /// On non-production sessions this is a no-op.
    pub fn require(
        &self,
        conn: &LiveConnection,
        request_sig: &str,
        token: Option<&str>,
        summary: String,
    ) -> AppResult<()> {
        if !conn.environment.requires_write_confirmation() {
            return Ok(());
        }
        let mut map = self.inner.lock().unwrap();
        match token {
            Some(t) => match map.get_mut(t) {
                Some(ap)
                    if !ap.used
                        && ap.connection_id == conn.id
                        && ap.generation == conn.generation
                        && ap.request_sig == request_sig =>
                {
                    ap.used = true;
                    Ok(())
                }
                _ => Err(AppError::confirmation_invalid(
                    "Approval expired or does not match this request — review and approve again.",
                )),
            },
            None => {
                if map.len() >= MAX_PENDING {
                    map.retain(|_, a| !a.used);
                    if map.len() >= MAX_PENDING {
                        map.clear();
                    }
                }
                let token = uuid::Uuid::new_v4().to_string();
                map.insert(
                    token.clone(),
                    Approval {
                        connection_id: conn.id.clone(),
                        generation: conn.generation,
                        request_sig: request_sig.to_string(),
                        used: false,
                    },
                );
                Err(AppError::ConfirmationRequired {
                    challenge: Box::new(ConfirmationChallenge {
                        token,
                        summary,
                        connection_name: conn.connection_name.clone(),
                    }),
                })
            }
        }
    }
}

impl Default for ApprovalStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
