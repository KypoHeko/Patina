//! Persistent file index commands.

use tauri::{AppHandle, Manager};

use crate::error::{Error, Result};
use crate::index::file_index;
use crate::models::file::FileEntry;
use crate::state::AppState;



#[tauri::command]
pub async fn reindex_tree(app: AppHandle, root: String) -> Result<usize> {
    tauri::async_runtime::spawn_blocking(move || -> Result<usize> {
        crate::commands::indexing::build_all(&app, &root, false)?;
        let state = app.state::<AppState>();
        let conn = state.db_read()?;
        let n = file_index::count_subtree(&conn, &root)?;
        Ok(n)
    })
    .await
    .map_err(|e| Error::Operation(format!("reindex_tree interrupted: {e}")))?
}

#[tauri::command]
pub async fn search_files(
    app: AppHandle,
    root: String,
    query: String,
    limit: usize,
) -> Result<Vec<FileEntry>> {
    tauri::async_runtime::spawn_blocking(move || {
        let cap = if limit == 0 { 20_000 } else { limit.min(crate::commands::indexing::SCAN_LIMIT) };
        let state = app.state::<AppState>();
        state.require_current_index(&root, false)?;
        let conn = state.db_read()?;
        let hits = file_index::search(&conn, &root, &query, cap + 1)?;
        if hits.len() > cap {
            return Err(Error::Operation(format!("search exceeds {cap} results; narrow the scope or query")));
        }
        Ok(hits)
    })
    .await
    .map_err(|e| Error::Operation(format!("search_files interrupted: {e}")))?
}
