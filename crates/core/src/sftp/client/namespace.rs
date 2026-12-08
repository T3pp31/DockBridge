use std::collections::HashSet;
use std::path::Path;

use crate::error::SftpError;
use crate::sftp::tree::{join_remote_path, normalize_remote_path};

use super::SftpClient;

impl<'a> SftpClient<'a> {
    /// Deletes a remote file.
    pub async fn delete(&self, remote_path: &str) -> Result<(), SftpError> {
        let remote_path = normalize_remote_path(remote_path)?;
        self.sftp()
            .remove_file(&remote_path)
            .await
            .map_err(|err| SftpError::DeleteFailed {
                path: remote_path,
                message: err.to_string(),
            })
    }

    /// Deletes a remote entry, optionally recursing into directories.
    ///
    /// Symlinks are removed as links (their targets are never followed).
    /// When `recursive` is `false`, a non-empty directory fails with
    /// [`SftpError::DirectoryNotEmpty`]. When `recursive` is `true`, children
    /// are removed depth-first (files first, directories last), respecting the
    /// configured [`crate::config::DirectoryWalkLimits`] (depth / file count / byte budget).
    ///
    /// Returns the total number of entries removed. On a limit or I/O error the
    /// previously removed entries stay removed, but the count is not returned;
    /// callers that need partial counts should scan before deleting.
    pub async fn delete_entry(
        &self,
        remote_path: &str,
        recursive: bool,
    ) -> Result<usize, SftpError> {
        let remote_path = normalize_remote_path(remote_path)?;
        if remote_path == "/" {
            return Err(SftpError::InvalidRemotePath { path: remote_path });
        }

        // Recursive post-order deletion without async recursion: keep a stack
        // of directories whose children still need visiting. Each child is
        // classified via symlink_metadata (lstat), so symlinks are deleted as
        // links and never descended.
        // Owned paths so the stack keeps references valid while we await.
        enum Task {
            VisitDir(String, u32),
            RemoveDir(String),
        }

        let mut count = 0usize;
        let mut deleted_files = 0u64;
        let mut deleted_bytes = 0u64;
        let mut stack = vec![Task::VisitDir(remote_path, 0)];

        while let Some(task) = stack.pop() {
            match task {
                Task::VisitDir(path, depth) => {
                    let path = path.as_str();
                    if depth > self.directory_walk_limits.max_depth {
                        return Err(SftpError::DirectoryWalkLimitExceeded {
                            limit: "max_depth".to_string(),
                            value: depth as u64,
                            path: path.to_string(),
                        });
                    }

                    let metadata = self.sftp().symlink_metadata(path).await.map_err(|err| {
                        SftpError::DeleteFailed {
                            path: path.to_string(),
                            message: err.to_string(),
                        }
                    })?;
                    let file_type = metadata.file_type();

                    // Files, symlinks and special files: remove directly.
                    if !file_type.is_dir() {
                        if deleted_files >= self.directory_walk_limits.max_files {
                            return Err(SftpError::DirectoryWalkLimitExceeded {
                                limit: "max_files".to_string(),
                                value: deleted_files,
                                path: path.to_string(),
                            });
                        }
                        let size = metadata.size.unwrap_or(0);
                        if deleted_bytes.saturating_add(size)
                            > self.directory_walk_limits.max_total_bytes
                        {
                            return Err(SftpError::DirectoryWalkLimitExceeded {
                                limit: "max_total_bytes".to_string(),
                                value: deleted_bytes.saturating_add(size),
                                path: path.to_string(),
                            });
                        }
                        self.sftp().remove_file(path).await.map_err(|err| {
                            SftpError::DeleteFailed {
                                path: path.to_string(),
                                message: err.to_string(),
                            }
                        })?;
                        count += 1;
                        deleted_files += 1;
                        deleted_bytes += size;
                        continue;
                    }

                    if !recursive {
                        let entries = self.list_directory(path).await?;
                        if !entries.is_empty() {
                            return Err(SftpError::DirectoryNotEmpty {
                                path: path.to_string(),
                            });
                        }
                        self.sftp().remove_dir(path).await.map_err(|err| {
                            SftpError::DeleteFailed {
                                path: path.to_string(),
                                message: err.to_string(),
                            }
                        })?;
                        count += 1;
                        continue;
                    }

                    let entries = self.list_directory(path).await?;
                    // First remove this dir after its children are removed.
                    stack.push(Task::RemoveDir(path.to_string()));
                    for entry in entries {
                        stack.push(Task::VisitDir(entry.path, depth + 1));
                    }
                }
                Task::RemoveDir(path) => {
                    let path = path.as_str();
                    self.sftp()
                        .remove_dir(path)
                        .await
                        .map_err(|err| SftpError::DeleteFailed {
                            path: path.to_string(),
                            message: err.to_string(),
                        })?;
                    count += 1;
                }
            }
        }

        Ok(count)
    }

