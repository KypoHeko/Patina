//! Version history commands.
//!
//! Hybrid storage strategy:
//! - < 15 MB: zstd compression with a trainable dictionary
//! - >= 15 MB: chunk splitting (content-defined chunking)
//! - 'full': old format (backward compatibility)
//!
//! Content-addressed storage consistency (bug C4)
//! --------------------------------------------------------------------
//! Blobs (`versions/<hash>.zst`) and chunks (`chunks/<hash>`) are addressed by
//! content and shared between versions, so they can only be deleted when no
//! references to the hash remain (refcount == 0). Small zstd objects are
//! published and verified under the DB lock before their rows are inserted.
//! Chunked objects follow the same content-before-metadata protocol.


use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use tauri::{AppHandle, Manager};
use rusqlite::OptionalExtension;

use crate::error::{Error, Result};
use crate::index::versions::{self, Version, valid_hash, require_hash};
use crate::index::chunker;
use crate::index::version_compress;
use crate::indexer::hasher;
use crate::state::AppState;

/// Threshold: files >= this size are chunked.
const CHUNK_THRESHOLD: u64 = 15 * 1024 * 1024; // 15 MB

/// Current time in milliseconds since the UNIX epoch.
///
/// Returns ms (not seconds) — this is the single standard for all timestamps in
/// the project: `fs::lister`, `commands::fs::file_times`, `system::native_icon`,
/// `indexer::build_row` all return mtime in ms. The front end, via
/// `formatDate()`, treats numbers as ms (`new Date(ms)`); if versions returned
/// seconds, `new Date(seconds)` would read them as ms → a date around 1970.
/// `ORDER BY ts DESC` sorting is the same for both units, so old rows (if any)
/// keep sorting correctly — only their displayed date is slightly off, which is
/// acceptable for 0.1.
fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Take a snapshot if the contents changed.
/// Picks a strategy by file size:
/// - < 15 MB: zstd compression (with a dictionary, if trained)
/// - >= 15 MB: chunk splitting
///
/// Small zstd objects are published before inserting their version rows.
/// Chunked objects are also verified before committing their manifest.
fn do_snapshot(db: &std::sync::Mutex<rusqlite::Connection>, versions_dir: &Path, path: &str) -> Result<()> {
    let meta = std::fs::metadata(path).map_err(Error::Io)?;
    if !meta.is_file() {
        return Err(Error::Operation("snapshot source is not a regular file".into()));
    }

    let file_size = meta.len();
    let check_source = || -> Result<()> {
        let after = std::fs::metadata(path)?;
        if !after.is_file() || after.len() != file_size || after.modified().ok() != meta.modified().ok() {
            return Err(Error::Operation("source changed during snapshot; retry".into()));
        }
        Ok(())
    };
    let chunks_dir = versions_dir.join("chunks");
    let dicts_dir = version_compress::dicts_dir(versions_dir);

    if file_size < CHUNK_THRESHOLD {
        // ── zstd strategy ──
        // One disk pass: obtain both the hash (for CAS addressing and the
        // "did the file change" check) and the bytes (for compression) in one read.
        let (hash, file_data) = hasher::hash_and_read(path, file_size).map_err(Error::Io)?;

        let size = file_data.len() as i64;
        let dict_id = {
            let conn = db.lock().map_err(|_| Error::Operation("DB lock poisoned".into()))?;
            versions::current_dict_id(&conn)?
        };
        let (compressed, used_dict) = version_compress::compress(&file_data, &dicts_dir, dict_id)?;
        let blob = versions_dir.join(format!("{hash}.zst"));

        // Serialize publication and metadata with the existing GC mutex.
        // Unlike chunks, these objects are small; publish before inserting a
        // row. A failed insert may leave an orphan, but not a broken reference.
        let mut conn = db.lock().map_err(|_| Error::Operation("DB lock poisoned".into()))?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let actual_dict = match std::fs::symlink_metadata(&blob).and_then(|m| {
            if !m.is_file() { return Err(std::io::Error::other("not a regular CAS object")); }
            std::fs::read(&blob)
        }) {
            Ok(existing) => {
                let preferred = tx.query_row(
                    "SELECT dict_id FROM versions WHERE hash = ?1 AND strategy = 'zstd' ORDER BY id LIMIT 1",
                    [&hash], |r| r.get::<_, Option<i64>>(0),
                ).optional()?.flatten();
                let (_, actual) = version_compress::decompress_verified(
                    &existing, &dicts_dir, preferred, size, &hash,
                )?;
                actual
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let (_, actual) = version_compress::decompress_verified(
                    &compressed, &dicts_dir, used_dict, size, &hash,
                )?;
                atomic_write(&blob, &compressed, false)?;
                actual
            }
            Err(e) => return Err(e.into()),
        };
        // Repair legacy aliases only after verifying the physical bytes.
        tx.execute(
            "UPDATE versions SET dict_id = ?1 WHERE hash = ?2 AND strategy = 'zstd'",
            rusqlite::params![actual_dict, hash],
        )?;
        if !versions::has_hash_for_path(&tx, path, &hash)? {
            let label = versions::next_label(&tx, path)?;
            versions::insert(&tx, path, now_millis(), size, &hash, &label, "zstd", actual_dict)?;
        }
        check_source()?;
        tx.commit()?;

        // NOTE: dictionary training/retraining happens in one place —
        // in `snapshot_version` after `do_snapshot`.
    } else {
        // ── chunked strategy ──
        // Keep CAS publication serialized with deletion, as in PAT-003.
        let mut conn = db.lock().map_err(|_| Error::Operation("DB lock poisoned".into()))?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (chunks, file_size, hash) = chunker::snapshot_chunks(&chunks_dir, path, file_size)?;
        // If a legacy row already exists, verify its manifest too. Do not
        // silently accept a broken safety snapshot.
        if versions::has_hash_for_path(&tx, path, &hash)? {
            for v in versions::list_for(&tx, path)?.into_iter().filter(|v| v.hash == hash) {
                if v.strategy != "chunked" {
                    return Err(Error::Operation("existing version uses another storage strategy".into()));
                }
                let stored: Vec<chunker::Chunk> = versions::get_chunks(&tx, v.id)?
                    .into_iter().map(|(hash, size)| chunker::Chunk { hash, size }).collect();
                chunker::verify_chunks(&chunks_dir, &stored, file_size, &hash)?;
            }
        } else {
            let label = versions::next_label(&tx, path)?;
            let id = versions::insert(&tx, path, now_millis(), file_size as i64, &hash, &label, "chunked", None)?;
            versions::insert_chunks(&tx, id, &chunks)?;
        }
        check_source()?;
        tx.commit()?;
    }

    Ok(())
}

