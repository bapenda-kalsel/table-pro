//! Saved query snippets (Workbench-style) persisted under ~/.tablepro.

use crate::errors::{AppError, AppResult};
use crate::models::Snippet;
use crate::vault;

#[tauri::command]
pub async fn list_snippets() -> AppResult<Vec<Snippet>> {
    tokio::task::spawn_blocking(vault::list_snippets)
        .await
        .map_err(|e| AppError::internal(format!("snippets task failed: {}", e)))?
}

#[tauri::command]
pub async fn save_snippet(snippet: Snippet) -> AppResult<()> {
    tokio::task::spawn_blocking(move || vault::save_snippet(snippet))
        .await
        .map_err(|e| AppError::internal(format!("snippets task failed: {}", e)))?
}

#[tauri::command]
pub async fn delete_snippet(id: String) -> AppResult<()> {
    tokio::task::spawn_blocking(move || vault::delete_snippet(&id))
        .await
        .map_err(|e| AppError::internal(format!("snippets task failed: {}", e)))?
}
