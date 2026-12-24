use super::*;
use crate::vault::audit as audit_vault;

#[tokio::test]
async fn audit_service_redacts_and_truncates_in_both_console_and_file() {
    let dir = tempfile::tempdir().unwrap();
    let audit_file = dir.path().join("audit.jsonl");
    let svc = AuditService::for_test(audit_file.clone());

    let secret_queries = [
        "CREATE USER 'alice'@'localhost' IDENTIFIED BY 'top-secret-1'",
        "ALTER ROLE admin WITH PASSWORD 'top-secret-2'",
        "SET PASSWORD FOR 'alice'@'localhost' = 'top-secret-3'",
    ];

    for q in secret_queries {
        svc.record(
            Some("c1".into()),
            Some("Dev".into()),
            Some("local".into()),
            q.to_string(),
            1.2,
            false,
            None,
            None,
        )
        .await;
    }

    // Ordinary query with a literal containing credential keywords stays intact.
    let ordinary = "SELECT 'ALTER ROLE admin PASSWORD ''example''' AS doc";
    svc.record(
        Some("c1".into()),
        Some("Dev".into()),
        Some("local".into()),
        ordinary.to_string(),
        0.5,
        false,
        None,
        None,
    )
    .await;

    // Oversized statement is truncated with a clear marker.
    let huge = format!("INSERT INTO t VALUES ('{}')", "a".repeat(25_000));
    svc.record(
        Some("c1".into()),
        Some("Dev".into()),
        Some("local".into()),
        huge,
        3.0,
        false,
        None,
        None,
    )
    .await;

    assert!(!svc.is_degraded());

    let console = svc.console_entries().await;
    let on_disk = audit_vault::load_audit_entries_from(&audit_file);
    assert_eq!(console.len(), 5);
    assert_eq!(on_disk.len(), 5);

    for list in [&console, &on_disk] {
        for secret in ["top-secret-1", "top-secret-2", "top-secret-3"] {
            assert!(
                list.iter().all(|e| !e.query.contains(secret)),
                "secret {} leaked into audit log",
                secret
            );
        }
        assert!(list[0].query.contains("'[REDACTED]'"));
        assert!(list[1].query.contains("'[REDACTED]'"));
        assert!(list[2].query.contains("'[REDACTED]'"));
        assert_eq!(list[3].query, ordinary);
        assert!(list[4].query.contains("[truncated,"));
        assert!(list[4].query.len() <= 16 * 1024);
    }

    // Verify raw file bytes on disk also contain none of the secrets.
    let raw = std::fs::read_to_string(&audit_file).unwrap();
    for secret in ["top-secret-1", "top-secret-2", "top-secret-3"] {
        assert!(!raw.contains(secret));
    }
}

#[tokio::test]
async fn audit_service_marks_degraded_when_persistence_fails() {
    let dir = tempfile::tempdir().unwrap();
    // Point audit_file at an existing directory so opening it as a file fails.
    let bad_path = dir.path().join("is-a-dir");
    std::fs::create_dir(&bad_path).unwrap();
    let svc = AuditService::for_test(bad_path);

    svc.record(
        Some("c1".into()),
        Some("Dev".into()),
        Some("local".into()),
        "SELECT 1".into(),
        1.0,
        false,
        None,
        None,
    )
    .await;

    assert!(svc.is_degraded());
    assert_eq!(svc.console_entries().await.len(), 1);
}
