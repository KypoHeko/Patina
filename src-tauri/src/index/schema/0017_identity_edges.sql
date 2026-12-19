CREATE TABLE identity_edges (
    a INTEGER NOT NULL REFERENCES file_identities(id) ON DELETE RESTRICT,
    b INTEGER NOT NULL REFERENCES file_identities(id) ON DELETE RESTRICT,
    CHECK(a < b),
    PRIMARY KEY(a, b)
);
CREATE INDEX idx_identity_edges_b ON identity_edges(b);
