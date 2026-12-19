//! File operations: copy, move, delete to Trash, rename.

use fs_extra::dir::CopyOptions;

use crate::error::{Error, Result};

fn opts(overwrite: bool) -> CopyOptions {
    let mut o = CopyOptions::new();
    o.overwrite = overwrite;
    o
}

pub fn copy_entries(sources: &[String], dest_dir: &str, overwrite: bool) -> Result<()> {
    fs_extra::copy_items(sources, dest_dir, &opts(overwrite))
        .map_err(|e| Error::Operation(e.to_string()))?;
    Ok(())
}

pub fn move_entries(sources: &[String], dest_dir: &str, overwrite: bool) -> Result<()> {
    fs_extra::move_items(sources, dest_dir, &opts(overwrite))
        .map_err(|e| Error::Operation(e.to_string()))?;
    Ok(())
}

pub fn delete_entries(paths: &[String]) -> Result<()> {
    // Windows — native IFileOperation (UAC, long and UNC paths);
    // other OSes — the `trash` crate (fallback inside platform).
    delete_checked(paths, crate::platform::delete_to_recycle_bin)
}

/// A successful platform return is not sufficient if any selected path remains.
/// Treat access failures as uncertainty, not as evidence of absence.
fn delete_checked<F>(paths: &[String], delete: F) -> Result<()>
where
    F: FnOnce(&[String]) -> Result<()>,
{
    if paths.is_empty() {
        return Ok(());
    }
    for path in paths {
        let p = std::path::Path::new(path);
        if !p.is_absolute() || p.file_name().is_none() || path.contains('\0') {
            return Err(Error::InvalidPath(path.clone()));
        }
        std::fs::symlink_metadata(p)?;
    }
    delete(paths)?;
    for path in paths {
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
            Ok(_) => return Err(Error::Operation(format!(
                "deletion incomplete: entry still exists: {path}"
            ))),
            Err(e) => return Err(Error::Operation(format!(
                "cannot verify deletion of {path}: {e}"
            ))),
        }
    }
    Ok(())
}

pub fn rename_entry(path: &str, new_name: &str) -> Result<String> {
    if new_name.is_empty() || new_name.contains('/') || new_name.contains('\\') {
        return Err(Error::InvalidPath(format!("invalid name: {new_name}")));
    }
    let src = std::path::Path::new(path);
    let parent = src
        .parent()
        .ok_or_else(|| Error::InvalidPath(path.to_string()))?;
    let dest = parent.join(new_name);
    if dest.exists() {
        return Err(Error::Operation(format!("already exists: {new_name}")));
    }
    std::fs::rename(src, &dest)?;
    Ok(dest.to_string_lossy().into_owned())
}

#[cfg(test)]
mod safe_delete_tests {
    use super::*;

    #[test]
    fn rejects_partial_success() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let paths = vec![a.to_string_lossy().into_owned(), b.to_string_lossy().into_owned()];
        assert!(delete_checked(&paths, |_| {
            std::fs::remove_file(&a)?;
            Ok(())
        }).is_err());
        assert!(!a.exists());
        assert!(b.exists());
    }

    #[test]
    fn accepts_complete_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        std::fs::write(&a, b"a").unwrap();
        let paths = vec![a.to_string_lossy().into_owned()];
        delete_checked(&paths, |_| {
            std::fs::remove_file(&a)?;
            Ok(())
        }).unwrap();
    }

    #[test]
    fn rejects_missing_entry_before_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("missing.txt");
        std::fs::write(&a, b"a").unwrap();
        let paths = vec![a.to_string_lossy().into_owned(), b.to_string_lossy().into_owned()];
        assert!(delete_checked(&paths, |_| panic!("must not delete")).is_err());
        assert!(a.exists());
    }

    #[test]
    fn propagates_cancelled_operation() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        std::fs::write(&a, b"a").unwrap();
        let paths = vec![a.to_string_lossy().into_owned()];
        assert!(delete_checked(&paths, |_| Err(Error::Operation("cancelled".into()))).is_err());
        assert!(a.exists());
    }
}
