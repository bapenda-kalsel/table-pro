use super::*;
use crate::vault::credentials::MemoryStore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn spawn_mock_server(
    response: String,
    delay: Duration,
) -> (String, tokio::task::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut req_buf = vec![0u8; 16 * 1024];
        let n = socket.read(&mut req_buf).await.unwrap_or(0);
        let captured = String::from_utf8_lossy(&req_buf[..n]).to_string();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let _ = socket.write_all(response.as_bytes()).await;
        let _ = socket.shutdown().await;
        captured
    });
    (format!("http://127.0.0.1:{}", addr.port()), handle)
}

#[test]
fn provider_parse_and_defaults() {
    assert_eq!(AiProvider::parse("openai"), Some(AiProvider::Openai));
    assert_eq!(AiProvider::parse("anthropic"), Some(AiProvider::Anthropic));
    assert_eq!(AiProvider::parse("gemini"), Some(AiProvider::Gemini));
    assert_eq!(AiProvider::parse("bogus"), None);
    assert_eq!(AiProvider::Openai.key_account(), "ai:openai");
}

#[test]
fn extract_sql_strips_fences_and_prose() {
    assert_eq!(extract_sql("SELECT 1"), "SELECT 1");
    assert_eq!(extract_sql("```sql\nSELECT 1;\n```"), "SELECT 1;");
    assert_eq!(extract_sql("```SQL\r\nSELECT 1;\r\n```"), "SELECT 1;");
    assert_eq!(
        extract_sql("```postgresql\nSELECT id FROM users;\n```"),
        "SELECT id FROM users;"
    );
    assert_eq!(
        extract_sql("Here is the query:\n```\nSELECT 2;\n```\nDone."),
        "SELECT 2;"
    );
    assert_eq!(extract_sql("```sql\nSELECT 3;"), "SELECT 3;");
}

#[test]
fn schema_context_is_bounded() {
    let col = |name: &str, pk: bool| TableColumnMetadata {
        name: name.into(),
        data_type: "TEXT".into(),
        is_nullable: true,
        is_primary_key: pk,
        default_value: None,
        comment: None,
    };
    let tables: Vec<(String, Vec<TableColumnMetadata>)> = (0..5)
        .map(|i| (format!("t{}", i), vec![col("id", true), col("name", false)]))
        .collect();
    let ctx = schema_context(&tables, 3);
    assert!(ctx.contains("t0("));
    assert!(ctx.contains("id TEXT PK"));
    assert!(ctx.contains("t2("));
    assert!(!ctx.contains("t3("));
    assert!(ctx.contains("2 more tables"));
}

#[tokio::test]
async fn save_config_never_returns_the_key_and_clears_whitespace_key() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("ai.json");
    let creds = Arc::new(MemoryStore::new());
    let svc = AiService::for_test(cfg_path.clone(), creds.clone());

    let view = svc
        .save_config(
            "openai".into(),
            "gpt-4o-mini".into(),
            Some("https://api.openai.com/v1/".into()),
            Some("  sk-secret-123  ".into()),
        )
        .await
        .unwrap();
    assert!(view.has_key);
    assert!(view.configured);
    assert_eq!(view.base_url.as_deref(), Some("https://api.openai.com/v1"));
    assert_eq!(
        creds.get("ai:openai").unwrap().as_deref(),
        Some("sk-secret-123")
    );

    // Persisted JSON file must never contain the API key.
    let on_disk = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(!on_disk.contains("sk-secret-123"));

    // Whitespace-only api_key must clear the stored key instead of storing empty string.
    let cleared = svc
        .save_config(
            "openai".into(),
            "gpt-4o-mini".into(),
            None,
            Some("   ".into()),
        )
        .await
        .unwrap();
    assert!(!cleared.has_key);
    assert!(!cleared.configured);
    assert_eq!(creds.get("ai:openai").unwrap(), None);
}

#[tokio::test]
async fn rejects_plain_http_for_remote_hosts_and_allows_loopback() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("ai.json");
    let creds = Arc::new(MemoryStore::new());
    let svc = AiService::for_test(cfg_path.clone(), creds.clone());

    for bad in [
        "http://api.openai.com/v1",
        "http://10.0.0.5:8080/v1",
        "http://localhost.evil.com/v1",
        "ftp://api.openai.com/v1",
        "https://user:pass@api.openai.com/v1",
        "https://api.openai.com/v1?api_key=sk-leak",
        "https://api.openai.com/v1#frag",
    ] {
        let err = svc
            .save_config(
                "openai".into(),
                "gpt-4o-mini".into(),
                Some(bad.into()),
                Some("sk-test".into()),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, AppError::Validation { .. }),
            "expected Validation for '{}', got {:?}",
            bad,
            err
        );
    }

    for good in [
        "https://api.openai.com/v1",
        "http://localhost:11434/v1",
        "http://127.0.0.1:11434/v1",
        "http://[::1]:11434/v1",
    ] {
        svc.save_config(
            "openai".into(),
            "gpt-4o-mini".into(),
            Some(good.into()),
            Some("sk-test".into()),
        )
        .await
        .unwrap_or_else(|e| panic!("expected '{}' to be allowed, got {:?}", good, e));
    }

    // Defense-in-depth: hand-edited ai.json with plain HTTP remote host is rejected at call time too.
    std::fs::write(
        &cfg_path,
        r#"{"provider":"openai","model":"gpt-4o-mini","baseUrl":"http://evil.example/v1"}"#,
    )
    .unwrap();
    let err = svc
        .generate_sql(
            &DatabaseDriverType::SQLite,
            "users(id INT)",
            "list users",
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, AppError::Validation { .. }));
}

