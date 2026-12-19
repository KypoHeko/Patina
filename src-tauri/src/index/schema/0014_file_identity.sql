-- Provisional registry only: no legacy metadata is attached automatically.
CREATE TABLE file_identities (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    created_at INTEGER NOT NULL DEFAULT (CAST(strftime('%s','now') AS INTEGER))
);
CREATE TABLE native_observations (
    identity_id INTEGER PRIMARY KEY REFERENCES file_identities(id) ON DELETE RESTRICT,
    volume_serial TEXT NOT NULL CHECK(length(volume_serial) = 16 AND volume_serial NOT GLOB '*[^0-9a-f]*'),
    file_id TEXT NOT NULL CHECK(length(file_id) = 32 AND file_id NOT GLOB '*[^0-9a-f]*'),
    UNIQUE(volume_serial, file_id)
);
CREATE TABLE file_locations (
    path TEXT PRIMARY KEY NOT NULL,
    identity_id INTEGER NOT NULL REFERENCES file_identities(id) ON DELETE RESTRICT,
    last_seen INTEGER NOT NULL DEFAULT (CAST(strftime('%s','now') AS INTEGER))
);
CREATE INDEX idx_file_locations_identity ON file_locations(identity_id);
