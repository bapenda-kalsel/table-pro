mod backup;

use super::common::{self, staged, Dialect, ParamStyle};
use super::factory::TlsConfig;
use super::DatabaseDriver;
use crate::errors::{AppError, AppResult, ResultExt};
use crate::models::{
    DatabaseStats, ExplainResult, ExplainStep, ExportResult, ForeignKeyInfo, ForeignKeySpec,
    FullTableSchema, GlobalSearchResult, IndexInfo, QueryResultData, RestoreReport,
    StagedCommitPayload, StagedDiffSummary, TableColumnMetadata, TableInfo, TriggerInfo,
};
use async_trait::async_trait;
use serde_json::{json, Map, Value};
use sqlx::mysql::{MySqlConnectOptions, MySqlPool, MySqlPoolOptions, MySqlRow};
use sqlx::{Column, Row, TypeInfo, ValueRef};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Verbs whose statements return rows (everything else -> affected-rows result).
const ROW_RETURNING_VERBS: &[&str] = &[
    "select", "show", "explain", "describe", "desc", "with", "values", "table",
];

pub struct MysqlDriver {
    pool: MySqlPool,
    database: String,
    host: String,
    port: u16,
}

fn mysql_text_literal(text: &str) -> String {
    if text.contains(['\\', '\0', '\x1a']) {
        format!(
            "CONVERT({} USING utf8mb4)",
            common::binary_literal(text.as_bytes())
        )
    } else {
        format!("'{}'", text.replace('\'', "''"))
    }
}

fn qi(ident: &str) -> String {
    Dialect::Backtick.qi(ident)
}

/// Quote a possibly schema-qualified name (`db`.`table`).
#[cfg(test)]
fn qi_path(name: &str) -> String {
    Dialect::Backtick.qi_path(name)
}

/// Hex digits for a staged value aimed at a binary column. `0x...` is how the
/// grid displays binary data, so it means those bytes; anything else is text.
fn binary_input_to_hex(column: &str, value: &Value) -> AppResult<String> {
    let text = match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let Some(digits) = text.strip_prefix("0x") else {
        return Ok(text.bytes().map(|b| format!("{:02x}", b)).collect());
    };
    if digits.len() % 2 != 0 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AppError::validation(format!(
            "Column '{}' needs complete hexadecimal bytes after 0x. Long values are shortened in the grid and cannot be edited there.",
            column
        )));
    }
    Ok(digits.to_string())
}

fn to_hex(b: &[u8]) -> String {
    const MAX: usize = 256;
    let hex: String = b.iter().take(MAX).map(|x| format!("{:02x}", x)).collect();
    if b.len() > MAX {
        format!("0x{}…({} bytes)", hex, b.len())
    } else {
        format!("0x{}", hex)
    }
}

/// Bind a JSON scalar to a MySQL query placeholder.
fn bind_json<'q>(
    q: sqlx::query::Query<'q, sqlx::MySql, sqlx::mysql::MySqlArguments>,
    v: &'q serde_json::Value,
) -> sqlx::query::Query<'q, sqlx::MySql, sqlx::mysql::MySqlArguments> {
    match v {
        serde_json::Value::Null => q.bind(None::<String>),
        serde_json::Value::Bool(b) => q.bind(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                q.bind(i)
            } else if let Some(u) = n.as_u64() {
                q.bind(u)
            } else {
                q.bind(n.as_f64().unwrap_or(0.0))
            }
        }
        serde_json::Value::String(s) => q.bind(s.as_str()),
        // Rejected by staged-plan validation; render as text if reached.
        other => q.bind(other.to_string()),
    }
}

impl MysqlDriver {
    pub async fn new(
        host: &str,
        port: u16,
        database: &str,
        username: &str,
        password: Option<&str>,
        tls: &TlsConfig,
    ) -> AppResult<Self> {
        use super::factory::TlsMode;
        use sqlx::mysql::MySqlSslMode;

        let mut opts = MySqlConnectOptions::new()
            .host(host)
            .port(port)
            .username(username)
            .database(database)
            .ssl_mode(match tls.mode {
                TlsMode::Disabled => MySqlSslMode::Disabled,
                TlsMode::Prefer => MySqlSslMode::Preferred,
                TlsMode::Required => MySqlSslMode::Required,
                TlsMode::VerifyCa => MySqlSslMode::VerifyCa,
                TlsMode::VerifyFull => MySqlSslMode::VerifyIdentity,
            });
        if let Some(pw) = password {
            opts = opts.password(pw);
        }
        if let Some(ca) = &tls.ca_cert_path {
            opts = opts.ssl_ca(ca);
        }

        let pool = MySqlPoolOptions::new()
            .max_connections(5)
            .acquire_timeout(Duration::from_secs(10))
            .connect_with(opts)
            .await
            .map_err(AppError::from)?;

        Ok(Self {
            pool,
            database: database.to_string(),
            host: host.to_string(),
            port,
        })
    }

    /// Staged commit is only atomic on transactional engines. Refuse
    /// non-transactional storage (e.g. MyISAM) rather than promise rollback
    /// the engine cannot provide.
    async fn require_transactional_table(&self, table: &str) -> AppResult<()> {
        let row = sqlx::query(
            "SELECT ENGINE FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?",
        )
        .bind(table)
        .fetch_optional(&self.pool)
        .await
        .map_err(AppError::from)?;

        let engine = row
            .and_then(|r| r.try_get::<String, _>("ENGINE").ok())
            .ok_or_else(|| AppError::not_found(format!("Table '{}' not found", table)))?;

        if !engine.eq_ignore_ascii_case("innodb") {
            return Err(AppError::unsupported(format!(
                "Staged commit requires a transactional engine — table '{}' uses {}",
                table, engine
            )));
        }
        Ok(())
    }

