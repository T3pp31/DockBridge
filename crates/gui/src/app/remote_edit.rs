use super::platform_events::watch_remote_edit_file;
use super::{DockBridgeApp, RemoteEditState};
use crate::backend::{
    BackendCommand, TransferDirectionItem, TransferOverwritePolicy, TransferStatusItem,
};
use crate::data;
use crate::platform;
use crate::platform::RemoteEditWatchEvent;
use std::path::Path;
use uuid::Uuid;

impl DockBridgeApp {
    pub(super) fn start_remote_edit(&mut self, remote_path: String) {
        let Some(session) = self.active_session() else {
            self.action_error = Some("接続中のセッションがありません".to_string());
            return;
        };
        let Some(rust_id) = session.rust_id else {
            return;
        };
        let Ok(root) = data::remote_edit_root() else {
            self.action_error = Some("remote edit directoryを準備できません".to_string());
            return;
        };
        let id = Uuid::new_v4();
        let dir = root.join(id.to_string());
        if let Err(error) = std::fs::create_dir_all(&dir) {
            self.action_error = Some(format!("remote edit directoryを作成できません: {error}"));
            return;
        }
        let basename = Self::remote_basename(&remote_path);
        let local_path = dir.join(&basename);
        let remote_directory = Self::remote_dirname(&remote_path);
        self.remote_edits.insert(
            id,
            RemoteEditState {
                id,
                session_id: rust_id,
                remote_path: remote_path.clone(),
                remote_directory,
                local_path,
                watcher: None,
                hash: None,
                upload_hash: None,
                upload_min_task_id: None,
                dirty_while_uploading: false,
                status: "downloading".to_string(),
                downloading: true,
                uploading: false,
                error: None,
            },
        );
        self.backend.send(BackendCommand::DownloadEntry {
            session_id: rust_id,
            remote_path,
            local_directory: dir.display().to_string(),
            overwrite_policy: TransferOverwritePolicy::Replace,
        });
    }

    pub(super) fn update_remote_edits_from_transfers(&mut self) {
        let mut to_open = Vec::new();
        let mut upload_again = Vec::new();
        let mut metadata_updates = Vec::new();
        for edit in self.remote_edits.values_mut() {
            if edit.downloading {
                if let Some(task) = self.transfers.iter().find(|task| {
                    task.direction == TransferDirectionItem::Download
                        && task.remote_path == edit.remote_path
                        && matches!(
                            task.status,
                            TransferStatusItem::Completed
                                | TransferStatusItem::Failed { .. }
                                | TransferStatusItem::Cancelled
                        )
                }) {
                    edit.downloading = false;
                    match &task.status {
                        TransferStatusItem::Completed => {
                            edit.status = "downloaded".to_string();
                            to_open.push(edit.id);
                        }
                        TransferStatusItem::Failed { message } => {
                            edit.status = "error".to_string();
                            edit.error = Some(message.clone());
                        }
                        TransferStatusItem::Cancelled => {
                            edit.status = "cancelled".to_string();
                        }
                        _ => {}
                    }
                }
            }
            if edit.uploading {
                if let Some(task) = self.transfers.iter().find(|task| {
                    task.direction == TransferDirectionItem::Upload
                        && task.local_path == edit.local_path.display().to_string()
                        && edit
                            .upload_min_task_id
                            .is_none_or(|minimum| task.id >= minimum)
                        && matches!(
                            task.status,
                            TransferStatusItem::Completed
                                | TransferStatusItem::Failed { .. }
                                | TransferStatusItem::Cancelled
                        )
                }) {
                    edit.uploading = false;
                    match &task.status {
                        TransferStatusItem::Completed => {
                            let uploaded_hash = edit.upload_hash.take();
                            if edit.dirty_while_uploading {
                                edit.hash = uploaded_hash;
                                edit.dirty_while_uploading = false;
                                upload_again.push(edit.id);
                            } else {
                                edit.hash = uploaded_hash;
                                edit.status = "watching".to_string();
                                metadata_updates.push(edit.id);
                            }
                        }
                        TransferStatusItem::Failed { message } => {
                            edit.upload_hash = None;
                            edit.upload_min_task_id = None;
                            edit.dirty_while_uploading = false;
                            edit.status = "error".to_string();
                            edit.error = Some(message.clone());
                        }
                        TransferStatusItem::Cancelled => {
                            edit.upload_hash = None;
                            edit.upload_min_task_id = None;
                            edit.dirty_while_uploading = false;
                            edit.status = "cancelled".to_string();
                        }
                        _ => {}
                    }
                }
            }
        }
        for id in to_open {
            self.finish_remote_edit_download(id);
        }
        for id in metadata_updates {
            self.write_remote_edit_sidecar(id);
        }
        for id in upload_again {
            self.begin_remote_edit_upload(id);
        }
    }

