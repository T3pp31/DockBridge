//! UniFFI bridge exposing DockBridge core to Swift.

// UniFFI scaffolding emits a large `MetadataBuffer` const; allow it under `-D warnings`.
#![allow(clippy::large_const_arrays)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use dockbridge_core::{
    ensure_known_hosts_parent, expand_tilde,
    inspect_private_key_algorithm as core_inspect_private_key_algorithm,
    is_connection_lost_message, u64_to_usize_or_invalid, AppConfig, AuthPromptHandler, AuthType,
    ConnectionProfile, HostKeyPrompt, KnownHostEntry, KnownHostsManager, KnownHostsStatus,
    PrivateKeyAlgorithm, RemoteFile, SecretPassword, SftpClient, SshSession, TransferDirection,
    TransferManager, TransferOverwritePolicy, TransferStatus, TransferTask,
};
#[cfg(test)]
use dockbridge_core::{MAX_TRANSFER_CHUNK_SIZE_BYTES, MIN_TRANSFER_CHUNK_SIZE_BYTES};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;
use zeroize::{Zeroize, ZeroizeOnDrop};

uniffi::include_scaffolding!("dockbridge_uniffi");

/// Credential received across the FFI boundary; zeroized on drop.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct SecretCredential(String);

impl SecretCredential {
    /// Returns the secret in a `Zeroizing` wrapper so the moved-out String is
    /// wiped when the caller drops it. `std::mem::take` alone would leave the
    /// plaintext in the extracted String untouched by the type's
    /// `ZeroizeOnDrop` (issue #1144).
    fn into_inner(mut self) -> zeroize::Zeroizing<String> {
        zeroize::Zeroizing::new(std::mem::take(&mut self.0))
    }
}

impl std::fmt::Debug for SecretCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

uniffi::custom_type!(SecretCredential, String, {
    lower: |v| v.0.clone(),
    try_lift: |v| Ok(SecretCredential(v)),
});

static RUNTIME: OnceLock<Result<tokio::runtime::Runtime, DockBridgeError>> = OnceLock::new();

fn runtime() -> Result<&'static tokio::runtime::Runtime, DockBridgeError> {
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|err| DockBridgeError::Other {
                    message: format!("failed to create Tokio runtime: {err}"),
                })
        })
        .as_ref()
        .map_err(Clone::clone)
}

fn block_on<F: std::future::Future>(future: F) -> Result<F::Output, DockBridgeError> {
    Ok(runtime()?.block_on(future))
}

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

/// Callback invoked when a host key is not yet trusted.
#[uniffi::export(callback_interface)]
pub trait HostKeyHandler: Send + Sync {
    fn prompt_unknown_host(&self, challenge: HostKeyChallenge) -> bool;
}

/// Callback invoked when an active SSH/SFTP session is lost.
///
/// Implementations must not call blocking `DockBridgeClient` methods from this
/// callback: async export paths may invoke it on a Tokio runtime thread.
/// Dispatch UI updates or follow-up work asynchronously instead.
#[uniffi::export(callback_interface)]
pub trait ConnectionEventHandler: Send + Sync {
    fn on_session_disconnected(&self, session_id: u64, reason: String);
}

/// One challenge prompt from a keyboard-interactive round.
#[derive(uniffi::Record)]
pub struct KbdInteractivePromptRecord {
    pub text: String,
    pub echo: bool,
}

/// Callback invoked when the server requests keyboard-interactive input
/// (PAM/2FA challenges). Returns one answer per prompt; `None` cancels.
#[uniffi::export(callback_interface)]
pub trait KeyboardInteractivePromptHandler: Send + Sync {
    fn prompt(
        &self,
        name: String,
        instructions: String,
        prompts: Vec<KbdInteractivePromptRecord>,
    ) -> Vec<Option<String>>;
}

struct UniffiAuthPrompt {
    handler: Arc<dyn KeyboardInteractivePromptHandler>,
}

impl AuthPromptHandler for UniffiAuthPrompt {
    fn prompt(
        &self,
        name: &str,
        instructions: &str,
        prompts: &[dockbridge_core::KbdInteractivePrompt],
    ) -> Vec<Option<String>> {
        self.handler.prompt(
            name.to_string(),
            instructions.to_string(),
            prompts
                .iter()
                .map(|prompt| KbdInteractivePromptRecord {
                    text: prompt.text.clone(),
                    echo: prompt.echo,
                })
                .collect(),
        )
    }
}

struct UniffiHostKeyPrompt {
    handler: Arc<dyn HostKeyHandler>,
}

impl HostKeyPrompt for UniffiHostKeyPrompt {
    fn prompt_unknown_host(&self, host: &str, port: u16, fingerprint_sha256: &str) -> bool {
        self.handler.prompt_unknown_host(HostKeyChallenge {
            host: host.to_string(),
            port,
            fingerprint_sha256: fingerprint_sha256.to_string(),
            expected_fingerprint_sha256: None,
        })
    }

    fn prompt_mismatch_host(
        &self,
        host: &str,
        port: u16,
        expected_fingerprint_sha256: &str,
        actual_fingerprint_sha256: &str,
    ) -> bool {
        self.handler.prompt_unknown_host(HostKeyChallenge {
            host: host.to_string(),
            port,
            fingerprint_sha256: actual_fingerprint_sha256.to_string(),
            expected_fingerprint_sha256: Some(expected_fingerprint_sha256.to_string()),
        })
    }
}

/// Main DockBridge client exposed to Swift.
///
/// Callers must not invoke its methods on the main thread: several methods
/// park the calling thread on `block_on` (connect, host-key prompts) and a
/// parked main thread deadlocks the synchronous prompt callbacks
/// (issue #286). Transfer methods return immediately after enqueuing on the
/// shared Tokio runtime, so their progress is observed via
/// `get_transfer_queue` polling.
///
/// Methods exported with `async_runtime = "tokio"` (currently
/// `list_directory`) are the exception: they do not park the calling thread
/// and should be awaited directly rather than wrapped in a detached task.
#[derive(uniffi::Object)]
pub struct DockBridgeClient {
    config: AppConfig,
    known_hosts: Arc<AsyncMutex<KnownHostsManager>>,
    host_key_handler: Arc<dyn HostKeyHandler>,
    auth_prompt_handler: Arc<dyn KeyboardInteractivePromptHandler>,
    connection_event_handler: Arc<dyn ConnectionEventHandler>,
    sessions: Arc<AsyncMutex<HashMap<u64, Arc<SshSession>>>>,
    monitors: Arc<AsyncMutex<HashMap<u64, JoinHandle<()>>>>,
    next_session_id: AtomicU64,
    transfer_manager: Arc<TransferManager>,
}

