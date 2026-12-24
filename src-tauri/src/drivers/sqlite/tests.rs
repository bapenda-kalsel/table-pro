use super::*;
use crate::models::{RowUpdatePayload, StagedCommitPayload};
use serde_json::json;
use sqlx::Executor;

/// Driver bound to a shared-cache in-memory DB, seeded with two tables.
async fn seeded() -> SqliteDriver {
    let d = SqliteDriver::new(":memory:").await.unwrap();
    d.pool
        .execute(
            "CREATE TABLE users (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL,
                email TEXT UNIQUE,
                balance REAL,
                is_active INTEGER DEFAULT 1
            );",
        )
        .await
        .unwrap();
    d.pool
        .execute(
            "INSERT INTO users (name, email, balance, is_active) VALUES
             ('Alice', 'alice@x.com', 10.5, 1),
             ('Bob', 'bob@x.com', 20.0, 0),
             ('Carol', 'carol@x.com', NULL, 1);",
        )
        .await
        .unwrap();
    d.pool
        .execute("CREATE INDEX idx_users_email ON users(email);")
        .await
        .unwrap();
    d.pool
        .execute(
            "CREATE TABLE projects (
                id INTEGER PRIMARY KEY,
                user_id INTEGER REFERENCES users(id)
            );",
        )
        .await
        .unwrap();
    d.pool
        .execute("CREATE TRIGGER trg_users AFTER INSERT ON users BEGIN SELECT 1; END;")
        .await
        .unwrap();
    d
}

fn seed_table() -> StagedCommitPayload {
    StagedCommitPayload {
        connection_id: "test".to_string(),
        table_name: "users".to_string(),
        primary_keys: vec!["id".to_string()],
        inserts: vec![json!({"name": "Dave", "email": "dave@x.com", "balance": 5.0})],
        updates: vec![RowUpdatePayload {
            primary_key_values: json!({"id": 1}),
            updated_fields: json!({"name": "Alice2"}),
        }],
        deletes: vec![json!({"id": 3})],
    }
}

#[tokio::test]
async fn ping_returns_latency() {
    let d = seeded().await;
    assert!(d.ping().await.unwrap() >= 0.0);
}

#[tokio::test]
async fn list_tables_shows_tables_and_counts() {
    let d = seeded().await;
    let tables = d.list_tables().await.unwrap();
    let names: Vec<&str> = tables.iter().map(|t| t.name.as_str()).collect();
    assert!(names.contains(&"users"));
    assert!(names.contains(&"projects"));
    let users = tables.iter().find(|t| t.name == "users").unwrap();
    assert_eq!(users.row_count_estimate, Some(3));
    assert_eq!(users.table_type, "table");
}

#[tokio::test]
async fn schema_reports_pk_nullable_defaults() {
    let d = seeded().await;
    let cols = d.get_table_schema("users").await.unwrap();
    assert_eq!(cols.len(), 5);
    let id = &cols[0];
    assert_eq!(id.name, "id");
    assert!(id.is_primary_key);
    let is_active = cols.iter().find(|c| c.name == "is_active").unwrap();
    assert_eq!(is_active.default_value.as_deref(), Some("1"));
    let balance = cols.iter().find(|c| c.name == "balance").unwrap();
    assert!(balance.is_nullable);
}

#[tokio::test]
async fn full_schema_includes_indexes_fks_triggers() {
    let d = seeded().await;
    let s = d.get_full_schema("users").await.unwrap();
    assert!(s
        .indexes
        .iter()
        .any(|i| i.name == "idx_users_email" && i.columns == vec!["email"]));
    assert!(s.triggers.iter().any(|t| t.name == "trg_users"));
    assert!(s.ddl.unwrap().contains("CREATE TABLE"));

    let p = d.get_full_schema("projects").await.unwrap();
    assert_eq!(p.foreign_keys.len(), 1);
    assert_eq!(p.foreign_keys[0].from_column, "user_id");
    assert_eq!(p.foreign_keys[0].referenced_table, "users");
}

#[tokio::test]
async fn table_data_pagination_filter_sort() {
    let d = seeded().await;
    // page size 2 -> first page
    let p1 = d
        .get_table_data("users", 2, 0, None, None, None)
        .await
        .unwrap();
    assert_eq!(p1.rows.len(), 2);
    assert_eq!(p1.total_rows, 3);
    // second page
    let p2 = d
        .get_table_data("users", 2, 2, None, None, None)
        .await
        .unwrap();
    assert_eq!(p2.rows.len(), 1);
    // filter
    let f = d
        .get_table_data("users", 100, 0, Some("is_active = 1"), None, None)
        .await
        .unwrap();
    assert_eq!(f.rows.len(), 2);
    assert_eq!(f.total_rows, 2);
    // sort desc by balance
    let s = d
        .get_table_data("users", 100, 0, None, Some("balance"), Some("DESC"))
        .await
        .unwrap();
    assert_eq!(s.rows[0][1], json!("Bob"));
}

#[tokio::test]
async fn sort_dir_injection_is_sanitized() {
    let d = seeded().await;
    // A malicious sort_dir collapses to ASC instead of executing.
    let res = d
        .get_table_data(
            "users",
            10,
            0,
            None,
            Some("name"),
            Some("DESC; DROP TABLE users"),
        )
        .await
        .unwrap();
    assert_eq!(res.rows.len(), 3);
    // table still exists
    assert!(d
        .get_table_data("users", 1, 0, None, None, None)
        .await
        .is_ok());
}

