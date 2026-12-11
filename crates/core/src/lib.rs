//! DockBridge core library for SSH/SFTP operations.

#![cfg_attr(
    not(any(test, feature = "test-support")),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod config;
pub mod error;
pub mod security;
pub mod sftp;
pub mod ssh;
pub mod transfer;
pub mod transfer_overwrite;

pub use config::{
    clamp_transfer_chunk_size, ensure_known_hosts_parent, expand_tilde, u64_to_usize_or_invalid,
    validate_transfer_chunk_size, AppConfig, DirectoryWalkLimits, DEFAULT_DIRECTORY_WALK_MAX_DEPTH,
    DEFAULT_DIRECTORY_WALK_MAX_FILES, DEFAULT_DIRECTORY_WALK_MAX_TOTAL_BYTES,
    DEFAULT_TRANSFER_CHUNK_SIZE_BYTES, DEFAULT_TRANSFER_DOWNLOAD_PIPELINE_DEPTH,
    DEFAULT_TRANSFER_UPLOAD_PIPELINE_DEPTH, MAX_TRANSFER_CHUNK_SIZE_BYTES,
    MIN_TRANSFER_CHUNK_SIZE_BYTES,
};
pub use error::{
    AppError, AuthError, ConfigError, ConnectionError, SecurityError, SftpError, TransferError,
};
pub use security::{
    fingerprint_sha256, HostAlias, HostKeyCheckResult, KnownHostEntry, KnownHostsManager,
    KnownHostsStatus,
};
pub use sftp::{
    ensure_local_path_within_root, ensure_remote_path_within_root, normalize_remote_path,
    validate_remote_entry_name, validated_remote_entry, RemoteFile, SftpClient,
};
pub use ssh::{
    inspect_private_key_algorithm, is_connection_lost_message, AuthPromptHandler, AuthType,
    ConnectionProfile, HostKeyPrompt, KbdInteractivePrompt, PrivateKeyAlgorithm, SecretPassword,
    SshSession,
};
pub use transfer::{
    BatchResult, TransferDirection, TransferEndpoint, TransferManager, TransferStatus, TransferTask,
};
pub use transfer_overwrite::TransferOverwritePolicy;
