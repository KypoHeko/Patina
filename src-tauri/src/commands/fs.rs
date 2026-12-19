//! Filesystem commands.

use std::fs::File;
use std::io::{Cursor, Read};
use std::path::Path;
use std::time::UNIX_EPOCH;

use rusqlite::Connection;
use serde::Serialize;
use tauri::{AppHandle, Manager};

use crate::error::{Error, Result};

use crate::fs::{lister, operations};
use crate::index::{edges, tags, versions};
use crate::models::file::FileEntry;
use crate::state::AppState;

/// Transfer all path-bound metadata in one transaction. The filesystem is
/// not transactional: report a metadata failure explicitly, never retry the
/// physical move or attempt to undo it automatically.
fn relink_path_metadata(conn: &Connection, old: &str, new: &str) -> Result<()> {
    let old_key = crate::index::path_key::normalize(old);
    let new_key = crate::index::path_key::normalize(new);
    if old_key == new_key {
        return Ok(());
    }
    if crate::index::path_bounds::remap(&new_key, &old_key, &new_key).is_some()
        || crate::index::path_bounds::remap(&old_key, &new_key, &old_key).is_some()
    {
        return Err(Error::Operation("Overlapping metadata subtrees; reconciliation required".into()));
    }
    tags::relink(conn, old, new)?;
    versions::relink(conn, old, new)?;
    edges::relink(conn, old, new)?;
    Ok(())
}

type RegisteredMove = (i64, crate::platform::identity::NativeFileIdentity);

/// No implicit merges of histories, tags or identity locations in a move.
/// Registered descendants need an explicit subtree reconciliation, not guessing.
fn guard_move(conn: &Connection, old: &str, new: &str) -> Result<()> {
    use crate::index::{path_key::normalize, path_bounds::{remap, subtree_bounds}};
    let a = normalize(old);
    let b = normalize(new);
    if remap(&a, &b, &a).is_some() || remap(&b, &a, &b).is_some() {
        return Err(Error::Operation("Overlapping or equivalent move paths are not supported".into()));
    }
    match std::fs::symlink_metadata(new) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
        Err(e) => return Err(e.into()),
        Ok(_) => return Err(Error::Operation("Move requires an absent destination; replacement is disabled to preserve metadata".into())),
    }
    let (_, prefix, upper) = subtree_bounds(&b);
    let occupied: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM file_tags WHERE path=?1 OR (path>=?2 AND path<?3)
         UNION ALL SELECT 1 FROM versions WHERE path=?1 OR (path>=?2 AND path<?3)
         UNION ALL SELECT 1 FROM file_edges WHERE kind='manual' AND (src=?1 OR (src>=?2 AND src<?3) OR dst=?1 OR (dst>=?2 AND dst<?3)))",
        rusqlite::params![b, prefix, upper], |r| r.get(0))?;
    if occupied { return Err(Error::Operation("Destination has retained metadata; choose another location".into())); }
    let mut stmt = conn.prepare("SELECT path FROM file_locations")?;
    for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
        let path = row?;
        let key = normalize(&path);
        if remap(&key, &b, &b).is_some() || (remap(&key, &a, &a).is_some() && path != old) {
            return Err(Error::Operation("Move intersects registered locations or an alias; explicit reconciliation required".into()));
        }
    }
    Ok(())
}

/// Do not move a known identity onto an occupied destination or across volumes.
/// Exact registry paths are deliberate; aliases and nested entries are not
/// automatically reconciled by this top-level operation.
fn capture_registered_move(conn: &Connection, old: &str, new: &str) -> Result<Option<RegisteredMove>> {
    use crate::index::identity_tags::{registered_owner, verified_location};
    let Some(id) = registered_owner(conn,old)? else { return Ok(None); };
    let native = crate::platform::identity::observe(Path::new(old))?;
    if verified_location(conn,old,&native)? != Some(id) {
        return Err(Error::Operation("registered source changed; reconcile first".into()));
    }
    if registered_owner(conn,new)?.is_some() {
        return Err(Error::Operation("registered destination occupied; reconcile first".into()));
    }
    match std::fs::symlink_metadata(new) {
        Err(e) if e.kind()==std::io::ErrorKind::NotFound => {},
        Err(e) => return Err(e.into()),
        Ok(_) => return Err(Error::Operation("registered move requires an absent destination".into())),
    }
    let parent = Path::new(new).parent().ok_or_else(|| Error::InvalidPath(new.into()))?;
    if crate::platform::identity::observe(parent)?.volume_serial != native.volume_serial {
        return Err(Error::Operation("registered cross-volume move requires reconciliation support".into()));
    }
    Ok(Some((id,native)))
}

