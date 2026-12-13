use russh_sftp::client::error::Error as SftpClientError;
use russh_sftp::protocol::FileAttributes;

use crate::error::SftpError;
use crate::sftp::path::{normalize_remote_path, validated_remote_entry};

use super::errors::is_remote_no_such_file_error;
use super::{RemoteFile, SftpClient};

fn list_directory_error(err: SftpClientError, path: &str) -> SftpError {
    match err {
        SftpClientError::DirectoryListingEntriesExceeded { .. }
        | SftpClientError::DirectoryListingMetadataBytesExceeded { .. } => {
            SftpError::DirectoryListingLimitExceeded {
                path: path.to_string(),
                message: err.to_string(),
            }
        }
        SftpClientError::Timeout => SftpError::Timeout {
            path: path.to_string(),
        },
        _ => SftpError::ListFailed {
            path: path.to_string(),
            message: err.to_string(),
        },
    }
}

impl<'a> SftpClient<'a> {
    /// Resolves a relative remote path to an absolute path.
    pub async fn canonicalize_path(&self, path: &str) -> Result<String, SftpError> {
        self.sftp()
            .canonicalize(path)
            .await
            .map_err(|err| SftpError::CanonicalizeFailed {
                path: path.to_string(),
                message: err.to_string(),
            })
    }

    /// Returns the SFTP session's initial working directory (typically the user's home).
    pub async fn initial_directory(&self) -> Result<String, SftpError> {
        self.canonicalize_path(".").await
    }

    /// Verifies that the SFTP session is still responsive.
    pub async fn check_alive(&self) -> Result<(), SftpError> {
        self.canonicalize_path(".").await.map(|_| ())
    }

    /// Returns whether the remote path refers to a directory.
    pub(crate) async fn remote_is_directory(&self, path: &str) -> Result<bool, SftpError> {
        let path = normalize_remote_path(path)?;
        let metadata = self
            .sftp()
            .metadata(&path)
            .await
            .map_err(|err| SftpError::ListFailed {
                path: path.clone(),
                message: err.to_string(),
            })?;
        Ok(metadata.file_type().is_dir())
    }

    /// Reports whether `path` exists remotely and, when it does, whether it is
    /// a directory.
    ///
    /// Returns `Ok(None)` when the path does not exist (`SSH_FX_NO_SUCH_FILE`);
    /// `Ok(Some(true))` for a directory; `Ok(Some(false))` for a regular file
    /// / symlink / other type. Any other stat failure is surfaced as an error.
    pub async fn remote_path_kind(&self, path: &str) -> Result<Option<bool>, SftpError> {
        let path = normalize_remote_path(path)?;
        match self.sftp().metadata(&path).await {
            Ok(metadata) => Ok(Some(metadata.file_type().is_dir())),
            Err(err) if is_remote_no_such_file_error(&err) => Ok(None),
            Err(err) => Err(SftpError::ListFailed {
                path: path.clone(),
                message: err.to_string(),
            }),
        }
    }

    /// Reports whether a remote directory entry exists, including a dangling
    /// symlink. Uses LSTAT semantics because rename overwrite protection cares
    /// about the destination name itself rather than its symlink target.
    pub async fn remote_path_exists(&self, path: &str) -> Result<bool, SftpError> {
        let path = normalize_remote_path(path)?;
        match self.sftp().symlink_metadata(&path).await {
            Ok(_) => Ok(true),
            Err(err) if is_remote_no_such_file_error(&err) => Ok(false),
            Err(err) => Err(SftpError::StatFailed {
                path: path.clone(),
                message: err.to_string(),
            }),
        }
    }

    /// Lists entries in a remote directory.
    ///
    /// One listing is bounded at 100,000 raw entries and 16 MiB of retained
    /// filename/user/group metadata. Exceeding either bound returns
    /// [`SftpError::DirectoryListingLimitExceeded`] instead of partial results.
    pub async fn list_directory(&self, path: &str) -> Result<Vec<RemoteFile>, SftpError> {
        let path = normalize_remote_path(path)?;
        let mut read_dir = self
            .sftp()
            .read_dir_with_limit(
                &path,
                self.directory_listing_max_entries,
                self.directory_listing_max_metadata_bytes,
            )
            .await
            .map_err(|err| list_directory_error(err, &path))?;

        let mut files = Vec::new();
        for entry in read_dir.by_ref() {
            let name = entry.file_name();
            let validated_path = validated_remote_entry(&path, &name, &entry.path())?;
            let metadata = entry.metadata();
            let file_type = metadata.file_type();
            files.push(RemoteFile {
                name: name.clone(),
                path: validated_path,
                is_directory: file_type.is_dir(),
                is_symlink: file_type.is_symlink(),
                size: metadata.size.unwrap_or(0),
                modified_at_secs: metadata.mtime.map(|mtime| mtime as u64),
                permissions: metadata.permissions.map(|mode| mode & 0o7777),
                uid: metadata.uid,
                gid: metadata.gid,
                symlink_target: None,
                symlink_target_is_dir: None,
            });
        }

        files.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(files)
    }

