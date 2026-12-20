//! Open the connection and apply migrations (version tracked via PRAGMA user_version).

use std::fs;

use rusqlite::Connection;
use tauri::{AppHandle, Manager};

use crate::error::{Error, Result};

const MIGRATIONS: &[&str] = &[
    include_str!("schema/0001_tags.sql"),
    include_str!("schema/0002_files.sql"),
    include_str!("schema/0003_versions.sql"),
    include_str!("schema/0004_relationships.sql"),
    include_str!("schema/0005_file_index.sql"),
    include_str!("schema/0006_file_edges.sql"),
    include_str!("schema/0007_quick_access.sql"),
    include_str!("schema/0008_usn_position.sql"),
    include_str!("schema/0009_dir_agg.sql"),
    include_str!("schema/0010_version_label.sql"),
    include_str!("schema/0011_version_strategy.sql"),
    include_str!("schema/0012_version_chunks.sql"),
    include_str!("schema/0013_dict_zstd_count.sql"),
    include_str!("schema/0014_file_identity.sql"),
    include_str!("schema/0015_metadata_identity.sql"),
    include_str!("schema/0016_identity_tags.sql"),
    include_str!("schema/0017_identity_edges.sql"),
];

pub fn open(app: &AppHandle) -> Result<Connection> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| Error::InvalidPath(e.to_string()))?;
    fs::create_dir_all(&dir)?;

    let conn = Connection::open(dir.join("patina.db"))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;
         PRAGMA synchronous = FULL;
         PRAGMA cache_size = -64000;",
    )?;
    run_migrations(&conn)?;
    Ok(conn)
}

fn run_migrations(conn: &Connection) -> Result<()> {
    let mut version: usize =
        conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? as usize;
    if version > MIGRATIONS.len() {
        return Err(Error::Operation(format!("Database schema {version} is newer than supported schema {}. Use a newer Patina.", MIGRATIONS.len())));
    }
    // Check an existing store before applying DDL, without a full scan on every launch.
    if version > 0 && version < MIGRATIONS.len() {
        let status: String = conn.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
        if status != "ok" {
            return Err(Error::Operation(format!("database check failed before upgrade: {status}")));
        }
    }
    while version < MIGRATIONS.len() {
        // Atomicity: the migration's DDL and the PRAGMA user_version update must
        // land in the SAME transaction. Otherwise a crash between COMMIT and the
        // separate pragma_update would leave the schema applied but user_version
        // stale — on the next launch the same migration would re-run and fail
        // (e.g. ALTER TABLE ADD COLUMN: "duplicate column name"). By concatenating
        // the migration SQL with the PRAGMA into a single execute_batch under one
        // BEGIN/COMMIT, both commit (or roll back) together.
        let next_version = version + 1;
        let batch = format!(
            "BEGIN;\n{}\nPRAGMA user_version = {};\nCOMMIT;",
            MIGRATIONS[version], next_version
        );
        if let Err(e) = conn.execute_batch(&batch).map_err(Error::from) {
            // BEGIN may have opened a transaction that survived the failure
            // (the error could come from the migration SQL itself, before COMMIT).
            // Best-effort rollback — ignore the result, the connection is unusable
            // for the next iteration anyway since we return the error.
            let _ = conn.execute_batch("ROLLBACK");
            return Err(e);
        }
        version = next_version;
    }
    Ok(())
}
#[cfg(test)]
mod identity_migration_tests {
    use super::*;

    #[test]
    fn migration_14_preserves_legacy_tags_and_is_idempotent() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        for (i, sql) in MIGRATIONS[..13].iter().enumerate() {
            conn.execute_batch(sql).unwrap();
            conn.pragma_update(None, "user_version", (i + 1) as i64).unwrap();
        }
        conn.execute("INSERT INTO file_tags(path, tag_id) VALUES ('legacy', 'test')", []).unwrap();
        run_migrations(&conn).unwrap();
        run_migrations(&conn).unwrap();
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(version, MIGRATIONS.len() as i64);
        let tag: String = conn.query_row("SELECT tag_id FROM file_tags WHERE path = 'legacy'", [], |r| r.get(0)).unwrap();
        assert_eq!(tag, "test");
        assert_eq!(conn.query_row("SELECT count(*) FROM file_identities", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }
}

#[cfg(test)]
mod metadata_identity_migration_tests {
    use super::*;

