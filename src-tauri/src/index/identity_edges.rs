//! Explicit manual relationships between verified identities.
use rusqlite::{Connection, TransactionBehavior, params};
use crate::error::{Error, Result};
use crate::platform::identity::NativeFileIdentity;
use crate::index::identity_tags::owner;

pub fn set(conn: &mut Connection, a: (&str, &NativeFileIdentity, i64), b: (&str, &NativeFileIdentity, i64), present: bool) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let a = owner(&tx, a.0, a.1, a.2)?;
    let b = owner(&tx, b.0, b.1, b.2)?;
    if a == b { return Err(Error::Operation("self relationship refused".into())); }
    let (a, b) = (a.min(b), a.max(b));
    if present {
        tx.execute("INSERT INTO identity_edges(a,b) VALUES (?1,?2) ON CONFLICT(a,b) DO NOTHING", params![a,b])?;
    } else {
        tx.execute("DELETE FROM identity_edges WHERE a=?1 AND b=?2", params![a,b])?;
    }
    tx.commit()?;
    Ok(())
}

/// Return logical peer IDs, not unverified paths.
pub fn list(conn: &Connection, path: &str, native: &NativeFileIdentity, expected: i64) -> Result<Vec<String>> {
    let id = owner(conn, path, native, expected)?;
    let mut stmt = conn.prepare("SELECT CASE WHEN a=?1 THEN b ELSE a END AS peer FROM identity_edges WHERE a=?1 OR b=?1 ORDER BY peer")?;
    let rows = stmt.query_map([id], |r| r.get::<_, i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows.into_iter().map(|id| id.to_string()).collect())
}

/// Project only live exact-path endpoints. The legacy graph has case-folded
/// keys, so a caller must not merge conflicting spellings into one node.
pub(crate) fn projected_neighbors<F>(conn: &Connection, seeds: &[String], mut observe: F) -> Result<Vec<crate::index::edges::Edge>>
where F: FnMut(&Connection, &str) -> Result<Option<i64>> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT l.path,l.identity_id FROM identity_edges e JOIN file_locations l
         ON l.identity_id=CASE WHEN e.a=?1 THEN e.b ELSE e.a END
         WHERE e.a=?1 OR e.b=?1 ORDER BY l.path")?;
    for seed in seeds {
        let Some(id) = observe(conn,seed)? else { continue; };
        let peers = stmt.query_map([id], |r| Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
        for (path,peer) in peers {
            if path == *seed || observe(conn,&path)? != Some(peer) { continue; }
            let pair = if seed < &path { (seed.clone(),path) } else { (path,seed.clone()) };
            if seen.insert(pair.clone()) {
                out.push(crate::index::edges::Edge { src:pair.0,dst:pair.1,kind:"manual".into() });
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod identity_edge_tests {
    use super::*;
    use crate::index::identity_registry::{record, reconcile_location};
    #[test]
    fn links_follow_identity_and_reject_wrong_owner() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        conn.execute_batch(include_str!("schema/0014_file_identity.sql")).unwrap();
        conn.execute_batch(include_str!("schema/0017_identity_edges.sql")).unwrap();
        let native = |n: u8| NativeFileIdentity { volume_serial: "0000000000000001".into(), file_id: format!("{n:032x}") };
        let (na, nb, nc) = (native(1), native(2), native(3));
        let a = record(&mut conn,"a",&na).unwrap().identity_id.unwrap().parse::<i64>().unwrap();
        let b = record(&mut conn,"b",&nb).unwrap().identity_id.unwrap().parse::<i64>().unwrap();
        set(&mut conn,("a",&na,a),("b",&nb,b),true).unwrap();
        set(&mut conn,("b",&nb,b),("a",&na,a),true).unwrap();
        assert!(set(&mut conn,("a",&na,a),("a",&na,a),true).is_err());
        assert!(set(&mut conn,("a",&nc,a),("b",&nb,b),false).is_err());
        reconcile_location(&mut conn,"a","renamed",a,&na).unwrap();
        let c = record(&mut conn,"a",&nc).unwrap().identity_id.unwrap().parse::<i64>().unwrap();
        assert!(list(&conn,"a",&nc,c).unwrap().is_empty());
        assert_eq!(list(&conn,"renamed",&na,a).unwrap(),vec![b.to_string()]);
        let projected = projected_neighbors(&conn, &["renamed".into(),"b".into(),"a".into()], |db,path| {
            let native = match path { "renamed" => &na, "b" => &nb, _ => &nc };
            crate::index::identity_tags::verified_location(db,path,native)
        }).unwrap();
        assert_eq!(projected.len(),1);
        assert_eq!((&projected[0].src[..],&projected[0].dst[..]),("b","renamed"));
        let stale = projected_neighbors(&conn,&["renamed".into()], |db,path| {
            crate::index::identity_tags::verified_location(db,path,if path=="renamed" { &na } else { &nc })
        }).unwrap();
        assert!(stale.is_empty());
        set(&mut conn,("renamed",&na,a),("b",&nb,b),false).unwrap();
        assert!(list(&conn,"b",&nb,b).unwrap().is_empty());
    }
}
