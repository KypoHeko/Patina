//! Duplicate detection: group by size -> hash candidates -> groups.

use std::collections::HashMap;
use std::path::Path;
use serde::Serialize;

use crate::error::{Error, Result};
use crate::indexer::{hasher, scanner};
use crate::index::path_key::normalize;

pub const SCAN_CAP: usize = 20_000;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DupGroup {
    pub hash: String,
    pub size: u64,
    pub paths: Vec<String>,
}

/// Find duplicate groups in `dir`: first a cheap grouping by size, then hashing
/// only the candidates (fresh hashes, never the graph hash cache).
/// `on_progress(done, total)` is called during hashing. Groups are sorted by
/// descending size.
pub fn find<F>(dir: &str, on_progress: F) -> Result<Vec<DupGroup>>
where
    F: Fn(usize, usize),
{
    let mut by_size: HashMap<u64, Vec<scanner::ScanFile>> = HashMap::new();
    for f in scanner::walk(dir, SCAN_CAP) {
        if f.size > 0 {
            by_size.entry(f.size).or_default().push(f);
        }
    }

    let candidates: Vec<scanner::ScanFile> = by_size
        .into_iter()
        .filter(|(_, g)| g.len() >= 2)
        .flat_map(|(_, g)| g)
        .collect();
    if candidates.is_empty() {
        on_progress(0, 0);
        return Ok(Vec::new());
    }

    let total = candidates.len();
    on_progress(0, total);
    let mut by_hash: HashMap<(u64, String), Vec<String>> = HashMap::new();
    for (i, f) in candidates.into_iter().enumerate() {
        if let Ok(hash) = checked_hash(&f.path, f.size) {
            by_hash.entry((f.size, hash)).or_default().push(f.path);
        }
        let done = i + 1;
        if done.is_multiple_of(8) || done == total {
            on_progress(done, total);
        }
    }
    let mut groups: Vec<DupGroup> = by_hash
        .into_iter()
        .filter(|(_, paths)| paths.len() > 1)
        .map(|((size, hash), mut paths)| { paths.sort(); DupGroup { hash, size, paths } })
        .collect();
    groups.sort_by(|a, b| b.size.cmp(&a.size));
    Ok(groups)
}

fn regular_metadata(path: &str) -> Result<std::fs::Metadata> {
    let md = std::fs::symlink_metadata(path)?;
    if !md.is_file() {
        return Err(Error::Operation(format!("not a regular duplicate file: {path}")));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if md.file_attributes() & 0x400 != 0 {
            return Err(Error::Operation(format!("reparse point rejected: {path}")));
        }
    }
    Ok(md)
}

fn checked_hash(path: &str, size: u64) -> Result<String> {
    let before = regular_metadata(path)?;
    if before.len() != size {
        return Err(Error::Operation(format!("duplicate size changed: {path}")));
    }
    let modified = before.modified()?;
    let hash = hasher::hash_file(path)?;
    let after = regular_metadata(path)?;
    if after.len() != size || after.modified()? != modified {
        return Err(Error::Operation(format!("duplicate changed during verification: {path}")));
    }
    Ok(hash)
}

