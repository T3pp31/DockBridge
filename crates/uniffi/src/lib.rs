//! UniFFI bridge exposing DockBridge core to Swift.

// UniFFI scaffolding emits a large `MetadataBuffer` const; allow it under `-D warnings`.
#![allow(clippy::large_const_arrays)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use dockbridge_core::{
    ensure_known_hosts_parent, expand_tilde, is_connection_lost_message, u64_to_usize_or_invalid,
    AppConfig, AuthPromptHandler, BatchResult, HostKeyPrompt, KnownHostsManager, KnownHostsStatus,
    SftpClient, SshSession, TransferEndpoint, TransferError, TransferManager,
    TransferOverwritePolicy, TransferStatus, TransferTask,
};
#[cfg(test)]
use dockbridge_core::{MAX_TRANSFER_CHUNK_SIZE_BYTES, MIN_TRANSFER_CHUNK_SIZE_BYTES};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;

uniffi::include_scaffolding!("dockbridge_uniffi");

mod callbacks;
mod conversions;
mod errors;
mod records;
mod runtime;
mod secret;
mod session;

pub use callbacks::*;
use callbacks::{UniffiAuthPrompt, UniffiHostKeyPrompt};
pub(crate) use conversions::{
    to_core_profile, to_known_host_entry_record, to_remote_file_record,
    to_transfer_endpoint_record, to_transfer_task_record,
};
pub use errors::DockBridgeError;
pub(crate) use errors::{map_app_error, map_core_error, map_error_string};
pub use records::*;
use runtime::runtime;
pub use secret::SecretCredential;

/// Main DockBridge client exposed to Swift.
///
/// SSH/SFTP session and transfer operations are exported as async methods.
/// They do not park the calling thread and should be awaited directly rather
/// than wrapped in a detached task. Transfer methods return after enqueueing
/// on the shared Tokio runtime, so progress is observed via
/// `get_transfer_queue` polling.
///
/// Known-hosts methods are async; their file-mutating operations run on
/// blocking threads. Queue inspection/cancellation is local bookkeeping over
/// the shared transfer manager.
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

fn background_transfer_result(
    result: Result<(Vec<TransferTask>, BatchResult), TransferError>,
) -> Result<(), DockBridgeError> {
    let (tasks, _) = match result {
        Ok(execution) => execution,
        Err(error) => return Err(map_core_error(error)),
    };
    // INVARIANT: BatchResult contains only counts, so per-task statuses are the sole source of failure detail.
    let mut first_failure = None;
    let mut connection_failure = None;
    for task in &tasks {
        let TransferStatus::Failed { message } = &task.status else {
            continue;
        };
        if first_failure.is_none() {
            first_failure = Some(message.clone());
        }
        if is_connection_lost_message(message) {
            connection_failure = Some(message.clone());
            break;
        }
    }
    if let Some(message) = connection_failure {
        return Err(DockBridgeError::ConnectionLost { message });
    }
    match first_failure {
        Some(message) => Err(map_error_string(message)),
        None => Ok(()),
    }
}

async fn run_known_hosts_io<T, E>(
    known_hosts: Arc<AsyncMutex<KnownHostsManager>>,
    operation: impl FnOnce(&mut KnownHostsManager) -> Result<T, E> + Send + 'static,
) -> Result<T, DockBridgeError>
where
    T: Send + 'static,
    E: Into<dockbridge_core::AppError> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        // INVARIANT: `spawn_blocking` runs outside async worker threads, so this blocking lock cannot panic while file I/O is in progress (issue #1600).
        let mut manager = known_hosts.blocking_lock();
        operation(&mut manager)
    })
    .await
    .map_err(|error| DockBridgeError::Other {
        message: format!("known_hosts operation could not complete: {error}"),
    })?
    .map_err(map_core_error)
}