/// Train or retrain the zstd dictionary (given the versions_dir path).
fn maybe_train_dict_with_dir(
    db: &std::sync::Mutex<rusqlite::Connection>,
    versions_dir: &Path,
) -> Result<()> {
    // Only one training job may allocate a dictionary id at a time.
    static TRAINING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _training = TRAINING.lock().map_err(|_| Error::Operation("training lock poisoned".into()))?;
    let dicts_dir = version_compress::dicts_dir(versions_dir);

    // Current state: how many zstd versions accumulated, at what count the last
    // dictionary was trained, and that dictionary's id (to generate the new
    // dictionary's file name: dict-<id>.zstd).
    let (zstd_count, trained_at, current_dict_id) = {
        let conn = db.lock().map_err(|_| Error::Operation("DB lock poisoned".into()))?;
        let count = versions::zstd_count(&conn)? as usize;
        let at = versions::current_dict_zstd_count_at_train(&conn)?
            .map(|v| v as usize);
        let dict_id = versions::current_dict_id(&conn)?;
        (count, at, dict_id)
    };

    if !version_compress::should_retrain(zstd_count, trained_at) {
        return Ok(());
    }

    let max_samples = 20;
    let max_sample_size = 1024 * 1024;

    let rows: Vec<(String, Option<i64>, i64)> = {
        let conn = db.lock().map_err(|_| Error::Operation("DB lock poisoned".into()))?;
        conn
            .prepare("SELECT hash, dict_id, size FROM versions WHERE strategy = 'zstd' ORDER BY ts DESC LIMIT ?1")?
            .query_map([max_samples as i64], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, i64>(2)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };

    let mut samples = Vec::new();
    for (hash, dict_id, size) in &rows {
        require_hash(hash)?;
        let blob = versions_dir.join(format!("{hash}.zst"));
        if !blob.exists() {
            // The blob is not materialized yet (incl. an in-flight snapshot) — skip.
            continue;
        }
        regular_object(&blob)?;
        let compressed = std::fs::read(&blob).map_err(Error::Io)?;
        match version_compress::decompress_verified(&compressed, &dicts_dir, *dict_id, *size, hash) {
            Ok((data, _)) => {
                // Cap the sample size
                if data.len() <= max_sample_size {
                    samples.push(data);
                } else {
                    samples.push(data[..max_sample_size].to_vec());
                }
            }
            Err(_) => continue, // failed to decompress — skip
        }
        if samples.len() >= max_samples {
            break;
        }
    }

    if samples.len() < 4 {
        return Ok(()); // too few to train
    }

    // New dictionary id = max existing + 1 (or 1 if none).
    // The id is only used for the dict-<id>.zstd file name; it no longer
    // determines the retraining logic — zstd_count_at_train does that.
    let mut new_id = current_dict_id.unwrap_or(0) + 1;
    // Skip orphan dictionary files left by an interrupted training run.
    while version_compress::dict_file(&dicts_dir, new_id).try_exists()? {
        new_id += 1;
    }
    let dict_path = version_compress::train_dict(&dicts_dir, &samples, new_id)?;
    let dict_data = std::fs::read(&dict_path)?;
    let conn = db.lock().map_err(|_| Error::Operation("DB lock poisoned".into()))?;
    conn.execute(
        "INSERT INTO zstd_dicts (id, ts, size, zstd_count_at_train) VALUES (?1, ?2, ?3, ?4)",
        (new_id, now_millis(), dict_data.len() as i64, zstd_count as i64),
    )?;

    Ok(())
}

/// Publish verified restore data without deleting the live file first.
/// The unique temporary file stays on the destination volume and is cleaned
/// up on ordinary errors. A process crash may leave a temporary file behind.
fn atomic_write(dest: &Path, data: &[u8], replace_existing: bool) -> Result<()> {
    use std::io::Write;
    let mut tmp = restore_temp(dest)?;
    tmp.write_all(data)?;
    publish_temp(tmp, dest, replace_existing)
}

fn restore_temp(dest: &Path) -> Result<tempfile::NamedTempFile> {
    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| Error::Operation(format!("restore target has no parent: {}", dest.display())))?;
    Ok(tempfile::Builder::new().prefix(".patina-restore-").tempfile_in(parent)?)
}

