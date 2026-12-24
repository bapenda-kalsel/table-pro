//! Staged-commit planning: validate a `StagedCommitPayload` against real
//! table metadata, then build placeholder SQL + ordered bind values.
//!
//! Invariants enforced here (the backend trusts no frontend claims):
//! - Primary-key identity comes from live `TableColumnMetadata`, not from
//!   `payload.primary_keys`; a mismatch means the staged view is stale.
//! - Tables without a PK can still INSERT but UPDATE/DELETE are rejected —
//!   there is no first-column pseudo-key fallback.
//! - `binds` are what actually executes (parameter binding); `preview` is
//!   the human-readable literal rendering for the review modal only.

use super::{sql_literal, Dialect, ParamStyle};
use crate::errors::{AppError, AppResult};
use crate::models::{StagedCommitPayload, StagedDiffSummary};
use serde_json::Value;

/// One validated statement: placeholder SQL + ordered binds + preview text.
#[derive(Debug)]
pub struct BoundStatement {
    pub sql: String,
    pub binds: Vec<Value>,
    pub bind_columns: Vec<String>,
    pub preview: String,
    pub expects_existing_row: bool,
    /// Pre-DML existence query (`SELECT 1 FROM ... WHERE pk = ...`) used inside
    /// the transaction so trigger-suppressed 0-row DML is distinguished from a
    /// missing/deleted target row.
    pub exists_sql: Option<String>,
    /// Index in `binds` where primary-key bind values begin.
    pub exists_binds_start: usize,
}

impl BoundStatement {
    pub fn pk_binds(&self) -> &[Value] {
        &self.binds[self.exists_binds_start..]
    }

    pub fn check_existing_row(&self, exists: bool) -> AppResult<()> {
        if self.expects_existing_row && !exists {
            return Err(AppError::validation(
                "Expected one affected row, got 0. Refresh the table and restage changes.",
            ));
        }
        Ok(())
    }

    pub fn check_rows_affected(&self, rows: u64) -> AppResult<()> {
        if self.expects_existing_row && rows > 1 {
            return Err(AppError::validation(format!(
                "Expected one affected row, got {rows}. Refresh the table and restage changes."
            )));
        }
        Ok(())
    }
}

fn err(msg: impl Into<String>) -> AppError {
    AppError::validation(msg.into())
}

fn is_scalar(v: &Value) -> bool {
    matches!(
        v,
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
    )
}

/// Keys of a JSON object as a sorted set for exact-equality comparison.
fn key_set(obj: &serde_json::Map<String, Value>) -> Vec<String> {
    let mut keys: Vec<String> = obj.keys().cloned().collect();
    keys.sort();
    keys.dedup();
    keys
}

fn sorted(v: &[String]) -> Vec<String> {
    let mut s = v.to_vec();
    s.sort();
    s.dedup();
    s
}

/// Validate `payload` against the real column metadata of the table and
/// build the bound execution plan. `pk_columns`/`all_columns` must come
/// from a fresh `get_table_schema` call on the same session.
pub fn build_staged_plan(
    dialect: Dialect,
    params: ParamStyle,
    payload: &StagedCommitPayload,
    pk_columns: &[String],
    all_columns: &[String],
) -> AppResult<Vec<BoundStatement>> {
    build_staged_plan_with(
        dialect,
        payload,
        pk_columns,
        all_columns,
        &dialect.qi(&payload.table_name),
        |index, _| params.ph(index),
        |_, _| false,
    )
}

