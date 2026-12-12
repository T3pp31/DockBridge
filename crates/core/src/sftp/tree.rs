use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::config::DirectoryWalkLimits;
use crate::error::SftpError;

use super::client::SftpClient;
use super::path::{ensure_remote_path_within_root, normalize_remote_path, validated_remote_entry};

/// A local file discovered during directory traversal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalFileEntry {
    pub local_path: PathBuf,
    pub relative_path: PathBuf,
}

/// A remote file discovered during directory traversal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFileEntry {
    pub remote_path: String,
    pub relative_path: PathBuf,
}

/// An entry that could not be examined during a walk but did not abort it.
///
/// Used so a single unreadable subdirectory (permissions, vanished file)
/// does not prevent the whole folder transfer (issue #316).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedEntry {
    /// Path that could not be examined (local or remote).
    pub path: PathBuf,
    /// Human-readable reason, e.g. "permission denied" or "read error".
    pub reason: String,
}

/// Result of a local directory walk: discovered files plus entries that were
/// skipped (not transferred) without aborting the walk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WalkResult {
    /// Collectable files discovered during the walk.
    pub files: Vec<LocalFileEntry>,
    /// Directories discovered during the walk, excluding the root and ordered parent-first.
    pub directories: Vec<PathBuf>,
    /// Entries that could not be examined; the reason is surfaced to the UI.
    pub skipped: Vec<SkippedEntry>,
}

/// Result of a remote directory walk: discovered files plus skipped entries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteWalkResult {
    /// Collectable files discovered during the walk.
    pub files: Vec<RemoteFileEntry>,
    /// Directories discovered during the walk, excluding the root and ordered parent-first.
    pub directories: Vec<PathBuf>,
    /// Remote paths that could not be listed (unreadable subdirectory, etc.).
    pub skipped: Vec<SkippedEntry>,
}

/// Options for [`walk_local_directory_with_options`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WalkLocalDirectoryOptions {
    /// When `true`, symlinks are followed during traversal. Defaults to `false` for security.
    pub follow_symlinks: bool,
    /// Resource limits applied while collecting file entries.
    pub limits: DirectoryWalkLimits,
}

struct DirectoryWalkAccumulator {
    limits: DirectoryWalkLimits,
    file_count: u64,
    total_bytes: u64,
}

impl DirectoryWalkAccumulator {
    fn new(limits: DirectoryWalkLimits) -> Self {
        Self {
            limits,
            file_count: 0,
            total_bytes: 0,
        }
    }

    fn check_depth(&self, depth: u32, path: &str) -> Result<(), SftpError> {
        if depth > self.limits.max_depth {
            return Err(SftpError::DirectoryWalkLimitExceeded {
                limit: "max_depth".to_string(),
                value: u64::from(depth),
                path: path.to_string(),
            });
        }
        Ok(())
    }

    fn record_file(&mut self, size: u64, path: &str) -> Result<(), SftpError> {
        self.file_count += 1;
        if self.file_count > self.limits.max_files {
            return Err(SftpError::DirectoryWalkLimitExceeded {
                limit: "max_files".to_string(),
                value: self.file_count,
                path: path.to_string(),
            });
        }

        self.total_bytes = self.total_bytes.saturating_add(size);
        if self.total_bytes > self.limits.max_total_bytes {
            return Err(SftpError::DirectoryWalkLimitExceeded {
                limit: "max_total_bytes".to_string(),
                value: self.total_bytes,
                path: path.to_string(),
            });
        }

        Ok(())
    }
}

/// Recursively walks a local directory and returns all files with relative paths.
///
/// Symlinks are not followed by default to avoid uploading unintended files outside the
/// selected directory tree.
pub async fn walk_local_directory(root: &Path) -> Result<WalkResult, SftpError> {
    walk_local_directory_with_options(root, WalkLocalDirectoryOptions::default()).await
}

