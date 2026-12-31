use std::sync::mpsc::Sender as StdSender;
use std::sync::Arc;
use std::thread;

use dockbridge_uniffi::{
    AppConfigRecord, AuthTypeRecord, ConnectionEventHandler, ConnectionProfileRecord,
    DockBridgeClient, DockBridgeError, HostKeyChallenge, HostKeyHandler,
    KbdInteractivePromptRecord, KeyboardInteractivePromptHandler, KnownHostAliasRecord,
    KnownHostEntryRecord, KnownHostsStatusRecord, RemoteFileRecord, SecretCredential,
    TransferDirectionRecord, TransferEndpointRecord, TransferOverwritePolicyRecord,
    TransferStatusRecord, TransferTaskRecord,
};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::data::GuiSettings;

use crate::platform::{LocalFileItem, LocalOperation, RemoteEditWatchEvent};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    pub version: String,
    pub release_url: String,
    pub download_url: Option<String>,
    pub checksum_url: Option<String>,
    pub asset_name: Option<String>,
    pub notes: String,
}

#[derive(Debug, Clone)]
pub struct RemoteFileItem {
    pub name: String,
    pub path: String,
    pub is_directory: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub modified_at_secs: Option<u64>,
    pub permissions: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub symlink_target: Option<String>,
    pub symlink_target_is_dir: Option<bool>,
}

