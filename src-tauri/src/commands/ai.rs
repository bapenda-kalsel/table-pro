use crate::errors::{AppError, AppResult};
use crate::models::TableColumnMetadata;
use crate::services::ai::{schema_context, AiConfigView};
use crate::state::AppState;
use serde::Serialize;
use std::time::Instant;
use tauri::State;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AiGenerateResult {
    pub sql: String,
}

#[tauri::command]
pub async fn ai_get_config(state: State<'_, AppState>) -> AppResult<AiConfigView> {
    state.ai.get_config().await
}

#[tauri::command]
pub async fn ai_save_config(
    provider: String,
    model: String,
    base_url: Option<String>,
    api_key: Option<String>,
    state: State<'_, AppState>,
) -> AppResult<AiConfigView> {
    state
        .ai
        .save_config(provider, model, base_url, api_key)
        .await
}

const MAX_SCHEMA_TABLES: usize = 30;

#[tauri::command]
pub async fn ai_generate(
    connection_id: String,
    prompt: String,
    current_sql: Option<String>,
    state: State<'_, AppState>,
) -> AppResult<AiGenerateResult> {
    if prompt.trim().is_empty() {
        return Err(AppError::validation("Describe what the SQL should do"));
    }

    // Acquire connection lease only for schema introspection, then release it
    // before awaiting the external AI HTTP call so disconnect never stalls.
    let (conn_id, conn_name, env_str, driver_type, schema_text) = {
        let guard = state.connections.acquire(&connection_id).await?;
        let tables = guard.conn.driver.list_tables().await?;
        let mut context: Vec<(String, Vec<TableColumnMetadata>)> = Vec::new();
        for t in tables
            .iter()
            .filter(|t| t.table_type == "table")
            .take(MAX_SCHEMA_TABLES)
        {
            match guard.conn.driver.get_table_schema(&t.name).await {
                Ok(cols) => context.push((t.name.clone(), cols)),
                Err(_) => context.push((t.name.clone(), vec![])),
            }
        }
        let schema_text = schema_context(&context, MAX_SCHEMA_TABLES);
        (
            guard.conn.id.clone(),
            guard.conn.connection_name.clone(),
            guard.conn.environment.as_str().to_string(),
            guard.conn.driver_type.clone(),
            schema_text,
        )
    };

    let start = Instant::now();
    let result = state
        .ai
        .generate_sql(
            &driver_type,
            &schema_text,
            prompt.trim(),
            current_sql.as_deref(),
        )
        .await;
    let duration_ms = start.elapsed().as_secs_f64() * 1000.0;
    let (is_error, error_message) = match &result {
        Ok(_) => (false, None),
        Err(e) => (true, Some(e.message())),
    };

    state
        .audit
        .record(
            Some(conn_id),
            Some(conn_name),
            Some(env_str),
            "AI GENERATE SQL".to_string(),
            duration_ms,
            is_error,
            error_message,
            None,
        )
        .await;

    result.map(|sql| AiGenerateResult { sql })
}