fn relink_all(conn: &Connection, old: &str, new: &str) -> Result<()> {
    relink_with_identity(conn,old,new,None)
}

fn relink_with_identity(conn: &Connection, old: &str, new: &str, registered: Option<&RegisteredMove>) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    relink_path_metadata(&tx,old,new)?;
    if let Some((id,native)) = registered {
        verify_move(old,new)?;
        if crate::platform::identity::observe(Path::new(new))? != *native {
            return Err(Error::Operation("destination native identity changed; explicit reconciliation required".into()));
        }
        crate::index::identity_registry::reconcile_location_in_transaction(&tx,old,new,*id,native)?;
    }
    tx.commit()?;
    Ok(())
}

fn relink_completed_move(conn: &Connection, old: &str, new: &str, registered: Option<&RegisteredMove>) -> Result<()> {
    if registered.is_some() { relink_with_identity(conn,old,new,registered) }
    else { relink_all(conn,old,new) }
}

/// Keep version history and its CAS references when moving to Trash.
/// Tags and edges are removed only after confirmed deletion of the batch.
fn purge_deleted_metadata(conn: &Connection, paths: &[String]) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    for path in paths {
        tags::purge(&tx, path)?;
        edges::purge(&tx, path)?;
    }
    tx.commit()?;
    Ok(())
}

fn metadata_error(old: &str, new: &str, error: Error) -> Error {
    Error::Operation(format!(
        "File moved from {old} to {new}, but metadata transfer failed: {error}. Do not retry the move."
    ))
}

/// Only relink a completed top-level move. A partially moved directory is
/// deliberately left for later reconciliation, not guessed from its children.
fn verify_move(old: &str, new: &str) -> Result<()> {
    match std::fs::symlink_metadata(old) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
        Ok(_) => return Err(Error::Operation(format!("Move incomplete: source remains: {old}"))),
        Err(e) => return Err(Error::Io(e)),
    }
    std::fs::symlink_metadata(new)?;
    Ok(())
}

/// Read-only diagnostic observation; never used to reattach metadata yet.
#[tauri::command]
pub async fn observe_file_identity(path: String) -> Result<crate::platform::identity::NativeFileIdentity> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::platform::identity::observe(Path::new(&path))
    })
    .await
    .map_err(|e| Error::Operation(format!("identity observation interrupted: {e}")))?
}

/// Explicit opt-in observation. Does not attach tags, versions or edges.
#[tauri::command]
pub async fn register_file_identity(app: AppHandle, path: String) -> Result<crate::index::identity_registry::RegistryObservation> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let mut conn = state.db()?;
        let native = crate::platform::identity::observe(Path::new(&path))?;
        crate::index::identity_registry::record(&mut conn, &path, &native)
    })
    .await
    .map_err(|e| Error::Operation(format!("identity registration interrupted: {e}")))?
}

/// Explicit reconciliation only. The frontend must obtain user confirmation;
/// matching IDs alone do not prove historical continuity (IDs can be reused).
#[tauri::command]
pub async fn reconcile_file_identity(
    app: AppHandle, old_path: String, new_path: String, expected_identity_id: String,
) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        let id = expected_identity_id.parse::<i64>()
            .map_err(|_| Error::Operation("invalid expected identity ID".into()))?;
        if !Path::new(&old_path).is_absolute() || !Path::new(&new_path).is_absolute() {
            return Err(Error::InvalidPath("reconciliation requires absolute paths".into()));
        }
        let state = app.state::<AppState>();
        let mut conn = state.db()?;
        let native = crate::platform::identity::observe(Path::new(&new_path))?;
        verify_move(&old_path, &new_path)?;
        // Repeat the destination observation after checking the old location.
        if native != crate::platform::identity::observe(Path::new(&new_path))? {
            return Err(Error::Operation("destination changed during reconciliation".into()));
        }
        crate::index::identity_registry::reconcile_location(
            &mut conn, &old_path, &new_path, id, &native,
        )
    })
    .await
    .map_err(|e| Error::Operation(format!("identity reconciliation interrupted: {e}")))?
}

