-- Pilot storage: legacy path tags remain untouched until explicit adoption.
CREATE TABLE identity_tags (
    identity_id INTEGER NOT NULL REFERENCES file_identities(id) ON DELETE RESTRICT,
    tag_id TEXT NOT NULL,
    PRIMARY KEY(identity_id, tag_id)
);
CREATE INDEX idx_identity_tags_tag ON identity_tags(tag_id);
