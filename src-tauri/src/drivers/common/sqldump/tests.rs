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
    let s = stmts(
        DumpDialect::Postgres,
        "/* a /* b ; */ c ; */ SELECT 1;",
    );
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
    assert_eq!(stmts(DumpDialect::Mysql, ";; ; SELECT 1;;"), vec!["SELECT 1"]);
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
        let mut enc =
            flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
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
    let s = stmts(
        DumpDialect::Postgres,
        "\\connect \"sparta\";\nSELECT 1;",
    );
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