/// Read-only inventory; no ownership assignment is performed.
#[tauri::command]
pub async fn metadata_identity_inventory(app: AppHandle) -> Result<crate::index::metadata_identity::MetadataInventory> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.db()?;
        crate::index::metadata_identity::inventory(&conn)
    })
    .await
    .map_err(|e| Error::Operation(format!("metadata inventory interrupted: {e}")))?
}

#[tauri::command]
pub async fn list_dir(path: String) -> Result<Vec<FileEntry>> {
    // Directory listing is blocking I/O. Offload to spawn_blocking so we do not
    // occupy the webview's main thread (otherwise panels "hang" during navigation).
    tauri::async_runtime::spawn_blocking(move || lister::list_dir(&path))
        .await
        .map_err(|e| Error::Operation(format!("listing interrupted: {e}")))?
}

#[tauri::command]
pub fn home_dir(app: AppHandle) -> Result<String> {
    let path = app
        .path()
        .home_dir()
        .map_err(|e| Error::InvalidPath(e.to_string()))?;
    Ok(path.to_string_lossy().into_owned())
}

#[tauri::command]
pub async fn copy_entries(app: AppHandle, sources: Vec<String>, dest_dir: String, overwrite: bool) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let _guard = crate::fs::guard::mutation_lock()?;
        let storage = crate::fs::guard::storage_root(&state)?;
        let mut destinations = std::collections::HashSet::new();
        for source in &sources {
            let source = Path::new(source);
            crate::fs::guard::check(&storage, source)?;
            let name = source.file_name().ok_or_else(|| Error::InvalidPath(source.display().to_string()))?;
            crate::fs::guard::check(&storage, &Path::new(&dest_dir).join(name))?;
            let target = Path::new(&dest_dir).join(name);
            let parent = Path::new(&dest_dir).canonicalize()?;
            if crate::fs::guard::overlaps(source, &parent.join(name))? || !destinations.insert(crate::index::path_key::normalize(&target.to_string_lossy())) {
                return Err(Error::Operation("overlapping or duplicate copy destination".into()));
            }
            crate::fs::guard::check_copy_tree(source)?;
        }
        // Existing destination trees can contain junctions or hard links.
        // Do not merge or overwrite them in this release.
        let _ = overwrite;
        for source in &sources {
            let name = Path::new(source).file_name().ok_or_else(|| Error::InvalidPath(source.clone()))?;
            crate::fs::guard::require_absent(&Path::new(&dest_dir).join(name))?;
        }
        operations::copy_entries(&sources, &dest_dir, false)
    })
    .await
    .map_err(|e| Error::Operation(format!("copy_entries interrupted: {e}")))?
}