/// Revalidate the whole selection before any deletion, then revalidate each
/// pair immediately before calling the trash operation. No cache is consulted.
/// Path-based shell deletion still has a race with external writers/renames.
pub fn remove_verified<F>(keeper: &str, targets: &[String], size: u64, hash: &str, mut trash: F) -> Result<()>
where F: FnMut(&str) -> Result<()> {
    if targets.is_empty() || size == 0 || hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Operation("invalid duplicate selection".into()));
    }
    let key = |p: &str| -> Result<String> {
        if !Path::new(p).is_absolute() {
            return Err(Error::InvalidPath(p.into()));
        }
        regular_metadata(p)?;
        Ok(normalize(&std::fs::canonicalize(p)?.to_string_lossy()))
    };
    let keeper_key = key(keeper)?;
    let mut seen = std::collections::HashSet::new();
    seen.insert(keeper_key.clone());
    let mut target_keys = Vec::new();
    let verify = |p: &str| -> Result<()> {
        if checked_hash(p, size)? != hash {
            return Err(Error::Operation(format!("duplicate content changed: {p}")));
        }
        Ok(())
    };
    verify(keeper)?;
    for p in targets {
        let k = key(p)?;
        if !seen.insert(k.clone()) {
            return Err(Error::Operation("duplicate selection aliases another path".into()));
        }
        verify(p)?;
        target_keys.push(k);
    }
    for (p, expected_key) in targets.iter().zip(target_keys.iter()) {
        if key(keeper)? != keeper_key || key(p)? != *expected_key {
            return Err(Error::Operation("duplicate path changed".into()));
        }
        verify(keeper)?;
        verify(p)?;
        trash(p)?;
        match std::fs::symlink_metadata(p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
            Err(e) => return Err(e.into()),
            Ok(_) => return Err(Error::Operation(format!("duplicate removal not confirmed: {p}"))),
        }
    }
    Ok(())
}

#[cfg(test)]
mod safe_removal_tests {
    use super::*;
    fn fixture() -> (tempfile::TempDir, String, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::write(&a, b"same").unwrap();
        std::fs::write(&b, b"same").unwrap();
        (dir, a.to_str().unwrap().into(), b.to_str().unwrap().into(), blake3::hash(b"same").to_hex().to_string())
    }
    #[test]
    fn rescanning_reads_fresh_content() {
        let (dir, _a, b, _hash) = fixture();
        let root = dir.path().to_str().unwrap();
        assert_eq!(find(root, |_, _| {}).unwrap().len(), 1);
        std::fs::write(b, b"diff").unwrap();
        assert!(find(root, |_, _| {}).unwrap().is_empty());
    }
    #[test]
    fn rejects_same_size_changed_target() {
        let (_dir, a, b, hash) = fixture();
        std::fs::write(&b, b"diff").unwrap();
        assert!(remove_verified(&a, &[b.clone()], 4, &hash, |_| panic!("must not delete")).is_err());
        assert_eq!(std::fs::read(b).unwrap(), b"diff");
    }
    #[test]
    fn rejects_keeper_alias_and_missing_keeper() {
        let (_dir, a, b, hash) = fixture();
        assert!(remove_verified(&a, &[a.clone()], 4, &hash, |_| panic!("must not delete")).is_err());
        std::fs::remove_file(&a).unwrap();
        assert!(remove_verified(&a, &[b], 4, &hash, |_| panic!("must not delete")).is_err());
    }
    #[test]
    fn verified_removal_keeps_survivor() {
        let (_dir, a, b, hash) = fixture();
        remove_verified(&a, &[b.clone()], 4, &hash, |p| { std::fs::remove_file(p)?; Ok(()) }).unwrap();
        assert_eq!(std::fs::read(a).unwrap(), b"same");
        assert!(!Path::new(&b).exists());
    }
    #[test]
    fn cancelled_removal_is_not_success() {
        let (_dir, a, b, hash) = fixture();
        assert!(remove_verified(&a, &[b.clone()], 4, &hash, |_| Ok(())).is_err());
        assert!(Path::new(&b).exists());
    }
    #[test]
    fn rechecks_keeper_between_removals() {
        let (dir, a, b, hash) = fixture();
        let c = dir.path().join("c").to_str().unwrap().to_string();
        std::fs::write(&c, b"same").unwrap();
        assert!(remove_verified(&a, &[b.clone(), c.clone()], 4, &hash, |p| {
            assert_eq!(p, b.as_str());
            std::fs::remove_file(p)?;
            std::fs::write(&a, b"diff")?;
            Ok(())
        }).is_err());
        assert!(Path::new(&c).exists());
    }
}