/// Recursively walks a local directory with configurable symlink handling.
///
/// Root-level failures (the selected path cannot be stat'd) remain hard
/// errors. Per-entry failures (an unreadable subdirectory, a vanished file)
/// are collected in [`WalkResult::skipped`] so the rest of the tree still
/// transfers (issue #316).
pub async fn walk_local_directory_with_options(
    root: &Path,
    options: WalkLocalDirectoryOptions,
) -> Result<WalkResult, SftpError> {
    let metadata = tokio::fs::metadata(root)
        .await
        .map_err(|err| SftpError::WalkFailed {
            path: root.display().to_string(),
            message: err.to_string(),
        })?;

    if metadata.is_file() {
        let file_name = root
            .file_name()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("file"));
        let mut accumulator = DirectoryWalkAccumulator::new(options.limits);
        accumulator.record_file(metadata.len(), &root.display().to_string())?;
        return Ok(WalkResult {
            files: vec![LocalFileEntry {
                local_path: root.to_path_buf(),
                relative_path: file_name,
            }],
            directories: Vec::new(),
            skipped: Vec::new(),
        });
    }

    if !metadata.is_dir() {
        return Err(SftpError::WalkFailed {
            path: root.display().to_string(),
            message: "path is neither a file nor a directory".to_string(),
        });
    }

    let mut entries = Vec::new();
    let mut directories = Vec::new();
    let mut skipped = Vec::new();
    let mut pending = vec![(root.to_path_buf(), PathBuf::new(), 0_u32)];
    let mut visited = HashSet::<PathBuf>::new();
    let mut accumulator = DirectoryWalkAccumulator::new(options.limits);

    while let Some((current, relative, depth)) = pending.pop() {
        accumulator.check_depth(depth, &current.display().to_string())?;
        let canonical = match tokio::fs::canonicalize(&current).await {
            Ok(canonical) => canonical,
            Err(err) => {
                if current == root {
                    return Err(SftpError::WalkFailed {
                        path: current.display().to_string(),
                        message: err.to_string(),
                    });
                }
                skipped.push(SkippedEntry {
                    path: current.clone(),
                    reason: err.to_string(),
                });
                continue;
            }
        };
        if !visited.insert(canonical) {
            continue;
        }

        let mut read_dir = match tokio::fs::read_dir(&current).await {
            Ok(read_dir) => read_dir,
            Err(err) => {
                if current == root {
                    return Err(SftpError::WalkFailed {
                        path: current.display().to_string(),
                        message: err.to_string(),
                    });
                }
                skipped.push(SkippedEntry {
                    path: current.clone(),
                    reason: err.to_string(),
                });
                continue;
            }
        };
        if !relative.as_os_str().is_empty() {
            directories.push(relative.clone());
        }

        loop {
            let entry = match read_dir.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(err) => {
                    // A read error mid-listing: skip the rest of this dir but
                    // keep walking siblings.
                    skipped.push(SkippedEntry {
                        path: current.clone(),
                        reason: err.to_string(),
                    });
                    break;
                }
            };

            let path = entry.path();
            let file_type = match entry.file_type().await {
                Ok(file_type) => file_type,
                Err(err) => {
                    skipped.push(SkippedEntry {
                        path: path.clone(),
                        reason: err.to_string(),
                    });
                    continue;
                }
            };

            if file_type.is_symlink() {
                if !options.follow_symlinks {
                    continue;
                }

                let target_metadata = match tokio::fs::metadata(&path).await {
                    Ok(metadata) => metadata,
                    Err(err) => {
                        skipped.push(SkippedEntry {
                            path: path.clone(),
                            reason: err.to_string(),
                        });
                        continue;
                    }
                };

                if target_metadata.is_dir() {
                    let child_depth = depth.saturating_add(1);
                    accumulator.check_depth(child_depth, &path.display().to_string())?;
                    let child_relative = relative.join(path.file_name().unwrap_or_default());
                    pending.push((path, child_relative, child_depth));
                } else if target_metadata.is_file() {
                    match path.strip_prefix(root).map(PathBuf::from) {
                        Ok(relative_path) => {
                            accumulator
                                .record_file(target_metadata.len(), &path.display().to_string())?;
                            entries.push(LocalFileEntry {
                                local_path: path,
                                relative_path,
                            });
                        }
                        Err(err) => {
                            skipped.push(SkippedEntry {
                                path: path.clone(),
                                reason: err.to_string(),
                            });
                        }
                    }
                }
                continue;
            }

            if file_type.is_dir() {
                let child_depth = depth.saturating_add(1);
                accumulator.check_depth(child_depth, &path.display().to_string())?;
                let child_relative = relative.join(path.file_name().unwrap_or_default());
                pending.push((path, child_relative, child_depth));
            } else if file_type.is_file() {
                let file_metadata = match tokio::fs::metadata(&path).await {
                    Ok(metadata) => metadata,
                    Err(err) => {
                        skipped.push(SkippedEntry {
                            path: path.clone(),
                            reason: err.to_string(),
                        });
                        continue;
                    }
                };
                match path.strip_prefix(root).map(PathBuf::from) {
                    Ok(relative_path) => {
                        accumulator
                            .record_file(file_metadata.len(), &path.display().to_string())?;
                        entries.push(LocalFileEntry {
                            local_path: path,
                            relative_path,
                        });
                    }
                    Err(err) => {
                        skipped.push(SkippedEntry {
                            path: path.clone(),
                            reason: err.to_string(),
                        });
                    }
                }
            }
        }
    }

    directories.sort_by(|left, right| {
        left.components()
            .count()
            .cmp(&right.components().count())
            .then_with(|| left.cmp(right))
    });
    Ok(WalkResult {
        files: entries,
        directories,
        skipped,
    })
}

