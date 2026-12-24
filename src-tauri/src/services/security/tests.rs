use super::*;
use crate::drivers::sqlite::SqliteDriver;
use crate::models::EnvironmentTag;
use crate::services::connections::LiveConnection;

#[test]
fn read_only_batches_are_read() {
    let cases = [
        "SELECT * FROM users WHERE id = 1",
        "select 1",
        "SELECT a.*, b.x FROM a JOIN b ON a.id=b.id LIMIT 10",
        "WITH x AS (SELECT 1 AS n) SELECT * FROM x",
        "SHOW TABLES",
        "EXPLAIN SELECT * FROM t",
        "SELECT COUNT(*) FROM a; SELECT MAX(id) FROM b",
    ];
    for sql in cases {
        for eng in [
            DatabaseDriverType::SQLite,
            DatabaseDriverType::MySQL,
            DatabaseDriverType::PostgreSQL,
        ] {
            assert_eq!(
                analyze_sql(sql, &eng),
                SqlRisk::Read,
                "expected Read for {:?} on {:?}",
                sql,
                eng
            );
        }
    }
}

#[test]
fn writes_and_unparseable_are_not_read() {
    let cases = [
        "INSERT INTO t VALUES (1)",
        "UPDATE t SET x = 1",
        "DELETE FROM t",
        "CREATE TABLE t (id INT)",
        "DROP TABLE t",
        "ALTER TABLE t ADD COLUMN x INT",
        "TRUNCATE TABLE t",
        "SELECT * FROM t; DELETE FROM t",
        "EXPLAIN ANALYZE SELECT * FROM t",
        "PRAGMA journal_mode=WAL",
        "GRANT ALL ON t TO u",
        "VACUUM",
    ];
    for sql in cases {
        for eng in [
            DatabaseDriverType::SQLite,
            DatabaseDriverType::MySQL,
            DatabaseDriverType::PostgreSQL,
        ] {
            let r = analyze_sql(sql, &eng);
            assert_ne!(
                r,
                SqlRisk::Read,
                "expected non-Read for {:?} on {:?}",
                sql,
                eng
            );
        }
    }
}

#[test]
fn unparseable_or_dialect_specific_is_unknown() {
    assert_eq!(
        analyze_sql("this is not sql at all", &DatabaseDriverType::SQLite),
        SqlRisk::Unknown
    );
    assert_eq!(
        analyze_sql(
            "SELECT * FROM t INTO OUTFILE '/tmp/x'",
            &DatabaseDriverType::SQLite
        ),
        SqlRisk::Unknown
    );
}

async fn prod_conn(generation: u64) -> LiveConnection {
    // Driver never touched in these tests.
    let drv = SqliteDriver::new(":memory:")
        .await
        .expect("in-memory sqlite");
    LiveConnection::new(
        "c1".into(),
        Box::new(drv),
        DatabaseDriverType::SQLite,
        "Prod".into(),
        EnvironmentTag::Production,
        generation,
        None,
    )
}

#[tokio::test]
async fn approval_is_one_shot_and_bound() {
    let store = ApprovalStore::new();
    let conn = prod_conn(7).await;

    // First call on production → challenge.
    let err = store
        .require(&conn, "sig-x", None, "do it?".to_string())
        .unwrap_err();
    let token = match err {
        AppError::ConfirmationRequired { challenge } => challenge.token,
        other => panic!("expected ConfirmationRequired, got {:?}", other),
    };

    // Wrong request signature with the valid token → invalid.
    assert!(store
        .require(&conn, "sig-y", Some(&token), "x".into())
        .is_err());

    // Correct replay → Ok, once.
    store
        .require(&conn, "sig-x", Some(&token), "x".into())
        .unwrap();

    // Same token cannot be replayed again.
    assert!(store
        .require(&conn, "sig-x", Some(&token), "x".into())
        .is_err());

    // Reconnect (new generation) invalidates outstanding tokens.
    let conn2 = prod_conn(8).await;
    let err2 = store
        .require(&conn2, "sig-x", None, "y".into())
        .unwrap_err();
    let token2 = match err2 {
        AppError::ConfirmationRequired { challenge } => challenge.token,
        _ => panic!(),
    };
    let conn3 = prod_conn(9).await;
    assert!(store
        .require(&conn3, "sig-x", Some(&token2), "z".into())
        .is_err());
}

#[tokio::test]
async fn non_production_is_noop() {
    let store = ApprovalStore::new();
    let mut conn = prod_conn(1).await;
    conn.environment = crate::models::EnvironmentTag::Local;
    store.require(&conn, "sig", None, "s".into()).unwrap();
}

#[test]
fn writes_nested_in_queries_need_confirmation() {
    let pg = [
        "WITH x AS (DELETE FROM t RETURNING *) SELECT * FROM x",
        "WITH x AS (UPDATE t SET a = 1 RETURNING *) SELECT * FROM x",
        "WITH x AS (INSERT INTO t VALUES (1) RETURNING *) SELECT * FROM x",
        "WITH x AS (SELECT 1 AS a) INSERT INTO t SELECT a FROM x",
        "SELECT * INTO new_table FROM t",
        "SELECT * FROM t FOR UPDATE",
        "EXPLAIN SELECT 1; WITH x AS (DELETE FROM t RETURNING *) SELECT * FROM x",
    ];
    for sql in pg {
        assert_ne!(
            analyze_sql(sql, &DatabaseDriverType::PostgreSQL),
            SqlRisk::Read,
            "{sql}"
        );
    }
    let mysql = [
        "SELECT * FROM t INTO OUTFILE '/tmp/x'",
        "SELECT 1 /*!50000 INTO OUTFILE '/tmp/x' */",
        "SELECT 1 /*M! INTO OUTFILE '/tmp/x' */",
        "WITH x AS (SELECT 1 AS a) DELETE FROM t WHERE id IN (SELECT a FROM x)",
    ];
    for sql in mysql {
        assert_ne!(
            analyze_sql(sql, &DatabaseDriverType::MySQL),
            SqlRisk::Read,
            "{sql}"
        );
    }
}