#[uniffi::export]
impl DockBridgeClient {
    #[uniffi::constructor]
    fn new(
        app_config: AppConfigRecord,
        host_key_handler: Box<dyn HostKeyHandler>,
        auth_prompt_handler: Box<dyn KeyboardInteractivePromptHandler>,
        connection_event_handler: Box<dyn ConnectionEventHandler>,
    ) -> Result<Arc<Self>, DockBridgeError> {
        let known_hosts_path = expand_tilde(PathBuf::from(app_config.known_hosts_path).as_path())
            .map_err(map_error)?;
        ensure_known_hosts_parent(&known_hosts_path).map_err(map_error)?;
        let openssh_known_hosts_path =
            expand_tilde(PathBuf::from(app_config.openssh_known_hosts_path).as_path())
                .map_err(map_error)?;
        let config = AppConfig {
            connection_timeout_secs: app_config.connection_timeout_secs,
            session_health_check_interval_secs: app_config.session_health_check_interval_secs,
            transfer_retry_count: app_config.transfer_retry_count,
            transfer_chunk_size_bytes: u64_to_usize_or_invalid(
                "transfer_chunk_size_bytes",
                app_config.transfer_chunk_size_bytes,
            )
            .map_err(map_error)?,
            known_hosts_path,
            openssh_known_hosts_path,
            merge_openssh_known_hosts_on_connect: app_config.merge_openssh_known_hosts_on_connect,
            known_hosts_strict_mode: app_config.known_hosts_strict_mode,
            fail_connect_on_openssh_merge_error: app_config.fail_connect_on_openssh_merge_error,
            directory_walk_max_files: app_config.directory_walk_max_files,
            directory_walk_max_depth: app_config.directory_walk_max_depth,
            directory_walk_max_total_bytes: app_config.directory_walk_max_total_bytes,
            transfer_download_pipeline_depth: u64_to_usize_or_invalid(
                "transfer_download_pipeline_depth",
                app_config.transfer_download_pipeline_depth,
            )
            .map_err(map_error)?,
            transfer_upload_pipeline_depth: u64_to_usize_or_invalid(
                "transfer_upload_pipeline_depth",
                app_config.transfer_upload_pipeline_depth,
            )
            .map_err(map_error)?,
            ssh_inactivity_timeout_secs: app_config.ssh_inactivity_timeout_secs,
            ssh_keepalive_interval_secs: app_config.ssh_keepalive_interval_secs,
        }
        .validate()
        .map_err(map_error)?;
        // Keep the app operable when the trust store is corrupt or its
        // permissions drift. The failure reason remains available through
        // `known_hosts_status` until repair or reset succeeds.
        let known_hosts_manager = KnownHostsManager::load_or_empty(config.known_hosts_path());

        Ok(Arc::new(Self {
            transfer_manager: Arc::new(TransferManager::new(&config)),
            config,
            known_hosts: Arc::new(AsyncMutex::new(known_hosts_manager)),
            host_key_handler: Arc::from(host_key_handler),
            auth_prompt_handler: Arc::from(auth_prompt_handler),
            connection_event_handler: Arc::from(connection_event_handler),
            sessions: Arc::new(AsyncMutex::new(HashMap::new())),
            monitors: Arc::new(AsyncMutex::new(HashMap::new())),
            next_session_id: AtomicU64::new(1),
        }))
    }

    fn connect(&self, profile: ConnectionProfileRecord) -> Result<u64, DockBridgeError> {
        let core_profile = to_core_profile(profile);
        let config = self.config.clone();
        let known_hosts = Arc::clone(&self.known_hosts);
        let prompt: Arc<dyn HostKeyPrompt> = Arc::new(UniffiHostKeyPrompt {
            handler: Arc::clone(&self.host_key_handler),
        });
        let auth_prompt: Arc<dyn AuthPromptHandler> = Arc::new(UniffiAuthPrompt {
            handler: Arc::clone(&self.auth_prompt_handler),
        });

        let session = block_on(SshSession::connect(
            core_profile,
            &config,
            known_hosts,
            prompt,
            Some(auth_prompt),
        ))?
        .map_err(map_app_error)?;

        let session_id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        block_on(async {
            self.sessions
                .lock()
                .await
                .insert(session_id, Arc::new(session));
        })?;
        self.spawn_health_monitor(session_id)?;
        Ok(session_id)
    }

    fn disconnect(&self, session_id: u64) -> Result<(), DockBridgeError> {
        self.remove_session(session_id, false, String::new())
    }

    fn known_hosts_status(&self) -> KnownHostsStatusRecord {
        let known_hosts = self.known_hosts.blocking_lock();
        match known_hosts.status() {
            KnownHostsStatus::Available => KnownHostsStatusRecord::Available,
            KnownHostsStatus::Unavailable { reason } => {
                KnownHostsStatusRecord::Unavailable { reason }
            }
        }
    }

    fn known_hosts_entries(&self) -> Vec<KnownHostEntryRecord> {
        let entries = { self.known_hosts.blocking_lock().entries() };
        entries
            .into_iter()
            .map(to_known_host_entry_record)
            .collect()
    }

    fn known_hosts_remove(&self, host: String, port: u16) -> Result<bool, DockBridgeError> {
        let mut known_hosts = self.known_hosts.blocking_lock();
        known_hosts.remove(&host, port).map_err(map_error)
    }

    fn known_hosts_reset(&self, backup: bool) -> Result<(), DockBridgeError> {
        let mut known_hosts = self.known_hosts.blocking_lock();
        known_hosts.reset(backup).map_err(map_error)
    }

    fn known_hosts_repair_permissions(&self) -> Result<(), DockBridgeError> {
        let mut known_hosts = self.known_hosts.blocking_lock();
        known_hosts.repair_permissions().map_err(map_error)
    }

    fn get_initial_directory(&self, session_id: u64) -> Result<String, DockBridgeError> {
        let sessions = Arc::clone(&self.sessions);
        self.handle_session_result(
            session_id,
            block_on(async move {
                let session = {
                    let sessions = sessions.lock().await;
                    sessions.get(&session_id).cloned().ok_or_else(|| {
                        map_error_string(format!("session {session_id} not found"))
                    })?
                };
                SftpClient::new(session.as_ref())
                    .initial_directory()
                    .await
                    .map_err(map_error)
            })?,
        )
    }

