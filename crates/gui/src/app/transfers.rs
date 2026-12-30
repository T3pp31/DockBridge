use super::panes::file_item_visible;
use super::{DockBridgeApp, PendingOverwrite};
use crate::backend::{
    BackendCommand, TransferDirectionItem, TransferOverwritePolicy, TransferStatusItem,
    TransferTaskItem,
};
use crate::data::OverwritePreference;
use crate::platform;
use std::path::Path;

pub(super) fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

pub(super) fn format_time(seconds: Option<u64>) -> String {
    let Some(seconds) = seconds else {
        return "-".to_string();
    };
    let Ok(time) = time::OffsetDateTime::from_unix_timestamp(seconds as i64) else {
        return "-".to_string();
    };
    time.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| seconds.to_string())
}

pub(super) fn ellipsize_middle(text: &str, max_chars: usize) -> String {
    let char_count = text.chars().count();
    if char_count <= max_chars {
        return text.to_string();
    }
    if max_chars <= 1 {
        return "…".to_string();
    }
    let prefix_chars = (max_chars - 1) / 2;
    let suffix_chars = max_chars - 1 - prefix_chars;
    let mut shortened = text.chars().take(prefix_chars).collect::<String>();
    shortened.push('…');
    shortened.extend(text.chars().skip(char_count - suffix_chars));
    shortened
}

impl DockBridgeApp {
    pub(super) fn overwrite_policy(&self, replace_confirmed: bool) -> TransferOverwritePolicy {
        match self.settings.transfer_overwrite_policy {
            OverwritePreference::Replace => TransferOverwritePolicy::Replace,
            OverwritePreference::Ask if replace_confirmed => TransferOverwritePolicy::Replace,
            OverwritePreference::Ask | OverwritePreference::FailIfExists => {
                TransferOverwritePolicy::FailIfExists
            }
        }
    }

    pub(super) fn enqueue_transfer(&mut self, pending: PendingOverwrite, replace_confirmed: bool) {
        let rust_id = pending.session_id;
        let policy = self.overwrite_policy(replace_confirmed);
        match pending.direction {
            TransferDirectionItem::Upload => self.backend.send(BackendCommand::UploadEntry {
                session_id: rust_id,
                local_path: pending.source_path,
                remote_directory: pending.destination_directory,
                overwrite_policy: policy,
            }),
            TransferDirectionItem::Download => self.backend.send(BackendCommand::DownloadEntry {
                session_id: rust_id,
                remote_path: pending.source_path,
                local_directory: pending.destination_directory,
                overwrite_policy: policy,
            }),
        }
    }

    fn request_remote_existence_check(&mut self, pending: PendingOverwrite) {
        let check_id = self.next_remote_existence_check;
        self.next_remote_existence_check += 1;
        let session_id = pending.session_id;
        let path = pending.destination_label.clone();
        self.remote_existence_checks.insert(check_id, pending);
        self.backend.send(BackendCommand::RemotePathExists {
            check_id,
            session_id,
            path,
        });
    }

    pub(super) fn request_transfer(&mut self, pending: PendingOverwrite) {
        match self.settings.transfer_overwrite_policy {
            OverwritePreference::Ask => match pending.direction {
                TransferDirectionItem::Upload => self.request_remote_existence_check(pending),
                TransferDirectionItem::Download
                    if std::fs::symlink_metadata(&pending.destination_label).is_ok() =>
                {
                    self.pending_overwrites.push_back(pending);
                }
                TransferDirectionItem::Download => self.enqueue_transfer(pending, false),
            },
            OverwritePreference::Replace => self.enqueue_transfer(pending, true),
            OverwritePreference::FailIfExists => self.enqueue_transfer(pending, false),
        }
    }