fn publish_temp(tmp: tempfile::NamedTempFile, dest: &Path, replace_existing: bool) -> Result<()> {
    tmp.as_file().sync_all()?;
    // Never unlink the destination as a fallback. If it was absent when the
    // restore began, do not overwrite a file that appeared in the meantime.
    let published = if replace_existing {
        tmp.persist(dest)
    } else {
        tmp.persist_noclobber(dest)
    };
    published.map_err(|e| Error::Io(e.error))?;
    Ok(())
}

fn verify_restore_data(data: &[u8], expected_size: i64, expected_hash: &str) -> Result<()> {
    if u64::try_from(expected_size).ok() != Some(data.len() as u64)
        || blake3::hash(data).to_hex().as_str() != expected_hash
    {
        return Err(Error::Operation("version content failed integrity verification".into()));
    }
    Ok(())
}

/// Restore into an absent path only. Path history is not proof of ownership.
/// Existing files are never overwritten, even if they look like the original.
fn do_restore(
    db: &std::sync::Mutex<rusqlite::Connection>,
    versions_dir: &Path,
    id: i64,
) -> Result<String> {
    let conn = db.lock().map_err(|_| Error::Operation("DB lock poisoned".into()))?;
    let v = versions::get(&conn, id)?
        .ok_or_else(|| Error::Operation("version not found".into()))?;

    require_hash(&v.hash)?;
    let original = Path::new(&v.path);
    if !original.is_absolute() || original.file_name().is_none() {
        return Err(Error::InvalidPath(v.path.clone()));
    }
    let dest = match std::fs::symlink_metadata(original) {
        Ok(meta) if meta.is_file() => recovery_destination(original, id)?,
        Ok(_) => return Err(Error::Operation("restore target is not a regular file".into())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => original.to_path_buf(),
        Err(e) => return Err(Error::Io(e)),
    };

    let mut tmp = restore_temp(&dest)?;
    let size = u64::try_from(v.size).map_err(|_| Error::Operation("invalid version size".into()))?;
    match v.strategy.as_str() {
        "full" => {
            let path = versions_dir.join(&v.hash);
            regular_object(&path)?;
            let mut blob = std::fs::File::open(path)?;
            copy_verified(&mut blob, &mut tmp, size, &v.hash)?;
        }
        "zstd" => {
            use std::io::Write;
            let path = versions_dir.join(format!("{}.zst", &v.hash));
            regular_object(&path)?;
            let compressed = std::fs::read(path)?;
            let dicts_dir = version_compress::dicts_dir(versions_dir);
            let (data, _) = version_compress::decompress_verified(&compressed, &dicts_dir, v.dict_id, v.size, &v.hash)?;
            verify_restore_data(&data, v.size, &v.hash)?;
            tmp.write_all(&data)?;
        }
        "chunked" => {
            let chunks = versions::get_chunks(&conn, id)?.into_iter()
                .map(|(hash, size)| chunker::Chunk { hash, size }).collect::<Vec<_>>();
            chunker::write_verified_chunks(&versions_dir.join("chunks"), &chunks, size, &v.hash, &mut tmp)?;
        }
        _ => return Err(Error::Operation(format!("unknown strategy: {}", v.strategy))),
    }
    // Keep DB lock through verified publication; no safety snapshot is required
    // because recovery never replaces an existing pathname.
    publish_temp(tmp, &dest, false)?;
    drop(conn);
    Ok(dest.to_string_lossy().into_owned())
}

fn recovery_destination(original: &Path, id: i64) -> Result<std::path::PathBuf> {
    let parent = original.parent().ok_or_else(|| Error::InvalidPath(original.display().to_string()))?;
    // Keep the extension where it is safe and short; do not rely on the old
    // file name length or put untrusted database labels into a path.
    let extension = original.extension().and_then(|e| e.to_str())
        .filter(|e| !e.is_empty() && e.len() <= 16 && e.bytes().all(|b| b.is_ascii_alphanumeric()));
    for n in 1..=10000 {
        let mut name = format!("Patina-recovered-{id}-{n}");
        if let Some(ext) = extension { name.push('.'); name.push_str(ext); }
        let candidate = parent.join(name);
        match std::fs::symlink_metadata(&candidate) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(candidate),
            Err(e) => return Err(e.into()),
            Ok(_) => {},
        }
    }
    Err(Error::Operation("No free recovery destination".into()))
}

