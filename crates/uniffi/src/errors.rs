use dockbridge_core::is_connection_lost_message;

/// Flat error type exposed to Swift.
#[derive(Debug, Clone, uniffi::Error)]
pub enum DockBridgeError {
    ConnectionLost { message: String },
    HostKeyMismatch { host: String, port: u16 },
    HostKeyRejected { host: String, port: u16 },
    AuthFailed { username: String },
    PrivateKeyLoadFailed { path: String, message: String },
    Cancelled,
    Config { message: String },
    Other { message: String },
}

impl std::fmt::Display for DockBridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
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
            Self::Cancelled => write!(f, "transfer was cancelled"),
            Self::Config { message } => write!(f, "{message}"),
            Self::Other { message } => write!(f, "{message}"),
        }
    }
}

pub(crate) fn map_error(error: impl std::fmt::Display) -> DockBridgeError {
    // Fallback for errors reachable only through their Display string.
    // Callers with a strongly typed error should use `map_app_error` so
    // known categories keep their variants instead of a flat message.
    DockBridgeError::Other {
        message: error.to_string(),
    }
}

pub(crate) fn map_app_error(error: dockbridge_core::AppError) -> DockBridgeError {
    use dockbridge_core::{
        AppError as App, AuthError, ConnectionError, SecurityError, TransferError,
    };
    match error {
        App::Connection(ConnectionError::HostKeyRejected { host, port }) => {
            DockBridgeError::HostKeyRejected { host, port }
        }
        App::Connection(ConnectionError::ConnectFailed { message, .. }) => {
            if is_connection_lost_message(&message) {
                DockBridgeError::ConnectionLost { message }
            } else {
                DockBridgeError::Other { message }
            }
        }
        App::Connection(ConnectionError::Timeout { timeout_secs }) => {
            DockBridgeError::ConnectionLost {
                message: format!("connection timed out after {timeout_secs} seconds"),
            }
        }
        App::Auth(dockbridge_core::AuthError::Failed { username }) => {
            DockBridgeError::AuthFailed { username }
        }
        App::Auth(AuthError::PrivateKeyLoadFailed { path, message }) => {
            DockBridgeError::PrivateKeyLoadFailed { path, message }
        }
        App::Security(dockbridge_core::SecurityError::HostKeyMismatch { host, port, .. }) => {
            DockBridgeError::HostKeyMismatch { host, port }
        }
        App::Security(SecurityError::HostKeyRejected { host, port }) => {
            DockBridgeError::HostKeyRejected { host, port }
        }
        App::Sftp(dockbridge_core::SftpError::Cancelled)
        | App::Transfer(TransferError::Cancelled) => DockBridgeError::Cancelled,
        other => DockBridgeError::Other {
            message: other.to_string(),
        },
    }
}

pub(crate) fn map_error_string(message: impl Into<String>) -> DockBridgeError {
    DockBridgeError::Other {
        message: message.into(),
    }
}