#[tokio::test]
async fn rejects_gemini_model_url_injection() {
    let dir = tempfile::tempdir().unwrap();
    let svc = AiService::for_test(dir.path().join("ai.json"), Arc::new(MemoryStore::new()));

    for bad in ["gemini-2.0-flash?key=leak", "../evil", "foo/bar"] {
        let err = svc
            .save_config("gemini".into(), bad.into(), None, None)
            .await
            .unwrap_err();
        assert!(matches!(err, AppError::Validation { .. }));
    }

    // OpenAI-compatible providers legitimately allow provider-prefixed model IDs like OpenRouter.
    svc.save_config("openai".into(), "openai/gpt-4o-mini".into(), None, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn http_errors_and_malformed_json_never_leak_key_or_body() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("ai.json");
    let creds = Arc::new(MemoryStore::new());
    let secret_key = "sk-super-secret-do-not-leak";
    let svc = AiService::for_test(cfg_path, creds);

    // 1. 500 error with sensitive body echoing the key
    let body_500 = format!("INTERNAL_TRACE_BODY {}", secret_key);
    let resp_500 = format!(
        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body_500.len(),
        body_500
    );
    let (base_url, handle) = spawn_mock_server(resp_500, Duration::ZERO).await;
    svc.save_config(
        "openai".into(),
        "gpt-4o-mini".into(),
        Some(base_url),
        Some(secret_key.into()),
    )
    .await
    .unwrap();
    let err = svc
        .generate_sql(&DatabaseDriverType::SQLite, "t(id INT)", "select all", None)
        .await
        .unwrap_err();
    let _ = handle.await;
    let msg = err.message();
    assert!(!msg.contains(secret_key));
    assert!(!msg.contains("INTERNAL_TRACE_BODY"));

    // 2. 200 OK with malformed JSON echoing the key
    let bad_json = format!("not-json {}", secret_key);
    let resp_bad = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        bad_json.len(),
        bad_json
    );
    let (base_url, handle) = spawn_mock_server(resp_bad, Duration::ZERO).await;
    svc.save_config("openai".into(), "gpt-4o-mini".into(), Some(base_url), None)
        .await
        .unwrap();
    let err = svc
        .generate_sql(&DatabaseDriverType::SQLite, "t(id INT)", "select all", None)
        .await
        .unwrap_err();
    let _ = handle.await;
    let msg = err.message();
    assert!(!msg.contains(secret_key));
    assert!(!msg.contains("not-json"));
}

#[tokio::test]
async fn timeout_returns_typed_timeout_error() {
    let dir = tempfile::tempdir().unwrap();
    let svc = AiService::for_test_with_timeout(
        dir.path().join("ai.json"),
        Arc::new(MemoryStore::new()),
        Duration::from_millis(150),
    );
    let (base_url, _handle) = spawn_mock_server(
        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".into(),
        Duration::from_secs(2),
    )
    .await;
    svc.save_config(
        "openai".into(),
        "gpt-4o-mini".into(),
        Some(base_url),
        Some("sk-test".into()),
    )
    .await
    .unwrap();

    let err = svc
        .generate_sql(&DatabaseDriverType::SQLite, "t(id INT)", "select all", None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, AppError::Timeout { .. }),
        "expected Timeout error, got {:?}",
        err
    );
}

