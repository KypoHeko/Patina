//! Folder watching (natively: ReadDirectoryChangesW on Windows via notify).

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static WATCH_REQUEST: AtomicU64 = AtomicU64::new(0);

use notify::{Event, RecursiveMode, Watcher, recommended_watcher};
use tauri::{AppHandle, Emitter, Manager};

use crate::error::{Error, Result};
use crate::state::AppState;

/// Watch the given folders (non-recursively). On external changes it emits an
/// `fs:external-change` event with the list of affected directories.
#[tauri::command]
pub async fn set_watch(app: AppHandle, paths: Vec<String>) -> Result<()> {
    // Creating the native watcher involves system calls; move it off the main
    // thread, since set_watch is called on every folder change.
    let request = WATCH_REQUEST.fetch_add(1, Ordering::SeqCst) + 1;
    tauri::async_runtime::spawn_blocking(move || -> Result<()> {
    let state = app.state::<AppState>();
    let app2 = app.clone();
    let mut watcher = recommended_watcher(move |res: notify::Result<Event>| {
        if WATCH_REQUEST.load(Ordering::SeqCst) != request { return; }
        match res {
        Ok(ev) => {
            if ev.need_rescan() {
                let _ = app2.emit("fs:watch-error", "folder watcher requires refresh");
                return;
            }
            if matches!(&ev.kind, notify::EventKind::Access(_)) { return; }
            let mut dirs: HashSet<String> = HashSet::new();
            for p in ev.paths {
                if let Some(parent) = p.parent() {
                    dirs.insert(parent.to_string_lossy().into_owned());
                }
            }
            if !dirs.is_empty() {
                let _ = app2.emit("fs:external-change", dirs.into_iter().collect::<Vec<_>>());
            }
        }
        Err(e) => { let _ = app2.emit("fs:watch-error", e.to_string()); }
        }
    })
    .map_err(|e| Error::Operation(e.to_string()))?;

    for path in &paths {
        watcher.watch(Path::new(path), RecursiveMode::NonRecursive)
            .map_err(|e| Error::Operation(format!("cannot watch {path}: {e}")))?;
    }
    // Keep the watcher in state — otherwise it is dropped and watching stops.
    // Replacing the Option stops the previous observations.
    let old = {
        let mut slot = state.watcher()?;
        if WATCH_REQUEST.load(Ordering::SeqCst) != request { return Ok(()); }
        slot.replace(watcher)
    };
    drop(old);
    Ok(())
    })
    .await
    .map_err(|e| Error::Operation(format!("watcher interrupted: {e}")))?
}