    /// Returns the size of a remote file in bytes.
    pub async fn remote_file_size(&self, remote_path: &str) -> Result<u64, SftpError> {
        let remote_path = normalize_remote_path(remote_path)?;
        let metadata =
            self.sftp()
                .metadata(&remote_path)
                .await
                .map_err(|err| SftpError::StatFailed {
                    path: remote_path.clone(),
                    message: err.to_string(),
                })?;
        Ok(metadata.size.unwrap_or(0))
    }

    /// Returns metadata for a single remote path.
    ///
    /// When `follow_symlinks` is `false`, symlinks are reported as symlinks and
    /// their target is resolved via `read_link` (when available). When `true`,
    /// the target entry's metadata is returned instead.
    pub async fn stat(
        &self,
        remote_path: &str,
        follow_symlinks: bool,
    ) -> Result<RemoteFile, SftpError> {
        let path = normalize_remote_path(remote_path)?;
        let metadata = if follow_symlinks {
            self.sftp()
                .metadata(&path)
                .await
                .map_err(|err| SftpError::StatFailed {
                    path: path.clone(),
                    message: err.to_string(),
                })?
        } else {
            self.sftp()
                .symlink_metadata(&path)
                .await
                .map_err(|err| SftpError::StatFailed {
                    path: path.clone(),
                    message: err.to_string(),
                })?
        };
        let file_type = metadata.file_type();
        let name = path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|n| !n.is_empty())
            .unwrap_or(path.as_str())
            .to_string();

        let mut symlink_target = None;
        let mut symlink_target_is_dir = None;
        if file_type.is_symlink() {
            if let Ok(target) = self.sftp().read_link(&path).await {
                symlink_target = Some(target.clone());
                // A relative READLINK target refers to the link's parent
                // directory, not the session's current directory; join it with
                // the parent before stat'ing so symlink_target_is_dir is correct.
                let link_parent = path
                    .rsplit_once('/')
                    .map(|(parent, _)| parent)
                    .filter(|parent| !parent.is_empty())
                    .unwrap_or("/");
                let target_path = if target.starts_with('/') {
                    target.clone()
                } else {
                    format!("{}/{}", link_parent.trim_end_matches('/'), target)
                };
                symlink_target_is_dir = self
                    .sftp()
                    .metadata(&target_path)
                    .await
                    .ok()
                    .map(|target_meta| target_meta.file_type().is_dir());
            }
        }

        Ok(RemoteFile {
            name,
            path,
            is_directory: file_type.is_dir(),
            is_symlink: file_type.is_symlink(),
            size: metadata.size.unwrap_or(0),
            modified_at_secs: metadata.mtime.map(|mtime| mtime as u64),
            permissions: metadata.permissions.map(|mode| mode & 0o7777),
            uid: metadata.uid,
            gid: metadata.gid,
            symlink_target,
            symlink_target_is_dir,
        })
    }

    /// Resolves the target of a remote symlink (SFTP READLINK).
    pub async fn read_link(&self, remote_path: &str) -> Result<String, SftpError> {
        let path = normalize_remote_path(remote_path)?;
        self.sftp()
            .read_link(&path)
            .await
            .map_err(|err| SftpError::StatFailed {
                path: path.clone(),
                message: err.to_string(),
            })
    }

    /// Sets POSIX permission mode bits (e.g. `0o755`) on a remote entry.
    pub async fn set_permissions(&self, remote_path: &str, mode: u32) -> Result<(), SftpError> {
        let path = normalize_remote_path(remote_path)?;
        let mut attrs = FileAttributes::empty();
        attrs.permissions = Some(mode);
        self.sftp().set_metadata(&path, attrs).await.map_err(|err| {
            SftpError::Other(anyhow::anyhow!(
                "failed to set permissions on '{path}': {err}"
            ))
        })
    }

    /// Applies the supplied SFTP attributes to a remote entry via SETSTAT.
    pub async fn set_metadata(
        &self,
        remote_path: &str,
        attrs: FileAttributes,
    ) -> Result<(), SftpError> {
        let path = normalize_remote_path(remote_path)?;
        self.sftp().set_metadata(&path, attrs).await.map_err(|err| {
            SftpError::Other(anyhow::anyhow!("failed to set metadata on '{path}': {err}"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_directory_timeout_stays_typed() {
        assert!(matches!(
            list_directory_error(SftpClientError::Timeout, "/remote"),
            SftpError::Timeout { ref path } if path == "/remote"
        ));
    }
}
