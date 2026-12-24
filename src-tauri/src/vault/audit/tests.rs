use super::*;

fn entry(id: &str, query: &str, ms: f64, is_error: bool) -> SqlLogEntry {
    SqlLogEntry {
        id: id.to_string(),
        timestamp: "2026-10-08 10:00:00.000".to_string(),
        query: query.to_string(),
        duration_ms: ms,
        is_error,
        error_message: if is_error {
            Some("boom".to_string())
        } else {
            None
        },
        connection_id: Some("conn-1".to_string()),
        connection_name: Some("Test DB".to_string()),
        environment: Some("local".to_string()),
        statement_type: Some(crate::models::detect_statement_type(query)),
        affected_rows: None,
    }
}

#[test]
fn audit_append_load_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("audit.jsonl");

    append_audit_to(&file, &entry("1", "SELECT 1", 1.5, false)).unwrap();
    append_audit_to(&file, &entry("2", "UPDATE t SET x=1", 20.0, false)).unwrap();
    append_audit_to(&file, &entry("3", "SELECT bad", 0.5, true)).unwrap();

    let loaded = load_audit_entries_from(&file);
    assert_eq!(loaded.len(), 3);
    assert_eq!(loaded[1].query, "UPDATE t SET x=1");
    assert!(loaded[2].is_error);
    assert_eq!(loaded[0].statement_type.as_deref(), Some("SELECT"));
}

#[test]
fn audit_filters() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("audit.jsonl");
    append_audit_to(&file, &entry("1", "SELECT * FROM users", 1.0, false)).unwrap();
    append_audit_to(&file, &entry("2", "UPDATE users SET x=1", 2.0, false)).unwrap();
    append_audit_to(&file, &entry("3", "SELECT * FROM bad", 0.5, true)).unwrap();

    let loaded = load_audit_entries_from(&file);

    // errors only
    let errs = filter_audit_entries(loaded.clone(), None, None, None, true, None);
    assert_eq!(errs.len(), 1);
    assert_eq!(errs[0].id, "3");

    // text filter matches query content (case-insensitive)
    let text = filter_audit_entries(loaded.clone(), None, None, Some("USERS"), false, None);
    assert_eq!(text.len(), 2);

    // statement type filter
    let sel = filter_audit_entries(loaded.clone(), None, None, None, false, Some("select"));
    assert_eq!(sel.len(), 2);

    // limit keeps the most recent N
    let limited = filter_audit_entries(loaded.clone(), Some(2), None, None, false, None);
    assert_eq!(limited.len(), 2);
    assert_eq!(limited[0].id, "2");
}

#[test]
fn audit_stats_computed() {
    let entries = vec![
        entry("1", "SELECT 1", 10.0, false),
        entry("2", "UPDATE t SET x=1", 30.0, false),
        entry("3", "DELETE FROM t", 20.0, true),
    ];
    let stats = audit_stats_of(&entries);
    assert_eq!(stats.total, 3);
    assert_eq!(stats.error_count, 1);
    assert!((stats.avg_duration_ms - 20.0).abs() < 0.001);
    assert_eq!(stats.max_duration_ms, 30.0);
    assert_eq!(stats.slowest_query.as_deref(), Some("UPDATE t SET x=1"));
    assert_eq!(stats.by_statement_type.get("SELECT"), Some(&1));
    assert_eq!(stats.by_statement_type.get("DELETE"), Some(&1));
}

#[test]
fn audit_serialize_csv_and_json() {
    let entries = vec![entry("1", "SELECT 'a,b'", 1.0, false)];
    let csv = serialize_audit(&entries, "csv").unwrap();
    assert!(csv.starts_with("id,timestamp,"));
    // the query contains a comma and quote -> must be quoted/escaped
    assert!(csv.contains("\"SELECT 'a,b'\""));

    let json = serialize_audit(&entries, "json").unwrap();
    let parsed: Vec<SqlLogEntry> = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].id, "1");
}