#[tokio::test]
async fn empty_table_still_returns_headers() {
    let d = seeded().await;
    d.pool
        .execute("CREATE TABLE empty_t (a INTEGER, b TEXT);")
        .await
        .unwrap();
    let res = d
        .get_table_data("empty_t", 10, 0, None, None, None)
        .await
        .unwrap();
    assert_eq!(res.rows.len(), 0);
    assert_eq!(res.columns, vec!["a", "b"]);
}

#[tokio::test]
async fn execute_query_handles_select_and_writes() {
    let d = seeded().await;
    let sel = d
        .execute_query("SELECT name FROM users WHERE id = 1")
        .await
        .unwrap();
    assert_eq!(sel.rows[0][0], json!("Alice"));

    let ins = d
        .execute_query("INSERT INTO users (name, email) VALUES ('Zed', 'zed@x.com')")
        .await
        .unwrap();
    assert_eq!(ins.affected_rows, 1);

    let err = d.execute_query("SELECT * FROM nope").await;
    assert!(err.is_err());
}

#[tokio::test]
async fn explain_detects_index_use_and_full_scans() {
    let d = seeded().await;
    // indexed column -> uses index
    let indexed = d
        .explain_query("SELECT * FROM users WHERE email = 'a@x.com'")
        .await
        .unwrap();
    assert!(indexed.uses_index);
    assert!(!indexed.has_full_scan);

    // non-indexed column -> full scan warning
    let scan = d
        .explain_query("SELECT * FROM users WHERE balance > 1")
        .await
        .unwrap();
    assert!(scan.has_full_scan);
    assert!(scan.warnings.iter().any(|w| w.contains("Full table scan")));
    assert!(!scan.steps.is_empty());
}

#[tokio::test]
async fn staged_changes_preview_and_commit() {
    let d = seeded().await;
    let payload = seed_table();

    let diff = d.preview_staged_changes(&payload).await.unwrap();
    assert_eq!(diff.insert_count, 1);
    assert_eq!(diff.update_count, 1);
    assert_eq!(diff.delete_count, 1);
    assert_eq!(diff.generated_sql.len(), 3);
    assert!(diff.generated_sql[0].starts_with("INSERT INTO \"users\""));
    assert!(diff.generated_sql[1].starts_with("UPDATE \"users\""));
    assert!(diff.generated_sql[2].starts_with("DELETE FROM \"users\""));
    // literal escaping check
    assert!(diff.generated_sql[0].contains("'Dave'"));

    let res = d.commit_staged_changes(payload).await.unwrap();
    assert_eq!(res.affected_rows, 3);

    // verify data actually changed
    let data = d
        .get_table_data("users", 100, 0, None, Some("id"), Some("ASC"))
        .await
        .unwrap();
    assert_eq!(data.rows.len(), 3); // 3 - 1 deleted + 1 inserted
    assert_eq!(data.rows[0][1], json!("Alice2")); // updated
    assert_eq!(data.rows[2][1], json!("Dave")); // inserted
}

#[tokio::test]
async fn staged_insert_skips_empty_strings_for_defaults() {
    let d = seeded().await;
    let mut payload = seed_table();
    payload.updates.clear();
    payload.deletes.clear();
    // empty strings should be dropped so AUTOINCREMENT/DEFAULT apply
    payload.inserts = vec![json!({"id": "", "name": "Eve", "email": "eve@x.com"})];
    let diff = d.preview_staged_changes(&payload).await.unwrap();
    assert!(!diff.generated_sql[0].contains("\"id\""));
    d.commit_staged_changes(payload).await.unwrap();
    let data = d
        .get_table_data("users", 100, 0, Some("name = 'Eve'"), None, None)
        .await
        .unwrap();
    assert_eq!(data.rows.len(), 1);
}

#[tokio::test]
async fn ddl_and_version() {
    let d = seeded().await;
    let ddl = d.get_table_ddl("users").await.unwrap();
    assert!(ddl.contains("CREATE TABLE users"));
    assert!(d.server_version().await.unwrap().starts_with("SQLite"));
}

#[tokio::test]
async fn maintenance_actions() {
    let d = seeded().await;
    assert!(d
        .run_maintenance("vacuum", None)
        .await
        .unwrap()
        .contains("VACUUM"));
    assert!(d
        .run_maintenance("integrity_check", None)
        .await
        .unwrap()
        .contains("ok"));
    assert!(d.run_maintenance("analyze", None).await.is_ok());
    assert!(d.run_maintenance("reindex", None).await.is_ok());
    assert!(d.run_maintenance("bogus", None).await.is_err());
}

#[tokio::test]
async fn global_text_search() {
    let d = seeded().await;
    let res = d.search_text_in_database("alice@x.com").await.unwrap();
    assert!(res
        .iter()
        .any(|r| r.table_name == "users" && r.column_name == "email"));

    let none = d.search_text_in_database("zzz-no-match").await.unwrap();
    assert!(none.is_empty());
}

