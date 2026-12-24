//! AI SQL assistant — multi-provider (OpenAI-compatible, Anthropic,
//! Gemini). Users bring their own API key; keys live in the OS keychain
//! via `CredentialStore` under `ai:<provider>`, while non-secret config
//! (provider, model, base_url) is a JSON file in the vault dir.
//!
//! Security & reliability guarantees:
//! - The service only *suggests* SQL — it never executes it. Generated SQL
//!   goes through the same editor/preview/production-guard path as
//!   hand-written SQL, so the AI cannot bypass safety checks.
//! - Plain `http://` endpoints are only permitted for loopback hosts
//!   (`localhost`, `127.0.0.0/8`, `::1`); remote hosts must use `https://`.
//! - HTTP redirects are disabled so requests cannot be downgraded to HTTP
//!   or redirected to unintended hosts with the API key attached.
//! - Response bodies are size-bounded and never echoed into error messages;
//!   API keys are never persisted in JSON or surfaced in errors.
//! - Note: invoking AI sends bounded schema metadata (table/column names
//!   and types, never row data), the user's prompt, and redacted
//!   `current_sql` to the configured provider endpoint.

use crate::errors::{AppError, AppResult};
use crate::models::{DatabaseDriverType, TableColumnMetadata};
use crate::vault;
use crate::vault::audit::{redact_sql_secrets, truncate_with_marker};
use crate::vault::credentials::{CredentialStore, KeychainStore};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Maximum AI HTTP response body accepted into memory (1 MiB).
const MAX_AI_RESPONSE_BYTES: usize = 1024 * 1024;
/// Maximum user prompt size sent to the provider (16 KiB).
const MAX_AI_PROMPT_BYTES: usize = 16 * 1024;
/// Maximum `current_sql` context size sent to the provider (32 KiB).
const MAX_AI_CURRENT_SQL_BYTES: usize = 32 * 1024;
/// Default request timeout for external AI calls.
const DEFAULT_AI_TIMEOUT: Duration = Duration::from_secs(45);
/// Default TCP/TLS connect timeout for external AI calls.
const DEFAULT_AI_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AiProvider {
    Openai,
    Anthropic,
    Gemini,
}

impl AiProvider {
    pub fn key_account(&self) -> String {
        format!("ai:{}", self.as_str())
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
        }
    }
    pub fn default_model(&self) -> &'static str {
        match self {
            Self::Openai => "gpt-4o-mini",
            Self::Anthropic => "claude-haiku-4-5",
            Self::Gemini => "gemini-2.0-flash",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "openai" => Some(Self::Openai),
            "anthropic" => Some(Self::Anthropic),
            "gemini" => Some(Self::Gemini),
            _ => None,
        }
    }
}

/// Non-secret config persisted to `~/.tablepro/ai.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct AiFileConfig {
    provider: String,
    model: String,
    base_url: Option<String>,
}

impl Default for AiFileConfig {
    fn default() -> Self {
        Self {
            provider: "openai".into(),
            model: AiProvider::Openai.default_model().into(),
            base_url: None,
        }
    }
}

/// Config surface returned to the frontend — never includes the key.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AiConfigView {
    pub provider: String,
    pub model: String,
    pub base_url: Option<String>,
    pub has_key: bool,
    pub configured: bool,
}

pub struct AiService {
    http: reqwest::Client,
    credentials: Arc<dyn CredentialStore>,
    config_file: PathBuf,
}

fn build_http_client(timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(DEFAULT_AI_CONNECT_TIMEOUT.min(timeout))
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("reqwest client")
}

impl AiService {
    pub fn new() -> Self {
        Self {
            http: build_http_client(DEFAULT_AI_TIMEOUT),
            credentials: Arc::new(KeychainStore::new()),
            config_file: vault::file_in_config_dir("ai.json"),
        }
    }

    #[cfg(test)]
    pub fn for_test(config_file: PathBuf, credentials: Arc<dyn CredentialStore>) -> Self {
        Self::for_test_with_timeout(config_file, credentials, Duration::from_secs(5))
    }

