use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

use crate::config::ensure_known_hosts_parent;
use crate::error::SecurityError;

use super::matching::{backup_path_for, entry_key, normalize_entry_case};
use super::secure_io::{
    open_exclusive_local_file_sync, read_secure_known_hosts_file, KnownHostsReadPolicy,
    MAX_KNOWN_HOSTS_FILE_BYTES,
};
use super::{HashedHostEntry, KnownHostEntry, KnownHostMarker, KnownHostsFile};

pub(super) fn marked_entry_key(
    host: &str,
    port: u16,
    marker: Option<KnownHostMarker>,
    fingerprint: &str,
) -> String {
    let canonical = entry_key(host, port);
    match marker {
        Some(KnownHostMarker::Revoked) => format!("{canonical}#revoked:{fingerprint}"),
        Some(KnownHostMarker::CertAuthority) => format!("{canonical}#ca:{fingerprint}"),
        None => canonical,
    }
}

pub(super) fn storage_key(entry: &KnownHostEntry) -> String {
    marked_entry_key(
        &entry.host,
        entry.port,
        entry.marker,
        &entry.fingerprint_sha256,
    )
}

pub(super) fn load_store_contents(
    path: &Path,
) -> Result<(HashMap<String, KnownHostEntry>, Vec<HashedHostEntry>), SecurityError> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok((HashMap::new(), Vec::new()));
        }
        Err(err) => {
            return Err(SecurityError::KnownHostsReadFailed {
                path: path.display().to_string(),
                message: err.to_string(),
            });
        }
        Ok(_) => {}
    }

    let contents = read_secure_known_hosts_file(path, KnownHostsReadPolicy::DockBridgeStore)?;
    let file: KnownHostsFile =
        serde_json::from_str(&contents).map_err(|err| SecurityError::KnownHostsReadFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        })?;
    let entries = file
        .entries
        .into_iter()
        .map(normalize_entry_case)
        .map(|entry| (storage_key(&entry), entry))
        .collect();
    Ok((entries, file.hashed_entries))
}

pub(super) fn store_lock_path(path: &Path) -> PathBuf {
    let mut lock_path = path.as_os_str().to_os_string();
    lock_path.push(".lock");
    PathBuf::from(lock_path)
}

/// Acquires an exclusive advisory lock on a stable sidecar file. The JSON
/// store itself is atomically replaced on save, so locking that inode would not
/// coordinate later writers.
pub(super) fn acquire_store_lock(path: &Path) -> Result<File, SecurityError> {
    ensure_known_hosts_parent(path)?;
    let lock_path = store_lock_path(path);
    let path_string = lock_path.display().to_string();
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }

    let file = options
        .open(&lock_path)
        .map_err(|err| SecurityError::KnownHostsWriteFailed {
            path: path_string.clone(),
            message: format!("failed to open known hosts lock file: {err}"),
        })?;

    let metadata = file
        .metadata()
        .map_err(|err| SecurityError::KnownHostsWriteFailed {
            path: path_string.clone(),
            message: format!("failed to inspect known hosts lock file: {err}"),
        })?;
    if !metadata.is_file() {
        return Err(SecurityError::KnownHostsWriteFailed {
            path: path_string,
            message: "known hosts lock path is not a regular file".to_string(),
        });
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let effective_uid = unsafe { libc::geteuid() };
        if metadata.uid() != effective_uid {
            return Err(SecurityError::KnownHostsWriteFailed {
                path: path_string.clone(),
                message: format!(
                    "lock owner uid {} does not match effective uid {effective_uid}",
                    metadata.uid()
                ),
            });
        }
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| SecurityError::KnownHostsWriteFailed {
                path: path_string.clone(),
                message: format!("failed to secure known hosts lock file: {err}"),
            })?;
    }

    file.lock()
        .map_err(|err| SecurityError::KnownHostsWriteFailed {
            path: path_string,
            message: format!("failed to lock known hosts store: {err}"),
        })?;
    Ok(file)
}