#[tauri::command]
pub async fn move_entries(
    app: AppHandle,
    sources: Vec<String>,
    dest_dir: String,
    overwrite: bool,
) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let _guard = crate::fs::guard::mutation_lock()?;
        let storage = crate::fs::guard::storage_root(&state)?;
        // Preflight names before making any change. Acquire the DB before each
        // physical operation so a poisoned lock cannot strand a new move.
        let mut moves = Vec::new();
        let mut destinations = std::collections::HashSet::new();
        for src in &sources {
            let name = Path::new(src).file_name()
                .ok_or_else(|| Error::InvalidPath(src.clone()))?;
            let new_path = Path::new(&dest_dir).join(name).to_string_lossy().into_owned();
            if crate::index::path_key::normalize(src) == crate::index::path_key::normalize(&new_path) {
                return Err(Error::Operation(format!("Source and destination are the same: {src}")));
            }
            if !destinations.insert(crate::index::path_key::normalize(&new_path)) {
                return Err(Error::Operation(format!("Multiple sources target the same path: {new_path}")));
            }
            crate::fs::guard::check(&storage, Path::new(src))?;
            crate::fs::guard::check(&storage, Path::new(&new_path))?;
            moves.push((src, new_path));
        }
        for (src, new_path) in moves {
            let conn = state.db()?;
            guard_move(&conn, src, &new_path)?;
            let registered = capture_registered_move(&conn,src,&new_path)?;
            // Windows native move has no replacement or copy/delete fallback.
            // Cross-volume moves must be performed as an explicit copy, verify, then delete.
            #[cfg(windows)]
            let moved = { let _ = overwrite; crate::platform::identity::move_no_replace(src,&new_path) };
            #[cfg(not(windows))]
            let moved = { let _ = overwrite; operations::move_entries(std::slice::from_ref(src), &dest_dir, false) };
            moved.map_err(|e| Error::Operation(format!("Move stopped at {src}: {e}. Earlier entries may have moved.")))?;
            verify_move(src, &new_path).map_err(|e| Error::Operation(format!(
                "Cannot confirm move from {src} to {new_path}: {e}. Earlier entries may have moved."
            )))?;
            relink_completed_move(&conn,src,&new_path,registered.as_ref())
                .map_err(|e| metadata_error(src, &new_path, e))?;
        }
        Ok(())
    })
    .await
    .map_err(|e| Error::Operation(format!("move_entries interrupted: {e}")))?
}

#[tauri::command]
pub async fn delete_entries(app: AppHandle, paths: Vec<String>) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let _guard = crate::fs::guard::mutation_lock()?;
        let storage = crate::fs::guard::storage_root(&state)?;
        for path in &paths { crate::fs::guard::check(&storage, Path::new(path))?; }
        let conn = state.db()?;
        operations::delete_entries(&paths)?;
        purge_deleted_metadata(&conn, &paths).map_err(|e| Error::Operation(format!(
            "Files removed, but metadata cleanup failed: {e}"
        )))
    })
    .await
    .map_err(|e| Error::Operation(format!("delete_entries interrupted: {e}")))?
}

#[tauri::command]
pub async fn rename_entry(app: AppHandle, path: String, new_name: String) -> Result<String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let _guard = crate::fs::guard::mutation_lock()?;
        let storage = crate::fs::guard::storage_root(&state)?;
        let conn = state.db()?;
        // Match the lower-level rename validation before constructing a target.
        operations::validate_leaf(&new_name)?;
        let destination = Path::new(&path).parent().ok_or_else(|| Error::InvalidPath(path.clone()))?.join(&new_name).to_string_lossy().into_owned();
        crate::fs::guard::check(&storage, Path::new(&path))?;
        crate::fs::guard::check(&storage, Path::new(&destination))?;
        guard_move(&conn, &path, &destination)?;
        let registered = capture_registered_move(&conn,&path,&destination)?;
        let new_path = if registered.is_some() {
            // Reject Windows path prefixes, streams, and special components.
            if new_name.contains(':') || !matches!(Path::new(&new_name).components().next(),Some(std::path::Component::Normal(_))) {
                return Err(Error::InvalidPath(new_name));
            }
            crate::platform::identity::move_no_replace(&path,&destination)?;
            destination
        } else {
            operations::rename_entry(&path,&new_name)?
        };
        verify_move(&path, &new_path)?;
        relink_completed_move(&conn,&path,&new_path,registered.as_ref())
            .map_err(|e| metadata_error(&path, &new_path, e))?;
        Ok(new_path)
    })
    .await
    .map_err(|e| Error::Operation(format!("rename_entry interrupted: {e}")))?
}

