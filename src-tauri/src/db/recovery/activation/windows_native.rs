// Ghost AI by Brendigo
//! Native NTFS replacement candidate, exercised on isolated test files.
//! Not wired to live activation until Windows namespace durability and
//! recovery after real power loss have been accepted. ReplaceFileW's
//! nominal WRITE_THROUGH flag is unsupported; do not claim a flush of the
//! parent directory merely from a successful return.

use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::windows::{ffi::OsStrExt, fs::MetadataExt, io::AsRawHandle},
    path::Path,
};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const DRIVE_FIXED: u32 = 3;

#[repr(C)]
#[derive(Default)]
struct FileInformation {
    attributes: u32,
    creation: [u32; 2],
    access: [u32; 2],
    write: [u32; 2],
    volume_serial: u32,
    size_high: u32,
    size_low: u32,
    links: u32,
    index_high: u32,
    index_low: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFileInformationByHandle(handle: *mut std::ffi::c_void, info: *mut FileInformation) -> i32;
    fn GetVolumeInformationByHandleW(
        handle: *mut std::ffi::c_void, volume_name: *mut u16, volume_name_size: u32,
        serial: *mut u32, max_component: *mut u32, flags: *mut u32,
        filesystem: *mut u16, filesystem_size: u32,
    ) -> i32;
    fn GetDriveTypeW(root: *const u16) -> u32;
    fn ReplaceFileW(
        replaced: *const u16, replacement: *const u16, backup: *const u16,
        flags: u32, exclude: *mut std::ffi::c_void, reserved: *mut std::ffi::c_void,
    ) -> i32;
}

fn wide(path: &Path) -> Result<Vec<u16>> {
    let mut value: Vec<u16> = path.as_os_str().encode_wide().collect();
    ensure!(!value.contains(&0), "Embedded NUL in recovery path");
    value.push(0);
    Ok(value)
}

fn fixed_drive(path: &Path) -> Result<()> {
    // Canonical Windows paths must use the extended local drive prefix,
    // not UNC, network shares, volume aliases or device names.
    let encoded = wide(path)?;
    ensure!(
        encoded.len() > 7 && encoded[..4] == [92, 92, 63, 92]
            && ((65..=90).contains(&encoded[4]) || (97..=122).contains(&encoded[4]))
            && encoded[5] == 58 && encoded[6] == 92,
        "Recovery requires a canonical local drive path"
    );
    let root = [encoded[4], 58, 92, 0];
    // SAFETY: root is a valid NUL-terminated drive root, alive for the call.
    ensure!(unsafe { GetDriveTypeW(root.as_ptr()) } == DRIVE_FIXED,
        "Recovery requires a fixed local drive");
    Ok(())
}

fn checked_file(path: &Path) -> Result<(File, FileInformation)> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "Recovery refuses reparse points and nonregular files");
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    let mut info = FileInformation::default();
    // SAFETY: file handle remains live and info is writable C-layout storage.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error()).context("Read Windows file identity");
    }
    ensure!(info.links == 1 && info.attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "Recovery refuses multiple hard links or reparse points");
    let mut filesystem = [0u16; 32];
    let mut serial = 0u32;
    // SAFETY: the live file handle and output buffers are valid; unused
    // optional output pointers are null.
    if unsafe {
        GetVolumeInformationByHandleW(file.as_raw_handle(), std::ptr::null_mut(), 0,
            &mut serial, std::ptr::null_mut(), std::ptr::null_mut(),
            filesystem.as_mut_ptr(), filesystem.len() as u32)
    } == 0 {
        return Err(io::Error::last_os_error()).context("Inspect Windows filesystem");
    }
    let end = filesystem.iter().position(|v| *v == 0).unwrap_or(filesystem.len());
    ensure!(String::from_utf16_lossy(&filesystem[..end]) == "NTFS" && serial == info.volume_serial,
        "Recovery requires NTFS and a consistent volume identity");
    Ok((file, info))
}

fn same_file(a: &FileInformation, b: &FileInformation) -> bool {
    a.volume_serial == b.volume_serial && a.index_high == b.index_high && a.index_low == b.index_low
}

/// Replaces one existing file in its own directory, using ReplaceFileW
/// without ACL/merge-error suppression. An independent encrypted original
/// and anchored journal are prerequisites for any future production caller.
/// The caller owns an exclusive private-root lease. A native failure may
/// leave a partial namespace state; no success or durability is inferred.
pub(super) fn replace_candidate(active: &Path, candidate: &Path) -> Result<()> {
    let original_parent = active.parent().context("Active file has no parent")?;
    let candidate_parent = candidate.parent().context("Candidate has no parent")?;
    let parent = fs::canonicalize(original_parent)?;
    ensure!(parent == fs::canonicalize(candidate_parent)?, "Replacement must be in the same directory");
    fixed_drive(&parent)?;
    let active = parent.join(active.file_name().context("Invalid active filename")?);
    let candidate = parent.join(candidate.file_name().context("Invalid candidate filename")?);
    let (active_file, original) = checked_file(&active)?;
    let (candidate_file, replacement) = checked_file(&candidate)?;
    ensure!(original.volume_serial == replacement.volume_serial && !same_file(&original, &replacement),
        "Replacement must be a distinct file on the same NTFS volume");
    candidate_file.sync_all()?;
    drop(active_file);
    drop(candidate_file);
    let a = wide(&active)?;
    let b = wide(&candidate)?;
    // SAFETY: both UTF-16 paths are NUL-terminated; optional backup and
    // reserved pointers are null. Flags zero preserve normal ACL merge
    // behavior and do not request the unsupported WRITE_THROUGH flag.
    if unsafe { ReplaceFileW(a.as_ptr(), b.as_ptr(), std::ptr::null(), 0,
        std::ptr::null_mut(), std::ptr::null_mut()) } == 0 {
        return Err(io::Error::last_os_error()).context("ReplaceFileW failed; reconciliation required");
    }
    let (installed, identity) = checked_file(&active)?;
    ensure!(same_file(&identity, &replacement), "Installed file identity does not match candidate");
    installed.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_ntfs_replacement_keeps_target_bytes_and_rejects_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("active.db");
        let candidate = dir.path().join("candidate.db");
        fs::write(&active, b"old bytes").unwrap();
        fs::write(&candidate, b"new bytes").unwrap();
        replace_candidate(&active, &candidate).unwrap();
        assert_eq!(fs::read(&active).unwrap(), b"new bytes");
        assert!(!candidate.exists());

        let alias = dir.path().join("alias.db");
        fs::hard_link(&active, &alias).unwrap();
        fs::write(&candidate, b"another candidate").unwrap();
        assert!(replace_candidate(&active, &candidate).is_err());
        assert_eq!(fs::read(&active).unwrap(), b"new bytes");
        assert_eq!(fs::read(&candidate).unwrap(), b"another candidate");
    }

    #[test]
    fn native_ntfs_replacement_rejects_other_directory_without_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let active = dir.path().join("active.db");
        let candidate = other.path().join("candidate.db");
        fs::write(&active, b"original").unwrap();
        fs::write(&candidate, b"candidate").unwrap();
        assert!(replace_candidate(&active, &candidate).is_err());
        assert_eq!(fs::read(active).unwrap(), b"original");
        assert_eq!(fs::read(candidate).unwrap(), b"candidate");
    }
}
