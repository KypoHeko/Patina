//! Provisional observations. A native ID is evidence, not proof of continuity.
//! Never merge, detach or transfer legacy metadata in this module.
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::Serialize;

use crate::error::{Error, Result};
use crate::platform::identity::NativeFileIdentity;

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RegistryObservation {
    pub status: &'static str,
    // String avoids losing precision in JavaScript.
    pub identity_id: Option<String>,
    pub candidate_id: Option<String>,
}

fn valid_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && value.bytes().any(|b| b != b'0')
}

/// Store only unambiguous first observations. Exact path spelling is retained:
/// case folding can conflate distinct files in case-sensitive NTFS directories.
/// Matching observations are provisional, including matches at the same path.
pub fn record(conn: &mut Connection, path: &str, native: &NativeFileIdentity) -> Result<RegistryObservation> {
    if path.is_empty() || !valid_hex(&native.volume_serial, 16) || !valid_hex(&native.file_id, 32) {
        return Err(Error::Operation("invalid registry observation".into()));
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let at_path: Option<i64> = tx.query_row(
        "SELECT identity_id FROM file_locations WHERE path = ?1", [path], |r| r.get(0),
    ).optional()?;
    let by_native: Option<i64> = tx.query_row(
        "SELECT identity_id FROM native_observations WHERE volume_serial = ?1 AND file_id = ?2",
        params![native.volume_serial, native.file_id], |r| r.get(0),
    ).optional()?;
    let (status, identity_id, candidate_id) = match (at_path, by_native) {
        (Some(a), Some(b)) if a == b => {
            tx.execute("UPDATE file_locations SET last_seen = CAST(strftime('%s','now') AS INTEGER) WHERE path = ?1", [path])?;
            ("observed", Some(a), None)
        }
        (Some(a), b) => ("path_conflict", Some(a), b),
        (None, Some(b)) => ("native_candidate", None, Some(b)),
        (None, None) => {
            tx.execute("INSERT INTO file_identities DEFAULT VALUES", [])?;
            let id = tx.last_insert_rowid();
            tx.execute("INSERT INTO native_observations(identity_id, volume_serial, file_id) VALUES (?1, ?2, ?3)", params![id, native.volume_serial, native.file_id])?;
            tx.execute("INSERT INTO file_locations(path, identity_id) VALUES (?1, ?2)", params![path, id])?;
            ("registered", Some(id), None)
        }
    };
    tx.commit()?;
    Ok(RegistryObservation { status, identity_id: identity_id.map(|id| id.to_string()), candidate_id: candidate_id.map(|id| id.to_string()) })
}

/// Explicitly confirmed relocation of a registered object. The caller must
/// observe the destination and establish that the old location is absent.
/// No legacy metadata is moved: the registry is still provisional.
pub fn reconcile_location(
    conn: &mut Connection, old: &str, new: &str, expected_id: i64,
    native: &NativeFileIdentity,
) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    reconcile_location_in_transaction(&tx, old, new, expected_id, native)?;
    tx.commit()?;
    Ok(())
}

/// The caller owns the transaction (e.g. a move with legacy metadata).
pub(crate) fn reconcile_location_in_transaction(
    conn: &Connection, old: &str, new: &str, expected_id: i64,
    native: &NativeFileIdentity,
) -> Result<()> {
    if old.is_empty() || new.is_empty() || old == new || expected_id <= 0
        || !valid_hex(&native.volume_serial, 16) || !valid_hex(&native.file_id, 32)
    {
        return Err(Error::Operation("invalid relocation observation".into()));
    }
    let owner: Option<i64> = conn.query_row(
        "SELECT l.identity_id FROM file_locations l JOIN native_observations n ON n.identity_id = l.identity_id WHERE l.path = ?1 AND n.volume_serial = ?2 AND n.file_id = ?3",
        params![old, native.volume_serial, native.file_id], |r| r.get(0),
    ).optional()?;
    if owner != Some(expected_id) {
        return Err(Error::Operation("relocation identity no longer matches".into()));
    }
    let occupied: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM file_locations WHERE path = ?1)", [new], |r| r.get(0),
    )?;
    if occupied {
        return Err(Error::Operation("destination already registered; reconciliation refused".into()));
    }
    conn.execute(
        "UPDATE file_locations SET path = ?1, last_seen = CAST(strftime('%s','now') AS INTEGER) WHERE path = ?2 AND identity_id = ?3",
        params![new, old, expected_id],
    )?;
    Ok(())
}

#[cfg(test)]
mod identity_registry_tests {
    use super::*;