#[tokio::test]
async fn export_csv_json_sql_xlsx() {
    let d = seeded().await;
    let dir = tempfile::tempdir().unwrap();

    // CSV
    let csv_res = d
        .export_table("users", "csv", None, dir.path())
        .await
        .unwrap();
    let csv_text = std::fs::read_to_string(&csv_res.file_path).unwrap();
    assert!(csv_text.lines().next().unwrap().contains("name"));
    assert_eq!(csv_res.row_count, 3);

    // JSON
    let json_res = d
        .export_table("users", "json", None, dir.path())
        .await
        .unwrap();
    let parsed: Vec<serde_json::Value> =
        serde_json::from_str(&std::fs::read_to_string(&json_res.file_path).unwrap()).unwrap();
    assert_eq!(parsed.len(), 3);
    assert_eq!(parsed[0]["name"], json!("Alice"));

    // SQL dump: DDL + INSERTs
    let sql_res = d
        .export_table("users", "sql", None, dir.path())
        .await
        .unwrap();
    let dump = std::fs::read_to_string(&sql_res.file_path).unwrap();
    assert!(dump.contains("CREATE TABLE users"));
    assert_eq!(dump.matches("INSERT INTO \"users\"").count(), 3);

    // XLSX: valid ZIP magic bytes "PK"
    let xlsx_res = d
        .export_table("users", "xlsx", None, dir.path())
        .await
        .unwrap();
    let bytes = std::fs::read(&xlsx_res.file_path).unwrap();
    assert_eq!(&bytes[0..2], &[0x50, 0x4B]);
    assert_eq!(xlsx_res.row_count, 3);

    // filter respected: only 1 row exported
    let filtered = d
        .export_table("users", "csv", Some("id = 1"), dir.path())
        .await
        .unwrap();
    let text = std::fs::read_to_string(&filtered.file_path).unwrap();
    assert_eq!(filtered.row_count, 1);
    assert_eq!(text.lines().count(), 2); // header + 1 row

    // unsupported format errors
    assert!(d
        .export_table("users", "xml", None, dir.path())
        .await
        .is_err());
}