#[test]
fn audit_compaction_preserves_history_with_invalid_utf8_and_quarantines_corrupt_lines() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("audit.jsonl");

    // Write valid entries interspersed with a raw invalid-UTF-8 line and truncated JSON.
    let mut raw = Vec::new();
    for i in 0..5 {
        let line =
            serde_json::to_string(&entry(&format!("v{}", i), "SELECT 1", 1.0, false)).unwrap();
        raw.extend_from_slice(line.as_bytes());
        raw.push(b'\n');
    }
    raw.extend_from_slice(b"\xff\xfe invalid utf8 line\n");
    raw.extend_from_slice(b"{truncated json\n");
    std::fs::write(&file, &raw).unwrap();

    // Even before compaction, loading must recover all 5 valid entries instead of returning empty.
    let loaded_before = load_audit_entries_from(&file);
    assert_eq!(loaded_before.len(), 5);

    // Trigger compaction with a small byte threshold that still fits all 6 valid entries once
    // scaled, or trigger compaction right above current size? Set max_bytes below current size
    // and big enough that target_bytes (3/4 * max_bytes) keeps valid entries.
    // 5 entries * ~260 bytes ~ 1300 bytes; choose max_bytes so current_len > max_bytes.
    let current_len = std::fs::metadata(&file).unwrap().len();
    // Make file exceed max_bytes = 2500 by adding a few more valid entries first.
    for i in 5..12 {
        append_audit_to_with_limits(
            &file,
            &entry(&format!("v{}", i), "SELECT 1", 1.0, false),
            100,
            100_000,
        )
        .unwrap();
    }
    let after_grow = std::fs::metadata(&file).unwrap().len();
    assert!(after_grow > current_len);

    // Now trigger compaction with max_bytes slightly below current file size.
    append_audit_to_with_limits(
        &file,
        &entry("v12", "SELECT 12", 1.0, false),
        100,
        after_grow - 10,
    )
    .unwrap();

    // History must NOT have been wiped down to a single entry!
    let loaded_after = load_audit_entries_from(&file);
    assert!(
        loaded_after.len() >= 5,
        "expected valid history preserved, got {} entries",
        loaded_after.len()
    );
    assert_eq!(loaded_after.last().unwrap().id, "v12");

    // Corrupt and invalid-UTF-8 lines must be quarantined instead of silently dropped.
    let qpath = corrupt_quarantine_path(&file);
    let quarantined = std::fs::read(&qpath).unwrap();
    assert!(quarantined
        .windows(b"\xff\xfe invalid utf8 line".len())
        .any(|w| w == b"\xff\xfe invalid utf8 line"));
    assert!(quarantined
        .windows(b"{truncated json".len())
        .any(|w| w == b"{truncated json"));
}