#[uniffi::export]
impl DockBridgeClient {
    #[uniffi::constructor]
    pub fn new(
        app_config: AppConfigRecord,
        host_key_handler: Box<dyn HostKeyHandler>,
        auth_prompt_handler: Box<dyn KeyboardInteractivePromptHandler>,
        connection_event_handler: Box<dyn ConnectionEventHandler>,
    ) -> Result<Arc<Self>, DockBridgeError> {
        let known_hosts_path = expand_tilde(PathBuf::from(app_config.known_hosts_path).as_path())
            .map_err(map_core_error)?;
        ensure_known_hosts_parent(&known_hosts_path).map_err(map_core_error)?;
        let openssh_known_hosts_path =
            expand_tilde(PathBuf::from(app_config.openssh_known_hosts_path).as_path())
                .map_err(map_core_error)?;
        let config = AppConfig {
            connection_timeout_secs: app_config.connection_timeout_secs,
            session_health_check_interval_secs: app_config.session_health_check_interval_secs,
            transfer_retry_count: app_config.transfer_retry_count,
            transfer_chunk_size_bytes: u64_to_usize_or_invalid(
                "transfer_chunk_size_bytes",
                app_config.transfer_chunk_size_bytes,
            )
            .map_err(map_core_error)?,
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
            .map_err(map_core_error)?,
            transfer_upload_pipeline_depth: u64_to_usize_or_invalid(
                "transfer_upload_pipeline_depth",
                app_config.transfer_upload_pipeline_depth,
            )
            .map_err(map_core_error)?,
            transfer_file_parallelism: u64_to_usize_or_invalid(
                "transfer_file_parallelism",
                app_config.transfer_file_parallelism,
            )
            .map_err(map_core_error)?,
            ssh_inactivity_timeout_secs: app_config.ssh_inactivity_timeout_secs,
            ssh_keepalive_interval_secs: app_config.ssh_keepalive_interval_secs,
        }
        .validate()
        .map_err(map_core_error)?;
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

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn connect(&self, profile: ConnectionProfileRecord) -> Result<u64, DockBridgeError> {
        let core_profile = to_core_profile(profile);
        let config = self.config.clone();
        let known_hosts = Arc::clone(&self.known_hosts);
        let prompt: Arc<dyn HostKeyPrompt> = Arc::new(UniffiHostKeyPrompt {
            handler: Arc::clone(&self.host_key_handler),
        });
        let auth_prompt: Arc<dyn AuthPromptHandler> = Arc::new(UniffiAuthPrompt {
            handler: Arc::clone(&self.auth_prompt_handler),
        });

        let session = SshSession::connect(
            core_profile,
            &config,
            known_hosts,
            prompt,
            Some(auth_prompt),
        )
        .await
        .map_err(map_app_error)?;

        let session_id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        self.sessions
            .lock()
            .await
            .insert(session_id, Arc::new(session));
        if let Err(error) = self.spawn_health_monitor_inner(session_id).await {
            self.remove_session_async(session_id, false, String::new())
                .await;
            return Err(error);
        }
        Ok(session_id)
    }

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn disconnect(&self, session_id: u64) -> Result<(), DockBridgeError> {
        self.remove_session_async(session_id, false, String::new())
            .await;
        Ok(())
    }

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn session_endpoint(
        &self,
        session_id: u64,
    ) -> Result<TransferEndpointRecord, DockBridgeError> {
        self.with_session(session_id, |session| async move {
            Ok(to_transfer_endpoint_record(TransferEndpoint::from_session(
                session.as_ref(),
            )))
        })
        .await
    }

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn known_hosts_status(&self) -> KnownHostsStatusRecord {
        match self.known_hosts.lock().await.status() {
            KnownHostsStatus::Available => KnownHostsStatusRecord::Available,
            KnownHostsStatus::Unavailable { reason } => {
                KnownHostsStatusRecord::Unavailable { reason }
            }
        }
    }

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn known_hosts_entries(&self) -> Vec<KnownHostEntryRecord> {
        self.known_hosts
            .lock()
            .await
            .entries()
            .into_iter()
            .map(to_known_host_entry_record)
            .collect()
    }

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn known_hosts_remove(
        &self,
        host: String,
        port: u16,
    ) -> Result<bool, DockBridgeError> {
        run_known_hosts_io(Arc::clone(&self.known_hosts), move |known_hosts| {
            known_hosts.remove(&host, port)
        })
        .await
    }

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn known_hosts_reset(&self, backup: bool) -> Result<(), DockBridgeError> {
        run_known_hosts_io(Arc::clone(&self.known_hosts), move |known_hosts| {
            known_hosts.reset(backup)
        })
        .await
    }

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn known_hosts_repair_permissions(&self) -> Result<(), DockBridgeError> {
        run_known_hosts_io(Arc::clone(&self.known_hosts), |known_hosts| {
            known_hosts.repair_permissions()
        })
        .await
    }

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn get_initial_directory(&self, session_id: u64) -> Result<String, DockBridgeError> {
        self.with_session(session_id, |session| async move {
            SftpClient::new(session.as_ref())
                .initial_directory()
                .await
                .map_err(map_core_error)
        })
        .await
    }

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn list_directory(
        &self,
        session_id: u64,
        path: String,
    ) -> Result<Vec<RemoteFileRecord>, DockBridgeError> {
        let files = self
            .with_session(session_id, move |session| async move {
                SftpClient::new(session.as_ref())
                    .list_directory(&path)
                    .await
                    .map_err(map_core_error)
            })
            .await?;
        Ok(files.into_iter().map(to_remote_file_record).collect())
    }

    /// Returns metadata for a single remote path.
    ///
    /// When `follow_symlinks` is `false`, symlinks are reported as symlinks
    /// with their target resolved via READLINK. When `true`, the target's
    /// metadata is returned instead.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn stat(
        &self,
        session_id: u64,
        path: String,
        follow_symlinks: bool,
    ) -> Result<RemoteFileRecord, DockBridgeError> {
        let file = self
            .with_session(session_id, move |session| async move {
                SftpClient::new(session.as_ref())
                    .stat(&path, follow_symlinks)
                    .await
                    .map_err(map_core_error)
            })
            .await?;
        Ok(to_remote_file_record(file))
    }

