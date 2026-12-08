use std::collections::HashSet;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::ffi::CString;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use std::{future::Future, io};

use rand::TryRng;
use russh_sftp::client::error::Error as SftpClientError;
use russh_sftp::client::fs::File as RemoteFileHandle;
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::{FileAttributes, OpenFlags};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::config::{
    clamp_transfer_chunk_size, clamp_transfer_download_pipeline_depth, DirectoryWalkLimits,
    DEFAULT_TRANSFER_CHUNK_SIZE_BYTES, DEFAULT_TRANSFER_DOWNLOAD_PIPELINE_DEPTH,
};
use crate::error::{RemoteStatusCode, SftpError};
use crate::ssh::connection_health::is_connection_lost_message;
use crate::ssh::session::SshSession;
use crate::transfer::TransferOverwritePolicy;

use super::path::parent_remote_path;
use super::tree::{
    ensure_local_path_within_root, is_local_directory, join_remote_path, local_directories,
    local_entry_name, normalize_remote_path, remote_directories, validated_remote_entry,
    walk_local_directory_with_options, walk_remote_directory_with_limits, RemoteFileEntry,
    WalkLocalDirectoryOptions,
};

/// Maximum entries collected for one interactive remote directory listing.
///
/// Recursive walks still apply their own tree-wide `DirectoryWalkLimits`; this
/// separate bound prevents one malicious READDIR stream from growing memory
/// before those walk limits can run.
const DEFAULT_DIRECTORY_LISTING_MAX_ENTRIES: usize = 100_000;
const DEFAULT_DIRECTORY_LISTING_MAX_METADATA_BYTES: usize = 16 * 1024 * 1024;

/// Metadata for a remote file or directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFile {
    pub name: String,
    pub path: String,
    pub is_directory: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub modified_at_secs: Option<u64>,
    /// POSIX permission bits (e.g. `0o755`) when the server reports them.
    pub permissions: Option<u32>,
    /// Numeric owner id when reported by the server.
    pub uid: Option<u32>,
    /// Numeric group id when reported by the server.
    pub gid: Option<u32>,
    /// Resolved symlink target for a single-entry `lstat`; `None` for listings
    /// (resolving every link would require one extra round-trip per entry).
    pub symlink_target: Option<String>,
    /// Whether the symlink target resolves to a directory (only meaningful
    /// when `symlink_target` is set).
    pub symlink_target_is_dir: Option<bool>,
}

/// High-level SFTP client built on top of an SSH session.
pub struct SftpClient<'a> {
    session: &'a SshSession,
    directory_walk_limits: DirectoryWalkLimits,
    directory_listing_max_entries: usize,
    directory_listing_max_metadata_bytes: usize,
    /// Per-request timeout applied to upload WRITE acks and shutdown when the
    /// underlying session timeout is unavailable. Tests can shorten it.
    upload_request_timeout: Duration,
    #[cfg(test)]
    fail_next_local_download_write: bool,
}

impl<'a> SftpClient<'a> {
    /// Creates a new SFTP client for the given SSH session.
    pub fn new(session: &'a SshSession) -> Self {
        Self {
            session,
            directory_walk_limits: DirectoryWalkLimits::default(),
            directory_listing_max_entries: DEFAULT_DIRECTORY_LISTING_MAX_ENTRIES,
            directory_listing_max_metadata_bytes: DEFAULT_DIRECTORY_LISTING_MAX_METADATA_BYTES,
            upload_request_timeout: UPLOAD_REQUEST_TIMEOUT,
            #[cfg(test)]
            fail_next_local_download_write: false,
        }
    }

    /// Sets resource limits applied during recursive directory walks.
    pub fn with_directory_walk_limits(mut self, limits: DirectoryWalkLimits) -> Self {
        self.directory_walk_limits = limits;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_directory_listing_max_entries(mut self, max_entries: usize) -> Self {
        self.directory_listing_max_entries = max_entries;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_directory_listing_max_metadata_bytes(
        mut self,
        max_metadata_bytes: usize,
    ) -> Self {
        self.directory_listing_max_metadata_bytes = max_metadata_bytes;
        self
    }

    /// Overrides the per-request timeout applied to upload WRITE acks and
    /// shutdown. Primarily for tests that inject a hung server.
    #[cfg(test)]
    pub(crate) fn with_upload_request_timeout(mut self, timeout: Duration) -> Self {
        self.upload_request_timeout = timeout;
        self
    }

    /// Injects a local write error on the first chunk written during
    /// `download_cancellable`, exercising production error-to-abort cleanup
    /// wiring end to end (issue #839 F40).
    #[cfg(test)]
    pub(crate) fn with_fail_next_local_download_write(mut self) -> Self {
        self.fail_next_local_download_write = true;
        self
    }

    fn sftp(&self) -> &SftpSession {
        self.session.sftp()
    }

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
            .map_err(|err| match err {
                SftpClientError::DirectoryListingEntriesExceeded { .. }
                | SftpClientError::DirectoryListingMetadataBytesExceeded { .. } => {
                    SftpError::DirectoryListingLimitExceeded {
                        path: path.to_string(),
                        message: err.to_string(),
                    }
                }
                _ => SftpError::ListFailed {
                    path: path.to_string(),
                    message: err.to_string(),
                },
            })?;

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

    /// Uploads a local file to a remote path.
    pub async fn upload(&self, local_path: &Path, remote_path: &str) -> Result<(), SftpError> {
        self.upload_cancellable(
            local_path,
            remote_path,
            default_chunk_size(),
            TransferOverwritePolicy::default(),
            CancellationToken::new(),
            |_| {},
        )
        .await
    }

    /// Uploads a local file in chunks, monitoring `cancellation` during resume
    /// verification and before each chunk.
    pub async fn upload_cancellable(
        &self,
        local_path: &Path,
        remote_path: &str,
        chunk_size: usize,
        overwrite_policy: TransferOverwritePolicy,
        cancellation: CancellationToken,
        mut on_progress: impl FnMut(u64) + Send,
    ) -> Result<(), SftpError> {
        let remote_path = normalize_remote_path(remote_path)?;
        let local = local_path.display().to_string();
        let remote = remote_path.clone();
        let chunk_size = clamp_transfer_chunk_size(chunk_size);
        let parent = parent_remote_path(&remote_path)?.unwrap_or_else(|| "/".to_string());

        let mut local_file =
            tokio::fs::File::open(local_path)
                .await
                .map_err(|err| SftpError::UploadFailed {
                    local: local.clone(),
                    remote: remote.clone(),
                    message: err.to_string(),
                })?;

        // `metadata` follows symlinks, matching `File::open`: when a symlink is
        // uploaded, preserve the metadata of the file whose bytes are read.
        let local_metadata = match tokio::fs::metadata(local_path).await {
            Ok(metadata) => Some(metadata),
            Err(err) => {
                tracing::warn!(
                    local = %local_path.display(),
                    error = %err,
                    "failed to read source metadata before upload"
                );
                None
            }
        };

        // Reuse a leftover deterministic partial from a previous attempt so an
        // interrupted upload continues instead of restarting from zero
        // (issue #313). Once opened for transfer, cancellation deletes the
        // partial. Cancellation during verification returns before opening it
        // for writing.
        let local_size = local_metadata.as_ref().map(|metadata| metadata.len());
        let resume_offset = match local_size {
            Some(size) => {
                let offset = tokio::select! {
                    biased;
                    () = cancellation.cancelled() => return Err(SftpError::Cancelled),
                    offset = self.find_resumable_upload_offset(size, &parent, &local, &remote) => offset,
                };
                if cancellation.is_cancelled() {
                    return Err(SftpError::Cancelled);
                }
                offset?
            }
            None => None,
        };
        let mut partial = match resume_offset {
            Some(offset) => {
                let partial_path = join_remote_path(
                    &parent,
                    Path::new(&partial_file_name(&resume_partial_suffix(&local, &remote))),
                )?;
                use tokio::io::AsyncSeekExt;
                local_file
                    .seek(std::io::SeekFrom::Start(offset))
                    .await
                    .map_err(|err| SftpError::UploadFailed {
                        local: local.clone(),
                        remote: remote.clone(),
                        message: format!("failed to seek source file for resume: {err}"),
                    })?;
                match PartialRemoteTransfer::begin_resume(
                    self,
                    partial_path,
                    offset,
                    &local,
                    &remote,
                    overwrite_policy,
                )
                .await?
                {
                    Some(partial) => partial,
                    None => {
                        local_file
                            .seek(std::io::SeekFrom::Start(0))
                            .await
                            .map_err(|err| SftpError::UploadFailed {
                                local: local.clone(),
                                remote: remote.clone(),
                                message: format!("failed to seek source file to start: {err}"),
                            })?;
                        PartialRemoteTransfer::begin(
                            self,
                            &parent,
                            &local,
                            &remote,
                            overwrite_policy,
                        )
                        .await?
                    }
                }
            }
            None => {
                PartialRemoteTransfer::begin(self, &parent, &local, &remote, overwrite_policy)
                    .await?
            }
        };
        let base_offset = if partial.keep_on_error {
            resume_offset.unwrap_or(0)
        } else {
            0
        };

        upload_from_reader(
            &mut local_file,
            &mut partial,
            chunk_size,
            &cancellation,
            &mut |progress| on_progress(base_offset + progress),
            &local,
            &remote,
        )
        .await?;

        if cancellation.is_cancelled() {
            // Cleanup must not replace the caller's cancellation result.
            if let Err(err) = partial.abort(true).await {
                tracing::warn!(
                    remote = %remote,
                    local = %local,
                    error = %err,
                    "failed to clean up the remote partial after cancellation"
                );
            }
            return Err(SftpError::Cancelled);
        }

        partial.finalize_rename(&remote_path, local_metadata).await
    }

    /// Returns the byte offset to continue a previous attempt from, when a
    /// leftover partial for this `(local, remote)` pair exists, is a strict
    /// prefix of the source file, AND all its bytes match the current local
    /// content (issue #313, #750). `Ok(None)` starts from scratch.
    ///
    /// A partial that is empty, at least as large as the source, or missing is
    /// not a resumable state: the transfer either never started or the source
    /// changed underneath it, and both are safest to redo from zero.
    async fn find_resumable_upload_offset(
        &self,
        local_size: u64,
        parent: &str,
        local: &str,
        remote: &str,
    ) -> Result<Option<u64>, SftpError> {
        let partial_path = join_remote_path(
            parent,
            Path::new(&partial_file_name(&resume_partial_suffix(local, remote))),
        )?;
        let Ok(metadata) = self.sftp().symlink_metadata(&partial_path).await else {
            return Ok(None);
        };
        // Do not follow a planted symlink (or open a special file) even for
        // prefix verification. Only regular partials are resumable.
        if !metadata.file_type().is_file() {
            return Ok(None);
        }
        let Some(size) = metadata.size else {
            return Ok(None);
        };
        if size == 0 || size >= local_size {
            return Ok(None);
        }
        // Verify through independent handles so a rejected partial cannot
        // advance the source handle used by the actual upload.
        let Ok(mut partial_file) = self.sftp().open(&partial_path).await else {
            return Ok(None);
        };
        let Ok(mut verification_file) = tokio::fs::File::open(local).await else {
            return Ok(None);
        };
        let mut partial_prefix = vec![0u8; RESUME_VERIFICATION_BYTES as usize];
        let mut local_prefix = vec![0u8; RESUME_VERIFICATION_BYTES as usize];
        let mut remaining = size;
        use tokio::io::AsyncReadExt;
        while remaining > 0 {
            let verify_len = remaining.min(RESUME_VERIFICATION_BYTES) as usize;
            if partial_file
                .read_exact(&mut partial_prefix[..verify_len])
                .await
                .is_err()
                || verification_file
                    .read_exact(&mut local_prefix[..verify_len])
                    .await
                    .is_err()
                || partial_prefix[..verify_len] != local_prefix[..verify_len]
            {
                drop(partial_file);
                let _ = self.delete(&partial_path).await;
                return Ok(None);
            }
            remaining -= verify_len as u64;
        }
        Ok(Some(size))
    }

    /// Downloads a remote file to a local path.
    pub async fn download(&self, remote_path: &str, local_path: &Path) -> Result<(), SftpError> {
        self.download_cancellable(
            remote_path,
            local_path,
            default_chunk_size(),
            DEFAULT_TRANSFER_DOWNLOAD_PIPELINE_DEPTH,
            TransferOverwritePolicy::default(),
            CancellationToken::new(),
            |_| {},
        )
        .await
    }

    /// Downloads a remote file using concurrent pipelined READ requests,
    /// checking `cancellation` between chunks.
    ///
    /// `pipeline_depth` is the caller's preferred concurrency. Actual in-flight
    /// READs are scaled with [`pipeline_depth_for_chunk_budget`] so peak memory
    /// stays near `pipeline_depth × chunk_size` (the library sizes each READ
    /// from the SFTP packet ceiling, typically ~256 KiB).
    ///
    /// Progress callbacks report bytes successfully written to the local
    /// partial file (not speculative in-flight READ payloads).
    #[allow(clippy::too_many_arguments)]
    pub async fn download_cancellable(
        &self,
        remote_path: &str,
        local_path: &Path,
        chunk_size: usize,
        pipeline_depth: usize,
        overwrite_policy: TransferOverwritePolicy,
        cancellation: CancellationToken,
        mut on_progress: impl FnMut(u64) + Send,
    ) -> Result<(), SftpError> {
        let remote_path = normalize_remote_path(remote_path)?;
        let remote = remote_path.clone();
        let local = local_path.display().to_string();
        let pipeline_depth = pipeline_depth_for_chunk_budget(pipeline_depth, chunk_size);

        if let Some(parent) = local_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|err| SftpError::DownloadFailed {
                    remote: remote.clone(),
                    local: local.clone(),
                    message: err.to_string(),
                })?;
        }

        let mut remote_file =
            self.sftp()
                .open(&remote_path)
                .await
                .map_err(|err| SftpError::DownloadFailed {
                    remote: remote.clone(),
                    local: local.clone(),
                    message: err.to_string(),
                })?;

        let local_parent = local_path.parent().unwrap_or_else(|| Path::new("."));
        // Read metadata from the same handle as the content, even if another
        // process replaces the remote pathname after open.
        let remote_metadata = match remote_file.metadata().await {
            Ok(metadata) => Some(metadata),
            Err(err) => {
                tracing::warn!(
                    remote = %remote_path,
                    error = %err,
                    "failed to read source metadata before download"
                );
                None
            }
        };
        let mut partial = {
            // Reuse a leftover deterministic local partial from a previous
            // attempt so an interrupted download continues instead of
            // restarting from zero (issue #313).
            let remote_size = remote_metadata.as_ref().and_then(|metadata| metadata.size);
            let resume_offset = match remote_size {
                Some(size) => {
                    let offset = tokio::select! {
                        biased;
                        () = cancellation.cancelled() => return Err(SftpError::Cancelled),
                        offset = find_resumable_download_offset(&mut remote_file, local_parent, size, &local, &remote) => offset,
                    };
                    if cancellation.is_cancelled() {
                        return Err(SftpError::Cancelled);
                    }
                    offset
                }
                None => None,
            };
            let resumed_partial = match resume_offset {
                Some(_) => {
                    PartialLocalTransfer::begin_resume(
                        local_parent,
                        &remote,
                        &local,
                        overwrite_policy,
                        remote_metadata.clone(),
                    )
                    .await?
                }
                None => None,
            };
            // Verification consumes this handle. If the partial disappeared
            // before reopen, restart at zero rather than skipping saved bytes
            // that no longer exist locally.
            let start_offset = if resumed_partial.is_some() {
                resume_offset.unwrap_or(0)
            } else {
                0
            };
            use tokio::io::AsyncSeekExt;
            remote_file
                .seek(std::io::SeekFrom::Start(start_offset))
                .await
                .map_err(|err| SftpError::DownloadFailed {
                    remote: remote.clone(),
                    local: local.clone(),
                    message: format!("failed to seek remote file to the download offset: {err}"),
                })?;
            match resumed_partial {
                Some(partial) => partial,
                None => {
                    PartialLocalTransfer::begin(
                        local_parent,
                        &remote,
                        &local,
                        overwrite_policy,
                        remote_metadata,
                    )
                    .await?
                }
            }
        }
        .with_request_timeout(self.upload_request_timeout);

        let writer_file =
            partial
                .clone_file_for_write()
                .await
                .map_err(|err| SftpError::DownloadFailed {
                    remote: remote.clone(),
                    local: local.clone(),
                    message: err.to_string(),
                })?;

        let mut writer =
            PipelinableTransferWriter::new(writer_file, cancellation.clone(), &mut on_progress);
        #[cfg(test)]
        if self.fail_next_local_download_write {
            writer = writer.with_fail_next_write();
        }
        let result =
            download_pipelined_to_writer(&mut remote_file, &mut writer, pipeline_depth).await;

        // Drop the writer (and its cloned file handle / any pending write)
        // before rename or abort so cleanup does not race with an open clone.
        drop(writer);

        if let Err(err) = result {
            // Best-effort remote close + local partial delete. `abort(false)`
            // never fails hard on remote shutdown (already closed handles are
            // logged and ignored) so cleanup of the local partial can proceed.
            // A cleanup failure must not mask the original transfer error
            // (issue #792); record it and keep the original `err` as primary.
            let cleanup_err = match partial.abort(false, &mut remote_file).await {
                Ok(note) => note,
                Err(e) => Some(e),
            };
            return Err(match err {
                DownloadFlowError::Cancelled => SftpError::Cancelled,
                DownloadFlowError::Write(message) => SftpError::DownloadFailed {
                    remote: remote.clone(),
                    local: local.clone(),
                    message: append_cleanup_context(message, cleanup_err),
                },
            });
        }

        if cancellation.is_cancelled() {
            if let Err(err) = partial.abort(true, &mut remote_file).await {
                tracing::warn!(
                    remote = %remote,
                    local = %local,
                    error = %err,
                    "failed to clean up the local partial after cancellation"
                );
            }
            return Err(SftpError::Cancelled);
        }

        partial.finalize_rename(local_path, &mut remote_file).await
    }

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
    /// configured [`DirectoryWalkLimits`] (depth / file count / byte budget).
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

    /// Uploads a local file or directory tree into a remote directory.
    pub async fn upload_entry(
        &self,
        local_path: &Path,
        remote_directory: &str,
    ) -> Result<(), SftpError> {
        let mut created = None;
        self.upload_entries(local_path, remote_directory, &mut created, &mut |_| {})
            .await
    }

    /// Uploads a local file or directory tree into a remote directory,
    /// creating directories once (cached) and reporting each completed file
    /// through `on_file_completed` (remote path per file).
    pub(crate) async fn upload_entries(
        &self,
        local_path: &Path,
        remote_directory: &str,
        created: &mut Option<HashSet<String>>,
        on_file_completed: &mut (dyn FnMut(&str) + Send),
    ) -> Result<(), SftpError> {
        if is_local_directory(local_path).await? {
            let directory_name = local_entry_name(local_path);
            let remote_root = join_remote_path(remote_directory, Path::new(&directory_name))?;
            // Create the whole remote directory tree exactly once (parents
            // first), including EMPTY directories, before uploading any files
            // — no per-file `create_directory_all` from "/" (issue #312).
            if created.is_none() {
                *created = Some(HashSet::new());
            }
            self.create_directory_all_cached(&remote_root, created)
                .await?;
            for relative_dir in local_directories(
                local_path,
                WalkLocalDirectoryOptions {
                    limits: self.directory_walk_limits,
                    ..Default::default()
                },
            )
            .await?
            {
                let remote_dir = join_remote_path(&remote_root, &relative_dir)?;
                self.create_directory_all_cached(&remote_dir, created)
                    .await?;
            }

            let result = walk_local_directory_with_options(
                local_path,
                WalkLocalDirectoryOptions {
                    limits: self.directory_walk_limits,
                    ..Default::default()
                },
            )
            .await?;
            for entry in result.files {
                let remote_path = join_remote_path(&remote_root, &entry.relative_path)?;
                self.upload(&entry.local_path, &remote_path).await?;
                on_file_completed(&remote_path);
            }
            if !result.skipped.is_empty() {
                tracing::warn!(
                    skipped = ?result.skipped,
                    "local directory walk skipped unreadable entries"
                );
            }
            return Ok(());
        }

        let remote_path =
            join_remote_path(remote_directory, Path::new(&local_entry_name(local_path)))?;
        if let Some(parent) = parent_remote_path(&remote_path)? {
            self.create_directory_all_cached(&parent, created).await?;
        }
        self.upload(local_path, &remote_path).await?;
        on_file_completed(&remote_path);
        Ok(())
    }

    /// Downloads a remote file or directory tree into a local directory,
    /// creating local directories once per batch. Mirrors empty directories.
    ///
    /// Reports each remote entry via `on_entry` before its transfer runs so
    /// the caller (e.g. the transfer manager) can enqueue a Pending task.
    pub async fn download_entries<F>(
        &self,
        remote_path: &str,
        local_directory: &Path,
        mut on_entry: F,
    ) -> Result<(), SftpError>
    where
        F: FnMut(RemoteFileEntry) + Send,
    {
        let normalized = normalize_remote_path(remote_path)?;
        if self.remote_is_directory(&normalized).await? {
            let directory_name = normalized
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
                .unwrap_or("download");
            let local_root = local_directory.join(directory_name);
            tokio::fs::create_dir_all(&local_root)
                .await
                .map_err(|err| SftpError::DownloadFailed {
                    remote: normalized.clone(),
                    local: local_root.display().to_string(),
                    message: err.to_string(),
                })?;

            // Mirror the remote directory structure once (parents first),
            // including EMPTY directories, before downloading any files.
            let mut created_dirs = HashSet::new();
            created_dirs.insert(local_root.clone());
            for relative_dir in
                remote_directories(self, &normalized, self.directory_walk_limits).await?
            {
                let local_dir = local_root.join(&relative_dir);
                ensure_local_path_within_root(&local_root, &local_dir).await?;
                tokio::fs::create_dir_all(&local_dir).await.map_err(|err| {
                    SftpError::DownloadFailed {
                        remote: normalized.clone(),
                        local: local_dir.display().to_string(),
                        message: err.to_string(),
                    }
                })?;
                created_dirs.insert(local_dir);
            }

            let result =
                walk_remote_directory_with_limits(self, &normalized, self.directory_walk_limits)
                    .await?;

            for entry in result.files {
                let local_path = local_root.join(&entry.relative_path);
                ensure_local_path_within_root(&local_root, &local_path).await?;
                if let Some(parent) = local_path.parent() {
                    let mut ancestor = parent.to_path_buf();
                    while !created_dirs.contains(&ancestor) {
                        created_dirs.insert(ancestor.clone());
                        tokio::fs::create_dir_all(&ancestor).await.map_err(|err| {
                            SftpError::DownloadFailed {
                                remote: entry.remote_path.clone(),
                                local: ancestor.display().to_string(),
                                message: err.to_string(),
                            }
                        })?;
                        // Stop at the filesystem root ("/"); parent() is None
                        // there, and treating it as an empty PathBuf would
                        // otherwise call create_dir_all("") forever.
                        match ancestor.parent() {
                            Some(next) if !next.as_os_str().is_empty() => {
                                ancestor = next.to_path_buf()
                            }
                            _ => break,
                        }
                    }
                }

                on_entry(RemoteFileEntry {
                    remote_path: entry.remote_path.clone(),
                    relative_path: entry.relative_path.clone(),
                });
                self.download(&entry.remote_path, &local_path).await?;
            }
            if !result.skipped.is_empty() {
                tracing::warn!(
                    skipped = ?result.skipped,
                    "remote directory walk skipped unreadable entries"
                );
            }
            Ok(())
        } else {
            let file_name = normalized
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
                .unwrap_or("download");
            let local_path = local_directory.join(file_name);
            on_entry(RemoteFileEntry {
                remote_path: normalized.clone(),
                relative_path: PathBuf::from(&file_name),
            });
            self.download(&normalized, &local_path).await
        }
    }

    /// Downloads a remote file or directory tree into a local directory
    /// (legacy wrapper delegating to [`Self::download_entries`]).
    pub async fn download_entry(
        &self,
        remote_path: &str,
        local_directory: &Path,
    ) -> Result<(), SftpError> {
        self.download_entries(remote_path, local_directory, |_| {})
            .await
    }
}

fn default_chunk_size() -> usize {
    DEFAULT_TRANSFER_CHUNK_SIZE_BYTES
}

fn append_cleanup_context(original: impl Into<String>, cleanup: Option<SftpError>) -> String {
    let original = original.into();
    match cleanup {
        Some(cleanup) => format!("{original} (partial cleanup failed: {cleanup})"),
        None => original,
    }
}

async fn upload_from_reader(
    reader: &mut (impl AsyncReadExt + Unpin),
    partial: &mut PartialRemoteTransfer<'_>,
    chunk_size: usize,
    cancellation: &CancellationToken,
    on_progress: &mut impl FnMut(u64),
    local: &str,
    remote: &str,
) -> Result<(), SftpError> {
    let mut buffer = vec![0_u8; chunk_size];
    let mut transferred = 0_u64;
    let mut reported = 0_u64;
    // `File::write_all` queues at most `depth` packets. Subtracting the
    // maximum possible queued bytes gives a conservative lower bound for
    // acknowledged bytes without relying on unexposed ACK-ring internals.
    let max_unacknowledged = (partial.client.session.upload_pipeline_depth() as u64)
        .saturating_mul(DEFAULT_TRANSFER_CHUNK_SIZE_BYTES as u64);
    loop {
        if cancellation.is_cancelled() {
            partial.abort(true).await?;
            return Err(SftpError::Cancelled);
        }

        let bytes_read = match reader.read(&mut buffer).await {
            Ok(bytes_read) => bytes_read,
            Err(err) => {
                let cleanup_err = partial.abort(false).await?;
                return Err(SftpError::UploadFailed {
                    local: local.to_string(),
                    remote: remote.to_string(),
                    message: append_cleanup_context(err.to_string(), cleanup_err),
                });
            }
        };
        if bytes_read == 0 {
            break;
        }

        // `File::write_all` uses the SFTP session's configured write-ACK ring,
        // so successive chunks are pipelined up to
        // `transfer_upload_pipeline_depth`. Keep the timeout/cancellation race
        // around every chunk to preserve the existing stalled-server behavior.
        enum WriteFailure {
            Timeout,
            Io(io::Error),
        }
        let request_timeout = partial.client_timeout();
        let write_outcome = tokio::time::timeout(
            request_timeout,
            partial.remote_file_mut()?.write_all(&buffer[..bytes_read]),
        );
        tokio::pin!(write_outcome);

        let result = tokio::select! {
            biased;
            () = cancellation.cancelled() => {
                let _ = partial.abort(false).await;
                return Err(SftpError::Cancelled);
            }
            timed_write = &mut write_outcome => match timed_write {
                Ok(write_result) => write_result.map_err(WriteFailure::Io),
                Err(_) => Err(WriteFailure::Timeout),
            },
        };
        // A cancellation racing the request timeout must still be classified
        // as Cancelled (issue #654).
        if cancellation.is_cancelled() {
            let _ = partial.abort(false).await;
            return Err(SftpError::Cancelled);
        }
        if let Err(failure) = result {
            match failure {
                WriteFailure::Timeout => {
                    // The server may still have applied some of the in-flight
                    // bytes: keep the partial so a later attempt can resume
                    // instead of restarting (issue #313).
                    partial.mark_keep_on_error();
                    let _ = partial.abort(false).await;
                    return Err(SftpError::UploadFailed {
                        local: local.to_string(),
                        remote: remote.to_string(),
                        message: format!(
                            "timed out after {request_timeout:?} waiting for the server to acknowledge a remote write"
                        ),
                    });
                }
                WriteFailure::Io(err) => {
                    let cleanup_err = partial.abort(false).await?;
                    return Err(SftpError::UploadFailed {
                        local: local.to_string(),
                        remote: remote.to_string(),
                        message: append_cleanup_context(err.to_string(), cleanup_err),
                    });
                }
            }
        }
        transferred += bytes_read as u64;
        let acknowledged = transferred.saturating_sub(max_unacknowledged);
        if acknowledged > reported {
            reported = acknowledged;
            on_progress(reported);
        }
    }

    if cancellation.is_cancelled() {
        partial.abort(true).await?;
        return Err(SftpError::Cancelled);
    }

    let shutdown_result = {
        let mut shutdown = Box::pin(partial.shutdown());
        tokio::select! {
            result = &mut shutdown => Some(result),
            () = cancellation.cancelled() => None,
        }
    };
    let Some(shutdown_result) = shutdown_result else {
        let _ = partial.abort(false).await;
        return Err(SftpError::Cancelled);
    };
    if let Err(err) = shutdown_result {
        let cleanup_err = partial.abort(false).await?;
        return Err(SftpError::UploadFailed {
            local: local.to_string(),
            remote: remote.to_string(),
            message: append_cleanup_context(err.to_string(), cleanup_err),
        });
    }

    // `shutdown` drains every pending WRITE ACK, so the full byte count is
    // exact here. Avoid a duplicate callback when the lower bound caught up.
    if transferred > reported {
        on_progress(transferred);
    }

    Ok(())
}

/// Error returned when a pipelined download flow fails.
#[derive(Debug)]
enum DownloadFlowError {
    /// The transfer was cancelled by the caller.
    Cancelled,
    /// Writing the downloaded bytes failed locally.
    Write(String),
}