#[test]
fn write_words_in_literals_names_and_comments_stay_read() {
    for (sql, engine) in [
        (
            "SELECT 'delete from t' AS msg FROM logs",
            DatabaseDriverType::PostgreSQL,
        ),
        (
            "SELECT \"delete\", \"into\" FROM audit",
            DatabaseDriverType::PostgreSQL,
        ),
        ("SELECT `update` FROM audit", DatabaseDriverType::MySQL),
        (
            "SELECT id, deleted_at, updated_at FROM t -- delete later",
            DatabaseDriverType::SQLite,
        ),
        ("/* insert into */ SELECT 1", DatabaseDriverType::SQLite),
    ] {
        assert_eq!(analyze_sql(sql, &engine), SqlRisk::Read, "{sql}");
    }
}

#[test]
fn ungated_sql_must_be_a_single_statement() {
    for engine in [
        DatabaseDriverType::SQLite,
        DatabaseDriverType::MySQL,
        DatabaseDriverType::PostgreSQL,
    ] {
        for ok in ["a = 'x;y'", "a = 1;  ", "a = 1 -- note; more", ""] {
            assert!(check_filter(Some(ok), &engine).is_ok(), "{ok} {engine:?}");
        }
        assert!(check_filter(None, &engine).is_ok());
        assert!(check_filter(Some("1=1; DELETE FROM t"), &engine).is_err());
        assert!(check_filter(Some("a = 'open"), &engine).is_err());

        assert!(check_explain("SELECT * FROM t;", &engine).is_ok());
        assert!(check_explain("DELETE FROM t", &engine).is_ok());
        assert!(check_explain("SELECT 1; DELETE FROM t", &engine).is_err());
        assert!(check_explain("ANALYZE DELETE FROM t", &engine).is_err());
        assert!(check_explain("(ANALYZE, VERBOSE) DELETE FROM t", &engine).is_err());
    }
}

const ENGINES: [DatabaseDriverType; 3] = [
    DatabaseDriverType::SQLite,
    DatabaseDriverType::MySQL,
    DatabaseDriverType::PostgreSQL,
];

#[test]
fn filter_cannot_leave_the_where_clause_or_write() {
    for engine in ENGINES {
        for bad in [
            "1=1 UNION SELECT password FROM creds",
            "1=1 UNION ALL SELECT a, b INTO eviltable FROM u",
            "1=1 EXCEPT SELECT 1",
            "1=1 INTERSECT SELECT 1",
            "id IN (SELECT 1)) UNION (SELECT 2",
            "a = 1) OR (b = 2",
            "(a = 1",
            "1=1 INTO OUTFILE '/tmp/x'",
            "1=1 FOR UPDATE",
        ] {
            assert!(
                check_filter(Some(bad), &engine).is_err(),
                "{bad} {engine:?}"
            );
        }
        for ok in [
            "(a = 1 OR b = 2) AND c LIKE '%union%'",
            "id IN (SELECT id FROM x UNION SELECT id FROM y)",
            "EXISTS (SELECT 1 FROM o WHERE o.id = t.id)",
            "created_at BETWEEN '2026-01-01' AND '2026-02-01'",
            "name = 'O''Brien' AND note IS NOT NULL",
        ] {
            assert!(check_filter(Some(ok), &engine).is_ok(), "{ok} {engine:?}");
        }
    }
    let pg = DatabaseDriverType::PostgreSQL;
    assert!(check_filter(Some("setval('seq', 1) > 0"), &pg).is_err());
}

#[test]
fn side_effecting_functions_need_confirmation() {
    let pg = DatabaseDriverType::PostgreSQL;
    for sql in [
        "SELECT nextval('s')",
        "SELECT pg_catalog.setval ('s', 5)",
        "SELECT \"pg_terminate_backend\"(42)",
        "SELECT lo_unlink(1)",
    ] {
        assert_eq!(analyze_sql(sql, &pg), SqlRisk::Write, "{sql}");
    }
    assert_eq!(analyze_sql("SELECT nextval FROM t", &pg), SqlRisk::Read);
}

#[test]
fn explain_only_rejects_analyze_as_an_option() {
    for engine in ENGINES {
        for ok in [
            "SELECT analyze FROM metrics",
            "(SELECT analyze FROM metrics)",
            "WITH a AS (SELECT 1) SELECT analyze FROM a",
        ] {
            assert!(check_explain(ok, &engine).is_ok(), "{ok}");
        }
        for bad in [
            "/* x */ ANALYZE DELETE FROM t",
            "EXPLAIN ANALYZE DELETE FROM t",
            "(VERBOSE, ANALYSE) DELETE FROM t",
        ] {
            assert!(check_explain(bad, &engine).is_err(), "{bad}");
        }
    }
    let quoted = "(\"analyze\") DELETE FROM t";
    assert!(check_explain(quoted, &DatabaseDriverType::PostgreSQL).is_err());
}
