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
use crate::index::versions::{self, Version};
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
        return Ok(());
    }

    let file_size = meta.len();
    let chunks_dir = versions_dir.join("chunks");
    let dicts_dir = version_compress::dicts_dir(versions_dir);

    if file_size < CHUNK_THRESHOLD {
        // ── zstd strategy ──
        // One disk pass: obtain both the hash (for CAS addressing and the
        // "did the file change" check) and the bytes (for compression) in one read.
        let (hash, file_data) = hasher::hash_and_read(path).map_err(Error::Io)?;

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
        let actual_dict = match std::fs::read(&blob) {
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
        let blob = versions_dir.join(format!("{hash}.zst"));
        if !blob.exists() {
            // The blob is not materialized yet (incl. an in-flight snapshot) — skip.
            continue;
        }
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

/// Restore a version: snapshot the current state, then replace the file's
/// contents with the version's data.
fn do_restore(
    db: &std::sync::Mutex<rusqlite::Connection>,
    versions_dir: &Path,
    id: i64,
) -> Result<()> {
    let conn = db.lock().map_err(|_| Error::Operation("DB lock poisoned".into()))?;
    let v = versions::get(&conn, id)?
        .ok_or_else(|| Error::Operation("version not found".into()))?;

    // Distinguish an absent target from a failed snapshot of an existing file.
    // Reject non-regular targets (including symlinks) rather than replacing them.
    let dest = Path::new(&v.path);
    let replace_existing = match std::fs::symlink_metadata(dest) {
        Ok(meta) if meta.is_file() => true,
        Ok(_) => return Err(Error::Operation("restore target is not a regular file".into())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(Error::Io(e)),
    };

    let mut tmp = restore_temp(dest)?;
    let size = u64::try_from(v.size).map_err(|_| Error::Operation("invalid version size".into()))?;
    match v.strategy.as_str() {
        "full" => {
            let mut blob = std::fs::File::open(versions_dir.join(&v.hash))?;
            copy_verified(&mut blob, &mut tmp, size, &v.hash)?;
        }
        "zstd" => {
            use std::io::Write;
            let compressed = std::fs::read(versions_dir.join(format!("{}.zst", &v.hash)))?;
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
    drop(conn);
    if replace_existing {
        do_snapshot(db, versions_dir, &v.path)?;
    }
    publish_temp(tmp, dest, replace_existing)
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
        do_restore(&db, &store, id).unwrap();
        assert_eq!(std::fs::read(&src).unwrap(), original);
        std::fs::write(&src, b"keep me").unwrap();
        std::fs::write(store.join("chunks").join(last_hash), b"corrupt").unwrap();
        assert!(do_restore(&db, &store, id).is_err());
        assert_eq!(std::fs::read(&src).unwrap(), b"keep me");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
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
pub async fn restore_version(app: AppHandle, id: i64) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        do_restore(&state.db, &state.versions_dir, id)
    })
    .await
    .map_err(|e| Error::Operation(format!("restore_version interrupted: {e}")))?
}

/// Delete a file version by id. If a blob/chunk has no more references, it is
/// also removed from disk. The only remaining version cannot be deleted.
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

        // Collect chunk hashes BEFORE delete (it removes version_chunks).
        let chunk_hashes: Vec<String> = if v.strategy == "chunked" {
            versions::get_chunks(&conn, id)?
                .into_iter()
                .map(|(h, _)| h)
                .collect()
        } else {
            Vec::new()
        };

        // Delete the version row (and its version_chunks).
        versions::delete(&conn, id)?
                .ok_or_else(|| Error::Operation("version not found".into()))?;

            let versions_dir = &state.versions_dir;

            // Blob (full/zstd) — only if the hash has no more references.
            if versions::hash_refcount(&conn, &v.hash)? == 0 {
            match v.strategy.as_str() {
                "full" => {
                    let _ = std::fs::remove_file(versions_dir.join(&v.hash));
                }
                "zstd" => {
                    let _ = std::fs::remove_file(versions_dir.join(format!("{}.zst", &v.hash)));
                }
                _ => {}
            }
        }

        // Orphaned chunks.
        if !chunk_hashes.is_empty() {
            let chunks_dir = versions_dir.join("chunks");
            for ch in &chunk_hashes {
                if versions::chunk_refcount(&conn, ch)? == 0 {
                    let _ = std::fs::remove_file(chunks_dir.join(ch));
                }
            }
        }

        // The updated list — while we still hold the same conn.
        versions::list_for(&conn, &v.path)?
        };

        Ok(versions)
    })
    .await
    .map_err(|e| Error::Operation(format!("delete_version interrupted: {e}")))?
}
