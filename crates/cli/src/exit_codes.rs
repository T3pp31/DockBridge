use dockbridge_core::{AppError, ConnectionError, SecurityError, SftpError, TransferError};

pub(crate) const EXIT_OK: u8 = 0;
pub(crate) const EXIT_OTHER: u8 = 1;
pub(crate) const EXIT_USAGE_CONFIG: u8 = 2;
pub(crate) const EXIT_HOST_KEY: u8 = 3;
pub(crate) const EXIT_AUTH: u8 = 4;
pub(crate) const EXIT_TRANSFER: u8 = 5;
pub(crate) const EXIT_CANCELLED: u8 = 6;

/// Maps an application error to a stable CLI exit code so scripts can branch on
/// the failure category. See `--help` for the documented table.
pub(crate) fn exit_code_for_error(err: &anyhow::Error) -> u8 {
    // Walk the whole cause chain: ConfigError reach the `?` operator as bare
    // errors and are not always wrapped in `AppError`.
    for cause in err.chain() {
        if let Some(app) = cause.downcast_ref::<AppError>() {
            return match app {
                AppError::Config(_) => EXIT_USAGE_CONFIG,
                AppError::Auth(_) => EXIT_AUTH,
                AppError::Transfer(TransferError::Cancelled) => EXIT_CANCELLED,
                AppError::Transfer(_) => EXIT_TRANSFER,
                AppError::Sftp(SftpError::Cancelled) => EXIT_CANCELLED,
                // Any other SFTP error during a transfer/list is a transfer
                // failure (I/O, status code, timeout) for script classification.
                AppError::Sftp(_) => EXIT_TRANSFER,
                AppError::Security(
                    SecurityError::HostKeyMismatch { .. } | SecurityError::HostKeyRejected { .. },
                ) => EXIT_HOST_KEY,
                AppError::Connection(ConnectionError::HostKeyRejected { .. }) => EXIT_HOST_KEY,
                _ => EXIT_OTHER,
            };
        }
        if cause
            .downcast_ref::<dockbridge_core::ConfigError>()
            .is_some()
        {
            return EXIT_USAGE_CONFIG;
        }
        if let Some(transfer) = cause.downcast_ref::<TransferError>() {
            return if matches!(transfer, TransferError::Cancelled) {
                EXIT_CANCELLED
            } else {
                EXIT_TRANSFER
            };
        }
        // Bare typed errors from the SFTP client / TransferManager (issue #580).
        if let Some(sftp) = cause.downcast_ref::<SftpError>() {
            return if matches!(sftp, SftpError::Cancelled) {
                EXIT_CANCELLED
            } else {
                EXIT_TRANSFER
            };
        }
    }
    EXIT_OTHER
}

#[cfg(test)]
mod tests {
    use super::*;
    use dockbridge_core::AuthError;

    #[test]
    fn exit_code_mapping_covers_categories() {
        let err = anyhow::Error::new(AppError::Auth(AuthError::Failed {
            username: "test".to_string(),
        }));
        assert_eq!(exit_code_for_error(&err), EXIT_AUTH);

        let err = anyhow::Error::new(AppError::Transfer(TransferError::Cancelled));
        assert_eq!(exit_code_for_error(&err), EXIT_CANCELLED);

        let err = anyhow::Error::new(AppError::Sftp(SftpError::Cancelled));
        assert_eq!(exit_code_for_error(&err), EXIT_CANCELLED);

        let err = anyhow::Error::new(AppError::Transfer(TransferError::TaskNotFound {
            task_id: 1,
        }));
        assert_eq!(exit_code_for_error(&err), EXIT_TRANSFER);

        let err = anyhow::Error::new(AppError::Security(SecurityError::HostKeyRejected {
            host: "h".to_string(),
            port: 22,
        }));
        assert_eq!(exit_code_for_error(&err), EXIT_HOST_KEY);

        let err = anyhow::Error::new(AppError::Connection(ConnectionError::HostKeyRejected {
            host: "h".to_string(),
            port: 22,
        }));
        assert_eq!(exit_code_for_error(&err), EXIT_HOST_KEY);

        let err = anyhow::Error::new(AppError::Config(dockbridge_core::ConfigError::NotFound {
            path: "x".to_string(),
        }));
        assert_eq!(exit_code_for_error(&err), EXIT_USAGE_CONFIG);

        let err = anyhow::Error::new(AppError::Connection(ConnectionError::Timeout {
            timeout_secs: 30,
        }));
        assert_eq!(exit_code_for_error(&err), EXIT_OTHER);
    }