/// Names of entries that already exist in the destination directory.
#[tauri::command]
pub async fn check_conflicts(sources: Vec<String>, dest_dir: String) -> Result<Vec<String>> {
    tauri::async_runtime::spawn_blocking(move || -> Result<Vec<String>> {
        let mut out = Vec::new();
        for src in &sources {
            if let Some(name) = Path::new(src).file_name()
                && Path::new(&dest_dir).join(name).exists()
            {
                out.push(name.to_string_lossy().into_owned());
            }
        }
        Ok(out)
    })
    .await
    .map_err(|e| Error::Operation(format!("check_conflicts interrupted: {e}")))?
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preview {
    kind: String, // "text" | "image" | "none"
    name: String,
    text: Option<String>,
    data_url: Option<String>,
    /// Reserved compatibility field. RELEASE-03 always returns None.
    thumb_path: Option<String>,
    /// File size in bytes
    size: u64,
    /// Modification time (Unix ms)
    modified: i64,
    /// Creation time (Unix ms), 0 if unavailable
    created: i64,
}

pub fn b64(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

const RASTER: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "tiff", "tif"];
const TXT: &[&str] = &[
    "txt", "md", "markdown", "json", "js", "mjs", "ts", "jsx", "tsx", "rs", "toml", "yaml", "yml",
    "ini", "cfg", "conf", "log", "csv", "tsv", "html", "htm", "css", "xml", "sh", "bat", "py", "go",
    "java", "c", "h", "cpp", "sql",
];

fn file_times(meta: &std::fs::Metadata) -> (i64, i64) {
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let created = meta
        .created()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    (modified, created)
}

fn none_preview(name: String, meta: &std::fs::Metadata) -> Preview {
    let (modified, created) = file_times(meta);
    Preview { kind: "none".into(), name, text: None, data_url: None, thumb_path: None, size: meta.len(), modified, created }
}

/// Synchronous preview implementation. Called from `read_preview` inside
/// `spawn_blocking` so that heavy image decoding does not occupy an
/// async-runtime worker.
fn build_preview(thumbs_dir: &Path, path: &str) -> Result<Preview> {
    let p = Path::new(path);
    let name = p
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = p
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        return Ok(none_preview(name, &meta));
    }

    // Do not render untrusted SVG in the WebView for this release.
    if ext == "svg" {
        return Ok(none_preview(name, &meta));
    }

    // Raster images — a thumbnail with a disk cache.
    if RASTER.contains(&ext.as_str()) {
        let _ = thumbs_dir;
        // Bound both input and decoded allocation. Decode only a bounded in-memory
        // input so a file that grows during reading cannot bypass the input limit.
        const INPUT_LIMIT: u64 = 32 * 1024 * 1024;
        if meta.len() > INPUT_LIMIT { return Ok(none_preview(name, &meta)); }
        let bytes = read_bounded(path, INPUT_LIMIT)?;
        let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(4096);
        limits.max_image_height = Some(4096);
        limits.max_alloc = Some(64 * 1024 * 1024);
        reader.limits(limits);
        if let Ok(img) = reader.decode() {
            let rgb = image::DynamicImage::ImageRgb8(img.thumbnail(1024, 1024).to_rgb8());
            let mut out = Cursor::new(Vec::new());
            if rgb.write_to(&mut out, image::ImageFormat::Jpeg).is_ok() {
                let (modified, created) = file_times(&meta);
                return Ok(Preview { kind: "image".into(), name, text: None,
                    data_url: Some(format!("data:image/jpeg;base64,{}", b64(out.get_ref()))),
                    thumb_path: None, size: meta.len(), modified, created });
            }
        }
        return Ok(none_preview(name, &meta));
    }

    if TXT.contains(&ext.as_str()) {
        let mut f = File::open(path)?;
        let mut buf = vec![0u8; 16 * 1024];
        let n = f.read(&mut buf)?;
        buf.truncate(n);
        let (modified, created) = file_times(&meta);
        return Ok(Preview {
            kind: "text".into(),
            name,
            text: Some(String::from_utf8_lossy(&buf).into_owned()),
            data_url: None,
            thumb_path: None,
            size: meta.len(),
            modified,
            created,
        });
    }
    Ok(none_preview(name, &meta))
}

