//! Patina application assembly point.

mod commands;
mod error;
mod fs;
mod index;
mod indexer;
mod models;
mod state;
mod platform;

use tauri::Manager;

use state::AppState;

pub use error::{Error, Result};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .setup(|app| {
            let data_dir = app
                .path()
                .app_data_dir()
                .map_err(|e| Error::InvalidPath(e.to_string()))?;
            std::fs::create_dir_all(&data_dir)?;
            // Acquire before opening/migrating SQLite or touching the CAS.
            let storage_lock = state::lock_storage(&data_dir)?;
            let conn = index::db::open(app.handle())?;
            app.manage(storage_lock);
            let versions_dir = data_dir.join("versions");
            let thumbs_dir = data_dir.join("thumbs");
            std::fs::create_dir_all(&versions_dir)?;
            std::fs::create_dir_all(&thumbs_dir)?;
            app.manage(AppState::new(conn, versions_dir, thumbs_dir));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::fs::list_dir,
            commands::fs::observe_file_identity,
            commands::fs::register_file_identity,
            commands::fs::reconcile_file_identity,
            commands::fs::metadata_identity_inventory,
            commands::fs::home_dir,
            commands::fs::copy_entries,
            commands::fs::move_entries,
            commands::fs::delete_entries,
            commands::fs::rename_entry,
            commands::fs::create_folder,
            commands::fs::check_conflicts,
            commands::fs::read_preview,
            commands::fs::read_graph_ignore,
            commands::system::open_path,
            commands::system::reveal_in_explorer,
            commands::system::quick_access,
            commands::system::quick_access_save,
            commands::system::list_drives,
            commands::system::list_storage,
            commands::system::native_icon,
            commands::tags::assign_tag,
            commands::tags::assign_identity_tag,
            commands::tags::adopt_legacy_tag,
            commands::tags::remove_identity_tag,
            commands::tags::list_identity_tags,
            commands::tags::remove_tag,
            commands::tags::tags_for_paths,
            commands::tags::paths_for_tag,
            commands::tags::list_tag,
            commands::tags::tag_counts,
            commands::duplicates::find_duplicates,
            commands::duplicates::remove_duplicates,
            commands::versions::snapshot_version,
            commands::versions::list_versions,
            commands::versions::restore_version,
            commands::versions::delete_version,
            commands::versions::audit_version_store,
            commands::relationships::add_relationship,
            commands::relationships::set_identity_relationship,
            commands::relationships::list_identity_relationships,
            commands::relationships::remove_relationship,
            commands::relationships::file_graph,
            commands::relationships::hash_graph_files,
            commands::watch::set_watch,
            commands::file_index::reindex_tree,
            commands::file_index::search_files,
            commands::content::reindex_content,
            commands::content::search_content,
            commands::indexing::start_index,
            commands::indexing::rebuild_edges,
            commands::dir_size::compute_dir_sizes,
            commands::dir_size::dir_sizes,
        ])
        .run(tauri::generate_context!())
        .expect("failed to start Patina");
}