#[test]
fn audit_compaction_with_long_entries_does_not_rewrite_every_append() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("audit.jsonl");

    // Simulate long entries where `max_entries` (50) entries would vastly exceed `max_bytes` (4096).
    let long_sql = format!("SELECT '{}'", "x".repeat(500));
    let max_entries = 50usize;
    let max_bytes = 4096u64;

    // Append until compaction triggers at least once.
    for i in 0..10 {
        append_audit_to_with_limits(
            &file,
            &entry(&format!("e{}", i), &long_sql, 1.0, false),
            max_entries,
            max_bytes,
        )
        .unwrap();
    }

    // After compaction, the file must have been trimmed down to <= 3/4 * max_bytes
    // (providing headroom so the next append is a pure O(1) append, not a full rewrite).
    let len_after_compact = std::fs::metadata(&file).unwrap().len();
    assert!(
        len_after_compact <= max_bytes,
        "expected compacted file <= {} bytes, got {}",
        max_bytes,
        len_after_compact
    );

    // Record inode (on Unix) and verify the next append does NOT replace the file via compaction.
    #[cfg(unix)]
    let ino_before = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(&file).unwrap().ino()
    };

    // If the last append triggered compaction, the very next append MUST NOT trigger compaction.
    // Force a compaction right now if needed, then verify the subsequent append keeps the same inode.
    let mut compacted = false;
    for i in 10..20 {
        let len_before = std::fs::metadata(&file).unwrap().len();
        append_audit_to_with_limits(
            &file,
            &entry(&format!("e{}", i), &long_sql, 1.0, false),
            max_entries,
            max_bytes,
        )
        .unwrap();
        let len_after = std::fs::metadata(&file).unwrap().len();
        if len_after < len_before {
            compacted = true;
            // Right after compaction, file must be <= 3/4 * max_bytes.
            assert!(
                len_after <= (max_bytes * 3) / 4,
                "compacted len {} exceeded 3/4 target {}",
                len_after,
                (max_bytes * 3) / 4
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let ino_post_compact = std::fs::metadata(&file).unwrap().ino();
                // Next append must NOT compact/replace the file.
                append_audit_to_with_limits(
                    &file,
                    &entry("post-compact", &long_sql, 1.0, false),
                    max_entries,
                    max_bytes,
                )
                .unwrap();
                let ino_next = std::fs::metadata(&file).unwrap().ino();
                assert_eq!(
                    ino_post_compact, ino_next,
                    "subsequent append unexpectedly rewrote the audit file"
                );
            }
            break;
        }
    }
    #[cfg(unix)]
    let _ = ino_before;
    assert!(compacted, "compaction should have triggered during test");
}