#[tokio::test]
async fn import_csv_creates_table_and_rows() {
    let d = seeded().await;
    let dir = tempfile::tempdir().unwrap();
    let csv_path = dir.path().join("import.csv");
    std::fs::write(&csv_path, "id,name\n1,Widget\n2,Gadget\n").unwrap();

    let count = d
        .import_csv("gadgets", csv_path.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(count, 2);

    let data = d
        .get_table_data("gadgets", 10, 0, None, None, None)
        .await
        .unwrap();
    assert_eq!(data.rows.len(), 2);
    assert_eq!(data.columns, vec!["id", "name"]);

    // import into existing table appends
    let csv2 = dir.path().join("import2.csv");
    std::fs::write(&csv2, "name,email,balance,is_active\nNew,new@x.com,9.9,1\n").unwrap();
    let n2 = d.import_csv("users", csv2.to_str().unwrap()).await.unwrap();
    assert_eq!(n2, 1);

    // bad header rejected
    let bad = dir.path().join("bad.csv");
    std::fs::write(&bad, "bad header!,x\n1,2\n").unwrap();
    assert!(d.import_csv("x", bad.to_str().unwrap()).await.is_err());
}

#[tokio::test]
async fn backup_produces_file() {
    // File-backed DB (the real-world case for backups).
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("source.db");
    let d = SqliteDriver::new(db_path.to_str().unwrap()).await.unwrap();
    d.pool
        .execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT);")
        .await
        .unwrap();
    d.pool
        .execute("INSERT INTO t (v) VALUES ('x'), ('y');")
        .await
        .unwrap();

    let out_dir = dir.path().join("backups");
    std::fs::create_dir_all(&out_dir).unwrap();
    let path = d.backup_database(&out_dir).await.unwrap();
    if !std::path::Path::new(&path).exists() {
        let listing: Vec<_> = std::fs::read_dir(&out_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        panic!("backup file {} missing; dir contains {:?}", path, listing);
    }
    // SQLite file magic: "SQLite format 3\0"
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(&bytes[0..6], b"SQLite");
}

#[tokio::test]
async fn database_stats_reported() {
    let d = seeded().await;
    let s = d.get_database_stats().await.unwrap();
    assert_eq!(s.driver_name, "SQLite");
    assert!(s.version.starts_with("SQLite"));
    assert_eq!(s.table_count, 2); // users + projects (sqlite_sequence filtered out)
    assert_eq!(s.view_count, 0);
    assert!(s.index_count >= 1); // idx_users_email (+ sqlite_autoindex for UNIQUE)
    assert_eq!(s.trigger_count, 1);
    assert_eq!(s.total_rows, 3);
    assert!(s.page_count > 0);
    assert!(s.page_size > 0);
    assert!(s.file_size_bytes > 0);
    assert!(s.file_path.is_none()); // :memory:
    assert!(!s.journal_mode.is_empty());
}

#[tokio::test]
async fn backup_memory_db_falls_back_to_sql_dump() {
    // Shared-cache :memory: pools can't VACUUM INTO, so we get a logical
    // .sql dump instead — still a complete, restorable backup.
    let d = seeded().await;
    let dir = tempfile::tempdir().unwrap();
    let path = d.backup_database(dir.path()).await.unwrap();
    assert!(std::path::Path::new(&path).exists(), "{}", path);
    assert!(path.ends_with(".sql"));
    let dump = std::fs::read_to_string(&path).unwrap();
    assert!(dump.contains("CREATE TABLE users"));
    assert!(dump.contains("INSERT INTO \"users\""));
    assert!(dump.contains("CREATE TRIGGER"));
    assert!(dump.contains("CREATE INDEX"));
}

#[test]
fn retarget_and_inject_constraint() {
    let ddl =
        "CREATE TABLE \"orders\" (\n  \"id\" INTEGER PRIMARY KEY,\n  \"total\" REAL DEFAULT (0)\n)";
    let retargeted = retarget_create_table(ddl, "orders__new").unwrap();
    assert!(retargeted.starts_with("CREATE TABLE \"orders__new\"("));

    // inject after DEFAULT (0) — nested parens must not confuse the matcher
    let out = inject_constraint(
        &retargeted,
        "CONSTRAINT \"fk_o\" FOREIGN KEY (\"u\") REFERENCES \"users\"(\"id\")",
    )
    .unwrap();
    assert!(out.contains("DEFAULT (0),\n  CONSTRAINT \"fk_o\" FOREIGN KEY"));
    assert!(out.trim_end().ends_with(')'));
}

#[tokio::test]
async fn add_foreign_key_rebuilds_table() {
    let d = seeded().await;

    // projects already has user_id -> users(id) inline; create a fresh
    // table WITHOUT one, then add the FK via the visual-relation path.
    d.pool
        .execute("CREATE TABLE tasks (id INTEGER PRIMARY KEY, user_id INTEGER);")
        .await
        .unwrap();
    d.pool
        .execute("INSERT INTO tasks (user_id) VALUES (1);")
        .await
        .unwrap();
    d.pool
        .execute("CREATE INDEX idx_tasks_user ON tasks(user_id);")
        .await
        .unwrap();

    let msg = d
        .add_foreign_key(&crate::models::ForeignKeySpec {
            constraint_name: "fk_tasks_user".into(),
            table: "tasks".into(),
            column: "user_id".into(),
            ref_table: "users".into(),
            ref_column: "id".into(),
            on_delete: "CASCADE".into(),
            on_update: "NO ACTION".into(),
        })
        .await
        .unwrap();
    assert!(msg.contains("tasks"));

    // FK is now visible in the schema
    let full = d.get_full_schema("tasks").await.unwrap();
    assert_eq!(full.foreign_keys.len(), 1);
    assert_eq!(full.foreign_keys[0].referenced_table, "users");
    assert_eq!(full.foreign_keys[0].from_column, "user_id");
    assert_eq!(full.foreign_keys[0].on_delete, "CASCADE");

    // data survived the rebuild
    let data = d
        .get_table_data("tasks", 10, 0, None, None, None)
        .await
        .unwrap();
    assert_eq!(data.rows.len(), 1);

    // the index was restored
    assert!(full.indexes.iter().any(|i| i.name == "idx_tasks_user"));
}

#[tokio::test]
async fn add_foreign_key_rejects_orphan_rows() {
    let d = seeded().await;
    d.pool
        .execute("CREATE TABLE orphan_tasks (id INTEGER PRIMARY KEY, user_id INTEGER);")
        .await
        .unwrap();
    // 999 references a non-existent users.id
    d.pool
        .execute("INSERT INTO orphan_tasks (user_id) VALUES (999);")
        .await
        .unwrap();

    let err = d
        .add_foreign_key(&crate::models::ForeignKeySpec {
            constraint_name: "fk_ot".into(),
            table: "orphan_tasks".into(),
            column: "user_id".into(),
            ref_table: "users".into(),
            ref_column: "id".into(),
            on_delete: "NO ACTION".into(),
            on_update: "NO ACTION".into(),
        })
        .await;
    assert!(err.is_err());
    assert!(err.err().unwrap().message().contains("violate"));

    // rollback kept the table and its row intact
    let data = d
        .get_table_data("orphan_tasks", 10, 0, None, None, None)
        .await
        .unwrap();
    assert_eq!(data.rows.len(), 1);
    let full = d.get_full_schema("orphan_tasks").await.unwrap();
    assert!(full.foreign_keys.is_empty());
}

#[tokio::test]
async fn restore_sql_executes_dump_and_collects_errors() {
    let d = seeded().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("restore.sql");
    std::fs::write(
        &path,
        "-- Adminer dump\n\
         CREATE TABLE restored (id INTEGER PRIMARY KEY, name TEXT);\n\
         INSERT INTO restored (name) VALUES ('a;b'), ('x');\n\
         THIS IS NOT SQL;\n\
         INSERT INTO restored (name) VALUES ('after-error');\n",
    )
    .unwrap();

    let report = d.restore_sql(path.to_str().unwrap(), None).await.unwrap();
    assert!(!report.compressed);
    assert_eq!(report.statements_total, 4);
    assert_eq!(report.statements_ok, 3);
    assert_eq!(report.statements_failed, 1);
    assert_eq!(report.errors.len(), 1);
    assert_eq!(report.errors[0].index, 3);

    // good statements before and after the failure both landed
    let data = d
        .get_table_data("restored", 10, 0, None, None, None)
        .await
        .unwrap();
    assert_eq!(data.rows.len(), 3);
}

#[tokio::test]
async fn restore_sql_reads_gzip_dump() {
    let d = seeded().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("restore.sql.gz");
    {
        use std::io::Write;
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(b"CREATE TABLE gz (v TEXT); INSERT INTO gz VALUES ('ok');")
            .unwrap();
        std::fs::write(&path, enc.finish().unwrap()).unwrap();
    }

    let report = d.restore_sql(path.to_str().unwrap(), None).await.unwrap();
    assert!(report.compressed);
    assert_eq!(report.statements_ok, 2);
    assert_eq!(report.statements_failed, 0);
    let data = d
        .get_table_data("gz", 10, 0, None, None, None)
        .await
        .unwrap();
    assert_eq!(data.rows.len(), 1);
}

#[tokio::test]
async fn restore_sql_skips_use_statements() {
    // execute_dump is shared across drivers; the `USE` filter is exercised
    // here with skip_use=true (the MySQL path).
    let d = seeded().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dump.sql");
    std::fs::write(&path, "USE other_db; CREATE TABLE kept (v TEXT);").unwrap();

    let mut reader = sqldump::StatementReader::open(&path, sqldump::DumpDialect::Mysql).unwrap();
    let mut conn = d.pool.acquire().await.unwrap();
    let mut report = crate::models::RestoreReport::new("dump.sql", false);
    sqldump::execute_dump(
        &mut reader,
        &mut conn,
        &mut report,
        &sqldump::ExecOpts {
            skip_use: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(report.statements_total, 2);
    assert_eq!(report.statements_skipped, 1);
    assert_eq!(report.statements_ok, 1);
    let tables = d.list_tables().await.unwrap();
    assert!(tables.iter().any(|t| t.name == "kept"));
}

#[tokio::test]
async fn restore_sql_rolls_back_and_restores_pragmas_after_read_error() {
    let d = seeded().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("restore.sql");
    std::fs::write(
        &path,
        b"BEGIN; INSERT INTO users (name) VALUES ('uncommitted'); SELECT '\xff';",
    )
    .unwrap();

    let error = d
        .restore_sql(path.to_str().unwrap(), None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("UTF-8"));
    let fk: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
        .fetch_one(&d.pool)
        .await
        .unwrap();
    let sync: i64 = sqlx::query_scalar("PRAGMA synchronous")
        .fetch_one(&d.pool)
        .await
        .unwrap();
    assert_eq!((fk, sync), (1, 2));
    assert!(sqlx::query("INSERT INTO projects (user_id) VALUES (999)")
        .execute(&d.pool)
        .await
        .is_err());
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
        .fetch_one(&d.pool)
        .await
        .unwrap();
    assert_eq!(count, 3);
}

#[tokio::test]
async fn sqlite_logical_backup_and_filtered_export_round_trip() {
    let d = seeded().await;
    let binary = vec![0xab; 300];
    let text = "雪 O'Reilly \\n
\0end";
    let id = 9_007_199_254_740_993i64;
    sqlx::query("CREATE TABLE typed (id INTEGER PRIMARY KEY, b BLOB, v TEXT, dt TEXT, j TEXT, missing REAL)")
        .execute(&d.pool).await.unwrap();
    sqlx::query("INSERT INTO typed VALUES (?, ?, ?, '2024-02-29', '{\"a\":true}', NULL), (1, NULL, NULL, NULL, NULL, NULL)")
        .bind(id).bind(&binary).bind(text).execute(&d.pool).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let backup = d.backup_database(dir.path()).await.unwrap();
    let export = d
        .export_table("typed", "sql", Some("id > 1"), dir.path())
        .await
        .unwrap();
    assert_eq!(export.row_count, 1);

    for (path, expected_rows) in [(backup, 2), (export.file_path, 1)] {
        let target = SqliteDriver::new(":memory:").await.unwrap();
        let report = target.restore_sql(&path, None).await.unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let restored: (i64, Vec<u8>, String, String, String, Option<f64>) =
            sqlx::query_as("SELECT * FROM typed WHERE id > 1")
                .fetch_one(&target.pool)
                .await
                .unwrap();
        assert_eq!(
            restored,
            (
                id,
                binary.clone(),
                text.to_string(),
                "2024-02-29".to_string(),
                "{\"a\":true}".to_string(),
                None
            )
        );
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM typed")
            .fetch_one(&target.pool)
            .await
            .unwrap();
        assert_eq!(count, expected_rows);
        if expected_rows == 2 {
            assert_eq!(
                target
                    .get_full_schema("users")
                    .await
                    .unwrap()
                    .triggers
                    .len(),
                1
            );
        }
    }
}

#[tokio::test]
async fn csv_parse_failure_rolls_back_created_table() {
    let d = seeded().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broken.csv");
    std::fs::write(&path, "a,b\none,two\nthree").unwrap();

    let error = d
        .import_csv("csv_failed", path.to_str().unwrap())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("CSV parse error"));
    let tables = d.list_tables().await.unwrap();
    assert!(!tables.iter().any(|t| t.name == "csv_failed"));
}

#[tokio::test]
async fn staged_commit_rolls_back_when_a_target_row_disappears() {
    let d = seeded().await;
    let mut payload = seed_table();
    payload.deletes = vec![json!({"id": 999})];

    let error = d.commit_staged_changes(payload).await.unwrap_err();
    assert!(error.to_string().contains("Expected one affected row"));
    let names: Vec<String> = sqlx::query_scalar("SELECT name FROM users ORDER BY id")
        .fetch_all(&d.pool)
        .await
        .unwrap();
    assert_eq!(names, ["Alice", "Bob", "Carol"]);
}

#[tokio::test]
async fn global_search_matches_literal_wildcards() {
    let d = seeded().await;
    d.pool
        .execute("INSERT INTO users (name) VALUES ('a!%_b'), ('a!otherb')")
        .await
        .unwrap();
    let hits = d.search_text_in_database("!%_").await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].match_count, 1);
    assert_eq!(hits[0].sample_rows[0]["name"], "a!%_b");
}

