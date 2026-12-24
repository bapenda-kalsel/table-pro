use super::*;
use std::io::Write;

/// Parse `sql` as a dump of `dialect` and return the emitted statements.
fn stmts(dialect: DumpDialect, sql: &str) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dump.sql");
    std::fs::write(&path, sql).unwrap();
    let mut r = StatementReader::open(&path, dialect).unwrap();
    assert!(!r.compressed());
    let mut out = Vec::new();
    while let Some(s) = r.next_statement().unwrap() {
        out.push(s.sql);
    }
    out
}

#[test]
fn splits_on_semicolons() {
    let s = stmts(DumpDialect::Mysql, "SELECT 1; SELECT 2;\nSELECT 3;");
    assert_eq!(s, vec!["SELECT 1", "SELECT 2", "SELECT 3"]);
}

#[test]
fn semicolon_inside_string_not_split() {
    let s = stmts(
        DumpDialect::Mysql,
        "INSERT INTO t VALUES ('a;b', 'c'';d'); SELECT 2;",
    );
    assert_eq!(s.len(), 2);
    assert!(s[0].contains("'a;b'"));
    assert!(s[0].contains("'c'';d'"));
}

#[test]
fn semicolon_inside_comments_not_split() {
    let s = stmts(
        DumpDialect::Postgres,
        "/* ; */ SELECT 1; -- trailing ; comment\nSELECT 2;",
    );
    assert_eq!(s.len(), 2);
    assert!(s[0].contains("SELECT 1"));
}

#[test]
fn mysql_backslash_escape_keeps_semicolon_inside_string() {
    // `'a\';b'` is one string on MySQL (backslash escape) — splits after it.
    let s = stmts(DumpDialect::Mysql, "SELECT 'a\\';b'; SELECT 2;");
    assert_eq!(s.len(), 2);
    assert!(s[0].contains("'a\\';b'"));
    // Same text splits differently on SQLite — no backslash escapes, so the
    // string closes early and the rest parses as an unterminated quote.
    let s = stmts(DumpDialect::Sqlite, "SELECT 'a\\';b'; SELECT 2;");
    assert_eq!(s.len(), 2);
    assert_eq!(s[0], "SELECT 'a\\'");
}

#[test]
fn mysql_double_dash_requires_space() {
    // `--x` is not a comment on MySQL — the `;` still terminates.
    let s = stmts(DumpDialect::Mysql, "SELECT 1--x; SELECT 2;");
    assert_eq!(s.len(), 2);
    // On Postgres `--x` IS a comment — the `;` is swallowed, one stmt.
    let s = stmts(DumpDialect::Postgres, "SELECT 1--x; SELECT 2;");
    assert_eq!(s.len(), 1);
}

#[test]
fn backtick_identifier_holds_semicolon() {
    let s = stmts(DumpDialect::Mysql, "CREATE TABLE `a;b` (x INT); SELECT 1;");
    assert_eq!(s.len(), 2);
    assert!(s[0].contains("`a;b`"));
}

#[test]
fn delimiter_directive_switches_terminator() {
    let dump = "DELIMITER ;;\n\
                CREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END ;;\n\
                DELIMITER ;\n\
                SELECT 3;";
    let s = stmts(DumpDialect::Mysql, dump);
    assert_eq!(s.len(), 2);
    assert!(s[0].contains("SELECT 1; SELECT 2; END"));
    assert_eq!(s[1], "SELECT 3");
}

#[test]
fn delimiter_slash_slash() {
    let dump = "delimiter //\nCREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW BEGIN SET NEW.x = 1; END//\n";
    let s = stmts(DumpDialect::Mysql, dump);
    assert_eq!(s.len(), 1);
    assert!(s[0].contains("SET NEW.x = 1; END"));
}

#[test]
fn postgres_dollar_quote_holds_semicolons() {
    let dump = "CREATE FUNCTION f() RETURNS void AS $body$\nBEGIN\n  RAISE NOTICE 'x;y';\nEND;\n$body$ LANGUAGE plpgsql;\nSELECT 1;";
    let s = stmts(DumpDialect::Postgres, dump);
    assert_eq!(s.len(), 2);
    assert!(s[0].contains("RAISE NOTICE 'x;y';"));
    assert_eq!(s[1], "SELECT 1");
}

#[test]
fn nested_block_comment_postgres() {
    // PG nests comments: everything through the second `*/` is one comment,
    // kept attached to the following statement.
    let s = stmts(DumpDialect::Postgres, "/* a /* b ; */ c ; */ SELECT 1;");
    assert_eq!(s.len(), 1);
    assert!(s[0].ends_with("SELECT 1"));
    // MySQL has no nesting: the first `*/` closes the comment, so `c`
    // becomes a statement and the stray `*/` lands on the next one.
    let s = stmts(DumpDialect::Mysql, "/* a /* b ; */ c ; */ SELECT 1;");
    assert_eq!(s.len(), 2);
    assert!(s[0].ends_with('c'));
    assert!(s[1].starts_with("*/"));
}