fn copy_verified<R: std::io::Read, W: std::io::Write>(input: &mut R, output: &mut W, size: u64, hash: &str) -> Result<()> {
    let mut buf = vec![0u8; 256 * 1024];
    let mut whole = blake3::Hasher::new();
    let mut total = 0u64;
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 { break; }
        total = total.checked_add(n as u64).filter(|&n| n <= size)
            .ok_or_else(|| Error::Operation("version exceeds expected size".into()))?;
        whole.update(&buf[..n]);
        output.write_all(&buf[..n])?;
    }
    if total != size || whole.finalize().to_hex().as_str() != hash {
        return Err(Error::Operation("version content failed integrity verification".into()));
    }
    Ok(())
}

/// Read-only audit. No object is deleted or metadata rewritten, even when
/// corruption is detected. Hold the same DB mutex as snapshot/restore/GC.
#[derive(serde::Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CasAudit {
    checked_versions: usize,
    valid_versions: usize,
    issues: Vec<CasIssue>,
    unreferenced_objects: Vec<String>,
    unclassified_entries: Vec<String>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct CasIssue {
    version_id: Option<i64>,
    kind: &'static str,
    detail: String,
}

fn regular_object(path: &Path) -> Result<()> {
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(Error::Operation(format!("not a regular CAS object: {}", path.display())));
    }
    Ok(())
}