    #[uniffi::method(async_runtime = "tokio")]
    async fn list_directory(
        &self,
        session_id: u64,
        path: String,
    ) -> Result<Vec<RemoteFileRecord>, DockBridgeError> {
        let sessions = Arc::clone(&self.sessions);
        let files = self
            .handle_session_result_async(
                session_id,
                async move {
                    let session = {
                        let sessions = sessions.lock().await;
                        sessions.get(&session_id).cloned().ok_or_else(|| {
                            map_error_string(format!("session {session_id} not found"))
                        })?
                    };
                    SftpClient::new(session.as_ref())
                        .list_directory(&path)
                        .await
                        .map_err(map_error)
                }
                .await,
            )
            .await?;
        Ok(files.into_iter().map(to_remote_file_record).collect())
    }

    /// Returns metadata for a single remote path.
    ///
    /// When `follow_symlinks` is `false`, symlinks are reported as symlinks
    /// with their target resolved via READLINK. When `true`, the target's
    /// metadata is returned instead.
    fn stat(
        &self,
        session_id: u64,
        path: String,
        follow_symlinks: bool,
    ) -> Result<RemoteFileRecord, DockBridgeError> {
        let sessions = Arc::clone(&self.sessions);
        let file = self.handle_session_result(
            session_id,
            block_on(async move {
                let session = {
                    let sessions = sessions.lock().await;
                    sessions.get(&session_id).cloned().ok_or_else(|| {
                        map_error_string(format!("session {session_id} not found"))
                    })?
                };
                SftpClient::new(session.as_ref())
                    .stat(&path, follow_symlinks)
                    .await
                    .map_err(map_error)
            })?,
        )?;
        Ok(to_remote_file_record(file))
    }

    /// Resolves the target of a remote symlink (SFTP READLINK).
    fn read_link(&self, session_id: u64, path: String) -> Result<String, DockBridgeError> {
        let sessions = Arc::clone(&self.sessions);
        let target = self.handle_session_result(
            session_id,
            block_on(async move {
                let session = {
                    let sessions = sessions.lock().await;
                    sessions.get(&session_id).cloned().ok_or_else(|| {
                        map_error_string(format!("session {session_id} not found"))
                    })?
                };
                SftpClient::new(session.as_ref())
                    .read_link(&path)
                    .await
                    .map_err(map_error)
            })?,
        )?;
        Ok(target)
    }

    /// Sets POSIX permission mode bits on a remote entry.
    fn set_permissions(
        &self,
        session_id: u64,
        path: String,
        mode: u32,
    ) -> Result<(), DockBridgeError> {
        let sessions = Arc::clone(&self.sessions);
        self.handle_session_result(
            session_id,
            block_on(async move {
                let session = {
                    let sessions = sessions.lock().await;
                    sessions.get(&session_id).cloned().ok_or_else(|| {
                        map_error_string(format!("session {session_id} not found"))
                    })?
                };
                SftpClient::new(session.as_ref())
                    .set_permissions(&path, mode)
                    .await
                    .map_err(map_error)
            })?,
        )?;
        Ok(())
    }

    fn upload(
        &self,
        session_id: u64,
        local_path: String,
        remote_path: String,
        overwrite_policy: TransferOverwritePolicyRecord,
    ) -> Result<(), DockBridgeError> {
        self.upload_entry(session_id, local_path, remote_path, overwrite_policy)
    }

    fn download(
        &self,
        session_id: u64,
        remote_path: String,
        local_path: String,
        overwrite_policy: TransferOverwritePolicyRecord,
    ) -> Result<(), DockBridgeError> {
        self.download_entry(session_id, remote_path, local_path, overwrite_policy)
    }

    fn upload_entry(
        &self,
        session_id: u64,
        local_path: String,
        remote_directory: String,
        overwrite_policy: TransferOverwritePolicyRecord,
    ) -> Result<(), DockBridgeError> {
        let sessions = Arc::clone(&self.sessions);
        let session = block_on(async move {
            let sessions = sessions.lock().await;
            sessions
                .get(&session_id)
                .cloned()
                .ok_or_else(|| map_error_string(format!("session {session_id} not found")))
        })??;
        let transfer_manager = Arc::clone(&self.transfer_manager);
        let overwrite_policy: TransferOverwritePolicy = overwrite_policy.into();
        let upload_manager = Arc::clone(&transfer_manager);
        let upload_session = Arc::clone(&session);
        let upload_local = local_path.clone();
        let upload_remote = remote_directory.clone();
        let upload_policy = overwrite_policy;
        // Register the entry synchronously so path/walk errors reach Swift. The
        // transfer itself remains on the shared runtime because it may run for
        // a long time (issue #286); queue progress is observed by polling.
        let prepared = block_on(upload_manager.prepare_upload_entry_for_session_with_policy(
            upload_session.as_ref(),
            session_id,
            &upload_local,
            upload_remote,
            upload_policy,
        ))?
        .map_err(map_error)?;
        let prepared_policy = overwrite_policy;
        runtime()?.spawn(async move {
            let _ = upload_manager
                .execute_upload_tasks(upload_session.as_ref(), prepared.tasks, prepared_policy)
                .await;
        });
        Ok(())
    }

    fn download_entry(
        &self,
        session_id: u64,
        remote_path: String,
        local_directory: String,
        overwrite_policy: TransferOverwritePolicyRecord,
    ) -> Result<(), DockBridgeError> {
        let sessions = Arc::clone(&self.sessions);
        let session = block_on(async move {
            let sessions = sessions.lock().await;
            sessions
                .get(&session_id)
                .cloned()
                .ok_or_else(|| map_error_string(format!("session {session_id} not found")))
        })??;
        let transfer_manager = Arc::clone(&self.transfer_manager);
        let overwrite_policy: TransferOverwritePolicy = overwrite_policy.into();
        let download_manager = Arc::clone(&transfer_manager);
        let download_session = Arc::clone(&session);
        let download_remote = remote_path.clone();
        let download_local = local_directory.clone();
        let download_policy = overwrite_policy;
        // See `upload_entry`: observe registration errors synchronously and
        // run the potentially long transfer on the shared runtime.
        let prepared = block_on(
            download_manager.prepare_download_entry_for_session_with_policy(
                download_session.as_ref(),
                session_id,
                download_remote,
                &download_local,
                download_policy,
            ),
        )?
        .map_err(map_error)?;
        let prepared_policy = overwrite_policy;
        runtime()?.spawn(async move {
            let _ = download_manager
                .execute_download_tasks(download_session.as_ref(), prepared.tasks, prepared_policy)
                .await;
        });
        Ok(())
    }

