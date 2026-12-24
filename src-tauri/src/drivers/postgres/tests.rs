use super::super::DatabaseDriver;
use super::{qi, qi_path, to_hex};
use std::str::FromStr;

#[test]
fn pg_identifier_quoting() {
    assert_eq!(qi("users"), "\"users\"");
    assert_eq!(qi("a\"b"), "\"a\"\"b\"");
    assert_eq!(qi_path("public.orders"), "\"public\".\"orders\"");
    assert_eq!(qi_path("plain"), "\"plain\"");
}

#[test]
fn bytea_hex_encoding() {
    assert_eq!(to_hex(&[0xDE, 0xAD]), "\\xdead");
    let big = vec![0xABu8; 300];
    assert!(to_hex(&big).ends_with("(300 bytes)"));
}

/// Live PostgreSQL smoke test — skipped unless TABLEPRO_TEST_POSTGRES is set
/// (e.g. `postgres://postgres:secret@127.0.0.1:5432/postgres`).
/// Uses a unique table per run so it is safe against a shared test database.
#[tokio::test]
async fn postgres_integration_smoke() {
    let url = match std::env::var("TABLEPRO_TEST_POSTGRES") {
        Ok(v) => v,
        Err(_) => {
            eprintln!("skipped: set TABLEPRO_TEST_POSTGRES to run");
            return;
        }
    };
    // Unique table per run — never DROP a fixed name on a shared database.
    let table = format!("tp_test_{}", uuid::Uuid::new_v4().simple());
    let opts = sqlx::postgres::PgConnectOptions::from_str(&url).unwrap();
    let pool = sqlx::postgres::PgPool::connect_with(opts.clone())
        .await
        .unwrap();
    sqlx::query(&format!(
        "CREATE TABLE {} (id SERIAL PRIMARY KEY, name VARCHAR(100), price NUMERIC(10,2), uid UUID, created TIMESTAMPTZ DEFAULT now())",
        table
    ))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(&format!(
        "INSERT INTO {} (name, price, uid) VALUES ('a', 1.50, '11111111-1111-1111-1111-111111111111'), ('b', 2.50, '22222222-2222-2222-2222-222222222222')",
        table
    ))
    .execute(&pool)
    .await
    .unwrap();

    let d = super::PostgresDriver {
        pool: sqlx::postgres::PgPoolOptions::new()
            .connect_with(opts.clone())
            .await
            .unwrap(),
        database: opts.get_database().unwrap_or("postgres").to_string(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };

    assert!(d.ping().await.unwrap() >= 0.0);
    assert!(d
        .list_tables()
        .await
        .unwrap()
        .iter()
        .any(|t| t.name == table));

    let cols = d.get_table_schema(&table).await.unwrap();
    assert_eq!(cols.len(), 5);
    assert!(cols[0].is_primary_key);

    let data = d
        .get_table_data(&table, 10, 0, None, None, None)
        .await
        .unwrap();
    assert_eq!(data.rows.len(), 2);
    // NUMERIC -> string, UUID -> uuid string, TIMESTAMPTZ -> rfc3339
    assert!(data.rows[0][4].as_str().unwrap().contains('T') || data.rows[0][4].is_string());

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
    assert!(stats.version.starts_with("PostgreSQL"));

    let payload = crate::models::StagedCommitPayload {
        connection_id: "t".into(),
        table_name: table.clone(),
        primary_keys: vec!["id".into()],
        inserts: vec![serde_json::json!({"name": "c", "price": 3.5})],
        updates: vec![],
        deletes: vec![],
    };
    let res = d.commit_staged_changes(payload).await.unwrap();
    assert_eq!(res.affected_rows, 1);

    sqlx::query(&format!("DROP TABLE {}", table))
        .execute(&pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn restore_postgres_discards_session_on_success_and_copy_error() {
    let Ok(url) = std::env::var("TABLEPRO_TEST_POSTGRES") else {
        return;
    };
    let opts = sqlx::postgres::PgConnectOptions::from_str(&url).unwrap();
    let d = super::PostgresDriver {
        pool: sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with(opts.clone())
            .await
            .unwrap(),
        database: opts.get_database().unwrap().to_string(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };
    let table = format!("tp_restore_{}", uuid::Uuid::new_v4().simple());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("restore.sql");
    std::fs::write(
        &path,
        format!("SELECT pg_catalog.set_config('search_path', '', false); CREATE TABLE public.{table} (v text); BEGIN; INSERT INTO public.{table} VALUES (E'a\\';b');"),
    )
    .unwrap();
    let report = d.restore_sql(path.to_str().unwrap(), None).await.unwrap();
    let count: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
        .fetch_one(&d.pool)
        .await
        .unwrap();
    std::fs::write(
        &path,
        format!("SET search_path=''; COPY public.{table} (v) FROM stdin;\nINSERT INTO public.{table} VALUES ('unexpected');\n\\."),
    )
    .unwrap();
    let error = d
        .restore_sql(path.to_str().unwrap(), None)
        .await
        .unwrap_err();
    let after_copy: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
        .fetch_one(&d.pool)
        .await
        .unwrap();
    sqlx::query(&format!("DROP TABLE {table}"))
        .execute(&d.pool)
        .await
        .unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(count, 0);
    assert_eq!(after_copy, 0);
    assert!(error.to_string().contains("COPY FROM STDIN"));
}

#[tokio::test]
async fn postgres_sql_export_round_trips_filtered_values() {
    let Ok(url) = std::env::var("TABLEPRO_TEST_POSTGRES") else {
        return;
    };
    let opts = sqlx::postgres::PgConnectOptions::from_str(&url).unwrap();
    let admin = sqlx::postgres::PgPool::connect_with(opts.clone())
        .await
        .unwrap();
    let scratch = format!("tp_backup_{}", uuid::Uuid::new_v4().simple());
    let scratch_created = match sqlx::query(&format!("CREATE DATABASE {scratch}"))
        .execute(&admin)
        .await
    {
        Ok(_) => true,
        Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("42501") => {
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
    let d = super::PostgresDriver {
        pool: sqlx::postgres::PgPool::connect_with(test_opts.clone())
            .await
            .unwrap(),
        database: test_opts.get_database().unwrap().to_string(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };
    let table = format!("tp_export_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE TABLE {table} (id BIGINT PRIMARY KEY, v TEXT, n NUMERIC, b BYTEA, j JSONB, dt DATE, active BOOLEAN, missing TEXT)"))
        .execute(&d.pool).await.unwrap();
    let id = 9_007_199_254_740_993i64;
    let value = "雪 O'Reilly \\r\nlast\\";
    let decimal = "123456789123456789123456789123456.123456789012";
    let binary = vec![0xff; 300];
    let json = serde_json::json!({"path": r"C:\hello"});
    sqlx::query(&format!("INSERT INTO {table} VALUES ($1, $2, $3::text::numeric, $4, $5, DATE '2024-02-29', true, NULL), (1, NULL, NULL, NULL, NULL, NULL, false, NULL)"))
        .bind(id).bind(value).bind(decimal).bind(&binary).bind(&json)
        .execute(&d.pool).await.unwrap();

    let dir = tempfile::tempdir().unwrap();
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
        "SELECT id, v, n::text, b, j, dt::text, active, missing FROM {table}"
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
    assert_eq!(row.get::<i64, _>(0), id);
    assert_eq!(row.get::<String, _>(1), value);
    assert_eq!(row.get::<String, _>(2), decimal);
    assert_eq!(row.get::<Vec<u8>, _>(3), binary);
    assert_eq!(row.get::<serde_json::Value, _>(4), json);
    assert_eq!(row.get::<String, _>(5), "2024-02-29");
    assert!(row.get::<bool, _>(6));
    assert!(row.get::<Option<String>, _>(7).is_none());
    if let Some(path) = backup {
        let report = d.restore_sql(&path, None).await.unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let count: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
            .fetch_one(&d.pool)
            .await
            .unwrap();
        assert_eq!(count, 2);
        d.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {scratch}"))
            .execute(&admin)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn postgres_csv_parse_failure_rolls_back_created_table() {
    let Ok(url) = std::env::var("TABLEPRO_TEST_POSTGRES") else {
        return;
    };
    let opts = sqlx::postgres::PgConnectOptions::from_str(&url).unwrap();
    let d = super::PostgresDriver {
        pool: sqlx::postgres::PgPool::connect_with(opts.clone())
            .await
            .unwrap(),
        database: opts.get_database().unwrap().to_string(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };
    let table = format!("tp_csv_{}", uuid::Uuid::new_v4().simple());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broken.csv");
    std::fs::write(&path, "a,b\none,two\nthree").unwrap();
    let error = d
        .import_csv(&table, path.to_str().unwrap())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("CSV parse error"));
    assert!(d.get_table_schema(&table).await.unwrap().is_empty());
}

#[tokio::test]
async fn postgres_backup_restores_schema_and_sequence_state_in_fresh_database() {
    use sqlx::Executor;
    let Ok(url) = std::env::var("TABLEPRO_TEST_POSTGRES") else {
        return;
    };
    let opts = sqlx::postgres::PgConnectOptions::from_str(&url).unwrap();
    let admin = sqlx::PgPool::connect_with(opts.clone()).await.unwrap();
    let suffix = uuid::Uuid::new_v4().simple();
    let source_name = format!("tp_src_{suffix}");
    let target_name = format!("tp_dst_{suffix}");
    for name in [&source_name, &target_name] {
        admin
            .execute(format!("CREATE DATABASE {name}").as_str())
            .await
            .unwrap();
    }
    let source = super::PostgresDriver {
        pool: sqlx::PgPool::connect_with(opts.clone().database(&source_name))
            .await
            .unwrap(),
        database: source_name.clone(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };
    let target = super::PostgresDriver {
        pool: sqlx::PgPool::connect_with(opts.clone().database(&target_name))
            .await
            .unwrap(),
        database: target_name.clone(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };
    source.pool.execute(
        "CREATE TYPE mood AS ENUM ('calm', 'busy');
         CREATE DOMAIN label_name AS text CHECK (VALUE <> '');
         CREATE TABLE parent (
            id SERIAL PRIMARY KEY, name label_name UNIQUE NOT NULL, state mood DEFAULT 'calm',
            name_len int GENERATED ALWAYS AS (length(name)) STORED,
            CHECK (length(name) < 30)
         );
         CREATE TABLE child (
            id int GENERATED ALWAYS AS IDENTITY (START WITH 4 INCREMENT BY 3) PRIMARY KEY,
            parent_id int REFERENCES parent(id), label text NOT NULL
         );
         CREATE INDEX child_partial ON child (label) WHERE label <> '';
         CREATE FUNCTION child_label() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.label := upper(NEW.label); RETURN NEW; END;
         $$;
         CREATE TRIGGER child_label BEFORE INSERT ON child FOR EACH ROW EXECUTE FUNCTION child_label();
         CREATE VIEW z_parent AS SELECT id, name FROM parent;
         CREATE VIEW a_child AS SELECT z.name, c.label FROM z_parent z JOIN child c ON c.parent_id = z.id;
         INSERT INTO parent(name) VALUES ('first'), ('deleted');
         INSERT INTO child(parent_id, label) VALUES (1, 'one'), (1, 'deleted');
         DELETE FROM child WHERE id = 7;
         DELETE FROM parent WHERE id = 2;",
    ).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let backup = source.backup_database(dir.path()).await.unwrap();
    let serial_export = source
        .export_table("parent", "sql", None, dir.path())
        .await
        .unwrap();
    let exported = target
        .restore_sql(&serial_export.file_path, None)
        .await
        .unwrap();
    assert!(exported.errors.is_empty(), "{:?}", exported.errors);
    let next: i32 =
        sqlx::query_scalar("INSERT INTO parent(name) VALUES ('export row') RETURNING id")
            .fetch_one(&target.pool)
            .await
            .unwrap();
    assert_eq!(next, 3);
    target
        .pool
        .execute("DROP TABLE parent; DROP DOMAIN label_name; DROP TYPE mood;")
        .await
        .unwrap();

    let report = target.restore_sql(&backup, None).await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT name::text, label FROM a_child")
        .fetch_all(&target.pool)
        .await
        .unwrap();
    assert_eq!(rows, [("first".into(), "ONE".into())]);
    let computed: (String, i32) = sqlx::query_as("SELECT state::text, name_len FROM parent")
        .fetch_one(&target.pool)
        .await
        .unwrap();
    assert_eq!(computed, ("calm".into(), 5));
    let next: i32 = sqlx::query_scalar("INSERT INTO parent(name) VALUES ('next') RETURNING id")
        .fetch_one(&target.pool)
        .await
        .unwrap();
    assert_eq!(next, 3);
    let child: (i32, String) =
        sqlx::query_as("INSERT INTO child(parent_id, label) VALUES (3, 'two') RETURNING id, label")
            .fetch_one(&target.pool)
            .await
            .unwrap();
    assert_eq!(child, (10, "TWO".into()));
    for bad in [
        "INSERT INTO child(parent_id, label) VALUES (999, 'orphan')",
        "INSERT INTO parent(name) VALUES ('first')",
        "INSERT INTO parent(name) VALUES (repeat('x', 40))",
        "INSERT INTO parent(name) VALUES ('')",
    ] {
        assert!(target.pool.execute(bad).await.is_err(), "{bad}");
    }
    let index: bool = sqlx::query_scalar(
        "SELECT indexdef LIKE '%WHERE%' FROM pg_indexes WHERE indexname = 'child_partial'",
    )
    .fetch_one(&target.pool)
    .await
    .unwrap();
    assert!(index);
    for (driver, name) in [(source, source_name), (target, target_name)] {
        driver.pool.close().await;
        admin
            .execute(format!("DROP DATABASE {name}").as_str())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn postgres_staged_batch_binds_catalog_types_and_exact_composite_keys() {
    use crate::models::{RowUpdatePayload, StagedCommitPayload};
    use serde_json::json;
    use sqlx::{Executor, Row};
    let Ok(url) = std::env::var("TABLEPRO_TEST_POSTGRES") else {
        return;
    };
    let opts = sqlx::postgres::PgConnectOptions::from_str(&url).unwrap();
    let d = super::PostgresDriver {
        pool: sqlx::PgPool::connect_with(opts.clone()).await.unwrap(),
        database: opts.get_database().unwrap().to_string(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };
    let schema = super::qi(&format!("Typed {}", uuid::Uuid::new_v4().simple()));
    let table = format!("{schema}.\"Edit.Table\"");
    let uuid_table = format!("{schema}.\"UUID Table\"");
    let tenant = "11111111-1111-4111-8111-111111111111";
    let other = "22222222-2222-4222-8222-222222222222";
    let large = 9_007_199_254_740_993i64;
    let adjacent = large - 1;
    let exact = "1234567890123456.1234";
    let setup = format!(
        "CREATE SCHEMA {schema};
         CREATE TYPE {schema}.\"Work State\" AS ENUM ('on hold','ready');
         CREATE DOMAIN {schema}.\"Short Label\" AS varchar(3) NOT NULL;
         CREATE TABLE {table} (
             tenant uuid, id bigint, amount numeric(20,4), day date, ref uuid, data jsonb,
             state {schema}.\"Work State\", labels varchar(3)[], short varchar(3), padded char(3),
             domain_label {schema}.\"Short Label\" DEFAULT 'abc', PRIMARY KEY (tenant,id)
         );
         CREATE TABLE {uuid_table} (id uuid PRIMARY KEY, day date);
         INSERT INTO {uuid_table} VALUES ('{tenant}',NULL), ('{other}',NULL);
         INSERT INTO {table} (tenant,id,short,day) VALUES
             ('{tenant}',{adjacent},'old','2024-01-01'),
             ('{tenant}',{large},'old','2024-01-01'),
             ('{tenant}',-{large},'old','2024-01-01'),
             ('{other}',{large},'old','2024-01-01'),
             ('{tenant}',12,'old','2024-01-01');"
    );
    d.pool.execute(setup.as_str()).await.unwrap();
    let payload = StagedCommitPayload {
        connection_id: "test".into(),
        table_name: table.clone(),
        primary_keys: vec!["id".into(), "tenant".into()],
        inserts: vec![
            json!({"tenant": tenant, "id": 1, "day": "2024-02-29", "state": "on hold", "amount": exact, "data": "{\"key\":true}"}),
            json!({"tenant": tenant, "id": 2, "day": null, "ref": other, "data": {"nested": [1, 2]}, "labels": ["one", "two"]}),
        ],
        updates: vec![
            RowUpdatePayload {
                primary_key_values: json!({"tenant": tenant, "id": large.to_string()}),
                updated_fields: json!({"day": "2024-02-29", "amount": exact, "ref": other, "state": "ready", "labels": ["uno","dos"], "short": "yes", "padded": "ok", "domain_label": "new"}),
            },
            RowUpdatePayload {
                primary_key_values: json!({"tenant": tenant, "id": (-large).to_string()}),
                updated_fields: json!({"day": null, "amount": null, "ref": null, "state": null, "labels": null, "data": null}),
            },
        ],
        deletes: vec![
            json!({"tenant": other, "id": large.to_string()}),
            json!({"tenant": tenant, "id": 12}),
        ],
    };
    let before = d
        .execute_query(&format!(
            "SELECT id FROM {table} WHERE tenant = '{tenant}' ORDER BY id"
        ))
        .await
        .unwrap();
    assert_eq!(
        before.rows,
        vec![
            vec![json!((-large).to_string())],
            vec![json!(12)],
            vec![json!(adjacent.to_string())],
            vec![json!(large.to_string())]
        ]
    );
    assert_eq!(
        d.commit_staged_changes(payload.clone())
            .await
            .unwrap()
            .affected_rows,
        6
    );

    let changed = sqlx::query(&format!(
        "SELECT day::text, amount::text, ref::text, state::text, labels, short, domain_label::text
         FROM {table} WHERE tenant = '{tenant}' AND id = {large}"
    ))
    .fetch_one(&d.pool)
    .await
    .unwrap();
    assert_eq!(changed.get::<String, _>(0), "2024-02-29");
    assert_eq!(changed.get::<String, _>(1), exact);
    assert_eq!(changed.get::<String, _>(2), other);
    assert_eq!(changed.get::<String, _>(3), "ready");
    assert_eq!(changed.get::<Vec<String>, _>(4), ["uno", "dos"]);
    assert_eq!(changed.get::<String, _>(5), "yes");
    assert_eq!(changed.get::<String, _>(6), "new");
    let untouched: String =
        sqlx::query_scalar(&format!("SELECT short FROM {table} WHERE id = {adjacent}"))
            .fetch_one(&d.pool)
            .await
            .unwrap();
    assert_eq!(untouched, "old");
    let nulls: bool = sqlx::query_scalar(&format!(
        "SELECT day IS NULL AND ref IS NULL AND labels IS NULL FROM {table} WHERE id = -{large}"
    ))
    .fetch_one(&d.pool)
    .await
    .unwrap();
    assert!(nulls);
    let inserted: Vec<serde_json::Value> = sqlx::query_scalar(&format!(
        "SELECT data FROM {table} WHERE id IN (1,2) ORDER BY id"
    ))
    .fetch_all(&d.pool)
    .await
    .unwrap();
    assert_eq!(inserted, [json!({"key":true}), json!({"nested":[1,2]})]);
    let deleted: i64 = sqlx::query_scalar(&format!(
        "SELECT COUNT(*) FROM {table} WHERE tenant = '{other}' OR id = 12"
    ))
    .fetch_one(&d.pool)
    .await
    .unwrap();
    assert_eq!(deleted, 0);

    for too_long in [
        json!({"short": "four"}),
        json!({"padded":"four"}),
        json!({"domain_label": "four"}),
        json!({"labels":["four"]}),
    ] {
        let mut invalid = payload.clone();
        invalid.inserts.clear();
        invalid.deletes.clear();
        invalid.updates.truncate(1);
        invalid.updates[0].updated_fields = too_long;
        let error = d.commit_staged_changes(invalid).await.unwrap_err();
        assert!(error.to_string().contains("too long"), "{error}");
    }
    let uuid_payload = StagedCommitPayload {
        table_name: uuid_table.clone(),
        primary_keys: vec!["id".into()],
        inserts: vec![],
        updates: vec![RowUpdatePayload {
            primary_key_values: json!({"id": tenant}),
            updated_fields: json!({"day": "2020-02-29"}),
        }],
        deletes: vec![json!({"id": other})],
        ..payload
    };
    assert_eq!(
        d.commit_staged_changes(uuid_payload)
            .await
            .unwrap()
            .affected_rows,
        2
    );
    let dates: Vec<String> = sqlx::query_scalar(&format!("SELECT day::text FROM {uuid_table}"))
        .fetch_all(&d.pool)
        .await
        .unwrap();
    assert_eq!(dates, ["2020-02-29"]);
    d.pool
        .execute(format!("DROP SCHEMA {schema} CASCADE").as_str())
        .await
        .unwrap();
}

#[tokio::test]
async fn postgres_backup_restores_extensions_and_materialized_views() {
    use sqlx::Executor;
    let Ok(url) = std::env::var("TABLEPRO_TEST_POSTGRES") else {
        return;
    };
    let opts = sqlx::postgres::PgConnectOptions::from_str(&url).unwrap();
    let admin = sqlx::PgPool::connect_with(opts.clone()).await.unwrap();
    let available: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_available_extensions WHERE name IN ('pgcrypto', 'citext')",
    )
    .fetch_one(&admin)
    .await
    .unwrap();
    if available != 2 {
        eprintln!("Skipping extension round trip: the server lacks pgcrypto or citext");
        return;
    }
    let suffix = uuid::Uuid::new_v4().simple();
    let names = [
        format!("tp_ext_src_{suffix}"),
        format!("tp_ext_dst_{suffix}"),
        format!("tp_ext_one_{suffix}"),
    ];
    let mut drivers = Vec::new();
    for name in &names {
        admin
            .execute(format!("CREATE DATABASE {name}").as_str())
            .await
            .unwrap();
        drivers.push(super::PostgresDriver {
            pool: sqlx::PgPool::connect_with(opts.clone().database(name))
                .await
                .unwrap(),
            database: name.clone(),
            host: opts.get_host().to_string(),
            port: opts.get_port(),
        });
    }
    let [source, target, single] = drivers.as_slice() else {
        unreachable!()
    };
    source
        .pool
        .execute(
            "CREATE EXTENSION pgcrypto WITH SCHEMA public;
         CREATE EXTENSION citext WITH SCHEMA public;
         CREATE TABLE contacts (
           id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
           name citext UNIQUE NOT NULL,
           hash text DEFAULT encode(digest('test', 'sha256'), 'hex')
         );
         CREATE INDEX contacts_name ON contacts (name);
         CREATE TABLE plain (id integer);
         INSERT INTO contacts(name) VALUES ('Alice');
         CREATE VIEW z_contacts AS SELECT name FROM contacts;
         CREATE MATERIALIZED VIEW m_contacts AS SELECT name FROM z_contacts;
         CREATE INDEX m_contacts_name ON m_contacts (name);
         CREATE VIEW a_contacts AS SELECT name FROM m_contacts;
         CREATE MATERIALIZED VIEW z_deferred AS SELECT name FROM contacts WITH NO DATA;",
        )
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let backup = source.backup_database(dir.path()).await.unwrap();
    let sql = std::fs::read_to_string(&backup).unwrap();
    assert!(!sql.contains("CREATE OR REPLACE FUNCTION public.digest"));
    assert!(
        sql.find("CREATE EXTENSION IF NOT EXISTS \"citext\"")
            .unwrap()
            < sql.find("BEGIN;").unwrap()
    );

    let report = target.restore_sql(&backup, None).await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let found: String =
        sqlx::query_scalar("SELECT name::text FROM a_contacts WHERE name = 'ALICE'")
            .fetch_one(&target.pool)
            .await
            .unwrap();
    assert_eq!(found, "Alice");
    let index: bool = sqlx::query_scalar("SELECT to_regclass('m_contacts_name') IS NOT NULL")
        .fetch_one(&target.pool)
        .await
        .unwrap();
    assert!(index);
    let populated: bool =
        sqlx::query_scalar("SELECT ispopulated FROM pg_matviews WHERE matviewname = 'z_deferred'")
            .fetch_one(&target.pool)
            .await
            .unwrap();
    assert!(!populated);

    // An unrelated unsupported relation must not block a single-table export.
    source
        .pool
        .execute("CREATE TABLE unrelated (id int) PARTITION BY RANGE (id);")
        .await
        .unwrap();
    let export = source
        .export_table("contacts", "sql", None, dir.path())
        .await
        .unwrap();
    let report = single.restore_sql(&export.file_path, None).await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let existing: String =
        sqlx::query_scalar("SELECT name::text FROM contacts WHERE name = 'ALICE'")
            .fetch_one(&single.pool)
            .await
            .unwrap();
    assert_eq!(existing, "Alice");
    let generated: (String, i32) = sqlx::query_as(
        "INSERT INTO contacts(name) VALUES ('Bob') RETURNING id::text, length(hash)",
    )
    .fetch_one(&single.pool)
    .await
    .unwrap();
    assert!(uuid::Uuid::parse_str(&generated.0).is_ok());
    assert_eq!(generated.1, 64);

    let plain = source
        .export_table("plain", "sql", None, dir.path())
        .await
        .unwrap();
    let plain = std::fs::read_to_string(plain.file_path).unwrap();
    assert!(!plain.contains("CREATE EXTENSION"));
    for (driver, name) in drivers.into_iter().zip(names) {
        driver.pool.close().await;
        admin
            .execute(format!("DROP DATABASE {name}").as_str())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn postgres_backup_orders_row_type_functions_domain_deps_and_begin_atomic() {
    use sqlx::Executor;
    let Ok(url) = std::env::var("TABLEPRO_TEST_POSTGRES") else {
        return;
    };
    let opts = sqlx::postgres::PgConnectOptions::from_str(&url).unwrap();
    let admin = sqlx::PgPool::connect_with(opts.clone()).await.unwrap();
    let suffix = uuid::Uuid::new_v4().simple();
    let src = format!("tp_ord_src_{suffix}");
    let dst = format!("tp_ord_dst_{suffix}");
    for name in [&src, &dst] {
        admin
            .execute(format!("CREATE DATABASE {name}").as_str())
            .await
            .unwrap();
    }
    let d_src = super::PostgresDriver {
        pool: sqlx::PgPool::connect_with(opts.clone().database(&src))
            .await
            .unwrap(),
        database: src.clone(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };
    let d_dst = super::PostgresDriver {
        pool: sqlx::PgPool::connect_with(opts.clone().database(&dst))
            .await
            .unwrap(),
        database: dst.clone(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };

    d_src
        .pool
        .execute(
            "CREATE SEQUENCE dom_seq START WITH 10;
             CREATE FUNCTION is_code4(text) RETURNS boolean LANGUAGE sql IMMUTABLE AS $$ SELECT length($1) = 4 $$;
             CREATE DOMAIN code4 AS text CHECK (public.is_code4(VALUE));
             CREATE DOMAIN seq_id AS bigint DEFAULT nextval('public.dom_seq');
             CREATE DOMAIN z_pos AS int CHECK (VALUE > 0);
             CREATE DOMAIN a_pos_list AS z_pos[];
             CREATE TABLE users (
                 id seq_id PRIMARY KEY,
                 code code4 NOT NULL,
                 nums a_pos_list NOT NULL
             );
             INSERT INTO users (code, nums) VALUES ('abcd', ARRAY[1, 2]::z_pos[]);
             CREATE FUNCTION user_greeting(u users) RETURNS text LANGUAGE sql AS $$ SELECT 'hi ' || u.code $$;
             CREATE FUNCTION user_count() RETURNS bigint LANGUAGE sql BEGIN ATOMIC SELECT count(*) FROM users; END;
             CREATE FUNCTION doubled_user_count() RETURNS bigint LANGUAGE sql BEGIN ATOMIC SELECT user_count() * 2; END;
             CREATE VIEW user_view AS SELECT id, code, user_greeting(users) AS greet FROM users;
             CREATE FUNCTION view_count() RETURNS bigint LANGUAGE sql BEGIN ATOMIC SELECT count(*) FROM user_view; END;",
        )
        .await
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let backup = d_src.backup_database(dir.path()).await.unwrap();
    let report = d_dst.restore_sql(&backup, None).await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);

    let res: (String, i64, i64) =
        sqlx::query_as("SELECT greet, doubled_user_count(), view_count() FROM user_view")
            .fetch_one(&d_dst.pool)
            .await
            .unwrap();
    assert_eq!(res, ("hi abcd".to_string(), 2, 1));

    for (driver, name) in [(d_src, src), (d_dst, dst)] {
        driver.pool.close().await;
        admin
            .execute(format!("DROP DATABASE {name}").as_str())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn postgres_ui_non_null_fallbacks_mixed_case_tables_triggers_and_jsonb_pk() {
    use crate::models::{RowUpdatePayload, StagedCommitPayload};
    use serde_json::json;
    use sqlx::Executor;
    let Ok(url) = std::env::var("TABLEPRO_TEST_POSTGRES") else {
        return;
    };
    let opts = sqlx::postgres::PgConnectOptions::from_str(&url).unwrap();
    let admin = sqlx::PgPool::connect_with(opts.clone()).await.unwrap();
    let suffix = uuid::Uuid::new_v4().simple();
    let db = format!("tp_pg_fix_{suffix}");
    admin
        .execute(format!("CREATE DATABASE {db}").as_str())
        .await
        .unwrap();
    let d = super::PostgresDriver {
        pool: sqlx::PgPool::connect_with(opts.clone().database(&db))
            .await
            .unwrap(),
        database: db.clone(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };
    let dir = tempfile::tempdir().unwrap();

    // Finding 6: non-NULL NaN/Infinity, arrays, enums, ranges never render as NULL
    d.pool
        .execute(
            "CREATE TYPE mood AS ENUM ('calm');
             CREATE TABLE vals (
                 id int PRIMARY KEY,
                 f_nan float8,
                 f_inf float8,
                 arr text[],
                 m mood,
                 rg int4range
             );
             INSERT INTO vals VALUES (1, 'NaN'::float8, '-Infinity'::float8, ARRAY['a', NULL, 'b'], 'calm', '[1,5)');",
        )
        .await
        .unwrap();
    let ui = d
        .get_table_data("vals", 10, 0, None, None, None)
        .await
        .unwrap();
    assert_eq!(ui.rows[0][1], json!("NaN"));
    assert_eq!(ui.rows[0][2], json!("-Infinity"));
    assert_eq!(ui.rows[0][3], json!(["a", null, "b"]));
    assert!(!ui.rows[0][4].is_null(), "enum must not be NULL");
    assert!(!ui.rows[0][5].is_null(), "range must not be NULL");

    // Finding 10: mixed-case, reserved, and dotted table names resolve verbatim
    d.pool
        .execute(
            r#"CREATE TABLE "MixedCase" (id int PRIMARY KEY, name text);
               INSERT INTO "MixedCase" VALUES (1, 'a');
               CREATE TABLE "Weird.Table ""1""" (id int PRIMARY KEY, v text);
               INSERT INTO "Weird.Table ""1""" VALUES (1, 'dot');"#,
        )
        .await
        .unwrap();
    let schema = d.get_table_schema("MixedCase").await.unwrap();
    let pks: Vec<String> = schema
        .iter()
        .filter(|c| c.is_primary_key)
        .map(|c| c.name.clone())
        .collect();
    assert_eq!(pks, vec!["id"]);
    let csv_exp = d
        .export_table("Weird.Table \"1\"", "csv", None, dir.path())
        .await
        .unwrap();
    assert_eq!(csv_exp.row_count, 1);
    d.run_maintenance("analyze", Some("Weird.Table \"1\""))
        .await
        .unwrap();

    // Finding 11: BEFORE DELETE trigger returning NULL succeeds when row exists,
    // while deleting a non-existent row still fails.
    d.pool
        .execute(
            "CREATE TABLE soft (id int PRIMARY KEY, deleted boolean DEFAULT false);
             INSERT INTO soft VALUES (1, false);
             CREATE FUNCTION soft_del() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN UPDATE soft SET deleted = true WHERE id = OLD.id; RETURN NULL; END;
             $$;
             CREATE TRIGGER trg_soft_del BEFORE DELETE ON soft FOR EACH ROW EXECUTE FUNCTION soft_del();",
        )
        .await
        .unwrap();
    let soft_ok = StagedCommitPayload {
        connection_id: "c".into(),
        table_name: "soft".into(),
        primary_keys: vec!["id".into()],
        inserts: vec![],
        updates: vec![],
        deletes: vec![json!({"id": 1})],
    };
    d.commit_staged_changes(soft_ok).await.unwrap();
    let deleted_flag: bool = sqlx::query_scalar("SELECT deleted FROM soft WHERE id = 1")
        .fetch_one(&d.pool)
        .await
        .unwrap();
    assert!(deleted_flag);

    let soft_missing = StagedCommitPayload {
        connection_id: "c".into(),
        table_name: "soft".into(),
        primary_keys: vec!["id".into()],
        inserts: vec![],
        updates: vec![],
        deletes: vec![json!({"id": 999})],
    };
    assert!(d.commit_staged_changes(soft_missing).await.is_err());

    // Finding 12: unedited jsonb string PK matches; valid JSON update succeeds;
    // invalid JSON typed by the user errors instead of silently becoming a string.
    d.pool
        .execute(
            r#"CREATE TABLE jtbl (k jsonb PRIMARY KEY, v jsonb);
               INSERT INTO jtbl VALUES ('"hello"'::jsonb, '"world"'::jsonb);"#,
        )
        .await
        .unwrap();
    let j_ui = d
        .get_table_data("jtbl", 10, 0, None, None, None)
        .await
        .unwrap();
    let bad_json = StagedCommitPayload {
        connection_id: "c".into(),
        table_name: "jtbl".into(),
        primary_keys: vec!["k".into()],
        inserts: vec![],
        updates: vec![RowUpdatePayload {
            primary_key_values: json!({"k": j_ui.rows[0][0]}),
            updated_fields: json!({"v": "not valid json"}),
        }],
        deletes: vec![],
    };
    assert!(d.commit_staged_changes(bad_json).await.is_err());

    let good_json = StagedCommitPayload {
        connection_id: "c".into(),
        table_name: "jtbl".into(),
        primary_keys: vec!["k".into()],
        inserts: vec![],
        updates: vec![RowUpdatePayload {
            primary_key_values: json!({"k": j_ui.rows[0][0]}),
            updated_fields: json!({"v": "\"updated\""}),
        }],
        deletes: vec![],
    };
    d.commit_staged_changes(good_json).await.unwrap();
    let updated_v: serde_json::Value = sqlx::query_scalar("SELECT v FROM jtbl")
        .fetch_one(&d.pool)
        .await
        .unwrap();
    assert_eq!(updated_v, json!("updated"));

    d.pool.close().await;
    admin
        .execute(format!("DROP DATABASE {db}").as_str())
        .await
        .unwrap();
}

#[tokio::test]
async fn postgres_displayed_bytea_round_trips_through_a_staged_edit() {
    use crate::models::{RowUpdatePayload, StagedCommitPayload};
    use serde_json::json;
    let Ok(url) = std::env::var("TABLEPRO_TEST_POSTGRES") else {
        return;
    };
    let opts = sqlx::postgres::PgConnectOptions::from_str(&url).unwrap();
    let d = super::PostgresDriver {
        pool: sqlx::PgPool::connect_with(opts.clone()).await.unwrap(),
        database: "tptest".into(),
        host: opts.get_host().to_string(),
        port: opts.get_port(),
    };
    let t = format!("tp_bytea_{}", uuid::Uuid::new_v4().simple());
    sqlx::raw_sql(&format!(
        "CREATE TABLE {t} (id bytea PRIMARY KEY, v bytea); INSERT INTO {t} VALUES ('\\xdeadbeef', '\\x00')"
    ))
    .execute(&d.pool)
    .await
    .unwrap();
    let shown = d.get_table_data(&t, 10, 0, None, None, None).await.unwrap();
    let payload = |value: serde_json::Value| StagedCommitPayload {
        connection_id: "c".into(),
        table_name: t.clone(),
        primary_keys: vec!["id".into()],
        inserts: vec![],
        updates: vec![RowUpdatePayload {
            primary_key_values: json!({ "id": shown.rows[0][0] }),
            updated_fields: json!({ "v": value }),
        }],
        deletes: vec![],
    };
    let saved = d
        .commit_staged_changes(payload(shown.rows[0][0].clone()))
        .await;
    let cut_off = d
        .commit_staged_changes(payload(json!(to_hex(&[1; 300]))))
        .await;
    let v: Vec<u8> = sqlx::query_scalar(&format!("SELECT v FROM {t}"))
        .fetch_one(&d.pool)
        .await
        .unwrap();
    sqlx::query(&format!("DROP TABLE {t}"))
        .execute(&d.pool)
        .await
        .unwrap();
    saved.unwrap();
    assert!(cut_off.is_err());
    assert_eq!(v, [0xde, 0xad, 0xbe, 0xef]);
}
