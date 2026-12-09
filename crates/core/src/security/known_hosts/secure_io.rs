use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;

#[cfg(not(unix))]
use crate::config::ensure_known_hosts_parent;
use crate::error::SecurityError;

const KNOWN_HOSTS_PARTIAL_SUFFIX_BYTES: usize = 16;
const MAX_KNOWN_HOSTS_PARTIAL_CREATE_ATTEMPTS: usize = 5;

/// Maximum byte size accepted when reading a known hosts file (16 MiB).
/// Guards the store/import readers against accidentally pointing at a huge
/// file; owner-only permission checks already limit exposure.
pub(super) const MAX_KNOWN_HOSTS_FILE_BYTES: u64 = 16 * 1024 * 1024;

pub(super) fn random_known_hosts_partial_suffix(path: &Path) -> Result<String, SecurityError> {
    use rand::TryRng;

    let mut bytes = [0_u8; KNOWN_HOSTS_PARTIAL_SUFFIX_BYTES];
    rand::rng()
        .try_fill_bytes(&mut bytes)
        .map_err(|err| SecurityError::KnownHostsWriteFailed {
            path: path.display().to_string(),
            message: format!("failed to generate random partial suffix: {err}"),
        })?;
    Ok(bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>())
}

pub(super) fn known_hosts_partial_file_name(suffix: &str) -> String {
    format!(".dockbridge-{suffix}.partial")
}

/// Permission policy applied when reading a known hosts file on Unix.
pub(super) enum KnownHostsReadPolicy {
    /// DockBridge `known_hosts.json`: owner-only `0600` or `0400`.
    DockBridgeStore,
    /// External OpenSSH `known_hosts`: owner match, no group/other write (`0644` OK).
    OpenSshImport,
}

#[cfg(unix)]
pub(super) fn open_readonly_local_file_sync(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(not(unix))]
pub(super) fn open_readonly_local_file_sync(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().read(true).open(path)
}

pub(super) fn validate_file_owner(metadata: &fs::Metadata) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        // SAFETY: `geteuid` takes no pointers and has no memory-safety prerequisites.
        let effective_uid = unsafe { libc::geteuid() };
        let file_uid = metadata.uid();
        if file_uid != effective_uid {
            return Err(format!(
                "owner uid {file_uid} does not match effective uid {effective_uid}"
            ));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
    }
    Ok(())
}

pub(super) fn open_known_hosts_backup_source(path: &Path) -> Result<Option<File>, SecurityError> {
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

    let file =
        open_readonly_local_file_sync(path).map_err(|err| SecurityError::KnownHostsReadFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        })?;
    let opened_metadata = file
        .metadata()
        .map_err(|err| SecurityError::KnownHostsReadFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        })?;
    validate_file_owner(&opened_metadata).map_err(|message| {
        SecurityError::KnownHostsReadFailed {
            path: path.display().to_string(),
            message,
        }
    })?;
    Ok(Some(file))
}

pub(super) fn read_secure_known_hosts_file(
    path: &Path,
    policy: KnownHostsReadPolicy,
) -> Result<String, SecurityError> {
    #[cfg(unix)]
    {
        read_secure_known_hosts_file_unix(path, policy)
    }
    #[cfg(not(unix))]
    {
        let _ = policy;
        let metadata = fs::metadata(path).map_err(|err| SecurityError::KnownHostsReadFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        })?;
        if metadata.len() > MAX_KNOWN_HOSTS_FILE_BYTES {
            return Err(SecurityError::KnownHostsReadFailed {
                path: path.display().to_string(),
                message: "known hosts file is too large".to_string(),
            });
        }
        fs::read_to_string(path).map_err(|err| SecurityError::KnownHostsReadFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        })
    }
}

#[cfg(unix)]
pub(super) fn read_secure_known_hosts_file_unix(
    path: &Path,
    policy: KnownHostsReadPolicy,
) -> Result<String, SecurityError> {
    use std::io::Read;

    let path_str = path.display().to_string();
    let mut file =
        open_readonly_local_file_sync(path).map_err(|err| SecurityError::KnownHostsReadFailed {
            path: path_str.clone(),
            message: err.to_string(),
        })?;

    validate_known_hosts_fd_metadata(&file, &path_str, policy)?;

    let size = file
        .metadata()
        .map_err(|err| SecurityError::KnownHostsReadFailed {
            path: path_str.clone(),
            message: err.to_string(),
        })?
        .len();
    if size > MAX_KNOWN_HOSTS_FILE_BYTES {
        return Err(SecurityError::KnownHostsReadFailed {
            path: path_str,
            message: format!(
                "known hosts file is too large ({size} bytes, limit {MAX_KNOWN_HOSTS_FILE_BYTES})"
            ),
        });
    }

    let mut contents = String::new();
    file.read_to_string(&mut contents)
        .map_err(|err| SecurityError::KnownHostsReadFailed {
            path: path_str,
            message: err.to_string(),
        })?;

    Ok(contents)
}