    #[cfg(test)]
    pub fn for_test_with_timeout(
        config_file: PathBuf,
        credentials: Arc<dyn CredentialStore>,
        timeout: Duration,
    ) -> Self {
        Self {
            http: build_http_client(timeout),
            credentials,
            config_file,
        }
    }

    async fn read_config(&self) -> AppResult<AiFileConfig> {
        let path = self.config_file.clone();
        tokio::task::spawn_blocking(move || {
            Ok(vault::json_file::load_doc(&path)?.unwrap_or_default())
        })
        .await
        .map_err(|e| AppError::internal(format!("AI config task failed: {}", e)))?
    }

    async fn write_config(&self, cfg: AiFileConfig) -> AppResult<()> {
        let path = self.config_file.clone();
        tokio::task::spawn_blocking(move || {
            vault::json_file::with_file_lock(&path, true, || {
                vault::json_file::write_doc_atomic(&path, &cfg)
            })
        })
        .await
        .map_err(|e| AppError::internal(format!("AI config task failed: {}", e)))?
    }

    async fn get_credential(&self, account: String) -> AppResult<Option<String>> {
        let creds = self.credentials.clone();
        tokio::task::spawn_blocking(move || creds.get(&account))
            .await
            .map_err(|e| AppError::internal(format!("AI credential task failed: {}", e)))?
    }

    async fn set_credential(&self, account: String, secret: String) -> AppResult<()> {
        let creds = self.credentials.clone();
        tokio::task::spawn_blocking(move || creds.set(&account, &secret))
            .await
            .map_err(|e| AppError::internal(format!("AI credential task failed: {}", e)))?
    }

    async fn delete_credential(&self, account: String) -> AppResult<()> {
        let creds = self.credentials.clone();
        tokio::task::spawn_blocking(move || creds.delete(&account))
            .await
            .map_err(|e| AppError::internal(format!("AI credential task failed: {}", e)))?
    }

    pub async fn get_config(&self) -> AppResult<AiConfigView> {
        let cfg = self.read_config().await?;
        let provider = AiProvider::parse(&cfg.provider).ok_or_else(|| {
            AppError::validation(format!("Unknown AI provider '{}'", cfg.provider))
        })?;
        let has_key = self
            .get_credential(provider.key_account())
            .await?
            .map(|k| !k.trim().is_empty())
            .unwrap_or(false);
        Ok(AiConfigView {
            provider: cfg.provider,
            model: cfg.model,
            base_url: cfg.base_url,
            has_key,
            configured: has_key,
        })
    }

    /// Save provider/model/base_url; `api_key` of `Some("")` (or whitespace)
    /// clears the stored key, `Some(key)` replaces it, `None` leaves it alone.
    pub async fn save_config(
        &self,
        provider: String,
        model: String,
        base_url: Option<String>,
        api_key: Option<String>,
    ) -> AppResult<AiConfigView> {
        let parsed = AiProvider::parse(&provider)
            .ok_or_else(|| AppError::validation(format!("Unknown AI provider '{}'", provider)))?;
        let validated_model = validate_model(&parsed, &model)?;
        let validated_base_url = match base_url.filter(|u| !u.trim().is_empty()) {
            Some(raw) => Some(validate_base_url(&raw)?),
            None => None,
        };

        self.write_config(AiFileConfig {
            provider: provider.clone(),
            model: validated_model,
            base_url: validated_base_url,
        })
        .await?;

        if let Some(key) = api_key {
            let trimmed = key.trim();
            if trimmed.is_empty() {
                self.delete_credential(parsed.key_account()).await?;
            } else {
                self.set_credential(parsed.key_account(), trimmed.to_string())
                    .await?;
            }
        }
        self.get_config().await
    }

