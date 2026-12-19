//! Live index: background build + recursive watching of the root +
//! incremental targeted updates (upsert/delete of specific paths from watcher
//! events) instead of a full rescan. Link edges (dependencies/back-references)
//! are also built here from file contents.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::io::Read;
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use notify::{recommended_watcher, Event, RecursiveMode, Watcher};
use tauri::{AppHandle, Emitter, Manager};

use crate::error::{Error, Result};
use crate::index::file_index::{self, IndexRow};
use crate::index::{content_index, edges};
use crate::index::text_detect;
use crate::indexer::{build_row, links};
use crate::state::AppState;

pub(crate) const SCAN_LIMIT: usize = 50_000;
const CONTENT_BUDGET: usize = 64 * 1024 * 1024;
const EDGE_BUDGET: usize = 200_000;
const PATH_BUDGET: usize = 32 * 1024 * 1024;
const EDGE_BYTES_BUDGET: usize = 32 * 1024 * 1024;
const WATCH_QUEUE: usize = 128;
static WATCH_GENERATION: AtomicU64 = AtomicU64::new(1);
static START_REQUEST: AtomicU64 = AtomicU64::new(0);
// Serialize disk observation through SQL publication, including watcher updates.
static INDEX_GATE: Mutex<()> = Mutex::new(());
static START_GATE: Mutex<()> = Mutex::new(());
fn index_gate() -> Result<MutexGuard<'static, ()>> {
    INDEX_GATE.lock().map_err(|_| Error::Operation("index gate poisoned".into()))
}

