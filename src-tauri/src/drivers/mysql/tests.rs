use super::super::DatabaseDriver;
use super::{qi, qi_path, to_hex};
use std::str::FromStr;

#[test]
fn mysql_identifier_quoting() {
    assert_eq!(qi("users"), "`users`");
    assert_eq!(qi("a`b"), "`a``b`");
    assert_eq!(qi_path("shop.orders"), "`shop`.`orders`");
    assert_eq!(qi_path("plain"), "`plain`");
}

#[test]
fn blob_hex_encoding() {
    assert_eq!(to_hex(&[0xDE, 0xAD, 0xBE, 0xEF]), "0xdeadbeef");
    // >256 bytes gets truncated with a marker
    let big = vec![0xABu8; 300];
    let out = to_hex(&big);
    assert!(out.ends_with("(300 bytes)"));
}

/// Live MySQL smoke test — skipped unless TABLEPRO_TEST_MYSQL is set
/// (e.g. `mysql://root:secret@127.0.0.1:3306/testdb`). Covers connect,
/// list_tables, schema introspection, data read, explain and stats.
/// Uses a unique table per run so it is safe against a shared test database.
#[tokio::test]
async fn mysql_integration_smoke() {
    let url = match std::env::var("TABLEPRO_TEST_MYSQL") {
        Ok(v) => v,
        Err(_) => {
            eprintln!("skipped: set TABLEPRO_TEST_MYSQL to run");
            return;
        }
    };
    // Unique table per run — never DROP a fixed name on a shared database.
    let table = format!("tp_test_{}", uuid::Uuid::new_v4().simple());
    let opts = sqlx::mysql::MySqlConnectOptions::from_str(&url).unwrap();
    let pool = sqlx::mysql::MySqlPool::connect_with(opts).await.unwrap();
    sqlx::query(&format!(
        "CREATE TABLE {} (id INT PRIMARY KEY AUTO_INCREMENT, name VARCHAR(100), val DECIMAL(10,2))",
        table
    ))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(&format!(
        "INSERT INTO {} (name, val) VALUES ('a', 1.5), ('b', 2.5)",
        table
    ))
    .execute(&pool)
    .await
    .unwrap();
    drop(pool);

    let opts = sqlx::mysql::MySqlConnectOptions::from_str(&url).unwrap();
    let d = super::MysqlDriver {
        pool: sqlx::mysql::MySqlPoolOptions::new()
            .connect_with(opts.clone())
            .await
            .unwrap(),
        database: opts.get_database().unwrap_or("").to_string(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };

    assert!(d.ping().await.unwrap() >= 0.0);
    assert!(d
        .list_tables()
        .await
        .unwrap()
        .iter()
        .any(|t| t.name == table && t.table_type == "table"));
    let cols = d.get_table_schema(&table).await.unwrap();
    assert_eq!(cols.len(), 3);
    assert!(cols[0].is_primary_key);

    let data = d
        .get_table_data(&table, 10, 0, None, None, None)
        .await
        .unwrap();
    assert_eq!(data.rows.len(), 2);
    assert_eq!(data.total_rows, 2);

    let sel = d
        .execute_query(&format!("SELECT name FROM {} WHERE id=1", table))
        .await
        .unwrap();
    assert_eq!(sel.rows[0][0], serde_json::json!("a"));

    let full = d.get_full_schema(&table).await.unwrap();
    assert!(full.ddl.unwrap().contains("CREATE TABLE"));

    let exp = d
        .explain_query(&format!("SELECT * FROM {} WHERE id=1", table))
        .await
        .unwrap();
    assert!(!exp.steps.is_empty());

    let stats = d.get_database_stats().await.unwrap();
    assert!(stats.table_count >= 1);
    assert!(stats.version.starts_with("MySQL") || stats.version.starts_with("MariaDB"));

    let types = d
        .execute_query(
            "SELECT CAST('123456789123456789123456789123456.1234' AS DECIMAL(40,4)) AS precise",
        )
        .await
        .unwrap();
    assert_eq!(
        types.rows[0][0],
        serde_json::json!("123456789123456789123456789123456.1234")
    );

    // staged commit roundtrip
    let payload = crate::models::StagedCommitPayload {
        connection_id: "t".into(),
        table_name: table.clone(),
        primary_keys: vec!["id".into()],
        inserts: vec![serde_json::json!({"name": "c", "val": 3.5})],
        updates: vec![],
        deletes: vec![],
    };
    let res = d.commit_staged_changes(payload).await.unwrap();
    assert_eq!(res.affected_rows, 1);

    let cleanup = sqlx::mysql::MySqlPool::connect_with(opts).await.unwrap();
    sqlx::query(&format!("DROP TABLE {}", table))
        .execute(&cleanup)
        .await
        .unwrap();
}

#[tokio::test]
async fn restore_mysql_uses_text_protocol_and_discards_session() {
    let Ok(url) = std::env::var("TABLEPRO_TEST_MYSQL") else {
        return;
    };
    let opts = sqlx::mysql::MySqlConnectOptions::from_str(&url).unwrap();
    let d = super::MysqlDriver {
        pool: sqlx::mysql::MySqlPoolOptions::new()
            .max_connections(1)
            .connect_with(opts.clone())
            .await
            .unwrap(),
        database: opts.get_database().unwrap().to_string(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };
    let table = format!("tp_restore_{}", uuid::Uuid::new_v4().simple());
    let trigger = format!("{table}_trg");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("restore.sql");
    std::fs::write(
        &path,
        format!(
            r"CREATE TABLE {table} (v TEXT);
LOCK TABLES {table} WRITE;
UNLOCK TABLES;
DELIMITER //
CREATE TRIGGER {trigger} BEFORE INSERT ON {table} FOR EACH ROW BEGIN
    SET NEW.v = CONCAT(NEW.v, '!');
END//
DELIMITER ;
SET FOREIGN_KEY_CHECKS = 0;
/*!40101 SET SQL_MODE = 'NO_BACKSLASH_ESCAPES' */;
# MySQL client comment
USE ignored_database;
/*!40000 USE ignored_database */;
INSERT INTO {table} VALUES ('a\');
START TRANSACTION;
INSERT INTO {table} VALUES ('uncommitted');"
        ),
    )
    .unwrap();
    let report = d.restore_sql(path.to_str().unwrap(), None).await.unwrap();
    let values: Vec<String> = sqlx::query_scalar(&format!("SELECT v FROM {table}"))
        .fetch_all(&d.pool)
        .await
        .unwrap();
    let fk: i64 = sqlx::query_scalar("SELECT @@FOREIGN_KEY_CHECKS")
        .fetch_one(&d.pool)
        .await
        .unwrap();
    sqlx::query(&format!("DROP TABLE {table}"))
        .execute(&d.pool)
        .await
        .unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.statements_skipped, 2);
    assert_eq!(values, [r"a\!"]);
    assert_eq!(fk, 1);
}

#[tokio::test]
async fn mysql_sql_export_round_trips_filtered_values() {
    let Ok(url) = std::env::var("TABLEPRO_TEST_MYSQL") else {
        return;
    };
    let opts = sqlx::mysql::MySqlConnectOptions::from_str(&url).unwrap();
    let admin = sqlx::mysql::MySqlPool::connect_with(opts.clone())
        .await
        .unwrap();
    let scratch = format!("tp_backup_{}", uuid::Uuid::new_v4().simple());
    let scratch_created = match sqlx::query(&format!("CREATE DATABASE {scratch}"))
        .execute(&admin)
        .await
    {
        Ok(_) => true,
        Err(sqlx::Error::Database(e)) if matches!(e.code().as_deref(), Some("42000" | "28000")) => {
            eprintln!("Skipping full backup check: database creation was denied");
            false
        }
        Err(e) => panic!("Creating backup test database failed: {e}"),
    };
    let test_opts = if scratch_created {
        opts.clone().database(&scratch)
    } else {
        opts.clone()
    };
    let d = super::MysqlDriver {
        pool: sqlx::mysql::MySqlPool::connect_with(test_opts.clone())
            .await
            .unwrap(),
        database: test_opts.get_database().unwrap().to_string(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };
    let table = format!("tp_export_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE TABLE {table} (id BIGINT UNSIGNED PRIMARY KEY, v TEXT, n DECIMAL(45, 12), b BLOB, j JSON, dt DATE, missing TEXT, flags BIT(3))"))
        .execute(&d.pool).await.unwrap();
    let id = 18_446_744_073_709_551_614u64;
    let value = "雪 O'Reilly \\r\nlast\\";
    let decimal = "123456789123456789123456789123456.123456789012";
    let binary = vec![0xff; 300];
    let json = r#"{"path":"C:\\hello"}"#;
    sqlx::query(&format!("INSERT INTO {table} VALUES (?, ?, ?, ?, ?, '2024-02-29', NULL, b'101'), (1, NULL, NULL, NULL, NULL, NULL, NULL, NULL)"))
        .bind(id).bind(value).bind(decimal).bind(&binary).bind(json)
        .execute(&d.pool).await.unwrap();
    let flags = d
        .execute_query(&format!("SELECT flags FROM {table} WHERE id > 1"))
        .await
        .unwrap();
    assert_eq!(flags.rows[0][0], serde_json::json!(5));
    let dir = tempfile::tempdir().unwrap();
    let trigger = format!("{table}_trg");
    if scratch_created {
        use sqlx::Executor;
        let sql = format!("CREATE TRIGGER {trigger} BEFORE INSERT ON {table} FOR EACH ROW BEGIN SET @test = '$$'; SET @test = 'x'; END");
        d.pool.execute(sql.as_str()).await.unwrap();
        let schema = d.get_full_schema(&table).await.unwrap();
        assert!(schema.triggers[0].sql.contains("BEFORE INSERT"));
        assert!(schema.triggers[0].sql.contains("SET @test = 'x'"));
    }
    let backup = if scratch_created {
        Some(d.backup_database(dir.path()).await.unwrap())
    } else {
        None
    };
    let export = d
        .export_table(&table, "sql", Some("id > 1"), dir.path())
        .await;
    sqlx::query(&format!("DROP TABLE {table}"))
        .execute(&d.pool)
        .await
        .unwrap();
    let export = export.unwrap();
    assert_eq!(export.row_count, 1);
    let report = d.restore_sql(&export.file_path, None).await.unwrap();
    let restored = sqlx::query(&format!(
        "SELECT id, v, CAST(n AS CHAR), b, CAST(j AS CHAR), CAST(dt AS CHAR), missing FROM {table}"
    ))
    .fetch_all(&d.pool)
    .await
    .unwrap();
    sqlx::query(&format!("DROP TABLE {table}"))
        .execute(&d.pool)
        .await
        .unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let [row] = restored.as_slice() else {
        panic!("unexpected row count: {}", restored.len());
    };
    use sqlx::Row;
    assert_eq!(row.get::<u64, _>(0), id);
    assert_eq!(row.get::<String, _>(1), value);
    assert_eq!(row.get::<String, _>(2), decimal);
    assert_eq!(row.get::<Vec<u8>, _>(3), binary);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&row.get::<String, _>(4)).unwrap(),
        serde_json::from_str::<serde_json::Value>(json).unwrap()
    );
    assert_eq!(row.get::<String, _>(5), "2024-02-29");
    assert!(row.get::<Option<String>, _>(6).is_none());
    if let Some(path) = backup {
        let report = d.restore_sql(&path, None).await.unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let count: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
            .fetch_one(&d.pool)
            .await
            .unwrap();
        assert_eq!(count, 2);
        let sql = format!("SHOW TRIGGERS LIKE '{table}'");
        let triggers = sqlx::query(&sql).fetch_all(&d.pool).await.unwrap();
        assert_eq!(triggers.len(), 1);
        d.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {scratch}"))
            .execute(&admin)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn mysql_backup_restores_generated_columns_and_view_dependencies_in_fresh_database() {
    use sqlx::Executor;
    let Ok(url) = std::env::var("TABLEPRO_TEST_MYSQL") else {
        return;
    };
    let opts = sqlx::mysql::MySqlConnectOptions::from_str(&url).unwrap();
    let admin = sqlx::MySqlPool::connect_with(opts.clone()).await.unwrap();
    let suffix = uuid::Uuid::new_v4().simple();
    let source_name = format!("tp_src_{suffix}");
    let target_name = format!("tp_dst_{suffix}");
    for name in [&source_name, &target_name] {
        admin
            .execute(format!("CREATE DATABASE {name}").as_str())
            .await
            .unwrap();
    }
    let source = super::MysqlDriver {
        pool: sqlx::MySqlPool::connect_with(opts.clone().database(&source_name))
            .await
            .unwrap(),
        database: source_name.clone(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };
    let target = super::MysqlDriver {
        pool: sqlx::MySqlPool::connect_with(opts.clone().database(&target_name))
            .await
            .unwrap(),
        database: target_name.clone(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };
    source.pool.execute(
        "CREATE TABLE parent (
           id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(40) UNIQUE NOT NULL,
           state ENUM('calm','busy') DEFAULT 'calm',
           name_len INT GENERATED ALWAYS AS (CHAR_LENGTH(name)) STORED
         ) ENGINE=InnoDB;
         CREATE TABLE child (
           id INT AUTO_INCREMENT PRIMARY KEY, parent_id INT REFERENCES parent(id), label VARCHAR(30),
           CONSTRAINT child_parent_fk FOREIGN KEY (parent_id) REFERENCES parent(id),
           INDEX child_label_idx (label)
         ) ENGINE=InnoDB;
         CREATE TRIGGER child_label BEFORE INSERT ON child FOR EACH ROW SET NEW.label = UPPER(NEW.label);
         CREATE VIEW z_parent AS SELECT id, name FROM parent;
         CREATE VIEW a_child AS SELECT p.name, c.label FROM z_parent p JOIN child c ON c.parent_id = p.id;
         CREATE PROCEDURE omitted_routine() SELECT 1;
         INSERT INTO parent(name) VALUES ('first'), ('deleted');
         INSERT INTO child(parent_id,label) VALUES (1,'one'), (1,'deleted');
         DELETE FROM child WHERE id = 2;
         DELETE FROM parent WHERE id = 2;",
    ).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let backup = source.backup_database(dir.path()).await.unwrap();
    assert!(std::fs::read_to_string(&backup)
        .unwrap()
        .contains("Source routines were found"));
    let report = target.restore_sql(&backup, None).await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    // Close the source to make accidental references to it detectable.
    source.pool.close().await;
    admin
        .execute(format!("DROP DATABASE {source_name}").as_str())
        .await
        .unwrap();
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT name, label FROM a_child")
        .fetch_all(&target.pool)
        .await
        .unwrap();
    assert_eq!(rows, [("first".into(), "ONE".into())]);
    let computed: (String, i32) =
        sqlx::query_as("SELECT CAST(state AS CHAR), name_len FROM parent")
            .fetch_one(&target.pool)
            .await
            .unwrap();
    assert_eq!(computed, ("calm".into(), 5));
    let next = target
        .pool
        .execute("INSERT INTO parent(name) VALUES ('next')")
        .await
        .unwrap();
    assert_eq!(next.last_insert_id(), 3);
    let child = target
        .pool
        .execute("INSERT INTO child(parent_id,label) VALUES (3,'two')")
        .await
        .unwrap();
    assert_eq!(child.last_insert_id(), 3);
    let label: String = sqlx::query_scalar("SELECT label FROM child WHERE id = 3")
        .fetch_one(&target.pool)
        .await
        .unwrap();
    assert_eq!(label, "TWO");
    assert!(target
        .pool
        .execute("INSERT INTO child(parent_id,label) VALUES (999,'orphan')")
        .await
        .is_err());
    assert!(target
        .pool
        .execute("INSERT INTO parent(name) VALUES ('first')")
        .await
        .is_err());
    let indexes = sqlx::query("SHOW INDEX FROM child WHERE Key_name = 'child_label_idx'")
        .fetch_all(&target.pool)
        .await
        .unwrap();
    assert_eq!(indexes.len(), 1);
    target.pool.close().await;
    admin
        .execute(format!("DROP DATABASE {target_name}").as_str())
        .await
        .unwrap();
}

#[tokio::test]
async fn mysql_csv_parse_error_creates_no_table_and_preserves_existing_table() {
    use sqlx::Executor;
    let Ok(url) = std::env::var("TABLEPRO_TEST_MYSQL") else {
        return;
    };
    let opts = sqlx::mysql::MySqlConnectOptions::from_str(&url).unwrap();
    let d = super::MysqlDriver {
        pool: sqlx::MySqlPool::connect_with(opts.clone()).await.unwrap(),
        database: opts.get_database().unwrap().to_string(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };
    let suffix = uuid::Uuid::new_v4().simple();
    let missing = format!("tp_missing_{suffix}");
    let existing = format!("tp_existing_{suffix}");
    d.pool
        .execute(format!("CREATE TABLE {existing} (a TEXT, b TEXT)").as_str())
        .await
        .unwrap();
    d.pool
        .execute(format!("INSERT INTO {existing} VALUES ('kept', 'row')").as_str())
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bad.csv");
    std::fs::write(&path, "a,b\none,two\nshort").unwrap();
    for table in [&missing, &existing] {
        let err = d
            .import_csv(table, path.to_str().unwrap())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("CSV parse error"));
    }
    assert!(d.get_table_schema(&missing).await.unwrap().is_empty());
    std::fs::write(&path, "a,b\n\"quoted, first\",two\nsecond,three").unwrap();
    assert_eq!(
        d.import_csv(&existing, path.to_str().unwrap())
            .await
            .unwrap(),
        2
    );
    let rows: Vec<String> = sqlx::query_scalar(&format!("SELECT a FROM {existing} ORDER BY a"))
        .fetch_all(&d.pool)
        .await
        .unwrap();
    d.pool
        .execute(format!("DROP TABLE {existing}").as_str())
        .await
        .unwrap();
    assert_eq!(rows, ["kept", "quoted, first", "second"]);
}

#[tokio::test]
async fn mysql_staged_batch_preserves_adjacent_unsigned_keys_beyond_javascript_range() {
    use crate::models::{RowUpdatePayload, StagedCommitPayload};
    use serde_json::json;
    use sqlx::Executor;
    let Ok(url) = std::env::var("TABLEPRO_TEST_MYSQL") else {
        return;
    };
    let opts = sqlx::mysql::MySqlConnectOptions::from_str(&url).unwrap();
    let d = super::MysqlDriver {
        pool: sqlx::MySqlPool::connect_with(opts.clone()).await.unwrap(),
        database: opts.get_database().unwrap().to_string(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };
    let table = format!("tp_stage_{}", uuid::Uuid::new_v4().simple());
    let large = u64::MAX - 1;
    let adjacent = large - 1;
    let setup = format!(
        "CREATE TABLE {table} (tenant INT, id BIGINT UNSIGNED, label VARCHAR(24),
          counter BIGINT UNSIGNED, day DATE, PRIMARY KEY (tenant,id)) ENGINE=InnoDB;
         INSERT INTO {table} VALUES
          (1,{adjacent},'find-exact',NULL,'2024-01-01'),
          (1,{large},'find-exact',NULL,'2024-01-01'),
          (2,{large},'other',NULL,'2024-01-01'),
          (1,3,'delete',NULL,NULL);"
    );
    d.pool.execute(setup.as_str()).await.unwrap();
    let before = d
        .get_table_data(&table, 10, 0, Some("tenant = 1"), Some("id"), Some("ASC"))
        .await
        .unwrap();
    assert_eq!(before.rows[0][1], json!(3));
    assert_eq!(before.rows[1][1], json!(adjacent.to_string()));
    assert_eq!(before.rows[2][1], json!(large.to_string()));
    let search = d.search_text_in_database("find-exact").await.unwrap();
    let sample = search.iter().find(|hit| hit.table_name == table).unwrap();
    assert!(sample
        .sample_rows
        .iter()
        .any(|row| row["id"] == json!(large.to_string())));
    let dir = tempfile::tempdir().unwrap();
    let export = d
        .export_table(&table, "json", Some("tenant = 1"), dir.path())
        .await
        .unwrap();
    let file: serde_json::Value =
        serde_json::from_slice(&std::fs::read(export.file_path).unwrap()).unwrap();
    assert!(file
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["id"].as_u64() == Some(large)));

    let payload = StagedCommitPayload {
        connection_id: "test".into(),
        table_name: table.clone(),
        primary_keys: vec!["tenant".into(), "id".into()],
        inserts: vec![
            json!({"tenant": 1, "id": 1, "label": "first", "day": "2024-02-29"}),
            json!({"tenant": 1, "id": 2, "label": "second", "counter": u64::MAX.to_string()}),
        ],
        updates: vec![
            RowUpdatePayload {
                primary_key_values: json!({"tenant": 1, "id": large.to_string()}),
                updated_fields: json!({"label": "changed", "counter": u64::MAX.to_string(), "day": null}),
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
    let rows: Vec<(u64, String, Option<u64>, Option<String>)> = sqlx::query_as(&format!(
        "SELECT id, label, counter, CAST(day AS CHAR) FROM {table} ORDER BY id"
    ))
    .fetch_all(&d.pool)
    .await
    .unwrap();
    d.pool
        .execute(format!("DROP TABLE {table}").as_str())
        .await
        .unwrap();
    assert_eq!(
        rows,
        [
            (1, "first".into(), None, Some("2024-02-29".into())),
            (2, "second".into(), Some(u64::MAX), None),
            (adjacent, "adjacent".into(), None, Some("2024-01-01".into())),
            (large, "changed".into(), Some(u64::MAX), None),
        ]
    );
}

#[tokio::test]
async fn mysql_backup_and_export_round_trip_timestamp_time_geometry_zero_dates_and_ai_zero() {
    use sqlx::Executor;
    let Ok(url) = std::env::var("TABLEPRO_TEST_MYSQL") else {
        return;
    };
    let opts = sqlx::mysql::MySqlConnectOptions::from_str(&url).unwrap();
    let admin = sqlx::MySqlPool::connect_with(opts.clone()).await.unwrap();
    let suffix = uuid::Uuid::new_v4().simple();
    let src = format!("tp_edge_src_{suffix}");
    let dst = format!("tp_edge_dst_{suffix}");
    for name in [&src, &dst] {
        admin
            .execute(format!("CREATE DATABASE {name}").as_str())
            .await
            .unwrap();
    }
    let d_src = super::MysqlDriver {
        pool: sqlx::MySqlPool::connect_with(opts.clone().database(&src))
            .await
            .unwrap(),
        database: src.clone(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };
    let d_dst = super::MysqlDriver {
        pool: sqlx::MySqlPool::connect_with(opts.clone().database(&dst))
            .await
            .unwrap(),
        database: dst.clone(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };

    // Seed with non-UTC session timezone (+08:00), relaxed zero-date + NO_AUTO_VALUE_ON_ZERO
    {
        let mut conn = d_src.pool.acquire().await.unwrap();
        conn.close_on_drop();
        sqlx::query("SET SESSION time_zone = '+08:00'")
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query("SET SESSION sql_mode = 'NO_AUTO_VALUE_ON_ZERO'")
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE t_edge (
                id INT AUTO_INCREMENT PRIMARY KEY,
                ts TIMESTAMP NULL,
                tm TIME NULL,
                d DATE NOT NULL,
                dt DATETIME NOT NULL,
                g0 POINT NULL,
                g4326 POINT SRID 4326 NULL
             ) ENGINE=InnoDB",
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO t_edge VALUES
             (0, '2024-06-15 20:34:56', '-12:34:56', '0000-00-00', '0000-00-00 00:00:00',
              ST_GeomFromText('POINT(1 2)', 0), ST_GeomFromText('POINT(10 20)', 4326)),
             (1, NULL, '48:30:00', '2024-02-00', '2024-00-00 00:00:00', NULL, NULL)",
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        conn.close().await.unwrap();
    }

    // Verify UI never turns non-NULL TIMESTAMP, TIME, GEOMETRY, or zero dates into NULL
    let ui = d_src
        .get_table_data("t_edge", 10, 0, None, Some("id"), Some("ASC"))
        .await
        .unwrap();
    assert!(ui.rows[0][1].is_string(), "ts UI: {:?}", ui.rows[0][1]);
    assert_eq!(ui.rows[0][2], serde_json::json!("-12:34:56"));
    assert_eq!(ui.rows[0][3], serde_json::json!("0000-00-00"));
    assert_eq!(ui.rows[0][4], serde_json::json!("0000-00-00 00:00:00"));
    assert!(ui.rows[0][5].is_string(), "g0 UI: {:?}", ui.rows[0][5]);
    assert!(ui.rows[0][6].is_string(), "g4326 UI: {:?}", ui.rows[0][6]);
    assert_eq!(ui.rows[1][1], serde_json::Value::Null);
    assert_eq!(ui.rows[1][2], serde_json::json!("48:30:00"));
    assert_eq!(ui.rows[1][3], serde_json::json!("2024-02-00"));

    // Round-trip both full backup and single-table SQL export
    let dir = tempfile::tempdir().unwrap();
    let backup = d_src.backup_database(dir.path()).await.unwrap();
    let report = d_dst.restore_sql(&backup, None).await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);

    type EdgeRow = (
        i32,
        Option<i64>,
        Option<String>,
        String,
        String,
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<i64>,
    );
    let rows: Vec<EdgeRow> = sqlx::query_as(
        "SELECT id, UNIX_TIMESTAMP(ts), CAST(tm AS CHAR), CAST(d AS CHAR), CAST(dt AS CHAR),
                ST_AsText(g0), CAST(ST_SRID(g0) AS SIGNED), ST_AsText(g4326), CAST(ST_SRID(g4326) AS SIGNED)
         FROM t_edge ORDER BY id",
    )
    .fetch_all(&d_dst.pool)
    .await
    .unwrap();
    let src_rows: Vec<EdgeRow> = sqlx::query_as(
        "SELECT id, UNIX_TIMESTAMP(ts), CAST(tm AS CHAR), CAST(d AS CHAR), CAST(dt AS CHAR),
                ST_AsText(g0), CAST(ST_SRID(g0) AS SIGNED), ST_AsText(g4326), CAST(ST_SRID(g4326) AS SIGNED)
         FROM t_edge ORDER BY id",
    )
    .fetch_all(&d_src.pool)
    .await
    .unwrap();
    assert_eq!(rows, src_rows);
    assert_eq!(rows[0].0, 0);
    assert_eq!(rows[0].2.as_deref(), Some("-12:34:56"));
    assert_eq!(rows[1].2.as_deref(), Some("48:30:00"));
    assert_eq!(rows[0].3, "0000-00-00");
    assert_eq!(rows[1].3, "2024-02-00");
    assert_eq!(rows[0].6, Some(0));
    assert_eq!(rows[0].8, Some(4326));

    // Also test single-table SQL export round-trip
    d_dst.pool.execute("DROP TABLE t_edge").await.unwrap();
    let export = d_src
        .export_table("t_edge", "sql", None, dir.path())
        .await
        .unwrap();
    let exp_report = d_dst.restore_sql(&export.file_path, None).await.unwrap();
    assert!(exp_report.errors.is_empty(), "{:?}", exp_report.errors);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM t_edge WHERE id = 0")
        .fetch_one(&d_dst.pool)
        .await
        .unwrap();
    assert_eq!(count, 1);

    d_src.pool.close().await;
    d_dst.pool.close().await;
    for name in [&src, &dst] {
        admin
            .execute(format!("DROP DATABASE {name}").as_str())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn mysql_backup_view_alias_matching_schema_and_trigger_ending_in_dollar() {
    use sqlx::Executor;
    let Ok(url) = std::env::var("TABLEPRO_TEST_MYSQL") else {
        return;
    };
    let opts = sqlx::mysql::MySqlConnectOptions::from_str(&url).unwrap();
    let admin = sqlx::MySqlPool::connect_with(opts.clone()).await.unwrap();
    let suffix = uuid::Uuid::new_v4().simple();
    let src = format!("tp_loc_{suffix}");
    let dst = format!("tp_loc_dst_{suffix}");
    for name in [&src, &dst] {
        admin
            .execute(format!("CREATE DATABASE {name}").as_str())
            .await
            .unwrap();
    }
    let d_src = super::MysqlDriver {
        pool: sqlx::MySqlPool::connect_with(opts.clone().database(&src))
            .await
            .unwrap(),
        database: src.clone(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };
    let d_dst = super::MysqlDriver {
        pool: sqlx::MySqlPool::connect_with(opts.clone().database(&dst))
            .await
            .unwrap(),
        database: dst.clone(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };

    d_src
        .pool
        .execute(
            format!(
                "CREATE TABLE items (id INT PRIMARY KEY, val INT) ENGINE=InnoDB;
                 CREATE TABLE other (id INT PRIMARY KEY, item_id INT) ENGINE=InnoDB;
                 CREATE TABLE `{src}` (id INT PRIMARY KEY) ENGINE=InnoDB;
                 CREATE VIEW v_alias AS SELECT `{src}`.id AS item_id, o.id AS other_id
                   FROM items AS `{src}` JOIN other o ON `{src}`.id = o.item_id;
                 CREATE VIEW v_same_tbl AS SELECT `{src}`.id AS same_id, o.id AS other_id
                   FROM `{src}` JOIN other o ON `{src}`.id = o.item_id;
                 CREATE TRIGGER tr_dollar BEFORE INSERT ON items FOR EACH ROW SET NEW.val = @x$;
                 INSERT INTO items VALUES (1, 10);
                 INSERT INTO other VALUES (2, 1);
                 INSERT INTO `{src}` VALUES (1);"
            )
            .as_str(),
        )
        .await
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let backup = d_src.backup_database(dir.path()).await.unwrap();
    let report = d_dst.restore_sql(&backup, None).await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);

    // Drop source DB to ensure views have no leftover references to source schema
    d_src.pool.close().await;
    admin
        .execute(format!("DROP DATABASE {src}").as_str())
        .await
        .unwrap();

    let r1: (i32, i32) = sqlx::query_as("SELECT item_id, other_id FROM v_alias")
        .fetch_one(&d_dst.pool)
        .await
        .unwrap();
    assert_eq!(r1, (1, 2));
    let r2: (i32, i32) = sqlx::query_as("SELECT same_id, other_id FROM v_same_tbl")
        .fetch_one(&d_dst.pool)
        .await
        .unwrap();
    assert_eq!(r2, (1, 2));
    let trig_body: String = sqlx::query_scalar(
        "SELECT CAST(ACTION_STATEMENT AS CHAR) FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE() AND TRIGGER_NAME = 'tr_dollar'",
    )
    .fetch_one(&d_dst.pool)
    .await
    .unwrap();
    assert!(trig_body.contains("@x$"), "{trig_body}");

    d_dst.pool.close().await;
    admin
        .execute(format!("DROP DATABASE {dst}").as_str())
        .await
        .unwrap();
}

#[tokio::test]
async fn mysql_restore_mysqldump_trigger_with_comment_close_in_string() {
    use sqlx::Executor;
    let Ok(url) = std::env::var("TABLEPRO_TEST_MYSQL") else {
        return;
    };
    let opts = sqlx::mysql::MySqlConnectOptions::from_str(&url).unwrap();
    let admin = sqlx::MySqlPool::connect_with(opts.clone()).await.unwrap();
    let suffix = uuid::Uuid::new_v4().simple();
    let db = format!("tp_md_trg_{suffix}");
    admin
        .execute(format!("CREATE DATABASE {db}").as_str())
        .await
        .unwrap();
    let d = super::MysqlDriver {
        pool: sqlx::MySqlPool::connect_with(opts.clone().database(&db))
            .await
            .unwrap(),
        database: db.clone(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("md_trigger.sql");
    std::fs::write(
        &path,
        "CREATE TABLE t (id INT PRIMARY KEY, s VARCHAR(50)) ENGINE=InnoDB;\n\
         DELIMITER ;;\n\
         /*!50003 CREATE*/ /*!50003 TRIGGER `trg_star` BEFORE INSERT ON `t` FOR EACH ROW BEGIN\n\
           SET NEW.s = 'has */ inside';\n\
         END */;;\n\
         DELIMITER ;\n\
         INSERT INTO t VALUES (1, 'orig');\n",
    )
    .unwrap();
    let report = d.restore_sql(path.to_str().unwrap(), None).await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let val: String = sqlx::query_scalar("SELECT s FROM t WHERE id = 1")
        .fetch_one(&d.pool)
        .await
        .unwrap();
    assert_eq!(val, "has */ inside");

    d.pool.close().await;
    admin
        .execute(format!("DROP DATABASE {db}").as_str())
        .await
        .unwrap();
}

#[tokio::test]
async fn mysql_dotted_table_name_and_bit64_staged_commit_and_atomic_csv_rollback() {
    use crate::models::{RowUpdatePayload, StagedCommitPayload};
    use serde_json::json;
    use sqlx::Executor;
    let Ok(url) = std::env::var("TABLEPRO_TEST_MYSQL") else {
        return;
    };
    let opts = sqlx::mysql::MySqlConnectOptions::from_str(&url).unwrap();
    let admin = sqlx::MySqlPool::connect_with(opts.clone()).await.unwrap();
    let suffix = uuid::Uuid::new_v4().simple();
    let db = format!("tp_misc2_{suffix}");
    admin
        .execute(format!("CREATE DATABASE {db}").as_str())
        .await
        .unwrap();
    let d = super::MysqlDriver {
        pool: sqlx::MySqlPool::connect_with(opts.clone().database(&db))
            .await
            .unwrap(),
        database: db.clone(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };
    let dir = tempfile::tempdir().unwrap();

    // Finding 10: dotted table name in current schema resolves verbatim
    d.pool
        .execute("CREATE TABLE `v1.users` (id INT PRIMARY KEY, name VARCHAR(20)) ENGINE=InnoDB; INSERT INTO `v1.users` VALUES (1, 'dot');")
        .await
        .unwrap();
    let ddl = d.get_table_ddl("v1.users").await.unwrap();
    assert!(ddl.contains("v1.users"));
    let exp = d
        .export_table("v1.users", "sql", None, dir.path())
        .await
        .unwrap();
    assert_eq!(exp.row_count, 1);

    // Finding 12: BIT(64) PK beyond JS safe integer range
    let big = 9_007_199_254_740_993u64;
    d.pool
        .execute(
            format!("CREATE TABLE bits (id BIT(64) PRIMARY KEY, v VARCHAR(20)) ENGINE=InnoDB; INSERT INTO bits VALUES ({big}, 'old');").as_str(),
        )
        .await
        .unwrap();
    let ui = d
        .get_table_data("bits", 10, 0, None, None, None)
        .await
        .unwrap();
    assert_eq!(ui.rows[0][0], json!(big.to_string()));
    let bit_payload = StagedCommitPayload {
        connection_id: "c".into(),
        table_name: "bits".into(),
        primary_keys: vec!["id".into()],
        inserts: vec![],
        updates: vec![RowUpdatePayload {
            primary_key_values: json!({"id": ui.rows[0][0]}),
            updated_fields: json!({"v": "new"}),
        }],
        deletes: vec![],
    };
    d.commit_staged_changes(bit_payload).await.unwrap();
    let updated: String = sqlx::query_scalar("SELECT v FROM bits")
        .fetch_one(&d.pool)
        .await
        .unwrap();
    assert_eq!(updated, "new");

    // Finding 11: missing row still fails via existence check
    let missing_payload = StagedCommitPayload {
        connection_id: "c".into(),
        table_name: "bits".into(),
        primary_keys: vec!["id".into()],
        inserts: vec![],
        updates: vec![],
        deletes: vec![json!({"id": (big + 1).to_string()})],
    };
    assert!(d.commit_staged_changes(missing_payload).await.is_err());

    // Finding 14: CSV insert error drops newly created table, but preserves existing table
    let too_long = dir.path().join("too_long.csv");
    std::fs::write(&too_long, format!("a,b\nok,1\n{},2\n", "x".repeat(70_000))).unwrap();
    assert!(d
        .import_csv("new_orphan", too_long.to_str().unwrap())
        .await
        .is_err());
    assert!(d.get_table_schema("new_orphan").await.unwrap().is_empty());

    d.pool
        .execute("CREATE TABLE keep_me (a VARCHAR(10), b VARCHAR(10)) ENGINE=InnoDB; INSERT INTO keep_me VALUES ('orig', '0');")
        .await
        .unwrap();
    assert!(d
        .import_csv("keep_me", too_long.to_str().unwrap())
        .await
        .is_err());
    let kept: Vec<String> = sqlx::query_scalar("SELECT a FROM keep_me")
        .fetch_all(&d.pool)
        .await
        .unwrap();
    assert_eq!(kept, ["orig"]);

    // Finding 15: non-UTF-8 MySQL dump advises --hex-blob
    let bad_utf8 = dir.path().join("raw.sql");
    std::fs::write(
        &bad_utf8,
        b"INSERT INTO `v1.users` VALUES (2, _binary '\xff');",
    )
    .unwrap();
    let err = d
        .restore_sql(bad_utf8.to_str().unwrap(), None)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("--hex-blob"), "{err}");

    d.pool.close().await;
    admin
        .execute(format!("DROP DATABASE {db}").as_str())
        .await
        .unwrap();
}

async fn live(url: &str) -> super::MysqlDriver {
    let opts = sqlx::mysql::MySqlConnectOptions::from_str(url).unwrap();
    super::MysqlDriver {
        pool: sqlx::MySqlPool::connect_with(opts.clone()).await.unwrap(),
        database: opts.get_database().unwrap().to_string(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    }
}

#[tokio::test]
async fn mysql_displayed_binary_round_trips_through_a_staged_edit() {
    use crate::models::{RowUpdatePayload, StagedCommitPayload};
    use serde_json::json;
    let Ok(url) = std::env::var("TABLEPRO_TEST_MYSQL") else {
        return;
    };
    let d = live(&url).await;
    let t = format!("tp_bin_{}", uuid::Uuid::new_v4().simple());
    sqlx::raw_sql(&format!(
        "CREATE TABLE {t} (id BINARY(4) PRIMARY KEY, v BLOB, n BLOB) ENGINE=InnoDB; INSERT INTO {t} VALUES (X'deadbeef', X'00', X'00')"
    ))
    .execute(&d.pool)
    .await
    .unwrap();
    let shown = d.get_table_data(&t, 10, 0, None, None, None).await.unwrap();
    let payload = |fields: serde_json::Value| StagedCommitPayload {
        connection_id: "c".into(),
        table_name: t.clone(),
        primary_keys: vec!["id".into()],
        inserts: vec![],
        updates: vec![RowUpdatePayload {
            primary_key_values: json!({ "id": shown.rows[0][0] }),
            updated_fields: fields,
        }],
        deletes: vec![],
    };
    let read = |column: &'static str| {
        let sql = format!("SELECT {column} FROM {t}");
        let pool = d.pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<Vec<u8>>>(&sql)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let saved = d
        .commit_staged_changes(payload(json!({ "v": shown.rows[0][0], "n": null })))
        .await;
    let (v, n) = (read("v").await, read("n").await);
    let cut_off = d
        .commit_staged_changes(payload(json!({ "v": to_hex(&[1; 300]) })))
        .await;
    let after_cut_off = read("v").await;
    let text = d
        .commit_staged_changes(payload(json!({ "v": "héllo" })))
        .await;
    let after_text = read("v").await;
    sqlx::query(&format!("DROP TABLE {t}"))
        .execute(&d.pool)
        .await
        .unwrap();

    saved.unwrap();
    assert_eq!(v.as_deref(), Some(&[0xde, 0xad, 0xbe, 0xef][..]));
    assert_eq!(n, None);
    assert!(cut_off.is_err(), "a shortened preview must not be saved");
    assert_eq!(after_cut_off, v);
    text.unwrap();
    assert_eq!(after_text.as_deref(), Some("héllo".as_bytes()));
}

#[tokio::test]
async fn mysql_import_csv_targets_the_named_schema() {
    let Ok(url) = std::env::var("TABLEPRO_TEST_MYSQL") else {
        return;
    };
    let d = live(&url).await;
    let schema = format!("tp_csv_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE DATABASE {schema}"))
        .execute(&d.pool)
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("a.csv");
    std::fs::write(&csv, "a,b\n1,2\n").unwrap();
    let result = d
        .import_csv(&format!("{schema}.t1"), csv.to_str().unwrap())
        .await;
    let found: Vec<(String, String)> = sqlx::query_as(
        "SELECT CAST(TABLE_SCHEMA AS CHAR), CAST(TABLE_NAME AS CHAR) FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? OR TABLE_NAME = ?",
    )
    .bind(&schema)
    .bind(format!("{schema}.t1"))
    .fetch_all(&d.pool)
    .await
    .unwrap();
    sqlx::query(&format!("DROP DATABASE {schema}"))
        .execute(&d.pool)
        .await
        .unwrap();
    let _ = sqlx::query(&format!("DROP TABLE IF EXISTS `{schema}.t1`"))
        .execute(&d.pool)
        .await;
    assert_eq!(result.unwrap(), 1);
    assert_eq!(found, [(schema, "t1".to_string())]);
}