#[tokio::test]
async fn rejects_http_redirects_and_oversized_or_empty_responses() {
    let dir = tempfile::tempdir().unwrap();
    let svc = AiService::for_test(dir.path().join("ai.json"), Arc::new(MemoryStore::new()));

    // 1. 302 redirect must NOT be followed
    let redirect_resp =
        "HTTP/1.1 302 Found\r\nLocation: http://evil.example/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            .to_string();
    let (base_url, handle) = spawn_mock_server(redirect_resp, Duration::ZERO).await;
    svc.save_config(
        "openai".into(),
        "gpt-4o-mini".into(),
        Some(base_url),
        Some("sk-test".into()),
    )
    .await
    .unwrap();
    let err = svc
        .generate_sql(&DatabaseDriverType::SQLite, "t(id INT)", "select all", None)
        .await
        .unwrap_err();
    let _ = handle.await;
    assert!(err.message().contains("redirect"));

    // 2. Oversized response (> 1 MiB) rejected
    let huge_body = "x".repeat(MAX_AI_RESPONSE_BYTES + 128);
    let huge_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        huge_body.len(),
        huge_body
    );
    let (base_url, handle) = spawn_mock_server(huge_resp, Duration::ZERO).await;
    svc.save_config("openai".into(), "gpt-4o-mini".into(), Some(base_url), None)
        .await
        .unwrap();
    let err = svc
        .generate_sql(&DatabaseDriverType::SQLite, "t(id INT)", "select all", None)
        .await
        .unwrap_err();
    let _ = handle.await;
    assert!(err.message().contains("maximum allowed size"));

    // 3. Empty/whitespace model content rejected
    let empty_json = r#"{"choices":[{"message":{"content":"   "}}]}"#;
    let empty_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        empty_json.len(),
        empty_json
    );
    let (base_url, handle) = spawn_mock_server(empty_resp, Duration::ZERO).await;
    svc.save_config("openai".into(), "gpt-4o-mini".into(), Some(base_url), None)
        .await
        .unwrap();
    let err = svc
        .generate_sql(&DatabaseDriverType::SQLite, "t(id INT)", "select all", None)
        .await
        .unwrap_err();
    let _ = handle.await;
    assert!(matches!(err, AppError::Internal { .. }));
}

#[tokio::test]
async fn generate_sql_redacts_secrets_in_current_sql_before_sending() {
    let dir = tempfile::tempdir().unwrap();
    let svc = AiService::for_test(dir.path().join("ai.json"), Arc::new(MemoryStore::new()));

    let ok_json = r#"{"choices":[{"message":{"content":"```sql\nSELECT 1;\n```"}}]}"#;
    let ok_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        ok_json.len(),
        ok_json
    );
    let (base_url, handle) = spawn_mock_server(ok_resp, Duration::ZERO).await;
    svc.save_config(
        "openai".into(),
        "gpt-4o-mini".into(),
        Some(base_url),
        Some("sk-test".into()),
    )
    .await
    .unwrap();

    let sql = svc
        .generate_sql(
            &DatabaseDriverType::PostgreSQL,
            "users(id INT PK)",
            "fix syntax",
            Some("ALTER ROLE admin WITH PASSWORD 'never-send-to-ai'"),
        )
        .await
        .unwrap();
    let captured_req = handle.await.unwrap();

    assert_eq!(sql, "SELECT 1;");
    assert!(
        !captured_req.contains("never-send-to-ai"),
        "secret from current_sql was sent to AI provider"
    );
    assert!(captured_req.contains("[REDACTED]"));
}

#[tokio::test]
async fn anthropic_and_gemini_response_extraction_handles_valid_and_malformed_shapes() {
    let dir = tempfile::tempdir().unwrap();
    let svc = AiService::for_test(dir.path().join("ai.json"), Arc::new(MemoryStore::new()));

    // Anthropic: thinking block followed by text block.
    let anthropic_body =
        r#"{"content":[{"type":"thinking","thinking":"..."},{"type":"text","text":"SELECT 42;"}]}"#;
    let anthropic_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        anthropic_body.len(),
        anthropic_body
    );
    let (base_url, handle) = spawn_mock_server(anthropic_resp, Duration::ZERO).await;
    svc.save_config(
        "anthropic".into(),
        "claude-haiku-4-5".into(),
        Some(base_url),
        Some("sk-ant-test".into()),
    )
    .await
    .unwrap();
    let sql = svc
        .generate_sql(&DatabaseDriverType::SQLite, "t(id INT)", "get 42", None)
        .await
        .unwrap();
    let _ = handle.await;
    assert_eq!(sql, "SELECT 42;");

    // Gemini: valid candidate parts.
    let gemini_body =
        r#"{"candidates":[{"content":{"parts":[{"text":"```SQL\nSELECT 99;\n```"}]}}]}"#;
    let gemini_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        gemini_body.len(),
        gemini_body
    );
    let (base_url, handle) = spawn_mock_server(gemini_resp, Duration::ZERO).await;
    svc.save_config(
        "gemini".into(),
        "gemini-2.0-flash".into(),
        Some(base_url),
        Some("AIza-test".into()),
    )
    .await
    .unwrap();
    let sql = svc
        .generate_sql(&DatabaseDriverType::MySQL, "t(id INT)", "get 99", None)
        .await
        .unwrap();
    let _ = handle.await;
    assert_eq!(sql, "SELECT 99;");

    // Gemini: malformed missing candidates returns clean error.
    let bad_gemini = r#"{"candidates":[]}"#;
    let bad_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        bad_gemini.len(),
        bad_gemini
    );
    let (base_url, handle) = spawn_mock_server(bad_resp, Duration::ZERO).await;
    svc.save_config(
        "gemini".into(),
        "gemini-2.0-flash".into(),
        Some(base_url),
        None,
    )
    .await
    .unwrap();
    let err = svc
        .generate_sql(&DatabaseDriverType::MySQL, "t(id INT)", "get 99", None)
        .await
        .unwrap_err();
    let _ = handle.await;
    assert!(matches!(err, AppError::Internal { .. }));
}