fn audit_cas(conn: &rusqlite::Connection, store: &Path) -> Result<CasAudit> {
    use std::collections::HashSet;
    use std::path::PathBuf;
    for dir in [store.to_path_buf(), store.join("chunks"), store.join("dicts")] {
        match std::fs::symlink_metadata(&dir) {
            Ok(m) if m.is_dir() => {},
            Err(e) if dir != store && e.kind() == std::io::ErrorKind::NotFound => {},
            Ok(_) => return Err(Error::Operation(format!("invalid CAS directory: {}", dir.display()))),
            Err(e) => return Err(e.into()),
        }
    }
    let mut report = CasAudit::default();
    let mut expected = HashSet::<PathBuf>::new();
    let mut stmt = conn.prepare("SELECT id FROM versions ORDER BY id")?;
    let ids = stmt.query_map([], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // Include all manifest references, even malformed/orphaned rows, so an
    // object mentioned by a damaged manifest is not called unreferenced.
    let mut stmt = conn.prepare("SELECT DISTINCT chunk_hash FROM version_chunks")?;
    for hash in stmt.query_map([], |r| r.get::<_, String>(0))? {
        let hash = hash?;
        if valid_hash(&hash) { expected.insert(store.join("chunks").join(hash)); }
    }
    let orphan_rows: i64 = conn.query_row(
        "SELECT COUNT(*) FROM version_chunks c LEFT JOIN versions v ON v.id = c.version_id WHERE v.id IS NULL",
        [], |r| r.get(0))?;
    if orphan_rows != 0 {
        report.issues.push(CasIssue { version_id: None, kind: "orphan_manifest_rows", detail: orphan_rows.to_string() });
    }
    for id in ids {
        let v = versions::get(conn, id)?.ok_or_else(|| Error::Operation("version disappeared during audit".into()))?;
        report.checked_versions += 1;
        if valid_hash(&v.hash) {
            match v.strategy.as_str() {
                "full" => { expected.insert(store.join(&v.hash)); }
                "zstd" => { expected.insert(store.join(format!("{}.zst", v.hash))); }
                _ => {}
            }
        }
        let result: Result<Option<i64>> = (|| {
            if !valid_hash(&v.hash) { return Err(Error::Operation("invalid version hash".into())); }
            let size = u64::try_from(v.size).map_err(|_| Error::Operation("invalid version size".into()))?;
            match v.strategy.as_str() {
                "full" => {
                    let path = store.join(&v.hash);
                    regular_object(&path)?;
                    copy_verified(&mut std::fs::File::open(path)?, &mut std::io::sink(), size, &v.hash)?;
                }
                "zstd" => {
                    let path = store.join(format!("{}.zst", v.hash));
                    regular_object(&path)?;
                    // Current writer only uses zstd below CHUNK_THRESHOLD.
                    // Avoid allocating unbounded memory for corrupt metadata.
                    if size >= CHUNK_THRESHOLD || std::fs::metadata(&path)?.len() > 2 * CHUNK_THRESHOLD {
                        return Err(Error::Operation("zstd object exceeds audit size limit".into()));
                    }
                    let (_, actual) = version_compress::decompress_verified(&std::fs::read(path)?,
                        &version_compress::dicts_dir(store), v.dict_id, v.size, &v.hash)?;
                    return Ok(actual);
                }
                "chunked" => {
                    let mut stmt = conn.prepare("SELECT chunk_order, chunk_hash, chunk_size FROM version_chunks WHERE version_id = ?1 ORDER BY chunk_order")?;
                    let rows = stmt.query_map([id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))?;
                    let mut chunks = Vec::new();
                    for row in rows {
                        let (order, hash, size) = row?;
                        if order != chunks.len() as i64 || !valid_hash(&hash) || size <= 0 {
                            return Err(Error::Operation("invalid chunk manifest".into()));
                        }
                        regular_object(&store.join("chunks").join(&hash))?;
                        chunks.push(chunker::Chunk { hash, size });
                    }
                    if chunks.is_empty() { return Err(Error::Operation("empty chunk manifest".into())); }
                    chunker::write_verified_chunks(&store.join("chunks"), &chunks, size, &v.hash, &mut std::io::sink())?;
                }
                _ => return Err(Error::Operation("unknown version strategy".into())),
            }
            Ok(v.dict_id)
        })();
        match result {
            Ok(actual) => {
                report.valid_versions += 1;
                if actual != v.dict_id {
                    report.issues.push(CasIssue { version_id: Some(id), kind: "dictionary_mismatch",
                        detail: format!("recorded {:?}, verified {:?}", v.dict_id, actual) });
                }
            }
            Err(e) => {
                let kind = match &e {
                    Error::Io(io) if io.kind() == std::io::ErrorKind::NotFound => "missing_object",
                    _ => "verification_failed",
                };
                report.issues.push(CasIssue { version_id: Some(id), kind, detail: e.to_string() });
            }
        }
    }
    // Only classify canonical blob/chunk names. Dictionaries are deliberately
    // excluded: even an unregistered dictionary can decode a historical blob.
    for (dir, root) in [(store.to_path_buf(), true), (store.join("chunks"), false)] {
        match std::fs::symlink_metadata(&dir) {
            Ok(m) if m.is_dir() => {},
            Err(e) if !root && e.kind() == std::io::ErrorKind::NotFound => continue,
            Ok(_) => return Err(Error::Operation("CAS directory is not a directory".into())),
            Err(e) => return Err(e.into()),
        }
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if root && (name == "chunks" || name == "dicts") { continue; }
            let canonical = valid_hash(&name) || (root && name.strip_suffix(".zst").is_some_and(valid_hash));
            if canonical && entry.file_type()?.is_file() {
                if !expected.contains(&entry.path()) {
                    report.unreferenced_objects.push(entry.path().display().to_string());
                }
            } else {
                report.unclassified_entries.push(entry.path().display().to_string());
            }
        }
    }
    report.unreferenced_objects.sort();
    report.unclassified_entries.sort();
    Ok(report)
}

#[tauri::command]
pub async fn audit_version_store(app: AppHandle) -> Result<CasAudit> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.db()?;
        audit_cas(&conn, &state.versions_dir)
    }).await.map_err(|e| Error::Operation(format!("audit_version_store interrupted: {e}")))?
}

#[cfg(test)]
mod restore_tests {
    use super::*;

    #[test]
    fn replaces_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("file.txt");
        std::fs::write(&dest, b"old").unwrap();
        atomic_write(&dest, b"new", true).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn restores_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("file.txt");
        atomic_write(&dest, b"new", false).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"new");
    }

    #[test]
    fn does_not_overwrite_unexpected_file() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("file.txt");
        std::fs::write(&dest, b"unexpected").unwrap();
        assert!(atomic_write(&dest, b"new", false).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"unexpected");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn failed_publication_keeps_destination_and_cleans_temp() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("target");
        std::fs::create_dir(&dest).unwrap();
        std::fs::write(dest.join("keep.txt"), b"keep").unwrap();
        assert!(atomic_write(&dest, b"new", true).is_err());
        assert_eq!(std::fs::read(dest.join("keep.txt")).unwrap(), b"keep");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn rejects_wrong_size_or_hash() {
        let hash = blake3::hash(b"good").to_hex().to_string();
        assert!(verify_restore_data(b"good", 4, &hash).is_ok());
        assert!(verify_restore_data(b"good", 5, &hash).is_err());
        assert!(verify_restore_data(b"evil", 4, &hash).is_err());
        assert!(verify_restore_data(b"good", -1, &hash).is_err());
    }
}

#[cfg(test)]
mod cas_tests {
    use super::*;