    fn finish_remote_edit_download(&mut self, id: Uuid) {
        let Some(edit) = self.remote_edits.get_mut(&id) else {
            return;
        };
        if !edit.local_path.exists() {
            edit.error = Some("downloadされた一時ファイルが見つかりません".to_string());
            edit.status = "error".to_string();
            return;
        }
        match platform::sha256_file(&edit.local_path) {
            Ok(hash) => edit.hash = Some(hash),
            Err(error) => {
                edit.error = Some(error);
                edit.status = "error".to_string();
                return;
            }
        }
        let id = edit.id;
        let _ = edit;
        self.write_remote_edit_sidecar(id);
        let Some(edit) = self.remote_edits.get_mut(&id) else {
            return;
        };
        match watch_remote_edit_file(edit.local_path.clone(), self.event_sender.clone()) {
            Ok(watcher) => {
                edit.watcher = Some(watcher);
                edit.status = "watching".to_string();
                if let Err(error) = platform::open_remote_edit_path(&edit.local_path) {
                    edit.error = Some(format!("外部アプリで開けません: {error}"));
                }
            }
            Err(error) => {
                edit.error = Some(error);
                edit.status = "error".to_string();
            }
        }
    }

    fn write_remote_edit_sidecar(&mut self, id: Uuid) {
        let Some(edit) = self.remote_edits.get(&id) else {
            return;
        };
        let Some(hash) = edit.hash.clone() else {
            return;
        };
        let Some(file_name) = edit
            .local_path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
        else {
            return;
        };
        let directory = edit.local_path.parent().map(Path::to_path_buf);
        let Some(directory) = directory else {
            return;
        };
        let metadata = data::RemoteEditMetadata {
            remote_path: edit.remote_path.clone(),
            file_name,
            sha256: hash,
        };
        if let Err(error) = data::write_remote_edit_metadata(&directory, &metadata) {
            self.action_error = Some(format!("remote edit metadataを保存できません: {error}"));
        }
    }

    fn begin_remote_edit_upload(&mut self, id: Uuid) -> bool {
        let upload_min_task_id = self.transfers.iter().map(|task| task.id).max().unwrap_or(0) + 1;
        let mut upload = None;
        if let Some(edit) = self.remote_edits.get_mut(&id) {
            if edit.uploading || edit.downloading {
                return false;
            }
            let Ok(hash) = platform::sha256_file(&edit.local_path) else {
                return false;
            };
            if edit.hash.as_deref() == Some(hash.as_str()) {
                edit.status = "watching".to_string();
                return false;
            }
            edit.upload_hash = Some(hash);
            edit.upload_min_task_id = Some(upload_min_task_id);
            edit.dirty_while_uploading = false;
            edit.uploading = true;
            edit.status = "uploading".to_string();
            upload = Some((
                edit.session_id,
                edit.local_path.clone(),
                edit.remote_directory.clone(),
            ));
        }
        if let Some((session_id, local_path, remote_directory)) = upload {
            self.backend.send(BackendCommand::UploadEntry {
                session_id,
                local_path: local_path.display().to_string(),
                remote_directory,
                overwrite_policy: TransferOverwritePolicy::Replace,
            });
            true
        } else {
            false
        }
    }

    pub(super) fn handle_remote_edit_watch(&mut self, event: RemoteEditWatchEvent) {
        match event {
            RemoteEditWatchEvent::Changed(path) => {
                let mut begin_upload = None;
                for edit in self.remote_edits.values_mut() {
                    if edit.local_path.display().to_string() != path || edit.downloading {
                        continue;
                    }
                    let Ok(hash) = platform::sha256_file(&edit.local_path) else {
                        continue;
                    };
                    if edit.uploading {
                        if edit.upload_hash.as_deref() != Some(hash.as_str()) {
                            edit.dirty_while_uploading = true;
                        }
                    } else if edit.hash.as_deref() != Some(hash.as_str()) {
                        begin_upload = Some(edit.id);
                    }
                }
                if let Some(id) = begin_upload {
                    self.begin_remote_edit_upload(id);
                }
            }
            RemoteEditWatchEvent::Error(error) => {
                self.action_error = Some(format!("remote edit watcher: {error}"));
            }
        }
    }

    pub(super) fn stop_remote_edit(&mut self, id: Uuid) {
        if let Some(mut edit) = self.remote_edits.remove(&id) {
            if let Some(watcher) = edit.watcher.take() {
                watcher.stop();
            }
            let clean = !edit.downloading
                && !edit.uploading
                && edit.hash.as_ref().is_some_and(|synced| {
                    platform::sha256_file(&edit.local_path)
                        .map(|current| current == *synced)
                        .unwrap_or(false)
                });
            if clean {
                if let Some(directory) = edit.local_path.parent() {
                    if let Err(error) = std::fs::remove_dir_all(directory) {
                        self.action_error =
                            Some(format!("remote edit一時directoryを削除できません: {error}"));
                    }
                }
            } else {
                self.action_message = Some(format!(
                    "未同期のremote edit一時ファイルを保持しました: {}",
                    edit.local_path.display()
                ));
            }
        }
    }

    pub(super) fn stop_all_remote_edits(&mut self) {
        let ids: Vec<Uuid> = self.remote_edits.keys().copied().collect();
        for id in ids {
            self.stop_remote_edit(id);
        }
    }
}