    #[test]
    fn exit_code_mapping_covers_additional_variants() {
        // Non-cancelled SFTP errors map to EXIT_TRANSFER.
        let err = anyhow::Error::new(AppError::Sftp(SftpError::ListFailed {
            path: "/".to_string(),
            message: "boom".to_string(),
        }));
        assert_eq!(exit_code_for_error(&err), EXIT_TRANSFER);

        let err = anyhow::Error::new(AppError::Sftp(SftpError::UploadFailed {
            local: "l".to_string(),
            remote: "r".to_string(),
            message: "boom".to_string(),
        }));
        assert_eq!(exit_code_for_error(&err), EXIT_TRANSFER);

        // Host key mismatch is EXIT_HOST_KEY.
        let err = anyhow::Error::new(AppError::Security(SecurityError::HostKeyMismatch {
            host: "h".to_string(),
            port: 22,
            expected: "abc".to_string(),
            actual: "def".to_string(),
        }));
        assert_eq!(exit_code_for_error(&err), EXIT_HOST_KEY);

        // Non-host-key connection variants are EXIT_OTHER.
        let err = anyhow::Error::new(AppError::Connection(ConnectionError::ConnectFailed {
            host: "h".to_string(),
            port: 22,
            message: "nope".to_string(),
        }));
        assert_eq!(exit_code_for_error(&err), EXIT_OTHER);
    }

    #[test]
    fn unknown_anyhow_error_maps_to_other() {
        let err = anyhow::anyhow!("something else went wrong");
        assert_eq!(exit_code_for_error(&err), EXIT_OTHER);
    }

    #[test]
    fn bare_sftp_error_maps_to_transfer_exit_code() {
        let err = anyhow::Error::new(SftpError::ListFailed {
            path: "/missing".to_string(),
            message: "no such file".to_string(),
        });
        assert_eq!(exit_code_for_error(&err), EXIT_TRANSFER);

        let err = anyhow::Error::new(SftpError::UploadFailed {
            local: "l".to_string(),
            remote: "r".to_string(),
            message: "permission denied".to_string(),
        });
        assert_eq!(exit_code_for_error(&err), EXIT_TRANSFER);
    }

    #[test]
    fn bare_sftp_cancelled_maps_to_cancelled_exit_code() {
        let err = anyhow::Error::new(SftpError::Cancelled);
        assert_eq!(exit_code_for_error(&err), EXIT_CANCELLED);
    }

    #[test]
    fn bare_transfer_error_maps_to_transfer_exit_code() {
        let err = anyhow::Error::new(TransferError::RetriesExhausted {
            attempts: 3,
            message: "timeout".to_string(),
        });
        assert_eq!(exit_code_for_error(&err), EXIT_TRANSFER);

        let err = anyhow::Error::new(TransferError::Cancelled);
        assert_eq!(exit_code_for_error(&err), EXIT_CANCELLED);
    }

    #[test]
    fn context_around_bare_transfer_error_still_classifies() {
        let err: anyhow::Error = anyhow::Error::new(TransferError::RetriesExhausted {
            attempts: 2,
            message: "write failed".to_string(),
        })
        .context("upload failed");
        assert_eq!(exit_code_for_error(&err), EXIT_TRANSFER);
    }
}