    pub(super) fn upload_selected(&mut self) {
        let Some(session) = self.active_session() else {
            self.action_error = Some("接続中のセッションがありません".to_string());
            return;
        };
        let Some(rust_id) = session.rust_id else {
            return;
        };
        let remote_dir = session.remote_path.clone();
        let filter = self.local.filter.to_lowercase();
        let show_hidden = self.settings.show_hidden_files;
        let selected: Vec<String> = self
            .local
            .entries
            .iter()
            .filter(|item| {
                self.local.selected.contains(&item.path)
                    && file_item_visible(&item.name, show_hidden, &filter)
            })
            .map(|item| item.path.clone())
            .collect();
        for path in selected {
            let name = Path::new(&path)
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| path.clone());
            self.request_transfer(PendingOverwrite {
                session_id: rust_id,
                direction: TransferDirectionItem::Upload,
                source_path: path,
                destination_directory: remote_dir.clone(),
                destination_label: Self::join_remote(&remote_dir, &name),
            });
        }
    }

    pub(super) fn download_selected(&mut self) {
        let Some(session) = self.active_session() else {
            self.action_error = Some("接続中のセッションがありません".to_string());
            return;
        };
        let Some(rust_id) = session.rust_id else {
            return;
        };
        let local_dir = self.local.current_path.clone();
        let filter = session.remote_filter.to_lowercase();
        let selected: Vec<String> = session
            .remote_entries
            .iter()
            .filter(|item| {
                session.selected_remote.contains(&item.path)
                    && file_item_visible(&item.name, session.show_hidden, &filter)
            })
            .map(|item| item.path.clone())
            .collect();
        for path in selected {
            let name = Self::remote_basename(&path);
            self.request_transfer(PendingOverwrite {
                session_id: rust_id,
                direction: TransferDirectionItem::Download,
                source_path: path,
                destination_directory: local_dir.clone(),
                destination_label: Path::new(&local_dir).join(name).display().to_string(),
            });
        }
    }

    pub(super) fn handle_transfer_queue(&mut self, queue: Vec<TransferTaskItem>) {
        let active_now = queue.iter().any(|task| {
            matches!(
                task.status,
                TransferStatusItem::Pending | TransferStatusItem::InProgress
            )
        });
        if self.had_active_transfers && !active_now && self.settings.notify_when_transfers_finish {
            let completed = queue
                .iter()
                .filter(|task| matches!(task.status, TransferStatusItem::Completed))
                .count();
            let failed = queue
                .iter()
                .filter(|task| matches!(task.status, TransferStatusItem::Failed { .. }))
                .count();
            if completed + failed > 0 {
                platform::notify_transfer_finished(
                    completed,
                    failed,
                    self.settings.play_transfer_notification_sound,
                );
            }
        }
        let newly_completed = queue.iter().any(|task| {
            matches!(task.status, TransferStatusItem::Completed)
                && !self.transfers.iter().any(|previous| {
                    previous.id == task.id
                        && matches!(previous.status, TransferStatusItem::Completed)
                })
        });
        let finished_batch = (self.had_active_transfers && !active_now) || newly_completed;
        self.had_active_transfers = active_now;
        self.transfers = queue;
        self.update_remote_edits_from_transfers();
        if finished_batch {
            self.reload_local();
            self.refresh_remote();
        }
    }

    pub(super) fn draw_transfer_panel(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("transfer_queue").show(ctx, |ui| {
            ui.horizontal(|ui| {
                let label = if self.transfer_queue_expanded {
                    "転送キュー ▼"
                } else {
                    "転送キュー ▶"
                };
                if ui.button(label).clicked() {
                    self.transfer_queue_expanded = !self.transfer_queue_expanded;
                }
                let active = self
                    .transfers
                    .iter()
                    .filter(|task| {
                        matches!(
                            task.status,
                            TransferStatusItem::Pending | TransferStatusItem::InProgress
                        )
                    })
                    .count();
                ui.label(format!("{active} active / {} total", self.transfers.len()));
                ui.checkbox(&mut self.filter_transfer_session_only, "active sessionのみ");
                if ui.button("完了済みをクリア").clicked() {
                    self.backend.send(BackendCommand::ClearCompletedTransfers);
                }
                if ui.button("すべてクリア").clicked() {
                    self.backend.send(BackendCommand::ClearAllTransfers);
                }
            });
            if !self.transfer_queue_expanded {
                return;
            }
            let active_endpoint = self
                .active_session()
                .and_then(|session| session.endpoint.clone());
            let tasks: Vec<TransferTaskItem> = self
                .transfers
                .iter()
                .filter(|task| {
                    !self.filter_transfer_session_only
                        || active_endpoint
                            .as_ref()
                            .is_none_or(|endpoint| *endpoint == task.endpoint)
                })
                .cloned()
                .collect();
            egui::ScrollArea::vertical()
                .max_height(180.0)
                .show(ui, |ui| {
                    for task in tasks {
                        ui.horizontal(|ui| {
                            let direction = match task.direction {
                                TransferDirectionItem::Upload => "↑",
                                TransferDirectionItem::Download => "↓",
                            };
                            ui.label(direction);
                            ui.label(match task.direction {
                                TransferDirectionItem::Upload => {
                                    format!("{} → {}", task.local_path, task.remote_path)
                                }
                                TransferDirectionItem::Download => {
                                    format!("{} → {}", task.remote_path, task.local_path)
                                }
                            });
                            ui.separator();
                            let (status, progress) = match &task.status {
                                TransferStatusItem::Pending => ("pending".to_string(), 0.0),
                                TransferStatusItem::InProgress => (
                                    format!(
                                        "{} / {}",
                                        format_bytes(task.bytes_transferred),
                                        format_bytes(task.total_bytes)
                                    ),
                                    if task.total_bytes == 0 {
                                        0.0
                                    } else {
                                        task.bytes_transferred as f32 / task.total_bytes as f32
                                    },
                                ),
                                TransferStatusItem::Completed => ("completed".to_string(), 1.0),
                                TransferStatusItem::Failed { message } => {
                                    (format!("failed: {message}"), 1.0)
                                }
                                TransferStatusItem::Cancelled => ("cancelled".to_string(), 1.0),
                            };
                            ui.add(
                                egui::ProgressBar::new(progress.clamp(0.0, 1.0))
                                    .desired_width(120.0),
                            );
                            ui.label(status);
                            if matches!(
                                task.status,
                                TransferStatusItem::Pending | TransferStatusItem::InProgress
                            ) && ui.small_button("cancel").clicked()
                            {
                                self.backend
                                    .send(BackendCommand::CancelTransfer { task_id: task.id });
                            }
                            if matches!(task.status, TransferStatusItem::Failed { .. }) {
                                if let Some(rust_id) = self
                                    .connected_session_for_endpoint(&task.endpoint)
                                    .and_then(|session| session.rust_id)
                                {
                                    if ui.small_button("retry").clicked() {
                                        self.backend.send(BackendCommand::RetryTransfer {
                                            session_id: rust_id,
                                            task_id: task.id,
                                        });
                                    }
                                } else {
                                    ui.small("再接続後にretry可能");
                                }
                            }
                        });
                    }
                });
        });
    }
    pub(super) fn draw_overwrite_window(&mut self, ctx: &egui::Context) {
        let Some(pending) = self.pending_overwrites.front().cloned() else {
            return;
        };
        let origin = self.session_origin_label(pending.session_id);
        let mut open = true;
        let mut replace = false;
        egui::Window::new("既存ファイルを置き換えますか？")
            .collapsible(false)
            .show(ctx, |ui| {
                ui.label("転送先に同名の項目がある可能性があります。置き換えますか？");
                ui.label(format!("接続: {origin}"));
                ui.label(&pending.destination_label);
                ui.horizontal(|ui| {
                    if ui.button("既存を保持").clicked() {
                        open = false;
                    }
                    if ui.button("Replace").clicked() {
                        replace = true;
                    }
                });
            });
        if replace {
            self.pending_overwrites.pop_front();
            self.enqueue_transfer(pending, true);
        } else if !open {
            self.pending_overwrites.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn middle_ellipsis_preserves_unicode_boundaries() {
        assert_eq!(ellipsize_middle("short", 10), "short");
        let long = "averylongprefix-日本語の長いディレクトリ名-with-a-long-suffix";
        let shortened = ellipsize_middle(long, 20);
        assert_eq!(shortened.chars().count(), 20);
        assert!(shortened.contains('…'));
    }
}
