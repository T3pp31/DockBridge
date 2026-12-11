use std::path::PathBuf;

use dockbridge_core::{
    inspect_private_key_algorithm as core_inspect_private_key_algorithm, AuthType, BatchResult,
    ConnectionProfile, KnownHostEntry, PrivateKeyAlgorithm, RemoteFile, SecretPassword,
    TransferDirection, TransferEndpoint, TransferOverwritePolicy, TransferStatus, TransferTask,
};

use crate::errors::{map_app_error, DockBridgeError};
use crate::records::{
    AuthTypeRecord, BatchResultRecord, ConnectionProfileRecord, KnownHostAliasRecord,
    KnownHostEntryRecord, PrivateKeyAlgorithmRecord, RemoteFileRecord, TransferDirectionRecord,
    TransferEndpointRecord, TransferOverwritePolicyRecord, TransferStatusRecord,
    TransferTaskRecord,
};
use crate::SecretCredential;

impl From<TransferOverwritePolicyRecord> for TransferOverwritePolicy {
    fn from(value: TransferOverwritePolicyRecord) -> Self {
        match value {
            TransferOverwritePolicyRecord::Replace => TransferOverwritePolicy::Replace,
            TransferOverwritePolicyRecord::FailIfExists => TransferOverwritePolicy::FailIfExists,
        }
    }
}

impl From<BatchResult> for BatchResultRecord {
    fn from(value: BatchResult) -> Self {
        Self {
            succeeded: value.succeeded,
            failed: value.failed,
            skipped: value.skipped,
        }
    }
}

pub(super) fn to_core_profile(profile: ConnectionProfileRecord) -> ConnectionProfile {
    let auth = match profile.auth_type {
        AuthTypeRecord::Password { password } => AuthType::Password {
            password: SecretPassword::from_zeroizing(password.into_inner()),
        },
        AuthTypeRecord::PrivateKey {
            key_path,
            passphrase,
        } => AuthType::PrivateKey {
            key_path: PathBuf::from(key_path),
            passphrase: passphrase.map(|value| SecretPassword::from_zeroizing(value.into_inner())),
        },
    };

    ConnectionProfile {
        host: profile.host,
        port: profile.port,
        username: profile.username,
        auth,
    }
}

pub(super) fn to_known_host_entry_record(entry: KnownHostEntry) -> KnownHostEntryRecord {
    KnownHostEntryRecord {
        host: entry.host,
        port: entry.port,
        fingerprint_sha256: entry.fingerprint_sha256,
        algorithm: entry.algorithm,
        aliases: entry
            .aliases
            .into_iter()
            .map(|alias| KnownHostAliasRecord {
                host: alias.host,
                port: alias.port,
            })
            .collect(),
        excluded_aliases: entry
            .excluded_aliases
            .into_iter()
            .map(|alias| KnownHostAliasRecord {
                host: alias.host,
                port: alias.port,
            })
            .collect(),
        public_key_openssh: entry.public_key_openssh,
    }
}

pub(super) fn to_remote_file_record(file: RemoteFile) -> RemoteFileRecord {
    RemoteFileRecord {
        name: file.name,
        path: file.path,
        is_directory: file.is_directory,
        is_symlink: file.is_symlink,
        size: file.size,
        modified_at_secs: file.modified_at_secs,
        permissions: file.permissions,
        uid: file.uid,
        gid: file.gid,
        symlink_target: file.symlink_target,
        symlink_target_is_dir: file.symlink_target_is_dir,
    }
}

pub(super) fn to_transfer_endpoint_record(endpoint: TransferEndpoint) -> TransferEndpointRecord {
    TransferEndpointRecord {
        host: endpoint.host,
        port: endpoint.port,
        username: endpoint.username,
    }
}

pub(super) fn to_transfer_task_record(task: TransferTask) -> TransferTaskRecord {
    TransferTaskRecord {
        id: task.id,
        session_id: task.session_id,
        endpoint: to_transfer_endpoint_record(task.endpoint),
        direction: match task.direction {
            TransferDirection::Upload => TransferDirectionRecord::Upload,
            TransferDirection::Download => TransferDirectionRecord::Download,
        },
        local_path: task.local_path.display().to_string(),
        remote_path: task.remote_path,
        status: match task.status {
            TransferStatus::Pending => TransferStatusRecord::Pending,
            TransferStatus::InProgress => TransferStatusRecord::InProgress,
            TransferStatus::Completed => TransferStatusRecord::Completed,
            TransferStatus::Failed { message } => TransferStatusRecord::Failed { message },
            TransferStatus::Cancelled => TransferStatusRecord::Cancelled,
        },
        bytes_transferred: task.bytes_transferred,
        total_bytes: task.total_bytes,
    }
}

#[uniffi::export]
fn inspect_private_key_algorithm(
    key_path: String,
    passphrase: Option<SecretCredential>,
) -> Result<PrivateKeyAlgorithmRecord, DockBridgeError> {
    let passphrase = passphrase.map(SecretCredential::into_inner);
    let algorithm = core_inspect_private_key_algorithm(
        PathBuf::from(&key_path).as_path(),
        passphrase.as_deref().map(String::as_str),
    )
    .map_err(|error| map_app_error(error.into()))?;

    Ok(match algorithm {
        PrivateKeyAlgorithm::Ed25519 => PrivateKeyAlgorithmRecord::Ed25519,
        PrivateKeyAlgorithm::Ecdsa => PrivateKeyAlgorithmRecord::Ecdsa,
        PrivateKeyAlgorithm::Rsa => PrivateKeyAlgorithmRecord::Rsa,
        PrivateKeyAlgorithm::Other(label) => PrivateKeyAlgorithmRecord::Other { label },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspect_private_key_algorithm_preserves_typed_load_error() {
        let result = inspect_private_key_algorithm("/definitely/missing/key".to_string(), None);

        match result {
            Err(DockBridgeError::PrivateKeyLoadFailed { path, message }) => {
                assert_eq!(path, "/definitely/missing/key");
                assert!(!message.is_empty());
            }
            Err(other) => panic!("expected PrivateKeyLoadFailed, got {other:?}"),
            Ok(_) => panic!("missing private key must fail"),
        }
    }
}