#[test]
fn mysql_version_comment_is_executable() {
    let s = stmts(DumpDialect::Mysql, "/*!40101 SET @OLD=@@SQL_MODE */;");
    assert_eq!(s.len(), 1);
    assert!(s[0].contains("SET @OLD"));
}

#[test]
fn comment_only_and_empty_statements_skipped() {
    assert!(stmts(DumpDialect::Mysql, "-- just a comment\n").is_empty());
    assert_eq!(
        stmts(DumpDialect::Mysql, ";; ; SELECT 1;;"),
        vec!["SELECT 1"]
    );
}

#[test]
fn trailing_statement_without_terminator_emitted() {
    assert_eq!(stmts(DumpDialect::Sqlite, "SELECT 1"), vec!["SELECT 1"]);
}

#[test]
fn gzip_detected_by_magic_and_decoded() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dump.sql.gz");
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(b"SELECT 'a;b'; SELECT 2;").unwrap();
    std::fs::write(&path, enc.finish().unwrap()).unwrap();

    let mut r = StatementReader::open(&path, DumpDialect::Mysql).unwrap();
    assert!(r.compressed());
    let mut out = Vec::new();
    while let Some(s) = r.next_statement().unwrap() {
        out.push(s.sql);
    }
    assert_eq!(out, vec!["SELECT 'a;b'", "SELECT 2"]);
}

#[test]
fn multi_member_gzip_reads_all_members() {
    // Adminer emits one gzip member per streamed chunk — a single-member
    // decoder would silently stop after the first member.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dump.sql.gz");
    let mut blob = Vec::new();
    for sql in ["SELECT 1;", "SELECT 2;", "SELECT 3;"] {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(sql.as_bytes()).unwrap();
        blob.extend_from_slice(&enc.finish().unwrap());
    }
    std::fs::write(&path, &blob).unwrap();

    let mut r = StatementReader::open(&path, DumpDialect::Mysql).unwrap();
    assert!(r.compressed());
    let mut out = Vec::new();
    while let Some(s) = r.next_statement().unwrap() {
        out.push(s.sql);
    }
    assert_eq!(out, vec!["SELECT 1", "SELECT 2", "SELECT 3"]);
}

#[test]
fn psql_meta_commands_skipped() {
    // Adminer pg dumps open with `\connect "db";` — a client directive.
    let s = stmts(DumpDialect::Postgres, "\\connect \"sparta\";\nSELECT 1;");
    assert_eq!(s, vec!["SELECT 1"]);
}

#[test]
fn progress_bytes_track_file_consumption() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dump.sql");
    let sql = "SELECT 1; SELECT 2;";
    std::fs::write(&path, sql).unwrap();
    let mut r = StatementReader::open(&path, DumpDialect::Mysql).unwrap();
    let (done, total) = r.progress_bytes();
    assert_eq!(total, sql.len() as u64);
    assert!(done <= total);
    while r.next_statement().unwrap().is_some() {}
    let (done, _) = r.progress_bytes();
    assert_eq!(done, total);
}

#[test]
fn strip_pg_oids_removes_adminer_trailer() {
    let s = strip_pg_oids_clause("CREATE TABLE t (i int) WITH (oids = false)");
    assert_eq!(s, "CREATE TABLE t (i int)");
    let s = strip_pg_oids_clause("CREATE TABLE t (i int) WITH(OIDS=FALSE);");
    assert_eq!(s, "CREATE TABLE t (i int)");
    // unrelated `with` text is untouched
    let s = strip_pg_oids_clause("WITH x AS (SELECT 1) SELECT * FROM x");
    assert!(s.starts_with("WITH x AS"));
    // a string literal mentioning oids is untouched
    let s = strip_pg_oids_clause("INSERT INTO t VALUES ('with (oids = false)')");
    assert!(s.contains("oids"));
}

#[test]
fn postgres_escape_strings_and_dollars_in_identifiers() {
    let dump = r"SELECT E'a\';b' AS x$tag$; SELECT $a_very_long_dollar_quote_that_exceeds_32_bytes$;$a_very_long_dollar_quote_that_exceeds_32_bytes$;";
    let s = stmts(DumpDialect::Postgres, dump);
    assert_eq!(s.len(), 2);
    assert_eq!(s[0], r"SELECT E'a\';b' AS x$tag$");
    assert!(s[1].contains("$;$"));
}

#[test]
fn postgres_copy_data_is_never_returned_as_sql() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("copy.sql");
    std::fs::write(
        &path,
        "SELECT 1;\n/* outer /* inner */ comment */ COPY public.\"data\" (v) FROM /* note */ STDIN;\nSELECT 2;\n\\.\nSELECT 3;",
    )
    .unwrap();
    let mut reader = StatementReader::open(&path, DumpDialect::Postgres).unwrap();
    assert_eq!(reader.next_statement().unwrap().unwrap().sql, "SELECT 1");
    let error = reader.next_statement().err().unwrap();
    assert!(error.to_string().contains("COPY FROM STDIN"));
    assert!(reader.next_statement().unwrap().is_none());
}

