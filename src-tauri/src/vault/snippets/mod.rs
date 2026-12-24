//! Saved query snippets (`snippets.json`) — Workbench-style reuse of SQL.

use super::{file_in_config_dir, json_file};
use crate::errors::AppResult;
use crate::models::Snippet;
use std::path::{Path, PathBuf};

fn get_snippets_file() -> PathBuf {
    file_in_config_dir("snippets.json")
}

pub(crate) fn list_snippets_from(path: &Path) -> AppResult<Vec<Snippet>> {
    json_file::load_list(path)
}

/// Insert-or-replace by `snippet.id` under the file lock.
pub(crate) fn save_snippet_to(path: &Path, snippet: Snippet) -> AppResult<()> {
    json_file::update_list(path, move |items: &mut Vec<Snippet>| {
        if let Some(pos) = items.iter().position(|s| s.id == snippet.id) {
            items[pos] = snippet.clone();
        } else {
            items.push(snippet.clone());
        }
        Ok(())
    })
}

pub(crate) fn delete_snippet_from(path: &Path, id: &str) -> AppResult<()> {
    json_file::update_list(path, |items: &mut Vec<Snippet>| {
        items.retain(|s| s.id != id);
        Ok(())
    })
}

pub fn list_snippets() -> AppResult<Vec<Snippet>> {
    list_snippets_from(&get_snippets_file())
}

/// Insert-or-replace by `snippet.id` under the file lock.
pub fn save_snippet(snippet: Snippet) -> AppResult<()> {
    save_snippet_to(&get_snippets_file(), snippet)
}

pub fn delete_snippet(id: &str) -> AppResult<()> {
    delete_snippet_from(&get_snippets_file(), id)
}

#[cfg(test)]
mod tests;
