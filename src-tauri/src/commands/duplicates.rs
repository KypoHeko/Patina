//! File duplicate detection command (progress via the `dups:progress` event).

use serde::Serialize;
use tauri::{AppHandle, Emitter};

use crate::error::{Error, Result};
use crate::indexer::dups::{self, DupGroup};

/// Search progress for the `dups:progress` event: how many candidates were hashed.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DupProgress {
    done: usize,
    total: usize,
}

/// Find duplicates in directory `dir`. The heavy scan+hashing is offloaded to
/// the blocking pool (uniform command policy); progress is sent via `dups:progress`.
#[tauri::command]
pub async fn find_duplicates(app: AppHandle, dir: String) -> Result<Vec<DupGroup>> {
    let app2 = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let emit = |done, total| {
            let _ = app2.emit("dups:progress", DupProgress { done, total });
        };
        dups::find(&dir, emit)
    })
    .await
    .map_err(|e| Error::Operation(format!("duplicate search interrupted: {e}")))?
}

/// Separate IPC route: duplicate deletion must never use the generic delete
/// command without verifying the expected group and a surviving file.
#[tauri::command]
pub async fn remove_duplicates(keeper: String, paths: Vec<String>, size: u64, hash: String) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = LOCK.lock().map_err(|_| Error::Operation("duplicate removal lock poisoned".into()))?;
        // Preserve path-bound metadata/history until the general deletion
        // lifecycle is fixed. Never purge it on an uncertain shell outcome.
        dups::remove_verified(&keeper, &paths, size, &hash, |p| {
            crate::fs::operations::delete_entries(&[p.to_string()])
        })
    })
    .await
    .map_err(|e| Error::Operation(format!("duplicate removal interrupted: {e}")))?
}
