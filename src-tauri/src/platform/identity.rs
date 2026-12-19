//! Native identity observations, not permanent logical file identifiers.
use std::path::Path;
use crate::error::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeFileIdentity {
    // Hex strings preserve all bits across the JavaScript IPC boundary.
    pub volume_serial: String,
    pub file_id: String,
}

#[cfg(windows)]
pub fn observe(path: &Path) -> Result<NativeFileIdentity> {
    use std::fs::OpenOptions;
    use std::os::windows::{fs::{MetadataExt, OpenOptionsExt}, io::AsRawHandle};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        GetFileInformationByHandleEx, FileIdInfo, FILE_ID_INFO,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_SHARE_DELETE,
        FILE_ATTRIBUTE_REPARSE_POINT,
    };
    if !path.is_absolute() {
        return Err(Error::InvalidPath("identity requires an absolute path".into()));
    }
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    // Query the opened object, not a second lookup of its pathname.
    if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(Error::Operation("identity of reparse points is not supported".into()));
    }
    let mut info = FILE_ID_INFO::default();
    // SAFETY: the File owns a valid handle for this call; info is a writable
    // buffer of the exact size required by FileIdInfo.
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(file.as_raw_handle()), FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    }.map_err(|e| Error::Operation(format!("FileIdInfo: {e}")))?;
    let id = info.FileId.Identifier;
    if info.VolumeSerialNumber == 0 || id == [0; 16] {
        return Err(Error::Operation("filesystem returned an unusable file identity".into()));
    }
    Ok(NativeFileIdentity {
        volume_serial: format!("{:016x}", info.VolumeSerialNumber),
        file_id: id.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(""),
    })
}

#[cfg(not(windows))]
pub fn observe(_path: &Path) -> Result<NativeFileIdentity> {
    Err(Error::Operation("native file identity is not supported on this platform".into()))
}

/// Native same-volume move without replacement or copy/delete fallback.
#[cfg(windows)]
pub(crate) fn move_no_replace(old: &str, new: &str) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVE_FILE_FLAGS};
    if old.contains('\0') || new.contains('\0') || !Path::new(old).is_absolute() || !Path::new(new).is_absolute() {
        return Err(Error::InvalidPath("native move requires absolute NUL-free paths".into()));
    }
    let wide = |s: &str| std::ffi::OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (src,dst) = (wide(old),wide(new));
    // No MOVEFILE_REPLACE_EXISTING and no MOVEFILE_COPY_ALLOWED.
    unsafe { MoveFileExW(PCWSTR(src.as_ptr()),PCWSTR(dst.as_ptr()),MOVE_FILE_FLAGS(0)) }
        .map_err(|e| Error::Operation(format!("native move failed: {e}")))
}

#[cfg(not(windows))]
pub(crate) fn move_no_replace(_old: &str, _new: &str) -> Result<()> {
    Err(Error::Operation("native identity move is not supported on this platform".into()))
}

#[cfg(all(test, windows))]
mod native_identity_tests {
    use super::*;
    use std::fs;

    #[test]
    fn identity_survives_rename_and_edit() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.txt");
        let new = dir.path().join("new.txt");
        fs::write(&old, b"old").unwrap();
        let before = observe(&old).unwrap();
        fs::rename(&old, &new).unwrap();
        fs::write(&new, b"changed").unwrap();
        assert_eq!(before, observe(&new).unwrap());
        assert!(observe(&old).is_err());
    }

    #[test]
    fn identity_distinguishes_copy_and_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.txt");
        let copy = dir.path().join("copy.txt");
        let moved = dir.path().join("moved.txt");
        fs::write(&old, b"same").unwrap();
        fs::copy(&old, &copy).unwrap();
        let original = observe(&old).unwrap();
        assert_ne!(original, observe(&copy).unwrap());
        // Keep the original alive to avoid assuming IDs cannot be reused.
        fs::rename(&old, &moved).unwrap();
        fs::rename(&copy, &old).unwrap();
        assert_ne!(original, observe(&old).unwrap());
    }

    #[test]
    fn identity_accepts_directory_and_rejects_missing_path() {
        let dir = tempfile::tempdir().unwrap();
        let id = observe(dir.path()).unwrap();
        assert_eq!(id.volume_serial.len(), 16);
        assert_eq!(id.file_id.len(), 32);
        assert!(observe(&dir.path().join("missing")).is_err());
        assert!(observe(Path::new("relative.txt")).is_err());
    }

    #[test]
    fn identity_matches_hard_links() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.txt");
        let second = dir.path().join("second.txt");
        fs::write(&first, b"same").unwrap();
        fs::hard_link(&first, &second).unwrap();
        assert_eq!(observe(&first).unwrap(), observe(&second).unwrap());
    }
}
