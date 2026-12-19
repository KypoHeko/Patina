//! File relationship commands: manual links + graph construction.

use std::collections::HashMap;
use std::time::UNIX_EPOCH;

use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use tauri::{AppHandle, Manager};

use crate::error::{Error, Result};
use crate::index::edges::{self, Edge};
use crate::index::files;
use crate::index::path_key::normalize;
use crate::indexer::hasher;
use crate::state::AppState;

#[tauri::command]
pub async fn add_relationship(app: AppHandle, a: String, b: String) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let mut conn = state.db()?;
        change_manual(&mut conn, &a, &b, true, crate::index::identity_tags::live_owner)
    })
    .await
    .map_err(|e| Error::Operation(format!("add_relationship interrupted: {e}")))?
}

#[tauri::command]
pub async fn remove_relationship(app: AppHandle, a: String, b: String) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let mut conn = state.db()?;
        change_manual(&mut conn, &a, &b, false, crate::index::identity_tags::live_owner)
    })
    .await
    .map_err(|e| Error::Operation(format!("remove_relationship interrupted: {e}")))?
}

/// Keep the visible graph and its ordinary edit commands consistent.
fn change_manual<F>(conn: &mut Connection, a: &str, b: &str, present: bool, mut live: F) -> Result<()>
where F: FnMut(&Connection, &str) -> Result<Option<i64>> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if normalize(a) == normalize(b) { return Err(Error::Operation("self or ambiguous relationship".into())); }
    let mut ids = Vec::new();
    for path in [a, b] {
        let registered = crate::index::identity_tags::registered_owner(&tx, path)?;
        let observed = live(&tx, path)?;
        if registered.is_some() && registered != observed {
            return Err(Error::Operation("registered relationship endpoint changed; reconcile first".into()));
        }
        ids.push(observed);
    }
    if let (Some(a_id), Some(b_id)) = (ids[0], ids[1]) {
        if a_id == b_id { return Err(Error::Operation("self relationship".into())); }
        let pair = (a_id.min(b_id), a_id.max(b_id));
        if present {
            tx.execute("INSERT OR IGNORE INTO identity_edges(a,b) VALUES (?1,?2)", pair)?;
        } else {
            tx.execute("DELETE FROM identity_edges WHERE a=?1 AND b=?2", pair)?;
            edges::remove_manual(&tx, a, b)?;
        }
    } else if present { edges::add_manual(&tx, a, b)?; }
    else { edges::remove_manual(&tx, a, b)?; }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
#[test]
fn release03_visible_relationship_removal_clears_both_models() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(include_str!("../index/schema/0004_relationships.sql")).unwrap();
    conn.execute_batch(include_str!("../index/schema/0006_file_edges.sql")).unwrap();
    conn.execute_batch(include_str!("../index/schema/0014_file_identity.sql")).unwrap();
    conn.execute_batch(include_str!("../index/schema/0017_identity_edges.sql")).unwrap();
    conn.execute_batch("INSERT INTO file_identities(id,created_at) VALUES (1,0),(2,0); INSERT INTO file_locations(path,identity_id,last_seen) VALUES ('a',1,0),('b',2,0);").unwrap();
    let live = |_: &Connection, path: &str| Ok(Some(if path == "a" { 1 } else { 2 }));
    change_manual(&mut conn, "a", "b", true, live).unwrap();
    edges::add_manual(&conn, "a", "b").unwrap();
    change_manual(&mut conn, "a", "b", false, live).unwrap();
    for table in ["identity_edges", "file_edges"] {
        assert_eq!(conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphNode {
    path: String,
    name: String,
    is_dir: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphData {
    nodes: Vec<GraphNode>,
    edges: Vec<Edge>,
}

fn node_meta(conn: &Connection, path: &str) -> (String, bool) {
    let row = conn
        .query_row(
            "SELECT name, is_dir FROM file_index WHERE path = ?1",
            [path],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0)),
        )
        .optional()
        .ok()
        .flatten();
    match row {
        Some((name, is_dir)) => (name, is_dir),
        None => {
            let name = path
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or(path)
                .to_string();
            (name, false)
        }
    }
}

#[tauri::command]
pub async fn file_graph(app: AppHandle, seeds: Vec<String>, hops: usize) -> Result<GraphData> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.db_read()?;
        let edges = edges::neighborhood(&conn, &seeds, hops)?;

        // Edges come back in CANONICAL keys (path_key::normalize: on Windows —
        // lowercase, '\'), while seed paths arrive from the front end in their
        // ORIGINAL case. Without reducing to one key, the same file ended up in
        // the graph TWICE: as a seed (original case, no edges) and as an edge
        // endpoint (canonical, with links) — that is the "same files with and
        // without links". We reduce by the canonical key but DISPLAY under the
        // seed's original path (so reveal/selection and name case match the
        // file panel).
        let mut display: HashMap<String, String> = HashMap::new();
        for s in &seeds {
            display.entry(normalize(s)).or_insert_with(|| s.clone());
        }
        for e in &edges {
            display.entry(e.src.clone()).or_insert_with(|| e.src.clone());
            display.entry(e.dst.clone()).or_insert_with(|| e.dst.clone());
        }

        let mut nodes: Vec<GraphNode> = display
            .iter()
            .map(|(canon, disp)| {
                // metadata by the canonical key (as file_index stores it),
                // node path is the displayed one (original case for a seed).
                let (name, is_dir) = node_meta(&conn, canon.as_str());
                GraphNode { path: disp.clone(), name, is_dir }
            })
            .collect();

        // Translate edges from canonical keys to displayed paths, otherwise on
        // the front end they will not "attach" to nodes (nodes are now under seed paths).
        let mut edges: Vec<Edge> = edges
            .into_iter()
            .map(|e| Edge {
                src: display.get(&e.src).cloned().unwrap_or(e.src),
                dst: display.get(&e.dst).cloned().unwrap_or(e.dst),
                kind: e.kind,
            })
            .collect();

        // The current graph requests direct neighbors. Keep identity edges
        // exact, and never attach them to a differently spelled legacy node.
        let projected = crate::index::identity_edges::projected_neighbors(
            &conn, &seeds, crate::index::identity_tags::live_owner,
        )?;
        let mut exact: std::collections::HashSet<String> = nodes.iter().map(|n| n.path.clone()).collect();
        for edge in projected {
            if [&edge.src, &edge.dst].iter().any(|p| {
                display.get(&normalize(p)).is_some_and(|existing| existing != *p)
            }) || normalize(&edge.src) == normalize(&edge.dst) { continue; }
            for path in [&edge.src, &edge.dst] {
                if exact.insert(path.clone()) {
                    let name = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.clone());
                    let is_dir = std::fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false);
                    nodes.push(GraphNode {path:path.clone(),name,is_dir});
                    display.insert(normalize(path),path.clone());
                }
            }
            if !edges.iter().any(|e| e.kind==edge.kind && ((e.src==edge.src && e.dst==edge.dst)||(e.src==edge.dst && e.dst==edge.src))) {
                edges.push(edge);
            }
        }
        Ok(GraphData { nodes, edges })
    })
    .await
    .map_err(|e| Error::Operation(format!("file_graph interrupted: {e}")))?
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileHash {
    pub path: String,
    pub hash: String,
    pub cached: bool,
}