impl DownloadFlowError {
    /// Wraps a local write `io::Error` as `ErrorKind::Other` so cancellation
    /// (tracked on the writer flag, not by kind) cannot be confused with it.
    fn err_from_io(err: io::Error) -> io::Error {
        io::Error::other(DownloadFlowError::Write(err.to_string()).to_string())
    }
}

impl std::fmt::Display for DownloadFlowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DownloadFlowError::Cancelled => f.write_str("transfer was cancelled"),
            DownloadFlowError::Write(message) => f.write_str(message),
        }
    }
}

/// Bounds a single `write_all` call. macOS caps a single file write below
/// 2 GiB (EINVAL) and other platforms behave differently, so oversized
/// buffers are split into sub-buffer pieces.
const MAX_WRITE_SIZE: usize = 8 * 1024 * 1024; // 8 MiB

/// Result of an in-flight local write: always returns the file handle so the
/// writer can restore it even when the write fails (avoids FD leaks).
type PendingWriteOutput = (tokio::fs::File, io::Result<()>);

/// Scales `pipeline_depth` so peak buffered memory stays near
/// `pipeline_depth × chunk_size`.
///
/// The SFTP crate sizes each READ issued by `read_to_writer_pipelined` from
/// the SFTP packet ceiling (~[`DEFAULT_TRANSFER_CHUNK_SIZE_BYTES`]), not from
/// `chunk_size`. Reducing depth when the caller asks for smaller chunks
/// preserves the intended memory budget.
fn pipeline_depth_for_chunk_budget(pipeline_depth: usize, chunk_size: usize) -> usize {
    let depth = clamp_transfer_download_pipeline_depth(pipeline_depth);
    let chunk = clamp_transfer_chunk_size(chunk_size).max(1);
    let budget = depth.saturating_mul(chunk);
    let assumed_read = DEFAULT_TRANSFER_CHUNK_SIZE_BYTES.max(1);
    let adjusted = (budget / assumed_read).max(1);
    clamp_transfer_download_pipeline_depth(adjusted.min(depth))
}

/// Adapter that presents a cloned local partial file handle as an
/// `AsyncWrite` sink while forwarding progress callbacks and cancellation
/// checks on every written chunk. Used to bridge `read_to_writer_pipelined`
/// (which streams into an `AsyncWrite`) with DockBridge's
/// progress/cancellation plumbing.
///
/// The file handle is taken from the struct while a chunk write is pending
/// and returned once the write completes (success or failure), so the
/// in-flight future does not borrow from the struct itself. `cancelled` is
/// set when this writer rejects a write due to cancellation; the download
/// helper classifies the resulting error from that flag (the SFTP crate
/// collapses `io::Error` into a string-only `Error::IO`, so kinds are not
/// preserved across the boundary).
struct PipelinableTransferWriter<'a> {
    file: Option<tokio::fs::File>,
    write_pos: u64,
    cancellation: CancellationToken,
    on_progress: &'a mut (dyn FnMut(u64) + Send),
    transferred: u64,
    pending_write: Option<Pin<Box<dyn Future<Output = PendingWriteOutput> + Send + 'a>>>,
    /// Byte length of the in-flight `pending_write`, so `poll_flush` can
    /// advance `write_pos` / progress if it completes the write.
    pending_len: Option<usize>,
    /// Set when this writer surfaces a cancellation error.
    cancelled: bool,
    #[cfg(test)]
    fail_next_write: bool,
}

impl<'a> PipelinableTransferWriter<'a> {
    fn new(
        file: tokio::fs::File,
        cancellation: CancellationToken,
        on_progress: &'a mut (dyn FnMut(u64) + Send),
    ) -> Self {
        Self {
            file: Some(file),
            write_pos: 0,
            cancellation,
            on_progress,
            transferred: 0,
            pending_write: None,
            pending_len: None,
            cancelled: false,
            #[cfg(test)]
            fail_next_write: false,
        }
    }

    #[cfg(test)]
    fn with_fail_next_write(mut self) -> Self {
        self.fail_next_write = true;
        self
    }

    fn record_successful_write(&mut self, len: usize) {
        self.write_pos += len as u64;
        self.transferred += len as u64;
        let transferred = self.transferred;
        (self.on_progress)(transferred);
    }

    fn start_pending_write(&mut self, buf: &[u8]) -> Result<(), io::Error> {
        // `file` is guaranteed to be present by the `AsyncWrite` contract:
        // `poll_write` only calls this when idle, and every completed poll
        // restores the handle via `poll_pending`. Still, tolerate a missing
        // handle as an I/O error instead of panicking on an index invariant.
        let mut file = self.file.take().ok_or_else(|| {
            io::Error::other(
                DownloadFlowError::Write(
                    "partial file handle missing before local write".to_string(),
                )
                .to_string(),
            )
        })?;
        let offset = self.write_pos;
        let data = buf.to_vec();
        self.pending_len = Some(buf.len());
        self.pending_write = Some(Box::pin(async move {
            use tokio::io::{AsyncSeekExt, AsyncWriteExt};
            let result = async {
                file.seek(io::SeekFrom::Start(offset)).await?;
                // Split oversized buffers: a single write above ~2 GiB fails on
                // macOS (EINVAL). Pipelined reads stay ≤ ~256 KiB in practice.
                let mut remaining = data.as_slice();
                while !remaining.is_empty() {
                    let n = remaining.len().min(MAX_WRITE_SIZE);
                    file.write_all(&remaining[..n]).await?;
                    remaining = &remaining[n..];
                }
                Ok(())
            }
            .await;
            // Always return the handle so the writer can restore it on error.
            (file, result)
        }));
        Ok(())
    }

    fn poll_pending(
        self: &mut Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<usize, io::Error>> {
        let Some(pending_write) = self.pending_write.as_mut() else {
            return Poll::Ready(Err(io::Error::other(
                DownloadFlowError::Write("pending write not set".to_string()).to_string(),
            )));
        };
        match pending_write.as_mut().poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready((file, Ok(()))) => {
                let len = self.pending_len.take().unwrap_or(0);
                self.file = Some(file);
                self.pending_write = None;
                self.record_successful_write(len);
                Poll::Ready(Ok(len))
            }
            Poll::Ready((file, Err(err))) => {
                self.file = Some(file);
                self.pending_write = None;
                self.pending_len = None;
                Poll::Ready(Err(DownloadFlowError::err_from_io(err)))
            }
        }
    }

    /// Marks this writer as cancelled and rejects a *new* write buffer.
    ///
    /// Call only when idle (`pending_write` is `None`). `poll_write` always
    /// drains an in-flight write before calling this, so progress already
    /// reflects bytes on disk. This method never touches `pending_write`.
    fn reject_cancelled(&mut self) -> Poll<Result<usize, io::Error>> {
        self.cancelled = true;
        Poll::Ready(Err(io::Error::other(
            DownloadFlowError::Cancelled.to_string(),
        )))
    }
}

impl AsyncWrite for PipelinableTransferWriter<'_> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        // Drain any in-flight write first. While Pending, we never reach the
        // cancel branch below, so cancel cannot race with a live pending_write.
        if self.pending_write.is_some() {
            // Contract guard: `poll_pending` reports the *pending* buffer's
            // length. A future caller that abandons a `write_all` mid-buffer
            // would get a mismatched count (silent byte loss), so refuse it
            // explicitly instead (issue #321).
            if let Some(expected) = self.pending_len {
                if buf.len() != expected {
                    return Poll::Ready(Err(io::Error::other(format!(
                        "writer returned {} bytes for a {} byte buffer; a pending write was not fully consumed",
                        expected,
                        buf.len()
                    ))));
                }
            }
            return self.poll_pending(cx);
        }

        // Idle: reject new buffers when cancelled (progress already up to date).
        if self.cancellation.is_cancelled() {
            return self.reject_cancelled();
        }

        #[cfg(test)]
        if self.fail_next_write {
            self.fail_next_write = false;
            return Poll::Ready(Err(io::Error::other(
                DownloadFlowError::Write("simulated local write failure".to_string()).to_string(),
            )));
        }

        if let Err(err) = self.start_pending_write(buf) {
            return Poll::Ready(Err(err));
        }
        self.poll_pending(cx)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        if self.pending_write.is_none() {
            return Poll::Ready(Ok(()));
        }
        match self.poll_pending(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(_)) => Poll::Ready(Ok(())),
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        self.poll_flush(cx)
    }
}

/// Streams the remote file into `writer` using up to `pipeline_depth`
/// concurrent SFTP READ requests (pipelined reads hide per-request
/// round-trip latency). Errors are classified into cancellation vs. write
/// failures for the caller to translate.
async fn download_pipelined_to_writer(
    remote_file: &mut RemoteFileHandle,
    writer: &mut PipelinableTransferWriter<'_>,
    pipeline_depth: usize,
) -> Result<(), DownloadFlowError> {
    match remote_file
        .read_to_writer_pipelined(writer, pipeline_depth)
        .await
    {
        Ok(_) => Ok(()),
        // Prefer the writer flag: the SFTP crate collapses io::Error kinds
        // into Error::IO(display string), so classification by kind/message
        // across that boundary is unreliable.
        Err(_) if writer.cancelled => Err(DownloadFlowError::Cancelled),
        // Preserve Display text from the SFTP crate (Status / IO / etc.).
        Err(err) => Err(DownloadFlowError::Write(err.to_string())),
    }
}

const PARTIAL_SUFFIX_BYTES: usize = 16;
const MAX_PARTIAL_CREATE_ATTEMPTS: usize = 5;

/// Timeout applied to each SFTP WRITE acknowledgement and to `shutdown`
/// (drain pending acks) during uploads and download cleanup.
///
/// The fork's `File::write_all` waits for the WRITE ack without a timeout,
/// so a server that stops responding would hang the upload forever. This
/// mirrors the session-level `connection_timeout_secs` applied to other
/// outgoing requests (issue #306).
const UPLOAD_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

fn random_partial_suffix() -> Result<String, SftpError> {
    let mut bytes = [0_u8; PARTIAL_SUFFIX_BYTES];
    rand::rng()
        .try_fill_bytes(&mut bytes)
        .map_err(|err| SftpError::UploadFailed {
            local: String::new(),
            remote: String::new(),
            message: format!("failed to generate random partial suffix: {err}"),
        })?;
    Ok(bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>())
}

/// Deterministic partial suffix derived from the `(local, remote)` pair so an
/// interrupted transfer's partial can be found and continued on a later
/// attempt (issue #313). Stable across processes; truncated SHA-1 hex.
fn resume_partial_suffix(local: &str, remote: &str) -> String {
    use sha1::{Digest, Sha1};
    let mut hasher = Sha1::new();
    hasher.update(local.as_bytes());
    hasher.update(b"|");
    hasher.update(remote.as_bytes());
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    hex[..32].to_string()
}

fn partial_file_name(suffix: &str) -> String {
    format!(".dockbridge-{suffix}.partial")
}

fn partial_local_path_for_suffix(parent: &Path, suffix: &str) -> PathBuf {
    parent.join(partial_file_name(suffix))
}

struct PartialRemoteTransfer<'a> {
    client: &'a SftpClient<'a>,
    partial_path: String,
    remote_file: Option<RemoteFileHandle>,
    committed: bool,
    local: String,
    remote: String,
    overwrite_policy: TransferOverwritePolicy,
    /// When `true`, an error path must NOT delete the partial: a later attempt
    /// can resume it (issue #313). Cancellation always deletes.
    keep_on_error: bool,
}

impl<'a> PartialRemoteTransfer<'a> {
    async fn begin(
        client: &'a SftpClient<'a>,
        parent: &str,
        local: &str,
        remote: &str,
        overwrite_policy: TransferOverwritePolicy,
    ) -> Result<Self, SftpError> {
        let (partial_path, remote_file) =
            create_exclusive_remote_partial(client, parent, local, remote).await?;
        Ok(Self {
            client,
            partial_path,
            remote_file: Some(remote_file),
            committed: false,
            local: local.to_string(),
            remote: remote.to_string(),
            overwrite_policy,
            keep_on_error: false,
        })
    }

    /// Reopens an existing partial left by a previous attempt so the upload
    /// continues at `start_offset` (issue #313). The caller is responsible for
    /// validating the partial against the local file before calling this.
    async fn begin_resume(
        client: &'a SftpClient<'a>,
        partial_path: String,
        start_offset: u64,
        local: &str,
        remote: &str,
        overwrite_policy: TransferOverwritePolicy,
    ) -> Result<Option<Self>, SftpError> {
        // Like local resume's O_NOFOLLOW, reject symlinks and special files
        // before opening for write. SFTP v3 has no atomic no-follow OPEN flag,
        // so this cannot eliminate concurrent pathname replacement races.
        let Ok(metadata) = client.sftp().symlink_metadata(&partial_path).await else {
            return Ok(None);
        };
        if !metadata.file_type().is_file() {
            return Ok(None);
        }
        let Some(actual_size) = metadata.size else {
            // Missing size is uncertainty, not evidence of a truncated partial.
            return Ok(None);
        };
        if actual_size != start_offset {
            // A confirmed mismatch cannot safely resume. Keep the diagnostic
            // if removal fails so the saved data remains discoverable.
            if let Err(err) = client.sftp().remove_file(&partial_path).await {
                tracing::warn!(
                    partial_remote_path = %partial_path,
                    error = %err,
                    "failed to delete size-mismatched upload partial"
                );
            }
            return Ok(None);
        }
        let mut remote_file = match client
            .sftp()
            .open_with_flags(&partial_path, OpenFlags::WRITE)
            .await
        {
            Ok(remote_file) => remote_file,
            Err(_) => {
                // The partial disappeared (or cannot be reopened). Restart
                // from scratch instead of allowing CREATE to synthesize a new
                // partial and seek to an offset that does not exist.
                return Ok(None);
            }
        };
        // Recheck the opened handle, not the pathname: the entry may have
        // changed since lstat. Fail closed when FSTAT cannot confirm its type
        // and size. Do not unlink a pathname that may now name another file.
        let Ok(metadata) = remote_file.metadata().await else {
            return Ok(None);
        };
        if !metadata.file_type().is_file() || metadata.size != Some(start_offset) {
            return Ok(None);
        }
        use tokio::io::AsyncSeekExt;
        remote_file
            .seek(std::io::SeekFrom::Start(start_offset))
            .await
            .map_err(|err| SftpError::UploadFailed {
                local: local.to_string(),
                remote: remote.to_string(),
                message: format!("failed to seek partial to the resume offset: {err}"),
            })?;
        Ok(Some(Self {
            client,
            partial_path,
            remote_file: Some(remote_file),
            committed: false,
            local: local.to_string(),
            remote: remote.to_string(),
            overwrite_policy,
            keep_on_error: true,
        }))
    }

    fn remote_file_mut(&mut self) -> Result<&mut RemoteFileHandle, SftpError> {
        self.remote_file
            .as_mut()
            .ok_or_else(|| SftpError::UploadFailed {
                local: self.local.clone(),
                remote: self.remote.clone(),
                message: "partial remote file handle missing before commit".to_string(),
            })
    }

    /// Marks the partial to survive ordinary error paths so a later attempt
    /// can resume from it (issue #313). Strict aborts (cancellation) still
    /// delete.
    fn mark_keep_on_error(&mut self) {
        self.keep_on_error = true;
    }

    fn client_timeout(&self) -> Duration {
        self.client.upload_request_timeout
    }

    async fn shutdown(&mut self) -> Result<(), SftpError> {
        if let Some(mut remote_file) = self.remote_file.take() {
            let request_timeout = self.client_timeout();
            let local = self.local.clone();
            let remote = self.remote.clone();
            let shutdown = async move {
                remote_file
                    .shutdown()
                    .await
                    .map_err(|err| SftpError::UploadFailed {
                        local,
                        remote,
                        message: err.to_string(),
                    })
            };
            // `File::shutdown` drains pending WRITE acks without a timeout in
            // the fork; a server that never acks would hang forever (issue
            // #306). Bound it like the other SFTP requests.
            match tokio::time::timeout(request_timeout, shutdown).await {
                Ok(result) => result?,
                Err(_) => {
                    return Err(SftpError::UploadFailed {
                        local: self.local.clone(),
                        remote: self.remote.clone(),
                        message: format!(
                            "timed out after {request_timeout:?} waiting for the server to acknowledge the final write (shutdown)"
                        ),
                    });
                }
            }
        }
        Ok(())
    }

    async fn finalize_rename(
        mut self,
        final_path: &str,
        local_metadata: Option<std::fs::Metadata>,
    ) -> Result<(), SftpError> {
        if let Err(err) = prepare_remote_finalize_destination(
            self.client,
            final_path,
            self.overwrite_policy,
            &self.local,
            &self.remote,
        )
        .await
        {
            if let Err(cleanup_error) = self.abort(true).await {
                tracing::warn!(
                    primary_error = %err,
                    cleanup_error = %cleanup_error,
                    partial_remote_path = %self.partial_path,
                    "failed to clean up a partial upload after destination preparation failure"
                );
            }
            return Err(err);
        }

        // OpenSSH implements regular-file SSH_FXP_RENAME via link()+unlink()
        // and refuses to replace an existing destination, so Replace relies on
        // the `posix-rename@openssh.com` extension for an atomic overwrite.
        // No delete is issued before the rename, so a failing rename can never
        // destroy the original file. When the server lacks the extension, the
        // rename only proceeds while the destination is absent — a
        // delete-then-rename fallback would risk destroying the original and
        // is therefore never issued. On rename failure the fully-transferred
        // partial is *preserved* so the user can recover it; the original
        // final file is untouched.
        let committed: Result<bool, SftpError> = match self.overwrite_policy {
            TransferOverwritePolicy::Replace => {
                match self
                    .client
                    .posix_rename(&self.partial_path, final_path)
                    .await
                {
                    Ok(true) => Ok(true),
                    Ok(false) => match remote_path_exists(self.client, final_path).await {
                        Ok(false) => self
                            .client
                            .rename(&self.partial_path, final_path)
                            .await
                            .map(|_| true),
                        Ok(true) => Ok(false),
                        Err(err) => Err(err),
                    },
                    Err(err) => Err(err),
                }
            }
            TransferOverwritePolicy::FailIfExists => self
                .client
                .rename(&self.partial_path, final_path)
                .await
                .map(|_| true),
        };
        match committed {
            Ok(true) => {
                self.committed = true;
                // Preserve the source file's mtime and permission bits on the
                // remote copy. Failures are logged but do not fail the transfer
                // (metadata is best-effort; scp/rsync expose the same caveat).
                if let Some(metadata) = local_metadata {
                    let mut attrs = FileAttributes::empty();
                    attrs.mtime = metadata.modified().ok().and_then(modified_secs);
                    attrs.atime = attrs.mtime;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        attrs.permissions = Some(metadata.permissions().mode() & 0o7777);
                    }
                    if let Err(err) = self.client.set_metadata(final_path, attrs).await {
                        tracing::warn!(
                            remote = %final_path,
                            error = %err,
                            "failed to preserve mtime/permissions on uploaded file"
                        );
                    }
                }
                Ok(())
            }
            Ok(false) => {
                let message = format!(
                    "upload was not committed: the existing destination file '{}' still exists and the new file is preserved at '{}': the server does not support the posix-rename@openssh.com extension, so an existing destination cannot be replaced atomically",
                    self.remote,
                    self.partial_path,
                );
                Err(SftpError::UploadFailed {
                    local: self.local.clone(),
                    remote: self.remote.clone(),
                    message,
                })
            }
            Err(err) => {
                let message = format!(
                    "could not finalize upload to destination file '{}'; partial file recovery path: '{}': {err}",
                    self.remote,
                    self.partial_path,
                );
                Err(SftpError::UploadFailed {
                    local: self.local.clone(),
                    remote: self.remote.clone(),
                    message,
                })
            }
        }
    }

    async fn abort(&mut self, strict: bool) -> Result<Option<SftpError>, SftpError> {
        if self.committed {
            return Ok(None);
        }

        // Bound abort cleanup so cancelling or timing out on a hung WRITE does
        // not stall for another full 2x upload_request_timeout (60s in prod).
        const ABORT_CLEANUP_TIMEOUT: Duration = Duration::from_secs(1);
        let cleanup_timeout = self.client_timeout().min(ABORT_CLEANUP_TIMEOUT);

        if let Some(mut remote_file) = self.remote_file.take() {
            let close = async move { remote_file.shutdown().await.map_err(|err| err.to_string()) };
            // Bound the close too: a hung WRITE ack would otherwise block the
            // cleanup path forever after a timeout/cancel (issue #306).
            match tokio::time::timeout(cleanup_timeout, close).await {
                Ok(Ok(())) => {}
                Ok(Err(message)) => {
                    tracing::warn!(
                        partial_remote_path = %self.partial_path,
                        error = %message,
                        "failed to close partial remote file during cleanup"
                    );
                }
                Err(_) => {
                    tracing::warn!(
                        partial_remote_path = %self.partial_path,
                        "closing the partial remote file timed out during cleanup"
                    );
                    // The SFTP channel is unresponsive; a subsequent remove_file
                    // on the same session would stall for another timeout.
                    return Ok(None);
                }
            }
        }

        let delete_timeout = cleanup_timeout;
        if self.keep_on_error && !strict {
            // A later attempt can continue this partial; keep it on disk for
            // ordinary errors (issue #313). Strict aborts (cancellation) still
            // delete.
            return Ok(None);
        }
        match tokio::time::timeout(delete_timeout, self.client.delete(&self.partial_path)).await {
            Ok(Ok(())) => Ok(None),
            Ok(Err(err)) if !strict => {
                tracing::warn!(
                    partial_remote_path = %self.partial_path,
                    error = %err,
                    "failed to delete partial remote file after transfer error"
                );
                Ok(Some(SftpError::CleanupFailed {
                    path: self.partial_path.clone(),
                    message: err.to_string(),
                }))
            }
            Ok(Err(err)) => Err(SftpError::CleanupFailed {
                path: self.partial_path.clone(),
                message: err.to_string(),
            }),
            Err(_) if !strict => {
                tracing::warn!(
                    partial_remote_path = %self.partial_path,
                    "deleting the partial remote file timed out during cleanup"
                );
                Ok(Some(SftpError::CleanupFailed {
                    path: self.partial_path.clone(),
                    message: format!("deleted timed out after {delete_timeout:?}"),
                }))
            }
            Err(_) => Err(SftpError::CleanupFailed {
                path: self.partial_path.clone(),
                message: format!("delete timed out after {delete_timeout:?}"),
            }),
        }
    }
}

struct PartialLocalTransfer {
    partial_path: PathBuf,
    local_file: Option<tokio::fs::File>,
    committed: bool,
    request_timeout: Duration,
    remote: String,
    local: String,
    overwrite_policy: TransferOverwritePolicy,
    /// Remote mtime/permissions to apply to the local final file, when available.
    remote_metadata: Option<FileAttributes>,
    /// When `true`, an error path must NOT delete the partial: a later attempt
    /// can resume it (issue #313). Cancellation always deletes.
    keep_on_error: bool,
}

impl PartialLocalTransfer {
    async fn begin(
        parent: &Path,
        remote: &str,
        local: &str,
        overwrite_policy: TransferOverwritePolicy,
        remote_metadata: Option<FileAttributes>,
    ) -> Result<Self, SftpError> {
        let (partial_path, local_file) = create_exclusive_local_partial(parent).await?;
        Ok(Self {
            partial_path,
            local_file: Some(local_file),
            committed: false,
            request_timeout: UPLOAD_REQUEST_TIMEOUT,
            remote: remote.to_string(),
            local: local.to_string(),
            overwrite_policy,
            remote_metadata,
            keep_on_error: false,
        })
    }

    /// Reopens an existing local partial left by a previous attempt so the
    /// download continues where it stopped (issue #313). The caller must
    /// validate the partial against the remote size before calling this.
    /// Returns `None` if the partial disappeared; the caller must restart the
    /// remote read at zero and create a fresh partial.
    async fn begin_resume(
        local_parent: &Path,
        remote: &str,
        local: &str,
        overwrite_policy: TransferOverwritePolicy,
        remote_metadata: Option<FileAttributes>,
    ) -> Result<Option<Self>, SftpError> {
        let partial_path =
            partial_local_path_for_suffix(local_parent, &resume_partial_suffix(local, remote));
        let local_file = match Self::open_local_partial_for_append(&partial_path).await {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(SftpError::DownloadFailed {
                    remote: remote.to_string(),
                    local: local.to_string(),
                    message: format!("failed to reopen local partial for resume: {err}"),
                });
            }
        };
        Ok(Some(Self {
            partial_path,
            local_file: Some(local_file),
            committed: false,
            request_timeout: UPLOAD_REQUEST_TIMEOUT,
            remote: remote.to_string(),
            local: local.to_string(),
            overwrite_policy,
            remote_metadata,
            keep_on_error: true,
        }))
    }

    fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    async fn open_local_partial_for_append(path: &Path) -> std::io::Result<tokio::fs::File> {
        let mut options = tokio::fs::OpenOptions::new();
        options.append(true);
        // Fresh downloads use create_new + O_NOFOLLOW, so an attacker cannot
        // seed a symlink before the first attempt. Resume must protect the
        // reopen path too; O_NOFOLLOW is Unix-only, and this client is only
        // built for Unix/macOS targets.
        #[cfg(unix)]
        {
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = options.open(path).await?;
        let metadata = file.metadata().await?;
        if !metadata.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "partial is not a regular file",
            ));
        }
        Ok(file)
    }

    /// Applies the captured remote mtime (and Unix permission bits) to the
    /// local final file. Failures are logged and do not fail the transfer.
    fn apply_remote_metadata(&self, final_path: &Path) {
        if let Some(metadata) = &self.remote_metadata {
            apply_downloaded_metadata(final_path, metadata);
        }
    }

    /// Clones the underlying file handle for out-of-band streaming writes
    /// (used by the pipelined download adapter). The clone shares the same
    /// OS-level file description, so writes are visible to the original
    /// handle; offsets are managed by the caller.
    async fn clone_file_for_write(&self) -> std::io::Result<tokio::fs::File> {
        let file = self
            .local_file
            .as_ref()
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "partial local file handle is unavailable",
                )
            })?
            .try_clone()
            .await?;
        Ok(file)
    }

    async fn finalize_rename(
        mut self,
        final_path: &Path,
        remote_file: &mut RemoteFileHandle,
    ) -> Result<(), SftpError> {
        self.local_file.take();

        // Always check for symlinks and existing files first. The final
        // no-replace rename below is still authoritative and closes the race
        // between this early diagnostic check and commit.
        if let Err(err) = prepare_local_finalize_destination(
            final_path,
            self.overwrite_policy,
            &self.remote,
            &self.local,
        )
        .await
        {
            return self.abort_preserving_error(err, remote_file).await;
        }

        match self.overwrite_policy {
            TransferOverwritePolicy::FailIfExists => {
                // Use the platform's exclusive rename primitive. Unlike a
                // metadata check followed by plain rename, this cannot replace
                // a destination created concurrently. It also works on filesystems
                // that reject hard links but support atomic rename.
                match rename_local_noreplace(&self.partial_path, final_path).await {
                    Ok(()) => {
                        self.committed = true;
                        self.apply_remote_metadata(final_path);
                        Ok(())
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                        let primary = SftpError::DownloadFailed {
                            remote: self.remote.clone(),
                            local: self.local.clone(),
                            message: TransferOverwritePolicy::destination_exists_message(
                                &final_path.display().to_string(),
                            ),
                        };
                        self.abort_preserving_error(primary, remote_file).await
                    }
                    Err(err) => {
                        let primary = SftpError::DownloadFailed {
                            remote: self.remote.clone(),
                            local: self.local.clone(),
                            message: err.to_string(),
                        };
                        self.abort_preserving_error(primary, remote_file).await
                    }
                }
            }
            TransferOverwritePolicy::Replace => {
                match tokio::fs::rename(&self.partial_path, final_path).await {
                    Ok(()) => {
                        self.committed = true;
                        self.apply_remote_metadata(final_path);
                        Ok(())
                    }
                    Err(err) => {
                        let primary = SftpError::DownloadFailed {
                            remote: self.remote.clone(),
                            local: self.local.clone(),
                            message: err.to_string(),
                        };
                        self.abort_preserving_error(primary, remote_file).await
                    }
                }
            }
        }
    }

    async fn abort_preserving_error(
        &mut self,
        primary: SftpError,
        remote_file: &mut RemoteFileHandle,
    ) -> Result<(), SftpError> {
        // Commit failures are ordinary errors, not cancellations: honor the
        // retention policy while still cleaning up fresh downloads.
        if let Ok(Some(cleanup_error)) | Err(cleanup_error) = self.abort(false, remote_file).await {
            tracing::warn!(
                primary_error = %primary,
                cleanup_error = %cleanup_error,
                local = %self.partial_path.display(),
                "failed to clean up a partial download after commit failure"
            );
        }
        Err(primary)
    }

    /// Aborts an in-progress local download: closes the local partial handle,
    /// best-effort closes `remote_file`, then deletes the partial path unless
    /// `keep_on_error` is set for a non-strict abort.
    ///
    /// Remote shutdown failures (including an already-closed handle after a
    /// failed pipelined read) are logged and ignored so local cleanup still
    /// runs. With `strict == false`, local delete failures become
    /// `Ok(Some(CleanupFailed))` instead of hard errors.
    async fn abort(
        &mut self,
        strict: bool,
        remote_file: &mut RemoteFileHandle,
    ) -> Result<Option<SftpError>, SftpError> {
        if self.committed {
            return Ok(None);
        }

        self.local_file.take();

        // Best-effort only: the SFTP session may already have torn down the
        // remote handle when `read_to_writer_pipelined` returned an error.
        let shutdown = async move { remote_file.shutdown().await };
        // Bound the close too: a hung CLOSE ack would otherwise block the
        // cleanup path forever after a timeout/cancel.
        match tokio::time::timeout(self.request_timeout, shutdown).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                tracing::warn!(
                    local = %self.partial_path.display(),
                    error = %err,
                    "failed to close remote file during download cleanup (continuing local cleanup)"
                );
            }
            Err(_) => {
                tracing::warn!(
                    local = %self.partial_path.display(),
                    "closing the remote file timed out during download cleanup"
                );
            }
        }

        if self.keep_on_error && !strict {
            // A later attempt can continue this partial; keep it on disk for
            // ordinary errors (issue #313). Strict aborts (cancellation) still
            // delete.
            return Ok(None);
        }

        match tokio::fs::remove_file(&self.partial_path).await {
            Ok(()) => Ok(None),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) if !strict => {
                tracing::warn!(
                    local = %self.partial_path.display(),
                    error = %err,
                    "failed to delete partial local file after transfer error"
                );
                Ok(Some(SftpError::CleanupFailed {
                    path: self.partial_path.display().to_string(),
                    message: err.to_string(),
                }))
            }
            Err(err) => Err(SftpError::CleanupFailed {
                path: self.partial_path.display().to_string(),
                message: err.to_string(),
            }),
        }
    }
}

