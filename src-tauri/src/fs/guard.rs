//! Conservative preflight for public filesystem mutations. Not a sandbox.
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use crate::{Error, Result};

static MUTATIONS: Mutex<()> = Mutex::new(());
pub fn mutation_lock() -> Result<MutexGuard<'static, ()>> {
    MUTATIONS.lock().map_err(|_| Error::Operation("filesystem mutation lock poisoned".into()))
}
pub fn storage_root(state: &crate::state::AppState) -> Result<PathBuf> {
    let root = state.versions_dir.parent().ok_or_else(|| Error::InvalidPath("storage root".into()))?;
    Ok(root.canonicalize()?)
}
fn reparse(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)] {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))] { meta.file_type().is_symlink() }
}
fn key(path: &Path) -> PathBuf {
    #[cfg(windows)] { PathBuf::from(path.to_string_lossy().to_lowercase()) }
    #[cfg(not(windows))] { path.to_path_buf() }
}
pub fn require_absent(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
        Ok(_) => Err(Error::Operation("destination already exists; overwrite is disabled".into())),
    }
}
/// Accept an existing object or a missing final component, never missing parents.
pub fn check(storage: &Path, path: &Path) -> Result<()> {
    let invalid = || Error::InvalidPath(path.display().to_string());
    if !path.is_absolute() || path.file_name().is_none() { return Err(invalid()); }
    #[cfg(windows)] {
        use std::path::Prefix;
        if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::UNC(_, _))) {
            return Err(invalid());
        }
    }
    for component in path.components() {
        match component {
            Component::Normal(name) => super::operations::validate_leaf(name.to_str().ok_or_else(invalid)?)?,
            Component::ParentDir | Component::CurDir => return Err(invalid()),
            _ => {}
        }
    }
    let mut resolved = None;
    for ancestor in path.ancestors() {
        match std::fs::symlink_metadata(ancestor) {
            Ok(meta) => {
                if reparse(&meta) { return Err(Error::Operation("reparse points are not supported for this operation".into())); }
                if resolved.is_none() {
                    let mut full = ancestor.canonicalize()?;
                    if ancestor != path { full.push(path.file_name().ok_or_else(invalid)?); }
                    resolved = Some(full);
                }
            }
            Err(e) if ancestor == path && e.kind() == std::io::ErrorKind::NotFound => {},
            Err(e) => return Err(e.into()),
        }
        // A Windows drive/UNC prefix without a root is not a filesystem object.
        if ancestor.parent().is_none() || ancestor.parent().is_some_and(|p| !p.is_absolute()) { break; }
    }
    let target = key(&resolved.ok_or_else(invalid)?);
    let storage = key(storage);
    if target.starts_with(&storage) || storage.starts_with(&target) {
        return Err(Error::Operation("operation intersects active Patina storage".into()));
    }
    Ok(())
}
pub fn overlaps(source: &Path, target: &Path) -> Result<bool> {
    let source = key(&source.canonicalize()?);
    let target = key(target);
    Ok(source.starts_with(&target) || target.starts_with(&source))
}
/// fs_extra may follow links in a recursively copied tree; refuse them first.
pub fn check_copy_tree(path: &Path) -> Result<()> {
    for entry in walkdir::WalkDir::new(path).follow_links(false) {
        let entry = entry.map_err(|e| Error::Operation(e.to_string()))?;
        if reparse(&std::fs::symlink_metadata(entry.path())?) {
            return Err(Error::Operation("copy tree contains a reparse point".into()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn release03_guard_rejects_storage_and_ancestors() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("parent");
        let storage = parent.join("store");
        std::fs::create_dir_all(&storage).unwrap();
        let canonical = storage.canonicalize().unwrap();
        assert!(check(&canonical, &parent).is_err());
        assert!(check(&canonical, &storage.join("patina.db")).is_err());
        assert!(check(&canonical, &parent.join("other")).is_ok());
        assert!(check(&canonical, Path::new("relative.txt")).is_err());
        assert!(check(&canonical, &parent.join("missing").join("file")).is_err());
        assert!(require_absent(&storage).is_err());
        let source = parent.join("source");
        std::fs::create_dir(&source).unwrap();
        let child = source.canonicalize().unwrap().join("child");
        assert!(overlaps(&source, &child).unwrap());
        assert!(!overlaps(&source, &parent.canonicalize().unwrap().join("other")).unwrap());
    }
}