#[tauri::command]
pub async fn hash_graph_files(app: AppHandle, paths: Vec<String>) -> Result<Vec<FileHash>> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let mut cached: Vec<(String, i64, u64, Option<String>)> = Vec::with_capacity(paths.len());
        {
            let conn = state.db_read()?;
            for path in &paths {
                let meta = std::fs::metadata(path);
                let mtime = meta
                    .as_ref()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64);
                let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                let hash = if let Some(mt) = mtime {
                    files::cached_hash(&conn, path, mt).ok().flatten()
                } else {
                    None
                };
                cached.push((path.clone(), mtime.unwrap_or(0), size, hash));
            }
        }

        let mut fresh: Vec<(String, i64, u64, String)> = Vec::new();
        let mut results: Vec<FileHash> = Vec::with_capacity(cached.len());
        for (path, mtime, size, hash) in &cached {
            if let Some(h) = hash {
                results.push(FileHash { path: path.clone(), hash: h.clone(), cached: true });
            } else {
                match hasher::hash_file(path) {
                    Ok(h) => {
                        fresh.push((path.clone(), *mtime, *size, h.clone()));
                        results.push(FileHash { path: path.clone(), hash: h, cached: false });
                    }
                    Err(_) => {
                        results.push(FileHash { path: path.clone(), hash: String::new(), cached: false });
                    }
                }
            }
        }

        if !fresh.is_empty() {
            let conn = state.db()?;
            for (path, mtime, size, hash) in &fresh {
                let _ = files::store_hash(&conn, path, *size, *mtime, hash);
            }
        }

        Ok(results)
    })
    .await
    .map_err(|e| Error::Operation(format!("hash_graph_files interrupted: {e}")))?
}

#[tauri::command]
pub async fn set_identity_relationship(app: AppHandle, a: String, b: String, a_id: String, b_id: String, present: bool) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        let parse = |s: &str| s.parse::<i64>().map_err(|_| Error::Operation("invalid identity ID".into()));
        let state = app.state::<AppState>();
        let mut conn = state.db()?;
        let na = crate::platform::identity::observe(std::path::Path::new(&a))?;
        let nb = crate::platform::identity::observe(std::path::Path::new(&b))?;
        crate::index::identity_edges::set(&mut conn, (&a, &na, parse(&a_id)?), (&b, &nb, parse(&b_id)?), present)
    }).await.map_err(|e| Error::Operation(format!("identity relationship interrupted: {e}")))?
}

#[tauri::command]
pub async fn list_identity_relationships(app: AppHandle, path: String, expected_identity_id: String) -> Result<Vec<String>> {
    tauri::async_runtime::spawn_blocking(move || {
        let id = expected_identity_id.parse::<i64>().map_err(|_| Error::Operation("invalid identity ID".into()))?;
        let state = app.state::<AppState>();
        let conn = state.db_read()?;
        let native = crate::platform::identity::observe(std::path::Path::new(&path))?;
        crate::index::identity_edges::list(&conn, &path, &native, id)
    }).await.map_err(|e| Error::Operation(format!("identity relationship listing interrupted: {e}")))?
}