/// Bounded text or raster preview; SVG disabled. No asset protocol access.
///
/// Also returns the file's metadata (size, dates) for display in the FILE INFO
/// section of the preview panel.
#[tauri::command]
pub async fn read_preview(app: AppHandle, path: String) -> Result<Preview> {
    tauri::async_runtime::spawn_blocking(move || -> Result<Preview> {
        let state = app.state::<AppState>();
        static PREVIEW_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _gate = PREVIEW_GATE.lock().map_err(|_| Error::Operation("preview lock poisoned".into()))?;
        crate::fs::guard::check(&crate::fs::guard::storage_root(&state)?, Path::new(&path))?;
        build_preview(&state.thumbs_dir, &path)
    })
    .await
    .map_err(|e| Error::Operation(format!("preview interrupted: {e}")))?
}

fn read_bounded(path: &str, max: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max { return Err(Error::Operation("preview input exceeds limit".into())); }
    Ok(bytes)
}

#[tauri::command]
pub async fn read_graph_ignore(app: AppHandle, root: String) -> Result<String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let path = Path::new(&root).join(".gitignore");
        crate::fs::guard::check(&crate::fs::guard::storage_root(&state)?, &path)?;
        let meta = std::fs::symlink_metadata(&path)?;
        if !meta.is_file() { return Err(Error::InvalidPath(path.display().to_string())); }
        let bytes = read_bounded(path.to_str().ok_or_else(|| Error::InvalidPath(root))?, 256 * 1024)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }).await.map_err(|e| Error::Operation(format!("gitignore read interrupted: {e}")))?
}

#[cfg(test)]
#[test]
fn release03_preview_input_limit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.svg");
    std::fs::write(&path, b"12345").unwrap();
    assert!(read_bounded(path.to_str().unwrap(), 4).is_err());
    assert_eq!(read_bounded(path.to_str().unwrap(), 5).unwrap(), b"12345");
    assert_eq!(build_preview(dir.path(), path.to_str().unwrap()).unwrap().kind, "none");
}

#[cfg(test)]
#[test]
fn release03_raster_preview_is_bounded_and_inline() {
    let dir = tempfile::tempdir().unwrap();
    let small = dir.path().join("small.png");
    let large = dir.path().join("large.png");
    image::RgbImage::new(8, 8).save(&small).unwrap();
    image::RgbImage::new(4097, 1).save(&large).unwrap();
    let p = build_preview(dir.path(), small.to_str().unwrap()).unwrap();
    assert_eq!(p.kind, "image");
    assert!(p.data_url.unwrap().starts_with("data:image/jpeg;base64,"));
    assert!(p.thumb_path.is_none());
    assert_eq!(build_preview(dir.path(), large.to_str().unwrap()).unwrap().kind, "none");
}

/// Create a new folder in `parent`. If the name is taken, appends " (N)".
/// Returns the path of the created folder.
#[tauri::command]
pub async fn create_folder(app: AppHandle, parent: String, name: String) -> Result<String> {
    tauri::async_runtime::spawn_blocking(move || -> Result<String> {
        // Security: reject separators / traversal components in the name — same
        // rule as `rename_entry`. Without this, `name = "..\..\evil"` would
        // escape `parent` via `Path::join` and create a folder anywhere the
        // user has permission.
        operations::validate_leaf(&name)?;
        let base = Path::new(&parent);
        if !base.is_dir() {
            return Err(Error::NotADirectory(parent));
        }
        let mut candidate = base.join(&name);
        let mut n = 2;
        while candidate.exists() {
            candidate = base.join(format!("{name} ({n})"));
            n += 1;
        }
        let state = app.state::<AppState>();
        let _guard = crate::fs::guard::mutation_lock()?;
        crate::fs::guard::check(&crate::fs::guard::storage_root(&state)?, &candidate)?;
        std::fs::create_dir(&candidate)?;
        Ok(candidate.to_string_lossy().into_owned())
    })
    .await
    .map_err(|e| Error::Operation(format!("create_folder interrupted: {e}")))?
}

#[cfg(test)]
mod metadata_tests {
    use super::*;
    use crate::index::path_key::normalize;

