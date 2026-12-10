//! Stable identity of a file on disk, formatted as `"<device>-<index>"`.
//!
//! The log viewer and the historical log search use it to recognise a log
//! file across renames (rotation) and to detect a file that was swapped out
//! between two reads.
//!
//! * Unix: `st_dev` and `st_ino`, read from the metadata the caller already
//!   holds.
//! * Windows: volume serial number and 64-bit file index from
//!   `GetFileInformationByHandle`. `std` exposes neither on stable Rust, and
//!   the creation time is no substitute: NTFS "file tunneling" hands a file
//!   created right after a rename (exactly what log rotation does) the old
//!   file's creation time.
//!
//! Both forms consist of two decimal `u64` parts, so
//! [`crate::log_viewer::valid_file_identity`] accepts either.

use std::fs::{File, Metadata};
use std::io;
use std::path::Path;

/// Identity of an open file. `metadata` must belong to `file`.
#[cfg(unix)]
pub fn of_file(_file: &File, metadata: &Metadata) -> io::Result<String> {
    Ok(of_unix_metadata(metadata))
}

/// Identity of the file at `path`. `metadata` must belong to `path`
/// (e.g. from `fs::symlink_metadata` or `DirEntry::metadata`).
#[cfg(unix)]
pub fn of_path(_path: &Path, metadata: &Metadata) -> io::Result<String> {
    Ok(of_unix_metadata(metadata))
}

#[cfg(unix)]
fn of_unix_metadata(metadata: &Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    format!("{}-{}", metadata.dev(), metadata.ino())
}

/// Identity of an open file. `metadata` must belong to `file`.
#[cfg(windows)]
pub fn of_file(file: &File, _metadata: &Metadata) -> io::Result<String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    // SAFETY: BY_HANDLE_FILE_INFORMATION is plain data; all-zero is valid.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is owned by `file` and stays open for the call;
    // `info` is a valid, writable out-pointer.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Ok(format!("{}-{}", info.dwVolumeSerialNumber, index))
}

/// Identity of the file at `path`. `metadata` must belong to `path`
/// (e.g. from `fs::symlink_metadata` or `DirEntry::metadata`).
#[cfg(windows)]
pub fn of_path(path: &Path, metadata: &Metadata) -> io::Result<String> {
    of_file(&File::open(path)?, metadata)
}

/// File index part of an identity, if this platform can compare it against a
/// directory entry without opening the file (Unix: the inode number).
#[cfg(unix)]
pub fn dir_entry_index(entry: &std::fs::DirEntry) -> Option<u64> {
    use std::os::unix::fs::DirEntryExt;
    Some(entry.ino())
}

/// File index part of an identity, if this platform can compare it against a
/// directory entry without opening the file. Windows cannot.
#[cfg(windows)]
pub fn dir_entry_index(_entry: &std::fs::DirEntry) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn identity_survives_rename_and_differs_for_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("runtime.log");
        let archive = dir.path().join("runtime.log.2026-01-01");

        std::fs::write(&base, "old\n").unwrap();
        let before = of_path(&base, &std::fs::symlink_metadata(&base).unwrap()).unwrap();

        std::fs::rename(&base, &archive).unwrap();
        let mut fresh = File::create(&base).unwrap();
        fresh.write_all(b"new\n").unwrap();

        let archived = of_path(&archive, &std::fs::symlink_metadata(&archive).unwrap()).unwrap();
        let current = of_file(&fresh, &fresh.metadata().unwrap()).unwrap();

        assert_eq!(before, archived, "rename must keep the identity");
        assert_ne!(before, current, "a new file must get a new identity");
        assert!(crate::log_viewer::valid_file_identity(&before));
    }
}