    fn database() -> std::sync::Mutex<rusqlite::Connection> {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        for sql in [
            include_str!("../index/schema/0003_versions.sql"),
            include_str!("../index/schema/0010_version_label.sql"),
            include_str!("../index/schema/0011_version_strategy.sql"),
            include_str!("../index/schema/0012_version_chunks.sql"),
            include_str!("../index/schema/0013_dict_zstd_count.sql"),
        ] { conn.execute_batch(sql).unwrap(); }
        std::sync::Mutex::new(conn)
    }

    fn samples() -> Vec<Vec<u8>> {
        (0..64).map(|i| format!("Sample document #{i}: common text pattern, shared words {i}. ")
            .repeat(100).into_bytes()).collect()
    }

    #[test]
    fn audit_reports_missing_corrupt_and_unreferenced_without_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path();
        let db = database();
        let conn = db.lock().unwrap();
        let good = blake3::hash(b"good").to_hex().to_string();
        let bad = blake3::hash(b"bad").to_hex().to_string();
        let missing = blake3::hash(b"missing").to_hex().to_string();
        let orphan = blake3::hash(b"orphan").to_hex().to_string();
        std::fs::write(store.join(&good), b"good").unwrap();
        std::fs::write(store.join(&bad), b"xxx").unwrap();
        std::fs::write(store.join(&orphan), b"orphan").unwrap();
        for (path, hash, size) in [("a", &good, 4), ("b", &bad, 3), ("c", &missing, 7)] {
            versions::insert(&conn, path, 1, size, hash, "v1", "full", None).unwrap();
        }
        let report = audit_cas(&conn, store).unwrap();
        assert_eq!(report.checked_versions, 3);
        assert_eq!(report.valid_versions, 1);
        assert_eq!(report.issues.len(), 2);
        assert!(report.issues.iter().any(|i| i.kind == "missing_object"));
        assert_eq!(report.unreferenced_objects, vec![store.join(&orphan).display().to_string()]);
        assert_eq!(std::fs::read(store.join(&bad)).unwrap(), b"xxx");
        assert!(store.join(&orphan).exists());
        assert_eq!(versions::count_for(&conn, "b").unwrap(), 1);
    }

    #[test]
    fn audit_reports_dictionary_mismatch_without_rewriting() {
        let dir = tempfile::tempdir().unwrap();
        let db = database();
        let src = dir.path().join("source.txt");
        let store = dir.path().join("versions");
        std::fs::create_dir(&store).unwrap();
        std::fs::write(&src, b"plain payload").unwrap();
        do_snapshot(&db, &store, src.to_str().unwrap()).unwrap();
        let conn = db.lock().unwrap();
        conn.execute("UPDATE versions SET dict_id = 99", []).unwrap();
        let report = audit_cas(&conn, &store).unwrap();
        assert_eq!(report.valid_versions, 1);
        assert_eq!(report.issues[0].kind, "dictionary_mismatch");
        assert_eq!(versions::list_for(&conn, src.to_str().unwrap()).unwrap()[0].dict_id, Some(99));
    }

    #[test]
    fn audit_rejects_invalid_manifest_and_preserves_references() {
        let dir = tempfile::tempdir().unwrap();
        let db = database();
        let conn = db.lock().unwrap();
        let hash = blake3::hash(b"abc").to_hex().to_string();
        let chunks = dir.path().join("chunks");
        std::fs::create_dir(&chunks).unwrap();
        std::fs::write(chunks.join(&hash), b"abc").unwrap();
        let id = versions::insert(&conn, "a", 1, 3, &hash, "v1", "chunked", None).unwrap();
        versions::insert_chunks(&conn, id, &[chunker::Chunk { hash: hash.clone(), size: 3 }]).unwrap();
        assert_eq!(audit_cas(&conn, dir.path()).unwrap().valid_versions, 1);
        conn.execute("UPDATE version_chunks SET chunk_order = 2", []).unwrap();
        let report = audit_cas(&conn, dir.path()).unwrap();
        assert_eq!(report.valid_versions, 0);
        assert_eq!(report.issues.len(), 1);
        assert!(report.unreferenced_objects.is_empty());
    }

    #[test]
    fn reuses_blob_after_dictionary_training_and_repairs_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("versions");
        std::fs::create_dir(&store).unwrap();
        let db = database();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        let data = b"Sample document content with common text pattern. ".repeat(80);
        std::fs::write(&a, &data).unwrap();
        std::fs::write(&b, &data).unwrap();
        let a = a.to_str().unwrap();
        let b = b.to_str().unwrap();
        do_snapshot(&db, &store, a).unwrap();
        let hash = blake3::hash(&data).to_hex().to_string();
        let blob = store.join(format!("{hash}.zst"));
        let original = std::fs::read(&blob).unwrap();
        version_compress::train_dict(&version_compress::dicts_dir(&store), &samples(), 1).unwrap();
        {
            let conn = db.lock().unwrap();
            assert_eq!(versions::insert_dict(&conn, 1, 100, 1).unwrap(), 1);
            conn.execute("UPDATE versions SET dict_id = 1", []).unwrap();
        }
        do_snapshot(&db, &store, b).unwrap();
        let conn = db.lock().unwrap();
        assert_eq!(versions::list_for(&conn, a).unwrap()[0].dict_id, None);
        assert_eq!(versions::list_for(&conn, b).unwrap()[0].dict_id, None);
        assert_eq!(std::fs::read(&blob).unwrap(), original);
    }

    #[test]
    fn chunk_manifest_failure_leaves_no_version_and_can_retry() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("versions");
        std::fs::create_dir(&store).unwrap();
        let db = database();
        let src = dir.path().join("large.bin");
        std::fs::write(&src, vec![42u8; CHUNK_THRESHOLD as usize]).unwrap();
        let path = src.to_str().unwrap();
        db.lock().unwrap().execute_batch("CREATE TRIGGER reject_chunk BEFORE INSERT ON version_chunks BEGIN SELECT RAISE(ABORT, 'injected'); END;").unwrap();
        assert!(do_snapshot(&db, &store, path).is_err());
        {
            let conn = db.lock().unwrap();
            assert!(versions::list_for(&conn, path).unwrap().is_empty());
            conn.execute_batch("DROP TRIGGER reject_chunk").unwrap();
        }
        do_snapshot(&db, &store, path).unwrap();
        let conn = db.lock().unwrap();
        assert_eq!(versions::list_for(&conn, path).unwrap().len(), 1);
    }

    #[test]
    fn streaming_chunked_restore_roundtrip_and_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("versions");
        std::fs::create_dir(&store).unwrap();
        let db = database();
        let src = dir.path().join("large.bin");
        let original = vec![42u8; CHUNK_THRESHOLD as usize + 1];
        std::fs::write(&src, &original).unwrap();
        let path = src.to_str().unwrap();
        do_snapshot(&db, &store, path).unwrap();
        let (id, last_hash) = {
            let conn = db.lock().unwrap();
            let v = versions::list_for(&conn, path).unwrap().remove(0);
            let chunks = versions::get_chunks(&conn, v.id).unwrap();
            assert!(chunks.len() > 1);
            (v.id, chunks.last().unwrap().0.clone())
        };
        std::fs::write(&src, b"current").unwrap();
        let recovered = do_restore(&db, &store, id).unwrap();
        assert_eq!(std::fs::read(&recovered).unwrap(), original);
        assert_eq!(std::fs::read(&src).unwrap(), b"current");
        let another = do_restore(&db, &store, id).unwrap();
        assert_ne!(another, recovered);
        assert_eq!(std::fs::read(&another).unwrap(), original);
        std::fs::write(&src, b"keep me").unwrap();
        std::fs::write(store.join("chunks").join(last_hash), b"corrupt").unwrap();
        assert!(do_restore(&db, &store, id).is_err());
        assert_eq!(std::fs::read(&src).unwrap(), b"keep me");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 4);
    }

    #[test]
    fn failed_restore_io_is_not_success() {
        struct Full;
        impl std::io::Write for Full {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from(std::io::ErrorKind::StorageFull))
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let data = b"data";
        let hash = blake3::hash(data).to_hex().to_string();
        let mut input = &data[..];
        assert!(matches!(copy_verified(&mut input, &mut Full, 4, &hash),
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::StorageFull));
    }

    #[test]
    fn missing_snapshot_source_does_not_create_history() {
        let tmp = tempfile::tempdir().unwrap();
        let db = database();
        let source = tmp.path().join("gone");
        let path = source.to_str().unwrap();
        assert!(do_snapshot(&db, tmp.path(), path).is_err());
        assert!(do_snapshot(&db, tmp.path(), tmp.path().to_str().unwrap()).is_err());
        assert!(versions::list_for(&db.lock().unwrap(), path).unwrap().is_empty());
    }

    #[test]
    fn streaming_full_copy_checks_size_and_hash() {
        let bytes = vec![7u8; 700_000];
        let hash = blake3::hash(&bytes).to_hex().to_string();
        let mut out = Vec::new();
        copy_verified(&mut bytes.as_slice(), &mut out, bytes.len() as u64, &hash).unwrap();
        assert_eq!(out, bytes);
        assert!(copy_verified(&mut bytes.as_slice(), &mut std::io::sink(), 1, &hash).is_err());
        assert!(copy_verified(&mut bytes.as_slice(), &mut std::io::sink(), bytes.len() as u64 + 1, &hash).is_err());
        assert!(copy_verified(&mut bytes.as_slice(), &mut std::io::sink(), bytes.len() as u64, "bad").is_err());
    }

    #[test]
    fn release01_recovery_does_not_replace_unrelated_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("versions");
        std::fs::create_dir(&store).unwrap();
        let db = database();
        let src = dir.path().join("document.txt");
        let path = src.to_str().unwrap();
        std::fs::write(&src, b"old content").unwrap();
        do_snapshot(&db,&store,path).unwrap();
        let id = versions::list_for(&db.lock().unwrap(),path).unwrap()[0].id;
        std::fs::write(&src,b"unrelated").unwrap();
        let recovered = do_restore(&db,&store,id).unwrap();
        assert_ne!(Path::new(&recovered),src.as_path());
        assert_eq!(std::fs::read(&src).unwrap(),b"unrelated");
        assert_eq!(std::fs::read(recovered).unwrap(),b"old content");
        std::fs::remove_file(&src).unwrap();
        do_restore(&db,&store,id).unwrap();
        assert_eq!(std::fs::read(&src).unwrap(),b"old content");
        db.lock().unwrap().execute("UPDATE versions SET hash='../outside' WHERE id=?1",[id]).unwrap();
        assert!(do_restore(&db,&store,id).is_err());
        assert_eq!(std::fs::read(&src).unwrap(),b"old content");
    }

    #[test]
    fn concurrent_snapshots_share_one_valid_blob() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("versions");
        std::fs::create_dir(&store).unwrap();
        let db = database();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        std::fs::write(&a, b"same payload").unwrap();
        std::fs::write(&b, b"same payload").unwrap();
        std::thread::scope(|scope| {
            let first = scope.spawn(|| do_snapshot(&db, &store, a.to_str().unwrap()));
            let second = scope.spawn(|| do_snapshot(&db, &store, b.to_str().unwrap()));
            first.join().unwrap().unwrap();
            second.join().unwrap().unwrap();
        });
        assert_eq!(std::fs::read_dir(&store).unwrap().count(), 1);
        let conn = db.lock().unwrap();
        assert_eq!(versions::zstd_count(&conn).unwrap(), 2);
    }
}

