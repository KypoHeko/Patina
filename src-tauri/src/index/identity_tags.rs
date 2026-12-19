//! Pilot identity-owned tags. No implicit adoption of legacy path metadata.
use rusqlite::{Connection, OptionalExtension, params, TransactionBehavior};
use crate::error::{Error, Result};
use crate::platform::identity::NativeFileIdentity;

/// Exact-path registration lookup. Do not normalize identity registry keys.
pub(crate) fn registered_owner(conn: &Connection, path: &str) -> Result<Option<i64>> {
    Ok(conn.query_row("SELECT identity_id FROM file_locations WHERE path=?1", [path], |r| r.get(0)).optional()?)
}

/// An unavailable or changed object is not a valid projection of its identity.
/// SQL errors still propagate; only filesystem observation failures are hidden.
pub(crate) fn verified_location(conn: &Connection, path: &str, native: &NativeFileIdentity) -> Result<Option<i64>> {
    Ok(conn.query_row(
        "SELECT l.identity_id FROM file_locations l JOIN native_observations n ON n.identity_id=l.identity_id
         WHERE l.path=?1 AND n.volume_serial=?2 AND n.file_id=?3",
        params![path, native.volume_serial, native.file_id], |r| r.get(0),
    ).optional()?)
}

pub(crate) fn live_owner(conn: &Connection, path: &str) -> Result<Option<i64>> {
    if registered_owner(conn, path)?.is_none() { return Ok(None); }
    match crate::platform::identity::observe(std::path::Path::new(path)) {
        Ok(native) => verified_location(conn, path, &native),
        Err(_) => Ok(None),
    }
}

pub(crate) fn projected_tags(conn: &Connection, paths: &[String]) -> Result<std::collections::HashMap<String, Vec<String>>> {
    let mut map = crate::index::tags::for_paths(conn, paths)?;
    for path in paths {
        if let Some(id) = live_owner(conn, path)? {
            let mut stmt = conn.prepare("SELECT tag_id FROM identity_tags WHERE identity_id=?1")?;
            let rows = stmt.query_map([id], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            if !rows.is_empty() {
                let tags = map.entry(path.clone()).or_default();
                tags.extend(rows);
                tags.sort();
                tags.dedup();
            }
        }
    }
    Ok(map)
}

/// Keep legacy rows intact unless the user explicitly removes a tag. New
/// assignments to a verified registered path go to the identity store only.
pub(crate) fn change_visible_tag(conn: &mut Connection, path: &str, tag: &str, present: bool) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(id) = registered_owner(&tx, path)? {
        if live_owner(&tx, path)? != Some(id) {
            return Err(Error::Operation("registered tag location changed; reconcile first".into()));
        }
        if tag.trim().is_empty() { return Err(Error::Operation("empty tag".into())); }
        if present {
            tx.execute("INSERT INTO identity_tags(identity_id,tag_id) VALUES (?1,?2) ON CONFLICT(identity_id,tag_id) DO NOTHING", params![id,tag])?;
        } else {
            tx.execute("DELETE FROM identity_tags WHERE identity_id=?1 AND tag_id=?2", params![id,tag])?;
            crate::index::tags::remove(&tx,path,tag)?;
        }
    } else if present {
        crate::index::tags::assign(&tx,path,tag)?;
    } else {
        crate::index::tags::remove(&tx,path,tag)?;
    }
    tx.commit()?;
    Ok(())
}

