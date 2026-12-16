use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

use crate::config::ensure_known_hosts_parent;
use crate::error::SecurityError;

use super::matching::{entry_key, normalize_entry_case};
use super::secure_io::{
    open_exclusive_local_file_sync, open_known_hosts_backup_source, open_readonly_local_file_sync,
    read_secure_known_hosts_file, validate_file_owner, KnownHostsReadPolicy,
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

fn append_pattern_key_component(output: &mut String, positive: bool, pattern: &str) {
    output.push(if positive { '+' } else { '-' });
    output.push_str(&pattern.len().to_string());
    output.push(':');
    output.push_str(pattern);
    output.push(';');
}

fn canonical_pattern_scope(patterns: &[String]) -> String {
    let mut positive = Vec::new();
    let mut negative = Vec::new();
    for raw in patterns {
        if let Some(pattern) = raw.strip_prefix('!') {
            negative.push(pattern);
        } else {
            positive.push(raw.as_str());
        }
    }
    positive.sort_unstable();
    positive.dedup();
    negative.sort_unstable();
    negative.dedup();

    let mut scope = String::new();
    for pattern in positive {
        append_pattern_key_component(&mut scope, true, pattern);
    }
    for pattern in negative {
        append_pattern_key_component(&mut scope, false, pattern);
    }
    scope
}

pub(super) fn storage_key(entry: &KnownHostEntry) -> String {
    let mut key = marked_entry_key(
        &entry.host,
        entry.port,
        entry.marker,
        &entry.fingerprint_sha256,
    );
    if entry.marker.is_some() {
        if let Some(patterns) = &entry.openssh_host_patterns {
            key.push_str("#scope:");
            key.push_str(&canonical_pattern_scope(patterns));
        }
    }
    key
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
        use std::os::unix::fs::PermissionsExt;

        validate_file_owner(&metadata).map_err(|message| SecurityError::KnownHostsWriteFailed {
            path: path_string.clone(),
            message: format!("lock {message}"),
        })?;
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

/// Returns the sibling backup path for a known hosts store file
/// (`<file>.bak`, then `<file>.bak.1`, ...), used by `reset(backup: true)`.
pub(super) fn backup_path_for(path: &Path, suffix: u64) -> PathBuf {
    let mut os = path.as_os_str().to_owned();
    os.push(".bak");
    if suffix > 0 {
        os.push(format!(".{suffix}"));
    }
    PathBuf::from(os)
}

pub(super) fn backup_store_if_present(path: &Path) -> Result<Option<PathBuf>, SecurityError> {
    let Some(mut source) = open_known_hosts_backup_source(path)? else {
        return Ok(None);
    };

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
    use std::os::unix::fs::PermissionsExt;

    let path_string = path.display().to_string();
    let file = open_readonly_local_file_sync(path).map_err(|err| {
        SecurityError::KnownHostsWriteFailed {
            path: path_string.clone(),
            message: format!("failed to open known hosts store for permission repair: {err}"),
        }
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
    validate_file_owner(&metadata).map_err(|message| SecurityError::KnownHostsWriteFailed {
        path: path_string.clone(),
        message,
    })?;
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