    /// Ask the configured provider for SQL given the schema context and a
    /// natural-language request. Never sends credentials or row data; redacts
    /// SQL credential literals from `current_sql` before transmission.
    pub async fn generate_sql(
        &self,
        engine: &DatabaseDriverType,
        schema_text: &str,
        prompt: &str,
        current_sql: Option<&str>,
    ) -> AppResult<String> {
        let prompt = prompt.trim();
        if prompt.is_empty() {
            return Err(AppError::validation("Describe what the SQL should do"));
        }
        if prompt.len() > MAX_AI_PROMPT_BYTES {
            return Err(AppError::validation(format!(
                "AI prompt exceeds the {} byte limit",
                MAX_AI_PROMPT_BYTES
            )));
        }

        let cfg = self.read_config().await?;
        let provider = AiProvider::parse(&cfg.provider).ok_or_else(|| {
            AppError::validation(format!("Unknown AI provider '{}'", cfg.provider))
        })?;
        let validated_model = validate_model(&provider, &cfg.model)?;
        let validated_base_url = match cfg.base_url.as_deref().filter(|u| !u.trim().is_empty()) {
            Some(raw) => Some(validate_base_url(raw)?),
            None => None,
        };
        let effective_cfg = AiFileConfig {
            provider: cfg.provider,
            model: validated_model,
            base_url: validated_base_url,
        };

        let key = self
            .get_credential(provider.key_account())
            .await?
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .ok_or_else(|| {
                AppError::validation(format!(
                    "No API key stored for {} — open AI settings and add your key.",
                    provider.as_str()
                ))
            })?;

        let dialect = match engine {
            DatabaseDriverType::SQLite => "SQLite",
            DatabaseDriverType::MySQL => "MySQL",
            DatabaseDriverType::PostgreSQL => "PostgreSQL",
        };
        let system = format!(
            "You are a senior {} expert embedded in a database client. \
             Output ONLY the raw SQL statement(s) answering the request — \
             no explanation, no markdown fences, no comments. \
             Use identifiers exactly as shown in the schema.",
            dialect
        );
        let mut user = format!("SCHEMA:\n{}\n\nREQUEST: {}", schema_text, prompt);
        if let Some(cur) = current_sql.filter(|s| !s.trim().is_empty()) {
            let safe_cur = truncate_with_marker(&redact_sql_secrets(cur), MAX_AI_CURRENT_SQL_BYTES);
            user.push_str(&format!(
                "\n\nCURRENT SQL (fix or improve it if the request refers to it):\n{}",
                safe_cur
            ));
        }

        let raw = self
            .call_provider(&provider, &effective_cfg, &key, &system, &user)
            .await?;
        let sql = extract_sql(&raw);
        if sql.trim().is_empty() {
            return Err(AppError::internal("Empty response from AI provider"));
        }
        Ok(sql)
    }

    async fn call_provider(
        &self,
        provider: &AiProvider,
        cfg: &AiFileConfig,
        key: &str,
        system: &str,
        user: &str,
    ) -> AppResult<String> {
        let name = provider.as_str();
        match provider {
            AiProvider::Openai => {
                let base = cfg
                    .base_url
                    .as_deref()
                    .unwrap_or("https://api.openai.com/v1");
                let body = serde_json::json!({
                    "model": cfg.model,
                    "messages": [
                        { "role": "system", "content": system },
                        { "role": "user", "content": user }
                    ],
                    "temperature": 0.1
                });
                let resp = self
                    .http
                    .post(format!("{}/chat/completions", base.trim_end_matches('/')))
                    .bearer_auth(key)
                    .json(&body)
                    .send()
                    .await
                    .map_err(|e| format_transport_error(name, &e, key))?;
                let resp = provider_error_if_any(resp, name)?;
                let resp = read_bounded_json(resp, name, key).await?;
                extract_openai_text(&resp)
                    .ok_or_else(|| AppError::internal("Empty response from AI provider"))
            }
            AiProvider::Anthropic => {
                let base = cfg
                    .base_url
                    .as_deref()
                    .unwrap_or("https://api.anthropic.com/v1");
                let body = serde_json::json!({
                    "model": cfg.model,
                    "max_tokens": 1024,
                    "system": system,
                    "messages": [{ "role": "user", "content": user }]
                });
                let resp = self
                    .http
                    .post(format!("{}/messages", base.trim_end_matches('/')))
                    .header("x-api-key", key)
                    .header("anthropic-version", "2023-06-01")
                    .json(&body)
                    .send()
                    .await
                    .map_err(|e| format_transport_error(name, &e, key))?;
                let resp = provider_error_if_any(resp, name)?;
                let resp = read_bounded_json(resp, name, key).await?;
                extract_anthropic_text(&resp)
                    .ok_or_else(|| AppError::internal("Empty response from AI provider"))
            }
            AiProvider::Gemini => {
                let base = cfg
                    .base_url
                    .as_deref()
                    .unwrap_or("https://generativelanguage.googleapis.com/v1beta");
                let body = serde_json::json!({
                    "system_instruction": { "parts": [{ "text": system }] },
                    "contents": [{ "role": "user", "parts": [{ "text": user }] }],
                    "generationConfig": { "temperature": 0.1 }
                });
                let resp = self
                    .http
                    .post(format!(
                        "{}/models/{}:generateContent",
                        base.trim_end_matches('/'),
                        cfg.model
                    ))
                    .header("x-goog-api-key", key)
                    .json(&body)
                    .send()
                    .await
                    .map_err(|e| format_transport_error(name, &e, key))?;
                let resp = provider_error_if_any(resp, name)?;
                let resp = read_bounded_json(resp, name, key).await?;
                extract_gemini_text(&resp)
                    .ok_or_else(|| AppError::internal("Empty response from AI provider"))
            }
        }
    }
}