#[test]
fn sqlite_trigger_body_and_quoted_identifiers() {
    let dump = "﻿CREATE TEMP TRIGGER [tr;g] AFTER INSERT ON `ta;ble` BEGIN
      SELECT CASE WHEN 1 THEN 'x;' ELSE 'y' END;
      /* a comment */ SELECT 2; -- another comment
      END; SELECT 3;";
    let s = stmts(DumpDialect::Sqlite, dump);
    assert_eq!(s.len(), 2);
    assert!(s[0].starts_with("CREATE TEMP TRIGGER [tr;g]"));
    assert!(s[0].ends_with("END"));
    assert_eq!(s[1], "SELECT 3");
}

#[test]
fn mysql_bom_and_executable_comment_semicolon() {
    let s = stmts(
        DumpDialect::Mysql,
        "\u{feff}DELIMITER ;;\n/*!40101 SET @a=1; */;;\nDELIMITER ;\nSELECT 2;",
    );
    assert_eq!(s, vec!["/*!40101 SET @a=1; */", "SELECT 2"]);
}

#[test]
fn strip_pg_oids_preserves_unicode_offsets() {
    assert_eq!(
        strip_pg_oids_clause("CREATE TABLE İ (i int) WITH (oids = false)"),
        "CREATE TABLE İ (i int)"
    );
}

#[test]
fn psql_copy_directive_fails_before_reading_data() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("copy.sql");
    std::fs::write(&path, "\\copy t FROM stdin\nSELECT 1;\n\\.").unwrap();
    let mut reader = StatementReader::open(&path, DumpDialect::Postgres).unwrap();
    let error = reader.next_statement().err().unwrap();
    assert!(error.to_string().contains("\\copy"));
    assert!(reader.next_statement().unwrap().is_none());
}

#[test]
fn mysql_executable_comment_ignores_comment_close_in_strings_and_line_comments() {
    let dump = "DELIMITER ;;\n\
                /*!50003 CREATE*/ /*!50017 DEFINER=`tp`@`%`*/ /*!50003 TRIGGER `trg_star` BEFORE INSERT ON `t` FOR EACH ROW BEGIN\n\
                  -- don't close */ here\n\
                  SET NEW.s = 'has */ inside';\n\
                END */;;\n\
                DELIMITER ;\n\
                SELECT 1;";
    let s = stmts(DumpDialect::Mysql, dump);
    assert_eq!(s.len(), 2);
    assert!(s[0].contains("'has */ inside'"));
    assert!(s[0].ends_with("END */"));
    assert_eq!(s[1], "SELECT 1");
}

#[test]
fn postgres_begin_atomic_function_body_with_case_end() {
    let dump = "BEGIN;\n\
                CREATE FUNCTION public.item_count(x int) RETURNS bigint LANGUAGE sql\n\
                BEGIN ATOMIC\n\
                  SELECT CASE WHEN x > 0 THEN 1 ELSE 0 END;\n\
                  SELECT count(*) FROM public.items;\n\
                END;\n\
                COMMIT;\n\
                SELECT 1;";
    let s = stmts(DumpDialect::Postgres, dump);
    assert_eq!(s.len(), 4);
    assert_eq!(s[0], "BEGIN");
    assert!(s[1].starts_with("CREATE FUNCTION public.item_count"));
    assert!(s[1].contains("SELECT count(*) FROM public.items;"));
    assert!(s[1].ends_with("END"));
    assert_eq!(s[2], "COMMIT");
    assert_eq!(s[3], "SELECT 1");
}

#[test]
fn mysql_non_utf8_statement_mentions_hex_blob() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("raw_bin.sql");
    std::fs::write(&path, b"INSERT INTO t VALUES (_binary '\xff\xfe');").unwrap();
    let mut reader = StatementReader::open(&path, DumpDialect::Mysql).unwrap();
    let err = reader.next_statement().err().unwrap().to_string();
    assert!(err.contains("--hex-blob"), "{err}");
}

#[test]
fn postgres_begin_atomic_is_only_special_in_a_routine_definition() {
    let alias = "SELECT * FROM begin atomic;\nINSERT INTO t VALUES (1);\nSELECT 2;";
    assert_eq!(stmts(DumpDialect::Postgres, alias).len(), 3);

    let routines = "CREATE OR REPLACE PROCEDURE p() LANGUAGE sql BEGIN ATOMIC END;\n\
                    CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE sql\n\
                    BEGIN ATOMIC SELECT 1; END;\n\
                    SELECT 2;";
    assert_eq!(stmts(DumpDialect::Postgres, routines).len(), 3);
}
