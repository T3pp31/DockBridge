use std::path::Path;
use std::time::Duration;

use rand::RngExt as _;
use tokio_util::sync::CancellationToken;

use crate::error::{RemoteStatusCode, SftpError, TransferError};
use crate::sftp::SftpClient;
use crate::ssh::SshSession;
use crate::transfer_overwrite::TransferOverwritePolicy;

use super::TransferManager;

impl TransferManager {
    pub(super) async fn run_upload_with_retries(
        &self,
        session: &SshSession,
        task_id: u64,
        local_path: &Path,
        remote_path: &str,
        overwrite_policy: TransferOverwritePolicy,
    ) -> Result<(), TransferError> {
        let client = SftpClient::new(session);
        let total_bytes = tokio::fs::metadata(local_path)
            .await
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        self.set_task_total_bytes(task_id, total_bytes);

        // Capture the cancellation token once. Callers must not re-lookup by
        // task id: `retry_transfer` removes the map entry for terminal tasks,
        // and an id-based check would revive a cancelled transfer (issue #307).
        let cancellation = self.cancellation_token(task_id);

        // `retry_count` config means the number of RETRIES after the first
        // attempt (issue #310): `transfer_retry_count = 3` performs 3
        // retries, i.e. up to 4 attempts total.
        let attempts = self.retry_count.saturating_add(1).max(1);
        let mut last_error: Option<SftpError> = None;
        let mut attempt = 0;

        let mut retry_index = 0_u32;
        for current in 1..=attempts {
            if cancellation.is_cancelled() {
                return Err(TransferError::Cancelled);
            }

            attempt = current;
            self.reset_task_progress(task_id);
            match client
                .upload_cancellable(
                    local_path,
                    remote_path,
                    self.chunk_size,
                    overwrite_policy,
                    cancellation.clone(),
                    |transferred| self.update_task_progress(task_id, transferred),
                )
                .await
            {
                Ok(()) => return Ok(()),
                Err(SftpError::Cancelled) => return Err(TransferError::Cancelled),
                Err(SftpError::CleanupFailed { message, .. }) if cancellation.is_cancelled() => {
                    // Only a genuine partial-cleanup failure is labeled as one;
                    // other errors that race a cancel propagate as themselves.
                    return Err(TransferError::CleanupFailed { message });
                }
                Err(err) => {
                    let non_retryable = is_non_retryable_error(&err);
                    last_error = Some(err);
                    if non_retryable {
                        break;
                    }
                    if current < attempts {
                        // Exponential backoff with jitter between retries;
                        // still abortable while waiting.
                        retry_index = retry_index.saturating_add(1);
                        if self.sleep_backoff(cancellation.clone(), retry_index).await {
                            return Err(TransferError::Cancelled);
                        }
                        tracing::warn!(
                            task_id,
                            attempt = current,
                            max_attempts = attempts,
                            "upload attempt failed, retrying"
                        );
                    }
                }
            }
        }

        Err(TransferError::RetriesExhausted {
            attempts: attempt.max(1),
            message: last_error
                .map(|error| error.to_string())
                .unwrap_or_else(|| "unknown transfer error".to_string()),
        })
    }

    /// Sleeps with exponential backoff + jitter (1s, 2s, 4s, ... capped at 30s)
    /// between retry attempts. Returns `true` when the transfer was cancelled
    /// during the wait (so the caller aborts immediately).
    async fn sleep_backoff(&self, cancellation: CancellationToken, retry_index: u32) -> bool {
        #[cfg(test)]
        let delay = Duration::from_millis(
            self.backoff_override_ms
                .unwrap_or_else(|| backoff_delay_ms(retry_index)),
        );
        #[cfg(not(test))]
        let delay = Duration::from_millis(backoff_delay_ms(retry_index));

        tracing::info!(
            retry_backoff_ms = delay.as_millis(),
            "waiting before retrying transfer"
        );

        #[cfg(test)]
        self.backoff_started.notify_one();

        tokio::time::timeout(delay, cancellation.cancelled())
            .await
            .is_ok()
            || cancellation.is_cancelled()
    }

