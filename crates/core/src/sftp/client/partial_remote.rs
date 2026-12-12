use std::path::Path;
use std::time::Duration;

use russh_sftp::client::fs::File as RemoteFileHandle;
use russh_sftp::protocol::{FileAttributes, OpenFlags};
use tokio::io::AsyncWriteExt;

use crate::error::SftpError;
use crate::sftp::path::join_remote_path;
use crate::sftp::path::parent_remote_path;
use crate::transfer_overwrite::TransferOverwritePolicy;

use super::errors::{
    classify_sftp_client_error, is_remote_file_exists_error, is_remote_no_such_file_error,
};
use super::transfer_common::{
    partial_file_name, random_partial_suffix, resume_partial_suffix, MAX_PARTIAL_CREATE_ATTEMPTS,
};
use super::SftpClient;

/// Converts a stdout/systemtime mtime to the SFTP `u32` seconds representation.
fn modified_secs(modified: std::time::SystemTime) -> Option<u32> {
    use std::time::UNIX_EPOCH;
    modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| d.as_secs().try_into().ok())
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
    if let Some(parent_path) = parent_remote_path(remote)? {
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

    let deterministic_path = join_remote_path(
        parent,
        Path::new(&partial_file_name(&resume_partial_suffix(local, remote))),
    )?;
    let mut partial_attrs = FileAttributes::empty();
    // SECURITY: Partials may be sensitive; request owner-only permissions at creation.
    partial_attrs.permissions = Some(0o600);
    for attempt in 0..=MAX_PARTIAL_CREATE_ATTEMPTS {
        let partial_path = if attempt == 0 {
            deterministic_path.clone()
        } else {
            // INVARIANT: Never overwrite a concurrent or currently unreusable deterministic partial; use a collision-resistant fallback only for this attempt (issue #1598).
            let suffix = random_partial_suffix()?;
            join_remote_path(parent, Path::new(&partial_file_name(&suffix)))?
        };

        match client
            .sftp()
            .open_with_flags_and_attributes(
                &partial_path,
                OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
                partial_attrs.clone(),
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
            "failed to create exclusive partial file after {} attempts",
            MAX_PARTIAL_CREATE_ATTEMPTS + 1
        ),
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

async fn remote_path_exists(client: &SftpClient<'_>, path: &str) -> Result<bool, SftpError> {
    match client.sftp().metadata(path).await {
        Ok(_) => Ok(true),
        Err(err) if is_remote_no_such_file_error(&err) => Ok(false),
        Err(err) => Err(classify_sftp_client_error(err, path)),
    }
}

pub(super) struct PartialRemoteTransfer<'a> {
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
    /// Only deterministic partials are discoverable by later resume attempts.
    resumable: bool,
}

impl<'a> PartialRemoteTransfer<'a> {
    pub(super) async fn begin(
        client: &'a SftpClient<'a>,
        parent: &str,
        local: &str,
        remote: &str,
        overwrite_policy: TransferOverwritePolicy,
    ) -> Result<Self, SftpError> {
        let (partial_path, remote_file) =
            create_exclusive_remote_partial(client, parent, local, remote).await?;
        let deterministic_path = join_remote_path(
            parent,
            Path::new(&partial_file_name(&resume_partial_suffix(local, remote))),
        )?;
        let resumable = partial_path == deterministic_path;
        Ok(Self {
            client,
            partial_path,
            remote_file: Some(remote_file),
            committed: false,
            local: local.to_string(),
            remote: remote.to_string(),
            overwrite_policy,
            keep_on_error: false,
            resumable,
        })
    }

    /// Reopens an existing partial left by a previous attempt so the upload
    /// continues at `start_offset` (issue #313). The caller is responsible for
    /// validating the partial against the local file before calling this.
    pub(super) async fn begin_resume(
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
            resumable: true,
        }))
    }

    pub(super) fn remote_file_mut(&mut self) -> Result<&mut RemoteFileHandle, SftpError> {
        self.remote_file
            .as_mut()
            .ok_or_else(|| SftpError::UploadFailed {
                local: self.local.clone(),
                remote: self.remote.clone(),
                message: "partial remote file handle missing before commit".to_string(),
            })
    }

    /// Marks a deterministic partial to survive ordinary error paths so a
    /// later attempt can resume it (issue #313). Strict aborts (cancellation)
    /// still delete.
    pub(super) fn mark_keep_on_error(&mut self) {
        if self.resumable {
            self.keep_on_error = true;
        }
    }

    pub(super) fn client_timeout(&self) -> Duration {
        self.client.upload_request_timeout
    }

    pub(super) fn upload_pipeline_depth(&self) -> usize {
        self.client.session.upload_pipeline_depth()
    }

    pub(super) fn keeps_partial_on_error(&self) -> bool {
        self.keep_on_error
    }

    #[cfg(test)]
    pub(super) fn partial_path_for_test(&self) -> &str {
        &self.partial_path
    }

    pub(super) async fn shutdown(&mut self) -> Result<(), SftpError> {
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

    pub(super) async fn finalize_rename(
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

    pub(super) async fn abort(&mut self, strict: bool) -> Result<Option<SftpError>, SftpError> {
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
