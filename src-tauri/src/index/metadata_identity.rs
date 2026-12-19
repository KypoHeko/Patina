//! Read-only inventory of metadata awaiting explicit identity reconciliation.
use rusqlite::Connection;
use crate::error::Result;

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataInventory {
    pub unclaimed_tags: i64,
    pub unclaimed_versions: i64,
    pub unclaimed_edges: i64,
}

pub fn inventory(conn: &Connection) -> Result<MetadataInventory> {
    Ok(conn.query_row(
        "SELECT (SELECT count(*) FROM file_tags WHERE identity_id IS NULL),
                (SELECT count(*) FROM versions WHERE identity_id IS NULL),
                (SELECT count(*) FROM file_edges WHERE src_identity_id IS NULL OR dst_identity_id IS NULL)",
        [], |r| Ok(MetadataInventory {
            unclaimed_tags: r.get(0)?,
            unclaimed_versions: r.get(1)?,
            unclaimed_edges: r.get(2)?,
        }),
    )?)
}
