//! Index layer (SQLite).

pub mod chunker;
pub mod content_index;
pub mod db;
pub mod dir_agg;
pub mod edges;
pub mod file_index;
pub mod files;
pub mod identity_registry;
pub mod identity_tags;
pub mod metadata_identity;
pub mod path_bounds;
pub mod path_key;
pub mod quick_access;
pub mod tags;
pub mod text_detect;
pub mod usn_position;
pub mod version_compress;
pub mod versions;

pub mod identity_edges;
