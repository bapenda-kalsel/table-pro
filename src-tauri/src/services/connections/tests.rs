use crate::models::{DatabaseDriverType, EnvironmentTag};
use crate::services::connections::ConnectionService;
use crate::vault::credentials::{CredentialStore, MemoryStore};
use std::sync::Arc;

fn sqlite_profile(id: &str, path: &str) -> crate::models::ConnectionProfile {
    crate::models::ConnectionProfile {
        id: id.into(),
        name: format!("Conn {}", id),
        driver: DatabaseDriverType::SQLite,
        environment: EnvironmentTag::Local,
        host: None,
        port: None,
        database: None,
        username: None,
        file_path: Some(path.into()),
        ssl_mode: None,
        ssl_ca_cert_path: None,
        ssh: None,
        created_at: None,
    }
}

fn test_service(dir: &tempfile::TempDir) -> ConnectionService {
    ConnectionService::for_test(
        dir.path().join("connections.json"),
        Arc::new(MemoryStore::new()),
    )
}

#[tokio::test]
async fn connect_sqlite_memory_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let svc = test_service(&dir);
    svc.save_profile(
        sqlite_profile("c1", ":memory:"),
        crate::vault::credentials::SecretIntent::Keep,
    )
    .await
    .unwrap();

    let ms = svc.connect("c1", None).await.unwrap();
    assert!(ms >= 0.0);

    let guard = svc.acquire("c1").await.unwrap();
    let tables = guard.conn.driver.list_tables().await.unwrap();
    assert!(tables.is_empty());
    assert_eq!(guard.conn.connection_name, "Conn c1");
    drop(guard);

    svc.disconnect("c1").await.unwrap();
    // Second disconnect is a no-op.
    svc.disconnect("c1").await.unwrap();
}

#[tokio::test]
async fn acquire_rejects_disconnected_and_closing_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let svc = test_service(&dir);
    svc.save_profile(
        sqlite_profile("c1", ":memory:"),
        crate::vault::credentials::SecretIntent::Keep,
    )
    .await
    .unwrap();

    let err = svc.acquire("c1").await.unwrap_err();
    assert!(matches!(err, crate::errors::AppError::NotConnected { .. }));

    svc.connect("c1", None).await.unwrap();
    svc.disconnect("c1").await.unwrap();
    let err = svc.acquire("c1").await.unwrap_err();
    assert!(matches!(err, crate::errors::AppError::NotConnected { .. }));
}