    fn delete(&self, session_id: u64, remote_path: String) -> Result<(), DockBridgeError> {
        let sessions = Arc::clone(&self.sessions);
        self.handle_session_result(
            session_id,
            block_on(async move {
                let session = {
                    let sessions = sessions.lock().await;
                    sessions.get(&session_id).cloned().ok_or_else(|| {
                        map_error_string(format!("session {session_id} not found"))
                    })?
                };
                SftpClient::new(session.as_ref())
                    .delete(&remote_path)
                    .await
                    .map_err(map_error)
            })?,
        )?;
        Ok(())
    }

    /// Deletes a remote entry, optionally recursing into directories.
    ///
    /// Returns the number of entries removed. Distinguishes between files,
    /// symlinks (removed as links) and directories (recursively removed when
    /// `recursive` is true, otherwise rejected when not empty).
    fn delete_entry(
        &self,
        session_id: u64,
        remote_path: String,
        recursive: bool,
    ) -> Result<u64, DockBridgeError> {
        let sessions = Arc::clone(&self.sessions);
        let count = self.handle_session_result(
            session_id,
            block_on(async move {
                let session = {
                    let sessions = sessions.lock().await;
                    sessions.get(&session_id).cloned().ok_or_else(|| {
                        map_error_string(format!("session {session_id} not found"))
                    })?
                };
                SftpClient::new(session.as_ref())
                    .delete_entry(&remote_path, recursive)
                    .await
                    .map_err(map_error)
            })?,
        )?;
        Ok(count as u64)
    }

    fn rename(&self, session_id: u64, from: String, to: String) -> Result<(), DockBridgeError> {
        let sessions = Arc::clone(&self.sessions);
        self.handle_session_result(
            session_id,
            block_on(async move {
                let session = {
                    let sessions = sessions.lock().await;
                    sessions.get(&session_id).cloned().ok_or_else(|| {
                        map_error_string(format!("session {session_id} not found"))
                    })?
                };
                SftpClient::new(session.as_ref())
                    .rename(&from, &to)
                    .await
                    .map_err(map_error)
            })?,
        )?;
        Ok(())
    }

    /// Renames without replacing an existing destination, so a concurrent
    /// writer cannot be silently overwritten between a pre-check and the
    /// rename (issue #1155).
    fn rename_no_overwrite(
        &self,
        session_id: u64,
        from: String,
        to: String,
    ) -> Result<(), DockBridgeError> {
        let sessions = Arc::clone(&self.sessions);
        self.handle_session_result(
            session_id,
            block_on(async move {
                let session = {
                    let sessions = sessions.lock().await;
                    sessions.get(&session_id).cloned().ok_or_else(|| {
                        map_error_string(format!("session {session_id} not found"))
                    })?
                };
                SftpClient::new(session.as_ref())
                    .rename_no_overwrite(&from, &to)
                    .await
                    .map_err(map_error)
            })?,
        )?;
        Ok(())
    }

    fn create_directory(
        &self,
        session_id: u64,
        remote_path: String,
    ) -> Result<(), DockBridgeError> {
        let sessions = Arc::clone(&self.sessions);
        self.handle_session_result(
            session_id,
            block_on(async move {
                let session = {
                    let sessions = sessions.lock().await;
                    sessions.get(&session_id).cloned().ok_or_else(|| {
                        map_error_string(format!("session {session_id} not found"))
                    })?
                };
                SftpClient::new(session.as_ref())
                    .create_directory(&remote_path)
                    .await
                    .map_err(map_error)
            })?,
        )?;
        Ok(())
    }

    fn get_transfer_queue(&self) -> Vec<TransferTaskRecord> {
        self.transfer_manager
            .get_transfer_queue()
            .into_iter()
            .map(to_transfer_task_record)
            .collect()
    }

    fn cancel_transfer(&self, task_id: u64) -> Result<(), DockBridgeError> {
        self.transfer_manager
            .cancel_transfer(task_id)
            .map_err(map_error)
    }

    fn clear_completed_transfers(&self) {
        self.transfer_manager.clear_completed_transfers();
    }

    fn clear_all_transfers(&self) -> Result<(), DockBridgeError> {
        self.transfer_manager
            .clear_all_transfers()
            .map_err(map_error)
    }

    fn retry_transfer(&self, session_id: u64, task_id: u64) -> Result<(), DockBridgeError> {
        // A failed task belongs to the session that enqueued it.
        // Refuse to retry it against a different session so bytes never go
        // to the wrong host (issue #568).
        let original_session_id = self
            .transfer_manager
            .task_session_id(task_id)
            .ok_or_else(|| map_error_string(format!("task {task_id} not found")))?;
        if original_session_id != session_id {
            return Err(map_error_string(format!(
                "task {task_id} belongs to session {original_session_id}, not {session_id}"
            )));
        }
        let sessions = Arc::clone(&self.sessions);
        let session = block_on(async move {
            let sessions = sessions.lock().await;
            sessions
                .get(&session_id)
                .cloned()
                .ok_or_else(|| map_error_string(format!("session {session_id} not found")))
        })??;
        let transfer_manager = Arc::clone(&self.transfer_manager);
        // See `upload_entry`: run the retried transfer on the shared runtime
        // and return immediately so the caller's cooperative thread is not
        // occupied for the whole transfer (issue #286). Failures surface as
        // `TransferStatus::Failed` in the queue.
        let retry_manager = Arc::clone(&transfer_manager);
        let retry_session = Arc::clone(&session);
        runtime()?.spawn(async move {
            if let Err(err) = retry_manager
                .retry_transfer(retry_session.as_ref(), task_id)
                .await
            {
                eprintln!(
                    "dockbridge: background retry failed for session {session_id} task {task_id}: {err}"
                );
            }
        });
        Ok(())
    }
}

impl DockBridgeClient {
    async fn remove_session_inner(&self, session_id: u64) -> bool {
        if let Some(handle) = self.monitors.lock().await.remove(&session_id) {
            handle.abort();
        }
        self.sessions.lock().await.remove(&session_id).is_some()
    }

    async fn remove_session_state_async(&self, session_id: u64) -> bool {
        self.transfer_manager.cancel_session_transfers(session_id);
        self.remove_session_inner(session_id).await
    }

    fn notify_session_removed(&self, session_id: u64, removed: bool, notify: bool, reason: String) {
        // Removing the session claims the disconnect event, even if aborting
        // a monitor that is already running its cleanup is too late.
        if removed && notify {
            self.connection_event_handler
                .on_session_disconnected(session_id, reason);
        }
    }