/// Merge visible legacy assignments and verified identity locations. Preserve
/// exact identity paths; the legacy key is used only for display deduplication.
pub(crate) fn visible_paths(conn: &Connection, tag: &str) -> Result<Vec<String>> {
    let mut legacy: std::collections::BTreeSet<String> = crate::index::tags::paths_for(conn,tag)?.into_iter().collect();
    let mut paths = std::collections::BTreeSet::new();
    let mut stmt = conn.prepare("SELECT l.path,l.identity_id FROM identity_tags t JOIN file_locations l ON l.identity_id=t.identity_id WHERE t.tag_id=?1")?;
    let rows = stmt.query_map([tag], |r| Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    for (path,id) in rows {
        if live_owner(conn,&path)? == Some(id) {
            legacy.remove(&crate::index::path_key::normalize(&path));
            paths.insert(path);
        }
    }
    paths.extend(legacy);
    Ok(paths.into_iter().collect())
}

pub(crate) fn visible_counts(conn: &Connection) -> Result<std::collections::HashMap<String,i64>> {
    let mut stmt = conn.prepare("SELECT tag_id FROM file_tags UNION SELECT tag_id FROM identity_tags")?;
    let ids = stmt.query_map([], |r| r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut map = std::collections::HashMap::new();
    for tag in ids {
        let count = visible_paths(conn,&tag)?.len() as i64;
        if count > 0 { map.insert(tag,count); }
    }
    Ok(map)
}

pub(crate) fn owner(conn: &Connection, path: &str, native: &NativeFileIdentity, expected: i64) -> Result<i64> {
    let id: Option<i64> = conn.query_row(
        "SELECT l.identity_id FROM file_locations l JOIN native_observations n
         ON n.identity_id = l.identity_id WHERE l.path = ?1
         AND n.volume_serial = ?2 AND n.file_id = ?3",
        params![path, native.volume_serial, native.file_id], |r| r.get(0),
    ).optional()?;
    if id != Some(expected) || expected <= 0 {
        return Err(Error::Operation("identity tag owner no longer matches; register or reconcile first".into()));
    }
    Ok(expected)
}

pub fn set(conn: &mut Connection, path: &str, native: &NativeFileIdentity, expected: i64, tag: &str, present: bool) -> Result<()> {
    if tag.trim().is_empty() {
        return Err(Error::Operation("empty tag".into()));
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let id = owner(&tx, path, native, expected)?;
    if present {
        tx.execute("INSERT INTO identity_tags(identity_id, tag_id) VALUES (?1, ?2) ON CONFLICT(identity_id, tag_id) DO NOTHING", params![id, tag])?;
    } else {
        tx.execute("DELETE FROM identity_tags WHERE identity_id = ?1 AND tag_id = ?2", params![id, tag])?;
    }
    tx.commit()?;
    Ok(())
}

pub fn list(conn: &Connection, path: &str, native: &NativeFileIdentity, expected: i64) -> Result<Vec<String>> {
    let id = owner(conn, path, native, expected)?;
    let mut stmt = conn.prepare("SELECT tag_id FROM identity_tags WHERE identity_id = ?1 ORDER BY tag_id")?;
    let rows = stmt.query_map([id], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

#[cfg(test)]
mod identity_tag_tests {
    use super::*;
    use crate::index::identity_registry::{record, reconcile_location};
    fn fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        for sql in [include_str!("schema/0001_tags.sql"), include_str!("schema/0014_file_identity.sql"), include_str!("schema/0016_identity_tags.sql")] {
            conn.execute_batch(sql).unwrap();
        }
        conn.execute_batch("ALTER TABLE file_tags ADD COLUMN identity_id INTEGER").unwrap();
        conn
    }
    fn native(n: u8) -> NativeFileIdentity {
        NativeFileIdentity { volume_serial: "0000000000000001".into(), file_id: format!("{n:032x}") }
    }
    fn register(conn: &mut Connection, path: &str, n: u8) -> i64 {
        record(conn, path, &native(n)).unwrap().identity_id.unwrap().parse().unwrap()
    }
    #[test]
    fn tags_follow_confirmed_relocation_not_reused_path() {
        let mut conn = fixture();
        let id = register(&mut conn, "a", 1);
        set(&mut conn, "a", &native(1), id, "urgent", true).unwrap();
        set(&mut conn, "a", &native(1), id, "urgent", true).unwrap();
        reconcile_location(&mut conn, "a", "b", id, &native(1)).unwrap();
        let other = register(&mut conn, "a", 2);
        assert_eq!(list(&conn, "b", &native(1), id).unwrap(), vec!["urgent".to_string()]);
        assert!(list(&conn, "a", &native(2), other).unwrap().is_empty());
        assert!(set(&mut conn, "a", &native(2), id, "urgent", false).is_err());
        set(&mut conn, "b", &native(1), id, "urgent", false).unwrap();
        assert!(list(&conn, "b", &native(1), id).unwrap().is_empty());
    }
    #[cfg(windows)]
    #[test]
    fn visible_tags_include_verified_owner_and_hide_replacement() {
        let mut conn = fixture();
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let backup = dir.path().join("backup.txt");
        std::fs::write(&a,b"first").unwrap();
        let path = a.to_str().unwrap();
        let observed = crate::platform::identity::observe(&a).unwrap();
        let id = record(&mut conn,path,&observed).unwrap().identity_id.unwrap().parse::<i64>().unwrap();
        crate::index::tags::assign(&conn,path,"legacy").unwrap();
        adopt(&mut conn,path,&observed,id,"legacy").unwrap();
        change_visible_tag(&mut conn,path,"owned",true).unwrap();
        assert_eq!(projected_tags(&conn,&[path.into()]).unwrap()[path],vec!["legacy".to_string(),"owned".to_string()]);
        assert_eq!(visible_paths(&conn,"owned").unwrap(),vec![path.to_string()]);
        assert_eq!(visible_counts(&conn).unwrap()["owned"],1);
        change_visible_tag(&mut conn,path,"legacy",false).unwrap();
        assert!(visible_paths(&conn,"legacy").unwrap().is_empty());
        std::fs::rename(&a,&backup).unwrap();
        std::fs::write(&a,b"replacement").unwrap();
        assert!(projected_tags(&conn,&[path.into()]).unwrap().is_empty());
        assert!(visible_paths(&conn,"owned").unwrap().is_empty());
        assert!(change_visible_tag(&mut conn,path,"owned",false).is_err());
        assert_eq!(conn.query_row("SELECT count(*) FROM identity_tags",[],|r|r.get::<_,i64>(0)).unwrap(),1);
    }
    #[test]
    fn projection_rejects_replaced_native_identity() {
        let mut conn = fixture();
        let id = register(&mut conn, "a", 1);
        assert_eq!(verified_location(&conn,"a",&native(1)).unwrap(),Some(id));
        assert_eq!(verified_location(&conn,"a",&native(2)).unwrap(),None);
        assert_eq!(verified_location(&conn,"b",&native(1)).unwrap(),None);
    }
    #[test]
    fn conflict_and_candidate_do_not_expose_tags() {
        let mut conn = fixture();
        let id = register(&mut conn, "a", 1);
        set(&mut conn, "a", &native(1), id, "urgent", true).unwrap();
        assert!(list(&conn, "a", &native(2), id).is_err());
        assert!(list(&conn, "b", &native(1), id).is_err());
        assert!(set(&mut conn, "a", &native(2), id, "urgent", false).is_err());
        assert_eq!(list(&conn, "a", &native(1), id).unwrap().len(), 1);
    }
    #[test]
    fn adoption_is_explicit_and_transactional() {
        let mut conn = fixture();
        conn.execute("INSERT INTO file_tags(path, tag_id) VALUES ('a', 'legacy')", []).unwrap();
        let id = register(&mut conn, "a", 1);
        assert!(adopt(&mut conn, "a", &native(2), id, "legacy").is_err());
        conn.execute_batch("CREATE TRIGGER reject_adopt BEFORE INSERT ON identity_tags BEGIN SELECT RAISE(ABORT, 'injected'); END;").unwrap();
        assert!(adopt(&mut conn, "a", &native(1), id, "legacy").is_err());
        assert_eq!(conn.query_row("SELECT count(*) FROM file_tags", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        conn.execute_batch("DROP TRIGGER reject_adopt").unwrap();
        adopt(&mut conn, "a", &native(1), id, "legacy").unwrap();
        assert_eq!(list(&conn, "a", &native(1), id).unwrap(), vec!["legacy".to_string()]);
        assert_eq!(conn.query_row("SELECT count(*) FROM file_tags", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }
    #[test]
    fn legacy_tags_are_not_adopted_or_removed() {
        let mut conn = fixture();
        conn.execute("INSERT INTO file_tags(path, tag_id) VALUES ('a', 'legacy')", []).unwrap();
        let id = register(&mut conn, "a", 1);
        assert!(list(&conn, "a", &native(1), id).unwrap().is_empty());
        set(&mut conn, "a", &native(1), id, "legacy", true).unwrap();
        set(&mut conn, "a", &native(1), id, "legacy", false).unwrap();
        assert_eq!(conn.query_row("SELECT count(*) FROM file_tags", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
    }
}

/// Explicit adoption of one reviewed legacy tag. Never adopt on path match alone.
pub fn adopt(conn: &mut Connection, path: &str, native: &NativeFileIdentity, expected: i64, tag: &str) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let id = owner(&tx, path, native, expected)?;
    let key = crate::index::path_key::normalize(path);
    let removed = tx.execute("DELETE FROM file_tags WHERE path = ?1 AND tag_id = ?2 AND identity_id IS NULL", params![key, tag])?;
    if removed != 1 {
        return Err(Error::Operation("legacy tag is no longer available for adoption".into()));
    }
    tx.execute("INSERT INTO identity_tags(identity_id, tag_id) VALUES (?1, ?2) ON CONFLICT(identity_id, tag_id) DO NOTHING", params![id, tag])?;
    tx.commit()?;
    Ok(())
}
