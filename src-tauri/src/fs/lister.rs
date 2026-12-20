//! Reading directory contents.

use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

use crate::error::Result;
use crate::models::file::{EntryKind, FileEntry};

/// Build an entry from an arbitrary path (for virtual lists, e.g. by tag).
pub fn entry_from_path(path: &str) -> Option<FileEntry> {
    let p = Path::new(path);
    let meta = fs::metadata(p).ok()?;
    let name = p
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string());
    let kind = if meta.is_dir() {
        EntryKind::Folder
    } else {
        EntryKind::File
    };
    let size = if matches!(kind, EntryKind::File) { meta.len() } else { 0 };
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64);
    let extension = match kind {
        EntryKind::File => p.extension().map(|e| e.to_string_lossy().into_owned()),
        EntryKind::Folder => None,
    };
    Some(FileEntry { name, path: path.to_string(), kind, size, modified, extension })
}

#[derive(serde::Serialize)]
pub struct Listing {
    pub entries: Vec<FileEntry>,
    pub skipped: usize,
}

pub fn list_dir(path: &str) -> Result<Listing> {
    let dir = Path::new(path);
    // Preserve the OS error on an inaccessible root. Only individual failures
    // are recoverable as a partial listing.
    Ok(collect_entries(fs::read_dir(dir)?))
}

fn collect_entries(items: impl Iterator<Item = std::io::Result<fs::DirEntry>>) -> Listing {
    let mut entries = Vec::new();
    let mut skipped = 0;
    for dirent in items {
        let dirent = match dirent {
            Ok(d) => d,
            Err(_) => { skipped += 1; continue; }
        };
        let meta = match dirent.metadata() {
            Ok(m) => m,
            Err(_) => { skipped += 1; continue; }
        };

        let full = dirent.path();
        let name = dirent.file_name().to_string_lossy().into_owned();
        let kind = if meta.is_dir() {
            EntryKind::Folder
        } else {
            EntryKind::File
        };
        let size = if matches!(kind, EntryKind::File) { meta.len() } else { 0 };
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64);
        let extension = match kind {
            EntryKind::File => full.extension().map(|e| e.to_string_lossy().into_owned()),
            EntryKind::Folder => None,
        };

        entries.push(FileEntry {
            name,
            path: full.to_string_lossy().into_owned(),
            kind,
            size,
            modified,
            extension,
        });
    }

    // Sorting is not done here: the single source of truth is the front end
    // (sortedEntries: folders above files + the active column). Double sorting
    // was wasted work on every directory listing.
    Listing { entries, skipped }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn distinguishes_empty_partial_and_unavailable() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let path = dir.to_str().unwrap();
        assert_eq!(list_dir(path).unwrap().skipped, 0);
        fs::write(tmp.path().join("visible"), b"ok").unwrap();
        let fault = Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        let result = collect_entries(std::iter::once(fault).chain(fs::read_dir(path).unwrap()));
        assert_eq!(result.skipped, 1);
        assert_eq!(result.entries[0].name, "visible");
        tmp.close().unwrap();
        assert!(list_dir(path).is_err());
    }
}