    fn fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE file_tags (path TEXT NOT NULL, tag_id TEXT NOT NULL, PRIMARY KEY(path, tag_id));
             CREATE TABLE versions (id INTEGER PRIMARY KEY, path TEXT NOT NULL);
             CREATE TABLE version_chunks (version_id INTEGER, chunk_hash TEXT);
             CREATE TABLE file_edges (src TEXT NOT NULL, dst TEXT NOT NULL, kind TEXT NOT NULL, PRIMARY KEY(src, dst, kind));"
        ).unwrap();
        let old = normalize("C:/project/old.txt");
        let other = normalize("C:/project/other.txt");
        conn.execute("INSERT INTO file_tags VALUES (?1, 'urgent')", [&old]).unwrap();
        conn.execute("INSERT INTO versions VALUES (1, ?1)", [&old]).unwrap();
        conn.execute("INSERT INTO version_chunks VALUES (1, 'chunk')", []).unwrap();
        conn.execute("INSERT INTO file_edges VALUES (?1, ?2, 'link')", (&old, &other)).unwrap();
        conn
    }

    fn count(conn: &Connection, sql: &str, path: &str) -> i64 {
        conn.query_row(sql, [normalize(path)], |r| r.get(0)).unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn registered_move_preserves_identity_and_legacy_metadata() {
        use crate::index::{identity_registry,identity_tags};
        let mut conn = fixture();
        conn.execute_batch(include_str!("../index/schema/0014_file_identity.sql")).unwrap();
        conn.execute_batch(include_str!("../index/schema/0016_identity_tags.sql")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.txt");
        let new = dir.path().join("new.txt");
        let (old,new) = (old.to_str().unwrap(),new.to_str().unwrap());
        std::fs::write(old,b"source").unwrap();
        let native = crate::platform::identity::observe(Path::new(old)).unwrap();
        let id = identity_registry::record(&mut conn,old,&native).unwrap().identity_id.unwrap().parse::<i64>().unwrap();
        tags::assign(&conn,old,"legacy").unwrap();
        identity_tags::set(&mut conn,old,&native,id,"owned",true).unwrap();
        std::fs::write(new,b"occupied").unwrap();
        assert!(capture_registered_move(&conn,old,new).is_err());
        assert!(crate::platform::identity::move_no_replace(old,new).is_err());
        assert_eq!(std::fs::read(new).unwrap(),b"occupied");
        std::fs::remove_file(new).unwrap();
        let captured = capture_registered_move(&conn,old,new).unwrap().unwrap();
        crate::platform::identity::move_no_replace(old,new).unwrap();
        conn.execute_batch("CREATE TRIGGER reject_location BEFORE UPDATE ON file_locations BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
        assert!(relink_completed_move(&conn,old,new,Some(&captured)).is_err());
        assert_eq!(count(&conn,"SELECT count(*) FROM file_tags WHERE path=?1",old),1);
        assert_eq!(identity_tags::registered_owner(&conn,old).unwrap(),Some(id));
        conn.execute_batch("DROP TRIGGER reject_location").unwrap();
        relink_completed_move(&conn,old,new,Some(&captured)).unwrap();
        assert_eq!(identity_tags::live_owner(&conn,new).unwrap(),Some(id));
        assert_eq!(identity_tags::list(&conn,new,&native,id).unwrap(),vec!["owned".to_string()]);
        assert_eq!(count(&conn,"SELECT count(*) FROM file_tags WHERE path=?1",new),1);
    }

    #[test]
    fn release01_move_guard_rejects_retained_metadata_and_nested_registry() {
        let conn = fixture();
        conn.execute_batch("CREATE TABLE IF NOT EXISTS file_locations(path TEXT PRIMARY KEY, identity_id INTEGER)").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("source");
        let new = dir.path().join("target");
        std::fs::create_dir(&old).unwrap();
        let (a,b) = (old.to_str().unwrap(),new.to_str().unwrap());
        assert!(guard_move(&conn,a,b).is_ok());
        conn.execute("INSERT INTO file_tags VALUES (?1,'retained')", [normalize(b)]).unwrap();
        assert!(guard_move(&conn,a,b).is_err());
        conn.execute("DELETE FROM file_tags WHERE tag_id='retained'", []).unwrap();
        conn.execute("INSERT INTO file_locations(path,identity_id) VALUES (?1,1)", [old.join("child.txt").to_str().unwrap()]).unwrap();
        assert!(guard_move(&conn,a,b).is_err());
        conn.execute("DELETE FROM file_locations", []).unwrap();
        std::fs::write(&new,b"keep").unwrap();
        assert!(guard_move(&conn,a,b).is_err());
        assert_eq!(std::fs::read(&new).unwrap(),b"keep");
    }

    #[test]
    fn metadata_relink_commits_all_repositories() {
        let conn = fixture();
        let old = "C:/project/old.txt";
        let new = "C:/project/new.txt";
        // Duplicate tag at the destination must not leave a stale old row.
        conn.execute("INSERT INTO file_tags VALUES (?1, 'urgent')", [normalize(new)]).unwrap();
        relink_all(&conn, old, new).unwrap();
        for (table, column) in [("file_tags", "path"), ("versions", "path"), ("file_edges", "src")] {
            let sql = format!("SELECT count(*) FROM {table} WHERE {column} = ?1");
            assert_eq!(count(&conn, &sql, old), 0);
            assert_eq!(count(&conn, &sql, new), 1);
        }
        assert!(conn.is_autocommit());
    }

    #[test]
    fn metadata_relink_rolls_back_on_edge_failure() {
        let conn = fixture();
        conn.execute_batch("CREATE TRIGGER reject_edge BEFORE INSERT ON file_edges BEGIN SELECT RAISE(ABORT, 'injected'); END;").unwrap();
        let old = "C:/project/old.txt";
        let new = "C:/project/new.txt";
        assert!(relink_all(&conn, old, new).is_err());
        for (table, column) in [("file_tags", "path"), ("versions", "path"), ("file_edges", "src")] {
            let sql = format!("SELECT count(*) FROM {table} WHERE {column} = ?1");
            assert_eq!(count(&conn, &sql, old), 1);
            assert_eq!(count(&conn, &sql, new), 0);
        }
        assert!(conn.is_autocommit());
    }

    #[test]
    fn metadata_delete_preserves_version_and_manifest() {
        let conn = fixture();
        let old = "C:/project/old.txt";
        purge_deleted_metadata(&conn, &[old.into()]).unwrap();
        assert_eq!(count(&conn, "SELECT count(*) FROM file_tags WHERE path = ?1", old), 0);
        assert_eq!(count(&conn, "SELECT count(*) FROM file_edges WHERE src = ?1", old), 0);
        assert_eq!(count(&conn, "SELECT count(*) FROM versions WHERE path = ?1", old), 1);
        assert_eq!(conn.query_row("SELECT count(*) FROM version_chunks", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
    }

    #[test]
    fn metadata_delete_rolls_back_on_edge_failure() {
        let conn = fixture();
        let old = "C:/project/old.txt";
        conn.execute_batch("CREATE TRIGGER reject_delete BEFORE DELETE ON file_edges BEGIN SELECT RAISE(ABORT, 'injected'); END;").unwrap();
        assert!(purge_deleted_metadata(&conn, &[old.into()]).is_err());
        assert_eq!(count(&conn, "SELECT count(*) FROM file_tags WHERE path = ?1", old), 1);
        assert_eq!(count(&conn, "SELECT count(*) FROM file_edges WHERE src = ?1", old), 1);
        assert!(conn.is_autocommit());
    }

    #[test]
    fn metadata_move_requires_source_absence_and_destination_presence() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.txt");
        let new = dir.path().join("new.txt");
        let (a, b) = (old.to_str().unwrap(), new.to_str().unwrap());
        std::fs::write(&old, b"old").unwrap();
        assert!(verify_move(a, b).is_err());
        std::fs::rename(&old, &new).unwrap();
        assert!(verify_move(a, b).is_ok());
        std::fs::remove_file(&new).unwrap();
        assert!(verify_move(a, b).is_err());
    }
}