impl Default for AiService {
    fn default() -> Self {
        Self::new()
    }
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    matches!(bare.parse::<IpAddr>(), Ok(ip) if ip.is_loopback())
}

/// Validate a custom AI base URL:
/// - `https://` is required for all non-loopback hosts.
/// - `http://` is permitted only for loopback hosts (`localhost`, `127.0.0.0/8`, `::1`).
/// - Embedded credentials, query strings, and fragments are rejected.
pub fn validate_base_url(raw: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    let url = reqwest::Url::parse(trimmed)
        .map_err(|_| AppError::validation("AI base URL is not a valid URL"))?;

    if !url.username().is_empty() || url.password().is_some() {
        return Err(AppError::validation(
            "AI base URL must not contain embedded credentials",
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(AppError::validation(
            "AI base URL must not contain a query string or fragment",
        ));
    }

    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| AppError::validation("AI base URL must include a host"))?;

    match url.scheme() {
        "https" => {}
        "http" => {
            if !is_loopback_host(host) {
                return Err(AppError::validation(
                    "Plain HTTP AI endpoints are only allowed for localhost/loopback addresses; use https:// for remote hosts.",
                ));
            }
        }
        _ => {
            return Err(AppError::validation(
                "AI base URL must use https:// (or http:// for localhost)",
            ));
        }
    }

    Ok(trimmed.trim_end_matches('/').to_string())
}

fn validate_model(provider: &AiProvider, raw: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::validation("Model name is required"));
    }
    if trimmed.len() > 200 {
        return Err(AppError::validation("Model name is too long"));
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(AppError::validation(
            "Model name must not contain whitespace or control characters",
        ));
    }
    if *provider == AiProvider::Gemini
        && (trimmed.contains("..")
            || !trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
    {
        return Err(AppError::validation(
            "Gemini model name contains invalid URL path characters",
        ));
    }
    Ok(trimmed.to_string())
}

fn scrub_secret(msg: &str, key: &str) -> String {
    if !key.is_empty() && msg.contains(key) {
        msg.replace(key, "[REDACTED]")
    } else {
        msg.to_string()
    }
}

fn format_transport_error(provider: &str, err: &reqwest::Error, key: &str) -> AppError {
    if err.is_timeout() {
        return AppError::timeout(format!("{} request timed out", provider));
    }
    let without_url = err.to_string();
    // Strip any URL portion if reqwest includes `for url (...)` and scrub the key.
    let safe_msg = match without_url.find(" for url (") {
        Some(idx) => &without_url[..idx],
        None => &without_url,
    };
    AppError::connection(format!(
        "{} request failed: {}",
        provider,
        scrub_secret(safe_msg, key)
    ))
}