#[tokio::test]
async fn sqlite_logical_backup_preserves_generated_columns_and_autoincrement_state() {
    let source = SqliteDriver::new(":memory:").await.unwrap();
    let target = SqliteDriver::new(":memory:").await.unwrap();
    source.pool.execute(
        "CREATE TABLE parent (
            id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT UNIQUE NOT NULL,
            state TEXT DEFAULT 'calm' CHECK (state IN ('calm','busy')),
            name_len INTEGER GENERATED ALWAYS AS (length(name)) STORED
         );
         CREATE TABLE child (
            parent_id INTEGER REFERENCES parent(id), label TEXT, PRIMARY KEY (parent_id,label)
         ) WITHOUT ROWID;
         CREATE INDEX child_partial ON child (label) WHERE label <> '';
         CREATE VIEW z_parent AS SELECT id, name FROM parent;
         CREATE VIEW a_child AS SELECT z.name, c.label FROM z_parent z JOIN child c ON c.parent_id = z.id;
         CREATE TRIGGER child_label AFTER INSERT ON child BEGIN
           UPDATE child SET label = upper(NEW.label)
           WHERE parent_id = NEW.parent_id AND label = NEW.label;
         END;
         INSERT INTO parent(name) VALUES ('first'), ('deleted');
         INSERT INTO child VALUES (1,'one');
         DELETE FROM parent WHERE id = 2;",
    ).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = source.backup_database(dir.path()).await.unwrap();
    let report = target.restore_sql(&path, None).await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let data: Vec<(String, String)> = sqlx::query_as("SELECT name, label FROM a_child")
        .fetch_all(&target.pool)
        .await
        .unwrap();
    assert_eq!(data, [("first".into(), "ONE".into())]);
    let computed: (String, i64) = sqlx::query_as("SELECT state, name_len FROM parent")
        .fetch_one(&target.pool)
        .await
        .unwrap();
    assert_eq!(computed, ("calm".into(), 5));
    let next = target
        .pool
        .execute("INSERT INTO parent(name) VALUES ('next')")
        .await
        .unwrap();
    assert_eq!(next.last_insert_rowid(), 3);
    target
        .pool
        .execute("INSERT INTO child VALUES (3, 'two')")
        .await
        .unwrap();
    let label: String = sqlx::query_scalar("SELECT label FROM child WHERE parent_id = 3")
        .fetch_one(&target.pool)
        .await
        .unwrap();
    assert_eq!(label, "TWO");
    assert!(target
        .pool
        .execute("INSERT INTO child VALUES (999,'orphan')")
        .await
        .is_err());
    assert!(target
        .pool
        .execute("INSERT INTO parent(name) VALUES ('first')")
        .await
        .is_err());
    let ddl = target.get_table_ddl("child").await.unwrap();
    assert!(ddl.contains("WITHOUT ROWID"));
    let index: String =
        sqlx::query_scalar("SELECT sql FROM sqlite_schema WHERE name = 'child_partial'")
            .fetch_one(&target.pool)
            .await
            .unwrap();
    assert!(index.contains("WHERE"));
}