    pub(super) async fn run_download_with_retries(
        &self,
        session: &SshSession,
        task_id: u64,
        remote_path: &str,
        local_path: &Path,
        overwrite_policy: TransferOverwritePolicy,
    ) -> Result<(), TransferError> {
        let client = SftpClient::new(session);
        let total_bytes = client.remote_file_size(remote_path).await.unwrap_or(0);
        self.set_task_total_bytes(task_id, total_bytes);

        // Capture the cancellation token once; see run_upload_with_retries.
        let cancellation = self.cancellation_token(task_id);

        // `retry_count` config means the number of RETRIES after the first
        // attempt (issue #310).
        let attempts = self.retry_count.saturating_add(1).max(1);
        let mut last_error: Option<SftpError> = None;
        let mut attempt = 0;

        let mut retry_index = 0_u32;
        for current in 1..=attempts {
            if cancellation.is_cancelled() {
                return Err(TransferError::Cancelled);
            }

            attempt = current;
            self.reset_task_progress(task_id);
            match client
                .download_cancellable(
                    remote_path,
                    local_path,
                    self.chunk_size,
                    self.download_pipeline_depth,
                    overwrite_policy,
                    cancellation.clone(),
                    |transferred| self.update_task_progress(task_id, transferred),
                )
                .await
            {
                Ok(()) => return Ok(()),
                Err(SftpError::Cancelled) => return Err(TransferError::Cancelled),
                Err(SftpError::CleanupFailed { message, .. }) if cancellation.is_cancelled() => {
                    // Only a genuine partial-cleanup failure is labeled as one;
                    // other errors that race a cancel propagate as themselves.
                    return Err(TransferError::CleanupFailed { message });
                }
                Err(err) => {
                    let non_retryable = is_non_retryable_error(&err);
                    last_error = Some(err);
                    if non_retryable {
                        break;
                    }
                    if current < attempts {
                        // Exponential backoff with jitter between retries;
                        // still abortable while waiting.
                        retry_index = retry_index.saturating_add(1);
                        if self.sleep_backoff(cancellation.clone(), retry_index).await {
                            return Err(TransferError::Cancelled);
                        }
                        tracing::warn!(
                            task_id,
                            attempt = current,
                            max_attempts = attempts,
                            "download attempt failed, retrying"
                        );
                    }
                }
            }
        }

        Err(TransferError::RetriesExhausted {
            attempts: attempt.max(1),
            message: last_error
                .map(|error| error.to_string())
                .unwrap_or_else(|| "unknown transfer error".to_string()),
        })
    }
}

/// Returns the exponential-backoff delay in milliseconds for retry
/// `retry_index` (1-based), with 50%..100% jitter. Sequence: ~1s, ~2s, ~4s,
/// ... capped at 30s.
pub(super) fn backoff_delay_ms(retry_index: u32) -> u64 {
    const BACKOFF_BASE_MS: u64 = 1_000;
    const BACKOFF_MAX_MS: u64 = 30_000;

    let exponent = (retry_index.saturating_sub(1)).min(6);
    let base = BACKOFF_BASE_MS.saturating_mul(1_u64 << exponent);
    let capped = base.min(BACKOFF_MAX_MS);
    // Jitter: 50%..100% of the computed delay to avoid thundering herds.
    rand::rng().random_range(capped / 2..=capped)
}

/// Returns `true` when retrying the same transfer is unlikely to succeed.
///
/// Decided from the typed [`SftpError`] variant, not the formatted message
/// string. String matching on "failure" / "no such file" misfires for paths
/// like `~/Documents/failure-report.txt` (issue #308).
pub(super) fn is_non_retryable_error(error: &SftpError) -> bool {
    match error {
        // A local listing-size policy cannot be fixed by retrying the same server response.
        SftpError::DirectoryListingLimitExceeded { .. } => true,
        SftpError::RemoteStatus { code, .. } => {
            // SSH_FX_* codes that a retry cannot recover from.
            matches!(
                code,
                RemoteStatusCode::NoSuchFile
                    | RemoteStatusCode::PermissionDenied
                    | RemoteStatusCode::BadMessage
                    | RemoteStatusCode::OpUnsupported
            )
        }
        // A generic upload/download/cleanup failure may wrap a typed server
        // status; only the explicit "permission denied" / "overwrite disabled"
        // messages are deemed non-retryable from text.
        SftpError::UploadFailed { message, .. }
        | SftpError::DownloadFailed { message, .. }
        | SftpError::RenameFailed { message, .. }
        | SftpError::MkdirFailed { message, .. }
        | SftpError::DeleteFailed { message, .. }
        | SftpError::StatFailed { message, .. }
        | SftpError::WalkFailed { message, .. } => {
            let lower = message.to_lowercase();
            lower.contains("permission denied")
                || lower.contains("already exists and overwrite is disabled")
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio_util::sync::CancellationToken;

    use crate::config::AppConfig;
    use crate::transfer::TransferManager;

    #[tokio::test]
    async fn sleep_backoff_uses_captured_cancellation_token() {
        let mut manager = TransferManager::new(&AppConfig::default());
        manager.backoff_override_ms = Some(0);
        manager.register_cancellation_token(22);
        manager.request_cancellation(22);

        let captured = manager.cancellation_token(22);
        manager.remove_cancellation_token(22);

        assert!(manager.sleep_backoff(captured, 1).await);
    }

    #[tokio::test]
    async fn sleep_backoff_wakes_when_cancelled_during_wait() {
        let mut manager = TransferManager::new(&AppConfig::default());
        manager.backoff_override_ms = Some(60_000);
        let cancellation = CancellationToken::new();

        let backoff = manager.sleep_backoff(cancellation.clone(), 1);
        let backoff_started = &manager.backoff_started;
        let cancel_during_wait = {
            let cancellation = cancellation.clone();
            async move {
                backoff_started.notified().await;
                cancellation.cancel();
            }
        };
        let (cancelled, ()) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(backoff, cancel_during_wait)
        })
        .await
        .expect("cancellation must interrupt the 60-second backoff");

        assert!(cancelled);
    }

    #[tokio::test]
    async fn sleep_backoff_returns_false_when_not_cancelled() {
        let mut manager = TransferManager::new(&AppConfig::default());
        manager.backoff_override_ms = Some(0);

        assert!(!manager.sleep_backoff(CancellationToken::new(), 1).await);
    }
}