#[test]
fn audit_concurrent_appends_and_compaction_preserve_integrity() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("audit.jsonl");

    let threads = 6usize;
    let per_thread = 15usize;
    let mut handles = Vec::new();

    for t in 0..threads {
        let path = file.clone();
        handles.push(std::thread::spawn(move || {
            for i in 0..per_thread {
                // Use a high byte limit so every entry is retained and we verify zero lost appends.
                append_audit_to_with_limits(
                    &path,
                    &entry(&format!("t{}-i{}", t, i), "SELECT 1", 1.0, false),
                    1000,
                    1_000_000,
                )
                .unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let (valid, corrupt) = read_audit_lines_raw(&file).unwrap();
    assert!(
        corrupt.is_empty(),
        "concurrent appends produced corrupt lines"
    );
    assert_eq!(valid.len(), threads * per_thread);
}

#[cfg(unix)]
#[test]
fn audit_file_and_exports_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("audit.jsonl");
    let exports = dir.path().join("exports");

    append_audit_to(&file, &entry("1", "SELECT 1", 1.0, false)).unwrap();
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let csv_path = export_audit_to(&file, &exports, "csv").unwrap();
    assert_eq!(
        std::fs::metadata(&csv_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let json_path = export_audit_to(&file, &exports, "json").unwrap();
    assert_eq!(
        std::fs::metadata(&json_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    clear_audit_at(&file).unwrap();
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn audit_redacts_secrets_conservatively_without_damaging_ordinary_sql() {
    // Credential statements that MUST be redacted:
    let cases = [
        (
            "CREATE USER 'bob'@'localhost' IDENTIFIED BY 's3cr3t!'",
            "CREATE USER 'bob'@'localhost' IDENTIFIED BY '[REDACTED]'",
            "s3cr3t!",
        ),
        (
            "ALTER USER 'bob' IDENTIFIED WITH caching_sha2_password BY 'new\\'pass' REPLACE 'old''pass'",
            "ALTER USER 'bob' IDENTIFIED WITH caching_sha2_password BY '[REDACTED]' REPLACE '[REDACTED]'",
            "new\\'pass",
        ),
        (
            "ALTER ROLE \"admin\" WITH ENCRYPTED PASSWORD 'pg-super-secret' VALID UNTIL '2030-01-01'",
            "ALTER ROLE \"admin\" WITH ENCRYPTED PASSWORD '[REDACTED]' VALID UNTIL '2030-01-01'",
            "pg-super-secret",
        ),
        (
            "CREATE ROLE svc LOGIN PASSWORD $$dollar$secret$$",
            "CREATE ROLE svc LOGIN PASSWORD '[REDACTED]'",
            "dollar$secret",
        ),
        (
            "ALTER ROLE svc PASSWORD E'esc\\'secret'",
            "ALTER ROLE svc PASSWORD '[REDACTED]'",
            "esc\\'secret",
        ),
        (
            "SET PASSWORD FOR 'bob'@'localhost' = 'my-secret'",
            "SET PASSWORD FOR 'bob'@'localhost' = '[REDACTED]'",
            "my-secret",
        ),
        (
            "SET PASSWORD = PASSWORD('fn-secret')",
            "SET PASSWORD = PASSWORD('[REDACTED]')",
            "fn-secret",
        ),
        (
            "GRANT ALL PRIVILEGES ON db.* TO 'bob'@'%' IDENTIFIED BY 'grant-secret'",
            "GRANT ALL PRIVILEGES ON db.* TO 'bob'@'%' IDENTIFIED BY '[REDACTED]'",
            "grant-secret",
        ),
        (
            "PRAGMA key = 'cipher-key'",
            "PRAGMA key = '[REDACTED]'",
            "cipher-key",
        ),
        (
            "SELECT 'C:\\'; ALTER ROLE bob PASSWORD 'multi-secret'; SELECT 2",
            "SELECT 'C:\\'; ALTER ROLE bob PASSWORD '[REDACTED]'; SELECT 2",
            "multi-secret",
        ),
    ];

    for (input, expected, secret) in cases {
        let out = sanitize_sql_for_audit(input);
        assert_eq!(out, expected, "mismatch for input: {}", input);
        assert!(
            !out.contains(secret),
            "secret leaked in output for {}: {}",
            input,
            out
        );
    }

    // Ordinary SQL (including string literals containing credential keywords) MUST NOT be damaged:
    let unchanged = [
        "SELECT 'CREATE USER bob IDENTIFIED BY ''not_a_secret'''",
        "INSERT INTO docs (body) VALUES ('Use ALTER ROLE x PASSWORD ''example'' to rotate')",
        "SELECT * FROM audit_logs WHERE query LIKE '%SET PASSWORD%'",
        "UPDATE users SET password = 'hashed_column_value' WHERE id = 1",
        "ALTER ROLE bob PASSWORD NULL",
        "CREATE USER 'bob'@'localhost' IDENTIFIED BY RANDOM PASSWORD",
        "PRAGMA table_info('users')",
    ];

    for sql in unchanged {
        assert_eq!(
            sanitize_sql_for_audit(sql),
            sql,
            "ordinary SQL was unexpectedly modified: {}",
            sql
        );
    }
}

#[test]
fn audit_truncates_very_large_statements_and_redacts_before_truncating() {
    let huge = format!(
        "CREATE USER 'bob' IDENTIFIED BY 'secret-value-123'; INSERT INTO big VALUES ('{}');",
        "é".repeat(12_000) // 24,000 UTF-8 bytes (> 16 KiB)
    );
    let sanitized = sanitize_sql_for_audit(&huge);
    assert!(sanitized.len() <= sanitize::MAX_AUDIT_QUERY_BYTES);
    assert!(!sanitized.contains("secret-value-123"));
    assert!(sanitized.contains("'[REDACTED]'"));
    assert!(sanitized.contains("[truncated,"));
}

#[test]
fn audit_csv_neutralizes_formula_injection_and_quotes_every_field() {
    let mut evil = entry("id,with,comma", "=CMD|' /C calc'!A0", 1.5, true);
    evil.timestamp = "2026-10-08,10:00".to_string();
    evil.connection_name = Some("+SUM(A1:A2)".to_string());
    evil.environment = Some("@prod".to_string());
    evil.statement_type = Some("-OTHER".to_string());
    evil.error_message = Some("\t=HYPERLINK(\"http://evil\")".to_string());

    let mut spaced = entry("2", "  =1+1", 2.0, false);
    spaced.error_message = Some("\r+2+2".to_string());

    let csv_text = serialize_audit(&[evil, spaced], "csv").unwrap();

    // Parse back with RFC 4180 CSV reader to prove every field is cleanly quoted
    // (including id/timestamp/statement_type containing commas) and formula triggers are neutralized.
    let mut rdr = csv::Reader::from_reader(csv_text.as_bytes());
    let rows: Vec<csv::StringRecord> = rdr.records().map(|r| r.unwrap()).collect();
    assert_eq!(rows.len(), 2);

    let r0 = &rows[0];
    assert_eq!(r0.len(), 9);
    assert_eq!(&r0[0], "id,with,comma");
    assert_eq!(&r0[1], "2026-10-08,10:00");
    assert_eq!(&r0[2], "'+SUM(A1:A2)");
    assert_eq!(&r0[3], "'@prod");
    assert_eq!(&r0[4], "'-OTHER");
    assert_eq!(&r0[5], "1.5");
    assert_eq!(&r0[6], "true");
    assert_eq!(&r0[7], "'\t=HYPERLINK(\"http://evil\")");
    assert_eq!(&r0[8], "'=CMD|' /C calc'!A0");

    let r1 = &rows[1];
    assert_eq!(&r1[7], "'\r+2+2");
    assert_eq!(&r1[8], "'  =1+1");

    // Unsupported export format is rejected.
    assert!(serialize_audit(&[], "xml").is_err());
}

#[test]
fn audit_redacts_mariadb_and_executable_comment_credentials() {
    for sql in [
        "CREATE OR REPLACE USER bob IDENTIFIED BY 's3cret'",
        "ALTER USER IF EXISTS bob IDENTIFIED BY 's3cret'",
        "CREATE USER bob IDENTIFIED VIA mysql_native_password USING 's3cret'",
        "CREATE USER bob IDENTIFIED VIA ed25519 USING PASSWORD('s3cret')",
        "CREATE USER bob IDENTIFIED BY PASSWORD 's3cret'",
        "CREATE USER bob /*!50000 IDENTIFIED BY 's3cret' */",
        "/*!50000 CREATE USER bob IDENTIFIED BY 's3cret' */",
        "SELECT 'it\\'s; x'; ALTER USER bob IDENTIFIED BY 's3cret'",
    ] {
        let out = redact_sql_secrets(sql);
        assert!(!out.contains("s3cret"), "leaked: {sql} -> {out}");
    }
}

#[test]
fn audit_redacts_secret_echoed_by_a_database_error() {
    let mut entry = entry(
        "1",
        "CREATE USER bob IDENTIFIED BY 's3cret' BOGUS",
        1.0,
        true,
    );
    entry.error_message =
        Some("You have an error in your SQL syntax near ''s3cret' BOGUS' at line 1".into());
    let clean = sanitize_entry(&entry);
    assert!(!clean.error_message.unwrap().contains("s3cret"));
}

#[test]
fn audit_redacts_secrets_in_both_backslash_readings_clone_and_do_blocks() {
    for sql in [
        r"ALTER USER u IDENTIFIED BY 'a\'; CREATE USER v IDENTIFIED BY 's3cret'",
        "CLONE INSTANCE FROM 'u'@'h':3306 IDENTIFIED BY 's3cret'",
        "DO $$ BEGIN EXECUTE 'ALTER USER x PASSWORD ''s3cret'''; END $$",
        "DO $$ BEGIN ALTER ROLE x PASSWORD 's3cret'; END $$",
    ] {
        let out = redact_sql_secrets(sql);
        assert!(!out.contains("s3cret"), "leaked: {sql} -> {out}");
    }
    let plain = "DO $$ BEGIN PERFORM 1; END $$";
    assert_eq!(redact_sql_secrets(plain), plain);
}