    /// Renames a remote file or directory, replacing an existing destination
    /// atomically when the server supports `posix-rename@openssh.com`.
    /// Servers without the extension fall back to a plain SSH_FXP_RENAME
    /// (POSIX-style servers replace the destination; OpenSSH-style ones
    /// refuse and surface the server error).
    pub async fn rename(&self, from: &str, to: &str) -> Result<(), SftpError> {
        let from = normalize_remote_path(from)?;
        let to = normalize_remote_path(to)?;
        let replaced =
            self.sftp()
                .posix_rename(&from, &to)
                .await
                .map_err(|err| SftpError::RenameFailed {
                    from: from.clone(),
                    to: to.clone(),
                    message: err.to_string(),
                })?;
        if replaced {
            return Ok(());
        }
        self.sftp()
            .rename(&from, &to)
            .await
            .map_err(|err| SftpError::RenameFailed {
                from,
                to,
                message: err.to_string(),
            })
    }

    /// Renames `from` to `to` without replacing an existing destination.
    ///
    /// Uses plain `SSH_FXP_RENAME` (never `posix-rename@openssh.com`, which
    /// replaces atomically). SFTP v3 requires servers to fail this request
    /// when the destination exists, and OpenSSH's `sftp-server` implements it
    /// for regular files as `link()` + `unlink()`, which refuses an existing
    /// target. This is best effort and server dependent: a non-compliant
    /// server that maps the request to a plain POSIX `rename(2)` may still
    /// replace the destination, and OpenSSH's non-regular-file fallback is a
    /// racy `stat()` + `rename()`. On compliant servers this closes the
    /// check-then-rename race where a file created by another writer between
    /// the existence check and the rename would be silently overwritten
    /// (issue #1155).
    pub async fn rename_no_overwrite(&self, from: &str, to: &str) -> Result<(), SftpError> {
        let from = normalize_remote_path(from)?;
        let to = normalize_remote_path(to)?;
        self.sftp()
            .rename(&from, &to)
            .await
            .map_err(|err| SftpError::RenameFailed {
                from,
                to,
                message: err.to_string(),
            })
    }

    /// Renames `from` to `to`, atomically replacing an existing destination
    /// via the `posix-rename@openssh.com` extension. Returns `Ok(false)` when
    /// the server does not advertise the extension.
    pub async fn posix_rename(&self, from: &str, to: &str) -> Result<bool, SftpError> {
        let from = normalize_remote_path(from)?;
        let to = normalize_remote_path(to)?;
        self.sftp()
            .posix_rename(&from, &to)
            .await
            .map_err(|err| SftpError::RenameFailed {
                from,
                to,
                message: err.to_string(),
            })
    }

    /// Creates a remote directory.
    pub async fn create_directory(&self, remote_path: &str) -> Result<(), SftpError> {
        let remote_path = normalize_remote_path(remote_path)?;
        self.sftp()
            .create_dir(&remote_path)
            .await
            .map_err(|err| SftpError::MkdirFailed {
                path: remote_path,
                message: err.to_string(),
            })
    }

    /// Creates a remote directory and any missing parent directories.
    pub async fn create_directory_all(&self, remote_path: &str) -> Result<(), SftpError> {
        self.create_directory_all_cached(remote_path, &mut None)
            .await
    }

    /// Creates a remote directory (and missing parents), skipping segments
    /// already present in `created_cache` (a cache of paths known to exist).
    ///
    /// Starts from the given path's parent chain (not from "/"), so repeated
    /// calls for many files under the same root cost O(depth) per call instead
    /// of O(depth × segments) round trips from "/".
    pub async fn create_directory_all_cached(
        &self,
        remote_path: &str,
        created_cache: &mut Option<HashSet<String>>,
    ) -> Result<(), SftpError> {
        let normalized = normalize_remote_path(remote_path)?;
        if normalized == "/" {
            return Ok(());
        }

        let trimmed = normalized.trim_start_matches('/');
        if trimmed.is_empty() {
            return Ok(());
        }

        let mut current = String::from("/");
        for segment in trimmed.split('/') {
            if segment.is_empty() {
                continue;
            }
            let next = join_remote_path(&current, Path::new(segment))?;

            if let Some(created) = created_cache.as_ref() {
                if created.contains(&next) {
                    current = next;
                    continue;
                }
            }

            if let Err(SftpError::MkdirFailed { path, message }) =
                self.create_directory(&next).await
            {
                // A generic SSH_FX_FAILURE may mean anything (permission denied,
                // disk full, etc.). Only treat it as "already exists" when the
                // path can be stat'd and is actually a directory.
                match self.sftp().metadata(&next).await {
                    Ok(metadata) if metadata.file_type().is_dir() => {}
                    Ok(_) | Err(_) => {
                        return Err(SftpError::MkdirFailed { path, message });
                    }
                }
            }
            if let Some(created) = created_cache.as_mut() {
                created.insert(next.clone());
            }
            current = next;
        }

        Ok(())
    }
}