#[tokio::test]
async fn disconnect_drains_in_flight_operation_before_closing() {
    let dir = tempfile::tempdir().unwrap();
    let svc = test_service(&dir);
    svc.save_profile(
        sqlite_profile("c1", ":memory:"),
        crate::vault::credentials::SecretIntent::Keep,
    )
    .await
    .unwrap();
    svc.connect("c1", None).await.unwrap();

    // Hold a lease, start disconnect on another task — it must wait for
    // the lease to be dropped before completing.
    let guard = svc.acquire("c1").await.unwrap();
    let disconnect = tokio::spawn({
        let svc = svc;
        async move { svc.disconnect("c1").await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!disconnect.is_finished(), "disconnect must wait for ops");
    drop(guard);
    disconnect.await.unwrap().unwrap();
}

#[tokio::test]
async fn unknown_profile_and_tcp_without_tls_fail_typed() {
    let dir = tempfile::tempdir().unwrap();
    let svc = test_service(&dir);

    let err = svc.connect("nope", None).await.unwrap_err();
    assert!(matches!(err, crate::errors::AppError::NotFound { .. }));

    // TCP profile without ssl_mode => tls_config error at validation.
    let mut p = sqlite_profile("c1", ":memory:");
    p.driver = DatabaseDriverType::MySQL;
    p.database = Some("d".into());
    p.username = Some("u".into());
    let err = svc
        .save_profile(p, crate::vault::credentials::SecretIntent::Keep)
        .await
        .unwrap_err();
    assert!(matches!(err, crate::errors::AppError::TlsConfig { .. }));
}

#[tokio::test]
async fn delete_active_profile_is_busy_not_orphaned() {
    let dir = tempfile::tempdir().unwrap();
    let svc = test_service(&dir);
    svc.save_profile(
        sqlite_profile("c1", ":memory:"),
        crate::vault::credentials::SecretIntent::Keep,
    )
    .await
    .unwrap();
    svc.connect("c1", None).await.unwrap();

    let err = svc.delete_profile("c1").await.unwrap_err();
    assert!(matches!(err, crate::errors::AppError::Busy { .. }));

    svc.disconnect("c1").await.unwrap();
    svc.delete_profile("c1").await.unwrap();
}

#[tokio::test]
async fn disconnect_is_bounded_when_operation_never_drains() {
    let dir = tempfile::tempdir().unwrap();
    let svc = test_service(&dir);
    svc.save_profile(
        sqlite_profile("c1", ":memory:"),
        crate::vault::credentials::SecretIntent::Keep,
    )
    .await
    .unwrap();
    svc.connect("c1", None).await.unwrap();

    // The lease stands in for a hung in-flight query: it is intentionally
    // never released before disconnect. The lifecycle must still finish.
    let guard = svc.acquire("c1").await.unwrap();
    let mut disconnect = tokio::spawn({
        let svc = svc;
        async move { svc.disconnect("c1").await }
    });
    let finished = tokio::time::timeout(std::time::Duration::from_secs(2), &mut disconnect).await;
    assert!(
        finished.is_ok(),
        "disconnect stayed blocked behind an undrained operation"
    );
    finished.unwrap().unwrap().unwrap();
    drop(guard);
}

#[tokio::test]
async fn failed_reconnect_keeps_working_old_session() {
    let dir = tempfile::tempdir().unwrap();
    let valid = dir.path().join("valid.db");
    let invalid = dir.path().join("missing-parent").join("invalid.db");
    let svc = test_service(&dir);
    svc.save_profile(
        sqlite_profile("c1", valid.to_str().unwrap()),
        crate::vault::credentials::SecretIntent::Keep,
    )
    .await
    .unwrap();
    svc.connect("c1", None).await.unwrap();

    {
        let guard = svc.acquire("c1").await.unwrap();
        guard
            .conn
            .driver
            .execute_query("CREATE TABLE survivor (id INTEGER)")
            .await
            .unwrap();
    }
    let old_generation = svc.acquire("c1").await.unwrap().conn.generation;

    // Same profile id, now pointing at a path whose parent directory does
    // not exist. Building the replacement must fail before the old session
    // is touched.
    svc.save_profile(
        sqlite_profile("c1", invalid.to_str().unwrap()),
        crate::vault::credentials::SecretIntent::Keep,
    )
    .await
    .unwrap();
    assert!(svc.connect("c1", None).await.is_err());

    let guard = svc
        .acquire("c1")
        .await
        .expect("failed reconnect must not remove the working session");
    assert_eq!(guard.conn.generation, old_generation);
    let rows = guard
        .conn
        .driver
        .execute_query("SELECT COUNT(*) AS n FROM survivor")
        .await
        .unwrap();
    assert_eq!(rows.rows[0][0], serde_json::json!(0));
}

#[tokio::test]
async fn credential_intent_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let creds = Arc::new(MemoryStore::new());
    let svc = ConnectionService::for_test(dir.path().join("connections.json"), creds.clone());
    svc.save_profile(
        sqlite_profile("c1", ":memory:"),
        crate::vault::credentials::SecretIntent::Set("pw123".into()),
    )
    .await
    .unwrap();
    assert_eq!(creds.get("c1").unwrap(), Some("pw123".to_string()));

    creds.delete("c1").unwrap();
    assert_eq!(creds.get("c1").unwrap(), None);
}

async fn connected(dir: &tempfile::TempDir) -> ConnectionService {
    let svc = test_service(dir);
    svc.save_profile(
        sqlite_profile("c1", ":memory:"),
        crate::vault::credentials::SecretIntent::Keep,
    )
    .await
    .unwrap();
    svc.connect("c1", None).await.unwrap();
    svc
}

#[tokio::test]
async fn slow_operation_survives_disconnect_and_blocks_deletion_until_done() {
    let dir = tempfile::tempdir().unwrap();
    let svc = connected(&dir).await;
    let guard = svc.acquire("c1").await.unwrap();
    svc.disconnect("c1").await.unwrap();

    guard
        .conn
        .driver
        .execute_query("SELECT 1")
        .await
        .expect("a running operation must keep its pool after disconnect gives up waiting");
    let err = svc.delete_profile("c1").await.unwrap_err();
    assert!(matches!(err, crate::errors::AppError::Busy { .. }));

    let driver = guard.conn.driver.clone();
    drop(guard);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(
        driver.execute_query("SELECT 1").await.is_err(),
        "the pool must close once the operation has finished"
    );
    svc.delete_profile("c1").await.unwrap();
}

/// A profile whose server accepts the TCP connection but never answers.
async fn save_hanging_profile(svc: &ConnectionService) -> tokio::net::TcpListener {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut p = sqlite_profile("slow", "");
    p.driver = DatabaseDriverType::MySQL;
    p.host = Some("127.0.0.1".into());
    p.port = Some(listener.local_addr().unwrap().port());
    p.database = Some("d".into());
    p.username = Some("u".into());
    p.ssl_mode = Some("disabled".into());
    svc.save_profile(p, crate::vault::credentials::SecretIntent::Keep)
        .await
        .unwrap();
    listener
}

#[tokio::test]
async fn slow_connect_does_not_block_other_profiles_and_cannot_be_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Arc::new(connected(&dir).await);
    let _listener = save_hanging_profile(&svc).await;
    let slow = tokio::spawn({
        let svc = svc.clone();
        async move { svc.connect("slow", None).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!slow.is_finished());

    tokio::time::timeout(std::time::Duration::from_secs(1), svc.connect("c1", None))
        .await
        .expect("an unrelated profile must not wait for a slow server")
        .unwrap();
    let err = svc.delete_profile("slow").await.unwrap_err();
    assert!(matches!(err, crate::errors::AppError::Busy { .. }));
    slow.abort();
}