    #[test]
    fn legacy_metadata_stays_unclaimed_even_with_matching_registry_path() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        for (i, sql) in MIGRATIONS[..14].iter().enumerate() {
            conn.execute_batch(sql).unwrap();
            conn.pragma_update(None, "user_version", (i + 1) as i64).unwrap();
        }
        conn.execute_batch("INSERT INTO file_identities(id) VALUES (1);
            INSERT INTO file_locations(path, identity_id) VALUES ('a', 1);
            INSERT INTO file_tags(path, tag_id) VALUES ('a', 'test');
            INSERT INTO versions(id, path, ts, size, hash, strategy) VALUES (7, 'a', 1, 3, 'hash', 'chunked');
            INSERT INTO version_chunks(version_id, chunk_order, chunk_hash, chunk_size) VALUES (7, 0, 'chunk', 3);
            INSERT INTO file_edges(src, dst, kind) VALUES ('a', 'b', 'manual');").unwrap();
        run_migrations(&conn).unwrap();
        run_migrations(&conn).unwrap();
        let report = crate::index::metadata_identity::inventory(&conn).unwrap();
        assert_eq!((report.unclaimed_tags, report.unclaimed_versions, report.unclaimed_edges), (1, 1, 1));
        assert_eq!(conn.query_row("SELECT chunk_hash FROM version_chunks WHERE version_id = 7", [], |r| r.get::<_, String>(0)).unwrap(), "chunk");
        assert_eq!(conn.query_row("SELECT hash FROM versions WHERE id = 7", [], |r| r.get::<_, String>(0)).unwrap(), "hash");
        assert!(conn.execute("UPDATE versions SET identity_id = 999 WHERE id = 7", []).is_err());
        assert_eq!(conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0)).unwrap(), MIGRATIONS.len() as i64);
    }
}

#[cfg(test)]
#[test]
fn release01_rejects_future_schema() {
    let conn = Connection::open_in_memory().unwrap();
    let future = MIGRATIONS.len() as i64 + 1;
    conn.pragma_update(None, "user_version", future).unwrap();
    assert!(run_migrations(&conn).is_err());
    assert_eq!(conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0)).unwrap(), future);
}


#[cfg(test)]
mod release04_migration_tests {
    use super::*;

    #[test]
    fn release04_all_supported_schema_versions_upgrade_and_reopen() {
        for start in 0..=MIGRATIONS.len() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("upgrade.db");
            {
                let conn = Connection::open(&path).unwrap();
                conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL;").unwrap();
                for (i, sql) in MIGRATIONS[..start].iter().enumerate() {
                    conn.execute_batch(sql).unwrap();
                    conn.pragma_update(None, "user_version", (i + 1) as i64).unwrap();
                }
                if start >= 1 {
                    conn.execute("INSERT INTO file_tags(path, tag_id) VALUES ('legacy', 'urgent')", []).unwrap();
                }
                if start >= 3 {
                    conn.execute("INSERT INTO versions(id, path, ts, size, hash) VALUES (9, 'legacy', 1, 3, 'old-hash')", []).unwrap();
                }
                if start >= 4 {
                    conn.execute("INSERT INTO relationships(a,b) VALUES ('legacy','other')", []).unwrap();
                }
                if start >= 6 {
                    conn.execute("INSERT INTO file_edges(src,dst,kind) VALUES ('legacy','other','manual')", []).unwrap();
                }
                if start >= 12 {
                    conn.execute("UPDATE versions SET strategy='chunked' WHERE id=9", []).unwrap();
                    conn.execute("INSERT INTO version_chunks(version_id,chunk_order,chunk_hash,chunk_size) VALUES (9,0,'old-chunk',3)", []).unwrap();
                }
                run_migrations(&conn).unwrap_or_else(|e| panic!("migration from {start}: {e}"));
            }
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
            run_migrations(&conn).unwrap();
            assert_eq!(conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0)).unwrap(), MIGRATIONS.len() as i64);
            assert_eq!(conn.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0)).unwrap(), "ok");
            assert_eq!(conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
            if start >= 1 {
                assert_eq!(conn.query_row("SELECT tag_id FROM file_tags WHERE path='legacy'", [], |r| r.get::<_, String>(0)).unwrap(), "urgent");
            }
            if start >= 3 {
                assert_eq!(conn.query_row("SELECT hash FROM versions WHERE id=9", [], |r| r.get::<_, String>(0)).unwrap(), "old-hash");
            }
            if start >= 4 {
                assert_eq!(conn.query_row("SELECT count(*) FROM file_edges WHERE src='legacy' AND dst='other' AND kind='manual'", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
            }
            if start >= 12 {
                assert_eq!(conn.query_row("SELECT chunk_hash FROM version_chunks WHERE version_id=9", [], |r| r.get::<_, String>(0)).unwrap(), "old-chunk");
            }
        }
    }
}
