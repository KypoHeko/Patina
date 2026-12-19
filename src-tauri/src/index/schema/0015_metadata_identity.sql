-- Transitional schema: legacy metadata remains unclaimed. Never infer ownership
-- from a path match. Existing repositories continue to use their legacy keys
-- until identity-aware reads and writes are switched over together.
ALTER TABLE file_tags ADD COLUMN identity_id INTEGER REFERENCES file_identities(id) ON DELETE RESTRICT;
ALTER TABLE versions ADD COLUMN identity_id INTEGER REFERENCES file_identities(id) ON DELETE RESTRICT;
ALTER TABLE file_edges ADD COLUMN src_identity_id INTEGER REFERENCES file_identities(id) ON DELETE RESTRICT;
ALTER TABLE file_edges ADD COLUMN dst_identity_id INTEGER REFERENCES file_identities(id) ON DELETE RESTRICT;
CREATE INDEX idx_tags_identity ON file_tags(identity_id);
CREATE INDEX idx_versions_identity ON versions(identity_id);
CREATE INDEX idx_edges_src_identity ON file_edges(src_identity_id);
CREATE INDEX idx_edges_dst_identity ON file_edges(dst_identity_id);