#[tauri::command]
pub async fn snapshot_version(app: AppHandle, path: String) -> Result<Vec<Version>> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let _guard = crate::fs::guard::mutation_lock()?;
        crate::fs::guard::check(&crate::fs::guard::storage_root(&state)?, Path::new(&path))?;
        do_snapshot(&state.db, &state.versions_dir, &path)?;
        // Train/retrain the dictionary (for the zstd strategy)
        let _ = maybe_train_dict_with_dir(&state.db, &state.versions_dir);
        let conn = state.db_read()?;
        versions::list_for(&conn, &path)
    })
    .await
    .map_err(|e| Error::Operation(format!("snapshot_version interrupted: {e}")))?
}

#[tauri::command]
pub async fn list_versions(app: AppHandle, path: String) -> Result<Vec<Version>> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.db_read()?;
        versions::list_for(&conn, &path)
    })
    .await
    .map_err(|e| Error::Operation(format!("list_versions interrupted: {e}")))?
}

#[tauri::command]
pub async fn restore_version(app: AppHandle, id: i64) -> Result<String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let _guard = crate::fs::guard::mutation_lock()?;
        {
            let conn = state.db()?;
            let version = versions::get(&conn, id)?.ok_or_else(|| Error::Operation("version not found".into()))?;
            crate::fs::guard::check(&crate::fs::guard::storage_root(&state)?, Path::new(&version.path))?;
        }
        do_restore(&state.db, &state.versions_dir, id)
    })
    .await
    .map_err(|e| Error::Operation(format!("restore_version interrupted: {e}")))?
}