    fn remove_session(
        &self,
        session_id: u64,
        notify: bool,
        reason: String,
    ) -> Result<(), DockBridgeError> {
        let removed = block_on(self.remove_session_state_async(session_id))?;
        self.notify_session_removed(session_id, removed, notify, reason);
        Ok(())
    }

    async fn remove_session_async(&self, session_id: u64, notify: bool, reason: String) {
        let removed = self.remove_session_state_async(session_id).await;
        self.notify_session_removed(session_id, removed, notify, reason);
    }

    fn connection_lost_message(result: &DockBridgeError) -> Option<&str> {
        match result {
            DockBridgeError::Other { message } | DockBridgeError::ConnectionLost { message }
                if is_connection_lost_message(message) =>
            {
                Some(message)
            }
            _ => None,
        }
    }

    fn handle_session_result<T>(
        &self,
        session_id: u64,
        result: Result<T, DockBridgeError>,
    ) -> Result<T, DockBridgeError> {
        if let Err(error) = &result {
            if let Some(message) = Self::connection_lost_message(error) {
                if let Err(error) = self.remove_session(session_id, true, message.to_string()) {
                    eprintln!("failed to remove disconnected session {session_id}: {error}");
                }
            }
        }
        result
    }

    async fn handle_session_result_async<T>(
        &self,
        session_id: u64,
        result: Result<T, DockBridgeError>,
    ) -> Result<T, DockBridgeError> {
        if let Err(error) = &result {
            if let Some(message) = Self::connection_lost_message(error) {
                self.remove_session_async(session_id, true, message.to_string())
                    .await;
            }
        }
        result
    }

    fn spawn_health_monitor(&self, session_id: u64) -> Result<(), DockBridgeError> {
        let _ = block_on(self.spawn_health_monitor_inner(session_id))?;
        Ok(())
    }

    async fn spawn_health_monitor_inner(&self, session_id: u64) -> Result<(), DockBridgeError> {
        let interval_secs = self.config.session_health_check_interval_secs.max(1);
        let sessions = Arc::clone(&self.sessions);
        let monitors = Arc::clone(&self.monitors);
        let monitors_in_task = Arc::clone(&monitors);
        let transfer_manager = Arc::clone(&self.transfer_manager);
        let connection_event_handler = Arc::clone(&self.connection_event_handler);

        let monitor_task = runtime()?.spawn(async move {
            let interval = Duration::from_secs(interval_secs);

            loop {
                tokio::time::sleep(interval).await;

                let session = {
                    let sessions = sessions.lock().await;
                    sessions.get(&session_id).cloned()
                };
                let Some(session) = session else {
                    return;
                };

                let check_result = SftpClient::new(session.as_ref()).check_alive().await;

                if let Err(error) = check_result {
                    let message = error.to_string();
                    if is_connection_lost_message(&message) {
                        finish_disconnected_monitor(
                            session_id,
                            message,
                            &sessions,
                            &monitors_in_task,
                            &transfer_manager,
                            connection_event_handler.as_ref(),
                        )
                        .await;
                        break;
                    }
                }
            }
        });

        monitors.lock().await.insert(session_id, monitor_task);
        Ok(())
    }
}

async fn finish_disconnected_monitor(
    session_id: u64,
    reason: String,
    sessions: &AsyncMutex<HashMap<u64, Arc<SshSession>>>,
    monitors: &AsyncMutex<HashMap<u64, JoinHandle<()>>>,
    transfer_manager: &TransferManager,
    connection_event_handler: &dyn ConnectionEventHandler,
) {
    transfer_manager.cancel_session_transfers(session_id);
    monitors.lock().await.remove(&session_id);
    let removed = sessions.lock().await.remove(&session_id).is_some();
    // No await between claiming the event and notifying: another removal
    // must neither duplicate the event nor abort its owner before delivery.
    if removed {
        connection_event_handler.on_session_disconnected(session_id, reason);
    }
}