#[cfg(test)]
#[allow(dead_code)]
impl<'a> SftpClient<'a> {
    async fn open_remote_for_test(&self, path: &str) -> Result<RemoteFileHandle, SftpError> {
        let path = normalize_remote_path(path)?;
        self.sftp()
            .open(&path)
            .await
            .map_err(|err| SftpError::DownloadFailed {
                remote: path.clone(),
                local: String::new(),
                message: err.to_string(),
            })
    }
}

/// Converts a stdout/systemtime mtime to the SFTP `u32` seconds representation.
fn modified_secs(modified: std::time::SystemTime) -> Option<u32> {
    use std::time::UNIX_EPOCH;
    modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| d.as_secs().try_into().ok())
}

fn apply_downloaded_metadata(final_path: &Path, metadata: &FileAttributes) {
    if metadata.atime.is_some() || metadata.mtime.is_some() {
        let mut times = std::fs::FileTimes::new();
        if let Some(atime) = metadata.atime.or(metadata.mtime) {
            times = times
                .set_accessed(std::time::UNIX_EPOCH + std::time::Duration::from_secs(atime as u64));
        }
        if let Some(mtime) = metadata.mtime {
            times = times
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime as u64));
        }

        match std::fs::File::open(final_path) {
            Ok(file) => {
                if let Err(err) = file.set_times(times) {
                    tracing::warn!(
                        local = %final_path.display(),
                        error = %err,
                        "failed to preserve timestamps on downloaded file"
                    );
                }
            }
            Err(err) => {
                tracing::warn!(
                    local = %final_path.display(),
                    error = %err,
                    "failed to open downloaded file to preserve timestamps"
                );
            }
        }
    }

    #[cfg(unix)]
    if let Some(permissions) = metadata.permissions {
        use std::os::unix::fs::PermissionsExt;

        // Apply zero as well: mode 0000 is a valid and intentional mode.
        let mode = permissions & 0o7777;
        if let Err(err) =
            std::fs::set_permissions(final_path, std::fs::Permissions::from_mode(mode))
        {
            tracing::warn!(
                local = %final_path.display(),
                error = %err,
                "failed to preserve permissions on downloaded file"
            );
        }
    }
}

/// Returns the parent directory of a remote path, or `None` for the root.
fn remote_parent_path(remote: &str) -> Option<String> {
    let normalized = normalize_remote_path(remote).ok()?;
    if normalized == "/" {
        return None;
    }
    let parent = normalized
        .rsplit_once('/')
        .map(|(dir, _)| if dir.is_empty() { "/" } else { dir })
        .unwrap_or("/");
    Some(parent.to_string())
}

async fn create_exclusive_remote_partial(
    client: &SftpClient<'_>,
    parent: &str,
    local: &str,
    remote: &str,
) -> Result<(String, RemoteFileHandle), SftpError> {
    // Verify the final remote parent exists before attempting create; a
    // missing parent is a real error rather than something to auto-create
    // (issue #658).
    if let Some(parent_path) = remote_parent_path(remote) {
        match client.sftp().metadata(&parent_path).await {
            Ok(_) => {}
            Err(err) if is_remote_no_such_file_error(&err) => {
                return Err(SftpError::UploadFailed {
                    local: local.to_string(),
                    remote: remote.to_string(),
                    message: format!("upload parent directory does not exist: {parent_path}"),
                });
            }
            Err(err) => {
                return Err(classify_sftp_client_error(err, &parent_path));
            }
        }
    }

    for _ in 0..MAX_PARTIAL_CREATE_ATTEMPTS {
        let suffix = random_partial_suffix()?;
        let partial_path = join_remote_path(parent, Path::new(&partial_file_name(&suffix)))?;
        match client
            .sftp()
            .open_with_flags(
                &partial_path,
                OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
            )
            .await
        {
            Ok(remote_file) => return Ok((partial_path, remote_file)),
            Err(err) if is_remote_file_exists_error(&err) => {
                // SSH_FX_FAILURE is generic: it may mean "the exclusive create
                // lost a race", but also permission or I/O problems. Confirm the path actually exists via
                // stat before retrying; otherwise propagate the real error.
                if remote_path_exists(client, &partial_path).await? {
                    continue;
                }
                return Err(SftpError::UploadFailed {
                    local: local.to_string(),
                    remote: remote.to_string(),
                    message: err.to_string(),
                });
            }
            Err(err) => {
                return Err(SftpError::UploadFailed {
                    local: local.to_string(),
                    remote: remote.to_string(),
                    message: err.to_string(),
                });
            }
        }
    }

    Err(SftpError::UploadFailed {
        local: local.to_string(),
        remote: remote.to_string(),
        message: format!(
            "failed to create exclusive partial file after {MAX_PARTIAL_CREATE_ATTEMPTS} attempts"
        ),
    })
}

/// Maximum buffer size used while comparing the complete saved prefix.
const RESUME_VERIFICATION_BYTES: u64 = 64 * 1024;

/// Returns the byte offset to continue a previous download attempt from, when
/// a leftover local partial for this `(local, remote)` pair exists, is a
/// strict prefix of the remote file, and all saved bytes match the current
/// remote content (issue #313, #655). `None` starts from scratch.
/// The supplied download handle must be positioned at offset zero.
///
/// Checking S saved bytes reads S remote bytes before downloading R-S remaining
/// bytes, for R bytes total. This saves local writes rather than bandwidth.
/// Size/mtime alone cannot prove content identity. Reusing the download handle
/// prevents mixing files when the remote pathname is replaced; concurrent
/// in-place writes to that open file still have no snapshot guarantee.
async fn find_resumable_download_offset(
    verification_file: &mut RemoteFileHandle,
    local_parent: &Path,
    remote_size: u64,
    local: &str,
    remote: &str,
) -> Option<u64> {
    let partial_path =
        partial_local_path_for_suffix(local_parent, &resume_partial_suffix(local, remote));
    let metadata = tokio::fs::symlink_metadata(&partial_path).await.ok()?;
    let size = metadata.len();
    if !metadata.is_file() || size == 0 || size >= remote_size {
        return None;
    }

    // Verify the entire saved prefix on the download handle. The caller seeks
    // to the selected resume offset (or zero on rejection) before copying.
    let mut partial_file = tokio::fs::File::open(&partial_path).await.ok()?;
    let mut remote_prefix = vec![0u8; RESUME_VERIFICATION_BYTES as usize];
    let mut partial_prefix = vec![0u8; RESUME_VERIFICATION_BYTES as usize];
    let mut remaining = size;
    use tokio::io::AsyncReadExt;
    while remaining > 0 {
        let verify_len = remaining.min(RESUME_VERIFICATION_BYTES) as usize;
        if let Err(error) = verification_file
            .read_exact(&mut remote_prefix[..verify_len])
            .await
        {
            tracing::debug!(%error, "remote resume verification read failed; retaining saved partial");
            return None;
        }
        if let Err(error) = partial_file
            .read_exact(&mut partial_prefix[..verify_len])
            .await
        {
            tracing::debug!(%error, "local resume verification read failed; retaining saved partial");
            return None;
        }
        if remote_prefix[..verify_len] != partial_prefix[..verify_len] {
            drop(partial_file);
            let _ = tokio::fs::remove_file(&partial_path).await;
            return None;
        }
        remaining -= verify_len as u64;
    }
    Some(size)
}

async fn create_exclusive_local_partial(
    parent: &Path,
) -> Result<(PathBuf, tokio::fs::File), SftpError> {
    for _ in 0..MAX_PARTIAL_CREATE_ATTEMPTS {
        let suffix = random_partial_suffix()?;
        let partial_path = partial_local_path_for_suffix(parent, &suffix);
        match open_exclusive_local_file(&partial_path).await {
            Ok(file) => return Ok((partial_path, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(SftpError::DownloadFailed {
                    remote: String::new(),
                    local: parent.display().to_string(),
                    message: err.to_string(),
                });
            }
        }
    }

    Err(SftpError::DownloadFailed {
        remote: String::new(),
        local: parent.display().to_string(),
        message: format!(
            "failed to create exclusive partial file after {MAX_PARTIAL_CREATE_ATTEMPTS} attempts"
        ),
    })
}

async fn open_exclusive_local_file(path: &Path) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path).await
}

async fn rename_local_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let from = from.to_path_buf();
    let to = to.to_path_buf();
    tokio::task::spawn_blocking(move || rename_local_noreplace_blocking(&from, &to))
        .await
        .map_err(io::Error::other)?
}

#[cfg(target_os = "linux")]
fn rename_local_noreplace_blocking(from: &Path, to: &Path) -> io::Result<()> {
    let from = path_to_c_string(from)?;
    let to = path_to_c_string(to)?;
    // SAFETY: both pointers come from live CStrings and remain valid for the
    // duration of this call. AT_FDCWD makes both paths relative to the process
    // working directory when they are not absolute.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
fn rename_local_noreplace_blocking(from: &Path, to: &Path) -> io::Result<()> {
    let from = path_to_c_string(from)?;
    let to = path_to_c_string(to)?;
    // SAFETY: both pointers come from live CStrings and remain valid for the
    // duration of this call. RENAME_EXCL makes destination creation exclusive.
    let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn rename_local_noreplace_blocking(_from: &Path, _to: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "atomic no-replace rename is unavailable on this platform",
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn path_to_c_string(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "file path contains an embedded null byte",
        )
    })
}

async fn prepare_remote_finalize_destination(
    client: &SftpClient<'_>,
    final_path: &str,
    overwrite_policy: TransferOverwritePolicy,
    local: &str,
    remote: &str,
) -> Result<(), SftpError> {
    // Fail fast when the destination is a directory: a rename onto it would
    // fail only after the full upload, and would have been unrecoverable under
    // the old delete+rename flow. Here it is a cheap upfront check.
    match client.sftp().metadata(final_path).await {
        Ok(metadata) if metadata.file_type().is_dir() => match overwrite_policy {
            TransferOverwritePolicy::Replace => Err(SftpError::UploadFailed {
                local: local.to_string(),
                remote: remote.to_string(),
                message: format!(
                    "destination '{final_path}' is a directory and cannot be replaced by a file"
                ),
            }),
            TransferOverwritePolicy::FailIfExists => Err(SftpError::UploadFailed {
                local: local.to_string(),
                remote: remote.to_string(),
                message: TransferOverwritePolicy::destination_exists_message(final_path),
            }),
        },
        // Destination does not exist yet or is a regular file: rename will
        // create or atomically replace it.
        Ok(_) => {
            if matches!(overwrite_policy, TransferOverwritePolicy::FailIfExists)
                && remote_path_exists(client, final_path).await?
            {
                return Err(SftpError::UploadFailed {
                    local: local.to_string(),
                    remote: remote.to_string(),
                    message: TransferOverwritePolicy::destination_exists_message(final_path),
                });
            }
            Ok(())
        }
        // `SSH_FX_NO_SUCH_FILE` → the destination does not exist yet; rename
        // will create it. Any other stat failure (network error, timeout,
        // permissions) is a real error and must not be misread as "missing" —
        // doing so could let FailIfExists overwrite an existing file.
        Err(err) if is_remote_no_such_file_error(&err) => Ok(()),
        Err(err) => Err(SftpError::StatFailed {
            path: final_path.to_string(),
            message: err.to_string(),
        }),
    }
}