/// Delete a version manifest by ID. CAS objects are retained conservatively.
/// The only remaining version cannot be deleted.
#[tauri::command]
pub async fn delete_version(app: AppHandle, id: i64) -> Result<Vec<Version>> {
    tauri::async_runtime::spawn_blocking(move || -> Result<Vec<Version>> {
        let state = app.state::<AppState>();

        // C4: the entire critical section is under a single state.db()
        // acquisition. Then no concurrent snapshot can squeeze between the
        // refcount check and the physical remove_file and reference the same
        // content-addressed object. Holding the DB mutex across the unlink here
        // is deliberate: version operations are serialized on one connection
        // anyway, and the unlink itself is short and does not re-enter the DB.
        let versions = {
            let conn = state.db()?;

            // Metadata of the version being deleted + protection against deleting the only one.
            let v = versions::get(&conn, id)?
                .ok_or_else(|| Error::Operation("version not found".into()))?;
            if versions::count_for(&conn, &v.path)? <= 1 {
                return Err(Error::Operation("cannot delete the only version".into()));
            }

        // A corrupt key must not turn a metadata deletion into a filesystem
        // operation. Preserve orphaned CAS objects for explicit future recovery/GC.
        require_hash(&v.hash)?;
        if v.strategy == "chunked" {
            for (hash, _) in versions::get_chunks(&conn, id)? { require_hash(&hash)?; }
        }
        versions::delete(&conn, id)?
            .ok_or_else(|| Error::Operation("version not found".into()))?;

        // The updated list — while we still hold the same conn.
        versions::list_for(&conn, &v.path)?
        };

        Ok(versions)
    })
    .await
    .map_err(|e| Error::Operation(format!("delete_version interrupted: {e}")))?
}