fn to_core_profile(profile: ConnectionProfileRecord) -> ConnectionProfile {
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

fn to_known_host_entry_record(entry: KnownHostEntry) -> KnownHostEntryRecord {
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

fn to_remote_file_record(file: RemoteFile) -> RemoteFileRecord {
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

fn to_transfer_task_record(task: TransferTask) -> TransferTaskRecord {
    TransferTaskRecord {
        id: task.id,
        session_id: task.session_id,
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

fn map_error(error: impl std::fmt::Display) -> DockBridgeError {
    // Fallback for errors reachable only through their Display string.
    // Callers with a strongly typed error should use `map_app_error` so
    // known categories keep their variants instead of a flat message.
    DockBridgeError::Other {
        message: error.to_string(),
    }
}

fn map_app_error(error: dockbridge_core::AppError) -> DockBridgeError {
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

fn map_error_string(message: impl Into<String>) -> DockBridgeError {
    DockBridgeError::Other {
        message: message.into(),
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
    .map_err(map_error)?;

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
    use dockbridge_core::sftp::test_server::TestSftpServer;

    #[test]
    fn secret_credential_into_inner_preserves_value() {
        let inner = SecretCredential("ffi-secret".to_string()).into_inner();
        assert_eq!(inner.as_str(), "ffi-secret");
    }

    #[derive(Default)]
    struct RecordingDisconnectHandler {
        events: std::sync::Mutex<Vec<(u64, String)>>,
    }

    impl ConnectionEventHandler for RecordingDisconnectHandler {
        fn on_session_disconnected(&self, session_id: u64, reason: String) {
            self.events.lock().unwrap().push((session_id, reason));
        }
    }

    struct NoopHostKeyHandler;

    impl HostKeyHandler for NoopHostKeyHandler {
        fn prompt_unknown_host(&self, _: HostKeyChallenge) -> bool {
            false
        }
    }

    struct NoopAuthPromptHandler;

    impl KeyboardInteractivePromptHandler for NoopAuthPromptHandler {
        fn prompt(
            &self,
            _: String,
            _: String,
            _: Vec<KbdInteractivePromptRecord>,
        ) -> Vec<Option<String>> {
            Vec::new()
        }
    }

    fn client_with_session(
        session: SshSession,
        handler: Arc<dyn ConnectionEventHandler>,
    ) -> Arc<DockBridgeClient> {
        Arc::new(DockBridgeClient {
            config: AppConfig {
                session_health_check_interval_secs: 1,
                ..AppConfig::default()
            },
            known_hosts: Arc::new(AsyncMutex::new(KnownHostsManager::load_or_empty(
                std::path::PathBuf::from("/tmp/nonexistent"),
            ))),
            host_key_handler: Arc::new(NoopHostKeyHandler),
            auth_prompt_handler: Arc::new(NoopAuthPromptHandler),
            connection_event_handler: handler,
            sessions: Arc::new(AsyncMutex::new(HashMap::from([(1u64, Arc::new(session))]))),
            monitors: Arc::new(AsyncMutex::new(HashMap::new())),
            next_session_id: AtomicU64::new(2),
            transfer_manager: Arc::new(TransferManager::new(&AppConfig {
                session_health_check_interval_secs: 1,
                ..AppConfig::default()
            })),
        })
    }

    #[tokio::test]
    async fn list_directory_async_returns_remote_files() {
        let server = TestSftpServer::start().await;
        server.write_remote_file("/list/item.txt", b"payload").await;
        let handler = Arc::new(RecordingDisconnectHandler::default());
        let client = client_with_session(server.connect_session().await, handler);

        let files = client
            .list_directory(1, "/list".to_string())
            .await
            .expect("async list_directory should return remote entries");

        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "item.txt");
        assert_eq!(files[0].path, "/list/item.txt");
        assert!(!files[0].is_directory);
    }

    #[tokio::test]
    async fn list_directory_connection_lost_removes_session_and_notifies_once() {
        let server = TestSftpServer::start().await;
        server
            .failures
            .fail_opendir_connection_lost
            .store(true, Ordering::SeqCst);
        let handler = Arc::new(RecordingDisconnectHandler::default());
        let client = client_with_session(server.connect_session().await, handler.clone());

        let err = match client.list_directory(1, "/list".to_string()).await {
            Ok(_) => panic!("connection-lost OPENDIR must fail the listing"),
            Err(err) => err,
        };

        assert!(
            err.to_string().contains("connection lost")
                || err.to_string().contains("Connection lost"),
            "unexpected error: {err}"
        );
        assert!(!client.sessions.lock().await.contains_key(&1));
        let events = handler.events.lock().unwrap().clone();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, 1);
        assert!(events[0].1.to_lowercase().contains("connection lost"));
    }

    #[tokio::test]
    async fn list_directory_unknown_session_errors_without_cleanup() {
        let server = TestSftpServer::start().await;
        let handler = Arc::new(RecordingDisconnectHandler::default());
        let client = client_with_session(server.connect_session().await, handler.clone());

        let err = match client.list_directory(999, "/".to_string()).await {
            Ok(_) => panic!("an unknown session id must fail the listing"),
            Err(err) => err,
        };

        assert!(err.to_string().contains("session 999 not found"));
        assert!(client.sessions.lock().await.contains_key(&1));
        assert!(handler.events.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn async_connection_lost_result_removes_session_without_blocking_runtime() {
        let server = TestSftpServer::start().await;
        let handler = Arc::new(RecordingDisconnectHandler::default());
        let client = client_with_session(server.connect_session().await, handler.clone());

        let result = client
            .handle_session_result_async::<()>(
                1,
                Err(DockBridgeError::ConnectionLost {
                    message: "connection lost during operation".to_string(),
                }),
            )
            .await;

        assert!(matches!(
            result,
            Err(DockBridgeError::ConnectionLost { .. })
        ));
        assert!(!client.sessions.lock().await.contains_key(&1));
        assert_eq!(
            *handler.events.lock().unwrap(),
            vec![(1, "connection lost during operation".to_string())]
        );
    }

    #[tokio::test]
    async fn async_other_connection_lost_message_removes_session() {
        let server = TestSftpServer::start().await;
        let handler = Arc::new(RecordingDisconnectHandler::default());
        let client = client_with_session(server.connect_session().await, handler.clone());

        let result = client
            .handle_session_result_async::<()>(
                1,
                Err(DockBridgeError::Other {
                    message: "SFTP error: connection lost".to_string(),
                }),
            )
            .await;

        assert!(matches!(result, Err(DockBridgeError::Other { .. })));
        assert!(!client.sessions.lock().await.contains_key(&1));
        assert_eq!(
            *handler.events.lock().unwrap(),
            vec![(1, "SFTP error: connection lost".to_string())]
        );
    }

    #[tokio::test]
    async fn async_non_connection_error_keeps_session_without_notification() {
        let server = TestSftpServer::start().await;
        let handler = Arc::new(RecordingDisconnectHandler::default());
        let client = client_with_session(server.connect_session().await, handler.clone());

        let result = client
            .handle_session_result_async::<()>(
                1,
                Err(DockBridgeError::Other {
                    message: "permission denied".to_string(),
                }),
            )
            .await;

        assert!(matches!(result, Err(DockBridgeError::Other { .. })));
        assert!(client.sessions.lock().await.contains_key(&1));
        assert!(handler.events.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn health_monitor_removes_session_and_emits_one_disconnect_event() {
        // Given: a monitor watching a session and a server that reports the
        // connection as lost on its next health check.
        let server = TestSftpServer::start().await;
        let handler = Arc::new(RecordingDisconnectHandler::default());
        let client = client_with_session(server.connect_session().await, handler.clone());
        server
            .failures
            .fail_realpath_connection_lost
            .store(true, Ordering::SeqCst);
        client.spawn_health_monitor_inner(1).await.unwrap();

        // When: the monitor observes the connection loss and runs cleanup.
        tokio::time::timeout(Duration::from_secs(2), async {
            while client.sessions.lock().await.contains_key(&1) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();

        // Then: the session is removed, the callback fired exactly once, and
        // the monitor completed rather than being aborted before cleanup.
        tokio::time::timeout(Duration::from_secs(1), async {
            while handler.events.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let events = handler.events.lock().unwrap().clone();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, 1);
        assert!(events[0].1.to_lowercase().contains("connection lost"));

        // An in-flight operation may report the same loss after the monitor
        // has won removal. Neither it nor a repeated failure may notify again.
        tokio::task::spawn_blocking({
            let client = Arc::clone(&client);
            move || {
                for _ in 0..2 {
                    let result = client.handle_session_result::<()>(
                        1,
                        Err(DockBridgeError::ConnectionLost {
                            message: "connection lost during operation".to_string(),
                        }),
                    );
                    assert!(matches!(
                        result,
                        Err(DockBridgeError::ConnectionLost { .. })
                    ));
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(*handler.events.lock().unwrap(), events);
        assert!(!client.sessions.lock().await.contains_key(&1));
        assert!(!client.monitors.lock().await.contains_key(&1));
    }

    #[tokio::test]
    async fn session_removal_suppresses_late_monitor_notifications() {
        // Exercise both error-driven removal and deliberate (silent) disconnect.
        for notify in [true, false] {
            let server = TestSftpServer::start().await;
            let handler = Arc::new(RecordingDisconnectHandler::default());
            let client = client_with_session(server.connect_session().await, handler.clone());
            let monitor = tokio::spawn(std::future::pending::<()>());
            client.monitors.lock().await.insert(1, monitor);

            tokio::task::spawn_blocking({
                let client = Arc::clone(&client);
                move || {
                    if notify {
                        let result = client.handle_session_result::<()>(
                            1,
                            Err(DockBridgeError::ConnectionLost {
                                message: "connection lost during operation".to_string(),
                            }),
                        );
                        assert!(matches!(
                            result,
                            Err(DockBridgeError::ConnectionLost { .. })
                        ));
                    } else {
                        client.disconnect(1).unwrap();
                    }
                }
            })
            .await
            .unwrap();

            // Deterministically run the tail of a health check that already
            // observed failure, as if abort arrived after its last yield.
            finish_disconnected_monitor(
                1,
                "connection lost during health check".to_string(),
                &client.sessions,
                &client.monitors,
                &client.transfer_manager,
                client.connection_event_handler.as_ref(),
            )
            .await;

            let expected = if notify {
                vec![(1, "connection lost during operation".to_string())]
            } else {
                Vec::new()
            };
            assert_eq!(*handler.events.lock().unwrap(), expected);
            assert!(!client.sessions.lock().await.contains_key(&1));
            assert!(!client.monitors.lock().await.contains_key(&1));
        }
    }

    #[tokio::test]
    async fn successful_and_non_connection_results_keep_session_without_notification() {
        let server = TestSftpServer::start().await;
        let handler = Arc::new(RecordingDisconnectHandler::default());
        let client = client_with_session(server.connect_session().await, handler.clone());
        tokio::task::spawn_blocking({
            let client = Arc::clone(&client);
            move || {
                assert_eq!(client.handle_session_result(1, Ok(42)).unwrap(), 42);
                let result = client.handle_session_result::<()>(
                    1,
                    Err(DockBridgeError::Other {
                        message: "permission denied".to_string(),
                    }),
                );
                assert!(matches!(result, Err(DockBridgeError::Other { .. })));
            }
        })
        .await
        .unwrap();
        assert!(client.sessions.lock().await.contains_key(&1));
        assert!(handler.events.lock().unwrap().is_empty());
    }

    fn task(status: TransferStatus) -> TransferTask {
        TransferTask {
            id: 1,
            session_id: 1,
            direction: TransferDirection::Upload,
            local_path: PathBuf::from("/tmp/local.txt"),
            remote_path: "/remote.txt".to_string(),
            status,
            bytes_transferred: 0,
            total_bytes: 100,
        }
    }

    #[test]
    fn transfer_task_record_maps_all_statuses() {
        // Given: every TransferStatus variant
        // When: converted to TransferTaskRecord
        // Then: each maps to the corresponding TransferStatusRecord variant
        let cases = [
            (TransferStatus::Pending, TransferStatusRecord::Pending),
            (TransferStatus::InProgress, TransferStatusRecord::InProgress),
            (TransferStatus::Completed, TransferStatusRecord::Completed),
            (TransferStatus::Cancelled, TransferStatusRecord::Cancelled),
        ];
        for (status, expected) in cases {
            let record = to_transfer_task_record(task(status));
            assert!(
                std::mem::discriminant(&record.status) == std::mem::discriminant(&expected),
                "status mapping mismatch"
            );
        }

        let failed = to_transfer_task_record(task(TransferStatus::Failed {
            message: "boom".to_string(),
        }));
        match failed.status {
            TransferStatusRecord::Failed { message } => assert_eq!(message, "boom"),
            _ => panic!("expected Failed status in record"),
        }
    }

    #[test]
    fn transfer_task_record_maps_direction() {
        // Given: an upload and a download task
        // When: converted to TransferTaskRecord
        // Then: directions round-trip to the correct record variants
        let upload = to_transfer_task_record(task(TransferStatus::Pending));
        assert_eq!(upload.session_id, 1);
        assert!(
            std::mem::discriminant(&upload.direction)
                == std::mem::discriminant(&TransferDirectionRecord::Upload)
        );

        let mut t = task(TransferStatus::Pending);
        t.direction = TransferDirection::Download;
        let download = to_transfer_task_record(t);
        assert!(
            std::mem::discriminant(&download.direction)
                == std::mem::discriminant(&TransferDirectionRecord::Download)
        );
    }

    #[test]
    fn batch_result_record_maps_counts() {
        // Given: a BatchResult with per-file outcomes
        // When: converted to the UniFFI record
        // Then: failed/skipped counts are preserved so Swift can surface them
        let batch = dockbridge_core::BatchResult {
            succeeded: 3,
            failed: 2,
            skipped: 1,
        };
        let record = BatchResultRecord::from(batch);
        assert_eq!(record.succeeded, 3);
        assert_eq!(record.failed, 2);
        assert_eq!(record.skipped, 1);
    }

    fn app_config_record_with_chunk_size(
        chunk_size_bytes: u64,
        known_hosts_path: &std::path::Path,
    ) -> AppConfigRecord {
        let defaults = AppConfig::default();
        AppConfigRecord {
            connection_timeout_secs: defaults.connection_timeout_secs,
            session_health_check_interval_secs: defaults.session_health_check_interval_secs,
            transfer_retry_count: defaults.transfer_retry_count,
            transfer_chunk_size_bytes: chunk_size_bytes,
            transfer_download_pipeline_depth: defaults.transfer_download_pipeline_depth as u64,
            transfer_upload_pipeline_depth: defaults.transfer_upload_pipeline_depth as u64,
            ssh_inactivity_timeout_secs: defaults.ssh_inactivity_timeout_secs,
            ssh_keepalive_interval_secs: defaults.ssh_keepalive_interval_secs,
            known_hosts_path: known_hosts_path.to_string_lossy().into_owned(),
            openssh_known_hosts_path: defaults
                .openssh_known_hosts_path
                .to_string_lossy()
                .into_owned(),
            merge_openssh_known_hosts_on_connect: false,
            known_hosts_strict_mode: defaults.known_hosts_strict_mode,
            fail_connect_on_openssh_merge_error: defaults.fail_connect_on_openssh_merge_error,
            directory_walk_max_files: defaults.directory_walk_max_files,
            directory_walk_max_depth: defaults.directory_walk_max_depth,
            directory_walk_max_total_bytes: defaults.directory_walk_max_total_bytes,
        }
    }

    #[test]
    fn dockbridge_client_new_clamps_chunk_size_below_minimum() {
        // Given: an AppConfigRecord whose chunk size is below the 4 KiB minimum
        let kh_path = std::env::temp_dir().join(format!(
            "dockbridge-uniffi-clamp-{}.json",
            std::process::id()
        ));
        let record = app_config_record_with_chunk_size(1, &kh_path);

        // When: constructing DockBridgeClient through the UniFFI boundary
        let client = DockBridgeClient::new(
            record,
            Box::new(NoopHostKeyHandler),
            Box::new(NoopAuthPromptHandler),
            Box::new(RecordingDisconnectHandler::default()),
        )
        .expect("below-minimum chunk size should be clamped");

        // Then: the resulting client stores the clamped minimum chunk size
        assert_eq!(
            client.config.transfer_chunk_size_bytes,
            MIN_TRANSFER_CHUNK_SIZE_BYTES
        );
    }

    #[test]
    fn dockbridge_client_new_accepts_minimum_and_maximum_chunk_sizes() {
        // Given: AppConfigRecords at the exact minimum and maximum chunk boundaries
        let kh_path = std::env::temp_dir().join(format!(
            "dockbridge-uniffi-bounds-{}.json",
            std::process::id()
        ));
        for boundary in [
            MIN_TRANSFER_CHUNK_SIZE_BYTES as u64,
            MAX_TRANSFER_CHUNK_SIZE_BYTES as u64,
        ] {
            let client = DockBridgeClient::new(
                app_config_record_with_chunk_size(boundary, &kh_path),
                Box::new(NoopHostKeyHandler),
                Box::new(NoopAuthPromptHandler),
                Box::new(RecordingDisconnectHandler::default()),
            )
            .expect("boundary chunk size should be accepted");
            assert_eq!(client.config.transfer_chunk_size_bytes as u64, boundary);
        }
    }

    #[test]
    fn dockbridge_client_new_rejects_chunk_size_above_maximum() {
        // Given: an AppConfigRecord whose chunk size exceeds the 8 MiB maximum
        let kh_path = std::env::temp_dir().join(format!(
            "dockbridge-uniffi-overmax-{}.json",
            std::process::id()
        ));
        let record =
            app_config_record_with_chunk_size((MAX_TRANSFER_CHUNK_SIZE_BYTES + 1) as u64, &kh_path);

        // When: constructing DockBridgeClient through the UniFFI boundary
        let err = match DockBridgeClient::new(
            record,
            Box::new(NoopHostKeyHandler),
            Box::new(NoopAuthPromptHandler),
            Box::new(RecordingDisconnectHandler::default()),
        ) {
            Ok(_) => panic!("above-maximum chunk size must be rejected"),
            Err(err) => err,
        };

        // Then: the UniFFI boundary rejects the oversized chunk size with a clear error
        assert!(
            matches!(
                err,
                DockBridgeError::Other { ref message }
                    if message.contains("transfer_chunk_size_bytes")
                        && message.contains(&(MAX_TRANSFER_CHUNK_SIZE_BYTES + 1).to_string())
            ),
            "expected transfer_chunk_size_bytes rejection error, got: {err:?}"
        );
    }

    #[test]
    fn map_error_wraps_display_message() {
        // Given: a displayable error
        // When: mapped via map_error
        // Then: a Generic DockBridgeError is produced with its message
        struct TestError;
        impl std::fmt::Display for TestError {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "test display error")
            }
        }

        let err = map_error(TestError);
        match err {
            DockBridgeError::Other { message } => assert_eq!(message, "test display error"),
            _ => panic!("unexpected dockbridge error variant"),
        }
    }

    #[test]
    fn map_app_error_classifies_known_categories() {
        let auth = map_app_error(dockbridge_core::AppError::Auth(
            dockbridge_core::AuthError::Failed {
                username: "alice".to_string(),
            },
        ));
        match auth {
            DockBridgeError::AuthFailed { username } => assert_eq!(username, "alice"),
            other => panic!("expected AuthFailed, got {other:?}"),
        }

        let cancelled = map_app_error(dockbridge_core::AppError::Sftp(
            dockbridge_core::SftpError::Cancelled,
        ));
        assert!(matches!(cancelled, DockBridgeError::Cancelled));

        let mismatch = map_app_error(dockbridge_core::AppError::Security(
            dockbridge_core::SecurityError::HostKeyMismatch {
                host: "h".to_string(),
                port: 22,
                expected: "a".to_string(),
                actual: "b".to_string(),
            },
        ));
        match mismatch {
            DockBridgeError::HostKeyMismatch { host, port } => {
                assert_eq!(host, "h");
                assert_eq!(port, 22);
            }
            other => panic!("expected HostKeyMismatch, got {other:?}"),
        }

        let rejected = map_app_error(dockbridge_core::AppError::Connection(
            dockbridge_core::ConnectionError::HostKeyRejected {
                host: "example.com".to_string(),
                port: 2222,
            },
        ));
        match rejected {
            DockBridgeError::HostKeyRejected { host, port } => {
                assert_eq!(host, "example.com");
                assert_eq!(port, 2222);
            }
            other => panic!("expected HostKeyRejected, got {other:?}"),
        }

        let connect_lost = map_app_error(dockbridge_core::AppError::Connection(
            dockbridge_core::ConnectionError::ConnectFailed {
                host: "example.com".to_string(),
                port: 2222,
                message: "connection refused by peer".to_string(),
            },
        ));
        match connect_lost {
            DockBridgeError::ConnectionLost { message } => {
                assert_eq!(message, "connection refused by peer");
            }
            other => panic!("expected ConnectionLost, got {other:?}"),
        }

        let connect_other = map_app_error(dockbridge_core::AppError::Connection(
            dockbridge_core::ConnectionError::ConnectFailed {
                host: "example.com".to_string(),
                port: 2222,
                message: "authentication method mismatch".to_string(),
            },
        ));
        match connect_other {
            DockBridgeError::Other { message } => {
                assert_eq!(message, "authentication method mismatch");
            }
            other => panic!("expected Other, got {other:?}"),
        }

        let timeout = map_app_error(dockbridge_core::AppError::Connection(
            dockbridge_core::ConnectionError::Timeout { timeout_secs: 30 },
        ));
        match timeout {
            DockBridgeError::ConnectionLost { message } => {
                assert!(message.contains("timed out"));
            }
            other => panic!("expected ConnectionLost, got {other:?}"),
        }
    }
}