async fn prepare_local_finalize_destination(
    final_path: &Path,
    overwrite_policy: TransferOverwritePolicy,
    remote: &str,
    local: &str,
) -> Result<(), SftpError> {
    match tokio::fs::symlink_metadata(final_path).await {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(SftpError::DownloadFailed {
            remote: remote.to_string(),
            local: local.to_string(),
            message: format!(
                "destination '{}' is a symlink and cannot be replaced safely",
                final_path.display()
            ),
        }),
        Ok(metadata) if metadata.is_dir() => Err(SftpError::DownloadFailed {
            remote: remote.to_string(),
            local: local.to_string(),
            message: format!(
                "destination '{}' is a directory and cannot be replaced by a file",
                final_path.display()
            ),
        }),
        Ok(_) => match overwrite_policy {
            TransferOverwritePolicy::FailIfExists => Err(SftpError::DownloadFailed {
                remote: remote.to_string(),
                local: local.to_string(),
                message: TransferOverwritePolicy::destination_exists_message(
                    &final_path.display().to_string(),
                ),
            }),
            TransferOverwritePolicy::Replace => Ok(()),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(SftpError::DownloadFailed {
            remote: remote.to_string(),
            local: local.to_string(),
            message: err.to_string(),
        }),
    }
}

async fn remote_path_exists(client: &SftpClient<'_>, path: &str) -> Result<bool, SftpError> {
    match client.sftp().metadata(path).await {
        Ok(_) => Ok(true),
        Err(err) if is_remote_no_such_file_error(&err) => Ok(false),
        Err(err) => Err(classify_sftp_client_error(err, path)),
    }
}

/// Classifies a raw russh-sftp client error into a typed [`SftpError`].
///
/// SFTP `Status` packets map to [`SftpError::RemoteStatus`] using the
/// protocol-defined `status_code`; timeouts map to [`SftpError::Timeout`];
/// anything else is preserved as a generic error with a message.
fn classify_sftp_client_error(err: SftpClientError, path: &str) -> SftpError {
    match err {
        SftpClientError::Status(status) => SftpError::RemoteStatus {
            code: RemoteStatusCode::from_raw(status.status_code as u32),
            path: path.to_string(),
        },
        SftpClientError::Timeout => SftpError::Timeout {
            path: path.to_string(),
        },
        // Protocol violations (unexpected packet / unexpected behavior) are
        // typed as SSH_FX_BAD_MESSAGE rather than a generic error so
        // is_non_retryable_error can classify them as non-retryable without
        // string matching.
        SftpClientError::UnexpectedBehavior(message) => {
            if is_connection_lost_message(&message) {
                SftpError::Other(anyhow::anyhow!("SFTP error for '{path}': {message}"))
            } else {
                SftpError::RemoteStatus {
                    code: RemoteStatusCode::BadMessage,
                    path: format!("{path}: {message}"),
                }
            }
        }
        SftpClientError::UnexpectedPacket => SftpError::RemoteStatus {
            code: RemoteStatusCode::BadMessage,
            path: path.to_string(),
        },
        SftpClientError::DirectoryListingEntriesExceeded { max_entries } => {
            SftpError::DirectoryListingLimitExceeded {
                path: path.to_string(),
                message: format!("directory listing exceeds {max_entries} entries"),
            }
        }
        SftpClientError::DirectoryListingMetadataBytesExceeded { max_metadata_bytes } => {
            SftpError::DirectoryListingLimitExceeded {
                path: path.to_string(),
                message: format!(
                    "directory listing exceeds {} bytes of retained entry metadata",
                    max_metadata_bytes
                ),
            }
        }
        // Local I/O errors (timeouts, interrupted reads) are retryable.
        SftpClientError::IO(message) | SftpClientError::Limited(message) => {
            SftpError::Other(anyhow::anyhow!("SFTP error for '{path}': {message}"))
        }
    }
}

/// Extracts the typed SFTP status code from a russh-sftp client error.
///
/// Uses the protocol-defined numeric `status_code` (SSH_FX_*) rather than the
/// free-form, server-localized `error_message` text. OpenSSH reports most
/// conditions generically as `SSH_FX_FAILURE` with message `"Failure"`, and
/// localized appliances return translated messages, so text matching is
/// unreliable (issue #308).
fn remote_status_code(err: &SftpClientError) -> Option<RemoteStatusCode> {
    match err {
        SftpClientError::Status(status) => {
            Some(RemoteStatusCode::from_raw(status.status_code as u32))
        }
        // A locally-generated status (timeout / connection lost) may surface as
        // `Timeout` or an unexpected-behavior string instead of a Status packet.
        _ => None,
    }
}

/// Returns `true` when `err` is a typed SFTP `SSH_FX_NO_SUCH_FILE` status.
fn is_remote_no_such_file_error(err: &SftpClientError) -> bool {
    matches!(remote_status_code(err), Some(RemoteStatusCode::NoSuchFile))
}

/// Returns `true` when `err` is a typed SFTP status that *might* mean the open
/// with `SSH_FX_EXCLUDE` failed because the partial path already exists.
///
/// Only `SSH_FX_FAILURE` is treated as a candidate: OpenSSH reports the
/// exclusive-create race with `SSH_FX_FAILURE`, while `SSH_FX_PERMISSION_DENIED`
/// more often indicates a real permissions problem (quota, read-only FS) that
/// retrying would never fix. Callers must still confirm the path exists via
/// `stat` before treating a failure as "already exists".
fn is_remote_file_exists_error(err: &SftpClientError) -> bool {
    matches!(remote_status_code(err), Some(RemoteStatusCode::Failure))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::{self, ErrorKind};
    use std::net::SocketAddr;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use std::time::{Duration, Instant};

    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_util::sync::CancellationToken;

    use super::{
        append_cleanup_context, apply_downloaded_metadata, classify_sftp_client_error,
        create_exclusive_local_partial, download_pipelined_to_writer,
        find_resumable_download_offset, is_remote_file_exists_error, is_remote_no_such_file_error,
        open_exclusive_local_file, partial_file_name, partial_local_path_for_suffix,
        pipeline_depth_for_chunk_budget, prepare_local_finalize_destination, random_partial_suffix,
        remote_status_code, rename_local_noreplace, resume_partial_suffix, upload_from_reader,
        DownloadFlowError, PartialLocalTransfer, PartialRemoteTransfer, PipelinableTransferWriter,
        SftpClient,
    };
    use crate::config::DEFAULT_TRANSFER_CHUNK_SIZE_BYTES;
    use crate::error::{AuthError, RemoteStatusCode, SftpError};
    use crate::sftp::test_server::{
        list_partial_paths, TestSftpServer, KEYBOARD_INTERACTIVE_SECRET,
    };
    use crate::sftp::tree::walk_remote_directory;
    use crate::transfer::TransferOverwritePolicy;
    use russh_sftp::client::error::Error as SftpClientError;

    struct AcceptAllPromptProxy;
    impl crate::ssh::HostKeyPrompt for AcceptAllPromptProxy {
        fn prompt_unknown_host(&self, _: &str, _: u16, _: &str) -> bool {
            true
        }
    }

    struct FailOnRead {
        fail_after_successful_reads: usize,
        reads: usize,
    }

    impl FailOnRead {
        fn new(fail_after_successful_reads: usize) -> Self {
            Self {
                fail_after_successful_reads,
                reads: 0,
            }
        }
    }

    impl tokio::io::AsyncRead for FailOnRead {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if self.reads >= self.fail_after_successful_reads {
                return Poll::Ready(Err(io::Error::other("simulated local read failure")));
            }
            self.reads += 1;
            let data = b"partial-chunk";
            let len = data.len().min(buf.remaining());
            buf.put_slice(&data[..len]);
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn download_local_write_failure_cleans_up_local_partial() {
        // Issue #839 F40: exercise production `download_cancellable` error->abort
        // wiring directly instead of manually calling `partial.abort(...)`.
        let server = TestSftpServer::start().await;
        let payload = vec![0x41u8; 1024];
        server
            .write_remote_file("/download/file.txt", &payload)
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session).with_fail_next_local_download_write();
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.txt");

        let err = client
            .download_cancellable(
                "/download/file.txt",
                &local_path,
                DEFAULT_TRANSFER_CHUNK_SIZE_BYTES,
                8,
                TransferOverwritePolicy::Replace,
                CancellationToken::new(),
                |_| {},
            )
            .await
            .expect_err("injected local write failure must fail download_cancellable");

        assert!(
            matches!(err, SftpError::DownloadFailed { .. }),
            "expected DownloadFailed, got {err:?}"
        );
        assert!(
            !local_path.exists(),
            "final destination must not be created after write failure"
        );
        assert!(
            list_partial_paths(local_dir.path()).is_empty(),
            "production error handler must remove partial files: {:?}",
            list_partial_paths(local_dir.path())
        );
    }

    #[tokio::test]
    async fn pipelinable_writer_missing_file_returns_error() {
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("writer-partial");
        let writer_file = tokio::fs::File::create(&local_path).await.unwrap();
        let mut noop_progress = |_| {};
        let mut writer = PipelinableTransferWriter::new(
            writer_file,
            CancellationToken::new(),
            &mut noop_progress,
        );
        writer.file = None;

        let err = writer
            .write_all(b"payload")
            .await
            .expect_err("a missing partial handle must fail instead of hanging");

        assert!(
            err.to_string().contains("partial file handle missing"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn pipelinable_writer_rejects_new_write_after_cancellation() {
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("writer-cancelled");
        let writer_file = tokio::fs::File::create(&local_path).await.unwrap();
        let cancellation = CancellationToken::new();
        let progress_calls = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let progress_calls_in_callback = Arc::clone(&progress_calls);
        let mut on_progress = move |_| {
            progress_calls_in_callback.fetch_add(1, Ordering::Relaxed);
        };
        let mut writer =
            PipelinableTransferWriter::new(writer_file, cancellation.clone(), &mut on_progress);
        cancellation.cancel();

        let err = writer
            .write_all(b"payload")
            .await
            .expect_err("a cancelled writer must reject new write buffers");

        assert!(writer.cancelled);
        assert!(
            err.to_string().contains("transfer was cancelled"),
            "unexpected error: {err}"
        );
        assert_eq!(progress_calls.load(Ordering::Relaxed), 0);
        assert_eq!(writer.transferred, 0);
        assert_eq!(tokio::fs::read(&local_path).await.unwrap(), b"");
    }

    #[tokio::test]
    async fn download_cancellable_clamps_zero_pipeline_depth_and_succeeds() {
        // Issue #839 F47: production `download_cancellable` clamps pipeline_depth=0
        // to the minimum valid depth instead of failing.
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/download/clamped.txt", b"clamped-payload")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("clamped.txt");

        client
            .download_cancellable(
                "/download/clamped.txt",
                &local_path,
                DEFAULT_TRANSFER_CHUNK_SIZE_BYTES,
                0,
                TransferOverwritePolicy::Replace,
                CancellationToken::new(),
                |_| {},
            )
            .await
            .expect("production download_cancellable must clamp depth 0 and succeed");

        assert_eq!(
            tokio::fs::read(&local_path).await.unwrap(),
            b"clamped-payload"
        );
        assert!(list_partial_paths(local_dir.path()).is_empty());
    }

    #[tokio::test]
    async fn russh_sftp_dependency_contract_rejects_zero_pipeline_depth() {
        // Dependency API contract (separate from production clamping tested above):
        // low-level `download_pipelined_to_writer` rejects depth 0 directly.
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/download/file.txt", b"payload")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.txt");

        let mut remote_file = client
            .open_remote_for_test("/download/file.txt")
            .await
            .expect("remote file should open");
        let mut partial = PartialLocalTransfer::begin(
            local_dir.path(),
            "/download/file.txt",
            &local_path.display().to_string(),
            TransferOverwritePolicy::default(),
            None,
        )
        .await
        .unwrap();

        let writer_file = partial
            .clone_file_for_write()
            .await
            .expect("partial file should clone");
        let mut noop_progress = |_| {};
        let mut writer = PipelinableTransferWriter::new(
            writer_file,
            CancellationToken::new(),
            &mut noop_progress,
        );
        let result = download_pipelined_to_writer(&mut remote_file, &mut writer, 0).await;
        assert!(
            matches!(result, Err(DownloadFlowError::Write(_))),
            "depth 0 should be rejected by low-level dependency API: {result:?}"
        );

        if let Some(pending) = writer.pending_write.take() {
            drop(pending);
        }
        if let Some(file) = writer.file.take() {
            drop(file);
        }
        let _ = partial.abort(false, &mut remote_file).await;
        assert!(list_partial_paths(local_dir.path()).is_empty());
    }

    #[tokio::test]
    async fn download_permission_denied_returns_permission_denied() {
        let server = TestSftpServer::start().await;
        let path = server.root.join("download/secure.txt");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"secret").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        let err = client
            .download("/download/secure.txt", &std::env::temp_dir().join("x"))
            .await
            .unwrap_err();

        assert!(matches!(err, SftpError::DownloadFailed { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn download_rename_failure_cleans_up_local_partial() {
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/download/file.txt", b"payload")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.txt");
        tokio::fs::create_dir(&local_path).await.unwrap();

        let err = client
            .download("/download/file.txt", &local_path)
            .await
            .unwrap_err();
        assert!(matches!(err, SftpError::DownloadFailed { .. }));
        assert!(list_partial_paths(local_dir.path()).is_empty(), "{err:?}");
    }

    #[tokio::test]
    async fn download_commit_precheck_failure_respects_partial_retention() {
        let server = TestSftpServer::start().await;
        let remote = "/download/file.bin";
        let payload = b"AAAABBBBCCCC";
        server.write_remote_file(remote, payload).await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        for resumed in [false, true] {
            for policy in [
                TransferOverwritePolicy::Replace,
                TransferOverwritePolicy::FailIfExists,
            ] {
                let local_dir = tempfile::tempdir().unwrap();
                let local_path = local_dir.path().join("file.bin");
                let partial_path = partial_local_path_for_suffix(
                    local_dir.path(),
                    &resume_partial_suffix(&local_path.display().to_string(), remote),
                );
                if resumed {
                    tokio::fs::write(&partial_path, &payload[..4])
                        .await
                        .unwrap();
                }
                match policy {
                    TransferOverwritePolicy::Replace => {
                        tokio::fs::create_dir(&local_path).await.unwrap();
                    }
                    TransferOverwritePolicy::FailIfExists => {
                        tokio::fs::write(&local_path, b"original").await.unwrap();
                    }
                }

                let mut transferred = 0;
                let err = client
                    .download_cancellable(
                        remote,
                        &local_path,
                        DEFAULT_TRANSFER_CHUNK_SIZE_BYTES,
                        1,
                        policy,
                        CancellationToken::new(),
                        |bytes| transferred = bytes,
                    )
                    .await
                    .unwrap_err();

                // All remaining bytes were written before the commit failed.
                assert_eq!(transferred, if resumed { 8 } else { 12 });
                let SftpError::DownloadFailed { message, .. } = err else {
                    panic!("unexpected error: {err:?}");
                };
                match policy {
                    TransferOverwritePolicy::Replace => {
                        assert!(message.contains("is a directory"), "{message}");
                        assert!(local_path.is_dir());
                    }
                    TransferOverwritePolicy::FailIfExists => {
                        assert!(message.contains("already exists and overwrite is disabled"));
                        assert_eq!(tokio::fs::read(&local_path).await.unwrap(), b"original");
                    }
                }
                if resumed {
                    assert_eq!(tokio::fs::read(&partial_path).await.unwrap(), payload);
                    assert_eq!(list_partial_paths(local_dir.path()), vec![partial_path]);
                } else {
                    assert!(list_partial_paths(local_dir.path()).is_empty());
                }
            }
        }
    }

    #[tokio::test]
    async fn download_rename_failure_respects_partial_retention() {
        let server = TestSftpServer::start().await;
        let remote = "/download/file.bin";
        let payload = b"AAAABBBBCCCC";
        server.write_remote_file(remote, payload).await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        for resumed in [false, true] {
            for policy in [
                TransferOverwritePolicy::Replace,
                TransferOverwritePolicy::FailIfExists,
            ] {
                let local_dir = tempfile::tempdir().unwrap();
                // A missing destination parent passes the precheck but makes
                // the rename fail, without depending on permissions or races.
                let local_path = local_dir.path().join("missing/file.bin");
                let local = local_path.display().to_string();
                let mut partial = if resumed {
                    let path = partial_local_path_for_suffix(
                        local_dir.path(),
                        &resume_partial_suffix(&local, remote),
                    );
                    tokio::fs::write(path, &payload[..4]).await.unwrap();
                    PartialLocalTransfer::begin_resume(
                        local_dir.path(),
                        remote,
                        &local,
                        policy,
                        None,
                    )
                    .await
                    .unwrap()
                    .unwrap()
                } else {
                    PartialLocalTransfer::begin(local_dir.path(), remote, &local, policy, None)
                        .await
                        .unwrap()
                };
                let partial_path = partial.partial_path.clone();
                let file = partial.local_file.as_mut().unwrap();
                file.write_all(if resumed { &payload[4..] } else { payload })
                    .await
                    .unwrap();
                file.flush().await.unwrap();
                prepare_local_finalize_destination(&local_path, policy, remote, &local)
                    .await
                    .unwrap();
                let mut remote_file = client.open_remote_for_test(remote).await.unwrap();

                let err = partial
                    .finalize_rename(&local_path, &mut remote_file)
                    .await
                    .unwrap_err();

                assert!(matches!(err, SftpError::DownloadFailed { .. }), "{err:?}");
                assert!(!local_path.exists());
                if resumed {
                    assert_eq!(tokio::fs::read(&partial_path).await.unwrap(), payload);
                    assert_eq!(list_partial_paths(local_dir.path()), vec![partial_path]);
                } else {
                    assert!(list_partial_paths(local_dir.path()).is_empty());
                }
            }
        }
    }

    #[tokio::test]
    async fn download_strict_abort_still_deletes_resumed_partial() {
        let server = TestSftpServer::start().await;
        let remote = "/download/file.bin";
        server.write_remote_file(remote, b"AAAABBBBCCCC").await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.bin");
        let local = local_path.display().to_string();
        let partial_path =
            partial_local_path_for_suffix(local_dir.path(), &resume_partial_suffix(&local, remote));
        tokio::fs::write(&partial_path, b"AAAA").await.unwrap();
        let mut partial = PartialLocalTransfer::begin_resume(
            local_dir.path(),
            remote,
            &local,
            TransferOverwritePolicy::Replace,
            None,
        )
        .await
        .unwrap()
        .unwrap();
        let mut remote_file = client.open_remote_for_test(remote).await.unwrap();

        assert!(partial
            .abort(true, &mut remote_file)
            .await
            .unwrap()
            .is_none());
        assert!(!partial_path.exists());
        assert!(list_partial_paths(local_dir.path()).is_empty());
        assert!(!local_path.exists());
    }

    #[test]
    fn pipeline_depth_for_chunk_budget_scales_with_smaller_chunks() {
        // Given/When/Then: default chunk keeps full depth
        assert_eq!(
            pipeline_depth_for_chunk_budget(64, DEFAULT_TRANSFER_CHUNK_SIZE_BYTES),
            64
        );
        // Smaller chunk reduces depth so depth×packet ≈ depth×chunk budget
        assert_eq!(
            pipeline_depth_for_chunk_budget(64, DEFAULT_TRANSFER_CHUNK_SIZE_BYTES / 4),
            16
        );
        // Never drops below 1
        assert_eq!(pipeline_depth_for_chunk_budget(64, 1), 1);
        // Larger chunk does not raise depth above the requested value
        assert_eq!(
            pipeline_depth_for_chunk_budget(8, DEFAULT_TRANSFER_CHUNK_SIZE_BYTES * 4),
            8
        );
    }

    #[tokio::test]
    async fn pipelined_download_cancel_midway_stops_and_cleans_up() {
        // Given: a remote file large enough to span many pipeline chunks
        let server = TestSftpServer::start().await;
        let payload = vec![0x3C_u8; 16 * 1024 * 1024];
        server
            .write_remote_file("/download/cancel.bin", &payload)
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("cancel.bin");
        let cancellation = CancellationToken::new();
        let last_progress = Arc::new(std::sync::atomic::AtomicU64::new(0));

        // When: the transfer is cancelled partway (after the first reported
        // progress), the pipelined writer surfaces the cancellation
        let err = client
            .download_cancellable(
                "/download/cancel.bin",
                &local_path,
                262_144,
                64,
                TransferOverwritePolicy::Replace,
                cancellation.clone(),
                {
                    let cancellation = cancellation.clone();
                    let last_progress = Arc::clone(&last_progress);
                    move |transferred| {
                        last_progress.store(transferred, Ordering::Relaxed);
                        if transferred >= 1024 * 1024 {
                            cancellation.cancel();
                        }
                    }
                },
            )
            .await
            .unwrap_err();

        // Then: the download is cancelled and the partial file is removed
        assert!(matches!(err, SftpError::Cancelled), "got {err:?}");
        assert!(
            !local_path.exists(),
            "final local file must not exist after cancel"
        );
        assert!(
            list_partial_paths(local_dir.path()).is_empty(),
            "partial local files must be cleaned up after cancel: {:?}",
            list_partial_paths(local_dir.path())
        );
        // Progress reported only committed local bytes (>= cancel threshold).
        assert!(
            last_progress.load(Ordering::Relaxed) >= 1024 * 1024,
            "cancel path must finish in-flight writes before rejecting"
        );
    }

    #[tokio::test]
    async fn pipelined_download_depth1_completes_without_deadlock() {
        // Given: a multi-chunk remote file and pipeline depth 1 (serial READs)
        let server = TestSftpServer::start().await;
        let payload = vec![0x5A_u8; 768 * 1024];
        server
            .write_remote_file("/download/depth1.bin", &payload)
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("depth1.bin");

        // When: the file is downloaded with depth 1
        client
            .download_cancellable(
                "/download/depth1.bin",
                &local_path,
                262_144,
                1,
                TransferOverwritePolicy::Replace,
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();

        // Then: the transfer completes (no hang) and bytes match
        let local_bytes = tokio::fs::read(&local_path).await.unwrap();
        assert_eq!(local_bytes, payload);
        assert!(list_partial_paths(local_dir.path()).is_empty());
    }

    #[tokio::test]
    async fn pipelined_upload_cancel_midway_stops_and_cleans_up() {
        // Given: a local file large enough to span many pipeline chunks
        let server = TestSftpServer::start().await;
        let session = server
            .connect_session_to_with_upload_pipeline_depth(server.addr.port(), 1)
            .await;
        assert_eq!(session.upload_pipeline_depth(), 1);
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let payload = vec![0x7E_u8; 16 * 1024 * 1024];
        let local_path = local_dir.path().join("cancel.bin");
        tokio::fs::write(&local_path, &payload).await.unwrap();
        let cancellation = CancellationToken::new();
        let last_progress = Arc::new(std::sync::atomic::AtomicU64::new(0));

        // When: the transfer is cancelled partway (after the first reported
        // progress), the pipelined reader surfaces the cancellation
        let err = client
            .upload_cancellable(
                &local_path,
                "/upload/cancel.bin",
                262_144,
                TransferOverwritePolicy::Replace,
                cancellation.clone(),
                {
                    let cancellation = cancellation.clone();
                    let last_progress = Arc::clone(&last_progress);
                    move |transferred| {
                        last_progress.store(transferred, Ordering::Relaxed);
                        if transferred >= 1024 * 1024 {
                            cancellation.cancel();
                        }
                    }
                },
            )
            .await
            .unwrap_err();

        // Then: the upload is cancelled and the partial file is removed
        assert!(matches!(err, SftpError::Cancelled), "got {err:?}");
        assert!(
            !server.remote_file_exists("/upload/cancel.bin"),
            "final remote file must not exist after cancel"
        );
        assert!(
            server.remote_partial_paths().is_empty(),
            "partial remote files must be cleaned up after cancel: {:?}",
            server.remote_partial_paths()
        );
        // Progress reached the cancellation threshold before the next check.
        assert!(
            last_progress.load(Ordering::Relaxed) >= 1024 * 1024,
            "cancel path must have reported progress before rejecting"
        );
    }

    #[tokio::test]
    async fn pipelined_upload_depth1_completes_without_deadlock() {
        // Given: a local file spanning many chunks and pipeline depth 1
        let server = TestSftpServer::start().await;
        let session = server
            .connect_session_to_with_upload_pipeline_depth(server.addr.port(), 1)
            .await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let payload = vec![0x3D_u8; 768 * 1024];
        let local_path = local_dir.path().join("depth1.bin");
        tokio::fs::write(&local_path, &payload).await.unwrap();
        let progress = Arc::new(std::sync::Mutex::new(Vec::new()));
        let progress_values = Arc::clone(&progress);

        // When: the file is uploaded with depth 1
        client
            .upload_cancellable(
                &local_path,
                "/upload/depth1.bin",
                262_144,
                TransferOverwritePolicy::Replace,
                CancellationToken::new(),
                move |transferred| {
                    progress_values.lock().unwrap().push(transferred);
                },
            )
            .await
            .unwrap();

        // Then: the transfer completes (no hang) and remote bytes match exactly (issue #839 F16)
        let remote_size = client.remote_file_size("/upload/depth1.bin").await.unwrap();
        assert_eq!(remote_size, payload.len() as u64);
        assert_eq!(
            tokio::fs::read(server.root.join("upload/depth1.bin"))
                .await
                .unwrap(),
            payload
        );
        assert_eq!(
            *progress.lock().unwrap(),
            vec![262_144, 524_288, 786_432],
            "progress must remain conservative until shutdown acknowledges the final packet"
        );
        assert!(server.remote_partial_paths().is_empty());
    }

    #[tokio::test]
    async fn pipelined_upload_reports_total_progress() {
        // Given: a small local file on the test SFTP server
        let server = TestSftpServer::start().await;
        server.create_remote_dir("/metadata").await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let payload = b"pipelined upload progress payload".to_vec();
        let local_path = local_dir.path().join("progress.bin");
        tokio::fs::write(&local_path, &payload).await.unwrap();

        // When: the file is uploaded with pipelined writes and progress tracking
        let progress = Arc::new(std::sync::Mutex::new(Vec::new()));
        let progress_values = Arc::clone(&progress);
        client
            .upload_cancellable(
                &local_path,
                "/upload/progress.bin",
                262_144,
                TransferOverwritePolicy::Replace,
                CancellationToken::new(),
                move |transferred| {
                    progress_values.lock().unwrap().push(transferred);
                },
            )
            .await
            .unwrap();

        // Then: the final progress value equals the full file size
        assert_eq!(*progress.lock().unwrap(), vec![payload.len() as u64]);
        assert!(server.remote_partial_paths().is_empty());
    }

    #[tokio::test]
    async fn upload_cancel_after_final_progress_preserves_cancelled_result() {
        for fail_cleanup in [false, true] {
            let server = TestSftpServer::start().await;
            let remote_path = "/upload/cancel-after-upload.txt";
            let original = b"existing destination";
            server.write_remote_file(remote_path, original).await;
            let session = server.connect_session().await;
            let client = SftpClient::new(&session);
            let local_dir = tempfile::tempdir().unwrap();
            let local_path = local_dir.path().join("source.txt");
            // A small payload reports progress only after shutdown has drained
            // every WRITE ACK, so cancellation reaches upload_cancellable's
            // final check rather than a check inside upload_from_reader.
            let payload = b"fully acknowledged upload";
            tokio::fs::write(&local_path, payload).await.unwrap();
            let cancellation = CancellationToken::new();
            let mut progress = Vec::new();

            let err = client
                .upload_cancellable(
                    &local_path,
                    remote_path,
                    DEFAULT_TRANSFER_CHUNK_SIZE_BYTES,
                    TransferOverwritePolicy::Replace,
                    cancellation.clone(),
                    |transferred| {
                        progress.push(transferred);
                        if transferred == payload.len() as u64 {
                            server
                                .failures
                                .fail_remote_remove
                                .store(fail_cleanup, Ordering::SeqCst);
                            cancellation.cancel();
                        }
                    },
                )
                .await
                .unwrap_err();

            assert_eq!(progress, vec![payload.len() as u64]);
            assert!(
                matches!(err, SftpError::Cancelled),
                "cleanup failure = {fail_cleanup}: {err:?}"
            );
            assert!(
                !server.failures.fail_remote_remove.load(Ordering::SeqCst),
                "the injected REMOVE failure must be consumed"
            );
            assert_eq!(
                tokio::fs::read(server.root.join("upload/cancel-after-upload.txt"))
                    .await
                    .unwrap(),
                original,
                "cancellation must not commit the upload"
            );
            let partials = server.remote_partial_paths();
            if fail_cleanup {
                assert_eq!(partials.len(), 1);
                assert_eq!(tokio::fs::read(&partials[0]).await.unwrap(), payload);
            } else {
                assert!(
                    partials.is_empty(),
                    "successful cleanup must remove the partial"
                );
            }
        }
    }

    #[test]
    fn append_cleanup_context_preserves_original_error() {
        let message = append_cleanup_context(
            "upload failed",
            Some(SftpError::CleanupFailed {
                path: "/tmp/.dockbridge-abc.partial".to_string(),
                message: "permission denied".to_string(),
            }),
        );
        assert!(message.contains("upload failed"));
        assert!(message.contains("partial cleanup failed"));
        assert!(message.contains("permission denied"));
    }

    #[test]
    fn append_cleanup_context_returns_original_when_cleanup_succeeds() {
        assert_eq!(
            append_cleanup_context("download failed", None),
            "download failed"
        );
    }

    #[tokio::test]
    async fn upload_local_read_failure_cleans_up_remote_partial() {
        let server = TestSftpServer::start().await;
        server.create_remote_dir("/metadata").await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("source.txt");
        tokio::fs::write(&local_path, b"ignored").await.unwrap();

        let mut partial = PartialRemoteTransfer::begin(
            &client,
            "/upload",
            &local_path.display().to_string(),
            "/upload/file.txt",
            TransferOverwritePolicy::default(),
        )
        .await
        .unwrap();
        assert!(!server.remote_partial_paths().is_empty());

        let mut reader = FailOnRead::new(0);
        let err = upload_from_reader(
            &mut reader,
            &mut partial,
            16,
            &CancellationToken::new(),
            &mut |_| {},
            &local_path.display().to_string(),
            "/upload/file.txt",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, SftpError::UploadFailed { .. }));
        assert!(server.remote_partial_paths().is_empty());
    }

    #[tokio::test]
    async fn upload_remote_write_failure_cleans_up_remote_partial() {
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("source.txt");
        tokio::fs::write(&local_path, b"0123456789abcdef")
            .await
            .unwrap();

        server
            .failures
            .fail_remote_write
            .store(true, Ordering::SeqCst);
        let err = client
            .upload(&local_path, "/upload/file.txt")
            .await
            .unwrap_err();
        assert!(matches!(err, SftpError::UploadFailed { .. }));
        assert!(server.remote_partial_paths().is_empty(), "{err:?}");
    }

    #[tokio::test]
    async fn upload_remote_shutdown_failure_cleans_up_remote_partial() {
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("source.txt");
        tokio::fs::write(&local_path, b"done").await.unwrap();

        server
            .failures
            .fail_remote_read
            .store(true, Ordering::SeqCst);
        server
            .failures
            .fail_remote_close
            .store(true, Ordering::SeqCst);
        let err = client
            .upload(&local_path, "/upload/file.txt")
            .await
            .unwrap_err();
        assert!(matches!(err, SftpError::UploadFailed { .. }));
        assert!(server.remote_partial_paths().is_empty(), "{err:?}");
    }

    #[tokio::test]
    async fn upload_write_hang_times_out_and_preserves_partial() {
        // Given: a server that stalls on WRITE acks and a client with a short
        // per-request timeout (issue #839 F16: name matches keep-partial spec)
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client =
            SftpClient::new(&session).with_upload_request_timeout(Duration::from_millis(500));
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("hang.txt");
        let payload = vec![0x4Du8; 1024 * 1024];
        tokio::fs::write(&local_path, &payload).await.unwrap();

        server.failures.hang_write.store(true, Ordering::SeqCst);

        // When: the upload hits a WRITE that is never acknowledged
        let started = std::time::Instant::now();
        let err = client
            .upload(&local_path, "/upload/hang.bin")
            .await
            .unwrap_err();

        // Then: it fails with a timeout message within a bounded time and
        // preserves the partial for resume (issue #313).
        assert!(matches!(err, SftpError::UploadFailed { .. }), "{err:?}");
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "upload must not hang forever on an unanswered WRITE"
        );
        assert!(
            err.to_string().contains("timed out"),
            "expected a timeout message, got: {err}"
        );
        assert!(
            !server.remote_partial_paths().is_empty(),
            "partial should be preserved for resume after write timeout"
        );
    }

    #[tokio::test]
    async fn upload_cancel_breaks_out_of_hung_write() {
        // Issue #839 F41: use a long request timeout (10s), trigger cancel
        // deterministically on `write_started` (no sleep), bound total time
        // well below the request timeout, and strictly require `SftpError::Cancelled`.
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session).with_upload_request_timeout(Duration::from_secs(10));
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("hang-cancel.txt");
        let payload = vec![0x33_u8; 2 * 1024 * 1024];
        tokio::fs::write(&local_path, &payload).await.unwrap();

        server.failures.hang_write.store(true, Ordering::SeqCst);
        let cancellation = CancellationToken::new();
        let cancel_in_task = cancellation.clone();
        let failures = Arc::clone(&server.failures);

        let cancel_handle = tokio::spawn(async move {
            failures.write_started.notified().await;
            cancel_in_task.cancel();
        });

        let err = tokio::time::timeout(
            Duration::from_secs(4),
            client.upload_cancellable(
                &local_path,
                "/upload/hang-cancel.bin",
                262_144,
                TransferOverwritePolicy::default(),
                cancellation.clone(),
                |_| {},
            ),
        )
        .await
        .expect("cancel must break out of hung WRITE well before the 10s request timeout")
        .unwrap_err();
        cancel_handle.await.unwrap();
        server.failures.write_unhang.notify_waiters();

        assert!(
            matches!(err, SftpError::Cancelled),
            "expected SftpError::Cancelled (not timeout), got: {err:?}"
        );
        assert!(!server.remote_file_exists("/upload/hang-cancel.bin"));
    }

    #[tokio::test]
    async fn download_remote_read_failure_cleans_up_local_partial() {
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/download/file.txt", b"payload")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.txt");

        server
            .failures
            .fail_remote_read
            .store(true, Ordering::SeqCst);
        let err = client
            .download("/download/file.txt", &local_path)
            .await
            .unwrap_err();
        assert!(matches!(err, SftpError::DownloadFailed { .. }));
        assert!(list_partial_paths(local_dir.path()).is_empty(), "{err:?}");
        assert!(!local_path.exists());
    }

    #[tokio::test]
    async fn download_remote_close_failure_still_cleans_up_local_partial() {
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/download/file.txt", b"payload")
            .await;
        let session = server.connect_session().await;
        let client =
            SftpClient::new(&session).with_upload_request_timeout(Duration::from_millis(120));
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.txt");

        server
            .failures
            .fail_remote_read
            .store(true, Ordering::SeqCst);
        server
            .failures
            .fail_remote_close
            .store(true, Ordering::SeqCst);
        let started = std::time::Instant::now();
        let err = client
            .download("/download/file.txt", &local_path)
            .await
            .unwrap_err();
        assert!(matches!(err, SftpError::DownloadFailed { .. }), "{err:?}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "download cleanup must be bounded when the remote close fails"
        );
        assert!(list_partial_paths(local_dir.path()).is_empty(), "{err:?}");
        assert!(!local_path.exists());
    }

    #[tokio::test]
    async fn upload_replace_rename_failure_preserves_original_and_partial() {
        // Given: an existing remote file that will be overwritten, and a server
        // that fails every rename.
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/upload/overwrite.txt", b"original contents")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("overwrite.txt");
        tokio::fs::write(&local_path, b"new contents that are longer")
            .await
            .unwrap();

        // When: the rename step fails (exactly once) after the full upload
        server
            .failures
            .fail_remote_rename
            .store(true, Ordering::SeqCst);
        let err = client
            .upload(&local_path, "/upload/overwrite.txt")
            .await
            .unwrap_err();

        // Then: the transfer reports failure, but the ORIGINAL file is intact
        // and the fully-uploaded partial is preserved for recovery (no data loss).
        assert!(matches!(err, SftpError::UploadFailed { .. }), "{err:?}");
        let message = err.to_string();
        assert!(
            message
                .contains("could not finalize upload to destination file '/upload/overwrite.txt'"),
            "expected the remote destination to be identified correctly: {message}"
        );
        assert!(message.contains("rename failed"), "{message}");
        assert!(
            server.remote_file_exists("/upload/overwrite.txt"),
            "original remote file must survive a failed rename"
        );
        let original = tokio::fs::read(server.root.join("upload/overwrite.txt"))
            .await
            .unwrap();
        assert_eq!(original, b"original contents");
        let partials = server.remote_partial_paths();
        assert_eq!(partials.len(), 1, "keep exactly one recoverable partial");
        assert_eq!(
            tokio::fs::read(&partials[0]).await.unwrap(),
            b"new contents that are longer"
        );
        let partial_path = partials[0].strip_prefix(&server.root).unwrap();
        assert!(
            message.contains(&format!(
                "partial file recovery path: '/{}'",
                partial_path.display()
            )),
            "expected the recoverable partial path in the error: {message}"
        );
    }

    #[tokio::test]
    async fn upload_replace_overwrites_existing_file_atomically() {
        // Given: an existing remote file
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/upload/overwrite.txt", b"old")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("new.txt");
        tokio::fs::write(&local_path, b"brand new").await.unwrap();

        // When: a Replace-policy upload runs to the same path
        client
            .upload(&local_path, "/upload/overwrite.txt")
            .await
            .unwrap();

        // Then: the destination is atomically replaced (no delete step) and no
        // partial remains
        let contents = tokio::fs::read(server.root.join("upload/overwrite.txt"))
            .await
            .unwrap();
        assert_eq!(contents, b"brand new");
        assert!(server.remote_partial_paths().is_empty());
        assert_eq!(
            server.failures.remove_count.load(Ordering::Relaxed),
            0,
            "atomic replacement must not issue REMOVE"
        );
    }

    #[tokio::test]
    async fn upload_replace_rejects_directory_destination_before_write() {
        // Given: a local file and a remote destination that is a directory
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.txt");
        tokio::fs::write(&local_path, b"payload").await.unwrap();
        std::fs::create_dir_all(server.root.join("upload")).unwrap();

        // When: an upload targets an existing directory
        let err = client.upload(&local_path, "/upload").await.unwrap_err();

        // Then: the upload fails fast reporting the directory destination
        let message = err.to_string();
        assert!(
            message.contains("is a directory"),
            "expected directory destination error, got: {message}"
        );
    }

    #[tokio::test]
    async fn upload_finalize_preparation_preserves_primary_error_and_attempts_cleanup() {
        for overwrite_policy in [
            TransferOverwritePolicy::Replace,
            TransferOverwritePolicy::FailIfExists,
        ] {
            for fail_cleanup in [false, true] {
                let server = TestSftpServer::start().await;
                let remote_path = "/upload/destination";
                let (original_path, expected_message) = match overwrite_policy {
                    TransferOverwritePolicy::Replace => (
                        "/upload/destination/keep.txt",
                        format!(
                            "destination '{remote_path}' is a directory and cannot be replaced by a file"
                        ),
                    ),
                    TransferOverwritePolicy::FailIfExists => (
                        remote_path,
                        TransferOverwritePolicy::destination_exists_message(remote_path),
                    ),
                };
                server.write_remote_file(original_path, b"original").await;
                let session = server.connect_session().await;
                let client = SftpClient::new(&session);
                let local_dir = tempfile::tempdir().unwrap();
                let local_path = local_dir.path().join("file.txt");
                tokio::fs::write(&local_path, b"payload").await.unwrap();
                server
                    .failures
                    .fail_remote_remove
                    .store(fail_cleanup, Ordering::SeqCst);

                let err = client
                    .upload_cancellable(
                        &local_path,
                        remote_path,
                        DEFAULT_TRANSFER_CHUNK_SIZE_BYTES,
                        overwrite_policy,
                        CancellationToken::new(),
                        |_| {},
                    )
                    .await
                    .expect_err("destination preparation must fail");

                match err {
                    SftpError::UploadFailed {
                        local,
                        remote,
                        message,
                    } => {
                        assert_eq!(local, local_path.display().to_string());
                        assert_eq!(remote, remote_path);
                        assert_eq!(message, expected_message);
                    }
                    other => panic!(
                        "expected the primary upload error with {overwrite_policy:?}, \
                         fail_cleanup={fail_cleanup}, got {other:?}"
                    ),
                }
                assert!(
                    !server.failures.fail_remote_remove.load(Ordering::SeqCst),
                    "cleanup must attempt REMOVE even after destination preparation fails"
                );
                assert_eq!(
                    tokio::fs::read(server.root.join(original_path.trim_start_matches('/')))
                        .await
                        .unwrap(),
                    b"original"
                );
                let partials = server.remote_partial_paths();
                if fail_cleanup {
                    assert_eq!(partials.len(), 1, "failed cleanup must leave the partial");
                    assert_eq!(tokio::fs::read(&partials[0]).await.unwrap(), b"payload");
                } else {
                    assert!(
                        partials.is_empty(),
                        "successful cleanup must delete the partial"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn upload_replace_without_posix_rename_support_refuses_overwrite() {
        // Given: a server that does not advertise posix-rename@openssh.com
        // (e.g. OpenSSH-style: plain SSH_FXP_RENAME cannot replace a file)
        // and an existing remote file.
        let server = TestSftpServer::start().await;
        server
            .failures
            .advertise_posix_rename
            .store(false, Ordering::SeqCst);
        server
            .write_remote_file("/upload/overwrite.txt", b"original contents")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("overwrite.txt");
        tokio::fs::write(&local_path, b"brand new").await.unwrap();

        // When: a Replace-policy upload runs against the existing destination
        let err = client
            .upload(&local_path, "/upload/overwrite.txt")
            .await
            .unwrap_err();

        // Then: the upload fails without touching the original file and the
        // fully-uploaded partial is preserved (never delete-then-rename).
        assert!(matches!(err, SftpError::UploadFailed { .. }), "{err:?}");
        let message = err.to_string();
        assert!(
            message.contains("the existing destination file '/upload/overwrite.txt' still exists"),
            "expected the remote destination to be identified correctly: {message}"
        );
        assert!(
            message.contains("posix-rename@openssh.com"),
            "expected unsupported-extension error, got: {message}"
        );
        let original = tokio::fs::read(server.root.join("upload/overwrite.txt"))
            .await
            .unwrap();
        assert_eq!(original, b"original contents");
        let partials = server.remote_partial_paths();
        assert_eq!(partials.len(), 1, "keep exactly one recoverable partial");
        assert_eq!(tokio::fs::read(&partials[0]).await.unwrap(), b"brand new");
        let partial_path = partials[0].strip_prefix(&server.root).unwrap();
        assert!(
            message.contains(&format!(
                "the new file is preserved at '/{}'",
                partial_path.display()
            )),
            "expected the recoverable partial path in the error: {message}"
        );
        assert_eq!(
            server.failures.remove_count.load(Ordering::Relaxed),
            0,
            "unsupported overwrite must not issue REMOVE"
        );
    }

    #[tokio::test]
    async fn upload_replace_without_posix_rename_support_succeeds_when_destination_absent() {
        // Given: a server without posix-rename support and NO existing file
        let server = TestSftpServer::start().await;
        server
            .failures
            .advertise_posix_rename
            .store(false, Ordering::SeqCst);
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("new.txt");
        tokio::fs::write(&local_path, b"brand new").await.unwrap();

        // When: a Replace-policy upload runs to a fresh path
        client
            .upload(&local_path, "/upload/fresh.txt")
            .await
            .unwrap();

        // Then: a plain rename creates the destination atomically
        let contents = tokio::fs::read(server.root.join("upload/fresh.txt"))
            .await
            .unwrap();
        assert_eq!(contents, b"brand new");
        assert!(server.remote_partial_paths().is_empty());
    }

    #[tokio::test]
    async fn create_directory_all_succeeds_when_directory_exists() {
        let server = TestSftpServer::start().await;
        server.write_remote_file("/upload/file.txt", b"").await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        client.create_directory_all("/upload").await.unwrap();
        assert!(server.remote_file_exists("/upload/file.txt"));
    }

    #[tokio::test]
    async fn create_directory_all_fails_on_generic_failure_without_existing_directory() {
        let server = TestSftpServer::start().await;
        // The default sandbox creates /upload; use a path outside it.
        server.failures.fail_mkdir.store(true, Ordering::SeqCst);
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        let err = client
            .create_directory_all("/fixture/nested/dir")
            .await
            .unwrap_err();
        assert!(
            matches!(err, SftpError::MkdirFailed { ref path, .. } if path == "/fixture"),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn random_partial_suffix_is_32_hex_chars() {
        let suffix = random_partial_suffix().unwrap();
        assert_eq!(suffix.len(), 32);
        assert!(suffix.chars().all(|ch| ch.is_ascii_hexdigit()));
    }

    #[test]
    fn status_code_classification_ignores_error_message_text() {
        use russh_sftp::protocol::{Status, StatusCode as RawCode};

        let make_status = |code: RawCode, message: &str| {
            SftpClientError::Status(Status {
                id: 1,
                status_code: code,
                error_message: message.to_string(),
                language_tag: "en-US".to_string(),
            })
        };

        // OpenSSH reports EEXIST as SSH_FX_FAILURE + "Failure": previously the
        // text matcher never matched, making the partial-create retry loop dead.
        let err = make_status(RawCode::Failure, "Failure");
        assert!(is_remote_file_exists_error(&err));

        // A non-English message must not break NoSuchFile detection: judged by
        // status_code (2), not by the text.
        let localized = make_status(RawCode::NoSuchFile, "ファイルが存在しません");
        assert!(is_remote_no_such_file_error(&localized));
        assert_eq!(
            remote_status_code(&localized),
            Some(RemoteStatusCode::NoSuchFile)
        );

        // A path that merely mentions "failure" in the message (not a status)
        // is not treated as a file-exists error.
        let io_err = SftpClientError::IO("permission denied".to_string());
        assert!(!is_remote_file_exists_error(&io_err));
        assert_eq!(remote_status_code(&io_err), None);

        // SSH_FX_PERMISSION_DENIED is a real permission problem, not proof the
        // exclusive-create lost a race; it must not trigger the retry loop.
        let permission = make_status(RawCode::PermissionDenied, "Permission denied");
        assert!(!is_remote_file_exists_error(&permission));
    }

    #[test]
    fn classify_sftp_client_error_maps_status_and_timeout() {
        use russh_sftp::protocol::{Status, StatusCode as RawCode};

        let status = SftpClientError::Status(Status {
            id: 1,
            status_code: RawCode::PermissionDenied,
            error_message: "nope".to_string(),
            language_tag: "en-US".to_string(),
        });
        match classify_sftp_client_error(status, "/upload/f.txt") {
            SftpError::RemoteStatus {
                code: RemoteStatusCode::PermissionDenied,
                path,
            } => assert_eq!(path, "/upload/f.txt"),
            other => panic!("unexpected: {other:?}"),
        }

        match classify_sftp_client_error(SftpClientError::Timeout, "/upload/f.txt") {
            SftpError::Timeout { path } => assert_eq!(path, "/upload/f.txt"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn classify_maps_protocol_violations_to_bad_message() {
        // UnexpectedBehavior / UnexpectedPacket are protocol violations:
        // typed as SSH_FX_BAD_MESSAGE so retry policy is decided without
        // matching message text.
        let behavior = SftpClientError::UnexpectedBehavior("broken sequence".to_string());
        match classify_sftp_client_error(behavior, "/upload/f.txt") {
            SftpError::RemoteStatus {
                code: RemoteStatusCode::BadMessage,
                path,
            } => assert!(path.contains("/upload/f.txt")),
            other => panic!("unexpected: {other:?}"),
        }

        let lost = SftpClientError::UnexpectedBehavior("connection closed: eof".to_string());
        match classify_sftp_client_error(lost, "/upload/f.txt") {
            SftpError::Other(_) => {}
            other => panic!("unexpected: {other:?}"),
        }

        let packet = SftpClientError::UnexpectedPacket;
        match classify_sftp_client_error(packet, "/upload/f.txt") {
            SftpError::RemoteStatus {
                code: RemoteStatusCode::BadMessage,
                ..
            } => {}
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn upload_creates_remote_partial_in_parent_and_rejects_traversal() {
        // Issue #839 F42: observe real partial path created by production upload
        // and verify traversal destination paths are rejected before opening.
        let server = TestSftpServer::start().await;
        server.create_remote_dir("/partial-parent").await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("payload.txt");
        tokio::fs::write(&local_path, b"payload").await.unwrap();

        // Traversal destination is rejected through the real upload entrypoint.
        let err = client
            .upload(&local_path, "/partial-parent/../escape.txt")
            .await
            .unwrap_err();
        assert!(
            matches!(err, SftpError::InvalidRemotePath { .. }),
            "{err:?}"
        );
        assert!(server.remote_partial_paths().is_empty());

        // A failing RENAME preserves the real partial inside the target parent dir.
        server
            .failures
            .fail_remote_rename
            .store(true, Ordering::SeqCst);
        let err = client
            .upload(&local_path, "/partial-parent/target.txt")
            .await
            .unwrap_err();
        assert!(matches!(err, SftpError::UploadFailed { .. }), "{err:?}");
        let partials = server.remote_partial_paths();
        assert_eq!(partials.len(), 1, "expected 1 partial, got {partials:?}");
        assert_eq!(
            partials[0].parent().unwrap(),
            server.root.join("partial-parent")
        );
        let name = partials[0].file_name().unwrap().to_string_lossy();
        assert!(
            name.starts_with(".dockbridge-") && name.ends_with(".partial"),
            "unexpected partial name: {name}"
        );
    }

    #[test]
    fn partial_local_path_uses_parent_directory_and_suffix() {
        let partial = partial_local_path_for_suffix(std::path::Path::new("/tmp/a"), "abc123");
        assert_eq!(
            partial,
            std::path::Path::new("/tmp/a/.dockbridge-abc123.partial")
        );
    }

    #[test]
    fn partial_file_name_uses_expected_prefix_and_suffix() {
        assert_eq!(
            partial_file_name("deadbeef"),
            ".dockbridge-deadbeef.partial"
        );
    }

    #[tokio::test]
    async fn create_exclusive_local_partial_rejects_existing_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let parent = temp_dir.path();

        let (partial_path, _file) = create_exclusive_local_partial(parent).await.unwrap();

        let duplicate_err = open_exclusive_local_file(&partial_path).await.unwrap_err();
        assert_eq!(duplicate_err.kind(), ErrorKind::AlreadyExists);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn open_exclusive_local_file_rejects_symlink_path() {
        let temp_dir = tempfile::tempdir().unwrap();
        let target = temp_dir.path().join("target.txt");
        std::fs::write(&target, b"secret").unwrap();
        let link = temp_dir.path().join(".dockbridge-link.partial");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = open_exclusive_local_file(&link).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AlreadyExists);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn open_local_partial_for_append_rejects_symlink_path() {
        let temp_dir = tempfile::tempdir().unwrap();
        let target = temp_dir.path().join("target.txt");
        std::fs::write(&target, b"secret").unwrap();
        let link = temp_dir.path().join(".dockbridge-link.partial");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = PartialLocalTransfer::open_local_partial_for_append(&link)
            .await
            .unwrap_err();
        assert_eq!(
            err.raw_os_error(),
            Some(libc::ELOOP),
            "unexpected error: {err:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn open_local_partial_for_append_rejects_fifo_without_blocking() {
        let temp_dir = tempfile::tempdir().unwrap();
        let fifo = temp_dir.path().join(".dockbridge-fifo.partial");
        let fifo_path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_path.as_ptr(), 0o600) }, 0);

        let err = PartialLocalTransfer::open_local_partial_for_append(&fifo)
            .await
            .unwrap_err();
        assert_eq!(
            err.raw_os_error(),
            Some(libc::ENXIO),
            "unexpected error: {err:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn find_resumable_download_offset_ignores_symlinked_partial() {
        let server = TestSftpServer::start().await;
        let payload = b"payload";
        server
            .write_remote_file("/download/file.txt", payload)
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let mut remote_file = client.sftp().open("/download/file.txt").await.unwrap();

        let temp_dir = tempfile::tempdir().unwrap();
        let target = temp_dir.path().join("target.txt");
        std::fs::write(&target, b"secret").unwrap();
        let link = temp_dir.path().join(format!(
            ".dockbridge-{}.partial",
            resume_partial_suffix("/local/file.txt", "/download/file.txt")
        ));
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let offset = find_resumable_download_offset(
            &mut remote_file,
            temp_dir.path(),
            payload.len() as u64,
            "/local/file.txt",
            "/download/file.txt",
        );
        assert_eq!(offset.await, None);
    }

    #[tokio::test]
    async fn rename_local_noreplace_moves_file_when_destination_is_absent() {
        let temp_dir = tempfile::tempdir().unwrap();
        let source = temp_dir.path().join("source.partial");
        let destination = temp_dir.path().join("final.txt");
        std::fs::write(&source, b"new data").unwrap();

        rename_local_noreplace(&source, &destination)
            .await
            .expect("exclusive rename should succeed");

        assert!(!source.exists());
        assert_eq!(std::fs::read(destination).unwrap(), b"new data");
    }

    #[tokio::test]
    async fn rename_local_noreplace_never_replaces_existing_destination() {
        let temp_dir = tempfile::tempdir().unwrap();
        let source = temp_dir.path().join("source.partial");
        let destination = temp_dir.path().join("final.txt");
        std::fs::write(&source, b"new data").unwrap();
        std::fs::write(&destination, b"existing data").unwrap();

        let err = rename_local_noreplace(&source, &destination)
            .await
            .expect_err("exclusive rename must reject an existing destination");

        assert_eq!(err.kind(), ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(source).unwrap(), b"new data");
        assert_eq!(std::fs::read(destination).unwrap(), b"existing data");
    }

    #[tokio::test]
    async fn finalize_local_destination_rejects_existing_file_when_policy_is_fail_if_exists() {
        let temp_dir = tempfile::tempdir().unwrap();
        let destination = temp_dir.path().join("final.txt");
        std::fs::write(&destination, b"existing").unwrap();

        let err = prepare_local_finalize_destination(
            &destination,
            TransferOverwritePolicy::FailIfExists,
            "/remote/file.txt",
            destination.display().to_string().as_str(),
        )
        .await
        .unwrap_err();

        match err {
            crate::error::SftpError::DownloadFailed { message, .. } => {
                assert!(message.contains("already exists and overwrite is disabled"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn finalize_local_destination_allows_replace_when_file_exists() {
        let temp_dir = tempfile::tempdir().unwrap();
        let destination = temp_dir.path().join("final.txt");
        std::fs::write(&destination, b"existing").unwrap();

        prepare_local_finalize_destination(
            &destination,
            TransferOverwritePolicy::Replace,
            "/remote/file.txt",
            destination.display().to_string().as_str(),
        )
        .await
        .expect("replace policy should allow existing destination");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn finalize_local_destination_rejects_symlink_destination() {
        let temp_dir = tempfile::tempdir().unwrap();
        let target = temp_dir.path().join("target.txt");
        std::fs::write(&target, b"secret").unwrap();
        let link = temp_dir.path().join("final.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = prepare_local_finalize_destination(
            &link,
            TransferOverwritePolicy::Replace,
            "/remote/file.txt",
            link.display().to_string().as_str(),
        )
        .await
        .unwrap_err();

        match err {
            crate::error::SftpError::DownloadFailed { message, .. } => {
                assert!(message.contains("symlink"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn finalize_local_destination_rejects_directory_before_download() {
        let temp_dir = tempfile::tempdir().unwrap();
        let destination = temp_dir.path().join("final-dir");
        std::fs::create_dir(&destination).unwrap();

        let err = prepare_local_finalize_destination(
            &destination,
            TransferOverwritePolicy::Replace,
            "/remote/file.txt",
            destination.display().to_string().as_str(),
        )
        .await
        .unwrap_err();

        match err {
            crate::error::SftpError::DownloadFailed { message, .. } => {
                assert!(message.contains("is a directory"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn walk_remote_directory_rejects_malicious_readdir_entries_and_writes_nothing_outside_root(
    ) {
        // Issue #839 F30: inject malicious entry names via TestSftpServer READDIR
        // and verify public walk_remote_directory rejects them before local join.
        for bad_name in ["../escape.txt", "/etc/passwd"] {
            let server = TestSftpServer::start().await;
            server.write_remote_file("/malicious/ok.txt", b"ok").await;
            server
                .failures
                .extra_readdir_entries
                .lock()
                .unwrap()
                .push(bad_name.to_string());
            let session = server.connect_session().await;
            let client = SftpClient::new(&session);

            let err = walk_remote_directory(&client, "/malicious")
                .await
                .expect_err("malicious READDIR entry must fail walk_remote_directory");
            assert!(
                matches!(err, SftpError::InvalidRemotePath { .. }),
                "expected InvalidRemotePath for {bad_name:?}, got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn walk_remote_directory_deduplicates_duplicate_entries_with_single_opendir() {
        // Issue #839 F33 (R264 replacement): verify production walk_remote_directory
        // visits each subdirectory once even when the server repeats READDIR entries.
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/dedup/sub/file.txt", b"payload")
            .await;
        server
            .failures
            .duplicate_readdir_entries
            .store(true, Ordering::SeqCst);
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        let result = walk_remote_directory(&client, "/dedup").await.unwrap();
        assert_eq!(result.files.len(), 1);
        assert_eq!(
            result.files[0].relative_path,
            std::path::Path::new("sub/file.txt")
        );
        assert_eq!(
            server.opendir_count(),
            2,
            "duplicate directory entries must not re-open /dedup/sub"
        );
    }

    #[tokio::test]
    async fn upload_cancel_before_rename_leaves_no_remote_final_file() {
        // Given: a local file and a test SFTP server
        let server = TestSftpServer::start().await;
        server.create_remote_dir("/metadata").await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let payload = b"upload cancel before rename payload";
        let local_path = local_dir.path().join("file.txt");
        tokio::fs::write(&local_path, payload).await.unwrap();
        let total_bytes = payload.len() as u64;

        // When: all bytes are transferred and cancel is requested before rename
        let cancellation = CancellationToken::new();
        let err = client
            .upload_cancellable(
                &local_path,
                "/upload/file.txt",
                16,
                TransferOverwritePolicy::default(),
                cancellation.clone(),
                {
                    let cancellation = cancellation.clone();
                    move |transferred| {
                        if transferred >= total_bytes {
                            cancellation.cancel();
                        }
                    }
                },
            )
            .await
            .unwrap_err();

        // Then: transfer is cancelled and no final or partial remote file remains
        assert!(matches!(err, SftpError::Cancelled));
        assert!(
            !server.remote_file_exists("/upload/file.txt"),
            "final remote file must not exist after cancel-before-rename"
        );
        assert!(
            server.remote_partial_paths().is_empty(),
            "partial remote files must be cleaned up: {:?}",
            server.remote_partial_paths()
        );
    }

    #[tokio::test]
    async fn rename_renames_remote_file() {
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/rename/from.txt", b"payload")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        client
            .rename("/rename/from.txt", "/rename/to.txt")
            .await
            .unwrap();

        assert!(!server.remote_file_exists("/rename/from.txt"));
        assert!(server.remote_file_exists("/rename/to.txt"));
        let contents = tokio::fs::read(server.root.join("rename/to.txt"))
            .await
            .unwrap();
        assert_eq!(contents, b"payload");
    }

    #[tokio::test]
    async fn rename_over_existing_destination_replaces() {
        let server = TestSftpServer::start().await;
        server.write_remote_file("/rename/src.txt", b"new").await;
        server.write_remote_file("/rename/dst.txt", b"old").await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        client
            .rename("/rename/src.txt", "/rename/dst.txt")
            .await
            .unwrap();

        // The test server mirrors POSIX rename semantics and replaces the
        // destination atomically.
        assert!(!server.remote_file_exists("/rename/src.txt"));
        let contents = tokio::fs::read(server.root.join("rename/dst.txt"))
            .await
            .unwrap();
        assert_eq!(contents, b"new");
    }

    #[tokio::test]
    async fn rename_no_overwrite_refuses_existing_destination() {
        // Given: source and a destination created by another writer
        let server = TestSftpServer::start().await;
        server.write_remote_file("/rename/src.txt", b"new").await;
        server
            .write_remote_file("/rename/dst.txt", b"existing")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        // When: renaming without overwrite
        let err = client
            .rename_no_overwrite("/rename/src.txt", "/rename/dst.txt")
            .await
            .unwrap_err();

        // Then: it fails and leaves both files untouched, unlike `rename`
        // which replaces through posix-rename (issue #1155).
        assert!(matches!(err, SftpError::RenameFailed { .. }), "{err:?}");
        assert!(server.remote_file_exists("/rename/src.txt"));
        let contents = tokio::fs::read(server.root.join("rename/dst.txt"))
            .await
            .unwrap();
        assert_eq!(contents, b"existing");
    }

    #[tokio::test]
    async fn rename_no_overwrite_refuses_existing_directory_destination() {
        let server = TestSftpServer::start().await;
        server.write_remote_file("/rename/src.txt", b"new").await;
        server.create_remote_dir("/rename/dst").await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        let err = client
            .rename_no_overwrite("/rename/src.txt", "/rename/dst")
            .await
            .unwrap_err();

        assert!(matches!(err, SftpError::RenameFailed { .. }), "{err:?}");
        assert!(server.remote_file_exists("/rename/src.txt"));
        assert!(server.root.join("rename/dst").is_dir());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rename_no_overwrite_refuses_existing_symlink_destination() {
        let server = TestSftpServer::start().await;
        server.write_remote_file("/rename/src.txt", b"new").await;
        server
            .write_remote_file("/rename/target.txt", b"existing")
            .await;
        std::os::unix::fs::symlink(
            server.root.join("rename/target.txt"),
            server.root.join("rename/link.txt"),
        )
        .unwrap();
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        let err = client
            .rename_no_overwrite("/rename/src.txt", "/rename/link.txt")
            .await
            .unwrap_err();

        assert!(matches!(err, SftpError::RenameFailed { .. }), "{err:?}");
        assert!(server.remote_file_exists("/rename/src.txt"));
        let link = server.root.join("rename/link.txt");
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&link).unwrap(), b"existing");
    }

    #[tokio::test]
    async fn rename_no_overwrite_moves_when_destination_is_absent() {
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/rename/src.txt", b"payload")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        client
            .rename_no_overwrite("/rename/src.txt", "/rename/dst.txt")
            .await
            .unwrap();

        assert!(!server.remote_file_exists("/rename/src.txt"));
        let contents = tokio::fs::read(server.root.join("rename/dst.txt"))
            .await
            .unwrap();
        assert_eq!(contents, b"payload");
    }

    #[tokio::test]
    async fn rename_onto_directory_fails() {
        let server = TestSftpServer::start().await;
        server.write_remote_file("/rename/file.txt", b"x").await;
        std::fs::create_dir_all(server.root.join("rename/dir")).unwrap();
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        let err = client
            .rename("/rename/file.txt", "/rename/dir")
            .await
            .unwrap_err();

        assert!(matches!(err, SftpError::RenameFailed { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn delete_removes_remote_file() {
        let server = TestSftpServer::start().await;
        server.write_remote_file("/delete/file.txt", b"x").await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        client.delete("/delete/file.txt").await.unwrap();

        assert!(!server.remote_file_exists("/delete/file.txt"));
    }

    #[tokio::test]
    async fn delete_missing_file_returns_error() {
        let server = TestSftpServer::start().await;
        server.create_remote_dir("/metadata").await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        let err = client.delete("/delete/missing.txt").await.unwrap_err();

        assert!(matches!(err, SftpError::DeleteFailed { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn delete_directory_returns_delete_failed() {
        let server = TestSftpServer::start().await;
        std::fs::create_dir_all(server.root.join("delete/dir")).unwrap();
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        // remove_file on a directory is an error on the SFTP side.
        let err = client.delete("/delete/dir").await.unwrap_err();
        assert!(matches!(err, SftpError::DeleteFailed { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn delete_missing_directory_returns_delete_failed() {
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        let err = client
            .delete_entry("/delete/missing-dir", false)
            .await
            .unwrap_err();

        assert!(matches!(err, SftpError::DeleteFailed { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn upload_with_failed_rename_signals_upload_failure() {
        // A failed rename must not claim that an absent destination exists.
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.txt");
        tokio::fs::write(&local_path, b"payload").await.unwrap();

        server
            .failures
            .fail_remote_rename
            .store(true, Ordering::SeqCst);
        let err = client
            .upload(&local_path, "upload/renfail.txt")
            .await
            .unwrap_err();

        let SftpError::UploadFailed {
            local,
            remote,
            message,
        } = err
        else {
            panic!("expected upload failure, got {err:?}");
        };
        assert_eq!(local, local_path.display().to_string());
        assert_eq!(remote, "/upload/renfail.txt");
        assert!(
            message.starts_with(
                "could not finalize upload to destination file '/upload/renfail.txt';"
            ),
            "{message}"
        );
        assert!(!message.contains("still exists"), "{message}");
        assert!(!message.contains("was not committed"), "{message}");
        assert!(!message.contains("is preserved"), "{message}");
        assert!(message.contains("rename failed"), "{message}");
        assert!(
            !server.failures.fail_remote_rename.load(Ordering::SeqCst),
            "the rename failure hook must be consumed"
        );
        let partials = server.remote_partial_paths();
        assert_eq!(partials.len(), 1, "keep exactly one recoverable partial");
        assert_eq!(tokio::fs::read(&partials[0]).await.unwrap(), b"payload");
        let partial_path = partials[0].strip_prefix(&server.root).unwrap();
        assert!(
            message.contains(&format!(
                "partial file recovery path: '/{}': ",
                partial_path.display()
            )),
            "{message}"
        );
        assert_eq!(
            server.failures.remove_count.load(Ordering::Relaxed),
            0,
            "a failed rename must not remove the recovery file"
        );
        assert!(
            !server.remote_file_exists("/upload/renfail.txt"),
            "the final file must not appear after a failed rename"
        );
    }

    #[tokio::test]
    async fn download_cancel_before_rename_leaves_no_local_final_file() {
        // Given: a remote file on the test SFTP server
        let server = TestSftpServer::start().await;
        let payload = b"download cancel before rename payload";
        server
            .write_remote_file("/download/file.txt", payload)
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.txt");
        let total_bytes = payload.len() as u64;

        // When: all bytes are transferred and cancel is requested before rename
        let cancellation = CancellationToken::new();
        let err = client
            .download_cancellable(
                "/download/file.txt",
                &local_path,
                16,
                64,
                TransferOverwritePolicy::default(),
                cancellation.clone(),
                {
                    let cancellation = cancellation.clone();
                    move |transferred| {
                        if transferred >= total_bytes {
                            cancellation.cancel();
                        }
                    }
                },
            )
            .await
            .unwrap_err();

        // Then: transfer is cancelled and no final or partial local file remains
        assert!(matches!(err, SftpError::Cancelled));
        assert!(
            !local_path.exists(),
            "final local file must not exist after cancel-before-rename"
        );
        assert!(
            list_partial_paths(local_dir.path()).is_empty(),
            "partial local files must be cleaned up: {:?}",
            list_partial_paths(local_dir.path())
        );
    }

    #[tokio::test]
    async fn list_directory_enforces_entry_limit_before_accumulating() {
        let server = TestSftpServer::start().await;
        server.write_remote_file("/crowded/base.txt", b"base").await;
        {
            let mut extra = server.failures.extra_readdir_entries.lock().unwrap();
            for index in 0..3 {
                extra.push(format!("entry-{index}.txt"));
            }
        }
        let session = server.connect_session().await;
        let client = SftpClient::new(&session).with_directory_listing_max_entries(3);

        let error = client.list_directory("/crowded").await.unwrap_err();

        assert!(
            matches!(
                &error,
                SftpError::DirectoryListingLimitExceeded { message, .. }
                    if message.contains("directory listing exceeds 3 entries")
            ),
            "expected bounded-listing error, got {error:?}"
        );
    }

    #[tokio::test]
    async fn list_directory_enforces_metadata_byte_limit_before_accumulating() {
        let server = TestSftpServer::start().await;
        server.write_remote_file("/crowded/base.txt", b"base").await;
        server
            .failures
            .extra_readdir_entries
            .lock()
            .unwrap()
            .push("long-".repeat(32));
        let session = server.connect_session().await;
        let client = SftpClient::new(&session).with_directory_listing_max_metadata_bytes(32);

        let error = client.list_directory("/crowded").await.unwrap_err();

        assert!(
            matches!(
                &error,
                SftpError::DirectoryListingLimitExceeded { message, .. }
                    if message.contains("bytes of retained entry metadata")
            ),
            "expected metadata-byte listing error, got {error:?}"
        );
    }

    #[tokio::test]
    async fn list_directory_marks_files_correctly() {
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/download/tree/nested/file.txt", b"x")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let entries = client
            .list_directory("/download/tree/nested")
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "file.txt");
        assert!(!entries[0].is_directory, "{entries:?}");
        assert!(!entries[0].is_symlink, "{entries:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn walk_remote_directory_skips_symlinks_by_default() {
        // Given: a remote directory with a symlink to an outside file and a normal file
        // When: walk_remote_directory collects files for bulk download
        // Then: symlink targets outside the selected subtree are not included
        let server = TestSftpServer::start().await;
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), b"secret").unwrap();
        let download_dir = server.root.join("download");
        std::fs::create_dir_all(&download_dir).unwrap();
        std::fs::write(download_dir.join("normal.txt"), b"ok").unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            download_dir.join("link.txt"),
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.path(), download_dir.join("link_dir")).unwrap();

        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let entries = walk_remote_directory(&client, "/download")
            .await
            .unwrap()
            .files;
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
    async fn list_directory_marks_symlinks_without_following() {
        let server = TestSftpServer::start().await;
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("target.txt"), b"x").unwrap();
        let download_dir = server.root.join("download");
        std::fs::create_dir_all(&download_dir).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("target.txt"),
            download_dir.join("link.txt"),
        )
        .unwrap();

        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let entries = client.list_directory("/download").await.unwrap();
        let link = entries
            .iter()
            .find(|entry| entry.name == "link.txt")
            .expect("symlink entry");
        assert!(link.is_symlink, "{link:?}");
        assert!(!link.is_directory, "{link:?}");
    }

    #[tokio::test]
    async fn download_entry_downloads_remote_file() {
        // Given: a remote file on the test SFTP server
        let server = TestSftpServer::start().await;
        let payload = b"download entry file payload";
        server
            .write_remote_file("/download/file.txt", payload)
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();

        // When: download_entry is called for the file path
        client
            .download_entry("/download/file.txt", local_dir.path())
            .await
            .unwrap();

        // Then: the file is saved under the local directory
        let local_path = local_dir.path().join("file.txt");
        let contents = tokio::fs::read(&local_path).await.unwrap();
        assert_eq!(contents, payload);
    }

    #[tokio::test]
    async fn download_entry_downloads_remote_directory() {
        // Given: a remote directory tree on the test SFTP server
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/download/tree/nested/file.txt", b"nested payload")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();

        // When: download_entry is called for the directory path
        client
            .download_entry("/download/tree", local_dir.path())
            .await
            .unwrap();

        // Then: the directory tree is mirrored locally
        let local_path = local_dir.path().join("tree/nested/file.txt");
        let contents = tokio::fs::read(&local_path).await.unwrap();
        assert_eq!(contents, b"nested payload");
    }

    #[tokio::test]
    async fn download_entry_mirrors_empty_remote_directories() {
        // Given: a remote tree containing an EMPTY subdirectory
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/download/emptytree/filled/file.txt", b"x")
            .await;
        std::fs::create_dir_all(server.root.join("download/emptytree/empty")).unwrap();
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();

        // When: the remote directory is downloaded
        client
            .download_entry("/download/emptytree", local_dir.path())
            .await
            .unwrap();

        // Then: the empty subdirectory is mirrored locally too
        assert!(
            local_dir.path().join("emptytree/empty").is_dir(),
            "empty remote directories must be mirrored locally"
        );
        assert!(
            local_dir.path().join("emptytree/filled/file.txt").is_file(),
            "non-empty entries must still download"
        );
    }

    #[tokio::test]
    async fn upload_entry_mirrors_empty_directories_with_bounded_mkdirs() {
        // Given: a local tree with an EMPTY subdirectory nested under others
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(local_dir.path().join("src/empty/nested").as_path()).unwrap();
        std::fs::create_dir_all(local_dir.path().join("src/b").as_path()).unwrap();
        tokio::fs::write(local_dir.path().join("src/a.txt"), b"a")
            .await
            .unwrap();
        tokio::fs::write(local_dir.path().join("src/b/f.txt"), b"b")
            .await
            .unwrap();

        // When: the local directory is uploaded
        let before = server.mkdir_count();
        client
            .upload_entry(local_dir.path().join("src").as_path(), "/up")
            .await
            .unwrap();

        // Then: empty subdirectories are mirrored remotely, and the number of
        // MKDIR requests is bounded by the number of directories (not per-file).
        assert!(
            server.remote_dir_exists("/up/src/empty/nested"),
            "empty nested remote directories must be mirrored"
        );
        assert!(server.remote_dir_exists("/up/src/b"));
        assert!(server.remote_file_exists("/up/src/a.txt"));
        assert!(server.remote_file_exists("/up/src/b/f.txt"));

        let dirs_created = server.mkdir_count() - before;
        // Distinct remote directories created: /up, /up/src, /up/src/empty,
        // /up/src/empty/nested, /up/src/b — exactly one mkdir per directory,
        // NOT per file (2 files × depth 2 would have been ~8+ under the old
        // per-file create_directory_all).
        assert!(
            dirs_created <= 5,
            "one mkdir per directory (target root + 4 dirs): got {dirs_created}"
        );
    }

    #[tokio::test]
    async fn download_entry_propagates_missing_path_list_error() {
        // Given: a remote path that does not exist
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();

        // When: download_entry is called for the missing path
        let err = client
            .download_entry("/download/missing.txt", local_dir.path())
            .await
            .unwrap_err();

        // Then: the original list/metadata error is returned instead of a download fallback error
        assert!(matches!(err, SftpError::ListFailed { .. }));
        assert!(
            !matches!(err, SftpError::DownloadFailed { .. }),
            "unexpected download fallback error: {err}"
        );
    }

    #[tokio::test]
    async fn list_missing_directory_returns_list_failed() {
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        let err = client
            .list_directory("/download/missing-dir")
            .await
            .unwrap_err();

        assert!(matches!(err, SftpError::ListFailed { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn upload_writes_remote_file_matching_local_bytes() {
        // Given: a local file with a known payload
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let payload = b"characterization upload payload";
        let local_path = local_dir.path().join("file.txt");
        tokio::fs::write(&local_path, payload).await.unwrap();

        // When: the file is uploaded to a remote path
        client
            .upload(&local_path, "/upload/file.txt")
            .await
            .unwrap();

        // Then: the remote file bytes match the local payload and no partial remains
        let remote_bytes = tokio::fs::read(server.root.join("upload/file.txt"))
            .await
            .unwrap();
        assert_eq!(remote_bytes, payload);
        assert!(
            server.remote_partial_paths().is_empty(),
            "partial remote files must not remain after success: {:?}",
            server.remote_partial_paths()
        );
        assert!(server.remote_file_exists("/upload/file.txt"));
    }

    #[tokio::test]
    async fn pipelined_download_reassembles_chunks_in_order() {
        // Given: a remote file larger than one chunk whose size is not an
        // exact multiple of the read chunk, exercising multi-chunk pipeline
        // reassembly and a partial final chunk (out-of-order reply reassembly
        // is verified separately in pipelined_download_reassembles_out_of_order_read_replies).
        const DATA_BYTES: usize = 4 * 1024 * 1024 + 317;
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let payload: Vec<u8> = (0..DATA_BYTES).map(|i| (i * 31 + 7) as u8).collect();
        server
            .write_remote_file("/download/large.bin", &payload)
            .await;

        // When: the file is downloaded with a deep pipeline
        let local_path = local_dir.path().join("large.bin");
        client
            .download_cancellable(
                "/download/large.bin",
                &local_path,
                262_144,
                64,
                TransferOverwritePolicy::Replace,
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();

        // Then: the reassembled bytes match the source exactly
        let downloaded = tokio::fs::read(&local_path).await.unwrap();
        assert_eq!(downloaded.len(), DATA_BYTES);
        assert_eq!(downloaded, payload);
        assert!(list_partial_paths(local_dir.path()).is_empty());
    }

    #[tokio::test]
    async fn pipelined_download_reports_total_progress() {
        // Given: a remote file and a connected client
        let server = TestSftpServer::start().await;
        let payload = vec![0x5A_u8; 8 * 1024 * 1024];
        server
            .write_remote_file("/download/progress.bin", &payload)
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("progress.bin");
        let last_reported = std::sync::Mutex::new(0_u64);

        // When: the file is downloaded with progress tracking
        client
            .download_cancellable(
                "/download/progress.bin",
                &local_path,
                262_144,
                64,
                TransferOverwritePolicy::Replace,
                CancellationToken::new(),
                |bytes| {
                    *last_reported.lock().unwrap() = bytes;
                },
            )
            .await
            .unwrap();

        // Then: the final progress value equals the full file size
        let reported = *last_reported.lock().unwrap();
        assert_eq!(reported, payload.len() as u64);
    }

    #[tokio::test]
    async fn pipelined_download_reassembles_out_of_order_read_replies() {
        // Issue #839 F46: force the SFTP peer to buffer 4 READ replies and send
        // them back in strictly reversed order, asserting both the observed
        // reply order and exact byte-for-byte reassembly.
        use russh_sftp::protocol::{
            Attrs, Data, FileAttributes, Handle, Packet, Status, StatusCode, Version,
        };

        // SftpSession defaults to 256 KiB read packets, so use > 4 * 256 KiB
        // to guarantee at least 5 READ requests in flight.
        const CHUNK: usize = 256 * 1024;
        let payload: Vec<u8> = (0..(CHUNK * 4 + 123))
            .map(|i| ((i * 29 + 13) & 0xFF) as u8)
            .collect();
        let payload_server = payload.clone();
        let reply_offsets = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
        let reply_offsets_server = Arc::clone(&reply_offsets);

        let (client_stream, mut server_stream) = tokio::io::duplex(2 * 1024 * 1024);

        async fn read_packet(stream: &mut tokio::io::DuplexStream) -> Option<Packet> {
            let mut len_buf = [0u8; 4];
            if stream.read_exact(&mut len_buf).await.is_err() {
                return None;
            }
            let len = u32::from_be_bytes(len_buf) as usize;
            let mut body = vec![0u8; len];
            stream.read_exact(&mut body).await.ok()?;
            let mut raw = body.into();
            Packet::try_from(&mut raw).ok()
        }

        async fn write_packet(stream: &mut tokio::io::DuplexStream, packet: Packet) {
            let (packet_type, payload) = match packet {
                Packet::Version(version) => (2u8, russh_sftp::ser::to_bytes(&version).unwrap()),
                Packet::Status(status) => (101u8, russh_sftp::ser::to_bytes(&status).unwrap()),
                Packet::Handle(handle) => (102u8, russh_sftp::ser::to_bytes(&handle).unwrap()),
                Packet::Data(data) => (103u8, russh_sftp::ser::to_bytes(&data).unwrap()),
                Packet::Attrs(attrs) => (105u8, russh_sftp::ser::to_bytes(&attrs).unwrap()),
                other => panic!("unexpected packet in test server: {other:?}"),
            };
            let mut framed = Vec::with_capacity(5 + payload.len());
            framed.extend_from_slice(&(payload.len() as u32 + 1).to_be_bytes());
            framed.push(packet_type);
            framed.extend_from_slice(&payload);
            stream.write_all(&framed).await.unwrap();
        }

        let server_task = tokio::spawn(async move {
            let mut buffered_reads: Vec<(u32, u64, u32)> = Vec::new();
            let mut reversed_batch_flushed = false;
            while let Some(packet) = read_packet(&mut server_stream).await {
                match packet {
                    Packet::Init(_) => {
                        write_packet(&mut server_stream, Packet::Version(Version::new())).await;
                    }
                    Packet::Open(open) => {
                        write_packet(
                            &mut server_stream,
                            Packet::Handle(Handle {
                                id: open.id,
                                handle: "h0".to_string(),
                            }),
                        )
                        .await;
                    }
                    Packet::Fstat(fstat) => {
                        let mut attrs = FileAttributes::empty();
                        attrs.size = Some(payload_server.len() as u64);
                        write_packet(
                            &mut server_stream,
                            Packet::Attrs(Attrs {
                                id: fstat.id,
                                attrs,
                            }),
                        )
                        .await;
                    }
                    Packet::Read(read) => {
                        if !reversed_batch_flushed {
                            buffered_reads.push((read.id, read.offset, read.len));
                            if buffered_reads.len() == 4 {
                                reversed_batch_flushed = true;
                                for (id, offset, len) in buffered_reads.drain(..).rev() {
                                    reply_offsets_server.lock().unwrap().push(offset);
                                    let start = (offset as usize).min(payload_server.len());
                                    let end = (start + len as usize).min(payload_server.len());
                                    write_packet(
                                        &mut server_stream,
                                        Packet::Data(Data {
                                            id,
                                            data: payload_server[start..end].to_vec(),
                                        }),
                                    )
                                    .await;
                                }
                            }
                        } else {
                            let start = (read.offset as usize).min(payload_server.len());
                            let end = (start + read.len as usize).min(payload_server.len());
                            if start >= payload_server.len() {
                                write_packet(
                                    &mut server_stream,
                                    Packet::Status(Status {
                                        id: read.id,
                                        status_code: StatusCode::Eof,
                                        error_message: "eof".to_string(),
                                        language_tag: "en".to_string(),
                                    }),
                                )
                                .await;
                            } else {
                                reply_offsets_server.lock().unwrap().push(read.offset);
                                write_packet(
                                    &mut server_stream,
                                    Packet::Data(Data {
                                        id: read.id,
                                        data: payload_server[start..end].to_vec(),
                                    }),
                                )
                                .await;
                            }
                        }
                    }
                    Packet::Close(close) => {
                        write_packet(
                            &mut server_stream,
                            Packet::Status(Status {
                                id: close.id,
                                status_code: StatusCode::Ok,
                                error_message: String::new(),
                                language_tag: "en".to_string(),
                            }),
                        )
                        .await;
                    }
                    _ => {}
                }
            }
        });

        let session = russh_sftp::client::SftpSession::new(client_stream)
            .await
            .unwrap();
        let mut remote_file = session.open("/out-of-order.bin").await.unwrap();
        let local_dir = tempfile::tempdir().unwrap();
        let out_path = local_dir.path().join("out-of-order.bin");
        let file = tokio::fs::File::create(&out_path).await.unwrap();
        let mut noop_progress = |_| {};
        let mut writer =
            PipelinableTransferWriter::new(file, CancellationToken::new(), &mut noop_progress);
        tokio::time::timeout(
            Duration::from_secs(5),
            download_pipelined_to_writer(&mut remote_file, &mut writer, 8),
        )
        .await
        .expect("pipelined download must not hang")
        .expect("out-of-order replies must reassemble cleanly");
        drop(writer);
        let _ = remote_file.shutdown().await;
        drop(remote_file);
        drop(session);
        tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("test server task must exit once client drops")
            .unwrap();

        let offsets = reply_offsets.lock().unwrap().clone();
        assert!(
            offsets.len() >= 4
                && offsets[0] > offsets[1]
                && offsets[1] > offsets[2]
                && offsets[2] > offsets[3],
            "expected first 4 READ replies in strictly descending offset order, got {offsets:?}"
        );
        assert_eq!(tokio::fs::read(&out_path).await.unwrap(), payload);
    }

    #[tokio::test]
    async fn upload_writes_empty_file() {
        // Given: an empty local file
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("empty.txt");
        tokio::fs::write(&local_path, b"").await.unwrap();

        // When: the empty file is uploaded
        client
            .upload(&local_path, "/upload/empty.txt")
            .await
            .unwrap();

        // Then: the remote file exists with empty contents and no partial remains
        let remote_bytes = tokio::fs::read(server.root.join("upload/empty.txt"))
            .await
            .unwrap();
        assert_eq!(remote_bytes, b"");
        assert!(
            server.remote_partial_paths().is_empty(),
            "partial remote files must not remain after empty upload: {:?}",
            server.remote_partial_paths()
        );
        assert!(server.remote_file_exists("/upload/empty.txt"));
    }

    #[tokio::test]
    async fn upload_missing_local_file_returns_upload_failed() {
        // Given: a local path that does not exist
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("missing.txt");

        // When: upload is called for the missing local file
        let err = client
            .upload(&local_path, "/upload/missing.txt")
            .await
            .unwrap_err();

        // Then: UploadFailed is returned with a non-empty message and nothing is written remotely
        assert!(matches!(err, SftpError::UploadFailed { .. }));
        assert!(
            !err.to_string().is_empty(),
            "error message must not be empty"
        );
        assert!(
            !server.remote_file_exists("/upload/missing.txt"),
            "final remote file must not exist after failed upload"
        );
        assert!(
            server.remote_partial_paths().is_empty(),
            "partial remote files must not remain: {:?}",
            server.remote_partial_paths()
        );
    }

    #[tokio::test]
    async fn upload_to_missing_parent_fails_without_creating_it() {
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("missing-parent.txt");
        tokio::fs::write(&local_path, b"payload").await.unwrap();

        let err = client
            .upload(&local_path, "/does/not/exist/file.txt")
            .await
            .unwrap_err();

        assert!(
            matches!(err, SftpError::UploadFailed { .. }),
            "unexpected error: {err:?}"
        );
        assert!(!server.root.join("does").exists());
    }

    #[tokio::test]
    async fn walk_remote_directory_skips_unreadable_subdirectory() {
        // Given: a remote tree with a subdirectory whose OPENDIR fails
        let server = TestSftpServer::start().await;
        server.write_remote_file("/walk/a.txt", b"a").await;
        server
            .write_remote_file("/walk/locked/secret.txt", b"secret")
            .await;
        server.write_remote_file("/walk/b.txt", b"b").await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        // When: the walk hits the unreadable subdirectory (path-specific
        // one-shot OPENDIR failure) — the root and other children still list.
        *server.failures.fail_opendir_path.lock().unwrap() = Some("/walk/locked".to_string());
        let result = walk_remote_directory(&client, "/walk").await.unwrap();

        // Then: readable files are collected, and the failed subdirectory is
        // reported as skipped rather than aborting the whole walk.
        let relatives: Vec<_> = result
            .files
            .iter()
            .map(|entry| entry.relative_path.to_string_lossy().into_owned())
            .collect();
        assert!(relatives.contains(&"a.txt".to_string()));
        assert!(relatives.contains(&"b.txt".to_string()));
        assert!(!relatives.iter().any(|p| p.contains("locked")));

        assert_eq!(
            result.skipped.len(),
            1,
            "unreadable subdirectory must be skipped: {:?}",
            result.skipped
        );
        assert!(result.skipped[0].path.to_string_lossy().contains("locked"));
    }

    #[tokio::test]
    async fn walk_remote_directory_rejects_parent_segments() {
        // Given: a connected SFTP client
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        // When: walk is requested with a parent-directory segment
        let err = walk_remote_directory(&client, "/walk/../secret")
            .await
            .unwrap_err();

        // Then: InvalidRemotePath is returned
        assert!(
            matches!(err, SftpError::InvalidRemotePath { .. }),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn walk_remote_directory_lists_each_directory_once() {
        // Given: `/walkonce/top.txt` and `/walkonce/nested/inner.txt`
        // (same tree as walk_remote_directory_collects_nested_files)
        let server = TestSftpServer::start().await;
        server.write_remote_file("/walkonce/top.txt", b"a").await;
        server
            .write_remote_file("/walkonce/nested/inner.txt", b"b")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        // When: the remote directory is walked
        let entries = walk_remote_directory(&client, "/walkonce")
            .await
            .unwrap()
            .files;

        // Then: both files are collected and each directory is listed once
        // (no discarded root listing).
        assert_eq!(entries.len(), 2);
        let relatives: Vec<_> = entries
            .iter()
            .map(|entry| entry.relative_path.to_string_lossy().into_owned())
            .collect();
        assert!(
            relatives.contains(&"top.txt".to_string()),
            "missing top.txt: {relatives:?}"
        );
        assert!(
            relatives.contains(&"nested/inner.txt".to_string()),
            "missing nested/inner.txt: {relatives:?}"
        );
        assert_eq!(
            server.opendir_count(),
            2,
            "expected one OPENDIR per directory (root + nested), got {}",
            server.opendir_count()
        );
    }

    #[tokio::test]
    async fn walk_remote_directory_lists_empty_directory_once() {
        // Given: an empty remote directory
        let server = TestSftpServer::start().await;
        tokio::fs::create_dir_all(server.root.join("emptyonce"))
            .await
            .unwrap();
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        // When: the empty directory is walked
        let entries = walk_remote_directory(&client, "/emptyonce")
            .await
            .unwrap()
            .files;

        // Then: no files are collected and the empty root is listed once
        assert!(
            entries.is_empty(),
            "expected no files in empty directory, got {entries:?}"
        );
        assert_eq!(
            server.opendir_count(),
            1,
            "expected one OPENDIR for the empty root, got {}",
            server.opendir_count()
        );
    }

    #[tokio::test]
    async fn walk_remote_directory_missing_path_opens_directory_once() {
        // Given: a remote path that does not exist
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        // When: a missing directory is walked
        let err = walk_remote_directory(&client, "/missingonce")
            .await
            .unwrap_err();

        // Then: ListFailed is returned (not DownloadFailed) after a single OPENDIR
        assert!(matches!(err, SftpError::ListFailed { .. }));
        assert!(
            !matches!(err, SftpError::DownloadFailed { .. }),
            "unexpected download fallback error: {err}"
        );
        assert_eq!(
            server.opendir_count(),
            1,
            "expected one OPENDIR for the failed list, got {}",
            server.opendir_count()
        );
    }

    #[tokio::test]
    async fn walk_remote_directory_file_path_returns_list_failed() {
        // Given: a remote file (not a directory)
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/notadir/file.txt", b"payload")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        // When: walk is requested on the file path
        let err = walk_remote_directory(&client, "/notadir/file.txt")
            .await
            .unwrap_err();

        // Then: ListFailed is returned because the path is not a directory
        assert!(
            matches!(err, SftpError::ListFailed { .. }),
            "unexpected error: {err:?}"
        );
        assert!(
            !err.to_string().is_empty(),
            "error message must not be empty"
        );
        assert!(
            server.opendir_count() <= 1,
            "file-path walk must OPENDIR at most once, got {}",
            server.opendir_count()
        );
    }

    #[tokio::test]
    async fn upload_rejects_parent_segments_in_remote_path() {
        // Given: an existing local file and a traversal remote path
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("source.txt");
        tokio::fs::write(&local_path, b"should not escape")
            .await
            .unwrap();

        // When: upload is called with a parent-directory segment in the remote path
        let err = client
            .upload(&local_path, "/upload/../escape.txt")
            .await
            .unwrap_err();

        // Then: the public upload API rejects traversal and does not create escape.txt
        assert!(
            matches!(err, SftpError::InvalidRemotePath { .. }),
            "unexpected error: {err:?}"
        );
        assert!(
            !server.remote_file_exists("/escape.txt"),
            "traversal must not create /escape.txt"
        );
        assert!(
            !server.remote_file_exists("/upload/escape.txt"),
            "traversal must not create /upload/escape.txt"
        );
    }

    #[tokio::test]
    #[ignore]
    async fn bench_walk_remote_directory_counts_opendir() {
        // Given: root `/benchwalk` with 40 child directories, each containing one file
        const CHILD_DIR_COUNT: usize = 40;
        let server = TestSftpServer::start().await;
        for index in 0..CHILD_DIR_COUNT {
            let remote_path = format!("/benchwalk/dir{index:02}/file.txt");
            server.write_remote_file(&remote_path, b"x").await;
        }
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        // When: walk_remote_directory collects files under /benchwalk
        let started = std::time::Instant::now();
        let entries = walk_remote_directory(&client, "/benchwalk")
            .await
            .unwrap()
            .files;
        let elapsed_ms = started.elapsed().as_millis();

        // Then: collected file count is 40; elapsed time and OPENDIR count are reported
        assert_eq!(entries.len(), CHILD_DIR_COUNT);
        eprintln!(
            "bench_walk_remote_directory_counts_opendir elapsed_ms={elapsed_ms} opendir_count={}",
            server.opendir_count()
        );
    }

    #[tokio::test]
    #[ignore]
    async fn bench_upload_32mib_default_chunk() {
        // Given: a connected client, a 1 MiB warmup file, and a 32 MiB zero-filled payload
        const WARMUP_BYTES: usize = 1024 * 1024;
        const BENCH_BYTES: usize = 32 * 1024 * 1024;
        let chunk_size = crate::config::DEFAULT_TRANSFER_CHUNK_SIZE_BYTES;
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let warmup_path = local_dir.path().join("warmup.bin");
        let payload_path = local_dir.path().join("payload.bin");
        tokio::fs::write(&warmup_path, vec![0_u8; WARMUP_BYTES])
            .await
            .unwrap();
        tokio::fs::write(&payload_path, vec![0_u8; BENCH_BYTES])
            .await
            .unwrap();
        client
            .upload_cancellable(
                &warmup_path,
                "/bench/warmup.bin",
                chunk_size,
                TransferOverwritePolicy::Replace,
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();

        // When: the 32 MiB file is uploaded with the default chunk size and noop callbacks
        let started = std::time::Instant::now();
        client
            .upload_cancellable(
                &payload_path,
                "/bench/payload.bin",
                chunk_size,
                TransferOverwritePolicy::Replace,
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        let elapsed_ms = started.elapsed().as_millis();

        // Then: remote size matches and elapsed wall time is reported
        let remote_size = client.remote_file_size("/bench/payload.bin").await.unwrap();
        assert_eq!(remote_size, BENCH_BYTES as u64);
        eprintln!("bench_upload_32mib_default_chunk elapsed_ms={elapsed_ms}");
    }

    #[tokio::test]
    #[ignore]
    async fn bench_upload_32mib_with_mutex_progress() {
        // Given: a connected client, warmup, 32 MiB payload, and Mutex callbacks like TransferManager
        const WARMUP_BYTES: usize = 1024 * 1024;
        const BENCH_BYTES: usize = 32 * 1024 * 1024;
        let chunk_size = crate::config::DEFAULT_TRANSFER_CHUNK_SIZE_BYTES;
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let warmup_path = local_dir.path().join("warmup.bin");
        let payload_path = local_dir.path().join("payload.bin");
        tokio::fs::write(&warmup_path, vec![0_u8; WARMUP_BYTES])
            .await
            .unwrap();
        tokio::fs::write(&payload_path, vec![0_u8; BENCH_BYTES])
            .await
            .unwrap();
        client
            .upload_cancellable(
                &warmup_path,
                "/bench/warmup.bin",
                chunk_size,
                TransferOverwritePolicy::Replace,
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        let transferred = std::sync::Mutex::new(0_u64);

        // When: the 32 MiB file is uploaded while locking Mutex on every progress check
        let started = std::time::Instant::now();
        client
            .upload_cancellable(
                &payload_path,
                "/bench/payload-mutex.bin",
                chunk_size,
                TransferOverwritePolicy::Replace,
                CancellationToken::new(),
                |bytes| {
                    *transferred
                        .lock()
                        .expect("progress mutex should not be poisoned") = bytes;
                },
            )
            .await
            .unwrap();
        let elapsed_ms = started.elapsed().as_millis();

        // Then: remote size matches and elapsed wall time is reported
        let remote_size = client
            .remote_file_size("/bench/payload-mutex.bin")
            .await
            .unwrap();
        assert_eq!(remote_size, BENCH_BYTES as u64);
        eprintln!("bench_upload_32mib_with_mutex_progress elapsed_ms={elapsed_ms}");
    }

    #[tokio::test]
    #[ignore]
    async fn bench_download_32mib_pipelined_depth64() {
        // Given: a 32 MiB remote file and a connected client
        const BENCH_BYTES: usize = 32 * 1024 * 1024;
        let chunk_size = crate::config::DEFAULT_TRANSFER_CHUNK_SIZE_BYTES;
        let pipeline_depth = crate::config::DEFAULT_TRANSFER_DOWNLOAD_PIPELINE_DEPTH;
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        server
            .write_remote_file("/bench/full.bin", &vec![0xAB_u8; BENCH_BYTES])
            .await;

        // When: the 32 MiB file is downloaded with a default-depth pipeline
        let started = std::time::Instant::now();
        client
            .download_cancellable(
                "/bench/full.bin",
                &local_dir.path().join("full.bin"),
                chunk_size,
                pipeline_depth,
                TransferOverwritePolicy::Replace,
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        let elapsed_ms = started.elapsed().as_millis();

        // Then: local file matches the remote size and elapsed time is reported
        let local_size = tokio::fs::metadata(local_dir.path().join("full.bin"))
            .await
            .unwrap()
            .len();
        assert_eq!(local_size, BENCH_BYTES as u64);
        eprintln!("bench_download_32mib_pipelined_depth64 elapsed_ms={elapsed_ms}");
    }

    #[tokio::test]
    #[ignore]
    async fn bench_download_32mib_pipelined_depth1() {
        // Given: a 32 MiB remote file and a connected client
        const BENCH_BYTES: usize = 32 * 1024 * 1024;
        let chunk_size = crate::config::DEFAULT_TRANSFER_CHUNK_SIZE_BYTES;
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        server
            .write_remote_file("/bench/full.bin", &vec![0xAB_u8; BENCH_BYTES])
            .await;

        // When: the 32 MiB file is downloaded with a depth-1 pipeline
        // (approximates the old non-pipelined read loop)
        let started = std::time::Instant::now();
        client
            .download_cancellable(
                "/bench/full.bin",
                &local_dir.path().join("full.bin"),
                chunk_size,
                1,
                TransferOverwritePolicy::Replace,
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        let elapsed_ms = started.elapsed().as_millis();

        // Then: local file matches the remote size and elapsed time is reported
        let local_size = tokio::fs::metadata(local_dir.path().join("full.bin"))
            .await
            .unwrap()
            .len();
        assert_eq!(local_size, BENCH_BYTES as u64);
        eprintln!("bench_download_32mib_pipelined_depth1 elapsed_ms={elapsed_ms}");
    }

    #[tokio::test]
    #[ignore]
    async fn bench_download_high_latency_depth1() {
        // Given: a remote file, a connected client, and ~5 ms per-read latency
        const BENCH_BYTES: usize = 32 * 1024 * 1024;
        let chunk_size = crate::config::DEFAULT_TRANSFER_CHUNK_SIZE_BYTES;
        let server = TestSftpServer::start().await;
        server
            .failures
            .read_delay_ms
            .store(5, std::sync::atomic::Ordering::SeqCst);
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        server
            .write_remote_file("/bench/full.bin", &vec![0xAB_u8; BENCH_BYTES])
            .await;

        // When: the file is downloaded serially (depth-1 pipeline)
        let started = std::time::Instant::now();
        client
            .download_cancellable(
                "/bench/full.bin",
                &local_dir.path().join("full.bin"),
                chunk_size,
                1,
                TransferOverwritePolicy::Replace,
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        let elapsed_ms = started.elapsed().as_millis();

        // Then: completion time is reported (dominated by latency x chunks)
        assert_eq!(
            tokio::fs::metadata(local_dir.path().join("full.bin"))
                .await
                .unwrap()
                .len(),
            BENCH_BYTES as u64
        );
        eprintln!("bench_download_high_latency_depth1 elapsed_ms={elapsed_ms}");
    }

    #[tokio::test]
    #[ignore]
    async fn bench_download_high_latency_depth64() {
        // Given: a remote file, a connected client, and ~5 ms per-read latency
        const BENCH_BYTES: usize = 32 * 1024 * 1024;
        let chunk_size = crate::config::DEFAULT_TRANSFER_CHUNK_SIZE_BYTES;
        let pipeline_depth = crate::config::DEFAULT_TRANSFER_DOWNLOAD_PIPELINE_DEPTH;
        let server = TestSftpServer::start().await;
        server
            .failures
            .read_delay_ms
            .store(5, std::sync::atomic::Ordering::SeqCst);
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        server
            .write_remote_file("/bench/full.bin", &vec![0xAB_u8; BENCH_BYTES])
            .await;

        // When: the file is downloaded with a pipelined depth of 64
        let started = std::time::Instant::now();
        client
            .download_cancellable(
                "/bench/full.bin",
                &local_dir.path().join("full.bin"),
                chunk_size,
                pipeline_depth,
                TransferOverwritePolicy::Replace,
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        let elapsed_ms = started.elapsed().as_millis();

        // Then: completion time is reported (latency hidden by pipelining)
        assert_eq!(
            tokio::fs::metadata(local_dir.path().join("full.bin"))
                .await
                .unwrap()
                .len(),
            BENCH_BYTES as u64
        );
        eprintln!("bench_download_high_latency_depth64 elapsed_ms={elapsed_ms}");
    }

    /// One-way delay line: bytes leave `delay` after they arrive, preserving
    /// inter-arrival gaps so multiple in-flight SFTP packets experience RTT
    /// rather than serialized server-side sleeps.
    async fn delay_copy<R, W>(mut reader: R, mut writer: W, delay: Duration)
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        let mut pending: VecDeque<(Instant, Vec<u8>)> = VecDeque::new();
        let mut buf = vec![0_u8; 64 * 1024];
        let mut eof = false;
        loop {
            while let Some((when, _)) = pending.front() {
                if Instant::now() < *when {
                    break;
                }
                let data = pending.pop_front().unwrap().1;
                if writer.write_all(&data).await.is_err() {
                    return;
                }
            }
            if eof && pending.is_empty() {
                let _ = writer.shutdown().await;
                return;
            }
            if eof {
                let wait = pending
                    .front()
                    .map(|(when, _)| when.saturating_duration_since(Instant::now()))
                    .unwrap_or(Duration::ZERO);
                tokio::time::sleep(wait).await;
                continue;
            }
            if let Some((when, _)) = pending.front() {
                let wait = when.saturating_duration_since(Instant::now());
                tokio::select! {
                    n = reader.read(&mut buf) => {
                        match n {
                            Ok(0) | Err(_) => eof = true,
                            Ok(n) => pending.push_back((Instant::now() + delay, buf[..n].to_vec())),
                        }
                    }
                    _ = tokio::time::sleep(wait) => {}
                }
            } else {
                match reader.read(&mut buf).await {
                    Ok(0) | Err(_) => eof = true,
                    Ok(n) => pending.push_back((Instant::now() + delay, buf[..n].to_vec())),
                }
            }
        }
    }

    async fn spawn_tcp_delay_proxy(upstream: SocketAddr, one_way: Duration) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((client, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let Ok(server) = TcpStream::connect(upstream).await else {
                        return;
                    };
                    let _ = client.set_nodelay(true);
                    let _ = server.set_nodelay(true);
                    let (client_reader, client_writer) = client.into_split();
                    let (server_reader, server_writer) = server.into_split();
                    let to_server = tokio::spawn(delay_copy(client_reader, server_writer, one_way));
                    let to_client = tokio::spawn(delay_copy(server_reader, client_writer, one_way));
                    let _ = tokio::join!(to_server, to_client);
                });
            }
        });
        addr
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn bench_upload_rtt_proxy_depth8_vs_64() {
        // Given: a 16 MiB local file and ~40 ms RTT (20 ms each way).
        const BENCH_BYTES: usize = 16 * 1024 * 1024;
        let chunk_size = DEFAULT_TRANSFER_CHUNK_SIZE_BYTES;
        let one_way = Duration::from_millis(20);
        let server = TestSftpServer::start().await;
        let proxy_addr = spawn_tcp_delay_proxy(server.addr, one_way).await;
        let depth8_session = server
            .connect_session_to_with_upload_pipeline_depth(proxy_addr.port(), 8)
            .await;
        let depth64_session = server
            .connect_session_to_with_upload_pipeline_depth(proxy_addr.port(), 64)
            .await;
        let depth8_client = SftpClient::new(&depth8_session);
        let depth64_client = SftpClient::new(&depth64_session);
        let local_dir = tempfile::tempdir().unwrap();
        let payload_path = local_dir.path().join("upload-rtt.bin");
        tokio::fs::write(&payload_path, vec![0xAB_u8; BENCH_BYTES])
            .await
            .unwrap();

        let mut depth8_ms = Vec::new();
        let mut depth64_ms = Vec::new();
        for round in 0..3 {
            let depth8_remote = format!("/bench/upload-depth8-{round}.bin");
            let started = Instant::now();
            depth8_client
                .upload_cancellable(
                    &payload_path,
                    &depth8_remote,
                    chunk_size,
                    TransferOverwritePolicy::Replace,
                    CancellationToken::new(),
                    |_| {},
                )
                .await
                .unwrap();
            let elapsed_ms = started.elapsed().as_millis();
            assert_eq!(
                depth8_client
                    .remote_file_size(&depth8_remote)
                    .await
                    .unwrap(),
                BENCH_BYTES as u64
            );
            depth8_ms.push(elapsed_ms);

            let depth64_remote = format!("/bench/upload-depth64-{round}.bin");
            let started = Instant::now();
            depth64_client
                .upload_cancellable(
                    &payload_path,
                    &depth64_remote,
                    chunk_size,
                    TransferOverwritePolicy::Replace,
                    CancellationToken::new(),
                    |_| {},
                )
                .await
                .unwrap();
            let elapsed_ms = started.elapsed().as_millis();
            assert_eq!(
                depth64_client
                    .remote_file_size(&depth64_remote)
                    .await
                    .unwrap(),
                BENCH_BYTES as u64
            );
            depth64_ms.push(elapsed_ms);
        }

        let depth8_mean = depth8_ms.iter().sum::<u128>() / depth8_ms.len() as u128;
        let depth64_mean = depth64_ms.iter().sum::<u128>() / depth64_ms.len() as u128;
        eprintln!(
            "bench_upload_rtt_proxy summary one_way_ms=20 bytes={BENCH_BYTES} depth8_ms={depth8_ms:?} depth64_ms={depth64_ms:?} depth8_mean_ms={depth8_mean} depth64_mean_ms={depth64_mean}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn bench_download_rtt_proxy_depth1_vs_64() {
        // Given: 16 MiB remote file, ~40 ms RTT (20 ms each way) on the TCP path
        const BENCH_BYTES: usize = 16 * 1024 * 1024;
        const WARMUP_BYTES: usize = 256 * 1024;
        let chunk_size = crate::config::DEFAULT_TRANSFER_CHUNK_SIZE_BYTES;
        let one_way = Duration::from_millis(20);
        let server = TestSftpServer::start().await;
        let proxy_addr = spawn_tcp_delay_proxy(server.addr, one_way).await;
        let session = server.connect_session_to(proxy_addr.port()).await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        server
            .write_remote_file("/bench/warmup.bin", &vec![0xCD_u8; WARMUP_BYTES])
            .await;
        server
            .write_remote_file("/bench/full.bin", &vec![0xAB_u8; BENCH_BYTES])
            .await;
        client
            .download_cancellable(
                "/bench/warmup.bin",
                &local_dir.path().join("warmup.bin"),
                chunk_size,
                64,
                TransferOverwritePolicy::Replace,
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();

        let mut depth1_ms = Vec::new();
        let mut depth64_ms = Vec::new();
        for round in 0..3 {
            for depth in [1_usize, 64_usize] {
                let local_path = local_dir.path().join(format!("full-d{depth}-r{round}.bin"));
                let started = Instant::now();
                client
                    .download_cancellable(
                        "/bench/full.bin",
                        &local_path,
                        chunk_size,
                        depth,
                        TransferOverwritePolicy::Replace,
                        CancellationToken::new(),
                        |_| {},
                    )
                    .await
                    .unwrap();
                let elapsed_ms = started.elapsed().as_millis();
                let local_size = tokio::fs::metadata(&local_path).await.unwrap().len();
                assert_eq!(local_size, BENCH_BYTES as u64);
                eprintln!(
                    "bench_download_rtt_proxy round={round} depth={depth} elapsed_ms={elapsed_ms}"
                );
                if depth == 1 {
                    depth1_ms.push(elapsed_ms);
                } else {
                    depth64_ms.push(elapsed_ms);
                }
            }
        }
        let mean1 = depth1_ms.iter().sum::<u128>() / depth1_ms.len() as u128;
        let mean64 = depth64_ms.iter().sum::<u128>() / depth64_ms.len() as u128;
        eprintln!(
            "bench_download_rtt_proxy summary one_way_ms=20 bytes={BENCH_BYTES} mean_depth1_ms={mean1} mean_depth64_ms={mean64}"
        );
    }

    fn system_time_secs(time: std::time::SystemTime) -> u64 {
        time.duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn download_preserves_remote_mtime_and_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/metadata/file.bin", b"metadata")
            .await;
        let remote_path = server.root.join("metadata/file.bin");
        let expected_mtime = 1_700_000_123;
        std::fs::File::open(&remote_path)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_accessed(
                        std::time::UNIX_EPOCH + std::time::Duration::from_secs(expected_mtime),
                    )
                    .set_modified(
                        std::time::UNIX_EPOCH + std::time::Duration::from_secs(expected_mtime),
                    ),
            )
            .unwrap();
        std::fs::set_permissions(&remote_path, std::fs::Permissions::from_mode(0o750)).unwrap();

        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.bin");

        client
            .download("/metadata/file.bin", &local_path)
            .await
            .unwrap();

        let local_metadata = std::fs::metadata(&local_path).unwrap();
        assert_eq!(
            system_time_secs(local_metadata.modified().unwrap()),
            expected_mtime
        );
        assert_eq!(local_metadata.permissions().mode() & 0o7777, 0o750);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn upload_preserves_followed_symlink_target_metadata() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let server = TestSftpServer::start().await;
        server.create_remote_dir("/metadata").await;
        let session = server.connect_session().await;
        // Real servers require the remote parent to exist (issue #658).
        server.write_remote_file("/metadata/.keep", b"").await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let target_path = local_dir.path().join("target.sh");
        let symlink_path = local_dir.path().join("source.sh");
        let expected_mtime = 1_700_000_456;
        std::fs::write(&target_path, b"#!/bin/sh\necho metadata\n").unwrap();
        std::fs::File::open(&target_path)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_accessed(
                        std::time::UNIX_EPOCH + std::time::Duration::from_secs(expected_mtime),
                    )
                    .set_modified(
                        std::time::UNIX_EPOCH + std::time::Duration::from_secs(expected_mtime),
                    ),
            )
            .unwrap();
        std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(0o710)).unwrap();
        symlink(&target_path, &symlink_path).unwrap();

        client
            .upload(&symlink_path, "/metadata/source.sh")
            .await
            .unwrap();

        let remote_metadata = std::fs::metadata(server.root.join("metadata/source.sh")).unwrap();
        assert_eq!(
            system_time_secs(remote_metadata.modified().unwrap()),
            expected_mtime
        );
        assert_eq!(remote_metadata.permissions().mode() & 0o7777, 0o710);
    }

    #[cfg(unix)]
    #[test]
    fn downloaded_metadata_applies_mode_zero() {
        use std::os::unix::fs::PermissionsExt;

        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("mode-zero.txt");
        std::fs::write(&local_path, b"locked").unwrap();
        let mut attrs = russh_sftp::protocol::FileAttributes::empty();
        attrs.permissions = Some(0);

        apply_downloaded_metadata(&local_path, &attrs);

        assert_eq!(
            std::fs::metadata(&local_path).unwrap().permissions().mode() & 0o7777,
            0
        );
    }

    #[tokio::test]
    async fn set_metadata_propagates_server_failure() {
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/metadata/failure.txt", b"data")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        server.failures.fail_setstat.store(true, Ordering::SeqCst);

        let mut attrs = russh_sftp::protocol::FileAttributes::empty();
        attrs.mtime = Some(1_700_000_789);
        let err = client
            .set_metadata("/metadata/failure.txt", attrs)
            .await
            .unwrap_err();

        assert!(matches!(err, SftpError::Other(_)), "{err:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn set_metadata_sets_times_without_read_permission() {
        use std::os::unix::fs::PermissionsExt;

        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/metadata/write-only.txt", b"data")
            .await;
        let path = server.root.join("metadata/write-only.txt");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o200)).unwrap();

        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let mut attrs = russh_sftp::protocol::FileAttributes::empty();
        attrs.atime = Some(1_700_000_123);
        attrs.mtime = Some(1_700_000_123);

        client
            .set_metadata("/metadata/write-only.txt", attrs)
            .await
            .expect("owner may set file times without read permission");

        let metadata = std::fs::metadata(&path).unwrap();
        let expected = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_123);
        assert_eq!(metadata.modified().unwrap(), expected);
        assert_eq!(metadata.permissions().mode() & 0o7777, 0o200);
    }

    #[tokio::test]
    async fn upload_succeeds_when_metadata_preservation_fails() {
        let server = TestSftpServer::start().await;
        server.create_remote_dir("/metadata").await;
        let session = server.connect_session().await;
        // Real servers require the remote parent to exist (issue #658).
        server.write_remote_file("/metadata/.keep", b"").await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("best-effort.txt");
        tokio::fs::write(&local_path, b"payload").await.unwrap();
        server.failures.fail_setstat.store(true, Ordering::SeqCst);

        client
            .upload(&local_path, "/metadata/best-effort.txt")
            .await
            .unwrap();

        assert_eq!(
            tokio::fs::read(server.root.join("metadata/best-effort.txt"))
                .await
                .unwrap(),
            b"payload"
        );
    }

    #[tokio::test]
    async fn stat_reports_permissions_uid_gid() {
        // Given: a remote file created by the test server
        // When: stat is called without following symlinks
        // Then: the returned record carries permission/uid/gid when available
        let server = TestSftpServer::start().await;
        server.write_remote_file("/stat/perm.txt", b"data").await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        let file = client.stat("/stat/perm.txt", false).await.unwrap();
        assert_eq!(file.name, "perm.txt");
        assert!(!file.is_directory);
        assert_eq!(file.size, 4);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};

            let metadata = std::fs::metadata(server.root.join("stat/perm.txt")).unwrap();
            assert_eq!(
                file.permissions,
                Some(metadata.permissions().mode() & 0o777)
            );
            assert_eq!(file.uid, Some(metadata.uid()));
            assert_eq!(file.gid, Some(metadata.gid()));
        }
    }

    #[tokio::test]
    async fn set_permissions_changes_remote_mode() {
        // Given: a remote file
        // When: set_permissions is called with a new mode
        // Then: the server reports the new permission bits
        let server = TestSftpServer::start().await;
        server.write_remote_file("/stat/mode.txt", b"data").await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        client
            .set_permissions("/stat/mode.txt", 0o600)
            .await
            .unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(server.root.join("stat/mode.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "expected mode 0600, got {mode:o}");
        }
    }

    #[tokio::test]
    async fn stat_follows_symlink_by_default() {
        // Given: a symlink pointing to a directory
        // When: stat(follow_symlinks=true) is called
        // Then: the target directory's metadata is returned
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/stat/link-target/file.txt", b"data")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        client
            .sftp()
            .symlink("/stat/my_link", "/stat/link-target")
            .await
            .unwrap();

        let file = client.stat("/stat/my_link", true).await.unwrap();
        assert!(
            file.is_directory,
            "following a dir symlink should report dir"
        );
        assert!(
            !file.is_symlink,
            "followed symlink should not report is_symlink"
        );
    }

    #[tokio::test]
    async fn stat_without_follow_reports_symlink_and_target() {
        // Given: a symlink pointing to a directory
        // When: stat(follow_symlinks=false) is called
        // Then: is_symlink is true and the target is resolved
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/stat/link-target2/file.txt", b"data")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        client
            .sftp()
            .symlink("/stat/my_link2", "/stat/link-target2")
            .await
            .unwrap();

        let file = client.stat("/stat/my_link2", false).await.unwrap();
        assert!(
            file.is_symlink,
            "lstat of a symlink should report is_symlink"
        );
        assert!(
            file.symlink_target.is_some(),
            "read_link should resolve the target"
        );
        assert_eq!(
            file.symlink_target_is_dir,
            Some(true),
            "target should resolve to a directory"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stat_resolves_relative_symlink_target_from_link_parent() {
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/stat/target-dir/file.txt", b"data")
            .await;
        server.create_remote_dir("/stat/links").await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        client
            .sftp()
            .symlink("/stat/links/relative", "../target-dir")
            .await
            .unwrap();

        let file = client.stat("/stat/links/relative", false).await.unwrap();

        assert_eq!(file.symlink_target.as_deref(), Some("../target-dir"));
        assert_eq!(file.symlink_target_is_dir, Some(true));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stat_reports_unknown_target_kind_for_broken_symlink() {
        let server = TestSftpServer::start().await;
        server.create_remote_dir("/stat").await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        client
            .sftp()
            .symlink("/stat/broken", "missing-target")
            .await
            .unwrap();

        let file = client.stat("/stat/broken", false).await.unwrap();

        assert!(file.is_symlink);
        assert_eq!(file.symlink_target.as_deref(), Some("missing-target"));
        assert_eq!(file.symlink_target_is_dir, None);
    }

    #[tokio::test]
    async fn delete_entry_removes_empty_directory() {
        // Given: an empty remote directory
        // When: delete_entry is called with recursive=false
        // Then: the directory is removed
        let server = TestSftpServer::start().await;
        server.write_remote_file("/delete/empty/.keep", b"").await;
        // write_remote_file creates parents; simulate an empty dir by removing
        // the marker via the client.
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        client.delete("/delete/empty/.keep").await.unwrap();
        assert!(server.root.join("delete/empty").is_dir());

        let removed = client.delete_entry("/delete/empty", false).await.unwrap();
        assert_eq!(removed, 1);
        assert!(!server.root.join("delete/empty").exists());
    }

    #[tokio::test]
    async fn delete_entry_non_recursive_rejects_non_empty_directory() {
        // Given: a remote directory containing a file
        // When: delete_entry is called with recursive=false
        // Then: DirectoryNotEmpty is returned and nothing is removed
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/delete/nonempty/file.txt", b"x")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        let err = client
            .delete_entry("/delete/nonempty", false)
            .await
            .unwrap_err();
        assert!(
            matches!(err, SftpError::DirectoryNotEmpty { .. }),
            "unexpected error: {err:?}"
        );
        assert!(server.remote_file_exists("/delete/nonempty/file.txt"));
    }

    #[tokio::test]
    async fn delete_entry_recursive_removes_nested_tree() {
        // Given: a remote tree with nested files
        // When: delete_entry is called with recursive=true
        // Then: every file and directory is removed and the count is correct
        let server = TestSftpServer::start().await;
        server.write_remote_file("/delete/tree/a.txt", b"a").await;
        server
            .write_remote_file("/delete/tree/sub/b.txt", b"b")
            .await;
        server
            .write_remote_file("/delete/tree/sub/deep/c.txt", b"c")
            .await;

        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        assert!(server.root.join("delete/tree/sub/deep").is_dir());
        let removed = client.delete_entry("/delete/tree", true).await.unwrap();

        // Files: a.txt, b.txt, c.txt; dirs: sub, deep, tree => 6
        assert_eq!(removed, 6);
        assert!(!server.remote_file_exists("/delete/tree/a.txt"));
        assert!(!server.remote_file_exists("/delete/tree/sub/b.txt"));
        assert!(!server.remote_file_exists("/delete/tree/sub/deep/c.txt"));
        // Issue #839 F45: assert directories themselves are removed, not only files.
        assert!(!server.root.join("delete/tree/sub/deep").exists());
        assert!(!server.root.join("delete/tree/sub").exists());
        assert!(!server.root.join("delete/tree").exists());
    }

    #[tokio::test]
    async fn delete_entry_symlink_removes_link_not_target() {
        // Given: a symlink pointing into a directory that has a file
        // When: delete_entry removes the symlink (recursive=true not descending)
        // Then: the link is removed and the target survives
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/delete/symlink/target.txt", b"t")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        // Create a symlink on the server (SFTP SYMLINK).
        client
            .sftp()
            .symlink("/delete/symlink/a_link", "/delete/symlink/target.txt")
            .await
            .unwrap();
        assert!(std::fs::symlink_metadata(server.root.join("delete/symlink/a_link")).is_ok());

        let removed = client
            .delete_entry("/delete/symlink/a_link", true)
            .await
            .unwrap();
        assert_eq!(removed, 1);
        assert!(
            std::fs::symlink_metadata(server.root.join("delete/symlink/a_link")).is_err(),
            "symlink itself must be removed (issue #839 F45)"
        );
        assert!(server.remote_file_exists("/delete/symlink/target.txt"));
    }

    #[tokio::test]
    async fn delete_entry_respects_max_depth_limit() {
        // Given: a deep tree and a depth limit
        // When: delete_entry walks beyond the limit
        // Then: DirectoryWalkLimitExceeded is returned
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/delete/deep/level1/level2/file.txt", b"x")
            .await;

        let session = server.connect_session().await;
        let limits = crate::DirectoryWalkLimits {
            max_depth: 1,
            ..Default::default()
        };
        let client = SftpClient::new(&session).with_directory_walk_limits(limits);

        let err = client.delete_entry("/delete/deep", true).await.unwrap_err();
        assert!(
            matches!(err, SftpError::DirectoryWalkLimitExceeded { .. }),
            "unexpected error: {err:?}"
        );
    }

    /// Pipe an OpenSSH `sftp-server` child process into an SFTP session so
    /// extension behaviour can be verified against the reference server.
    struct SftpServerStdio {
        stdout: tokio::process::ChildStdout,
        stdin: tokio::process::ChildStdin,
    }

    impl tokio::io::AsyncRead for SftpServerStdio {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.stdout).poll_read(cx, buf)
        }
    }

    impl tokio::io::AsyncWrite for SftpServerStdio {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.stdin).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.stdin).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.stdin).poll_shutdown(cx)
        }
    }

    fn openssh_sftp_server_path() -> Option<std::path::PathBuf> {
        [
            "/usr/libexec/sftp-server",
            "/usr/lib/sftp-server",
            "/usr/lib/openssh/sftp-server",
            "/usr/libexec/openssh/sftp-server",
        ]
        .into_iter()
        .map(std::path::PathBuf::from)
        .find(|path| path.exists())
    }

    struct StaticAuthPrompt {
        answer: Option<String>,
    }

    impl crate::ssh::AuthPromptHandler for StaticAuthPrompt {
        fn prompt(
            &self,
            _name: &str,
            _instructions: &str,
            prompts: &[crate::ssh::KbdInteractivePrompt],
        ) -> Vec<Option<String>> {
            prompts.iter().map(|_| self.answer.clone()).collect()
        }
    }

    #[tokio::test]
    async fn keyboard_interactive_auth_succeeds_after_password_rejected() {
        // Given: a server that rejects passwords and only offers
        // keyboard-interactive (PasswordAuthentication no)
        let server = TestSftpServer::start().await;
        let prompt = Arc::new(StaticAuthPrompt {
            answer: Some(KEYBOARD_INTERACTIVE_SECRET.to_string()),
        });

        // When: connecting with a wrong password but a working prompt handler
        let session = server
            .connect_session_with_auth_prompt(prompt, "wrong-password")
            .await
            .expect("keyboard-interactive fallback must authenticate");

        // Then: the resulting session is usable
        let client = SftpClient::new(&session);
        client.canonicalize_path(".").await.unwrap();
    }

    #[tokio::test]
    async fn keyboard_interactive_auth_cancelled_reports_plain_failure() {
        // Given: a keyboard-interactive-only server and a prompt the user cancels
        let server = TestSftpServer::start().await;
        let prompt = Arc::new(StaticAuthPrompt { answer: None });

        // When: connecting
        let result = server
            .connect_session_with_auth_prompt(prompt, "whatever")
            .await;

        // Then: a plain auth failure is surfaced
        let Err(err) = result else {
            panic!("expected the cancelled keyboard-interactive round to fail");
        };
        assert!(
            matches!(err, crate::error::AppError::Auth(AuthError::Failed { .. })),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn auth_without_remaining_methods_reports_method_unavailable() {
        // Given: a server that rejects every method without proposing any
        let server = TestSftpServer::start().await;
        server
            .failures
            .reject_all_auth
            .store(true, Ordering::SeqCst);

        let config = crate::config::AppConfig {
            known_hosts_path: server.known_hosts_path(),
            merge_openssh_known_hosts_on_connect: false,
            ..crate::config::AppConfig::default()
        };
        let known_hosts = Arc::new(tokio::sync::Mutex::new(
            crate::security::KnownHostsManager::load_or_empty(&config.known_hosts_path),
        ));
        let profile = crate::ssh::ConnectionProfile::with_password(
            "127.0.0.1",
            server.addr.port(),
            "test",
            "pw",
        );

        // When: connecting
        let result = crate::ssh::SshSession::connect(
            profile,
            &config,
            known_hosts,
            Arc::new(AcceptAllPromptProxy),
            None,
        )
        .await;

        // Then: the dedicated error is surfaced instead of a generic failure
        let Err(err) = result else {
            panic!("expected connection to fail with no remaining auth methods");
        };
        assert!(
            matches!(
                err,
                crate::error::AppError::Auth(AuthError::MethodUnavailable)
            ),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn upload_resumes_from_leftover_partial() {
        // Given: a leftover deterministic partial with the first bytes already
        // on the server (as after a timed-out or disconnected attempt)
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.bin");
        let payload: &[u8] = b"AAAABBBBCCCC";
        tokio::fs::write(&local_path, payload).await.unwrap();

        let remote = "/upload/file.bin";
        let local_display = local_path.display().to_string();
        let partial_local_name = format!(
            ".dockbridge-{}.partial",
            resume_partial_suffix(&local_display, remote)
        );
        server
            .write_remote_file(&format!("/upload/{partial_local_name}"), &payload[..4])
            .await;

        // A valid regular partial must still reopen for resume, rather than
        // silently falling back to a full upload.
        let resumed = PartialRemoteTransfer::begin_resume(
            &client,
            format!("/upload/{partial_local_name}"),
            4,
            &local_display,
            remote,
            TransferOverwritePolicy::default(),
        )
        .await
        .unwrap();
        assert!(resumed.is_some());
        drop(resumed);

        // When: the upload runs to the same paths
        server.failures.write_requests.lock().unwrap().clear();
        client.upload(&local_path, remote).await.unwrap();

        // Then: server received only the remaining 8 bytes starting at offset 4
        // (issue #839 F44), the destination carries the full payload, and no partial remains.
        let writes = server.failures.write_requests.lock().unwrap().clone();
        assert!(
            !writes.is_empty(),
            "resumed upload must write remaining bytes"
        );
        assert_eq!(
            writes[0].0, 4,
            "resumed upload must begin at offset 4, got {writes:?}"
        );
        let written_total: usize = writes.iter().map(|(_, len)| *len).sum();
        assert_eq!(
            written_total, 8,
            "resumed upload must transfer only remaining 8 bytes, got {writes:?}"
        );
        let contents = tokio::fs::read(server.root.join("upload/file.bin"))
            .await
            .unwrap();
        assert_eq!(contents, payload);
        assert!(server.remote_partial_paths().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn upload_restarts_without_following_partial_symlink() {
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.bin");
        let payload = b"AAAABBBBCCCC";
        tokio::fs::write(&local_path, payload).await.unwrap();
        let local = local_path.display().to_string();
        let remote = "/upload/file.bin";
        let partial_path = format!(
            "/upload/.dockbridge-{}.partial",
            resume_partial_suffix(&local, remote)
        );
        let planted_link = server.root.join(partial_path.trim_start_matches('/'));
        // Matching bytes and size would pass the old STAT/prefix checks and
        // allow the upload to append to this unrelated file through the link.
        server
            .write_remote_file("/upload/victim.bin", b"AAAA")
            .await;
        std::os::unix::fs::symlink("victim.bin", &planted_link).unwrap();

        assert_eq!(
            client
                .find_resumable_upload_offset(payload.len() as u64, "/upload", &local, remote)
                .await
                .unwrap(),
            None
        );
        // Recheck at reopen too, even if the caller already verified a prefix.
        let resumed = PartialRemoteTransfer::begin_resume(
            &client,
            partial_path,
            4,
            &local,
            remote,
            TransferOverwritePolicy::default(),
        )
        .await
        .unwrap();
        assert!(resumed.is_none());

        client.upload(&local_path, remote).await.unwrap();

        let destination = server.root.join("upload/file.bin");
        assert_eq!(tokio::fs::read(&destination).await.unwrap(), payload);
        assert!(tokio::fs::symlink_metadata(&destination)
            .await
            .unwrap()
            .is_file());
        assert_eq!(
            tokio::fs::read(server.root.join("upload/victim.bin"))
                .await
                .unwrap(),
            b"AAAA"
        );
        assert!(tokio::fs::symlink_metadata(&planted_link)
            .await
            .unwrap()
            .file_type()
            .is_symlink());
        // Only the pre-existing, rejected link remains; the fresh exclusive
        // partial used by the restarted upload was committed successfully.
        assert_eq!(server.remote_partial_paths(), vec![planted_link]);
    }

    #[tokio::test]
    async fn upload_cancels_while_resume_verification_is_waiting_for_read() {
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.bin");
        let chunk = super::RESUME_VERIFICATION_BYTES as usize;
        let payload = vec![b'A'; chunk * 3 + 17];
        tokio::fs::write(&local_path, &payload).await.unwrap();
        let remote = "/upload/file.bin";
        let partial_path = format!(
            "/upload/.dockbridge-{}.partial",
            resume_partial_suffix(&local_path.display().to_string(), remote)
        );
        let saved_prefix = &payload[..chunk * 2 + 3];
        server.write_remote_file(&partial_path, saved_prefix).await;
        server
            .write_remote_file(remote, b"existing destination")
            .await;
        server
            .failures
            .read_delay_ms
            .store(10_000, Ordering::SeqCst);
        let cancellation = CancellationToken::new();
        let transfer = client.upload_cancellable(
            &local_path,
            remote,
            DEFAULT_TRANSFER_CHUNK_SIZE_BYTES,
            TransferOverwritePolicy::Replace,
            cancellation.clone(),
            |_| panic!("verification must not upload bytes"),
        );
        let cancel_during_read = {
            let cancellation = cancellation.clone();
            let failures = Arc::clone(&server.failures);
            async move {
                tokio::time::timeout(Duration::from_secs(1), failures.read_started.notified())
                    .await
                    .expect("verification must reach the server READ handler");
                cancellation.cancel();
            }
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(transfer, cancel_during_read)
        })
        .await
        .expect("cancellation must interrupt the stalled verification READ");
        assert!(matches!(result, Err(SftpError::Cancelled)));
        let saved_partial = server.root.join(partial_path.trim_start_matches('/'));
        assert_eq!(tokio::fs::read(&saved_partial).await.unwrap(), saved_prefix);
        assert_eq!(
            tokio::fs::read(server.root.join("upload/file.bin"))
                .await
                .unwrap(),
            b"existing destination"
        );
        assert_eq!(server.remote_partial_paths(), vec![saved_partial]);
    }

    #[tokio::test]
    async fn upload_cancelled_before_resume_verification_preserves_saved_partial() {
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.bin");
        tokio::fs::write(&local_path, b"AAAABBBBCCCC")
            .await
            .unwrap();
        let remote = "/upload/file.bin";
        let partial_path = format!(
            "/upload/.dockbridge-{}.partial",
            resume_partial_suffix(&local_path.display().to_string(), remote)
        );
        server.write_remote_file(&partial_path, b"AAAA").await;
        server
            .failures
            .read_delay_ms
            .store(10_000, Ordering::SeqCst);

        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            client.upload_cancellable(
                &local_path,
                remote,
                DEFAULT_TRANSFER_CHUNK_SIZE_BYTES,
                TransferOverwritePolicy::Replace,
                cancellation,
                |_| panic!("a cancelled upload must not report progress"),
            ),
        )
        .await
        .expect("an already-cancelled upload must not wait for verification");

        assert!(matches!(result, Err(SftpError::Cancelled)));
        assert!(!server.remote_file_exists(remote));
        let saved_partial = server.root.join(partial_path.trim_start_matches('/'));
        assert_eq!(tokio::fs::read(&saved_partial).await.unwrap(), b"AAAA");
        assert_eq!(server.remote_partial_paths(), vec![saved_partial]);
    }

    #[tokio::test]
    async fn upload_resumes_matching_multiple_verification_chunks() {
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("file.bin");
        let chunk = super::RESUME_VERIFICATION_BYTES as usize;
        let payload: Vec<u8> = (0..chunk * 3 + 17)
            .map(|index| ((index * 37 + index / chunk) % 251) as u8)
            .collect();
        tokio::fs::write(&source, &payload).await.unwrap();
        let local = source.display().to_string();
        let remote = "/upload/file.bin";
        let partial = format!(
            "/upload/.dockbridge-{}.partial",
            resume_partial_suffix(&local, remote)
        );
        let offset = chunk * 2 + 3;
        server.write_remote_file(&partial, &payload[..offset]).await;
        assert_eq!(
            client
                .find_resumable_upload_offset(payload.len() as u64, "/upload", &local, remote)
                .await
                .unwrap(),
            Some(offset as u64)
        );

        client.upload(&source, remote).await.unwrap();

        assert_eq!(
            tokio::fs::read(server.root.join("upload/file.bin"))
                .await
                .unwrap(),
            payload
        );
        assert!(server.remote_partial_paths().is_empty());
    }

    #[tokio::test]
    async fn upload_restarts_when_partial_prefix_mismatches() {
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.bin");
        let payload = b"NEW-BYTES".to_vec();
        tokio::fs::write(&local_path, &payload).await.unwrap();
        let remote = "/upload/file.bin";
        let partial_name = format!(
            ".dockbridge-{}.partial",
            resume_partial_suffix(&local_path.display().to_string(), remote)
        );
        let partial = b"OLD".to_vec();
        server
            .write_remote_file(&format!("/upload/{partial_name}"), &partial)
            .await;

        client.upload(&local_path, remote).await.unwrap();

        assert_eq!(
            tokio::fs::read(server.root.join("upload/file.bin"))
                .await
                .unwrap(),
            payload
        );
        assert!(server.remote_partial_paths().is_empty());
    }

    #[tokio::test]
    async fn upload_restarts_when_partial_differs_after_first_verification_chunk() {
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.bin");
        let payload = vec![b'N'; super::RESUME_VERIFICATION_BYTES as usize * 2 + 1];
        tokio::fs::write(&local_path, &payload).await.unwrap();
        let remote = "/upload/file.bin";
        let partial_name = format!(
            ".dockbridge-{}.partial",
            resume_partial_suffix(&local_path.display().to_string(), remote)
        );
        let partial = {
            let mut bytes = payload[..super::RESUME_VERIFICATION_BYTES as usize + 3].to_vec();
            bytes[super::RESUME_VERIFICATION_BYTES as usize + 1] = b'O';
            bytes
        };
        server
            .write_remote_file(&format!("/upload/{partial_name}"), &partial)
            .await;

        client.upload(&local_path, remote).await.unwrap();

        assert_eq!(
            tokio::fs::read(server.root.join("upload/file.bin"))
                .await
                .unwrap(),
            payload
        );
        assert!(server.remote_partial_paths().is_empty());
    }

    #[tokio::test]
    async fn upload_resume_validates_opened_handle_after_path_replacement() {
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local = "source.bin";
        let remote = "/upload/file.bin";
        let partial_path = format!(
            "/upload/.dockbridge-{}.partial",
            resume_partial_suffix(local, remote)
        );
        server.write_remote_file(&partial_path, b"AAAA").await;
        let partial_on_disk = server.root.join(partial_path.trim_start_matches('/'));
        let opened_path = server.root.join("upload/opened.bin");
        server
            .failures
            .pause_after_open
            .store(true, Ordering::SeqCst);

        let resume = PartialRemoteTransfer::begin_resume(
            &client,
            partial_path.clone(),
            4,
            local,
            remote,
            TransferOverwritePolicy::default(),
        );
        let replace_path = async {
            server.failures.file_opened.notified().await;
            // The OPEN handle stays attached to this now-truncated inode,
            // while a pathname-based STAT would see a valid four-byte file.
            tokio::fs::rename(&partial_on_disk, &opened_path)
                .await
                .unwrap();
            tokio::fs::write(&opened_path, b"AA").await.unwrap();
            tokio::fs::write(&partial_on_disk, b"AAAA").await.unwrap();
            server.failures.continue_open.notify_one();
        };
        let (resumed, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(resume, replace_path)
        })
        .await
        .expect("resume and pathname replacement should finish");

        assert!(resumed.unwrap().is_none());
        // Reject the stale handle without deleting the replacement pathname.
        assert_eq!(tokio::fs::read(&partial_on_disk).await.unwrap(), b"AAAA");
        assert_eq!(tokio::fs::read(&opened_path).await.unwrap(), b"AA");
    }

    #[tokio::test]
    async fn upload_resume_retains_partial_when_size_is_unknown_and_resumes_on_retry() {
        let cases = [(false, false), (false, true), (true, false), (true, true)];
        for (check_handle, missing_size) in cases {
            let server = TestSftpServer::start().await;
            let session = server.connect_session().await;
            let client = SftpClient::new(&session);
            let local_dir = tempfile::tempdir().unwrap();
            let local_path = local_dir.path().join("file.bin");
            let payload = b"AAAABBBBCCCC";
            tokio::fs::write(&local_path, payload).await.unwrap();
            let local = local_path.display().to_string();
            let remote = "/upload/file.bin";
            let partial_path = format!(
                "/upload/.dockbridge-{}.partial",
                resume_partial_suffix(&local, remote)
            );
            server.write_remote_file(&partial_path, &payload[..4]).await;
            let offset = client
                .find_resumable_upload_offset(payload.len() as u64, "/upload", &local, remote)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(offset, 4);

            // Fail only the recheck after successful content verification.
            let failure = match (check_handle, missing_size) {
                (false, false) => &server.failures.fail_lstat,
                (false, true) => &server.failures.omit_lstat_size,
                (true, false) => &server.failures.fail_fstat,
                (true, true) => &server.failures.omit_fstat_size,
            };
            failure.store(true, Ordering::SeqCst);
            let resumed = PartialRemoteTransfer::begin_resume(
                &client,
                partial_path.clone(),
                offset,
                &local,
                remote,
                TransferOverwritePolicy::default(),
            )
            .await
            .unwrap();

            assert!(resumed.is_none(), "unknown size must not allow resume");
            assert!(
                !failure.load(Ordering::SeqCst),
                "LSTAT/FSTAT injection was not used: handle={check_handle}, missing_size={missing_size}"
            );
            assert_eq!(server.failures.remove_count.load(Ordering::SeqCst), 0);
            assert_eq!(
                tokio::fs::read(server.root.join(partial_path.trim_start_matches('/')))
                    .await
                    .unwrap(),
                &payload[..4]
            );

            // A fresh transfer uses another partial, leaving the saved bytes
            // intact; a later retry must still find and resume the original.
            let mut fresh = PartialRemoteTransfer::begin(
                &client,
                "/upload",
                &local,
                remote,
                TransferOverwritePolicy::default(),
            )
            .await
            .unwrap();
            assert_ne!(fresh.partial_path, partial_path);
            fresh.abort(true).await.unwrap();
            assert_eq!(
                client
                    .find_resumable_upload_offset(payload.len() as u64, "/upload", &local, remote)
                    .await
                    .unwrap(),
                Some(offset)
            );
            client.upload(&local_path, remote).await.unwrap();
            assert_eq!(
                tokio::fs::read(server.root.join("upload/file.bin"))
                    .await
                    .unwrap(),
                payload
            );
            assert!(server.remote_partial_paths().is_empty());
        }
    }

    #[tokio::test]
    async fn upload_resume_discards_size_mismatched_partial() {
        // Given: a partial whose size no longer matches the resume offset
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.bin");
        tokio::fs::write(&local_path, b"AAAA").await.unwrap();

        let remote = "/upload/file.bin";
        let partial_path = format!(
            "/upload/.dockbridge-{}.partial",
            resume_partial_suffix(&local_path.display().to_string(), remote)
        );
        // A confirmed zero size is a mismatch too, unlike an unknown size.
        for contents in [b"".as_slice(), b"AAAABBBB".as_slice()] {
            server.write_remote_file(&partial_path, contents).await;

            // When: the client prepares a resume at an offset that does not match
            // the partial's actual size
            let resumed = PartialRemoteTransfer::begin_resume(
                &client,
                partial_path.clone(),
                4,
                &local_path.display().to_string(),
                remote,
                TransferOverwritePolicy::default(),
            )
            .await
            .unwrap();

            // Then: the invalid partial is discarded and the caller restarts
            assert!(resumed.is_none());
            assert!(!server.remote_file_exists(&partial_path));
        }
        assert_eq!(server.failures.remove_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn download_resume_missing_partial_requests_restart_without_creating_file() {
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.bin");
        let resumed = PartialLocalTransfer::begin_resume(
            local_dir.path(),
            "/download/file.bin",
            &local_path.display().to_string(),
            TransferOverwritePolicy::Replace,
            None,
        )
        .await
        .unwrap();

        assert!(resumed.is_none());
        assert!(list_partial_paths(local_dir.path()).is_empty());
        assert!(!local_path.exists());
    }

    #[tokio::test]
    async fn download_resume_propagates_non_not_found_errors() {
        let local_dir = tempfile::tempdir().unwrap();
        let local = local_dir.path().join("file.bin").display().to_string();
        let remote = "/download/file.bin";
        let partial_path =
            partial_local_path_for_suffix(local_dir.path(), &resume_partial_suffix(&local, remote));
        tokio::fs::create_dir(&partial_path).await.unwrap();

        let result = PartialLocalTransfer::begin_resume(
            local_dir.path(),
            remote,
            &local,
            TransferOverwritePolicy::Replace,
            None,
        )
        .await;

        match result {
            Err(SftpError::DownloadFailed {
                remote: error_remote,
                local: error_local,
                message,
            }) => {
                assert_eq!(error_remote, remote);
                assert_eq!(error_local, local);
                assert!(message.contains("failed to reopen local partial for resume"));
            }
            _ => panic!("a non-NotFound reopen error must remain a download failure"),
        }
        assert!(partial_path.is_dir());
        assert!(list_partial_paths(local_dir.path()).is_empty());
    }

    #[tokio::test]
    async fn download_restarts_when_verified_local_partial_disappears() {
        for overwrite_policy in [
            TransferOverwritePolicy::Replace,
            TransferOverwritePolicy::FailIfExists,
        ] {
            let server = TestSftpServer::start().await;
            let remote = "/download/file.bin";
            let payload = b"AAAABBBBCCCC";
            server.write_remote_file(remote, payload).await;
            let session = server.connect_session().await;
            let client = SftpClient::new(&session);
            let local_dir = tempfile::tempdir().unwrap();
            let local_path = local_dir.path().join("file.bin");
            let partial_path = partial_local_path_for_suffix(
                local_dir.path(),
                &resume_partial_suffix(&local_path.display().to_string(), remote),
            );
            tokio::fs::write(&partial_path, &payload[..4])
                .await
                .unwrap();
            server
                .failures
                .pause_before_read_reply
                .store(true, Ordering::SeqCst);

            let remove_partial = async {
                server.failures.read_started.notified().await;
                // Verification already holds the local partial open. Unlinking
                // its path still lets verification return Some(4), but forces
                // the subsequent append reopen to fail with NotFound.
                tokio::fs::remove_file(&partial_path).await.unwrap();
                server.failures.continue_read.notify_one();
            };
            let transfer = client.download_cancellable(
                remote,
                &local_path,
                DEFAULT_TRANSFER_CHUNK_SIZE_BYTES,
                1,
                overwrite_policy,
                CancellationToken::new(),
                |_| {},
            );
            let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(transfer, remove_partial)
            })
            .await
            .expect("download must restart after the verified partial disappears");
            result.unwrap();

            // Comparing all bytes also catches a fallback that creates a new
            // partial but forgets to rewind the remote handle to zero.
            assert_eq!(tokio::fs::read(&local_path).await.unwrap(), payload);
            assert!(list_partial_paths(local_dir.path()).is_empty());
        }
    }

    #[tokio::test]
    async fn download_resumes_from_leftover_local_partial() {
        // Given: a remote file and a leftover local partial with the first
        // bytes already written
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/download/file.bin", b"AAAABBBBCCCC")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.bin");

        let partial_path = local_dir.path().join(format!(
            ".dockbridge-{}.partial",
            resume_partial_suffix(&local_path.display().to_string(), "/download/file.bin")
        ));
        tokio::fs::write(&partial_path, b"AAAA").await.unwrap();

        assert_eq!(
            super::find_resumable_download_offset(
                &mut client.sftp().open("/download/file.bin").await.unwrap(),
                local_dir.path(),
                12,
                &local_path.display().to_string(),
                "/download/file.bin",
            )
            .await,
            Some(4)
        );
        assert_eq!(tokio::fs::read(&partial_path).await.unwrap(), b"AAAA");

        // When: the download runs to the same paths
        server.failures.read_requests.lock().unwrap().clear();
        let mut transferred = 0;
        client
            .download_cancellable(
                "/download/file.bin",
                &local_path,
                DEFAULT_TRANSFER_CHUNK_SIZE_BYTES,
                1,
                TransferOverwritePolicy::Replace,
                CancellationToken::new(),
                |bytes| transferred = bytes,
            )
            .await
            .unwrap();

        // Then: only the remaining bytes are written after verifying the 4-byte
        // prefix (issue #839 F44); the final file carries the full payload.
        assert_eq!(transferred, 8);
        let reads = server.failures.read_requests.lock().unwrap().clone();
        assert!(
            reads.iter().any(|(offset, len)| *offset == 4 && *len == 8),
            "expected resume READ at offset 4 for 8 bytes, got {reads:?}"
        );
        assert_eq!(tokio::fs::read(&local_path).await.unwrap(), b"AAAABBBBCCCC");
        assert!(list_partial_paths(local_dir.path()).is_empty());
    }

    #[tokio::test]
    async fn download_resumes_matching_partials_across_verification_chunks() {
        let server = TestSftpServer::start().await;
        let chunk_size = super::RESUME_VERIFICATION_BYTES as usize;
        let payload: Vec<u8> = (0..chunk_size * 3 + 2)
            .map(|index| (index % 251) as u8)
            .collect();
        server
            .write_remote_file("/download/file.bin", &payload)
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        for saved_size in [chunk_size, chunk_size + 1, chunk_size * 2 + 1] {
            let local_dir = tempfile::tempdir().unwrap();
            let local_path = local_dir.path().join("file.bin");
            let local = local_path.display().to_string();
            let partial_path = local_dir.path().join(format!(
                ".dockbridge-{}.partial",
                resume_partial_suffix(&local, "/download/file.bin")
            ));
            tokio::fs::write(&partial_path, &payload[..saved_size])
                .await
                .unwrap();

            assert_eq!(
                super::find_resumable_download_offset(
                    &mut client.sftp().open("/download/file.bin").await.unwrap(),
                    local_dir.path(),
                    payload.len() as u64,
                    &local,
                    "/download/file.bin",
                )
                .await,
                Some(saved_size as u64),
                "matching partial must resume at {saved_size}"
            );
            client
                .download("/download/file.bin", &local_path)
                .await
                .unwrap();
            assert_eq!(tokio::fs::read(&local_path).await.unwrap(), payload);
            assert!(list_partial_paths(local_dir.path()).is_empty());
        }
    }

    #[tokio::test]
    async fn download_preserves_partial_after_verification_read_error_and_resumes_on_retry() {
        let server = TestSftpServer::start().await;
        let remote = "/download/file.bin";
        let payload = b"AAAABBBBCCCC";
        server.write_remote_file(remote, payload).await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.bin");
        let local = local_path.display().to_string();
        let partial_path = local_dir.path().join(format!(
            ".dockbridge-{}.partial",
            resume_partial_suffix(&local, remote)
        ));
        tokio::fs::write(&partial_path, &payload[..4])
            .await
            .unwrap();

        // The one-shot read error rejects verification, then a fresh download
        // succeeds without truncating the saved deterministic partial.
        server
            .failures
            .fail_remote_read
            .store(true, Ordering::SeqCst);
        client.download(remote, &local_path).await.unwrap();
        assert_eq!(tokio::fs::read(&partial_path).await.unwrap(), &payload[..4]);
        assert_eq!(tokio::fs::read(&local_path).await.unwrap(), payload);
        assert_eq!(
            list_partial_paths(local_dir.path()),
            vec![partial_path.clone()]
        );

        server
            .failures
            .fail_remote_read
            .store(false, Ordering::SeqCst);
        assert_eq!(
            find_resumable_download_offset(
                &mut client.sftp().open(remote).await.unwrap(),
                local_dir.path(),
                payload.len() as u64,
                &local,
                remote
            )
            .await,
            Some(4)
        );
        client.download(remote, &local_path).await.unwrap();
        assert_eq!(tokio::fs::read(&local_path).await.unwrap(), payload);
        assert!(list_partial_paths(local_dir.path()).is_empty());
    }

    #[tokio::test]
    async fn download_cancels_while_resume_verification_is_waiting_for_read() {
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/download/file.bin", b"AAAABBBBCCCC")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.bin");
        let partial_path = local_dir.path().join(format!(
            ".dockbridge-{}.partial",
            resume_partial_suffix(&local_path.display().to_string(), "/download/file.bin")
        ));
        tokio::fs::write(&partial_path, b"AAAA").await.unwrap();
        server
            .failures
            .read_delay_ms
            .store(10_000, Ordering::SeqCst);
        let cancellation = CancellationToken::new();
        let transfer = client.download_cancellable(
            "/download/file.bin",
            &local_path,
            DEFAULT_TRANSFER_CHUNK_SIZE_BYTES,
            1,
            TransferOverwritePolicy::Replace,
            cancellation.clone(),
            |_| panic!("verification must not write download bytes"),
        );
        let cancel_during_read = {
            let cancellation = cancellation.clone();
            async move {
                tokio::time::timeout(
                    Duration::from_secs(1),
                    server.failures.read_started.notified(),
                )
                .await
                .expect("verification must reach the server READ handler");
                cancellation.cancel();
            }
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(transfer, cancel_during_read)
        })
        .await
        .expect("cancellation must interrupt the stalled verification READ");
        assert!(matches!(result, Err(SftpError::Cancelled)));
        assert!(!local_path.exists());
        assert_eq!(tokio::fs::read(&partial_path).await.unwrap(), b"AAAA");
        assert_eq!(list_partial_paths(local_dir.path()), vec![partial_path]);
    }

    #[tokio::test]
    async fn download_verifies_the_same_handle_when_remote_path_is_replaced() {
        let server = TestSftpServer::start().await;
        let old_content = b"OLD-11112222";
        let new_content = b"NEW-33334444";
        server
            .write_remote_file("/download/file.bin", old_content)
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.bin");
        let partial_path = local_dir.path().join(format!(
            ".dockbridge-{}.partial",
            resume_partial_suffix(&local_path.display().to_string(), "/download/file.bin")
        ));
        tokio::fs::write(&partial_path, &new_content[..4])
            .await
            .unwrap();
        server
            .failures
            .pause_after_open
            .store(true, Ordering::SeqCst);
        let replace_path = async {
            tokio::time::timeout(
                Duration::from_secs(2),
                server.failures.file_opened.notified(),
            )
            .await
            .expect("the original remote handle must open first");
            let replacement = server.root.join("download/replacement.bin");
            tokio::fs::write(&replacement, new_content).await.unwrap();
            tokio::fs::rename(replacement, server.root.join("download/file.bin"))
                .await
                .unwrap();
            server.failures.continue_open.notify_one();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                client.download("/download/file.bin", &local_path),
                replace_path
            )
        })
        .await
        .expect("download must finish after the pathname replacement");
        result.unwrap();
        assert_eq!(tokio::fs::read(&local_path).await.unwrap(), old_content);
        assert_eq!(
            tokio::fs::read(server.root.join("download/file.bin"))
                .await
                .unwrap(),
            new_content
        );
        assert!(list_partial_paths(local_dir.path()).is_empty());
    }

    #[tokio::test]
    async fn download_resumes_after_matching_multiple_verification_chunks() {
        let server = TestSftpServer::start().await;
        let chunk = super::RESUME_VERIFICATION_BYTES as usize;
        let payload: Vec<u8> = (0..chunk * 3 + 13)
            .map(|index| ((index * 37 + index / chunk) % 251) as u8)
            .collect();
        let remote = "/download/file.bin";
        server.write_remote_file(remote, &payload).await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        for saved_size in [chunk, chunk + 1, chunk * 2 + 1] {
            let local_path = local_dir.path().join(format!("file-{saved_size}.bin"));
            let local = local_path.display().to_string();
            let partial_path = local_dir.path().join(format!(
                ".dockbridge-{}.partial",
                resume_partial_suffix(&local, remote)
            ));
            tokio::fs::write(&partial_path, &payload[..saved_size])
                .await
                .unwrap();
            let mut handle = client.sftp().open(remote).await.unwrap();
            assert_eq!(
                super::find_resumable_download_offset(
                    &mut handle,
                    local_dir.path(),
                    payload.len() as u64,
                    &local,
                    remote
                )
                .await,
                Some(saved_size as u64)
            );
            client.download(remote, &local_path).await.unwrap();
            assert_eq!(tokio::fs::read(&local_path).await.unwrap(), payload);
            assert!(list_partial_paths(local_dir.path()).is_empty());
        }
    }

    #[tokio::test]
    async fn download_preserves_resume_partial_after_verification_read_error() {
        let server = TestSftpServer::start().await;
        let remote = "/download/file.bin";
        let payload = b"previously downloaded prefix and remaining bytes";
        server.write_remote_file(remote, payload).await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.bin");
        let local = local_path.display().to_string();
        let saved = &payload[..12];
        let partial_path = local_dir.path().join(format!(
            ".dockbridge-{}.partial",
            resume_partial_suffix(&local, remote)
        ));
        tokio::fs::write(&partial_path, saved).await.unwrap();
        server
            .failures
            .fail_remote_read
            .store(true, Ordering::SeqCst);

        let mut handle = client.sftp().open(remote).await.unwrap();
        assert_eq!(
            super::find_resumable_download_offset(
                &mut handle,
                local_dir.path(),
                payload.len() as u64,
                &local,
                remote,
            )
            .await,
            None
        );
        assert!(!local_path.exists());
        assert_eq!(tokio::fs::read(&partial_path).await.unwrap(), saved);
        assert_eq!(list_partial_paths(local_dir.path()), vec![partial_path]);

        // The server injects one READ error; a later retry can still resume.
        client.download(remote, &local_path).await.unwrap();
        assert_eq!(tokio::fs::read(&local_path).await.unwrap(), payload);
        assert!(list_partial_paths(local_dir.path()).is_empty());
    }

    #[tokio::test]
    async fn download_rejects_directory_destination_without_changing_contents() {
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/download/file.bin", b"new remote data")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let destination = local_dir.path().join("existing-directory");
        tokio::fs::create_dir(&destination).await.unwrap();
        let existing = destination.join("keep.txt");
        tokio::fs::write(&existing, b"existing data").await.unwrap();

        let error = client
            .download("/download/file.bin", &destination)
            .await
            .expect_err("a directory cannot be replaced with a downloaded file");

        match error {
            crate::error::SftpError::DownloadFailed { message, .. } => {
                assert!(message.contains("is a directory"), "{message}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
        assert!(destination.is_dir());
        assert_eq!(tokio::fs::read(&existing).await.unwrap(), b"existing data");
        assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 1);
        assert!(list_partial_paths(local_dir.path()).is_empty());
    }

    #[tokio::test]
    async fn download_discards_stale_partial_and_restarts_from_scratch() {
        // Given: a stale partial that no longer matches the remote prefix
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/download/file.bin", b"NEWNEWNEW")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.bin");

        let partial_path = local_dir.path().join(format!(
            ".dockbridge-{}.partial",
            resume_partial_suffix(&local_path.display().to_string(), "/download/file.bin")
        ));
        tokio::fs::write(&partial_path, b"OLDDD").await.unwrap();

        // When: the download is restarted against the changed remote file
        client
            .download("/download/file.bin", &local_path)
            .await
            .unwrap();

        // Then: the final file is not a mix of old and new bytes
        assert_eq!(tokio::fs::read(&local_path).await.unwrap(), b"NEWNEWNEW");
        assert!(list_partial_paths(local_dir.path()).is_empty());
    }

    #[tokio::test]
    async fn download_restarts_from_zero_when_partial_prefix_mismatches() {
        // Given: a remote file whose content no longer matches the leftover
        // partial prefix.
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/download/file.bin", b"NEW-BYTES")
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.bin");

        let partial_path = local_dir.path().join(format!(
            ".dockbridge-{}.partial",
            resume_partial_suffix(&local_path.display().to_string(), "/download/file.bin")
        ));
        tokio::fs::write(&partial_path, b"OLD").await.unwrap();

        // When: verification rejects the partial and the download restarts
        client
            .download("/download/file.bin", &local_path)
            .await
            .unwrap();

        // Then: the fresh download includes the first byte instead of
        // continuing from the verification handle's advanced cursor.
        assert_eq!(tokio::fs::read(&local_path).await.unwrap(), b"NEW-BYTES");
        assert!(list_partial_paths(local_dir.path()).is_empty());
    }

    #[tokio::test]
    async fn download_restarts_when_partial_differs_after_first_verification_chunk() {
        let server = TestSftpServer::start().await;
        let chunk_size = super::RESUME_VERIFICATION_BYTES as usize;
        let remote_content = vec![b'N'; chunk_size * 2 + 1];
        server
            .write_remote_file("/download/file.bin", &remote_content)
            .await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("file.bin");
        let partial_path = local_dir.path().join(format!(
            ".dockbridge-{}.partial",
            resume_partial_suffix(&local_path.display().to_string(), "/download/file.bin")
        ));
        let mut partial = remote_content[..chunk_size + 3].to_vec();
        partial[chunk_size + 1] = b'O';
        tokio::fs::write(&partial_path, partial).await.unwrap();

        client
            .download("/download/file.bin", &local_path)
            .await
            .unwrap();

        assert_eq!(tokio::fs::read(&local_path).await.unwrap(), remote_content);
        assert!(list_partial_paths(local_dir.path()).is_empty());
    }

    #[tokio::test]
    async fn write_timeout_keeps_partial_for_resume() {
        // Given: a server that never acknowledges writes (issue #306 hang)
        let server = TestSftpServer::start().await;
        server.failures.hang_write.store(true, Ordering::SeqCst);
        let session = server.connect_session().await;
        let client =
            SftpClient::new(&session).with_upload_request_timeout(Duration::from_millis(120));
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("hang.bin");
        tokio::fs::write(&local_path, b"some payload")
            .await
            .unwrap();

        // When: the upload times out on the first WRITE ack
        let err = client
            .upload(&local_path, "/upload/hang.bin")
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("timed out"),
            "expected a timeout, got: {err:?}"
        );

        // Then: the partial survives so a later attempt can resume
        server.failures.write_unhang.notify_waiters();
        let partials = server.remote_partial_paths();
        assert!(
            !partials.is_empty(),
            "the partial must be preserved after a write timeout (issue #313)"
        );
    }

    #[tokio::test]
    async fn strict_fixture_rejects_symlink_with_missing_parent_and_records_mkdir_order() {
        // Issue #839 F58: symlink must fail when parent does not exist (no auto-mkdir),
        // and MKDIR requests are recorded in exact creation order.
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let client = SftpClient::new(&session);

        let symlink_err = client
            .sftp()
            .symlink("/missing/parent/link", "/target.txt")
            .await;
        assert!(
            symlink_err.is_err(),
            "symlink into missing parent must fail without auto-mkdir"
        );
        assert!(!server.root.join("missing").exists());

        client.create_directory_all("/ordered/a/b").await.unwrap();
        let recorded = server.failures.mkdir_paths.lock().unwrap().clone();
        assert_eq!(recorded, vec!["/ordered", "/ordered/a", "/ordered/a/b"]);
    }

    #[tokio::test]
    #[ignore = "requires local OpenSSH sftp-server binary; run with --ignored (issue #839 F38/F48)"]
    async fn openssh_sftp_server_replaces_existing_file_via_posix_rename() {
        // Issue #839 F38 & F48: fail loudly if sftp-server is absent instead of
        // silently returning ok, and exercise both raw posix-rename and DockBridge's
        // overwrite semantics against real OpenSSH sftp-server.
        let sftp_server = openssh_sftp_server_path()
            .expect("OpenSSH sftp-server binary must be installed when running --ignored");
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("target.txt"), b"old contents").unwrap();

        let mut child = tokio::process::Command::new(&sftp_server)
            .current_dir(root.path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("failed to spawn sftp-server");
        let stdout = child.stdout.take().unwrap();
        let stdin = child.stdin.take().unwrap();
        let _child_guard = child;

        let session = russh_sftp::client::SftpSession::new(SftpServerStdio { stdout, stdin })
            .await
            .expect("sftp-server handshake must succeed");

        let partial = ".dockbridge-openssh-contract.partial";
        let mut file = session
            .open_with_flags(
                partial,
                russh_sftp::protocol::OpenFlags::CREATE
                    | russh_sftp::protocol::OpenFlags::EXCLUDE
                    | russh_sftp::protocol::OpenFlags::WRITE,
            )
            .await
            .unwrap();
        file.write_all(b"new contents").await.unwrap();
        file.shutdown().await.unwrap();

        // Plain SSH_FXP_RENAME refuses to replace an existing file on OpenSSH
        // (FailIfExists contract, issue #565).
        session
            .rename(partial, "target.txt")
            .await
            .expect_err("plain rename must not replace an existing OpenSSH file");
        assert_eq!(
            std::fs::read(root.path().join("target.txt")).unwrap(),
            b"old contents"
        );

        // Replace finalizes via posix-rename@openssh.com.
        let replaced = session
            .posix_rename(partial, "target.txt")
            .await
            .expect("posix-rename request must succeed");
        assert!(replaced, "OpenSSH must advertise posix-rename@openssh.com");

        assert_eq!(session.read("target.txt").await.unwrap(), b"new contents");
        assert!(!root.path().join(partial).exists());

        // Strict parent contract (F58): OpenSSH rejects OPEN and SYMLINK under
        // a missing parent directory just like our TestSftpServer fixture.
        assert!(session
            .open_with_flags(
                "missing_parent/file.txt",
                russh_sftp::protocol::OpenFlags::CREATE | russh_sftp::protocol::OpenFlags::WRITE,
            )
            .await
            .is_err());
        assert!(session
            .symlink("missing_parent/link", "target.txt")
            .await
            .is_err());
    }
}