#[tokio::test]
async fn sqlite_staged_batch_preserves_adjacent_integer_keys_beyond_javascript_range() {
    let d = SqliteDriver::new(":memory:").await.unwrap();
    let large = 9_007_199_254_740_993i64;
    let adjacent = large - 1;
    let setup = format!(
        "CREATE TABLE staged (tenant INTEGER, id INTEGER, label TEXT,
          counter INTEGER, day TEXT, PRIMARY KEY (tenant,id)) WITHOUT ROWID;
         INSERT INTO staged VALUES
          (1,{adjacent},'find-exact',NULL,'2024-01-01'),
          (1,{large},'find-exact',NULL,'2024-01-01'),
          (2,{large},'other',NULL,'2024-01-01'),
          (1,3,'delete',NULL,NULL);"
    );
    d.pool.execute(setup.as_str()).await.unwrap();
    let before = d
        .get_table_data("staged", 10, 0, Some("tenant = 1"), Some("id"), Some("ASC"))
        .await
        .unwrap();
    assert_eq!(before.rows[0][1], json!(3));
    assert_eq!(before.rows[1][1], json!(adjacent.to_string()));
    assert_eq!(before.rows[2][1], json!(large.to_string()));
    let search = d.search_text_in_database("find-exact").await.unwrap();
    assert!(search[0]
        .sample_rows
        .iter()
        .any(|row| row["id"] == json!(large.to_string())));
    let dir = tempfile::tempdir().unwrap();
    let export = d
        .export_table("staged", "json", Some("tenant = 1"), dir.path())
        .await
        .unwrap();
    let file: serde_json::Value =
        serde_json::from_slice(&std::fs::read(export.file_path).unwrap()).unwrap();
    assert!(file
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["id"].as_i64() == Some(large)));

    let payload = StagedCommitPayload {
        connection_id: "test".into(),
        table_name: "staged".into(),
        primary_keys: vec!["tenant".into(), "id".into()],
        inserts: vec![
            json!({"tenant": 1, "id": 1, "label": "first", "day": "2024-02-29"}),
            json!({"tenant": 1, "id": 2, "label": "second", "counter": i64::MIN.to_string()}),
        ],
        updates: vec![
            RowUpdatePayload {
                primary_key_values: json!({"tenant": 1, "id": large.to_string()}),
                updated_fields: json!({"label": "changed", "counter": i64::MIN.to_string(), "day": null}),
            },
            RowUpdatePayload {
                primary_key_values: json!({"tenant": 1, "id": adjacent.to_string()}),
                updated_fields: json!({"label": "adjacent"}),
            },
        ],
        deletes: vec![
            json!({"tenant": 2, "id": large.to_string()}),
            json!({"tenant": 1, "id": 3}),
        ],
    };
    assert_eq!(
        d.commit_staged_changes(payload)
            .await
            .unwrap()
            .affected_rows,
        6
    );
    let rows: Vec<(i64, String, Option<i64>, Option<String>)> =
        sqlx::query_as("SELECT id, label, counter, day FROM staged ORDER BY id")
            .fetch_all(&d.pool)
            .await
            .unwrap();
    assert_eq!(
        rows,
        [
            (1, "first".into(), None, Some("2024-02-29".into())),
            (2, "second".into(), Some(i64::MIN), None),
            (adjacent, "adjacent".into(), None, Some("2024-01-01".into())),
            (large, "changed".into(), Some(i64::MIN), None),
        ]
    );
}

