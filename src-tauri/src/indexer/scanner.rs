//! Strict capped directory scan for duplicate detection.
use walkdir::WalkDir;
use crate::error::{Error, Result};

pub struct ScanFile {
    pub path: String,
    pub size: u64,
}

pub fn walk(dir: &str, cap: usize) -> Result<Vec<ScanFile>> {
    if !std::path::Path::new(dir).is_dir() { return Err(Error::NotADirectory(dir.into())); }
    let mut files = Vec::new();
    for entry in WalkDir::new(dir).min_depth(1) {
        let e = entry.map_err(|e| Error::Operation(format!("duplicate scan incomplete: {e}")))?;
        if !e.file_type().is_file() { continue; }
        if files.len() == cap {
            return Err(Error::Operation(format!("duplicate scan exceeds {cap} files")));
        }
        let md = e.metadata().map_err(|e| Error::Operation(format!("duplicate metadata: {e}")))?;
        files.push(ScanFile { path: e.path().to_string_lossy().into_owned(), size: md.len() });
    }
    Ok(files)
}

#[cfg(test)]
#[test]
fn release02_duplicate_scan_rejects_truncation() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a"), b"a").unwrap();
    std::fs::write(dir.path().join("b"), b"b").unwrap();
    let path = dir.path().to_str().unwrap();
    assert_eq!(walk(path, 2).unwrap().len(), 2);
    assert!(walk(path, 1).is_err());
}
