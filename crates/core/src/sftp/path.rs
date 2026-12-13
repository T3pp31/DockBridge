//! Path normalization and containment helpers shared across the SFTP client and transfer manager.

use std::path::{Component, Path, PathBuf};

use unicode_normalization::UnicodeNormalization;

use crate::error::SftpError;

fn reject_parent_dir_segment(path: &str) -> Result<(), SftpError> {
    if path.contains('\0') || path.split('/').any(|segment| segment == "..") {
        return Err(SftpError::InvalidRemotePath {
            path: path.to_string(),
        });
    }
    Ok(())
}

/// Validates a single SFTP directory entry name from the server.
///
/// Rejects empty names, `.`, `/`, path separators, null bytes, and `..` to block path
/// traversal via malicious directory listings.
pub fn validate_remote_entry_name(name: &str) -> Result<(), SftpError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name == "/"
        || name.contains('/')
        || name.contains('\0')
    {
        return Err(SftpError::InvalidRemotePath {
            path: name.to_string(),
        });
    }
    Ok(())
}

/// Validates a remote directory entry against the listing directory and server path.
///
/// Rejects malicious entry names and mismatches between the server-reported path and the
/// client-rebuilt path. Returns the client-built absolute remote path.
pub fn validated_remote_entry(
    listing_dir: &str,
    name: &str,
    server_path: &str,
) -> Result<String, SftpError> {
    validate_remote_entry_name(name)?;
    let rebuilt = join_remote_path(listing_dir, Path::new(name))?;
    let normalized_server = normalize_remote_path(server_path)?;
    if normalized_server != rebuilt {
        return Err(SftpError::InvalidRemotePath {
            path: server_path.to_string(),
        });
    }
    Ok(rebuilt)
}

fn normalize_local_path(path: &Path) -> Result<PathBuf, SftpError> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(SftpError::InvalidRemotePath {
                    path: path.display().to_string(),
                });
            }
            Component::Normal(name) => normalized.push(name),
        }
    }
    Ok(normalized)
}

/// Conservative destination key for paths whose filesystem may be
/// case-insensitive or Unicode-normalization-insensitive. False positives only
/// serialize a batch; false negatives can order overwrite checks incorrectly.
pub(crate) fn normalization_insensitive_key(value: &str) -> String {
    value.nfc().collect::<String>().to_lowercase()
}

/// Resolves existing symlinks in `path` and returns a conservative comparison
/// key. Unresolvable paths fall back to their lexical representation so batch
/// validation cannot reject a destination that transfer setup would otherwise
/// handle.
pub(crate) async fn local_path_identity_key(path: &Path) -> String {
    let resolved = resolve_local_path_for_root_check(path)
        .await
        .unwrap_or_else(|_| path.to_path_buf());
    normalization_insensitive_key(&resolved.to_string_lossy())
}

fn invalid_local_path(path: &Path) -> SftpError {
    SftpError::InvalidRemotePath {
        path: path.display().to_string(),
    }
}

fn ensure_canonical_path_within_root(
    canonical_root: &Path,
    canonical_path: &Path,
    display_path: &Path,
) -> Result<(), SftpError> {
    if canonical_path == canonical_root {
        return Ok(());
    }

    canonical_path
        .strip_prefix(canonical_root)
        .map_err(|_| invalid_local_path(display_path))?;
    Ok(())
}

/// Ensures `path` resolves under `root` after normalizing `.`, rejecting `..`, and resolving
/// symlinks via canonicalization.
///
/// Async because canonicalization and existence checks can block on disk I/O;
/// blocking the tokio runtime would stall other transfers (issue #321).
pub async fn ensure_local_path_within_root(root: &Path, path: &Path) -> Result<(), SftpError> {
    let normalized_root = normalize_local_path(root)?;
    let normalized_path = normalize_local_path(path)?;

    if normalized_path != normalized_root {
        normalized_path
            .strip_prefix(&normalized_root)
            .map_err(|_| invalid_local_path(path))?;
    }

    let canonical_root = async_canonicalize_local_path(root).await?;
    let resolved_path = resolve_local_path_for_root_check(path).await?;
    ensure_canonical_path_within_root(&canonical_root, &resolved_path, path)
}

async fn async_canonicalize_local_path(path: &Path) -> Result<PathBuf, SftpError> {
    tokio::fs::canonicalize(path)
        .await
        .map_err(|_| invalid_local_path(path))
}