/// All directories under `root`, as relative paths, ordered parent-first
/// (e.g. `a`, `a/b`, `a/b/c`). Used to mirror empty directories exactly once
/// per batch instead of issuing `create_directory_all` per file (issue #312).
/// Directories that cannot be canonicalized or opened are omitted, as are
/// revisits of the same canonical path.
pub async fn local_directories(
    root: &Path,
    options: WalkLocalDirectoryOptions,
) -> Result<Vec<PathBuf>, SftpError> {
    walk_local_directories(root, options).await
}

/// Recursively walks a local directory and returns relative directory paths
/// (excluding `root` itself) ordered parent-first. Symlink handling mirrors
/// [`walk_local_directory_with_options`].
pub(crate) async fn walk_local_directories(
    root: &Path,
    options: WalkLocalDirectoryOptions,
) -> Result<Vec<PathBuf>, SftpError> {
    if is_local_directory(root).await? {
        let mut directories = Vec::new();
        let mut pending = vec![(root.to_path_buf(), PathBuf::new(), 0_u32)];
        let mut visited = HashSet::<PathBuf>::new();
        let accumulator = DirectoryWalkAccumulator::new(options.limits);

        while let Some((current, relative, depth)) = pending.pop() {
            accumulator.check_depth(depth, &current.display().to_string())?;
            let canonical = match tokio::fs::canonicalize(&current).await {
                Ok(canonical) => canonical,
                Err(_) => continue,
            };
            if !visited.insert(canonical) {
                continue;
            }

            let Ok(mut read_dir) = tokio::fs::read_dir(&current).await else {
                continue;
            };

            // Only mirror directories that can be examined, once per canonical path.
            if !relative.as_os_str().is_empty() {
                directories.push(relative.clone());
            }

            loop {
                let Ok(Some(entry)) = read_dir.next_entry().await else {
                    break;
                };
                let path = entry.path();
                let file_type = match entry.file_type().await {
                    Ok(file_type) => file_type,
                    Err(_) => continue,
                };

                if file_type.is_dir() {
                    let child_relative = relative.join(path.file_name().unwrap_or_default());
                    let child_depth = depth.saturating_add(1);
                    accumulator.check_depth(child_depth, &path.display().to_string())?;
                    pending.push((path, child_relative, child_depth));
                } else if file_type.is_symlink() && options.follow_symlinks {
                    if let Ok(metadata) = tokio::fs::metadata(&path).await {
                        if metadata.is_dir() {
                            let child_relative =
                                relative.join(path.file_name().unwrap_or_default());
                            let child_depth = depth.saturating_add(1);
                            accumulator.check_depth(child_depth, &path.display().to_string())?;
                            pending.push((path, child_relative, child_depth));
                        }
                    }
                }
            }
        }

        // Sort parent-first (shorter paths first, lexicographic for ties).
        directories.sort_by(|left, right| {
            left.components()
                .count()
                .cmp(&right.components().count())
                .then_with(|| left.cmp(right))
        });
        Ok(directories)
    } else {
        Ok(Vec::new())
    }
}

/// Recursively walks a remote directory and returns all files with relative paths.
///
/// Symlinks are not followed, matching [`walk_local_directory`] and OpenSSH `ls -l` behaviour:
/// only non-link directory entries are descended and only regular files are collected.
pub async fn walk_remote_directory<'a>(
    client: &SftpClient<'a>,
    root: &str,
) -> Result<RemoteWalkResult, SftpError> {
    walk_remote_directory_with_limits(client, root, DirectoryWalkLimits::default()).await
}