pub(super) fn backup_store_if_present(path: &Path) -> Result<Option<PathBuf>, SecurityError> {
    let metadata = match fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(SecurityError::KnownHostsReadFailed {
                path: path.display().to_string(),
                message: err.to_string(),
            });
        }
        Ok(metadata) => metadata,
    };
    if !metadata.is_file() {
        return Err(SecurityError::KnownHostsReadFailed {
            path: path.display().to_string(),
            message: "known hosts store is not a regular file".to_string(),
        });
    }
    if metadata.len() > MAX_KNOWN_HOSTS_FILE_BYTES {
        return Err(SecurityError::KnownHostsReadFailed {
            path: path.display().to_string(),
            message: "known hosts file is too large to back up".to_string(),
        });
    }

    let mut source_options = OpenOptions::new();
    source_options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        source_options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut source =
        source_options
            .open(path)
            .map_err(|err| SecurityError::KnownHostsReadFailed {
                path: path.display().to_string(),
                message: err.to_string(),
            })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        let source_metadata =
            source
                .metadata()
                .map_err(|err| SecurityError::KnownHostsReadFailed {
                    path: path.display().to_string(),
                    message: err.to_string(),
                })?;
        let effective_uid = unsafe { libc::geteuid() };
        if source_metadata.uid() != effective_uid {
            return Err(SecurityError::KnownHostsReadFailed {
                path: path.display().to_string(),
                message: format!(
                    "owner uid {} does not match effective uid {effective_uid}",
                    source_metadata.uid()
                ),
            });
        }
    }

    let mut suffix = 0_u64;
    let (backup_path, mut backup_file) = loop {
        let candidate = backup_path_for(path, suffix);
        match open_exclusive_local_file_sync(&candidate) {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                suffix =
                    suffix
                        .checked_add(1)
                        .ok_or_else(|| SecurityError::KnownHostsWriteFailed {
                            path: path.display().to_string(),
                            message: "exhausted known hosts backup suffixes".to_string(),
                        })?;
            }
            Err(err) => {
                return Err(SecurityError::KnownHostsWriteFailed {
                    path: candidate.display().to_string(),
                    message: err.to_string(),
                });
            }
        }
    };

    if let Err(err) =
        std::io::copy(&mut source, &mut backup_file).and_then(|_| backup_file.sync_all())
    {
        let _ = fs::remove_file(&backup_path);
        return Err(SecurityError::KnownHostsWriteFailed {
            path: backup_path.display().to_string(),
            message: err.to_string(),
        });
    }

    Ok(Some(backup_path))
}

#[cfg(unix)]
pub(super) fn repair_store_permissions(path: &Path) -> Result<(), SecurityError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    let path_string = path.display().to_string();
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| SecurityError::KnownHostsWriteFailed {
            path: path_string.clone(),
            message: format!("failed to open known hosts store for permission repair: {err}"),
        })?;
    let metadata = file
        .metadata()
        .map_err(|err| SecurityError::KnownHostsWriteFailed {
            path: path_string.clone(),
            message: err.to_string(),
        })?;
    if !metadata.is_file() {
        return Err(SecurityError::KnownHostsWriteFailed {
            path: path_string,
            message: "known hosts store is not a regular file".to_string(),
        });
    }
    let effective_uid = unsafe { libc::geteuid() };
    if metadata.uid() != effective_uid {
        return Err(SecurityError::KnownHostsWriteFailed {
            path: path_string.clone(),
            message: format!(
                "owner uid {} does not match effective uid {effective_uid}",
                metadata.uid()
            ),
        });
    }
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|err| SecurityError::KnownHostsWriteFailed {
            path: path_string,
            message: format!("failed to repair known hosts permissions: {err}"),
        })
}

#[cfg(not(unix))]
pub(super) fn repair_store_permissions(path: &Path) -> Result<(), SecurityError> {
    let metadata =
        fs::symlink_metadata(path).map_err(|err| SecurityError::KnownHostsWriteFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        })?;
    if metadata.is_file() {
        Ok(())
    } else {
        Err(SecurityError::KnownHostsWriteFailed {
            path: path.display().to_string(),
            message: "known hosts store is not a regular file".to_string(),
        })
    }
}
