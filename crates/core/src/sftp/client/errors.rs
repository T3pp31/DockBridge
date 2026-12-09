use russh_sftp::client::error::Error as SftpClientError;

use crate::error::{RemoteStatusCode, SftpError};
use crate::ssh::connection_health::is_connection_lost_message;

/// Classifies a raw russh-sftp client error into a typed [`SftpError`].
///
/// SFTP `Status` packets map to [`SftpError::RemoteStatus`] using the
/// protocol-defined `status_code`; timeouts map to [`SftpError::Timeout`];
/// anything else is preserved as a generic error with a message.
pub(super) fn classify_sftp_client_error(err: SftpClientError, path: &str) -> SftpError {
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
pub(super) fn remote_status_code(err: &SftpClientError) -> Option<RemoteStatusCode> {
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
pub(super) fn is_remote_no_such_file_error(err: &SftpClientError) -> bool {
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
pub(super) fn is_remote_file_exists_error(err: &SftpClientError) -> bool {
    matches!(remote_status_code(err), Some(RemoteStatusCode::Failure))
}
