use std::{fs, path::Path};

use serde::{Deserialize, Serialize};

use super::store::{atomic_write_secure, io_error, remote_edit_root, DataError};
use super::validate_entry_name;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteEditMetadata {
    pub remote_path: String,
    pub file_name: String,
    pub sha256: String,
}

pub const REMOTE_EDIT_METADATA_DIR: &str = ".dockbridge-meta";
pub const REMOTE_EDIT_METADATA_FILE: &str = "remote-edit.json";

pub fn write_remote_edit_metadata(
    directory: &Path,
    metadata: &RemoteEditMetadata,
) -> Result<(), DataError> {
    if validate_entry_name(&metadata.file_name).is_err() {
        return Err(DataError::InvalidData(
            "remote edit file name is not a plain entry name".to_string(),
        ));
    }
    let bytes = serde_json::to_vec_pretty(metadata)
        .map_err(|error| DataError::InvalidData(error.to_string()))?;
    let metadata_directory = directory.join(REMOTE_EDIT_METADATA_DIR);
    fs::create_dir_all(&metadata_directory)
        .map_err(|error| io_error(&metadata_directory, error))?;
    atomic_write_secure(&metadata_directory.join(REMOTE_EDIT_METADATA_FILE), &bytes)
}

pub fn read_remote_edit_metadata(directory: &Path) -> Result<RemoteEditMetadata, DataError> {
    let path = directory
        .join(REMOTE_EDIT_METADATA_DIR)
        .join(REMOTE_EDIT_METADATA_FILE);
    let bytes = fs::read(&path).map_err(|error| io_error(&path, error))?;
    serde_json::from_slice(&bytes).map_err(|error| DataError::InvalidData(error.to_string()))
}

pub fn cleanup_remote_edit_leftovers() -> Result<(usize, usize), DataError> {
    cleanup_remote_edit_leftovers_at(&remote_edit_root()?)
}

fn cleanup_remote_edit_leftovers_at(root: &Path) -> Result<(usize, usize), DataError> {
    let mut removed = 0;
    let mut preserved = 0;
    for entry in fs::read_dir(root).map_err(|error| io_error(root, error))? {
        let entry = entry.map_err(|error| io_error(root, error))?;
        let directory = entry.path();
        let metadata =
            fs::symlink_metadata(&directory).map_err(|error| io_error(&directory, error))?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            preserved += 1;
            continue;
        }
        let clean = read_remote_edit_metadata(&directory)
            .ok()
            .filter(|metadata| validate_entry_name(&metadata.file_name).is_ok())
            .is_some_and(|metadata| {
                let file = directory.join(&metadata.file_name);
                crate::platform::sha256_file(&file)
                    .map(|hash| hash == metadata.sha256)
                    .unwrap_or(false)
            });
        if clean {
            fs::remove_dir_all(&directory).map_err(|error| io_error(&directory, error))?;
            removed += 1;
        } else {
            preserved += 1;
        }
    }
    Ok((removed, preserved))
}

#[cfg(test)]
mod tests {
    use super::*;

    use sha2::Digest as _;

    #[test]
    fn remote_edit_cleanup_removes_clean_and_preserves_dirty() {
        let temp = tempfile::tempdir().expect("tempdir");
        let clean = temp.path().join("clean");
        let dirty = temp.path().join("dirty");
        fs::create_dir(&clean).expect("clean dir");
        fs::create_dir(&dirty).expect("dirty dir");
        fs::write(clean.join("file.txt"), b"synced").expect("clean file");
        fs::write(dirty.join("file.txt"), b"changed").expect("dirty file");
        for (directory, hash_content) in [(&clean, &b"synced"[..]), (&dirty, &b"original"[..])] {
            let hash = hex::encode(sha2::Sha256::digest(hash_content));
            write_remote_edit_metadata(
                directory,
                &RemoteEditMetadata {
                    remote_path: "/remote/file.txt".to_string(),
                    file_name: "file.txt".to_string(),
                    sha256: hash,
                },
            )
            .expect("metadata");
        }
        let (removed, preserved) = cleanup_remote_edit_leftovers_at(temp.path()).expect("cleanup");
        assert_eq!((removed, preserved), (1, 1));
        assert!(!clean.exists());
        assert!(dirty.exists());
    }
}
