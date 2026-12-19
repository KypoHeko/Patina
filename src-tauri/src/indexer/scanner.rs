//! Recursive directory walk (files only), capped for duplicate detection.

use walkdir::WalkDir;

pub struct ScanFile {
    pub path: String,
    pub size: u64,
}

/// Files under `dir`, at most `cap` of them.
pub fn walk(dir: &str, cap: usize) -> Vec<ScanFile> {
    WalkDir::new(dir)
        .min_depth(1)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| {
            let md = e.metadata().ok()?;
            Some(ScanFile {
                path: e.path().to_string_lossy().into_owned(),
                size: md.len(),
            })
        })
        .take(cap)
        .collect()
}