#[tokio::test]
async fn sqlite_ui_never_shows_null_for_infinite_reals() {
    let d = SqliteDriver::new(":memory:").await.unwrap();
    d.pool
        .execute("CREATE TABLE infs (id INTEGER PRIMARY KEY, x REAL); INSERT INTO infs VALUES (1, 9e999), (2, -9e999), (3, NULL);")
        .await
        .unwrap();
    let ui = d
        .get_table_data("infs", 10, 0, None, Some("id"), Some("ASC"))
        .await
        .unwrap();
    assert_eq!(ui.rows[0][1], json!("Infinity"));
    assert_eq!(ui.rows[1][1], json!("-Infinity"));
    assert_eq!(ui.rows[2][1], serde_json::Value::Null);
}

#[tokio::test]
async fn sqlite_restore_isolates_session_state_for_file_and_memory_databases() {
    let dir = tempfile::tempdir().unwrap();
    let dump_path = dir.path().join("session.sql");
    let attached_path = dir.path().join("extra.db");
    std::fs::write(
        &dump_path,
        format!(
            "CREATE TEMP TABLE leaked_tmp (a INT);\n\
             ATTACH DATABASE '{}' AS extra;\n\
             PRAGMA ignore_check_constraints = ON;\n\
             PRAGMA query_only = ON;\n\
             SELECT 1;",
            attached_path.to_string_lossy().replace('\'', "''")
        ),
    )
    .unwrap();

    // 1. File-backed database closes the restore connection
    let file_db = dir.path().join("file.db");
    let file_driver = SqliteDriver::new(file_db.to_str().unwrap()).await.unwrap();
    file_driver
        .pool
        .execute("CREATE TABLE t (id INTEGER PRIMARY KEY, x INT CHECK (x > 0));")
        .await
        .unwrap();
    let report = file_driver
        .restore_sql(dump_path.to_str().unwrap(), None)
        .await
        .unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    for i in 0..6 {
        file_driver
            .pool
            .execute(format!("INSERT INTO t VALUES ({i}, 1)").as_str())
            .await
            .unwrap();
    }
    assert!(file_driver
        .pool
        .execute("INSERT INTO t VALUES (99, -1)")
        .await
        .is_err());

    // 2. In-memory database resets pragmas, detaches attached DBs, and drops temp objects
    let mem_driver = SqliteDriver::new(":memory:").await.unwrap();
    mem_driver
        .pool
        .execute("CREATE TABLE t (id INTEGER PRIMARY KEY, x INT CHECK (x > 0));")
        .await
        .unwrap();
    let report = mem_driver
        .restore_sql(dump_path.to_str().unwrap(), None)
        .await
        .unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    mem_driver
        .pool
        .execute("INSERT INTO t VALUES (1, 1)")
        .await
        .unwrap();
    assert!(mem_driver
        .pool
        .execute("INSERT INTO t VALUES (2, -1)")
        .await
        .is_err());
    let dbs: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_database_list")
        .fetch_all(&mem_driver.pool)
        .await
        .unwrap();
    assert!(!dbs.iter().any(|n| n == "extra"), "{dbs:?}");
    let temps: i64 =
        sqlx::query_scalar("SELECT count(*) FROM sqlite_temp_schema WHERE name = 'leaked_tmp'")
            .fetch_one(&mem_driver.pool)
            .await
            .unwrap();
    assert_eq!(temps, 0);
}

#[tokio::test]
async fn sqlite_logical_backup_handles_trailing_line_comment_in_view_ddl() {
    let source = SqliteDriver::new(":memory:").await.unwrap();
    source
        .pool
        .execute(
            "CREATE TABLE t (id INTEGER PRIMARY KEY);
             INSERT INTO t VALUES (1);
             CREATE VIEW v1 AS SELECT id FROM t -- trailing view comment\n;
             CREATE VIEW v2 AS SELECT id FROM v1;",
        )
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let backup = source.backup_database(dir.path()).await.unwrap();
    let target = SqliteDriver::new(":memory:").await.unwrap();
    let report = target.restore_sql(&backup, None).await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let val: i64 = sqlx::query_scalar("SELECT id FROM v2")
        .fetch_one(&target.pool)
        .await
        .unwrap();
    assert_eq!(val, 1);
}

