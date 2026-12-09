use std::path::Path;

use russh_sftp::client::fs::File as RemoteFileHandle;

use crate::error::SftpError;
use crate::sftp::tree::join_remote_path;

use super::transfer_common::{
    partial_file_name, partial_local_path_for_suffix, resume_partial_suffix,
};
use super::SftpClient;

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
