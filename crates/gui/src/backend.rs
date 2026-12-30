use std::sync::mpsc::Sender as StdSender;
use std::sync::Arc;
use std::thread;

use dockbridge_uniffi::{
    AppConfigRecord, ConnectionEventHandler, ConnectionProfileRecord, DockBridgeClient,
    DockBridgeError, HostKeyChallenge, HostKeyHandler, KbdInteractivePromptRecord,
    KeyboardInteractivePromptHandler, KnownHostAliasRecord, KnownHostEntryRecord,
    KnownHostsStatusRecord, RemoteFileRecord, TransferDirectionRecord, TransferEndpointRecord,
    TransferOverwritePolicyRecord, TransferStatusRecord, TransferTaskRecord,
};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct LocalFileItem {
    pub name: String,
    pub path: String,
    pub is_directory: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub modified_at_secs: Option<u64>,
    pub permissions: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalOperation {
    CreateDirectory,
    Rename,
    Move,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    pub version: String,
    pub release_url: String,
    pub download_url: Option<String>,
    pub checksum_url: Option<String>,
    pub signature_url: Option<String>,
    pub asset_name: Option<String>,
    pub notes: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteEditWatchEvent {
    Changed(String),
    Error(String),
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

pub struct KeyboardInteractiveRequest {
    pub name: String,
    pub instructions: String,
    pub prompts: Vec<KbdInteractivePromptRecord>,
}

pub enum UiEvent {
    BackendReady,
    BackendError(String),
    HostKeyPrompt {
        challenge: HostKeyChallenge,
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
        result: Result<u64, DockBridgeError>,
    },
    DisconnectFinished {
        session_id: u64,
        result: Result<(), DockBridgeError>,
    },
    SessionEndpointFinished {
        session_id: u64,
        result: Result<TransferEndpointItem, DockBridgeError>,
    },
    InitialDirectoryFinished {
        session_id: u64,
        result: Result<String, DockBridgeError>,
    },
    ListDirectoryFinished {
        session_id: u64,
        path: String,
        result: Result<Vec<RemoteFileItem>, DockBridgeError>,
    },
    MutationFinished {
        session_id: u64,
        operation: RemoteOperation,
        result: Result<(), DockBridgeError>,
    },
    DeleteFinished {
        session_id: u64,
        path: String,
        result: Result<u64, DockBridgeError>,
    },
    RemotePathExistsFinished {
        check_id: u64,
        result: Result<bool, DockBridgeError>,
    },
    TransferEnqueueFinished {
        session_id: u64,
        operation: TransferEnqueueOperation,
        result: Result<(), DockBridgeError>,
    },
    TransferQueueUpdated(Vec<TransferTaskItem>),
    TransferActionFinished {
        action: TransferAction,
        result: Result<(), DockBridgeError>,
    },
    KnownHostsStatusFinished(Result<String, DockBridgeError>),
    KnownHostsEntriesFinished(Vec<KnownHostEntryItem>),
    KnownHostsActionFinished {
        action: KnownHostsAction,
        result: Result<bool, DockBridgeError>,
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
        config: AppConfigRecord,
    },
    Connect {
        request_id: Uuid,
        profile: ConnectionProfileRecord,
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
        overwrite_policy: TransferOverwritePolicyRecord,
    },
    DownloadEntry {
        session_id: u64,
        remote_path: String,
        local_directory: String,
        overwrite_policy: TransferOverwritePolicyRecord,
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
                challenge,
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
                    prompts,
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
                if let BackendCommand::Initialize { config } = command {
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
                        config,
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
            let result = client.connect(profile).await;
            let _ = events.send(UiEvent::ConnectFinished { request_id, result });
        }
        BackendCommand::Disconnect { session_id } => {
            let result = client.disconnect(session_id).await;
            let _ = events.send(UiEvent::DisconnectFinished { session_id, result });
        }
        BackendCommand::SessionEndpoint { session_id } => {
            let result = client.session_endpoint(session_id).await.map(Into::into);
            let _ = events.send(UiEvent::SessionEndpointFinished { session_id, result });
        }
        BackendCommand::GetInitialDirectory { session_id } => {
            let result = client.get_initial_directory(session_id).await;
            let _ = events.send(UiEvent::InitialDirectoryFinished { session_id, result });
        }
        BackendCommand::ListDirectory { session_id, path } => {
            let result = client
                .list_directory(session_id, path.clone())
                .await
                .map(|files| files.into_iter().map(Into::into).collect());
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
            let result = client.set_permissions(session_id, path, mode).await;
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
            let result = client.remote_path_exists(session_id, path).await;
            let _ = events.send(UiEvent::RemotePathExistsFinished { check_id, result });
        }
        BackendCommand::UploadEntry {
            session_id,
            local_path,
            remote_directory,
            overwrite_policy,
        } => {
            let result = client
                .upload_entry(session_id, local_path, remote_directory, overwrite_policy)
                .await;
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
            let result = client
                .download_entry(session_id, remote_path, local_directory, overwrite_policy)
                .await;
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
            let result = client
                .delete_entry(session_id, remote_path.clone(), recursive)
                .await;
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
            let result = client.rename_no_overwrite(session_id, from, to).await;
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
            let result = client.create_directory(session_id, remote_path).await;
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
            let result = client.cancel_transfer(task_id);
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
            let result = client.clear_all_transfers();
            let _ = events.send(UiEvent::TransferActionFinished {
                action: TransferAction::ClearAll,
                result,
            });
        }
        BackendCommand::RetryTransfer {
            session_id,
            task_id,
        } => {
            let result = client.retry_transfer(session_id, task_id).await;
            let _ = events.send(UiEvent::TransferActionFinished {
                action: TransferAction::Retry,
                result,
            });
        }
        BackendCommand::KnownHostsStatus => {
            let status = client.known_hosts_status().await;
            let result = match status {
                KnownHostsStatusRecord::Available => Ok("available".to_string()),
                KnownHostsStatusRecord::Unavailable { reason } => {
                    Err(DockBridgeError::Other { message: reason })
                }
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
            let result = client.known_hosts_remove(host, port).await;
            let _ = events.send(UiEvent::KnownHostsActionFinished {
                action: KnownHostsAction::Remove,
                result,
            });
        }
        BackendCommand::KnownHostsReset { backup } => {
            let result = client.known_hosts_reset(backup).await.map(|_| false);
            let _ = events.send(UiEvent::KnownHostsActionFinished {
                action: KnownHostsAction::Reset,
                result,
            });
        }
        BackendCommand::KnownHostsRepairPermissions => {
            let result = client.known_hosts_repair_permissions().await.map(|_| false);
            let _ = events.send(UiEvent::KnownHostsActionFinished {
                action: KnownHostsAction::RepairPermissions,
                result,
            });
        }
    }
}