#[cfg(unix)]
pub(super) fn validate_known_hosts_fd_metadata(
    file: &std::fs::File,
    path_str: &str,
    policy: KnownHostsReadPolicy,
) -> Result<(), SecurityError> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = file
        .metadata()
        .map_err(|err| SecurityError::KnownHostsReadFailed {
            path: path_str.to_string(),
            message: err.to_string(),
        })?;

    validate_file_owner(&metadata).map_err(|message| SecurityError::KnownHostsReadFailed {
        path: path_str.to_string(),
        message,
    })?;

    let mode = metadata.permissions().mode() & 0o777;
    match policy {
        KnownHostsReadPolicy::DockBridgeStore => {
            if mode != 0o600 && mode != 0o400 {
                return Err(SecurityError::KnownHostsReadFailed {
                    path: path_str.to_string(),
                    message: format!("insecure permissions {mode:04o} (expected 0600 or 0400)"),
                });
            }
        }
        KnownHostsReadPolicy::OpenSshImport => {
            if mode & 0o022 != 0 {
                return Err(SecurityError::KnownHostsReadFailed {
                    path: path_str.to_string(),
                    message: format!(
                        "insecure permissions {mode:04o} (group/other write not permitted)"
                    ),
                });
            }
        }
    }

    Ok(())
}

#[cfg(unix)]
pub(super) fn open_exclusive_local_file_sync(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    let mut options = OpenOptions::new();
    options.create_new(true).write(true).mode(0o600);
    options.custom_flags(libc::O_NOFOLLOW);
    options.open(path)
}

#[cfg(not(unix))]
pub(super) fn open_exclusive_local_file_sync(path: &Path) -> std::io::Result<std::fs::File> {
    OpenOptions::new().create_new(true).write(true).open(path)
}

#[cfg(unix)]
pub(super) fn write_file_mode_0600(path: &Path, data: &[u8]) -> Result<(), SecurityError> {
    use std::os::unix::fs::PermissionsExt;

    let parent = path
        .parent()
        .ok_or_else(|| SecurityError::KnownHostsWriteFailed {
            path: path.display().to_string(),
            message: "known hosts path has no parent directory".to_string(),
        })?;

    let mut temp_path = None;
    let mut file = None;

    for _ in 0..MAX_KNOWN_HOSTS_PARTIAL_CREATE_ATTEMPTS {
        let candidate = parent.join(known_hosts_partial_file_name(
            &random_known_hosts_partial_suffix(path)?,
        ));
        match open_exclusive_local_file_sync(&candidate) {
            Ok(opened) => {
                temp_path = Some(candidate);
                file = Some(opened);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(SecurityError::KnownHostsWriteFailed {
                    path: path.display().to_string(),
                    message: err.to_string(),
                });
            }
        }
    }

    let temp_path = temp_path.ok_or_else(|| SecurityError::KnownHostsWriteFailed {
        path: path.display().to_string(),
        message: format!(
            "failed to create exclusive partial file after {MAX_KNOWN_HOSTS_PARTIAL_CREATE_ATTEMPTS} attempts"
        ),
    })?;
    let mut file = file.ok_or_else(|| SecurityError::KnownHostsWriteFailed {
        path: path.display().to_string(),
        message: "partial file handle missing after exclusive create".to_string(),
    })?;

    if let Err(err) = file.write_all(data) {
        let _ = fs::remove_file(&temp_path);
        return Err(SecurityError::KnownHostsWriteFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        });
    }

    // Complete all fallible file updates before the atomic replacement. A
    // caller must not see Err after the new trust store has been committed.
    if let Err(err) = file.set_permissions(fs::Permissions::from_mode(0o600)) {
        let _ = fs::remove_file(&temp_path);
        return Err(SecurityError::KnownHostsWriteFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        });
    }

    if let Err(err) = file.sync_all() {
        let _ = fs::remove_file(&temp_path);
        return Err(SecurityError::KnownHostsWriteFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        });
    }

    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(SecurityError::KnownHostsWriteFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        });
    }

    if let Some(parent) = path.parent() {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }

    Ok(())
}

#[cfg(not(unix))]
pub(super) fn write_file_mode_0600(path: &Path, data: &[u8]) -> Result<(), SecurityError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    ensure_known_hosts_parent(path)?;
    let mut temp_path = None;
    for attempt in 0..MAX_KNOWN_HOSTS_PARTIAL_CREATE_ATTEMPTS {
        let candidate = parent.join(format!(
            "{}.{}.{}.tmp",
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "known_hosts".to_string()),
            std::process::id(),
            attempt
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                temp_path = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(SecurityError::KnownHostsWriteFailed {
                    path: path.display().to_string(),
                    message: err.to_string(),
                })
            }
        }
    }
    let (temp_path, mut file) = temp_path.ok_or_else(|| SecurityError::KnownHostsWriteFailed {
        path: path.display().to_string(),
        message: format!(
            "failed to create exclusive partial file after {MAX_KNOWN_HOSTS_PARTIAL_CREATE_ATTEMPTS} attempts"
        ),
    })?;

    if let Err(err) = file.write_all(data).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&temp_path);
        return Err(SecurityError::KnownHostsWriteFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        });
    }

    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(SecurityError::KnownHostsWriteFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        });
    }

    Ok(())
}
