//! UniFFI bridge exposing DockBridge core to Swift.

// UniFFI scaffolding emits a large `MetadataBuffer` const; allow it under `-D warnings`.
#![allow(clippy::large_const_arrays)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use dockbridge_core::{
    ensure_known_hosts_parent, expand_tilde, u64_to_usize_or_invalid, AppConfig, AuthPromptHandler,
    HostKeyPrompt, KnownHostsManager, KnownHostsStatus, SftpClient, SshSession, TransferManager,
    TransferOverwritePolicy,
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

mod callbacks;
mod conversions;
mod errors;
mod records;
mod runtime;
mod session;

pub use callbacks::{
    ConnectionEventHandler, HostKeyHandler, KbdInteractivePromptRecord,
    KeyboardInteractivePromptHandler,
};
use callbacks::{UniffiAuthPrompt, UniffiHostKeyPrompt};
pub(crate) use conversions::{
    to_core_profile, to_known_host_entry_record, to_remote_file_record, to_transfer_task_record,
};
pub use errors::DockBridgeError;
pub(crate) use errors::{map_app_error, map_error, map_error_string};
pub use records::{
    AppConfigRecord, AuthTypeRecord, BatchResultRecord, ConnectionProfileRecord, HostKeyChallenge,
    KnownHostAliasRecord, KnownHostEntryRecord, KnownHostsStatusRecord, PrivateKeyAlgorithmRecord,
    RemoteFileRecord, TransferDirectionRecord, TransferOverwritePolicyRecord, TransferStatusRecord,
    TransferTaskRecord,
};
use runtime::{block_on, runtime};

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

#[cfg(test)]
mod tests;