fn read_body(path: &Path) -> Result<String> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?.take(text_detect::MAX_FILE + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > text_detect::MAX_FILE {
        return Err(Error::Operation(format!("file grew during indexing: {}", path.display())));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}
fn budget_add(used: usize, next: usize, limit: usize) -> Result<usize> {
    used.checked_add(next).filter(|n| *n <= limit)
        .ok_or_else(|| Error::Operation("index resource budget exceeded; previous index retained".into()))
}
const MENTION_SCAN_CAP: usize = 100_000; // upper bound of the body for the mention scan

/// Explicit outgoing edges of a single file from its body (links/imports,
/// resolved to existing paths). The mention layer is NOT built here — it
/// requires a shared name map and is rebuilt on a full reindex.
///
/// `known_paths`: set of all normalized file paths in the subtree — used for
/// O(1) existence checks in `resolve()` instead of `fs::metadata` per candidate.
pub(crate) fn explicit_out_edges(
    src_path: &str,
    body: &str,
    known_paths: Option<&HashSet<String>>,
) -> Result<Vec<(String, String)>> {
    let mut edge_bytes = 0usize;
    let ext = ext_lower(src_path);
    let kind = links::kind_for(&ext);
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for raw in links::extract_targets(&ext, body) {
        if let Some(dst) = links::resolve(src_path, &raw, known_paths)
            && dst != src_path
            && seen.insert(dst.clone())
        {
            budget_add(out.len(), 1, EDGE_BUDGET)?;
            edge_bytes = budget_add(edge_bytes, dst.len() + kind.len(), EDGE_BYTES_BUDGET)?;
            out.push((dst, kind.to_string()));
        }
    }
    Ok(out)
}

/// The full set of subtree edges: explicit links/imports + a mention layer by
/// unique file name (discovery). Built from the already-read bodies.
pub(crate) fn build_edges(
    app: &AppHandle,
    root: &str,
    content_rows: &[content_index::ContentRow],
    rows: &[IndexRow],
) -> Result<Vec<(String, String, String)>> {
    use aho_corasick::AhoCorasickBuilder;

    // Build an in-memory set of all normalized file paths in the subtree.
    let known_paths: HashSet<String> = rows.iter().map(|r| crate::index::path_key::normalize(&r.path)).collect();

    // basename(lower) -> the unique path (None if the name is not unique).
    let mut by_name: HashMap<String, Option<String>> = HashMap::new();
    for r in rows {
        // Folders are not mention targets: "depending" on a folder via text is
        // meaningless, and its name (often a common word) breeds false edges.
        if r.is_dir {
            continue;
        }
        by_name
            .entry(r.name.to_lowercase())
            .and_modify(|v| *v = None)
            .or_insert_with(|| Some(r.path.clone()));
    }

    let mut edge_bytes = 0usize;
    let mut out: Vec<(String, String, String)> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();

    // 1) Explicit links/imports.
    for cr in content_rows {
        for (dst, kind) in explicit_out_edges(&cr.path, &cr.body, Some(&known_paths))? {
            if seen.insert((cr.path.clone(), dst.clone())) {
                budget_add(out.len(), 1, EDGE_BUDGET)?;
                edge_bytes = budget_add(edge_bytes, cr.path.len() + dst.len() + kind.len(), EDGE_BYTES_BUDGET)?;
                out.push((cr.path.clone(), dst, kind));
            }
        }
    }

    // 2) Mentions by unique name (the discovery layer). We take only names
    //    WITH AN EXTENSION (containing '.') and length ≥ 4: this filters out
    //    "bare" word-names (center, index, montserrat) that coincide with
    //    ordinary words in text (CSS: text-align: center) and breed false
    //    links. Names with an extension (utils.js, notes.md) stay.
    let unique: Vec<(String, String)> = by_name
        .into_iter()
        .filter_map(|(name, p)| p.map(|path| (name, path)))
        .filter(|(name, _)| name.len() >= 4 && name.contains('.'))
        .collect();

    if unique.is_empty() {
        return Ok(out);
    }

    // One Aho-Corasick automaton for all names: each body is scanned in a
    // single pass (O(body length + number of matches)) instead of iterating all
    // names over every body — this removes the former quadratic cost.
    let patterns: Vec<&str> = unique.iter().map(|(name, _)| name.as_str()).collect();
    let ac = match AhoCorasickBuilder::new()
        .ascii_case_insensitive(true)
        .build(&patterns) 
    {
        Ok(ac) => ac,
        Err(e) => return Err(Error::Operation(format!("mention index: {e}"))),
    };

    let total = content_rows.len();
    for (i, cr) in content_rows.iter().enumerate() {
        let body = &cr.body;
        let slice = if body.len() > MENTION_SCAN_CAP {
            let mut end = MENTION_SCAN_CAP;
            while end > 0 && !body.is_char_boundary(end) {
                end -= 1;
            }
            &body[..end]
        } else {
            &body[..]
        };
        // Search the original-case slice directly — no to_lowercase() allocation.
        let hb = slice.as_bytes();
        // A match counts only as a SEPARATE token: the name must not be part of
        // a longer word/name. Otherwise "pt.js" is caught inside "scri[pt.js]"
        // — hence a false edge index.html -> pt.js.
        let nameish = |c: u8| c.is_ascii_alphanumeric() || c == b'.' || c == b'_' || c == b'-';
        let mut matched: HashSet<usize> = HashSet::new();
        for m in ac.find_iter(slice) {
            let (s, e) = (m.start(), m.end());
            let left_ok = s == 0 || !nameish(hb[s - 1]);
            let right_ok = e >= hb.len() || !nameish(hb[e]);
            if left_ok && right_ok {
                matched.insert(m.pattern().as_usize());
                if matched.len() == unique.len() {
                    break; // all names already found — no point scanning further
                }
            }
        }
        for idx in matched {
            let dst = &unique[idx].1;
            if dst.as_str() == cr.path {
                continue;
            }
            if seen.insert((cr.path.clone(), dst.clone())) {
                budget_add(out.len(), 1, EDGE_BUDGET)?;
                edge_bytes = budget_add(edge_bytes, cr.path.len() + dst.len() + "mention".len(), EDGE_BYTES_BUDGET)?;
                out.push((cr.path.clone(), dst.clone(), "mention".to_string()));
            }
        }

        // Live progress for the relations phase. Adaptive step + always a final
        // emit, otherwise for folders < 200 files the counter froze at 0/total.
        let step = (total / 20).clamp(1, 200);
        if (i + 1) % step == 0 || i + 1 == total {
            let _ = app.emit(
                "index:progress",
                serde_json::json!({ "root": root, "count": i + 1, "total": total, "phase": "relations" }),
            );
        }
    }

    Ok(out)
}

/// Update one path atomically; an unreadable path is not a deleted path.
fn apply_change(app: &AppHandle, content_active: bool, path: &Path) -> Result<()> {
    if text_detect::is_ignored_path(path) { return Ok(()); }
    let state = app.state::<AppState>();
    let pstr = path.to_string_lossy().into_owned();
    let row = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Some(build_row(path).ok_or_else(|| Error::Operation(format!("cannot index metadata: {}", path.display())))?),
        Ok(_) => return Err(Error::Operation(format!("non-regular path changed; full rescan required: {}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if row.as_ref().is_some_and(|r| r.is_dir) {
        return Err(Error::Operation("path became a directory; full rescan required".into()));
    }
    let body = if let Some(r) = &row {
        if content_active && !r.is_dir && text_detect::is_text(path, r.size)? { Some(read_body(path)?) } else { None }
    } else { None };
    let derived = match &body {
        Some(b) => explicit_out_edges(&pstr, b, None)?,
        None => Vec::new(),
    };
    let mut conn = state.db()?;
    publish_change(&mut conn, &pstr, row.as_ref(), body.as_deref(), &derived)
}

/// The old body is removed even when the file is no longer eligible for FTS.
/// A name-only watcher invalidates old content for changed files, not user links.
fn publish_change(conn: &mut rusqlite::Connection, path: &str, row: Option<&IndexRow>,
                  body: Option<&str>, derived: &[(String, String)]) -> Result<()> {
    let tx = conn.transaction()?;
    content_index::ensure_table(&tx)?;
    if let Some(row) = row {
        file_index::delete_path(&tx, path)?;
        file_index::upsert_one(&tx, row)?;
        content_index::delete_path(&tx, path)?;
        if let Some(body) = body { content_index::upsert_one(&tx, path, body)?; }
        edges::replace_derived_for_src(&tx, path, derived)?;
    } else {
        file_index::delete_path(&tx, path)?;
        edges::purge_derived(&tx, path)?;
        content_index::delete_path(&tx, path)?;
    }
    tx.commit()?;
    Ok(())
}

/// Full (re)build of the root index — runs in the background.
pub(crate) fn build_all(app: &AppHandle, root: &str, content: bool) -> Result<()> {
    let _gate = index_gate()?;
    let state = app.state::<AppState>();
    let (active, effective_content) = {
        let info = state.index_info()?;
        let active = info.root.as_deref() == Some(root);
        (active, content || (active && info.content_active))
    };
    let result = build_all_locked(app, root, effective_content);
    if active {
        let mut info = state.index_info()?;
        if result.is_err() { info.dirty = true; }
        else if !info.dirty { info.content_active = effective_content; }
        // A dirty watcher still requires start_index to reattach it.
    }
    result
}

fn build_all_locked(app: &AppHandle, root: &str, content: bool) -> Result<()> {
    if !Path::new(root).is_dir() { return Err(Error::NotADirectory(root.into())); }
    let state = app.state::<AppState>();
    let mut body_bytes = 0usize;
    let mut path_bytes = 0usize;
    let mut keys = HashSet::new();
    let mut rows: Vec<IndexRow> = Vec::new();
    let mut content_rows: Vec<content_index::ContentRow> = Vec::new();
    let mut since_emit = 0usize;
    for entry in walkdir::WalkDir::new(root)
        .min_depth(1)
        .into_iter()
        .filter_entry(|e| !text_detect::is_ignored_dir(e))
    {
        let entry = entry.map_err(|e| Error::Operation(format!("index scan incomplete: {e}")))?;
        if rows.len() >= SCAN_LIMIT {
            return Err(Error::Operation(format!("index scan exceeds {SCAN_LIMIT} entries; previous index retained")));
        }
        let path = entry.path();
        {
            let row = build_row(path).ok_or_else(|| Error::Operation(format!("cannot index metadata: {}", path.display())))?;
            if content
                && entry.file_type().is_file()
                && !row.is_dir
                && text_detect::is_text(path, row.size)?
            {
                let body = read_body(path)?;
                body_bytes = budget_add(body_bytes, body.len(), CONTENT_BUDGET)?;
                content_rows.push(content_index::ContentRow { path: row.path.clone(), body });
            }
            path_bytes = budget_add(path_bytes, row.path.len() + row.name.len(), PATH_BUDGET)?;
            if !keys.insert(crate::index::path_key::normalize(&row.path)) {
                return Err(Error::Operation(format!("ambiguous index path: {}", row.path)));
            }
            rows.push(row);
            // Live progress for the UI.
            since_emit += 1;
            if since_emit >= 200 {
                since_emit = 0;
                let _ = app.emit(
                    "index:progress",
                    serde_json::json!({ "root": root, "count": rows.len(), "phase": "scan" }),
                );
            }
        }
    }
    let derived = if content {
        // Building edges can take noticeable time — a separate UI phase;
        // build_edges emits incremental progress internally.
        let _ = app.emit(
            "index:progress",
            serde_json::json!({ "root": root, "count": 0, "total": content_rows.len(), "phase": "relations" }),
        );
        // Content + link edges are built from the same read bodies.
        Some(build_edges(app, root, &content_rows, &rows)?)
    } else { None };
    let mut conn = state.db()?;
    publish_index(&mut conn, root, &rows, derived.as_ref().map(|edges| (content_rows.as_slice(), edges.as_slice())))
}

/// Publish one complete scan as one SQLite transaction. No reader can see
/// file names from the new generation together with content from a failed
/// generation. A name-only build intentionally does not replace content.
fn publish_index(
    conn: &mut rusqlite::Connection, root: &str, rows: &[IndexRow],
    content: Option<(&[content_index::ContentRow], &[(String,String,String)])>,
) -> Result<()> {
    let tx = conn.transaction()?;
    file_index::replace_subtree_in_transaction(&tx, root, rows)?;
    if let Some((bodies, derived)) = content {
        content_index::ensure_table(&tx)?;
        content_index::replace_subtree_in_transaction(&tx, root, bodies)?;
        edges::replace_derived_subtree_in_transaction(&tx, root, derived)?;
    }
    tx.commit()?;
    Ok(())
}

fn publish_build_result(app: &AppHandle, root: &str, content: bool) -> Result<()> {
    let _gate = index_gate()?;
    let result = build_all_locked(app, root, content);
    let state = app.state::<AppState>();
    state.index_info()?.dirty = result.is_err();
    match &result {
        Ok(()) => {
            let _ = app.emit("index:ready", root);
            if content { let _ = app.emit("index:content-ready", root); }
        }
        Err(error) => { let _ = app.emit("index:error", serde_json::json!({"root": root, "error": error.to_string()})); }
    }
    result
}

/// A bounded queue keeps the native watcher callback non-blocking during a scan.
/// If notifications are lost or a directory moved in, require a fresh scan.
fn watch_updates(app: AppHandle, root: String, generation: u64,
                 rx: mpsc::Receiver<notify::Result<Event>>, overflow: Arc<AtomicBool>) {
    loop {
        let event = match rx.recv_timeout(std::time::Duration::from_millis(250)) {
            Ok(event) => Some(event),
            Err(mpsc::RecvTimeoutError::Timeout) if overflow.load(Ordering::Acquire) => None,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let result = (|| -> Result<()> {
            let _gate = index_gate()?;
            let state = app.state::<AppState>();
            let content_active = {
                let info = state.index_info()?;
                if info.watch_generation != generation || info.root.as_deref() != Some(root.as_str()) {
                    overflow.store(false, Ordering::Release);
                    return Ok(()); // event from a replaced watcher
                }
                if info.dirty {
                    overflow.store(false, Ordering::Release);
                    return Ok(()); // a full scan is needed first
                }
                info.content_active
            };
            let update = (|| -> Result<()> {
                if overflow.swap(false, Ordering::AcqRel) {
                    return Err(Error::Operation("watcher queue overflow; full rescan required".into()));
                }
                let Some(event) = event else { return Ok(()); };
                let ev = event.map_err(|e| Error::Operation(e.to_string()))?;
                if ev.need_rescan() { return Err(Error::Operation("watcher requires full rescan".into())); }
                for p in &ev.paths {
                    if text_detect::is_ignored_path(p) { continue; }
                    if p.is_dir() {
                        // Updating just the directory row would miss moved-in descendants.
                        return Err(Error::Operation("directory changed; full rescan required".into()));
                    }
                    apply_change(&app, content_active, p)?;
                }
                Ok(())
            })();
            match update {
                Ok(()) => { let _ = app.emit("index:changed", ()); }
                Err(error) => {
                    state.index_info()?.dirty = true;
                    let _ = app.emit("index:error", serde_json::json!({"root": root, "error": error.to_string()}));
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            let _ = app.emit("index:error", serde_json::json!({"root": root, "error": error.to_string()}));
        }
    }
}

/// The index (re)build strategy when `start_index` is called for a root.
#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
enum IndexPlan {
    /// Full build: a new root, a force, or content requested for the first time.
    FullBuild,
    /// Same root and not a force — a rescan with content_active flag.
    Rescan,
}

/// The decision is extracted into a pure function for testability.
///
/// IMPORTANT: reopening the same root is ALWAYS a rescan, with no incremental
/// "fast path". USN Journal sync is disabled in 0.1. See indexer/usn_journal.rs.
#[cfg(test)]
fn plan_index(root_changed: bool, force: bool, need_content_build: bool) -> IndexPlan {
    if root_changed || force || need_content_build {
        IndexPlan::FullBuild
    } else {
        IndexPlan::Rescan
    }
}

/// Start/update the live index of a root. Resolve the IPC command only after
/// watcher registration and a successful full build on the blocking pool.
#[tauri::command]
pub async fn start_index(
    app: AppHandle,
    root: String,
    content: bool,
    force: bool,
) -> Result<()> {
    if root.is_empty() || root.starts_with("tag:") {
        return Ok(());
    }

    // Serialize watcher replacement, but never drop a watcher under INDEX_GATE:
    // its callback may be waiting for that very gate.
    let request = START_REQUEST.fetch_add(1, Ordering::SeqCst) + 1;
    tauri::async_runtime::spawn_blocking(move || -> Result<()> {
        let _start = START_GATE.lock().map_err(|_| Error::Operation("index start lock poisoned".into()))?;
        if START_REQUEST.load(Ordering::SeqCst) != request {
            return Err(Error::Operation("index request superseded".into()));
        }
        let state = app.state::<AppState>();
        let (root_changed, content_active, was_dirty) = {
            let info = state.index_info()?;
            let changed = info.root.as_deref() != Some(root.as_str());
            (changed, content || (!changed && info.content_active), info.dirty)
        };
        let needs_watcher = root_changed || force || was_dirty || state.index_watcher()?.is_none();
        if needs_watcher {
            let generation = WATCH_GENERATION.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = mpsc::sync_channel(WATCH_QUEUE);
            let overflow = Arc::new(AtomicBool::new(false));
            let callback_overflow = overflow.clone();
            let mut watcher = recommended_watcher(move |res: notify::Result<Event>| {
                if let Ok(ev) = &res {
                    if matches!(&ev.kind, notify::EventKind::Access(_)) && !ev.need_rescan() { return; }
                }
                if let Err(mpsc::TrySendError::Full(_)) = tx.try_send(res) {
                    callback_overflow.store(true, Ordering::Release);
                }
            }).map_err(|e| Error::Operation(e.to_string()))?;
            watcher.watch(Path::new(&root), RecursiveMode::Recursive)
                .map_err(|e| Error::Operation(e.to_string()))?;
            let worker_app = app.clone();
            let worker_root = root.clone();
            // Activate the watcher before scanning. Early events are covered
            // by the scan; events during the scan wait in the bounded queue.
            let old = {
                let _gate = index_gate()?;
                std::thread::Builder::new().name("patina-index-watch".into())
                    .spawn(move || watch_updates(worker_app, worker_root, generation, rx, overflow))?;
                {
                    let mut info = state.index_info()?;
                    info.root = Some(root.clone());
                    info.content_active = content_active;
                    info.watch_generation = generation;
                    info.dirty = true;
                }
                state.index_watcher()?.replace(watcher)
            };
            // Do not drop a native watcher under the index gate.
            drop(old);
        } else {
            let _gate = index_gate()?;
            let mut info = state.index_info()?;
            info.content_active = content_active;
            info.dirty = true;
        }
        publish_build_result(&app, &root, content_active)
    }).await.map_err(|e| Error::Operation(format!("start_index interrupted: {e}")))??;
    Ok(())
}

/// Rebuild derived edges (links/imports/mentions) for a subtree by walking the
/// filesystem with `is_ignored_dir` filtering. Always scans from disk.
#[tauri::command]
pub async fn rebuild_edges(app: AppHandle, root: String) -> Result<()> {
    if root.is_empty() || root.starts_with("tag:") {
        return Ok(());
    }
    tauri::async_runtime::spawn_blocking(move || {
            build_all(&app, &root, true)?;
        Ok(())
    })
    .await
    .map_err(|e| Error::Operation(format!("rebuild_edges interrupted: {e}")))?
}

fn ext_lower(path: &str) -> String {
    Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{plan_index, IndexPlan};
    use crate::index::text_detect::sample_looks_textual;

    #[test]
    fn release02_budget_rejects_overflow_and_excess() {
        assert_eq!(super::budget_add(4, 6, 10).unwrap(), 10);
        assert!(super::budget_add(4, 7, 10).is_err());
        assert!(super::budget_add(usize::MAX, 1, usize::MAX).is_err());
    }

    #[test]
    fn release02_incremental_update_removes_stale_body_and_keeps_manual_edges() {
        use super::{publish_change, IndexRow};
        use crate::index::path_key::normalize;
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../index/schema/0004_relationships.sql")).unwrap();
        conn.execute_batch(include_str!("../index/schema/0005_file_index.sql")).unwrap();
        conn.execute_batch(include_str!("../index/schema/0006_file_edges.sql")).unwrap();
        let path = normalize("root/file.txt");
        let row = IndexRow {path:path.clone(),name:"file.txt".into(),is_dir:false,size:1,mtime:None,ext:None};
        publish_change(&mut conn, &path, Some(&row), Some("obsolete"), &[("peer".into(), "link".into())]).unwrap();
        conn.execute("INSERT INTO file_edges(src,dst,kind) VALUES (?1,'peer','manual')", [&path]).unwrap();
        conn.execute_batch("CREATE TRIGGER reject_update BEFORE DELETE ON file_edges WHEN OLD.kind='link' BEGIN SELECT RAISE(ABORT,'injected failure'); END;").unwrap();
        assert!(publish_change(&mut conn, &path, Some(&row), None, &[]).is_err());
        assert_eq!(conn.query_row("SELECT count(*) FROM content_fts", [], |r| r.get::<_,i64>(0)).unwrap(), 1);
        assert_eq!(conn.query_row("SELECT count(*) FROM file_edges WHERE kind='link'", [], |r| r.get::<_,i64>(0)).unwrap(), 1);
        assert_eq!(conn.query_row("SELECT count(*) FROM file_index", [], |r| r.get::<_,i64>(0)).unwrap(), 1);
        conn.execute_batch("DROP TRIGGER reject_update").unwrap();
        publish_change(&mut conn, &path, Some(&row), None, &[]).unwrap();
        assert_eq!(conn.query_row("SELECT count(*) FROM content_fts", [], |r| r.get::<_,i64>(0)).unwrap(), 0);
        assert_eq!(conn.query_row("SELECT count(*) FROM file_edges WHERE kind='link'", [], |r| r.get::<_,i64>(0)).unwrap(), 0);
        assert_eq!(conn.query_row("SELECT count(*) FROM file_edges WHERE kind='manual'", [], |r| r.get::<_,i64>(0)).unwrap(), 1);
        assert_eq!(conn.query_row("SELECT count(*) FROM file_index", [], |r| r.get::<_,i64>(0)).unwrap(), 1);
    }

    #[test]
    fn release02_reader_rejects_grown_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.txt");
        std::fs::File::create(&path).unwrap().set_len(crate::index::text_detect::MAX_FILE + 1).unwrap();
        assert!(super::read_body(&path).is_err());
    }

    #[test]
    fn atomic_index_publish_rolls_back_all_tables() {
        use super::{publish_index, IndexRow, content_index};
        use crate::index::path_key::normalize;
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../index/schema/0004_relationships.sql")).unwrap();
        conn.execute_batch(include_str!("../index/schema/0005_file_index.sql")).unwrap();
        conn.execute_batch(include_str!("../index/schema/0006_file_edges.sql")).unwrap();
        let root = "root";
        let old = normalize("root/old.txt");
        let new = normalize("root/new.txt");
        let row = |path: &str| IndexRow {path:path.into(),name:path.into(),is_dir:false,size:1,mtime:None,ext:None};
        let body = |path: &str| content_index::ContentRow {path:path.into(),body:path.into()};
        publish_index(&mut conn,root,&[row(&old)],Some((&[body(&old)],&[(old.clone(),"peer".into(),"link".into())]))).unwrap();
        conn.execute("INSERT INTO file_edges(src,dst,kind) VALUES (?1,'peer','manual')",[&old]).unwrap();
        conn.execute_batch("CREATE TRIGGER reject_edges BEFORE INSERT ON file_edges WHEN NEW.kind='link' BEGIN SELECT RAISE(ABORT,'injected failure'); END;").unwrap();
        assert!(publish_index(&mut conn,root,&[row(&new)],Some((&[body(&new)],&[(new.clone(),"peer".into(),"link".into())]))).is_err());
        for table in ["file_index","content_fts"] {
            let path: String = conn.query_row(&format!("SELECT path FROM {table}"),[],|r|r.get(0)).unwrap();
            assert_eq!(path,old);
            assert_eq!(conn.query_row(&format!("SELECT count(*) FROM {table}"),[],|r|r.get::<_,i64>(0)).unwrap(),1);
        }
        let src: String = conn.query_row("SELECT src FROM file_edges WHERE kind='link'",[],|r|r.get(0)).unwrap();
        assert_eq!(src,old);
        conn.execute_batch("DROP TRIGGER reject_edges").unwrap();
        publish_index(&mut conn,root,&[row(&new)],Some((&[body(&new)],&[(new.clone(),"peer".into(),"link".into())]))).unwrap();
        let src: String = conn.query_row("SELECT src FROM file_edges WHERE kind='link'",[],|r|r.get(0)).unwrap();
        assert_eq!(src,new);
        for table in ["file_index","content_fts"] {
            let path: String = conn.query_row(&format!("SELECT path FROM {table}"),[],|r|r.get(0)).unwrap();
            assert_eq!(path,new);
            assert_eq!(conn.query_row(&format!("SELECT count(*) FROM {table}"),[],|r|r.get::<_,i64>(0)).unwrap(),1);
        }
        assert_eq!(conn.query_row("SELECT count(*) FROM file_edges WHERE kind='link'",[],|r|r.get::<_,i64>(0)).unwrap(),1);
        assert_eq!(conn.query_row("SELECT count(*) FROM file_edges WHERE kind='manual'",[],|r|r.get::<_,i64>(0)).unwrap(),1);
    }

    #[test]
    fn sample_looks_textual_separates_text_from_binary() {
        assert!(sample_looks_textual(b"0000000000")); // a .dat full of '0' digits
        assert!(sample_looks_textual(b"hello\nworld\t!"));
        assert!(!sample_looks_textual(b"\x00\x00\x00")); // NUL bytes -> binary
        assert!(!sample_looks_textual(&[])); // empty -> not text
        let mut binary = vec![b'A'; 100];
        for b in binary.iter_mut().take(40) {
            *b = 0x01; // 40% stray control bytes -> binary
        }
        assert!(!sample_looks_textual(&binary));
    }
    
    #[test]
    fn reopen_same_root_always_rescans() {
        assert_eq!(plan_index(false, false, false), IndexPlan::Rescan);
    }

    #[test]
    fn new_root_builds_fully() {
        assert_eq!(plan_index(true, false, false), IndexPlan::FullBuild);
    }

    #[test]
    fn force_builds_fully() {
        assert_eq!(plan_index(false, true, false), IndexPlan::FullBuild);
    }

    #[test]
    fn first_content_request_builds_fully() {
        assert_eq!(plan_index(false, false, true), IndexPlan::FullBuild);
    }
}