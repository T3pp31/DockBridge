use std::io;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::config::DEFAULT_TRANSFER_CHUNK_SIZE_BYTES;
use crate::error::SftpError;

use super::partial_remote::PartialRemoteTransfer;
use super::transfer_common::append_cleanup_context;

pub(super) async fn upload_from_reader(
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
    let max_unacknowledged = (partial.upload_pipeline_depth() as u64)
        .saturating_mul(DEFAULT_TRANSFER_CHUNK_SIZE_BYTES as u64);
    loop {
        if cancellation.is_cancelled() {
            partial.abort(true).await?;
            return Err(SftpError::Cancelled);
        }

        let bytes_read = match reader.read(&mut buffer).await {
            Ok(bytes_read) => bytes_read,
            Err(err) => {
                if transferred > 0 {
                    partial.mark_keep_on_error();
                }
                let cleanup_err = match partial.abort(false).await {
                    Ok(note) => note,
                    Err(err) => Some(err),
                };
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
                let _ = partial.abort(true).await;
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
            let _ = partial.abort(true).await;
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
                    if transferred > 0 {
                        partial.mark_keep_on_error();
                    }
                    let cleanup_err = match partial.abort(false).await {
                        Ok(note) => note,
                        Err(err) => Some(err),
                    };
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
        let _ = partial.abort(true).await;
        return Err(SftpError::Cancelled);
    };
    if let Err(err) = shutdown_result {
        let cleanup_err = match partial.abort(false).await {
            Ok(note) => note,
            Err(err) => Some(err),
        };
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
