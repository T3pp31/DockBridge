use std::{io, path::Path};

use russh_sftp::client::fs::{File as RemoteFileHandle, OwnedChunkWriter};
use tokio::io::AsyncReadExt;

use crate::error::SftpError;
use crate::sftp::path::join_remote_path;

use super::transfer_common::{
    partial_file_name, partial_local_path_for_suffix, resume_partial_suffix,
};
use super::SftpClient;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResumePrefixVerification {
    Matches,
    Mismatch,
    LocalReadFailed,
    RemoteReadFailed,
}

struct ResumePrefixCompareWriter {
    local_file: tokio::fs::File,
    local_prefix: Vec<u8>,
    mismatch: bool,
    local_read_failed: bool,
}

impl ResumePrefixCompareWriter {
    fn new(local_file: tokio::fs::File) -> Self {
        Self {
            local_file,
            local_prefix: Vec::new(),
            mismatch: false,
            local_read_failed: false,
        }
    }
}

impl OwnedChunkWriter for ResumePrefixCompareWriter {
    async fn write_chunk(&mut self, chunk: Vec<u8>) -> io::Result<()> {
        self.local_prefix.resize(chunk.len(), 0);
        if let Err(error) = self.local_file.read_exact(&mut self.local_prefix).await {
            self.local_read_failed = true;
            return Err(io::Error::other(format!(
                "local resume verification read failed: {error}"
            )));
        }
        if self.local_prefix != chunk {
            self.mismatch = true;
            return Err(io::Error::other("resume prefix mismatch"));
        }
        Ok(())
    }
}

async fn verify_remote_prefix_exact(
    verification_file: &mut RemoteFileHandle,
    local_file: tokio::fs::File,
    size: u64,
    pipeline_depth: usize,
) -> ResumePrefixVerification {
    let mut writer = ResumePrefixCompareWriter::new(local_file);
    let result = verification_file
        .read_exact_to_owned_chunk_writer_pipelined(&mut writer, pipeline_depth, size)
        .await;
    match result {
        Ok(total) if total == size => ResumePrefixVerification::Matches,
        Ok(total) => {
            tracing::debug!(
                total,
                expected = size,
                "resume prefix verification ended before the requested length"
            );
            ResumePrefixVerification::RemoteReadFailed
        }
        Err(error) => {
            tracing::debug!(%error, "resume prefix verification read failed");
            if writer.mismatch {
                ResumePrefixVerification::Mismatch
            } else if writer.local_read_failed {
                ResumePrefixVerification::LocalReadFailed
            } else {
                ResumePrefixVerification::RemoteReadFailed
            }
        }
    }
}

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
    pipeline_depth: usize,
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
    let partial_file = tokio::fs::File::open(&partial_path).await.ok()?;
    match verify_remote_prefix_exact(verification_file, partial_file, size, pipeline_depth).await {
        ResumePrefixVerification::Matches => Some(size),
        ResumePrefixVerification::Mismatch => {
            let _ = tokio::fs::remove_file(&partial_path).await;
            None
        }
        ResumePrefixVerification::LocalReadFailed => {
            tracing::debug!("local resume verification read failed; retaining saved partial");
            None
        }
        ResumePrefixVerification::RemoteReadFailed => {
            tracing::debug!("remote resume verification read failed; retaining saved partial");
            None
        }
    }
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
    pipeline_depth: usize,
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
    let Ok(verification_file) = tokio::fs::File::open(local).await else {
        return Ok(None);
    };
    match verify_remote_prefix_exact(&mut partial_file, verification_file, size, pipeline_depth)
        .await
    {
        ResumePrefixVerification::Matches => Ok(Some(size)),
        ResumePrefixVerification::Mismatch
        | ResumePrefixVerification::LocalReadFailed
        | ResumePrefixVerification::RemoteReadFailed => {
            drop(partial_file);
            let _ = client.delete(&partial_path).await;
            Ok(None)
        }
    }
}