    fn fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        conn.execute_batch(include_str!("schema/0014_file_identity.sql")).unwrap();
        conn
    }
    fn native(n: u8) -> NativeFileIdentity {
        NativeFileIdentity { volume_serial: "0000000000000001".into(), file_id: format!("{n:032x}") }
    }
    fn count(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0)).unwrap()
    }
    #[test]
    fn repeat_is_idempotent_and_copy_is_distinct() {
        let mut conn = fixture();
        let first = record(&mut conn, "C:/a", &native(1)).unwrap();
        let repeat = record(&mut conn, "C:/a", &native(1)).unwrap();
        let copy = record(&mut conn, "C:/b", &native(2)).unwrap();
        assert_eq!(repeat.status, "observed");
        assert_eq!(first.identity_id, repeat.identity_id);
        assert_ne!(first.identity_id, copy.identity_id);
        assert_eq!(count(&conn, "file_identities"), 2);
    }
    #[test]
    fn another_path_is_candidate_not_automatic_merge() {
        let mut conn = fixture();
        let first = record(&mut conn, "C:/a", &native(1)).unwrap();
        let other = record(&mut conn, "C:/b", &native(1)).unwrap();
        assert_eq!(other.status, "native_candidate");
        assert_eq!(other.candidate_id, first.identity_id);
        assert_eq!(count(&conn, "file_locations"), 1);
    }
    #[test]
    fn replacement_does_not_inherit_identity() {
        let mut conn = fixture();
        let first = record(&mut conn, "C:/a", &native(1)).unwrap();
        let replacement = record(&mut conn, "C:/a", &native(2)).unwrap();
        assert_eq!(replacement.status, "path_conflict");
        assert_eq!(replacement.identity_id, first.identity_id);
        assert_eq!(count(&conn, "file_identities"), 1);
        assert_eq!(record(&mut conn, "C:/a", &native(1)).unwrap().status, "observed");
    }
    #[test]
    fn failure_rolls_back_entire_registration() {
        let mut conn = fixture();
        conn.execute_batch("CREATE TRIGGER reject_location BEFORE INSERT ON file_locations BEGIN SELECT RAISE(ABORT, 'injected'); END;").unwrap();
        assert!(record(&mut conn, "C:/a", &native(1)).is_err());
        for table in ["file_identities", "native_observations", "file_locations"] {
            assert_eq!(count(&conn, table), 0);
        }
        assert!(conn.is_autocommit());
    }
    #[test]
    fn invalid_native_id_is_rejected() {
        let mut conn = fixture();
        assert!(record(&mut conn, "C:/a", &native(0)).is_err());
        assert_eq!(count(&conn, "file_identities"), 0);
    }
    #[test]
    fn reconciliation_moves_only_location() {
        let mut conn = fixture();
        let first = record(&mut conn, "C:/a", &native(1)).unwrap();
        let id = first.identity_id.unwrap().parse().unwrap();
        reconcile_location(&mut conn, "C:/a", "C:/b", id, &native(1)).unwrap();
        assert_eq!(record(&mut conn, "C:/b", &native(1)).unwrap().status, "observed");
        assert_eq!(record(&mut conn, "C:/a", &native(2)).unwrap().status, "registered");
        assert_eq!(count(&conn, "file_identities"), 2);
    }
    #[test]
    fn reconciliation_rejects_stale_identity_and_occupied_destination() {
        let mut conn = fixture();
        let id = record(&mut conn, "C:/a", &native(1)).unwrap().identity_id.unwrap().parse().unwrap();
        record(&mut conn, "C:/b", &native(2)).unwrap();
        assert!(reconcile_location(&mut conn, "C:/a", "C:/b", id, &native(1)).is_err());
        assert!(reconcile_location(&mut conn, "C:/a", "C:/c", id, &native(2)).is_err());
        assert!(reconcile_location(&mut conn, "C:/a", "C:/c", id + 1, &native(1)).is_err());
        assert_eq!(record(&mut conn, "C:/a", &native(1)).unwrap().status, "observed");
        assert_eq!(count(&conn, "file_locations"), 2);
    }
    #[test]
    fn reconciliation_rolls_back_on_update_failure() {
        let mut conn = fixture();
        let id = record(&mut conn, "C:/a", &native(1)).unwrap().identity_id.unwrap().parse().unwrap();
        conn.execute_batch("CREATE TRIGGER reject_move BEFORE UPDATE OF path ON file_locations BEGIN SELECT RAISE(ABORT, 'injected'); END;").unwrap();
        assert!(reconcile_location(&mut conn, "C:/a", "C:/b", id, &native(1)).is_err());
        assert_eq!(record(&mut conn, "C:/a", &native(1)).unwrap().status, "observed");
        assert!(conn.is_autocommit());
    }
}
