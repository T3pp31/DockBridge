#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::ffi::CString;
use std::io;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use russh_sftp::client::fs::File as RemoteFileHandle;
use russh_sftp::protocol::FileAttributes;
use tokio::io::AsyncWriteExt;

use crate::error::SftpError;
use crate::transfer_overwrite::TransferOverwritePolicy;

use super::transfer_common::{
    partial_local_path_for_suffix, random_partial_suffix, resume_partial_suffix,
    MAX_PARTIAL_CREATE_ATTEMPTS,
};

pub(super) fn apply_downloaded_metadata(final_path: &Path, metadata: &FileAttributes) {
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

pub(super) async fn create_exclusive_local_partial(
    parent: &Path,
    local: &str,
    remote: &str,
) -> Result<(PathBuf, tokio::fs::File), SftpError> {
    let deterministic_path =
        partial_local_path_for_suffix(parent, &resume_partial_suffix(local, remote));
    match open_exclusive_local_file(&deterministic_path).await {
        Ok(file) => return Ok((deterministic_path, file)),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => {
            return Err(SftpError::DownloadFailed {
                remote: remote.to_string(),
                local: local.to_string(),
                message: err.to_string(),
            });
        }
    }

    // INVARIANT: Never overwrite a concurrent or currently unreusable deterministic partial; use a collision-resistant fallback only for this attempt (issue #1598).
    for _ in 0..MAX_PARTIAL_CREATE_ATTEMPTS {
        let suffix = random_partial_suffix()?;
        let partial_path = partial_local_path_for_suffix(parent, &suffix);
        match open_exclusive_local_file(&partial_path).await {
            Ok(file) => return Ok((partial_path, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(SftpError::DownloadFailed {
                    remote: remote.to_string(),
                    local: local.to_string(),
                    message: err.to_string(),
                });
            }
        }
    }

    Err(SftpError::DownloadFailed {
        remote: remote.to_string(),
        local: local.to_string(),
        message: format!(
            "failed to create exclusive partial file after {} attempts",
            MAX_PARTIAL_CREATE_ATTEMPTS + 1
        ),
    })
}

pub(super) async fn open_exclusive_local_file(path: &Path) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path).await
}

pub(super) async fn rename_local_noreplace(from: &Path, to: &Path) -> io::Result<()> {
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

pub(super) async fn prepare_local_finalize_destination(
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

pub(super) struct PartialLocalTransfer {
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
    /// Only deterministic partials are discoverable by later resume attempts.
    resumable: bool,
}

impl PartialLocalTransfer {
    pub(super) async fn begin(
        parent: &Path,
        remote: &str,
        local: &str,
        overwrite_policy: TransferOverwritePolicy,
        remote_metadata: Option<FileAttributes>,
        request_timeout: Duration,
    ) -> Result<Self, SftpError> {
        let (partial_path, local_file) =
            create_exclusive_local_partial(parent, local, remote).await?;
        let resumable = partial_path
            == partial_local_path_for_suffix(parent, &resume_partial_suffix(local, remote));
        Ok(Self {
            partial_path,
            local_file: Some(local_file),
            committed: false,
            request_timeout,
            remote: remote.to_string(),
            local: local.to_string(),
            overwrite_policy,
            remote_metadata,
            keep_on_error: false,
            resumable,
        })
    }

    /// Reopens an existing local partial left by a previous attempt so the
    /// download continues where it stopped (issue #313). The caller must
    /// validate the partial against the remote size before calling this.
    /// Returns `None` if the partial disappeared; the caller must restart the
    /// remote read at zero and create a fresh partial.
    pub(super) async fn begin_resume(
        local_parent: &Path,
        remote: &str,
        local: &str,
        overwrite_policy: TransferOverwritePolicy,
        remote_metadata: Option<FileAttributes>,
        request_timeout: Duration,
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
            request_timeout,
            remote: remote.to_string(),
            local: local.to_string(),
            overwrite_policy,
            remote_metadata,
            keep_on_error: true,
            resumable: true,
        }))
    }

    #[cfg(test)]
    pub(super) fn partial_path_for_test(&self) -> PathBuf {
        self.partial_path.clone()
    }

    #[cfg(test)]
    pub(super) fn local_file_mut_for_test(&mut self) -> &mut tokio::fs::File {
        self.local_file
            .as_mut()
            .expect("partial local file handle missing")
    }

    #[cfg(test)]
    pub(super) fn keeps_partial_on_error_for_test(&self) -> bool {
        self.keep_on_error
    }

    pub(super) async fn open_local_partial_for_append(
        path: &Path,
    ) -> std::io::Result<tokio::fs::File> {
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

    /// Marks a deterministic partial to survive ordinary error paths so a
    /// later attempt can resume it. Strict aborts (cancellation) still delete it.
    pub(super) fn mark_keep_on_error(&mut self) {
        if self.resumable {
            self.keep_on_error = true;
        }
    }

    /// Applies the captured remote mtime (and Unix permission bits) to the
    /// local final file. Failures are logged and do not fail the transfer.
    pub(super) fn apply_remote_metadata(&self, final_path: &Path) {
        if let Some(metadata) = &self.remote_metadata {
            apply_downloaded_metadata(final_path, metadata);
        }
    }

    /// Clones the underlying file handle for out-of-band streaming writes
    /// (used by the pipelined download adapter). The clone shares the same
    /// OS-level file description, so writes are visible to the original
    /// handle; offsets are managed by the caller.
    pub(super) async fn clone_file_for_write(&self) -> std::io::Result<tokio::fs::File> {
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

    pub(super) async fn finalize_rename(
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

    pub(super) async fn abort_preserving_error(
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
    pub(super) async fn abort(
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