async fn resolve_local_path_for_root_check(path: &Path) -> Result<PathBuf, SftpError> {
    if let Ok(metadata) = tokio::fs::symlink_metadata(path).await {
        if metadata.file_type().is_symlink() {
            // A dangling symlink is not a new file to create. It would write
            // through the link on the next I/O operation, so it must be
            // resolved (or rejected if broken) before the root check.
            return async_canonicalize_local_path(path).await;
        }
    }

    if tokio::fs::try_exists(path).await.unwrap_or(false) {
        return async_canonicalize_local_path(path).await;
    }

    let file_name = path
        .file_name()
        .ok_or_else(|| invalid_local_path(path))?
        .to_os_string();

    let mut parent = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let mut pending_components: Vec<std::ffi::OsString> = Vec::new();

    while !parent.as_os_str().is_empty() {
        // A dangling intermediate symlink is an existing path component.
        // Stop here so canonicalization rejects it instead of treating it as
        // an ordinary missing directory under the root.
        match tokio::fs::symlink_metadata(&parent).await {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(invalid_local_path(path)),
        }
        if let Some(name) = parent.file_name() {
            pending_components.push(name.to_os_string());
        }
        parent = parent
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
    }

    let canonical_parent = if parent.as_os_str().is_empty() {
        async_canonicalize_local_path(Path::new(".")).await?
    } else {
        async_canonicalize_local_path(&parent).await?
    };

    let mut resolved = canonical_parent;
    pending_components.reverse();
    for component in pending_components {
        resolved.push(component);
    }
    resolved.push(file_name);
    Ok(resolved)
}

/// Joins a remote base path with a relative path using POSIX separators.
pub fn join_remote_path(base: &str, relative: &Path) -> Result<String, SftpError> {
    let mut result = normalize_remote_path(base)?;
    for component in relative.components() {
        match component {
            Component::Normal(name) => {
                let segment = name.to_string_lossy();
                if result == "/" {
                    result = format!("/{segment}");
                } else if result.ends_with('/') {
                    result.push_str(&segment);
                } else {
                    result.push('/');
                    result.push_str(&segment);
                }
            }
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(SftpError::InvalidRemotePath {
                    path: relative.display().to_string(),
                });
            }
            Component::RootDir | Component::Prefix(_) => {}
        }
    }
    Ok(result)
}

fn invalid_remote_path(path: &str) -> SftpError {
    SftpError::InvalidRemotePath {
        path: path.to_string(),
    }
}

/// Ensures `path` stays under `root` after normalizing both as absolute POSIX paths.
///
/// Used during remote directory walks so a malicious SFTP server cannot steer collection
/// outside the user-selected subtree via symlink targets or mismatched listing paths.
pub fn ensure_remote_path_within_root(root: &str, path: &str) -> Result<(), SftpError> {
    let normalized_root = normalize_remote_path(root)?;
    let normalized_path = normalize_remote_path(path)?;

    if normalized_path == normalized_root {
        return Ok(());
    }

    if normalized_root == "/" {
        return Ok(());
    }

    let prefix = format!("{normalized_root}/");
    if normalized_path.starts_with(&prefix) {
        Ok(())
    } else {
        Err(invalid_remote_path(path))
    }
}

/// Normalizes a remote path to an absolute POSIX path.
pub fn normalize_remote_path(path: &str) -> Result<String, SftpError> {
    reject_parent_dir_segment(path)?;

    // Fold duplicate slashes repeatedly so "///" also becomes "/".
    let mut value = path.to_string();
    while value.contains("//") {
        value = value.replace("//", "/");
    }
    if value.is_empty() {
        value = "/".to_string();
    }
    if !value.starts_with('/') {
        value = format!("/{value}");
    }
    // A trailing slash changes prefix comparisons such as "/srv/" + "/" and
    // must be removed (issue #661). The root itself is the exception.
    while value.len() > 1 && value.ends_with('/') {
        value.pop();
    }
    Ok(value)
}

/// Returns the parent directory of `remote_path`, or `None` for the root.
///
/// `"/"` and empty paths have no parent. `"/file.txt"` has parent `"/"`.
///
/// Single source of truth shared by the SFTP client and the transfer manager
/// (issue #321: previously duplicated in `sftp/client.rs` and
/// `transfer/manager.rs`).
pub fn parent_remote_path(remote_path: &str) -> Result<Option<String>, SftpError> {
    let normalized = normalize_remote_path(remote_path)?;
    if normalized == "/" {
        return Ok(None);
    }

    let trimmed = normalized.trim_end_matches('/');
    let Some((parent, _)) = trimmed.rsplit_once('/') else {
        return Ok(None);
    };
    Ok(Some(if parent.is_empty() {
        "/".to_string()
    } else {
        parent.to_string()
    }))
}

#[cfg(test)]
mod tests;