    /// Validate staged payload against live metadata and build the bound plan.
    async fn writable_columns(
        conn: &mut sqlx::MySqlConnection,
        schema: &str,
        table: &str,
    ) -> AppResult<String> {
        let columns: Vec<String> = sqlx::query_scalar(
            "SELECT COLUMN_NAME FROM information_schema.COLUMNS
             WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?
               AND COALESCE(GENERATION_EXPRESSION, '') = '' ORDER BY ORDINAL_POSITION",
        )
        .bind(schema)
        .bind(table)
        .fetch_all(conn)
        .await?;
        if columns.is_empty() {
            return Err(AppError::unsupported(format!(
                "No writable MySQL columns in {table}"
            )));
        }
        Ok(columns.iter().map(|c| qi(c)).collect::<Vec<_>>().join(", "))
    }

    async fn resolve_table(&self, name: &str) -> AppResult<(String, String)> {
        if let Some((schema, table)) = name.split_once('.') {
            let exists: i64 = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?)",
            ).bind(name).fetch_one(&self.pool).await?;
            if exists == 0 {
                return Ok((schema.to_string(), table.to_string()));
            }
        }
        Ok((self.database.clone(), name.to_string()))
    }

    async fn staged_plan(
        &self,
        payload: &StagedCommitPayload,
    ) -> AppResult<Vec<staged::BoundStatement>> {
        let cols = self.get_table_schema(&payload.table_name).await?;
        let pk: Vec<String> = cols
            .iter()
            .filter(|c| c.is_primary_key)
            .map(|c| c.name.clone())
            .collect();
        let all: Vec<String> = cols.iter().map(|c| c.name.clone()).collect();
        let types: std::collections::HashMap<_, _> = cols
            .iter()
            .map(|c| (c.name.as_str(), c.data_type.as_str()))
            .collect();
        let is_binary = |column: &str| {
            types.get(column).is_some_and(|ty| {
                let ty = ty.to_ascii_lowercase();
                let base = ty.split(['(', ' ']).next().unwrap_or_default();
                base == "binary" || base == "varbinary" || base.ends_with("blob")
            })
        };
        let mut plan = staged::build_staged_plan_with(
            Dialect::Backtick,
            payload,
            &pk,
            &all,
            &qi(&payload.table_name),
            |_, column| {
                if is_binary(column) {
                    "UNHEX(?)".to_string()
                } else {
                    "?".to_string()
                }
            },
            |_, _| false,
        )?;
        for stmt in &mut plan {
            for (column, value) in stmt.bind_columns.iter().zip(&mut stmt.binds) {
                if is_binary(column) {
                    if !value.is_null() {
                        *value = Value::String(binary_input_to_hex(column, value)?);
                    }
                    continue;
                }
                if let (Some(ty), Some(text)) = (types.get(column.as_str()), value.as_str()) {
                    let ty = ty.to_ascii_lowercase();
                    let base = ty.split(['(', ' ']).next().unwrap_or_default();
                    if matches!(
                        base,
                        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" | "bit"
                    ) {
                        let text = text.trim();
                        if ty.contains("unsigned") || base == "bit" {
                            if let Ok(v) = text.parse::<u64>() {
                                *value = serde_json::json!(v);
                            }
                        } else if let Ok(v) = text.parse::<i64>() {
                            *value = serde_json::json!(v);
                        }
                    }
                }
            }
        }
        Ok(plan)
    }

    fn temporal_text(row: &MySqlRow, i: usize, ty: &str) -> Result<Option<String>, sqlx::Error> {
        // sqlx-mysql's `is_null()` reports packed zero dates (`0000-00-00`) as
        // null; `try_get_unchecked::<&[u8]>` only yields `UnexpectedNullError`
        // for a real SQL NULL.
        let bytes = match row.try_get_unchecked::<&[u8], _>(i) {
            Ok(b) => b,
            Err(sqlx::Error::ColumnDecode { source, .. })
                if source.is::<sqlx::error::UnexpectedNullError>() =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        if ty == "TIMESTAMP" {
            if let Ok(v) = row.try_get::<chrono::DateTime<chrono::Utc>, _>(i) {
                return Ok(Some(v.naive_utc().to_string()));
            }
        }
        // Text-protocol temporal values are ASCII (`YYYY-MM-DD...`); binary
        // values are length-prefixed with length byte 0, 4, 7, or 11.
        if bytes.len() >= 10 && bytes[0].is_ascii_digit() && bytes[4] == b'-' {
            let s = std::str::from_utf8(bytes).map_err(|e| sqlx::Error::ColumnDecode {
                index: i.to_string(),
                source: Box::new(e),
            })?;
            return Ok(Some(s.to_string()));
        }
        let (year, month, day) = match bytes {
            [] | [0] => (0, 0, 0),
            [len, y0, y1, month, day, ..]
                if matches!(*len, 4 | 7 | 11) && bytes.len() == usize::from(*len) + 1 =>
            {
                (u16::from_le_bytes([*y0, *y1]), *month, *day)
            }
            _ => {
                return Err(sqlx::Error::ColumnDecode {
                    index: i.to_string(),
                    source: "Unexpected binary temporal encoding".into(),
                })
            }
        };
        let mut text = format!("{year:04}-{month:02}-{day:02}");
        if ty != "DATE" {
            let time = bytes.get(5..8).unwrap_or(&[0, 0, 0]);
            text.push_str(&format!(" {:02}:{:02}:{:02}", time[0], time[1], time[2]));
            if let Some(us) = bytes.get(8..12) {
                text.push_str(&format!(
                    ".{:06}",
                    u32::from_le_bytes(us.try_into().unwrap())
                ));
            }
        }
        Ok(Some(text))
    }

    fn decode_value_to_json(row: &MySqlRow, i: usize) -> Result<Value, String> {
        let type_name = row
            .columns()
            .get(i)
            .map(|c| c.type_info().name().to_uppercase())
            .unwrap_or_default();
        if matches!(type_name.as_str(), "DATE" | "DATETIME" | "TIMESTAMP") {
            return match Self::temporal_text(row, i, &type_name) {
                Ok(Some(s)) => Ok(Value::String(s)),
                Ok(None) => Ok(Value::Null),
                Err(_) => Err(type_name),
            };
        }
        let raw = row.try_get_raw(i).map_err(|_| type_name.clone())?;
        if raw.is_null() {
            return Ok(Value::Null);
        }
        let decoded: Result<Value, sqlx::Error> = match type_name.as_str() {
            t if t.contains("UNSIGNED") && t.contains("INT") => row
                .try_get::<u64, _>(i)
                .map(Value::from)
                .or_else(|_| row.try_get::<i64, _>(i).map(Value::from)),
            "BIT" | "YEAR" => row.try_get_unchecked::<u64, _>(i).map(Value::from),
            "TINYINT" | "SMALLINT" | "MEDIUMINT" | "INT" | "INTEGER" | "BIGINT" | "BOOL"
            | "BOOLEAN" => row.try_get::<i64, _>(i).map(Value::from),
            "FLOAT" | "DOUBLE" | "DOUBLE PRECISION" | "REAL" => row.try_get::<f64, _>(i).map(|v| {
                if v.is_finite() {
                    json!(v)
                } else {
                    Value::String(v.to_string())
                }
            }),
            "DECIMAL" | "NEWDECIMAL" | "NUMERIC" => {
                row.try_get_unchecked::<String, _>(i).map(Value::from)
            }
            "TIME" => row
                .try_get::<sqlx::mysql::types::MySqlTime, _>(i)
                .map(|v| json!(v.to_string())),
            "JSON" => row.try_get::<serde_json::Value, _>(i),
            "BLOB" | "TINYBLOB" | "MEDIUMBLOB" | "LONGBLOB" | "BINARY" | "VARBINARY" => {
                row.try_get::<Vec<u8>, _>(i).map(|b| json!(to_hex(&b)))
            }
            "GEOMETRY" => row
                .try_get_unchecked::<&[u8], _>(i)
                .map(|b| json!(to_hex(b))),
            _ => row.try_get_unchecked::<String, _>(i).map(Value::from),
        };
        decoded.map_err(|_| type_name)
    }

    fn value_to_json(row: &MySqlRow, i: usize) -> Value {
        match Self::decode_value_to_json(row, i) {
            Ok(v) => v,
            Err(type_name) => row
                .try_get_unchecked::<&[u8], _>(i)
                .map(|bytes| json!(to_hex(bytes)))
                .unwrap_or_else(|_| json!(format!("<unreadable {type_name}>"))),
        }
    }

    fn sql_row(row: &MySqlRow) -> AppResult<Vec<(String, String)>> {
        row.columns()
            .iter()
            .enumerate()
            .map(|(i, column)| {
                let ty = column.type_info().name();
                let value = if matches!(ty, "DATE" | "DATETIME" | "TIMESTAMP") {
                    match Self::temporal_text(row, i, ty).map_err(AppError::from)? {
                        Some(v) => mysql_text_literal(&v),
                        None => "NULL".to_string(),
                    }
                } else if row.try_get_raw(i)?.is_null() {
                    "NULL".to_string()
                } else {
                    match ty {
                        "BLOB" | "TINYBLOB" | "MEDIUMBLOB" | "LONGBLOB" | "BINARY"
                        | "VARBINARY" => common::binary_literal(row.try_get::<&[u8], _>(i)?),
                        "DECIMAL" | "NEWDECIMAL" | "NUMERIC" => {
                            row.try_get_unchecked::<String, _>(i)?
                        }
                        "GEOMETRY" => {
                            let raw = row.try_get_unchecked::<&[u8], _>(i)?;
                            let (srid_bytes, wkb) = raw.split_at_checked(4).ok_or_else(|| {
                                AppError::validation("Invalid MySQL geometry value")
                            })?;
                            let srid = u32::from_le_bytes(srid_bytes.try_into().unwrap());
                            if srid == 0 {
                                format!("ST_GeomFromWKB({}, 0)", common::binary_literal(wkb))
                            } else {
                                format!(
                                    "ST_GeomFromWKB({}, {} /*!80000 , 'axis-order=long-lat' */)",
                                    common::binary_literal(wkb),
                                    srid
                                )
                            }
                        }
                        "JSON" => mysql_text_literal(&row.try_get::<Value, _>(i)?.to_string()),
                        _ => match Self::decode_value_to_json(row, i) {
                            Ok(Value::String(s)) => mysql_text_literal(&s),
                            Ok(value) if !value.is_null() => common::sql_literal(&value),
                            _ => {
                                return Err(AppError::unsupported(format!(
                                    "Cannot export MySQL column '{}' of type {} to SQL",
                                    column.name(),
                                    ty
                                )))
                            }
                        },
                    }
                };
                Ok((column.name().to_string(), value))
            })
            .collect()
    }

    fn row_to_json(row: &MySqlRow) -> Vec<Value> {
        (0..row.columns().len())
            .map(|i| Self::value_to_json(row, i))
            .map(common::exact_ui_value)
            .collect()
    }

    fn row_to_map(row: &MySqlRow) -> Map<String, Value> {
        let mut m = Map::new();
        for (i, c) in row.columns().iter().enumerate() {
            m.insert(c.name().to_string(), Self::value_to_json(row, i));
        }
        m
    }

    fn col_types(row: &MySqlRow) -> Vec<String> {
        row.columns()
            .iter()
            .map(|c| c.type_info().name().to_uppercase())
            .collect()
    }
}