impl From<RemoteFileRecord> for RemoteFileItem {
    fn from(value: RemoteFileRecord) -> Self {
        Self {
            name: value.name,
            path: value.path,
            is_directory: value.is_directory,
            is_symlink: value.is_symlink,
            size: value.size,
            modified_at_secs: value.modified_at_secs,
            permissions: value.permissions,
            uid: value.uid,
            gid: value.gid,
            symlink_target: value.symlink_target,
            symlink_target_is_dir: value.symlink_target_is_dir,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferEndpointItem {
    pub host: String,
    pub port: u16,
    pub username: String,
}

impl From<TransferEndpointRecord> for TransferEndpointItem {
    fn from(value: TransferEndpointRecord) -> Self {
        Self {
            host: value.host,
            port: value.port,
            username: value.username,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferDirectionItem {
    Upload,
    Download,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferStatusItem {
    Pending,
    InProgress,
    Completed,
    Failed { message: String },
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferTaskItem {
    pub id: u64,
    pub session_id: u64,
    pub endpoint: TransferEndpointItem,
    pub direction: TransferDirectionItem,
    pub local_path: String,
    pub remote_path: String,
    pub status: TransferStatusItem,
    pub bytes_transferred: u64,
    pub total_bytes: u64,
}

impl From<TransferTaskRecord> for TransferTaskItem {
    fn from(value: TransferTaskRecord) -> Self {
        let direction = match value.direction {
            TransferDirectionRecord::Upload => TransferDirectionItem::Upload,
            TransferDirectionRecord::Download => TransferDirectionItem::Download,
        };
        let status = match value.status {
            TransferStatusRecord::Pending => TransferStatusItem::Pending,
            TransferStatusRecord::InProgress => TransferStatusItem::InProgress,
            TransferStatusRecord::Completed => TransferStatusItem::Completed,
            TransferStatusRecord::Failed { message } => TransferStatusItem::Failed { message },
            TransferStatusRecord::Cancelled => TransferStatusItem::Cancelled,
        };
        Self {
            id: value.id,
            session_id: value.session_id,
            endpoint: value.endpoint.into(),
            direction,
            local_path: value.local_path,
            remote_path: value.remote_path,
            status,
            bytes_transferred: value.bytes_transferred,
            total_bytes: value.total_bytes,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownHostAliasItem {
    pub host: String,
    pub port: u16,
}

impl From<KnownHostAliasRecord> for KnownHostAliasItem {
    fn from(value: KnownHostAliasRecord) -> Self {
        Self {
            host: value.host,
            port: value.port,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownHostEntryItem {
    pub host: String,
    pub port: u16,
    pub fingerprint_sha256: String,
    pub algorithm: String,
    pub aliases: Vec<KnownHostAliasItem>,
    pub excluded_aliases: Vec<KnownHostAliasItem>,
    pub public_key_openssh: Option<String>,
}

impl From<KnownHostEntryRecord> for KnownHostEntryItem {
    fn from(value: KnownHostEntryRecord) -> Self {
        Self {
            host: value.host,
            port: value.port,
            fingerprint_sha256: value.fingerprint_sha256,
            algorithm: value.algorithm,
            aliases: value.aliases.into_iter().map(Into::into).collect(),
            excluded_aliases: value.excluded_aliases.into_iter().map(Into::into).collect(),
            public_key_openssh: value.public_key_openssh,
        }
    }
}

pub struct HostKeyPrompt {
    pub host: String,
    pub port: u16,
    pub fingerprint_sha256: String,
    pub expected_fingerprint_sha256: Option<String>,
}

pub struct KeyboardInteractiveRequest {
    pub name: String,
    pub instructions: String,
    pub prompts: Vec<(String, bool)>,
}

pub enum UiEvent {
    BackendReady,
    BackendError(String),
    HostKeyPrompt {
        challenge: HostKeyPrompt,
        responder: oneshot::Sender<bool>,
    },
    KeyboardInteractivePrompt {
        request: KeyboardInteractiveRequest,
        responder: oneshot::Sender<Vec<Option<String>>>,
    },
    SessionDisconnected {
        session_id: u64,
        reason: String,
    },
    ConnectFinished {
        request_id: Uuid,
        result: Result<u64, String>,
    },
    DisconnectFinished {
        session_id: u64,
        result: Result<(), String>,
    },
    SessionEndpointFinished {
        session_id: u64,
        result: Result<TransferEndpointItem, String>,
    },
    InitialDirectoryFinished {
        session_id: u64,
        result: Result<String, String>,
    },
    ListDirectoryFinished {
        session_id: u64,
        path: String,
        result: Result<Vec<RemoteFileItem>, String>,
    },
    MutationFinished {
        session_id: u64,
        operation: RemoteOperation,
        result: Result<(), String>,
    },
    DeleteFinished {
        session_id: u64,
        path: String,
        result: Result<u64, String>,
    },
    RemotePathExistsFinished {
        check_id: u64,
        result: Result<bool, String>,
    },
    TransferEnqueueFinished {
        session_id: u64,
        operation: TransferEnqueueOperation,
        result: Result<(), String>,
    },
    TransferQueueUpdated(Vec<TransferTaskItem>),
    TransferActionFinished {
        action: TransferAction,
        result: Result<(), String>,
    },
    KnownHostsStatusFinished(Result<String, String>),
    KnownHostsEntriesFinished(Vec<KnownHostEntryItem>),
    KnownHostsActionFinished {
        action: KnownHostsAction,
        result: Result<bool, String>,
    },
    LocalDirectoryLoaded {
        path: String,
        result: Result<Vec<LocalFileItem>, String>,
    },
    LocalOperationFinished {
        operation: LocalOperation,
        path: String,
        result: Result<(), String>,
    },
    UpdateCheckFinished {
        result: Result<UpdateInfo, String>,
        manual: bool,
    },
    UpdateDownloadFinished(Result<String, String>),
    RemoteEditWatch(RemoteEditWatchEvent),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteOperation {
    SetPermissions,
    Rename,
    CreateDirectory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferEnqueueOperation {
    Upload,
    Download,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferAction {
    Cancel,
    ClearCompleted,
    ClearAll,
    Retry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnownHostsAction {
    Remove,
    Reset,
    RepairPermissions,
}

pub enum BackendCommand {
    Initialize {
        settings: Box<GuiSettings>,
        known_hosts_path: String,
    },
    Connect {
        request_id: Uuid,
        profile: ConnectProfile,
    },
    Disconnect {
        session_id: u64,
    },
    SessionEndpoint {
        session_id: u64,
    },
    GetInitialDirectory {
        session_id: u64,
    },
    ListDirectory {
        session_id: u64,
        path: String,
    },
    SetPermissions {
        session_id: u64,
        path: String,
        mode: u32,
    },
    RemotePathExists {
        check_id: u64,
        session_id: u64,
        path: String,
    },
    UploadEntry {
        session_id: u64,
        local_path: String,
        remote_directory: String,
        overwrite_policy: TransferOverwritePolicy,
    },
    DownloadEntry {
        session_id: u64,
        remote_path: String,
        local_directory: String,
        overwrite_policy: TransferOverwritePolicy,
    },
    DeleteEntry {
        session_id: u64,
        remote_path: String,
        recursive: bool,
    },
    RenameNoOverwrite {
        session_id: u64,
        from: String,
        to: String,
    },
    CreateDirectory {
        session_id: u64,
        remote_path: String,
    },
    TransferQueue,
    CancelTransfer {
        task_id: u64,
    },
    ClearCompletedTransfers,
    ClearAllTransfers,
    RetryTransfer {
        session_id: u64,
        task_id: u64,
    },
    KnownHostsStatus,
    KnownHostsEntries,
    KnownHostsRemove {
        host: String,
        port: u16,
    },
    KnownHostsReset {
        backup: bool,
    },
    KnownHostsRepairPermissions,
}

#[derive(Clone)]
pub struct BackendHandle {
    tx: mpsc::UnboundedSender<BackendCommand>,
}

impl BackendHandle {
    pub fn send(&self, command: BackendCommand) {
        if self.tx.send(command).is_err() {
            tracing::error!("backend worker is not running");
        }
    }
}

struct GuiHostKeyHandler {
    events: StdSender<UiEvent>,
}

#[async_trait::async_trait]
impl HostKeyHandler for GuiHostKeyHandler {
    async fn prompt_unknown_host(&self, challenge: HostKeyChallenge) -> bool {
        let (tx, rx) = oneshot::channel();
        if self
            .events
            .send(UiEvent::HostKeyPrompt {
                challenge: HostKeyPrompt {
                    host: challenge.host,
                    port: challenge.port,
                    fingerprint_sha256: challenge.fingerprint_sha256,
                    expected_fingerprint_sha256: challenge.expected_fingerprint_sha256,
                },
                responder: tx,
            })
            .is_err()
        {
            return false;
        }
        rx.await.unwrap_or(false)
    }
}

struct GuiConnectionEventHandler {
    events: StdSender<UiEvent>,
}

impl ConnectionEventHandler for GuiConnectionEventHandler {
    fn on_session_disconnected(&self, session_id: u64, reason: String) {
        let _ = self
            .events
            .send(UiEvent::SessionDisconnected { session_id, reason });
    }
}

struct GuiKeyboardInteractiveHandler {
    events: StdSender<UiEvent>,
}

#[async_trait::async_trait]
impl KeyboardInteractivePromptHandler for GuiKeyboardInteractiveHandler {
    async fn prompt(
        &self,
        name: String,
        instructions: String,
        prompts: Vec<KbdInteractivePromptRecord>,
    ) -> Vec<Option<String>> {
        let (tx, rx) = oneshot::channel();
        if self
            .events
            .send(UiEvent::KeyboardInteractivePrompt {
                request: KeyboardInteractiveRequest {
                    name,
                    instructions,
                    prompts: prompts
                        .into_iter()
                        .map(|prompt| (prompt.text, prompt.echo))
                        .collect(),
                },
                responder: tx,
            })
            .is_err()
        {
            return Vec::new();
        }
        rx.await.unwrap_or_default()
    }
}

pub fn spawn_backend(events: StdSender<UiEvent>) -> BackendHandle {
    let (tx, mut rx) = mpsc::unbounded_channel::<BackendCommand>();
    let callback_events = events.clone();
    thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = events.send(UiEvent::BackendError(format!(
                    "failed to create Tokio runtime: {error}"
                )));
                return;
            }
        };
        runtime.block_on(async move {
            let mut client: Option<Arc<DockBridgeClient>> = None;
            while let Some(command) = rx.recv().await {
                if let BackendCommand::Initialize {
                    settings,
                    known_hosts_path,
                } = command
                {
                    let host_key_handler = GuiHostKeyHandler {
                        events: callback_events.clone(),
                    };
                    let auth_handler = GuiKeyboardInteractiveHandler {
                        events: callback_events.clone(),
                    };
                    let connection_handler = GuiConnectionEventHandler {
                        events: callback_events.clone(),
                    };
                    match DockBridgeClient::new(
                        config_record(*settings, known_hosts_path),
                        Box::new(host_key_handler),
                        Box::new(auth_handler),
                        Box::new(connection_handler),
                    ) {
                        Ok(new_client) => {
                            client = Some(new_client);
                            let _ = events.send(UiEvent::BackendReady);
                        }
                        Err(error) => {
                            let _ = events.send(UiEvent::BackendError(error.to_string()));
                        }
                    }
                    continue;
                }

                let Some(client) = client.clone() else {
                    let _ = events.send(UiEvent::BackendError(
                        "backend client is not initialized".to_string(),
                    ));
                    continue;
                };
                let event_tx = events.clone();
                tokio::spawn(async move {
                    handle_command(client, event_tx, command).await;
                });
            }
        });
    });
    BackendHandle { tx }
}

async fn handle_command(
    client: Arc<DockBridgeClient>,
    events: StdSender<UiEvent>,
    command: BackendCommand,
) {
    match command {
        BackendCommand::Initialize { .. } => {}
        BackendCommand::Connect {
            request_id,
            profile,
        } => {
            let result = ui_result(client.connect(profile.into()).await);
            let _ = events.send(UiEvent::ConnectFinished { request_id, result });
        }
        BackendCommand::Disconnect { session_id } => {
            let result = ui_result(client.disconnect(session_id).await);
            let _ = events.send(UiEvent::DisconnectFinished { session_id, result });
        }
        BackendCommand::SessionEndpoint { session_id } => {
            let result = ui_result(client.session_endpoint(session_id).await.map(Into::into));
            let _ = events.send(UiEvent::SessionEndpointFinished { session_id, result });
        }
        BackendCommand::GetInitialDirectory { session_id } => {
            let result = ui_result(client.get_initial_directory(session_id).await);
            let _ = events.send(UiEvent::InitialDirectoryFinished { session_id, result });
        }
        BackendCommand::ListDirectory { session_id, path } => {
            let result = ui_result(
                client
                    .list_directory(session_id, path.clone())
                    .await
                    .map(|files| files.into_iter().map(Into::into).collect()),
            );
            let _ = events.send(UiEvent::ListDirectoryFinished {
                session_id,
                path,
                result,
            });
        }
        BackendCommand::SetPermissions {
            session_id,
            path,
            mode,
        } => {
            let result = ui_result(client.set_permissions(session_id, path, mode).await);
            let _ = events.send(UiEvent::MutationFinished {
                session_id,
                operation: RemoteOperation::SetPermissions,
                result,
            });
        }
        BackendCommand::RemotePathExists {
            check_id,
            session_id,
            path,
        } => {
            let result = ui_result(client.remote_path_exists(session_id, path).await);
            let _ = events.send(UiEvent::RemotePathExistsFinished { check_id, result });
        }
        BackendCommand::UploadEntry {
            session_id,
            local_path,
            remote_directory,
            overwrite_policy,
        } => {
            let result = ui_result(
                client
                    .upload_entry(
                        session_id,
                        local_path,
                        remote_directory,
                        overwrite_policy.into(),
                    )
                    .await,
            );
            let _ = events.send(UiEvent::TransferEnqueueFinished {
                session_id,
                operation: TransferEnqueueOperation::Upload,
                result,
            });
        }
        BackendCommand::DownloadEntry {
            session_id,
            remote_path,
            local_directory,
            overwrite_policy,
        } => {
            let result = ui_result(
                client
                    .download_entry(
                        session_id,
                        remote_path,
                        local_directory,
                        overwrite_policy.into(),
                    )
                    .await,
            );
            let _ = events.send(UiEvent::TransferEnqueueFinished {
                session_id,
                operation: TransferEnqueueOperation::Download,
                result,
            });
        }
        BackendCommand::DeleteEntry {
            session_id,
            remote_path,
            recursive,
        } => {
            let result = ui_result(
                client
                    .delete_entry(session_id, remote_path.clone(), recursive)
                    .await,
            );
            let _ = events.send(UiEvent::DeleteFinished {
                session_id,
                path: remote_path,
                result,
            });
        }
        BackendCommand::RenameNoOverwrite {
            session_id,
            from,
            to,
        } => {
            let result = ui_result(client.rename_no_overwrite(session_id, from, to).await);
            let _ = events.send(UiEvent::MutationFinished {
                session_id,
                operation: RemoteOperation::Rename,
                result,
            });
        }
        BackendCommand::CreateDirectory {
            session_id,
            remote_path,
        } => {
            let result = ui_result(client.create_directory(session_id, remote_path).await);
            let _ = events.send(UiEvent::MutationFinished {
                session_id,
                operation: RemoteOperation::CreateDirectory,
                result,
            });
        }
        BackendCommand::TransferQueue => {
            let queue = client
                .get_transfer_queue()
                .into_iter()
                .map(Into::into)
                .collect();
            let _ = events.send(UiEvent::TransferQueueUpdated(queue));
        }
        BackendCommand::CancelTransfer { task_id } => {
            let result = ui_result(client.cancel_transfer(task_id));
            let _ = events.send(UiEvent::TransferActionFinished {
                action: TransferAction::Cancel,
                result,
            });
        }
        BackendCommand::ClearCompletedTransfers => {
            client.clear_completed_transfers();
            let _ = events.send(UiEvent::TransferActionFinished {
                action: TransferAction::ClearCompleted,
                result: Ok(()),
            });
        }
        BackendCommand::ClearAllTransfers => {
            let result = ui_result(client.clear_all_transfers());
            let _ = events.send(UiEvent::TransferActionFinished {
                action: TransferAction::ClearAll,
                result,
            });
        }
        BackendCommand::RetryTransfer {
            session_id,
            task_id,
        } => {
            let result = ui_result(client.retry_transfer(session_id, task_id).await);
            let _ = events.send(UiEvent::TransferActionFinished {
                action: TransferAction::Retry,
                result,
            });
        }
        BackendCommand::KnownHostsStatus => {
            let status = client.known_hosts_status().await;
            let result = match status {
                KnownHostsStatusRecord::Available => Ok("available".to_string()),
                KnownHostsStatusRecord::Unavailable { reason } => Err(reason),
            };
            let _ = events.send(UiEvent::KnownHostsStatusFinished(result));
        }
        BackendCommand::KnownHostsEntries => {
            let entries = client
                .known_hosts_entries()
                .await
                .into_iter()
                .map(Into::into)
                .collect();
            let _ = events.send(UiEvent::KnownHostsEntriesFinished(entries));
        }
        BackendCommand::KnownHostsRemove { host, port } => {
            let result = ui_result(client.known_hosts_remove(host, port).await);
            let _ = events.send(UiEvent::KnownHostsActionFinished {
                action: KnownHostsAction::Remove,
                result,
            });
        }
        BackendCommand::KnownHostsReset { backup } => {
            let result = ui_result(client.known_hosts_reset(backup).await.map(|_| false));
            let _ = events.send(UiEvent::KnownHostsActionFinished {
                action: KnownHostsAction::Reset,
                result,
            });
        }
        BackendCommand::KnownHostsRepairPermissions => {
            let result = ui_result(client.known_hosts_repair_permissions().await.map(|_| false));
            let _ = events.send(UiEvent::KnownHostsActionFinished {
                action: KnownHostsAction::RepairPermissions,
                result,
            });
        }
    }
}

fn ui_result<T>(result: Result<T, DockBridgeError>) -> Result<T, String> {
    result.map_err(|error| error.to_string())
}

pub enum ConnectAuth {
    Password(Zeroizing<String>),
    PrivateKey {
        key_path: String,
        passphrase: Option<Zeroizing<String>>,
    },
}

pub struct ConnectProfile {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: ConnectAuth,
}

fn credential(mut value: Zeroizing<String>) -> SecretCredential {
    SecretCredential::new(std::mem::take(&mut *value))
}

impl From<ConnectProfile> for ConnectionProfileRecord {
    fn from(value: ConnectProfile) -> Self {
        let auth_type = match value.auth {
            ConnectAuth::Password(password) => AuthTypeRecord::Password {
                password: credential(password),
            },
            ConnectAuth::PrivateKey {
                key_path,
                passphrase,
            } => AuthTypeRecord::PrivateKey {
                key_path,
                passphrase: passphrase.map(credential),
            },
        };
        Self {
            host: value.host,
            port: value.port,
            username: value.username,
            auth_type,
        }
    }
}

pub enum TransferOverwritePolicy {
    Replace,
    FailIfExists,
}

impl From<TransferOverwritePolicy> for TransferOverwritePolicyRecord {
    fn from(value: TransferOverwritePolicy) -> Self {
        match value {
            TransferOverwritePolicy::Replace => Self::Replace,
            TransferOverwritePolicy::FailIfExists => Self::FailIfExists,
        }
    }
}

fn config_record(settings: GuiSettings, known_hosts_path: String) -> AppConfigRecord {
    AppConfigRecord {
        connection_timeout_secs: settings.connection_timeout_secs,
        session_health_check_interval_secs: settings.session_health_check_interval_secs,
        transfer_retry_count: settings.transfer_retry_count,
        transfer_chunk_size_bytes: settings.transfer_chunk_size_bytes,
        transfer_download_pipeline_depth: settings.transfer_download_pipeline_depth,
        transfer_upload_pipeline_depth: settings.transfer_upload_pipeline_depth,
        transfer_file_parallelism: settings.transfer_file_parallelism,
        ssh_inactivity_timeout_secs: settings.ssh_inactivity_timeout_secs,
        ssh_keepalive_interval_secs: settings.ssh_keepalive_interval_secs,
        known_hosts_path,
        openssh_known_hosts_path: settings.openssh_known_hosts_path,
        merge_openssh_known_hosts_on_connect: settings.merge_openssh_known_hosts_on_connect,
        known_hosts_strict_mode: settings.known_hosts_strict_mode,
        fail_connect_on_openssh_merge_error: settings.fail_connect_on_openssh_merge_error,
        directory_walk_max_files: settings.directory_walk_max_files,
        directory_walk_max_depth: settings.directory_walk_max_depth,
        directory_walk_max_total_bytes: settings.directory_walk_max_total_bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn host_key_adapter_preserves_mismatch_and_denies_dropped_response() {
        let (events, receiver) = std::sync::mpsc::channel();
        let handler = GuiHostKeyHandler { events };
        let challenge = HostKeyChallenge {
            host: "fixture.example".into(),
            port: 2222,
            fingerprint_sha256: "SHA256:new".into(),
            expected_fingerprint_sha256: Some("SHA256:stored".into()),
        };
        let (accepted, ()) = tokio::join!(biased; handler.prompt_unknown_host(challenge), async {
            let UiEvent::HostKeyPrompt { challenge, responder } = receiver.try_recv().unwrap() else {
                panic!("expected a host-key prompt");
            };
            assert_eq!(challenge.host, "fixture.example");
            assert_eq!(challenge.port, 2222);
            assert_eq!(challenge.fingerprint_sha256, "SHA256:new");
            assert_eq!(challenge.expected_fingerprint_sha256.as_deref(), Some("SHA256:stored"));
            drop(responder);
        });
        assert!(!accepted);
    }

    #[tokio::test]
    async fn keyboard_interactive_adapter_keeps_prompt_order_and_echo_flags() {
        let (events, receiver) = std::sync::mpsc::channel();
        let handler = GuiKeyboardInteractiveHandler { events };
        let prompts = vec![
            KbdInteractivePromptRecord {
                text: "name".into(),
                echo: true,
            },
            KbdInteractivePromptRecord {
                text: "code".into(),
                echo: false,
            },
        ];
        let pending = handler.prompt("fixture".into(), "enter values".into(), prompts);
        let expected_answers = vec![Some(String::from("fixture answer")), None];
        let (answers, ()) = tokio::join!(biased; pending, async {
            let UiEvent::KeyboardInteractivePrompt { request, responder } = receiver.try_recv().unwrap() else {
                panic!("expected a keyboard-interactive prompt");
            };
            assert_eq!(request.name, "fixture");
            assert_eq!(request.instructions, "enter values");
            assert_eq!(request.prompts, [(String::from("name"), true), (String::from("code"), false)]);
            responder.send(expected_answers.clone()).unwrap();
        });
        assert_eq!(answers, expected_answers);
    }
}
