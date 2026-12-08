use dockbridge_core::TransferOverwritePolicy;

use crate::SecretCredential;

/// Application configuration passed from Swift.
#[derive(uniffi::Record)]
pub struct AppConfigRecord {
    pub connection_timeout_secs: u64,
    pub session_health_check_interval_secs: u64,
    pub transfer_retry_count: u32,
    pub transfer_chunk_size_bytes: u64,
    pub transfer_download_pipeline_depth: u64,
    pub transfer_upload_pipeline_depth: u64,
    pub ssh_inactivity_timeout_secs: Option<u64>,
    pub ssh_keepalive_interval_secs: u64,
    pub known_hosts_path: String,
    pub openssh_known_hosts_path: String,
    pub merge_openssh_known_hosts_on_connect: bool,
    pub known_hosts_strict_mode: bool,
    pub fail_connect_on_openssh_merge_error: bool,
    pub directory_walk_max_files: u64,
    pub directory_walk_max_depth: u32,
    pub directory_walk_max_total_bytes: u64,
}

/// Authentication method for a connection profile.
#[derive(uniffi::Enum)]
pub enum AuthTypeRecord {
    Password {
        password: SecretCredential,
    },
    PrivateKey {
        key_path: String,
        passphrase: Option<SecretCredential>,
    },
}

/// SSH connection parameters passed from Swift.
#[derive(uniffi::Record)]
pub struct ConnectionProfileRecord {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth_type: AuthTypeRecord,
}

/// Remote file metadata returned to Swift.
#[derive(uniffi::Record)]
pub struct RemoteFileRecord {
    pub name: String,
    pub path: String,
    pub is_directory: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub modified_at_secs: Option<u64>,
    /// POSIX permission bits (e.g. `0o755`) when reported by the server.
    pub permissions: Option<u32>,
    /// Numeric owner id when reported by the server.
    pub uid: Option<u32>,
    /// Numeric group id when reported by the server.
    pub gid: Option<u32>,
    /// Resolved symlink target (only set for single-path `stat`).
    pub symlink_target: Option<String>,
    /// Whether the symlink target resolves to a directory.
    pub symlink_target_is_dir: Option<bool>,
}

/// Direction of a file transfer task.
#[derive(uniffi::Enum)]
pub enum TransferDirectionRecord {
    Upload,
    Download,
}

/// Policy applied when the transfer destination already exists.
#[derive(uniffi::Enum)]
pub enum TransferOverwritePolicyRecord {
    Replace,
    FailIfExists,
}

impl From<TransferOverwritePolicyRecord> for TransferOverwritePolicy {
    fn from(value: TransferOverwritePolicyRecord) -> Self {
        match value {
            TransferOverwritePolicyRecord::Replace => TransferOverwritePolicy::Replace,
            TransferOverwritePolicyRecord::FailIfExists => TransferOverwritePolicy::FailIfExists,
        }
    }
}

/// Lifecycle status of a transfer task.
#[derive(uniffi::Enum)]
pub enum TransferStatusRecord {
    Pending,
    InProgress,
    Completed,
    Failed { message: String },
    Cancelled,
}

/// Aggregate outcome of a directory (batch) transfer.
#[derive(uniffi::Record)]
pub struct BatchResultRecord {
    /// Tasks that completed successfully.
    pub succeeded: u64,
    /// Tasks that finished with a failure.
    pub failed: u64,
    /// Entries that were skipped during the walk and never enqueued.
    pub skipped: u64,
}

impl From<dockbridge_core::BatchResult> for BatchResultRecord {
    fn from(value: dockbridge_core::BatchResult) -> Self {
        Self {
            succeeded: value.succeeded,
            failed: value.failed,
            skipped: value.skipped,
        }
    }
}

/// Private key algorithm classification exposed to Swift.
#[derive(uniffi::Enum)]
pub enum PrivateKeyAlgorithmRecord {
    Ed25519,
    Ecdsa,
    Rsa,
    Other { label: String },
}

/// A queued or completed file transfer operation.
#[derive(uniffi::Record)]
pub struct TransferTaskRecord {
    pub id: u64,
    /// ID of the SSH session that enqueued this transfer.
    pub session_id: u64,
    pub direction: TransferDirectionRecord,
    pub local_path: String,
    pub remote_path: String,
    pub status: TransferStatusRecord,
    pub bytes_transferred: u64,
    pub total_bytes: u64,
}

/// Host key verification challenge presented to Swift.
#[derive(uniffi::Record)]
pub struct HostKeyChallenge {
    pub host: String,
    pub port: u16,
    pub fingerprint_sha256: String,
    pub expected_fingerprint_sha256: Option<String>,
}

/// Health of the known hosts trust store exposed to Swift.
#[derive(uniffi::Enum)]
pub enum KnownHostsStatusRecord {
    Available,
    Unavailable { reason: String },
}

/// A host identifier attached to a trusted key entry.
#[derive(uniffi::Record)]
pub struct KnownHostAliasRecord {
    pub host: String,
    pub port: u16,
}

/// Snapshot of a stored host key entry exposed to Swift.
#[derive(uniffi::Record)]
pub struct KnownHostEntryRecord {
    pub host: String,
    pub port: u16,
    pub fingerprint_sha256: String,
    pub algorithm: String,
    pub aliases: Vec<KnownHostAliasRecord>,
    pub excluded_aliases: Vec<KnownHostAliasRecord>,
    pub public_key_openssh: Option<String>,
}