/// All remote directories under `root`, as relative paths, ordered
/// parent-first. Used to mirror directory structure exactly once per batch
/// instead of issuing `create_directory_all` per file (issue #312).
pub async fn remote_directories<'a>(
    client: &SftpClient<'a>,
    root: &str,
    limits: DirectoryWalkLimits,
) -> Result<Vec<PathBuf>, SftpError> {
    let normalized_root = normalize_remote_path(root)?;
    let mut directories = Vec::new();
    let mut pending = vec![(normalized_root.clone(), PathBuf::new(), 0_u32)];
    let mut visited = HashSet::new();
    visited.insert(normalized_root.clone());
    let accumulator = DirectoryWalkAccumulator::new(limits);

    while let Some((current_remote, relative_prefix, depth)) = pending.pop() {
        accumulator.check_depth(depth, &current_remote)?;
        let Ok(entries) = client.list_directory(&current_remote).await else {
            continue;
        };
        for entry in entries {
            if !entry.is_directory || entry.is_symlink {
                // Symlinks are not followed, matching
                // walk_remote_directory_with_limits (issue #796).
                continue;
            }
            let Ok(child_remote) =
                validated_remote_entry(&current_remote, &entry.name, &entry.path)
            else {
                continue;
            };
            if ensure_remote_path_within_root(&normalized_root, &child_remote).is_err() {
                continue;
            }
            let relative_path = if relative_prefix.as_os_str().is_empty() {
                PathBuf::from(&entry.name)
            } else {
                relative_prefix.join(&entry.name)
            };
            let child_depth = depth.saturating_add(1);
            accumulator.check_depth(child_depth, &child_remote)?;
            if visited.insert(child_remote.clone()) {
                directories.push(relative_path.clone());
                pending.push((child_remote, relative_path, child_depth));
            }
        }
    }

    // Parent-first ordering (parents have fewer components).
    directories.sort_by(|left, right| {
        left.components()
            .count()
            .cmp(&right.components().count())
            .then_with(|| left.cmp(right))
    });
    Ok(directories)
}

/// Recursively walks a remote directory with configurable resource limits.
///
/// The selected root must be listable (its failure is a hard error). An
/// unreadable *subdirectory* or a mismatched listing entry is recorded in
/// [`RemoteWalkResult::skipped`] so the rest of the tree still transfers
/// (issue #316).
pub async fn walk_remote_directory_with_limits<'a>(
    client: &SftpClient<'a>,
    root: &str,
    limits: DirectoryWalkLimits,
) -> Result<RemoteWalkResult, SftpError> {
    let normalized_root = normalize_remote_path(root)?;
    let mut files = Vec::new();
    let mut directories = Vec::new();
    let mut skipped = Vec::new();
    let mut pending = vec![(normalized_root.clone(), PathBuf::new(), 0_u32)];
    let mut visited = HashSet::new();
    visited.insert(normalized_root.clone());
    let mut accumulator = DirectoryWalkAccumulator::new(limits);

    while let Some((current_remote, relative_prefix, depth)) = pending.pop() {
        accumulator.check_depth(depth, &current_remote)?;
        let entries = match client.list_directory(&current_remote).await {
            Ok(entries) => entries,
            Err(err) => {
                if current_remote == normalized_root {
                    return Err(err);
                }
                skipped.push(SkippedEntry {
                    path: PathBuf::from(current_remote),
                    reason: err.to_string(),
                });
                continue;
            }
        };
        for entry in entries {
            let child_remote =
                match validated_remote_entry(&current_remote, &entry.name, &entry.path) {
                    Ok(path) => path,
                    Err(err) => {
                        skipped.push(SkippedEntry {
                            path: PathBuf::from(entry.path),
                            reason: err.to_string(),
                        });
                        continue;
                    }
                };
            if let Err(err) = ensure_remote_path_within_root(&normalized_root, &child_remote) {
                skipped.push(SkippedEntry {
                    path: PathBuf::from(child_remote),
                    reason: err.to_string(),
                });
                continue;
            }

            if entry.is_symlink {
                continue;
            }

            let relative_path = if relative_prefix.as_os_str().is_empty() {
                PathBuf::from(&entry.name)
            } else {
                relative_prefix.join(&entry.name)
            };

            if entry.is_directory {
                let child_depth = depth.saturating_add(1);
                accumulator.check_depth(child_depth, &child_remote)?;
                if visited.insert(child_remote.clone()) {
                    directories.push(relative_path.clone());
                    pending.push((child_remote, relative_path, child_depth));
                }
            } else if visited.insert(child_remote.clone()) {
                accumulator.record_file(entry.size, &child_remote)?;
                files.push(RemoteFileEntry {
                    remote_path: child_remote,
                    relative_path,
                });
            }
        }
    }

    directories.sort_by(|left, right| {
        left.components()
            .count()
            .cmp(&right.components().count())
            .then_with(|| left.cmp(right))
    });
    Ok(RemoteWalkResult {
        files,
        directories,
        skipped,
    })
}

/// Returns `true` when `path` is a local directory.
pub async fn is_local_directory(path: &Path) -> Result<bool, SftpError> {
    let metadata = tokio::fs::metadata(path)
        .await
        .map_err(|err| SftpError::StatFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        })?;
    Ok(metadata.is_dir())
}

/// Returns the base name of a local path.
pub fn local_entry_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string())
}

#[cfg(test)]
mod tests;