#[tokio::test]
async fn sqlite_staged_commit_allows_raise_ignore_trigger_and_coerces_only_canonical_large_ints() {
    let d = SqliteDriver::new(":memory:").await.unwrap();
    let big = 9_007_199_254_740_993i64;
    d.pool
        .execute(
            format!(
                "CREATE TABLE guarded (id INTEGER PRIMARY KEY, locked INT, val TEXT);
                 INSERT INTO guarded VALUES (1, 1, 'keep');
                 CREATE TRIGGER tr_ignore BEFORE UPDATE ON guarded WHEN OLD.locked = 1 BEGIN SELECT RAISE(IGNORE); END;
                 CREATE TABLE untyped_pk (id PRIMARY KEY, v TEXT);
                 INSERT INTO untyped_pk VALUES ({big}, 'old');
                 CREATE TABLE leading_zero (id INTEGER PRIMARY KEY, code);
                 INSERT INTO leading_zero VALUES (1, '007');
                 CREATE TABLE strict_text (id INTEGER PRIMARY KEY, tag TEXT) STRICT;
                 INSERT INTO strict_text VALUES (1, 'initial');"
            )
            .as_str(),
        )
        .await
        .unwrap();

    // Finding 11: RAISE(IGNORE) succeeds when row exists; missing row fails
    let guarded_ok = StagedCommitPayload {
        connection_id: "c".into(),
        table_name: "guarded".into(),
        primary_keys: vec!["id".into()],
        inserts: vec![],
        updates: vec![RowUpdatePayload {
            primary_key_values: json!({"id": 1}),
            updated_fields: json!({"val": "changed"}),
        }],
        deletes: vec![],
    };
    d.commit_staged_changes(guarded_ok).await.unwrap();
    let guarded_missing = StagedCommitPayload {
        connection_id: "c".into(),
        table_name: "guarded".into(),
        primary_keys: vec!["id".into()],
        inserts: vec![],
        updates: vec![RowUpdatePayload {
            primary_key_values: json!({"id": 999}),
            updated_fields: json!({"val": "changed"}),
        }],
        deletes: vec![],
    };
    assert!(d.commit_staged_changes(guarded_missing).await.is_err());

    // Finding 12: untyped PK > 2^53 matches; '007' in INT stays TEXT '007';
    // large integer string in STRICT TEXT stays TEXT.
    let ui = d
        .get_table_data("untyped_pk", 10, 0, None, None, None)
        .await
        .unwrap();
    assert_eq!(ui.rows[0][0], json!(big.to_string()));
    let untyped_ok = StagedCommitPayload {
        connection_id: "c".into(),
        table_name: "untyped_pk".into(),
        primary_keys: vec!["id".into()],
        inserts: vec![],
        updates: vec![RowUpdatePayload {
            primary_key_values: json!({"id": ui.rows[0][0]}),
            updated_fields: json!({"v": "new"}),
        }],
        deletes: vec![],
    };
    d.commit_staged_changes(untyped_ok).await.unwrap();
    let v: String = sqlx::query_scalar("SELECT v FROM untyped_pk")
        .fetch_one(&d.pool)
        .await
        .unwrap();
    assert_eq!(v, "new");

    let zero_ok = StagedCommitPayload {
        connection_id: "c".into(),
        table_name: "leading_zero".into(),
        primary_keys: vec!["id".into()],
        inserts: vec![],
        updates: vec![RowUpdatePayload {
            primary_key_values: json!({"id": 1}),
            updated_fields: json!({"code": "009007199254740993"}),
        }],
        deletes: vec![],
    };
    d.commit_staged_changes(zero_ok).await.unwrap();
    let (ty, val): (String, String) =
        sqlx::query_as("SELECT typeof(code), CAST(code AS TEXT) FROM leading_zero WHERE id = 1")
            .fetch_one(&d.pool)
            .await
            .unwrap();
    assert_eq!((ty.as_str(), val.as_str()), ("text", "009007199254740993"));

    let strict_ok = StagedCommitPayload {
        connection_id: "c".into(),
        table_name: "strict_text".into(),
        primary_keys: vec!["id".into()],
        inserts: vec![],
        updates: vec![RowUpdatePayload {
            primary_key_values: json!({"id": 1}),
            updated_fields: json!({"tag": big.to_string()}),
        }],
        deletes: vec![],
    };
    d.commit_staged_changes(strict_ok).await.unwrap();
    let tag: String = sqlx::query_scalar("SELECT tag FROM strict_text WHERE id = 1")
        .fetch_one(&d.pool)
        .await
        .unwrap();
    assert_eq!(tag, big.to_string());
}

#[tokio::test]
async fn staged_edit_never_saves_a_blob_placeholder() {
    let d = seeded().await;
    let mut payload = seed_table();
    payload.inserts.clear();
    payload.deletes.clear();
    payload.updates = vec![crate::models::RowUpdatePayload {
        primary_key_values: serde_json::json!({ "id": 1 }),
        updated_fields: serde_json::json!({ "name": "<BLOB 12 bytes>" }),
    }];
    let err = d.commit_staged_changes(payload).await.unwrap_err();
    assert!(err.message().contains("binary"), "{}", err.message());
}

#[tokio::test]
async fn failed_writes_are_rolled_back_before_the_error_is_returned() {
    let d = seeded().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broken.csv");
    std::fs::write(&path, "a,b\none,two\nthree").unwrap();
    // Several pooled connections, so the next read can use another one.
    let (a, b, c) = tokio::join!(d.pool.acquire(), d.pool.acquire(), d.pool.acquire());
    drop((a.unwrap(), b.unwrap(), c.unwrap()));

    let mut duplicate = seed_table();
    duplicate.updates.clear();
    duplicate.deletes.clear();
    duplicate.inserts = vec![
        json!({"name": "Eve", "email": "eve@x.com"}),
        json!({"name": "Eve", "email": "eve@x.com"}),
    ];
    for i in 0..300 {
        d.import_csv("csv_failed", path.to_str().unwrap())
            .await
            .unwrap_err();
        // New SQL text each time: a cached statement would not touch the lock.
        let read = d
            .execute_query(&format!("SELECT {i} AS a FROM users"))
            .await;
        assert!(read.is_ok(), "after import {i}: {read:?}");
        d.commit_staged_changes(duplicate.clone())
            .await
            .unwrap_err();
        let read = d
            .execute_query(&format!("SELECT {i} AS b FROM users"))
            .await;
        assert_eq!(read.unwrap().rows.len(), 3, "after commit {i}");
    }
}