/// Surface a provider's HTTP error status without leaking response bodies or keys.
fn provider_error_if_any(resp: reqwest::Response, provider: &str) -> AppResult<reqwest::Response> {
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status().as_u16();
    Err(match status {
        300..=399 => AppError::connection(format!(
            "{} endpoint returned an unexpected redirect (HTTP {})",
            provider, status
        )),
        401 | 403 => AppError::credential_unavailable(format!(
            "{} rejected the API key ({}). Check the key in AI settings.",
            provider, status
        )),
        429 => AppError::validation(format!(
            "{} rate limit reached — wait a moment and try again.",
            provider
        )),
        _ => AppError::connection(format!("{} API error: HTTP {}", provider, status)),
    })
}

async fn read_bounded_json(
    mut resp: reqwest::Response,
    provider: &str,
    key: &str,
) -> AppResult<serde_json::Value> {
    if resp
        .content_length()
        .is_some_and(|n| n > MAX_AI_RESPONSE_BYTES as u64)
    {
        return Err(AppError::connection(format!(
            "{} response exceeded maximum allowed size",
            provider
        )));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format_transport_error(provider, &e, key))?
    {
        if buf.len().saturating_add(chunk.len()) > MAX_AI_RESPONSE_BYTES {
            return Err(AppError::connection(format!(
                "{} response exceeded maximum allowed size",
                provider
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&buf)
        .map_err(|_| AppError::connection(format!("Invalid JSON response from {}", provider)))
}

fn extract_openai_text(resp: &serde_json::Value) -> Option<String> {
    resp["choices"]
        .as_array()?
        .first()?
        .get("message")?
        .get("content")?
        .as_str()
        .map(|s| s.to_string())
        .filter(|s| !s.trim().is_empty())
}

fn extract_anthropic_text(resp: &serde_json::Value) -> Option<String> {
    let blocks = resp["content"].as_array()?;
    let texts: Vec<&str> = blocks
        .iter()
        .filter(|b| {
            b.get("type")
                .and_then(|t| t.as_str())
                .is_none_or(|t| t == "text")
        })
        .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
        .collect();
    let joined = texts.join("\n");
    if joined.trim().is_empty() {
        None
    } else {
        Some(joined)
    }
}

fn extract_gemini_text(resp: &serde_json::Value) -> Option<String> {
    let parts = resp["candidates"]
        .as_array()?
        .first()?
        .get("content")?
        .get("parts")?
        .as_array()?;
    let texts: Vec<&str> = parts
        .iter()
        .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
        .collect();
    let joined = texts.join("\n");
    if joined.trim().is_empty() {
        None
    } else {
        Some(joined)
    }
}

/// Strip markdown fences / prose wrappers from model output.
pub fn extract_sql(raw: &str) -> String {
    let text = raw.trim();
    if let Some(start) = text.find("```") {
        let mut after = &text[start + 3..];
        // Strip optional language info-string up to the first newline (e.g. `sql`, `SQL`, `postgresql`).
        if let Some(nl) = after.find('\n') {
            let info = after[..nl].trim();
            if info.is_empty()
                || info
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+'))
            {
                after = &after[nl + 1..];
            }
        }
        if let Some(end) = after.find("```") {
            return after[..end].trim().to_string();
        }
        // Unclosed fence (truncated model output) — still return the SQL inside.
        return after.trim().to_string();
    }
    text.to_string()
}

/// Render a compact schema summary for the prompt (bounded so context
/// stays small — cap tables and columns, never include row data).
pub fn schema_context(tables: &[(String, Vec<TableColumnMetadata>)], max_tables: usize) -> String {
    let mut out = String::new();
    for (name, cols) in tables.iter().take(max_tables) {
        let col_list: Vec<String> = cols
            .iter()
            .take(20)
            .map(|c| {
                let pk = if c.is_primary_key { " PK" } else { "" };
                format!("{} {}{}", c.name, c.data_type, pk)
            })
            .collect();
        out.push_str(&format!("{}({})\n", name, col_list.join(", ")));
    }
    if tables.len() > max_tables {
        out.push_str(&format!(
            "-- and {} more tables\n",
            tables.len() - max_tables
        ));
    }
    out
}

#[cfg(test)]
mod tests;
