use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use crate::config::DirectoryWalkLimits;
use crate::error::SftpError;

use super::client::SftpClient;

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
    /// Entries that could not be examined; the reason is surfaced to the UI.
    pub skipped: Vec<SkippedEntry>,
}

/// Result of a remote directory walk: discovered files plus skipped entries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteWalkResult {
    /// Collectable files discovered during the walk.
    pub files: Vec<RemoteFileEntry>,
    /// Remote paths that could not be listed (unreadable subdirectory, etc.).
    pub skipped: Vec<SkippedEntry>,
}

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
    let mut skipped = Vec::new();
    let mut pending = vec![(root.to_path_buf(), 0_u32)];
    let mut visited = HashSet::<PathBuf>::new();
    let mut accumulator = DirectoryWalkAccumulator::new(options.limits);

    while let Some((current, depth)) = pending.pop() {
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
                    pending.push((path, child_depth));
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
                pending.push((path, child_depth));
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

    Ok(WalkResult {
        files: entries,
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

    Ok(RemoteWalkResult { files, skipped })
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
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn validate_remote_entry_name_rejects_traversal_and_separators() {
        // Given: malicious or malformed SFTP entry names
        // When: validate_remote_entry_name is called
        // Then: InvalidRemotePath is returned
        for name in ["", ".", "..", "/", "foo/bar", "a\u{0}b"] {
            let err = validate_remote_entry_name(name).unwrap_err();
            assert!(
                matches!(err, SftpError::InvalidRemotePath { .. }),
                "expected InvalidRemotePath for {name:?}"
            );
        }
    }

    #[test]
    fn validate_remote_entry_name_accepts_normal_names() {
        // Given: normal file names, including names that contain ".." as a
        // substring (only the exact "." / ".." entries are rejected)
        // When: validate_remote_entry_name is called
        // Then: validation succeeds
        assert!(validate_remote_entry_name("file.txt").is_ok());
        assert!(validate_remote_entry_name(".hidden").is_ok());
        assert!(validate_remote_entry_name("a..b").is_ok());
        assert!(validate_remote_entry_name("v1..v2.diff").is_ok());
        assert!(validate_remote_entry_name("report..final.txt").is_ok());
        assert!(validate_remote_entry_name("..hidden").is_ok());
    }

    #[tokio::test]
    async fn ensure_local_path_within_root_rejects_escape() {
        // Given: a download root and a path that escapes it
        // When: ensure_local_path_within_root is called
        // Then: InvalidRemotePath is returned
        let dir = tempdir().unwrap();
        let root = dir.path().join("download");
        fs::create_dir(&root).unwrap();
        let escaped = root.join("../secret.txt");
        let err = ensure_local_path_within_root(&root, &escaped)
            .await
            .unwrap_err();
        assert!(matches!(err, SftpError::InvalidRemotePath { .. }));
    }

    #[tokio::test]
    async fn ensure_local_path_within_root_accepts_nested_paths() {
        // Given: a nested path under the root
        // When: ensure_local_path_within_root is called
        // Then: validation succeeds
        let dir = tempdir().unwrap();
        let root = dir.path().join("download");
        fs::create_dir_all(root.join("nested")).unwrap();
        let nested = root.join("nested/file.txt");
        assert!(ensure_local_path_within_root(&root, &nested).await.is_ok());
    }

    #[tokio::test]
    async fn ensure_local_path_within_root_accepts_nonexistent_nested_paths() {
        // Given: a download destination that does not exist yet
        // When: ensure_local_path_within_root is called
        // Then: validation succeeds when the logical path stays under the root
        let dir = tempdir().unwrap();
        let root = dir.path().join("download");
        fs::create_dir(&root).unwrap();
        let nested = root.join("nested/new/file.txt");
        assert!(ensure_local_path_within_root(&root, &nested).await.is_ok());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ensure_local_path_within_root_rejects_symlink_escape() {
        // Given: a symlink under the root that points outside it
        // When: ensure_local_path_within_root is called
        // Then: InvalidRemotePath is returned
        let dir = tempdir().unwrap();
        let root = dir.path().join("download");
        fs::create_dir(&root).unwrap();
        let outside = tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), b"secret").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret.txt"), root.join("escape.txt"))
            .unwrap();

        let escaped = root.join("escape.txt");
        let err = ensure_local_path_within_root(&root, &escaped)
            .await
            .unwrap_err();
        assert!(matches!(err, SftpError::InvalidRemotePath { .. }));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ensure_local_path_within_root_rejects_symlink_directory_escape() {
        // Given: a directory symlink under the root that points outside it
        // When: ensure_local_path_within_root is called for a nested file path
        // Then: InvalidRemotePath is returned
        let dir = tempdir().unwrap();
        let root = dir.path().join("download");
        fs::create_dir(&root).unwrap();
        let outside = tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), b"secret").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("link_dir")).unwrap();

        let escaped = root.join("link_dir/secret.txt");
        let err = ensure_local_path_within_root(&root, &escaped)
            .await
            .unwrap_err();
        assert!(matches!(err, SftpError::InvalidRemotePath { .. }));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ensure_local_path_within_root_rejects_dangling_symlink_escape() {
        // Given: a symlink under root whose target does not yet exist
        let dir = tempdir().unwrap();
        let root = dir.path().join("download");
        fs::create_dir(&root).unwrap();
        let outside = tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path().join("later.txt"), root.join("dangling.txt"))
            .unwrap();

        // When: the path is checked for the local root
        // Then: it is rejected instead of being treated as a new root-local path
        let escaped = root.join("dangling.txt");
        let err = ensure_local_path_within_root(&root, &escaped)
            .await
            .unwrap_err();
        assert!(matches!(err, SftpError::InvalidRemotePath { .. }));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ensure_local_path_within_root_rejects_dangling_intermediate_symlink() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("download");
        fs::create_dir(&root).unwrap();
        let outside = tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path().join("missing"), root.join("link")).unwrap();

        let error = ensure_local_path_within_root(&root, &root.join("link/new/leaf.txt"))
            .await
            .unwrap_err();

        assert!(matches!(error, SftpError::InvalidRemotePath { .. }));
        assert!(!outside.path().join("missing").exists());
    }

    #[test]
    fn validated_remote_entry_accepts_matching_paths() {
        // Given: a valid entry name and matching server path
        // When: validated_remote_entry is called
        // Then: the client-built path is returned
        assert_eq!(
            validated_remote_entry("/remote/dir", "file.txt", "/remote/dir/file.txt").unwrap(),
            "/remote/dir/file.txt"
        );
    }

    #[test]
    fn validated_remote_entry_rejects_mismatched_server_path() {
        // Given: a valid entry name but a mismatched server path
        // When: validated_remote_entry is called
        // Then: InvalidRemotePath is returned
        let err = validated_remote_entry("/remote/dir", "file.txt", "/etc/passwd").unwrap_err();
        assert!(matches!(err, SftpError::InvalidRemotePath { .. }));
    }

    #[test]
    fn validated_remote_entry_rejects_malicious_names() {
        // Given: a malicious entry name
        // When: validated_remote_entry is called
        // Then: InvalidRemotePath is returned before path comparison
        let err = validated_remote_entry("/remote/dir", "..", "/remote/dir/..").unwrap_err();
        assert!(matches!(err, SftpError::InvalidRemotePath { .. }));
    }

    #[test]
    fn validated_remote_entry_rejects_dot_entry() {
        // Given: a directory entry named "."
        // When: validated_remote_entry is called
        // Then: InvalidRemotePath is returned before path comparison
        let err = validated_remote_entry("/remote/dir", ".", "/remote/dir").unwrap_err();
        assert!(matches!(err, SftpError::InvalidRemotePath { .. }));
    }

    #[test]
    fn join_remote_path_appends_segments() {
        assert_eq!(
            join_remote_path("/remote/dir", Path::new("child/file.txt")).unwrap(),
            "/remote/dir/child/file.txt"
        );
    }

    #[test]
    fn join_remote_path_handles_root() {
        assert_eq!(
            join_remote_path("/", Path::new("file.txt")).unwrap(),
            "/file.txt"
        );
    }

    #[test]
    fn join_remote_path_rejects_parent_dir() {
        let err = join_remote_path("/remote/dir", Path::new("../secret")).unwrap_err();
        assert!(matches!(err, SftpError::InvalidRemotePath { .. }));
    }

    mod normalize_properties {
        use super::super::normalize_remote_path;
        use crate::sftp::ensure_remote_path_within_root;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn normalize_remote_path_is_idempotent_and_canonical(
                segments in prop::collection::vec("[A-Za-z0-9_-]{1,16}", 0..8),
                duplicate_leading_slashes in 0..4usize,
                trailing_slashes in 0..4usize,
            ) {
                let input = format!(
                    "{}{}{}",
                    "/".repeat(duplicate_leading_slashes + 1),
                    segments.join("/"),
                    "/".repeat(trailing_slashes),
                );
                let normalized = normalize_remote_path(&input).expect("safe path should normalize");

                prop_assert_eq!(
                    normalize_remote_path(&normalized).expect("normalized path should normalize"),
                    normalized.clone(),
                );
                prop_assert!(normalized.starts_with('/'));
                prop_assert!(!normalized.contains("//"));
                prop_assert!(normalized == "/" || !normalized.ends_with('/'));
            }

            #[test]
            fn generated_children_remain_within_their_root(
                root_segments in prop::collection::vec("[A-Za-z0-9_-]{1,16}", 1..5),
                child_segments in prop::collection::vec("[A-Za-z0-9_-]{1,16}", 0..5),
            ) {
                let root = format!("/{}", root_segments.join("/"));
                let child = if child_segments.is_empty() {
                    root.clone()
                } else {
                    format!("{root}/{}", child_segments.join("/"))
                };

                prop_assert!(ensure_remote_path_within_root(&root, &child).is_ok());
            }

            #[test]
            fn sibling_paths_with_shared_prefix_are_rejected(
                root_segments in prop::collection::vec("[A-Za-z0-9_-]{1,16}", 1..5),
                sibling_suffix in "[A-Za-z0-9_-]{1,16}",
            ) {
                let root = format!("/{}", root_segments.join("/"));
                let sibling = format!("{root}{sibling_suffix}");

                prop_assert!(ensure_remote_path_within_root(&root, &sibling).is_err());
            }

            #[test]
            fn unrelated_absolute_paths_are_rejected(
                root_suffix in "[A-Za-z0-9_-]{1,16}",
                outside_suffix in "[A-Za-z0-9_-]{1,16}",
            ) {
                let root = format!("/root_{root_suffix}");
                let outside = format!("/outside_{outside_suffix}");

                prop_assert!(ensure_remote_path_within_root(&root, &outside).is_err());
            }
        }
    }

    #[test]
    fn normalize_remote_path_adds_leading_slash() {
        assert_eq!(normalize_remote_path("remote/dir").unwrap(), "/remote/dir");
        assert_eq!(normalize_remote_path("").unwrap(), "/");
    }

    #[test]
    fn normalize_remote_path_rejects_parent_dir_segments() {
        for path in ["/foo/../bar", "../secret", "foo/..", ".."] {
            let err = normalize_remote_path(path).unwrap_err();
            assert!(
                matches!(err, SftpError::InvalidRemotePath { .. }),
                "expected InvalidRemotePath for {path:?}"
            );
        }
    }

    #[test]
    fn normalize_remote_path_allows_non_traversal_dots() {
        assert_eq!(
            normalize_remote_path("/foo..bar/baz").unwrap(),
            "/foo..bar/baz"
        );
    }

    #[test]
    fn normalize_remote_path_rejects_null_bytes() {
        for path in ["/safe\0/secret", "dir\0file", "/\0"] {
            let err = normalize_remote_path(path).unwrap_err();
            assert!(
                matches!(err, SftpError::InvalidRemotePath { .. }),
                "expected InvalidRemotePath for path with null byte"
            );
        }
    }

    #[test]
    fn ensure_remote_path_within_root_accepts_root_and_nested_paths() {
        let root = "/remote/download";
        assert!(ensure_remote_path_within_root(root, root).is_ok());
        assert!(ensure_remote_path_within_root(root, "/remote/download/nested/file.txt").is_ok());
    }

    #[test]
    fn ensure_remote_path_within_root_rejects_prefix_escape() {
        for path in ["/remote/download2", "/remote/download-evil", "/etc/passwd"] {
            let err = ensure_remote_path_within_root("/remote/download", path).unwrap_err();
            assert!(
                matches!(err, SftpError::InvalidRemotePath { .. }),
                "expected InvalidRemotePath for {path:?}"
            );
        }
    }

    #[test]
    fn ensure_remote_path_within_root_accepts_any_path_under_filesystem_root() {
        assert!(ensure_remote_path_within_root("/", "/etc/passwd").is_ok());
        assert!(ensure_remote_path_within_root("/", "/remote/nested/file.txt").is_ok());
    }

    #[tokio::test]
    async fn walk_local_directory_collects_nested_files() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("nested")).unwrap();
        fs::write(root.join("top.txt"), b"a").unwrap();
        fs::write(root.join("nested/inner.txt"), b"b").unwrap();

        let entries = walk_local_directory(root).await.unwrap().files;
        let relatives: Vec<_> = entries
            .iter()
            .map(|entry| entry.relative_path.to_string_lossy().into_owned())
            .collect();

        assert_eq!(entries.len(), 2);
        assert!(relatives.contains(&"top.txt".to_string()));
        assert!(relatives.contains(&"nested/inner.txt".to_string()));
    }

    #[tokio::test]
    async fn local_directories_returns_parent_first_and_includes_empty_dir() {
        // Given: a tree with a nested directory and an EMPTY directory
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::create_dir_all(root.join("empty")).unwrap();
        fs::write(root.join("a/b/file.txt"), b"x").unwrap();

        // When: local_directories collects the directory set
        let directories = local_directories(root, WalkLocalDirectoryOptions::default())
            .await
            .unwrap();

        // Then: parents come before their children, and empty dirs are included
        let strings: Vec<_> = directories
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        assert_eq!(strings.len(), 3);
        assert!(strings.contains(&"empty".to_string()), "{strings:?}");
        let pos_a = strings.iter().position(|p| p == "a").unwrap();
        let pos_ab = strings.iter().position(|p| p == "a/b").unwrap();
        assert!(
            pos_a < pos_ab,
            "parent 'a' must be created before child 'a/b': {strings:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_directories_deduplicates_followed_symlinks_and_cycles() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let outside = tempdir().unwrap();
        fs::create_dir(root.join("empty")).unwrap();
        fs::create_dir(outside.path().join("nested")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("alias-a")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("alias-b")).unwrap();
        std::os::unix::fs::symlink(root, root.join("cycle")).unwrap();

        // Default traversal must still ignore directory symlinks.
        assert_eq!(
            local_directories(root, WalkLocalDirectoryOptions::default())
                .await
                .unwrap(),
            vec![PathBuf::from("empty")]
        );

        let directories = local_directories(
            root,
            WalkLocalDirectoryOptions {
                follow_symlinks: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Filesystem listing order determines which alias is visited first.
        // Only that alias and its child should be mirrored, never the cycle.
        assert!(
            directories
                == vec![
                    PathBuf::from("alias-a"),
                    PathBuf::from("empty"),
                    PathBuf::from("alias-a/nested"),
                ]
                || directories
                    == vec![
                        PathBuf::from("alias-b"),
                        PathBuf::from("empty"),
                        PathBuf::from("alias-b/nested"),
                    ],
            "{directories:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_directories_omits_unreadable_subdirectory_but_keeps_empty_siblings() {
        use std::os::unix::fs::PermissionsExt;

        // Root bypasses DAC permissions, as in the file-walk permission test.
        // SAFETY: geteuid has no pointer inputs or memory-safety failure modes.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let dir = tempdir().unwrap();
        let root = dir.path();
        let locked = root.join("locked");
        fs::create_dir_all(locked.join("hidden")).unwrap();
        fs::create_dir_all(root.join("readable/empty")).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        let result = local_directories(root, WalkLocalDirectoryOptions::default()).await;

        // Restore permissions before asserting so the fixture can be removed.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            result.unwrap(),
            vec![PathBuf::from("readable"), PathBuf::from("readable/empty")]
        );
    }

    #[tokio::test]
    async fn remote_directories_deduplicates_listing_entries_and_preserves_structure() {
        use crate::sftp::test_server::TestSftpServer;
        use std::sync::atomic::Ordering;

        let server = TestSftpServer::start().await;
        fs::create_dir_all(server.root.join("tree/a/b")).unwrap();
        fs::create_dir(server.root.join("tree/empty")).unwrap();
        fs::write(server.root.join("tree/file.txt"), b"x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(server.root.join("tree/a"), server.root.join("tree/link"))
            .unwrap();
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        for duplicate in [false, true] {
            server
                .failures
                .duplicate_readdir_entries
                .store(duplicate, Ordering::Relaxed);
            let listing = client.list_directory("/tree").await.unwrap();
            assert_eq!(
                listing.iter().filter(|entry| entry.name == "a").count(),
                if duplicate { 2 } else { 1 }
            );
            let before = server.failures.opendir_count.load(Ordering::Relaxed);

            let directories =
                remote_directories(&client, "/tree///", DirectoryWalkLimits::default())
                    .await
                    .unwrap();

            // Empty directories and parent-first ordering are preserved. Files
            // and symlinks stay excluded even when READDIR repeats entries.
            assert_eq!(
                directories,
                vec![
                    PathBuf::from("a"),
                    PathBuf::from("empty"),
                    PathBuf::from("a/b"),
                ],
                "duplicate={duplicate}"
            );
            assert_eq!(
                server.failures.opendir_count.load(Ordering::Relaxed) - before,
                4,
                "each directory, including the root, must be listed once"
            );
        }

        let err = remote_directories(
            &client,
            "/tree",
            DirectoryWalkLimits {
                max_depth: 1,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            SftpError::DirectoryWalkLimitExceeded { limit, .. } if limit == "max_depth"
        ));
    }

    #[tokio::test]
    async fn walk_local_directory_single_file() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("only.txt");
        fs::write(&file, b"x").unwrap();

        let entries = walk_local_directory(&file).await.unwrap().files;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].relative_path, PathBuf::from("only.txt"));
    }

    #[tokio::test]
    async fn walk_local_directory_empty_directory() {
        let dir = tempdir().unwrap();
        let entries = walk_local_directory(dir.path()).await.unwrap().files;
        assert!(entries.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn walk_local_directory_skips_symlinks_by_default() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let outside = tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), b"secret").unwrap();
        fs::write(root.join("normal.txt"), b"ok").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret.txt"), root.join("link.txt"))
            .unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("link_dir")).unwrap();

        let entries = walk_local_directory(root).await.unwrap().files;
        let relatives: Vec<_> = entries
            .iter()
            .map(|entry| entry.relative_path.to_string_lossy().into_owned())
            .collect();

        assert_eq!(entries.len(), 1);
        assert!(relatives.contains(&"normal.txt".to_string()));
        assert!(!relatives.iter().any(|path| path.contains("secret")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn walk_local_directory_skips_unreadable_subdirectory_but_keeps_rest() {
        use std::os::unix::fs::PermissionsExt;

        // Effective UID 0 bypasses DAC permissions, so this test cannot create
        // an unreadable directory on root-run environments.
        // SAFETY: geteuid has no pointer inputs or memory-safety failure modes.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        // Given: a tree with an unreadable subdirectory and readable siblings
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("locked")).unwrap();
        fs::write(root.join("locked/secret.txt"), b"hidden").unwrap();
        fs::write(root.join("ok.txt"), b"fine").unwrap();
        fs::create_dir(root.join("okdir")).unwrap();
        fs::write(root.join("okdir/inner.txt"), b"inner").unwrap();
        // Make the subdirectory unreadable/uneXecutable so read_dir fails.
        fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0o000)).unwrap();

        // When: the tree is walked
        let result = walk_local_directory(root).await.unwrap();

        // Then: the readable entries are still collected, and the unreadable
        // subdirectory is reported as skipped (not a hard failure).
        let relatives: Vec<_> = result
            .files
            .iter()
            .map(|entry| entry.relative_path.to_string_lossy().into_owned())
            .collect();
        assert!(
            relatives.contains(&"ok.txt".to_string()),
            "readable file must still be collected: {relatives:?}"
        );
        assert!(
            relatives.contains(&"okdir/inner.txt".to_string()),
            "readable nested file must still be collected: {relatives:?}"
        );
        assert!(
            !relatives.iter().any(|path| path.contains("locked")),
            "locked subtree must not appear in files: {relatives:?}"
        );
        assert_eq!(
            result.skipped.len(),
            1,
            "the locked subdirectory must be reported as skipped: {:?}",
            result.skipped
        );

        // Cleanup: restore permissions so the tempdir can be removed.
        fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn walk_local_directory_follows_symlinks_when_enabled() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let outside = tempdir().unwrap();
        fs::write(outside.path().join("linked.txt"), b"linked").unwrap();
        std::os::unix::fs::symlink(outside.path().join("linked.txt"), root.join("link.txt"))
            .unwrap();

        let entries = walk_local_directory_with_options(
            root,
            WalkLocalDirectoryOptions {
                follow_symlinks: true,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .files;
        let relatives: Vec<_> = entries
            .iter()
            .map(|entry| entry.relative_path.to_string_lossy().into_owned())
            .collect();

        assert_eq!(entries.len(), 1);
        assert!(relatives.contains(&"link.txt".to_string()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn walk_local_directory_follows_directory_symlinks_when_enabled() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let outside = tempdir().unwrap();
        fs::write(outside.path().join("nested.txt"), b"nested").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("link_dir")).unwrap();

        let entries = walk_local_directory_with_options(
            root,
            WalkLocalDirectoryOptions {
                follow_symlinks: true,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .files;
        let relatives: Vec<_> = entries
            .iter()
            .map(|entry| entry.relative_path.to_string_lossy().into_owned())
            .collect();

        assert_eq!(entries.len(), 1);
        assert!(relatives.contains(&"link_dir/nested.txt".to_string()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn walk_local_directory_with_options_avoids_symlink_cycle_to_parent() {
        // Given: a directory containing a symlink that points back to itself
        // When: follow_symlinks is enabled
        // Then: the cycle is detected and the walk terminates without duplicates
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("top.txt"), b"top").unwrap();
        std::os::unix::fs::symlink(root, root.join("link_dir")).unwrap();

        let entries = walk_local_directory_with_options(
            root,
            WalkLocalDirectoryOptions {
                follow_symlinks: true,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .files;
        let relatives: Vec<_> = entries
            .iter()
            .map(|entry| entry.relative_path.to_string_lossy().into_owned())
            .collect();

        assert_eq!(entries.len(), 1);
        assert!(relatives.contains(&"top.txt".to_string()));
        assert!(!relatives.iter().any(|path| path.contains("link_dir")));
    }

    fn tight_walk_limits() -> DirectoryWalkLimits {
        DirectoryWalkLimits {
            max_files: 2,
            max_depth: 2,
            max_total_bytes: 10,
        }
    }

    #[tokio::test]
    async fn walk_local_directory_respects_max_files_limit() {
        // Given: a directory with more files than the configured limit
        // When: walk_local_directory_with_options is called
        // Then: DirectoryWalkLimitExceeded for max_files is returned
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.txt"), b"a").unwrap();
        fs::write(root.join("b.txt"), b"b").unwrap();
        fs::write(root.join("c.txt"), b"c").unwrap();

        let err = walk_local_directory_with_options(
            root,
            WalkLocalDirectoryOptions {
                limits: DirectoryWalkLimits {
                    max_files: 2,
                    ..DirectoryWalkLimits::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap_err();

        assert!(matches!(
            err,
            SftpError::DirectoryWalkLimitExceeded { limit, .. } if limit == "max_files"
        ));
    }

    #[tokio::test]
    async fn walk_local_directory_respects_max_depth_limit() {
        // Given: a directory tree deeper than the configured limit
        // When: walk_local_directory_with_options is called
        // Then: DirectoryWalkLimitExceeded for max_depth is returned
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("a/b/c")).unwrap();
        fs::write(root.join("a/b/c/deep.txt"), b"x").unwrap();

        let err = walk_local_directory_with_options(
            root,
            WalkLocalDirectoryOptions {
                limits: DirectoryWalkLimits {
                    max_depth: 2,
                    ..DirectoryWalkLimits::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap_err();

        assert!(matches!(
            err,
            SftpError::DirectoryWalkLimitExceeded { limit, .. } if limit == "max_depth"
        ));
    }

    #[tokio::test]
    async fn walk_local_directory_respects_max_total_bytes_limit() {
        // Given: files whose combined size exceeds the configured byte limit
        // When: walk_local_directory_with_options is called
        // Then: DirectoryWalkLimitExceeded for max_total_bytes is returned
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("one.txt"), b"12345").unwrap();
        fs::write(root.join("two.txt"), b"67890").unwrap();

        let err = walk_local_directory_with_options(
            root,
            WalkLocalDirectoryOptions {
                limits: DirectoryWalkLimits {
                    max_total_bytes: 8,
                    ..DirectoryWalkLimits::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap_err();

        assert!(matches!(
            err,
            SftpError::DirectoryWalkLimitExceeded { limit, .. } if limit == "max_total_bytes"
        ));
    }

    #[tokio::test]
    async fn walk_local_directory_within_limits_succeeds() {
        // Given: a small tree within tight limits
        // When: walk_local_directory_with_options is called
        // Then: all files are collected
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.txt"), b"ab").unwrap();
        fs::write(root.join("b.txt"), b"cd").unwrap();

        let entries = walk_local_directory_with_options(
            root,
            WalkLocalDirectoryOptions {
                limits: tight_walk_limits(),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .files;

        assert_eq!(entries.len(), 2);
    }
}