pub fn build_staged_plan_with(
    dialect: Dialect,
    payload: &StagedCommitPayload,
    pk_columns: &[String],
    all_columns: &[String],
    table: &str,
    placeholder: impl Fn(usize, &str) -> String,
    accepts_nested: impl Fn(&str, &Value) -> bool,
) -> AppResult<Vec<BoundStatement>> {
    if all_columns.is_empty() {
        return Err(AppError::not_found(format!(
            "Table '{}' not found",
            payload.table_name
        )));
    }

    let all_set = sorted(all_columns);
    let real_pk = sorted(pk_columns);
    let needs_pk = !payload.updates.is_empty() || !payload.deletes.is_empty();

    if needs_pk {
        if real_pk.is_empty() {
            return Err(err(format!(
                "Table '{}' has no primary key — row updates and deletes are disabled",
                payload.table_name
            )));
        }
        let claimed = sorted(&payload.primary_keys);
        if claimed != real_pk {
            return Err(err(format!(
                "Staged view is stale: primary key of '{}' changed — refresh the table and restage changes",
                payload.table_name
            )));
        }
    }

    let is_valid = |column: &str, value: &Value| is_scalar(value) || accepts_nested(column, value);

    let mut out = Vec::new();

    // INSERTS — empty-string cells are skipped so DB defaults apply
    // (pre-existing behavior).
    for (row_no, item) in payload.inserts.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| err(format!("Insert row {} is not an object", row_no + 1)))?;
        let pairs: Vec<(&String, &Value)> = obj
            .iter()
            .filter(|(_, v)| !matches!(v, Value::String(s) if s.is_empty()))
            .collect();

        if pairs.is_empty() {
            let sql = match dialect {
                Dialect::Ansi => format!("INSERT INTO {} DEFAULT VALUES", table),
                Dialect::Backtick => format!("INSERT INTO {} () VALUES ()", table),
            };
            out.push(BoundStatement {
                preview: format!("{};", sql),
                sql,
                binds: vec![],
                bind_columns: vec![],
                expects_existing_row: false,
                exists_sql: None,
                exists_binds_start: 0,
            });
            continue;
        }

        for (k, v) in &pairs {
            if !all_set.contains(k) {
                return Err(err(format!(
                    "Unknown column '{}' on table '{}' — refresh and restage",
                    k, payload.table_name
                )));
            }
            if !is_valid(k, v) {
                return Err(err(format!(
                    "Unsupported value for column '{}' (nested values are not allowed)",
                    k
                )));
            }
        }

        let cols: Vec<String> = pairs.iter().map(|(k, _)| dialect.qi(k)).collect();
        let placeholders: Vec<String> = pairs
            .iter()
            .enumerate()
            .map(|(i, (k, _))| placeholder(i + 1, k))
            .collect();
        let literal_vals: Vec<String> = pairs.iter().map(|(_, v)| sql_literal(v)).collect();

        out.push(BoundStatement {
            sql: format!(
                "INSERT INTO {} ({}) VALUES ({})",
                table,
                cols.join(", "),
                placeholders.join(", ")
            ),
            expects_existing_row: false,
            exists_sql: None,
            exists_binds_start: 0,
            binds: pairs.iter().map(|(_, v)| (*v).clone()).collect(),
            bind_columns: pairs.iter().map(|(k, _)| (*k).clone()).collect(),
            preview: format!(
                "INSERT INTO {} ({}) VALUES ({});",
                table,
                cols.join(", "),
                literal_vals.join(", ")
            ),
        });
    }

    // UPDATES — exact real-PK set required, non-empty field map.
    for (row_no, update) in payload.updates.iter().enumerate() {
        let pk_obj = update
            .primary_key_values
            .as_object()
            .ok_or_else(|| err(format!("Update {} has no primary-key identity", row_no + 1)))?;
        let fields_obj = update
            .updated_fields
            .as_object()
            .ok_or_else(|| err(format!("Update {} has no changed fields", row_no + 1)))?;

        if key_set(pk_obj) != real_pk {
            return Err(err(format!(
                "Update {} must identify the row by its primary key ({})",
                row_no + 1,
                real_pk.join(", ")
            )));
        }
        for (k, v) in pk_obj {
            if v.is_null() {
                return Err(err(format!("Primary-key column '{}' cannot be NULL", k)));
            }
            if !is_valid(k, v) {
                return Err(err(format!("Unsupported primary-key value for '{}'", k)));
            }
        }
        if fields_obj.is_empty() {
            return Err(err(format!("Update {} changes no columns", row_no + 1)));
        }
        for (k, v) in fields_obj {
            if !all_set.contains(k) {
                return Err(err(format!(
                    "Unknown column '{}' on table '{}' — refresh and restage",
                    k, payload.table_name
                )));
            }
            if !is_valid(k, v) {
                return Err(err(format!("Unsupported value for column '{}'", k)));
            }
        }

        // Deterministic clause order: fields sorted, PK cols in real-PK order.
        let mut field_keys: Vec<String> = fields_obj.keys().cloned().collect();
        field_keys.sort();
        let set_clauses: Vec<String> = field_keys
            .iter()
            .enumerate()
            .map(|(i, k)| format!("{} = {}", dialect.qi(k), placeholder(i + 1, k)))
            .collect();
        let where_clauses: Vec<String> = real_pk
            .iter()
            .enumerate()
            .map(|(i, k)| {
                format!(
                    "{} = {}",
                    dialect.qi(k),
                    placeholder(field_keys.len() + i + 1, k)
                )
            })
            .collect();

        let mut binds: Vec<Value> = Vec::new();
        for k in &field_keys {
            binds.push(fields_obj[k].clone());
        }
        for k in &real_pk {
            binds.push(pk_obj[k].clone());
        }

        let preview_set: Vec<String> = field_keys
            .iter()
            .map(|k| format!("{} = {}", dialect.qi(k), sql_literal(&fields_obj[k])))
            .collect();
        let preview_where: Vec<String> = real_pk
            .iter()
            .map(|k| format!("{} = {}", dialect.qi(k), sql_literal(&pk_obj[k])))
            .collect();

        let exists_where: Vec<String> = real_pk
            .iter()
            .enumerate()
            .map(|(i, k)| format!("{} = {}", dialect.qi(k), placeholder(i + 1, k)))
            .collect();
        let exists_binds_start = field_keys.len();

        out.push(BoundStatement {
            sql: format!(
                "UPDATE {} SET {} WHERE {}",
                table,
                set_clauses.join(", "),
                where_clauses.join(" AND ")
            ),
            expects_existing_row: true,
            exists_sql: Some(format!(
                "SELECT 1 FROM {} WHERE {}",
                table,
                exists_where.join(" AND ")
            )),
            exists_binds_start,
            binds,
            bind_columns: field_keys
                .into_iter()
                .chain(real_pk.iter().cloned())
                .collect(),
            preview: format!(
                "UPDATE {} SET {} WHERE {};",
                table,
                preview_set.join(", "),
                preview_where.join(" AND ")
            ),
        });
    }

    // DELETES — exact real-PK set required.
    for (row_no, del) in payload.deletes.iter().enumerate() {
        let pk_obj = del
            .as_object()
            .ok_or_else(|| err(format!("Delete {} has no primary-key identity", row_no + 1)))?;

        if key_set(pk_obj) != real_pk {
            return Err(err(format!(
                "Delete {} must identify the row by its primary key ({})",
                row_no + 1,
                real_pk.join(", ")
            )));
        }
        for (k, v) in pk_obj {
            if v.is_null() {
                return Err(err(format!("Primary-key column '{}' cannot be NULL", k)));
            }
            if !is_valid(k, v) {
                return Err(err(format!("Unsupported primary-key value for '{}'", k)));
            }
        }

        let where_clauses: Vec<String> = real_pk
            .iter()
            .enumerate()
            .map(|(i, k)| format!("{} = {}", dialect.qi(k), placeholder(i + 1, k)))
            .collect();
        let preview_where: Vec<String> = real_pk
            .iter()
            .map(|k| format!("{} = {}", dialect.qi(k), sql_literal(&pk_obj[k])))
            .collect();

        let where_sql = where_clauses.join(" AND ");
        out.push(BoundStatement {
            sql: format!("DELETE FROM {} WHERE {}", table, where_sql),
            expects_existing_row: true,
            exists_sql: Some(format!("SELECT 1 FROM {} WHERE {}", table, where_sql)),
            exists_binds_start: 0,
            binds: real_pk.iter().map(|k| pk_obj[k].clone()).collect(),
            bind_columns: real_pk.clone(),
            preview: format!(
                "DELETE FROM {} WHERE {};",
                table,
                preview_where.join(" AND ")
            ),
        });
    }

    Ok(out)
}

/// Build the review diff (literal-rendered SQL) from a validated plan's
/// previews. Counts come from the payload itself.
pub fn diff_from_plan(payload: &StagedCommitPayload, plan: &[BoundStatement]) -> StagedDiffSummary {
    StagedDiffSummary {
        insert_count: payload.inserts.len(),
        update_count: payload.updates.len(),
        delete_count: payload.deletes.len(),
        generated_sql: plan.iter().map(|s| s.preview.clone()).collect(),
    }
}
