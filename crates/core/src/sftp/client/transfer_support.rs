#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::ffi::CString;
use std::io;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use russh_sftp::client::fs::File as RemoteFileHandle;
use russh_sftp::protocol::{FileAttributes, OpenFlags};

use crate::error::SftpError;
use crate::sftp::tree::{join_remote_path, normalize_remote_path};
use crate::transfer_overwrite::TransferOverwritePolicy;

use super::errors::{
    classify_sftp_client_error, is_remote_file_exists_error, is_remote_no_such_file_error,
};
use super::transfer_common::{
    partial_file_name, partial_local_path_for_suffix, random_partial_suffix, resume_partial_suffix,
    MAX_PARTIAL_CREATE_ATTEMPTS,
};
use super::SftpClient;

/// Converts a stdout/systemtime mtime to the SFTP `u32` seconds representation.
pub(super) fn modified_secs(modified: std::time::SystemTime) -> Option<u32> {
    use std::time::UNIX_EPOCH;
    modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| d.as_secs().try_into().ok())
}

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

/// Returns the parent directory of a remote path, or `None` for the root.
pub(super) fn remote_parent_path(remote: &str) -> Option<String> {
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

pub(super) async fn create_exclusive_remote_partial(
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
pub(super) const RESUME_VERIFICATION_BYTES: u64 = 64 * 1024;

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
pub(super) async fn find_resumable_download_offset(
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

/// Returns the byte offset to continue a previous attempt from, when a
/// leftover partial for this `(local, remote)` pair exists, is a strict
/// prefix of the source file, AND all its bytes match the current local
/// content (issue #313, #750). `Ok(None)` starts from scratch.
///
/// A partial that is empty, at least as large as the source, or missing is
/// not a resumable state: the transfer either never started or the source
/// changed underneath it, and both are safest to redo from zero.
pub(super) async fn find_resumable_upload_offset(
    client: &SftpClient<'_>,
    local_size: u64,
    parent: &str,
    local: &str,
    remote: &str,
) -> Result<Option<u64>, SftpError> {
    let partial_path = join_remote_path(
        parent,
        Path::new(&partial_file_name(&resume_partial_suffix(local, remote))),
    )?;
    let Ok(metadata) = client.sftp().symlink_metadata(&partial_path).await else {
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
    let Ok(mut partial_file) = client.sftp().open(&partial_path).await else {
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
            let _ = client.delete(&partial_path).await;
            return Ok(None);
        }
        remaining -= verify_len as u64;
    }
    Ok(Some(size))
}

pub(super) async fn create_exclusive_local_partial(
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

pub(super) async fn open_exclusive_local_file(path: &Path) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        options.custom_flags(libc::O_NOFOLLOW);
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

pub(super) async fn prepare_remote_finalize_destination(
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

pub(super) async fn remote_path_exists(
    client: &SftpClient<'_>,
    path: &str,
) -> Result<bool, SftpError> {
    match client.sftp().metadata(path).await {
        Ok(_) => Ok(true),
        Err(err) if is_remote_no_such_file_error(&err) => Ok(false),
        Err(err) => Err(classify_sftp_client_error(err, path)),
    }
}
