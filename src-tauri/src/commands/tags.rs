//! Tag commands.

use std::collections::HashMap;

use tauri::{AppHandle, Manager};

use crate::error::{Error, Result};
use crate::fs::lister;
use crate::index::identity_tags;
use crate::fs::lister::Listing;
use crate::state::AppState;

#[tauri::command]
pub async fn assign_tag(app: AppHandle, path: String, tag_id: String) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let mut conn = state.db()?;
        identity_tags::change_visible_tag(&mut conn, &path, &tag_id, true)
    })
    .await
    .map_err(|e| Error::Operation(format!("assign_tag interrupted: {e}")))?
}

#[tauri::command]
pub async fn remove_tag(app: AppHandle, path: String, tag_id: String) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let mut conn = state.db()?;
        identity_tags::change_visible_tag(&mut conn, &path, &tag_id, false)
    })
    .await
    .map_err(|e| Error::Operation(format!("remove_tag interrupted: {e}")))?
}

#[tauri::command]
pub async fn tags_for_paths(
    app: AppHandle,
    paths: Vec<String>,
) -> Result<HashMap<String, Vec<String>>> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.db_read()?;
        identity_tags::projected_tags(&conn, &paths)
    })
    .await
    .map_err(|e| Error::Operation(format!("tags interrupted: {e}")))?
}

#[tauri::command]
pub async fn paths_for_tag(app: AppHandle, tag_id: String) -> Result<Vec<String>> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.db_read()?;
        identity_tags::visible_paths(&conn, &tag_id)
    })
    .await
    .map_err(|e| Error::Operation(format!("paths_for_tag interrupted: {e}")))?
}

#[tauri::command]
pub async fn list_tag(app: AppHandle, tag_id: String) -> Result<Listing> {
    tauri::async_runtime::spawn_blocking(move || -> Result<Listing> {
        let state = app.state::<AppState>();
        let paths = {
            let conn = state.db_read()?;
            identity_tags::visible_paths(&conn, &tag_id)?
        };
        let entries: Vec<_> = paths.iter().filter_map(|p| lister::entry_from_path(p)).collect();
        Ok(Listing { skipped: paths.len() - entries.len(), entries })
    })
    .await
    .map_err(|e| Error::Operation(format!("tag listing interrupted: {e}")))?
}

#[tauri::command]
pub async fn tag_counts(app: AppHandle) -> Result<HashMap<String, i64>> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.db_read()?;
        identity_tags::visible_counts(&conn)
    })
    .await
    .map_err(|e| Error::Operation(format!("tag counts interrupted: {e}")))?
}

// Explicit identity commands remain available for guarded operations.
fn parse_identity_id(value: &str) -> Result<i64> {
    value.parse::<i64>().ok().filter(|id| *id > 0)
        .ok_or_else(|| Error::Operation("invalid expected identity ID".into()))
}

async fn change_identity_tag(app: AppHandle, path: String, expected_identity_id: String, tag_id: String, present: bool) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        let id = parse_identity_id(&expected_identity_id)?;
        let state = app.state::<AppState>();
        let mut conn = state.db()?;
        let native = crate::platform::identity::observe(std::path::Path::new(&path))?;
        crate::index::identity_tags::set(&mut conn, &path, &native, id, &tag_id, present)
    }).await.map_err(|e| Error::Operation(format!("identity tag update interrupted: {e}")))?
}

#[tauri::command]
pub async fn assign_identity_tag(app: AppHandle, path: String, expected_identity_id: String, tag_id: String) -> Result<()> {
    change_identity_tag(app, path, expected_identity_id, tag_id, true).await
}

#[tauri::command]
pub async fn remove_identity_tag(app: AppHandle, path: String, expected_identity_id: String, tag_id: String) -> Result<()> {
    change_identity_tag(app, path, expected_identity_id, tag_id, false).await
}

#[tauri::command]
pub async fn list_identity_tags(app: AppHandle, path: String, expected_identity_id: String) -> Result<Vec<String>> {
    tauri::async_runtime::spawn_blocking(move || {
        let id = parse_identity_id(&expected_identity_id)?;
        let state = app.state::<AppState>();
        let conn = state.db_read()?;
        let native = crate::platform::identity::observe(std::path::Path::new(&path))?;
        crate::index::identity_tags::list(&conn, &path, &native, id)
    }).await.map_err(|e| Error::Operation(format!("identity tag listing interrupted: {e}")))?
}

/// Explicit transfer of a reviewed legacy tag to a verified identity.
#[tauri::command]
pub async fn adopt_legacy_tag(app: AppHandle, path: String, expected_identity_id: String, tag_id: String) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        let id = parse_identity_id(&expected_identity_id)?;
        let state = app.state::<AppState>();
        let mut conn = state.db()?;
        let native = crate::platform::identity::observe(std::path::Path::new(&path))?;
        crate::index::identity_tags::adopt(&mut conn, &path, &native, id, &tag_id)
    }).await.map_err(|e| Error::Operation(format!("legacy tag adoption interrupted: {e}")))?
}