#[async_trait]
impl DatabaseDriver for MysqlDriver {
    async fn ping(&self) -> AppResult<f64> {
        let start = Instant::now();
        sqlx::query("SELECT 1")
            .fetch_one(&self.pool)
            .await
            .map_err(AppError::from)?;
        Ok(start.elapsed().as_secs_f64() * 1000.0)
    }

    async fn list_tables(&self) -> AppResult<Vec<TableInfo>> {
        let rows = sqlx::query(
            "SELECT TABLE_NAME, TABLE_TYPE, TABLE_ROWS
             FROM information_schema.TABLES
             WHERE TABLE_SCHEMA = DATABASE()
             ORDER BY TABLE_NAME;",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(AppError::from)?;

        Ok(rows
            .iter()
            .map(|r| {
                let t: String = r.try_get_unchecked("TABLE_TYPE").unwrap_or_default();
                TableInfo {
                    name: r.try_get("TABLE_NAME").unwrap_or_default(),
                    table_type: if t == "BASE TABLE" { "table" } else { "view" }.to_string(),
                    row_count_estimate: r.try_get::<i64, _>("TABLE_ROWS").ok().filter(|n| *n >= 0),
                }
            })
            .collect())
    }

    async fn get_table_schema(&self, table: &str) -> AppResult<Vec<TableColumnMetadata>> {
        let rows = sqlx::query(
            "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, CAST(COLUMN_KEY AS CHAR) AS COLUMN_KEY, COLUMN_DEFAULT, COLUMN_COMMENT
             FROM information_schema.COLUMNS
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?
             ORDER BY ORDINAL_POSITION;",
        )
        .bind(table)
        .fetch_all(&self.pool)
        .await
        .map_err(AppError::from)?;

        Ok(rows
            .iter()
            .map(|r| TableColumnMetadata {
                name: r.try_get("COLUMN_NAME").unwrap_or_default(),
                data_type: r.try_get_unchecked("COLUMN_TYPE").unwrap_or_default(),
                is_nullable: r
                    .try_get::<String, _>("IS_NULLABLE")
                    .map(|v| v == "YES")
                    .unwrap_or(true),
                is_primary_key: r
                    .try_get::<String, _>("COLUMN_KEY")
                    .map(|v| v == "PRI")
                    .unwrap_or(false),
                default_value: r.try_get("COLUMN_DEFAULT").ok().flatten(),
                comment: r
                    .try_get::<String, _>("COLUMN_COMMENT")
                    .ok()
                    .filter(|s| !s.is_empty()),
            })
            .collect())
    }

    async fn get_full_schema(&self, table: &str) -> AppResult<FullTableSchema> {
        let columns = self.get_table_schema(table).await?;

        // Indexes
        let idx_rows = sqlx::query(
            "SELECT INDEX_NAME, NON_UNIQUE, COLUMN_NAME
             FROM information_schema.STATISTICS
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?
             ORDER BY INDEX_NAME, SEQ_IN_INDEX;",
        )
        .bind(table)
        .fetch_all(&self.pool)
        .await
        .map_err(AppError::from)?;

        let mut idx_map: BTreeMap<String, IndexInfo> = BTreeMap::new();
        for r in &idx_rows {
            let name: String = r.try_get("INDEX_NAME").unwrap_or_default();
            let non_unique: i64 = r.try_get("NON_UNIQUE").unwrap_or(1);
            let col: String = r.try_get("COLUMN_NAME").unwrap_or_default();
            let entry = idx_map.entry(name.clone()).or_insert_with(|| IndexInfo {
                name: name.clone(),
                columns: vec![],
                is_unique: non_unique == 0,
                origin: if name == "PRIMARY" {
                    "pk".to_string()
                } else if non_unique == 0 {
                    "u".to_string()
                } else {
                    "c".to_string()
                },
                is_partial: false,
            });
            entry.columns.push(col);
        }

        // Foreign keys
        let fk_rows = sqlx::query(
            "SELECT k.CONSTRAINT_NAME, k.COLUMN_NAME, k.REFERENCED_TABLE_NAME,
                    k.REFERENCED_COLUMN_NAME, rc.UPDATE_RULE, rc.DELETE_RULE
             FROM information_schema.KEY_COLUMN_USAGE k
             JOIN information_schema.REFERENTIAL_CONSTRAINTS rc
               ON rc.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA
              AND rc.CONSTRAINT_NAME = k.CONSTRAINT_NAME
             WHERE k.TABLE_SCHEMA = DATABASE() AND k.TABLE_NAME = ?
               AND k.REFERENCED_TABLE_NAME IS NOT NULL;",
        )
        .bind(table)
        .fetch_all(&self.pool)
        .await
        .map_err(AppError::from)?;

        let foreign_keys = fk_rows
            .iter()
            .enumerate()
            .map(|(i, r)| ForeignKeyInfo {
                id: i as i64,
                from_column: r.try_get("COLUMN_NAME").unwrap_or_default(),
                referenced_table: r.try_get("REFERENCED_TABLE_NAME").unwrap_or_default(),
                to_column: r.try_get("REFERENCED_COLUMN_NAME").ok(),
                on_update: r
                    .try_get::<String, _>("UPDATE_RULE")
                    .unwrap_or_else(|_| "RESTRICT".to_string()),
                on_delete: r
                    .try_get::<String, _>("DELETE_RULE")
                    .unwrap_or_else(|_| "RESTRICT".to_string()),
            })
            .collect();

        // Triggers
        let trg_rows = sqlx::query(
            "SELECT TRIGGER_NAME, EVENT_MANIPULATION, ACTION_TIMING, ACTION_STATEMENT
             FROM information_schema.TRIGGERS
             WHERE TRIGGER_SCHEMA = DATABASE() AND EVENT_OBJECT_TABLE = ?;",
        )
        .bind(table)
        .fetch_all(&self.pool)
        .await
        .map_err(AppError::from)?;

        let triggers = trg_rows
            .iter()
            .map(|r| {
                let name: String = r.try_get("TRIGGER_NAME").unwrap_or_default();
                let event: String = r
                    .try_get_unchecked("EVENT_MANIPULATION")
                    .unwrap_or_default();
                let timing: String = r.try_get_unchecked("ACTION_TIMING").unwrap_or_default();
                let body: String = r.try_get_unchecked("ACTION_STATEMENT").unwrap_or_default();
                TriggerInfo {
                    sql: format!(
                        "CREATE TRIGGER {} {} {} ON {} FOR EACH ROW {}",
                        qi(&name),
                        timing,
                        event,
                        qi(table),
                        body
                    ),
                    name,
                    table_name: table.to_string(),
                }
            })
            .collect();

        let ddl = self.get_table_ddl(table).await.ok();

        Ok(FullTableSchema {
            columns,
            indexes: idx_map.into_values().collect(),
            foreign_keys,
            triggers,
            ddl,
        })
    }

    async fn get_table_data(
        &self,
        table: &str,
        limit: u32,
        offset: u32,
        filter: Option<&str>,
        sort_by: Option<&str>,
        sort_dir: Option<&str>,
    ) -> AppResult<QueryResultData> {
        let start = Instant::now();
        let data_sql = common::table_data_query(
            Dialect::Backtick,
            table,
            limit,
            offset,
            filter,
            sort_by,
            sort_dir,
        );
        let count_sql = common::count_query(Dialect::Backtick, table, filter);

        let total_rows: i64 = sqlx::query(&count_sql)
            .fetch_one(&self.pool)
            .await
            .and_then(|r| r.try_get("n"))
            .unwrap_or(0);

        let rows = sqlx::query(&data_sql)
            .fetch_all(&self.pool)
            .await
            .map_err(AppError::from)?;

        let (columns, column_types) = match rows.first() {
            Some(r) => (
                r.columns().iter().map(|c| c.name().to_string()).collect(),
                Self::col_types(r),
            ),
            None => {
                let schema = self.get_table_schema(table).await.unwrap_or_default();
                (
                    schema.iter().map(|c| c.name.clone()).collect(),
                    schema.iter().map(|c| c.data_type.clone()).collect(),
                )
            }
        };

        Ok(QueryResultData {
            columns,
            column_types,
            rows: rows.iter().map(Self::row_to_json).collect(),
            execution_time_ms: start.elapsed().as_secs_f64() * 1000.0,
            affected_rows: 0,
            total_rows: total_rows.max(0) as u64,
        })
    }

    async fn execute_query(&self, sql: &str) -> AppResult<QueryResultData> {
        let start = Instant::now();
        let verb = crate::models::detect_statement_type(sql).to_lowercase();

        if ROW_RETURNING_VERBS.contains(&verb.as_str()) {
            let rows = sqlx::query(sql)
                .fetch_all(&self.pool)
                .await
                .map_err(AppError::from)?;
            let (columns, column_types) = match rows.first() {
                Some(r) => (
                    r.columns().iter().map(|c| c.name().to_string()).collect(),
                    Self::col_types(r),
                ),
                None => (vec![], vec![]),
            };
            Ok(QueryResultData {
                columns,
                column_types,
                total_rows: rows.len() as u64,
                rows: rows.iter().map(Self::row_to_json).collect(),
                execution_time_ms: start.elapsed().as_secs_f64() * 1000.0,
                affected_rows: 0,
            })
        } else {
            let res = sqlx::query(sql)
                .execute(&self.pool)
                .await
                .map_err(AppError::from)?;
            Ok(QueryResultData {
                columns: vec!["Affected Rows".to_string()],
                column_types: vec!["INTEGER".to_string()],
                rows: vec![vec![json!(res.rows_affected())]],
                execution_time_ms: start.elapsed().as_secs_f64() * 1000.0,
                affected_rows: res.rows_affected(),
                total_rows: 1,
            })
        }
    }

    async fn explain_query(&self, sql: &str) -> AppResult<ExplainResult> {
        let explain_sql = format!("EXPLAIN {}", sql.trim_end_matches(';'));
        let rows = sqlx::query(&explain_sql)
            .fetch_all(&self.pool)
            .await
            .map_err(AppError::from)?;

        let mut steps = Vec::new();
        let mut has_full_scan = false;
        let mut uses_index = false;
        let mut temp_btree = false;
        let mut warnings = Vec::new();

        for (i, r) in rows.iter().enumerate() {
            let m = Self::row_to_map(r);
            let get = |k: &str| -> String {
                m.get(k)
                    .map(|v| match v {
                        Value::String(s) => s.clone(),
                        Value::Null => String::new(),
                        o => o.to_string(),
                    })
                    .unwrap_or_default()
            };
            let table = get("table");
            let access = get("type");
            let key = get("key");
            let est_rows = get("rows");
            let extra = get("Extra");

            if access.eq_ignore_ascii_case("ALL") {
                has_full_scan = true;
                warnings.push(format!("Full table scan on '{}'", table));
            }
            if !key.is_empty() && key != "null" {
                uses_index = true;
            }
            if extra.contains("Using filesort") || extra.contains("Using temporary") {
                temp_btree = true;
            }

            steps.push(ExplainStep {
                id: i as i64,
                parent: 0,
                detail: format!(
                    "{} {} access={} key={} rows≈{} {}",
                    get("select_type"),
                    table,
                    access,
                    if key.is_empty() { "-" } else { &key },
                    est_rows,
                    extra
                ),
                children: vec![],
            });
        }

        if temp_btree {
            warnings.push(
                "Uses temporary table / filesort — consider an index to support ORDER BY/GROUP BY"
                    .to_string(),
            );
        }

        Ok(ExplainResult {
            steps,
            has_full_scan,
            uses_index,
            uses_temp_btree: temp_btree,
            warnings,
        })
    }

    async fn preview_staged_changes(
        &self,
        payload: &StagedCommitPayload,
    ) -> AppResult<StagedDiffSummary> {
        let plan = self.staged_plan(payload).await?;
        Ok(staged::diff_from_plan(payload, &plan))
    }

    async fn commit_staged_changes(
        &self,
        payload: StagedCommitPayload,
    ) -> AppResult<QueryResultData> {
        self.require_transactional_table(&payload.table_name)
            .await?;
        let plan = self.staged_plan(&payload).await?;
        let start = Instant::now();

        let mut tx = self
            .pool
            .begin()
            .await
            .db_with(|e| format!("Transaction begin failed: {}", e))?;

        let mut total_affected = 0;
        for stmt in &plan {
            if let Some(exists_sql) = &stmt.exists_sql {
                let lock_sql = format!("{exists_sql} FOR UPDATE");
                let mut check = sqlx::query(&lock_sql);
                for v in stmt.pk_binds() {
                    check = bind_json(check, v);
                }
                let found = check
                    .fetch_optional(&mut *tx)
                    .await
                    .db_with(|e| format!("Failed checking target row '{}': {}", stmt.preview, e))?;
                stmt.check_existing_row(found.is_some())?;
            }
            let mut q = sqlx::query(&stmt.sql);
            for v in &stmt.binds {
                q = bind_json(q, v);
            }
            let res = q
                .execute(&mut *tx)
                .await
                .db_with(|e| format!("Failed executing '{}': {}", stmt.preview, e))?;
            stmt.check_rows_affected(res.rows_affected())?;
            total_affected += res.rows_affected();
        }

        tx.commit()
            .await
            .db_with(|e| format!("Transaction commit failed: {}", e))?;

        Ok(QueryResultData {
            columns: vec![
                "Committed Statements".to_string(),
                "Total Affected".to_string(),
            ],
            column_types: vec!["INTEGER".to_string(), "INTEGER".to_string()],
            rows: vec![vec![json!(plan.len()), json!(total_affected)]],
            execution_time_ms: start.elapsed().as_secs_f64() * 1000.0,
            affected_rows: total_affected,
            total_rows: 1,
        })
    }

    async fn get_table_ddl(&self, table: &str) -> AppResult<String> {
        let (schema, name) = self.resolve_table(table).await?;
        let row = sqlx::query(&format!("SHOW CREATE TABLE {}.{}", qi(&schema), qi(&name)))
            .fetch_one(&self.pool)
            .await
            .map_err(AppError::from)?;
        // Column 1 is "Create Table"/"Create View"
        row.try_get::<String, _>(1)
            .db_with(|e| format!("No DDL for '{}': {}", table, e))
    }

    async fn run_maintenance(&self, action: &str, table: Option<&str>) -> AppResult<String> {
        // Resolve target list: given table or every base table in this schema.
        let targets: Vec<String> = match table {
            Some(t) => vec![t.to_string()],
            None => self
                .list_tables()
                .await?
                .iter()
                .filter(|t| t.table_type == "table")
                .map(|t| t.name.clone())
                .collect(),
        };
        if targets.is_empty() {
            return Err(AppError::validation("No tables to operate on"));
        }
        let joined = targets.iter().map(|t| qi(t)).collect::<Vec<_>>().join(", ");

        match action.to_lowercase().as_str() {
            "vacuum" => {
                // MySQL equivalent of VACUUM: OPTIMIZE TABLE rebuilds + frees space.
                sqlx::query(&format!("OPTIMIZE TABLE {}", joined))
                    .execute(&self.pool)
                    .await
                    .map_err(AppError::from)?;
                Ok(format!(
                    "OPTIMIZE TABLE completed on {} table(s).",
                    targets.len()
                ))
            }
            "integrity_check" => {
                let rows = sqlx::query(&format!("CHECK TABLE {}", joined))
                    .fetch_all(&self.pool)
                    .await
                    .map_err(AppError::from)?;
                let mut msgs = Vec::new();
                for r in &rows {
                    let m = Self::row_to_map(r);
                    let t = m.get("Table").and_then(|v| v.as_str()).unwrap_or("?");
                    let txt = m.get("Msg_text").and_then(|v| v.as_str()).unwrap_or("");
                    msgs.push(format!("{}: {}", t, txt));
                }
                Ok(format!("CHECK TABLE result:\n{}", msgs.join("\n")))
            }
            "analyze" => {
                sqlx::query(&format!("ANALYZE TABLE {}", joined))
                    .execute(&self.pool)
                    .await
                    .map_err(AppError::from)?;
                Ok(format!(
                    "ANALYZE TABLE completed on {} table(s).",
                    targets.len()
                ))
            }
            "reindex" => {
                sqlx::query(&format!("OPTIMIZE TABLE {}", joined))
                    .execute(&self.pool)
                    .await
                    .map_err(AppError::from)?;
                Ok(format!(
                    "Tables rebuilt (index reorganization) on {} table(s).",
                    targets.len()
                ))
            }
            other => Err(AppError::unsupported(format!(
                "Unsupported maintenance action '{}'",
                other
            ))),
        }
    }

    async fn search_text_in_database(&self, keyword: &str) -> AppResult<Vec<GlobalSearchResult>> {
        let tables = self.list_tables().await?;
        let mut results = Vec::new();
        let pattern = common::like_contains(keyword);

        for t in tables.iter().filter(|t| t.table_type == "table") {
            let cols = self.get_table_schema(&t.name).await.unwrap_or_default();
            let text_cols: Vec<&TableColumnMetadata> = cols
                .iter()
                .filter(|c| {
                    let d = c.data_type.to_lowercase();
                    d.contains("char")
                        || d.contains("text")
                        || d.contains("enum")
                        || d.contains("json")
                })
                .collect();

            for c in text_cols {
                let sql = format!(
                    "SELECT * FROM {} WHERE {} LIKE ? ESCAPE '!' LIMIT 5;",
                    qi(&t.name),
                    qi(&c.name),
                );
                if let Ok(rows) = sqlx::query(&sql).bind(&pattern).fetch_all(&self.pool).await {
                    if !rows.is_empty() {
                        let samples: Vec<Value> = rows
                            .iter()
                            .take(3)
                            .map(|r| {
                                Value::Object(
                                    Self::row_to_map(r)
                                        .into_iter()
                                        .map(|(k, v)| (k, common::exact_ui_value(v)))
                                        .collect(),
                                )
                            })
                            .collect();
                        results.push(GlobalSearchResult {
                            table_name: t.name.clone(),
                            column_name: c.name.clone(),
                            match_count: rows.len(),
                            sample_rows: samples,
                        });
                    }
                }
            }
        }
        Ok(results)
    }

    async fn export_table(
        &self,
        table: &str,
        format: &str,
        filter: Option<&str>,
        dest_dir: &std::path::Path,
    ) -> AppResult<ExportResult> {
        let (schema, name) = self.resolve_table(table).await?;
        let mut conn = self.pool.acquire().await?;
        let path = format!("{}.{}", qi(&schema), qi(&name));
        let columns = if format == "sql" {
            conn.close_on_drop();
            sqlx::query("SET SESSION time_zone = '+00:00'")
                .execute(&mut *conn)
                .await?;
            Self::writable_columns(&mut conn, &schema, &name).await?
        } else {
            "*".to_string()
        };
        let mut query = format!("SELECT {columns} FROM {path}");
        if let Some(f) = filter.filter(|f| !f.trim().is_empty()) {
            query.push_str(&format!(" WHERE {f}"));
        }
        let rows = sqlx::query(&query)
            .fetch_all(&mut *conn)
            .await
            .db_with(|e| format!("Export query failed: {}", e))?;
        if format == "sql" {
            conn.close().await?;
        } else {
            drop(conn);
        }

        let headers: Vec<String> = if let Some(first) = rows.first() {
            first
                .columns()
                .iter()
                .map(|c| c.name().to_string())
                .collect()
        } else {
            self.get_table_schema(table)
                .await
                .unwrap_or_default()
                .iter()
                .map(|c| c.name.clone())
                .collect()
        };

        let ts = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        let safe_table: String = table
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();

        let bytes = if format == "sql" {
            let ddl = self.get_table_ddl(table).await?;
            let table_sql = common::table_dump(
                Dialect::Backtick,
                &qi(&name),
                Some(&ddl),
                rows.iter().map(Self::sql_row),
            )?;
            common::database_dump(Dialect::Backtick, &[table_sql], &[]).into_bytes()
        } else {
            let maps: Vec<_> = rows.iter().map(Self::row_to_map).collect();
            common::export_rows_bytes(format, table, &headers, &maps)?
        };

        let mut path = dest_dir.to_path_buf();
        path.push(format!(
            "{}-{}.{}",
            safe_table,
            ts,
            match format {
                "csv" => "csv",
                "json" => "json",
                "sql" => "sql",
                "xlsx" => "xlsx",
                _ => "txt",
            }
        ));
        std::fs::write(&path, &bytes)
            .map_err(|e| AppError::storage_at(&path, format!("Failed writing export: {}", e)))?;

        Ok(ExportResult {
            file_path: path.to_string_lossy().to_string(),
            row_count: rows.len() as u64,
            byte_size: bytes.len() as u64,
            format: format.to_string(),
        })
    }

    async fn import_csv(&self, table: &str, file_path: &str) -> AppResult<u64> {
        let path = std::path::PathBuf::from(file_path);
        let (headers, mut rdr) = tokio::task::spawn_blocking(move || {
            use std::io::Seek;
            let mut input = std::fs::File::open(&path)
                .map_err(|e| AppError::storage_at(&path, format!("Cannot open CSV: {e}")))?;
            // Reuse the validated bytes even if the user edits the source
            // before the import finishes. The temporary file bounds memory.
            let mut snapshot = tempfile::tempfile()?;
            std::io::copy(&mut input, &mut snapshot)?;
            snapshot.rewind()?;
            let mut rdr = csv::Reader::from_reader(snapshot);
            let headers: Vec<String> = rdr
                .headers()?
                .iter()
                .map(|h| h.trim().to_string())
                .collect();
            let first_row = rdr.position().clone();
            let mut record = csv::StringRecord::new();
            while rdr
                .read_record(&mut record)
                .db_with(|e| format!("CSV parse error: {e}"))?
            {}
            rdr.seek(first_row)?;
            Ok::<_, AppError>((headers, rdr))
        })
        .await
        .map_err(|e| AppError::internal(format!("CSV validation task failed: {e}")))??;

        // `schema.table` means that schema when it exists; otherwise the dot
        // is part of the name.
        let (mut schema, mut name) = self.resolve_table(table).await?;
        let schema_exists: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?)",
        )
        .bind(&schema)
        .fetch_one(&self.pool)
        .await?;
        if schema_exists == 0 {
            (schema, name) = (self.database.clone(), table.to_string());
        }
        let table_sql = format!("{}.{}", qi(&schema), qi(&name));
        // Without IF NOT EXISTS, losing a race to another session fails here
        // and the cleanup below can never drop a table it did not create.
        let create_sql = common::import_table_ddl(Dialect::Backtick, &table_sql, &headers)?
            .replacen("IF NOT EXISTS ", "", 1);
        let existed: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?)",
        )
        .bind(&schema)
        .bind(&name)
        .fetch_one(&self.pool)
        .await
        .db_with(|e| format!("Failed checking table existence: {}", e))?;
        let created_table = existed == 0;
        if created_table {
            sqlx::query(&create_sql)
                .execute(&self.pool)
                .await
                .db_with(|e| format!("Failed creating table: {}", e))?;
        }

        let insert_sql = common::import_insert_sql(
            Dialect::Backtick,
            ParamStyle::Question,
            &table_sql,
            &headers,
        );

        let import_result: AppResult<u64> = async {
            let mut tx = self
                .pool
                .begin()
                .await
                .db_with(|e| format!("Transaction begin failed: {}", e))?;

            let mut count: u64 = 0;
            for record in rdr.records() {
                let rec = record.db_with(|e| format!("CSV read error: {e}"))?;
                let mut q = sqlx::query(&insert_sql);
                for i in 0..headers.len() {
                    let v = rec.get(i).unwrap_or("");
                    if v.is_empty() {
                        q = q.bind(None::<String>);
                    } else {
                        q = q.bind(v.to_string());
                    }
                }
                q.execute(&mut *tx)
                    .await
                    .db_with(|e| format!("Import failed at row {}: {}", count + 1, e))?;
                count += 1;
            }

            tx.commit()
                .await
                .db_with(|e| format!("Transaction commit failed: {}", e))?;
            Ok(count)
        }
        .await;

        if import_result.is_err() && created_table {
            let _ = sqlx::query(&format!("DROP TABLE IF EXISTS {}", table_sql))
                .execute(&self.pool)
                .await;
        }
        import_result
    }

    async fn restore_sql(
        &self,
        file_path: &str,
        progress: Option<common::sqldump::RestoreProgressFn>,
    ) -> AppResult<RestoreReport> {
        let started = Instant::now();
        let mut reader = common::sqldump::StatementReader::open(
            std::path::Path::new(file_path),
            common::sqldump::DumpDialect::Mysql,
        )?;
        let mut conn = self.pool.acquire().await.map_err(AppError::from)?;
        conn.close_on_drop();
        let mut report = RestoreReport::new(file_path, reader.compressed());
        let run = common::sqldump::execute_mysql_dump(
            &mut reader,
            &mut conn,
            &mut report,
            &common::sqldump::ExecOpts {
                skip_use: true,
                progress,
                ..Default::default()
            },
        )
        .await;
        let closed = conn.close().await;
        run?;
        closed?;
        report.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(report)
    }

    async fn backup_database(&self, dest_dir: &std::path::Path) -> AppResult<String> {
        // MySQL has no in-SQL file backup: produce a logical .sql dump.
        let ts = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        let base = format!("{}-{}-{}", self.database, self.host, self.port)
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect::<String>();

        let content = backup::dump(self).await?;
        let mut path = dest_dir.to_path_buf();
        path.push(format!("{}-{}.sql", base, ts));
        std::fs::write(&path, content).db_with(|e| format!("Backup dump failed: {}", e))?;
        Ok(path.to_string_lossy().to_string())
    }

    async fn server_version(&self) -> AppResult<String> {
        let row = sqlx::query("SELECT VERSION() AS v;")
            .fetch_one(&self.pool)
            .await
            .map_err(AppError::from)?;
        let v: String = row.try_get("v").unwrap_or_default();
        Ok(format!("MySQL {}", v))
    }

    async fn get_database_stats(&self) -> AppResult<DatabaseStats> {
        let row = sqlx::query(
            "SELECT
                COUNT(CASE WHEN TABLE_TYPE = 'BASE TABLE' THEN 1 END) AS tables,
                COUNT(CASE WHEN TABLE_TYPE = 'VIEW' THEN 1 END) AS views,
                CAST(COALESCE(SUM(TABLE_ROWS), 0) AS UNSIGNED) AS rows_est,
                CAST(COALESCE(SUM(DATA_LENGTH + INDEX_LENGTH), 0) AS UNSIGNED) AS bytes
             FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE();",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(AppError::from)?;

        let idx: i64 = sqlx::query(
            "SELECT COUNT(*) FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = DATABASE();",
        )
        .fetch_one(&self.pool)
        .await
        .and_then(|r| r.try_get(0))
        .unwrap_or(0);
        let trg: i64 = sqlx::query(
            "SELECT COUNT(*) FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE();",
        )
        .fetch_one(&self.pool)
        .await
        .and_then(|r| r.try_get(0))
        .unwrap_or(0);

        let engine: String = sqlx::query("SELECT @@default_storage_engine AS v;")
            .fetch_one(&self.pool)
            .await
            .and_then(|r| r.try_get("v"))
            .unwrap_or_default();
        let charset: String = sqlx::query("SELECT @@character_set_database AS v;")
            .fetch_one(&self.pool)
            .await
            .and_then(|r| r.try_get("v"))
            .unwrap_or_default();
        let page_size: i64 = sqlx::query("SELECT @@innodb_page_size AS v;")
            .fetch_one(&self.pool)
            .await
            .and_then(|r| r.try_get("v"))
            .unwrap_or(16384);

        let bytes: u64 = row.try_get("bytes").unwrap_or(0);
        let version = self
            .server_version()
            .await
            .unwrap_or_else(|_| "MySQL".into());

        Ok(DatabaseStats {
            driver_name: "MySQL".to_string(),
            version,
            file_path: Some(format!("{}:{}/{}", self.host, self.port, self.database)),
            file_size_bytes: bytes,
            page_count: if page_size > 0 {
                bytes / page_size as u64
            } else {
                0
            },
            page_size: page_size.max(0) as u64,
            freelist_pages: 0,
            journal_mode: engine,
            encoding: charset,
            table_count: row.try_get::<i64, _>("tables").unwrap_or(0).max(0) as u64,
            view_count: row.try_get::<i64, _>("views").unwrap_or(0).max(0) as u64,
            index_count: idx.max(0) as u64,
            trigger_count: trg.max(0) as u64,
            total_rows: row.try_get("rows_est").unwrap_or(0),
        })
    }

    /// MySQL supports `ALTER TABLE ... ADD CONSTRAINT ... FOREIGN KEY` natively.
    async fn add_foreign_key(&self, spec: &ForeignKeySpec) -> AppResult<String> {
        let sql = common::add_fk_sql(Dialect::Backtick, spec);
        sqlx::query(&sql)
            .execute(&self.pool)
            .await
            .ctx_db("ADD FOREIGN KEY failed")?;
        Ok(format!("Executed: {}", sql))
    }

    async fn close(&self) {
        self.pool.close().await;
    }
}

#[cfg(test)]
mod tests;