    /// Returns whether a remote directory entry exists without listing its parent.
    ///
    /// Uses LSTAT semantics so an existing dangling symlink still counts as an
    /// occupied rename destination.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn remote_path_exists(
        &self,
        session_id: u64,
        path: String,
    ) -> Result<bool, DockBridgeError> {
        self.with_session(session_id, move |session| async move {
            SftpClient::new(session.as_ref())
                .remote_path_exists(&path)
                .await
                .map_err(map_core_error)
        })
        .await
    }

    /// Resolves the target of a remote symlink (SFTP READLINK).
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn read_link(
        &self,
        session_id: u64,
        path: String,
    ) -> Result<String, DockBridgeError> {
        self.with_session(session_id, move |session| async move {
            SftpClient::new(session.as_ref())
                .read_link(&path)
                .await
                .map_err(map_core_error)
        })
        .await
    }

    /// Sets POSIX permission mode bits on a remote entry.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn set_permissions(
        &self,
        session_id: u64,
        path: String,
        mode: u32,
    ) -> Result<(), DockBridgeError> {
        self.with_session(session_id, move |session| async move {
            SftpClient::new(session.as_ref())
                .set_permissions(&path, mode)
                .await
                .map_err(map_core_error)
        })
        .await
    }

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn upload(
        &self,
        session_id: u64,
        local_path: String,
        remote_path: String,
        overwrite_policy: TransferOverwritePolicyRecord,
    ) -> Result<(), DockBridgeError> {
        self.upload_entry(session_id, local_path, remote_path, overwrite_policy)
            .await
    }

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn download(
        &self,
        session_id: u64,
        remote_path: String,
        local_path: String,
        overwrite_policy: TransferOverwritePolicyRecord,
    ) -> Result<(), DockBridgeError> {
        self.download_entry(session_id, remote_path, local_path, overwrite_policy)
            .await
    }

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn upload_entry(
        &self,
        session_id: u64,
        local_path: String,
        remote_directory: String,
        overwrite_policy: TransferOverwritePolicyRecord,
    ) -> Result<(), DockBridgeError> {
        let overwrite_policy: TransferOverwritePolicy = overwrite_policy.into();
        let upload_manager = Arc::clone(&self.transfer_manager);
        let prepare_manager = Arc::clone(&upload_manager);
        // INVARIANT: Registration is awaited while the transfer runs on the shared runtime (issue #286).
        let (upload_session, prepared) = self
            .with_session(session_id, move |session| {
                let prepare_manager = Arc::clone(&prepare_manager);
                async move {
                    let prepared = prepare_manager
                        .prepare_upload_entry_for_session_with_policy(
                            session.as_ref(),
                            session_id,
                            &local_path,
                            remote_directory,
                            overwrite_policy,
                        )
                        .await
                        .map_err(map_core_error)?;
                    Ok((session, prepared))
                }
            })
            .await?;
        let cleanup = self.session_cleanup();
        runtime()?.spawn(async move {
            let result = upload_manager
                .execute_upload_tasks(upload_session.as_ref(), prepared.tasks, overwrite_policy)
                .await;
            let _ = cleanup
                .handle_session_result_async(session_id, background_transfer_result(result))
                .await;
        });
        Ok(())
    }

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn download_entry(
        &self,
        session_id: u64,
        remote_path: String,
        local_directory: String,
        overwrite_policy: TransferOverwritePolicyRecord,
    ) -> Result<(), DockBridgeError> {
        let overwrite_policy: TransferOverwritePolicy = overwrite_policy.into();
        let download_manager = Arc::clone(&self.transfer_manager);
        let prepare_manager = Arc::clone(&download_manager);
        // INVARIANT: Registration errors are returned before spawning the shared-runtime transfer.
        let (download_session, prepared) = self
            .with_session(session_id, move |session| {
                let prepare_manager = Arc::clone(&prepare_manager);
                async move {
                    let prepared = prepare_manager
                        .prepare_download_entry_for_session_with_policy(
                            session.as_ref(),
                            session_id,
                            remote_path,
                            &local_directory,
                            overwrite_policy,
                        )
                        .await
                        .map_err(map_core_error)?;
                    Ok((session, prepared))
                }
            })
            .await?;
        let cleanup = self.session_cleanup();
        runtime()?.spawn(async move {
            let result = download_manager
                .execute_download_tasks(download_session.as_ref(), prepared.tasks, overwrite_policy)
                .await;
            let _ = cleanup
                .handle_session_result_async(session_id, background_transfer_result(result))
                .await;
        });
        Ok(())
    }

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn delete(
        &self,
        session_id: u64,
        remote_path: String,
    ) -> Result<(), DockBridgeError> {
        self.with_session(session_id, move |session| async move {
            SftpClient::new(session.as_ref())
                .delete(&remote_path)
                .await
                .map_err(map_core_error)
        })
        .await
    }

    /// Deletes a remote entry, optionally recursing into directories.
    ///
    /// Returns the number of entries removed. Distinguishes between files,
    /// symlinks (removed as links) and directories (recursively removed when
    /// `recursive` is true, otherwise rejected when not empty).
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn delete_entry(
        &self,
        session_id: u64,
        remote_path: String,
        recursive: bool,
    ) -> Result<u64, DockBridgeError> {
        let count = self
            .with_session(session_id, move |session| async move {
                SftpClient::new(session.as_ref())
                    .delete_entry(&remote_path, recursive)
                    .await
                    .map_err(map_core_error)
            })
            .await?;
        Ok(count as u64)
    }

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn rename(
        &self,
        session_id: u64,
        from: String,
        to: String,
    ) -> Result<(), DockBridgeError> {
        self.with_session(session_id, move |session| async move {
            SftpClient::new(session.as_ref())
                .rename(&from, &to)
                .await
                .map_err(map_core_error)
        })
        .await
    }

    /// Renames without replacing an existing destination, so a concurrent
    /// writer cannot be silently overwritten between a pre-check and the
    /// rename (issue #1155).
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn rename_no_overwrite(
        &self,
        session_id: u64,
        from: String,
        to: String,
    ) -> Result<(), DockBridgeError> {
        self.with_session(session_id, move |session| async move {
            SftpClient::new(session.as_ref())
                .rename_no_overwrite(&from, &to)
                .await
                .map_err(map_core_error)
        })
        .await
    }

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn create_directory(
        &self,
        session_id: u64,
        remote_path: String,
    ) -> Result<(), DockBridgeError> {
        self.with_session(session_id, move |session| async move {
            SftpClient::new(session.as_ref())
                .create_directory(&remote_path)
                .await
                .map_err(map_core_error)
        })
        .await
    }

    pub fn get_transfer_queue(&self) -> Vec<TransferTaskRecord> {
        self.transfer_manager
            .get_transfer_queue()
            .into_iter()
            .map(to_transfer_task_record)
            .collect()
    }

    pub fn cancel_transfer(&self, task_id: u64) -> Result<(), DockBridgeError> {
        self.transfer_manager
            .cancel_transfer(task_id)
            .map_err(map_core_error)
    }

    pub fn clear_completed_transfers(&self) {
        self.transfer_manager.clear_completed_transfers();
    }

    pub fn clear_all_transfers(&self) -> Result<(), DockBridgeError> {
        self.transfer_manager
            .clear_all_transfers()
            .map_err(map_core_error)
    }

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn retry_transfer(
        &self,
        session_id: u64,
        task_id: u64,
    ) -> Result<(), DockBridgeError> {
        let retry_manager = Arc::clone(&self.transfer_manager);
        let cleanup = self.session_cleanup();
        // INVARIANT: Retried transfers run on the shared runtime and surface failures in the queue.
        self.with_session(session_id, move |session| {
            let retry_manager = Arc::clone(&retry_manager);
            async move {
                retry_manager
                    .validate_retry_endpoint(session.as_ref(), task_id)
                    .map_err(map_core_error)?;

                runtime()?.spawn(async move {
                    let result = retry_manager
                        .retry_transfer(session.as_ref(), session_id, task_id)
                        .await;
                    if let Err(err) = &result {
                        eprintln!(
                            "dockbridge: background retry failed for session {session_id} task {task_id}: {err}"
                        );
                    }
                    let _ = cleanup
                        .handle_session_result_async(
                            session_id,
                            result.map(|_| ()).map_err(map_core_error),
                        )
                        .await;
                });
                Ok(())
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests;
