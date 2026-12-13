use dockbridge_core::is_connection_lost_message;

/// Structured error type exposed to Swift.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Error)]
pub enum DockBridgeError {
    Timeout {
        message: String,
    },
    ConnectFailed {
        host: String,
        port: u16,
        message: String,
    },
    ConnectionLost {
        message: String,
    },
    HostKeyMismatch {
        host: String,
        port: u16,
    },
    HostKeyRejected {
        host: String,
        port: u16,
    },
    AuthFailed {
        username: String,
    },
    PrivateKeyLoadFailed {
        path: String,
        message: String,
    },
    InvalidRemotePath {
        path: String,
    },
    WalkLimitExceeded {
        limit: String,
        value: u64,
        path: String,
    },
    Cancelled,
    Config {
        message: String,
    },
    Other {
        message: String,
    },
}

impl std::fmt::Display for DockBridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout { message } => write!(f, "{message}"),
            Self::ConnectFailed {
                host,
                port,
                message,
            } => write!(f, "failed to connect to {host}:{port}: {message}"),
            Self::ConnectionLost { message } => write!(f, "{message}"),
            Self::HostKeyMismatch { host, port } => {
                write!(f, "host key mismatch for {host}:{port}")
            }
            Self::HostKeyRejected { host, port } => {
                write!(f, "host key rejected for {host}:{port}")
            }
            Self::AuthFailed { username } => write!(f, "authentication failed for {username}"),
            Self::PrivateKeyLoadFailed { path, message } => {
                write!(f, "failed to load private key from {path}: {message}")
            }
            Self::InvalidRemotePath { path } => write!(f, "invalid remote path '{path}'"),
            Self::WalkLimitExceeded { limit, value, path } => write!(
                f,
                "directory walk limit exceeded: {limit} (value {value}) at '{path}'"
            ),
            Self::Cancelled => write!(f, "transfer was cancelled"),
            Self::Config { message } => write!(f, "{message}"),
            Self::Other { message } => write!(f, "{message}"),
        }
    }
}

fn map_message(message: String) -> DockBridgeError {
    if is_connection_lost_message(&message) {
        DockBridgeError::ConnectionLost { message }
    } else {
        DockBridgeError::Other { message }
    }
}

fn map_io_error(error: std::io::Error) -> DockBridgeError {
    use std::io::ErrorKind;
    let kind = error.kind();
    let message = error.to_string();
    match kind {
        ErrorKind::TimedOut => DockBridgeError::Timeout { message },
        ErrorKind::UnexpectedEof
        | ErrorKind::ConnectionReset
        | ErrorKind::ConnectionAborted
        | ErrorKind::BrokenPipe
        | ErrorKind::NotConnected => DockBridgeError::ConnectionLost { message },
        _ => DockBridgeError::Other { message },
    }
}

impl From<dockbridge_core::AppError> for DockBridgeError {
    fn from(error: dockbridge_core::AppError) -> Self {
        use dockbridge_core::error::RemoteStatusCode;
        use dockbridge_core::{
            AppError as App, AuthError, ConfigError, ConnectionError, SecurityError, SftpError,
            TransferError,
        };

        match error {
            App::Connection(error) => match error {
                ConnectionError::ConnectFailed {
                    host,
                    port,
                    message,
                } => DockBridgeError::ConnectFailed {
                    host,
                    port,
                    message,
                },
                ConnectionError::Timeout { .. } => DockBridgeError::Timeout {
                    message: error.to_string(),
                },
                ConnectionError::HostKeyRejected { host, port } => {
                    DockBridgeError::HostKeyRejected { host, port }
                }
                ConnectionError::Other(error) => map_message(error.to_string()),
            },
            App::Auth(error) => match error {
                AuthError::Failed { username } => DockBridgeError::AuthFailed { username },
                AuthError::MethodUnavailable => DockBridgeError::Other {
                    message: error.to_string(),
                },
                AuthError::PrivateKeyLoadFailed { path, message } => {
                    DockBridgeError::PrivateKeyLoadFailed { path, message }
                }
            },
            App::Sftp(error) => match error {
                SftpError::SubsystemFailed { .. }
                | SftpError::ListFailed { .. }
                | SftpError::DirectoryListingLimitExceeded { .. }
                | SftpError::UploadFailed { .. }
                | SftpError::DownloadFailed { .. }
                | SftpError::DeleteFailed { .. }
                | SftpError::RenameFailed { .. }
                | SftpError::MkdirFailed { .. }
                | SftpError::CanonicalizeFailed { .. }
                | SftpError::StatFailed { .. }
                | SftpError::WalkFailed { .. }
                | SftpError::CleanupFailed { .. } => map_message(error.to_string()),
                SftpError::InvalidRemotePath { path } => {
                    DockBridgeError::InvalidRemotePath { path }
                }
                SftpError::DirectoryWalkLimitExceeded { limit, value, path } => {
                    DockBridgeError::WalkLimitExceeded { limit, value, path }
                }
                SftpError::RemoteStatus {
                    code: RemoteStatusCode::NoConnection | RemoteStatusCode::ConnectionLost,
                    ..
                } => DockBridgeError::ConnectionLost {
                    message: error.to_string(),
                },
                SftpError::RemoteStatus { .. } => DockBridgeError::Other {
                    message: error.to_string(),
                },
                SftpError::Timeout { .. } => DockBridgeError::Timeout {
                    message: error.to_string(),
                },
                SftpError::Cancelled => DockBridgeError::Cancelled,
                SftpError::DirectoryNotEmpty { .. } => DockBridgeError::Other {
                    message: error.to_string(),
                },
                SftpError::Other(error) => map_message(error.to_string()),
            },
            App::Transfer(error) => match error {
                TransferError::TaskNotFound { .. }
                | TransferError::RetriesExhausted { .. }
                | TransferError::TaskStillRunning { .. }
                | TransferError::EndpointMismatch { .. }
                | TransferError::CleanupFailed { .. } => map_message(error.to_string()),
                TransferError::Cancelled => DockBridgeError::Cancelled,
                TransferError::Sftp(error) => DockBridgeError::from(App::Sftp(error)),
            },
            App::Security(error) => match error {
                SecurityError::HostKeyMismatch { host, port, .. } => {
                    DockBridgeError::HostKeyMismatch { host, port }
                }
                SecurityError::HostKeyRejected { host, port } => {
                    DockBridgeError::HostKeyRejected { host, port }
                }
                SecurityError::KnownHostsReadFailed { .. }
                | SecurityError::KnownHostsWriteFailed { .. } => DockBridgeError::Other {
                    message: error.to_string(),
                },
            },
            App::Config(error) => match error {
                ConfigError::ParseFailed { .. }
                | ConfigError::NotFound { .. }
                | ConfigError::InvalidTransferChunkSize { .. }
                | ConfigError::InvalidValue { .. }
                | ConfigError::InvalidPath { .. } => DockBridgeError::Config {
                    message: error.to_string(),
                },
            },
            App::Io(error) => map_io_error(error),
        }
    }
}

pub(crate) fn map_app_error(error: dockbridge_core::AppError) -> DockBridgeError {
    error.into()
}

pub(crate) fn map_core_error(error: impl Into<dockbridge_core::AppError>) -> DockBridgeError {
    map_app_error(error.into())
}

pub(crate) fn map_error_string(message: impl Into<String>) -> DockBridgeError {
    DockBridgeError::Other {
        message: message.into(),
    }
}
