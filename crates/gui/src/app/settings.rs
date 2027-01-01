use super::DockBridgeApp;
use crate::backend::BackendCommand;
use crate::data;
use crate::data::OverwritePreference;
use crate::platform;

impl DockBridgeApp {
    pub(super) fn persist_settings(&mut self) {
        if let Err(error) = data::save_settings(&self.settings) {
            self.action_error = Some(format!("設定を保存できません: {error}"));
        }
    }

    pub(super) fn draw_settings_window(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            return;
        }
        if self.settings_draft.is_none() {
            self.settings_draft = Some(self.settings.clone());
        }
        let Some(mut draft) = self.settings_draft.take() else {
            return;
        };
        let mut open = self.show_settings;
        let mut save = false;
        egui::Window::new("Settings")
            .collapsible(false)
            .resizable(true)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.heading("接続");
                    ui.horizontal(|ui| {
                        ui.label("connection timeout (秒)");
                        ui.add(
                            egui::DragValue::new(&mut draft.connection_timeout_secs)
                                .range(1..=3_600),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label("health check interval (秒)");
                        ui.add(
                            egui::DragValue::new(&mut draft.session_health_check_interval_secs)
                                .range(1..=3_600),
                        );
                    });
                    ui.horizontal(|ui| {
                        let mut enabled = draft.ssh_inactivity_timeout_secs.is_some();
                        if ui
                            .checkbox(&mut enabled, "SSH inactivity timeout")
                            .changed()
                        {
                            draft.ssh_inactivity_timeout_secs = enabled.then_some(600);
                        }
                        if enabled {
                            let mut value = draft.ssh_inactivity_timeout_secs.unwrap_or(600);
                            if ui
                                .add(egui::DragValue::new(&mut value).range(1..=86_400))
                                .changed()
                            {
                                draft.ssh_inactivity_timeout_secs = Some(value);
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("keepalive interval (秒)");
                        ui.add(
                            egui::DragValue::new(&mut draft.ssh_keepalive_interval_secs)
                                .range(0..=3_600),
                        );
                    });
                    ui.separator();
                    ui.heading("転送");
                    ui.horizontal(|ui| {
                        ui.label("retry count");
                        ui.add(egui::DragValue::new(&mut draft.transfer_retry_count).range(0..=10));
                    });
                    ui.horizontal(|ui| {
                        ui.label("chunk size bytes");
                        ui.add(
                            egui::DragValue::new(&mut draft.transfer_chunk_size_bytes)
                                .range(4_096..=8_388_608),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label("download pipeline depth");
                        ui.add(
                            egui::DragValue::new(&mut draft.transfer_download_pipeline_depth)
                                .range(1..=256),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label("upload pipeline depth");
                        ui.add(
                            egui::DragValue::new(&mut draft.transfer_upload_pipeline_depth)
                                .range(1..=256),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label("file parallelism");
                        ui.add(
                            egui::DragValue::new(&mut draft.transfer_file_parallelism).range(1..=4),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label("overwrite policy");
                        egui::ComboBox::from_id_salt("overwrite_policy")
                            .selected_text(match draft.transfer_overwrite_policy {
                                OverwritePreference::Ask => "Ask",
                                OverwritePreference::Replace => "Replace",
                                OverwritePreference::FailIfExists => "Fail if exists",
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut draft.transfer_overwrite_policy,
                                    OverwritePreference::Ask,
                                    "Ask",
                                );
                                ui.selectable_value(
                                    &mut draft.transfer_overwrite_policy,
                                    OverwritePreference::Replace,
                                    "Replace",
                                );
                                ui.selectable_value(
                                    &mut draft.transfer_overwrite_policy,
                                    OverwritePreference::FailIfExists,
                                    "Fail if exists",
                                );
                            });
                    });
                    ui.checkbox(&mut draft.notify_when_transfers_finish, "転送完了時に通知");
                    ui.checkbox(&mut draft.play_transfer_notification_sound, "通知音を再生");
                    ui.separator();
                    ui.heading("表示・パス");
                    ui.checkbox(&mut draft.show_hidden_files, "hidden filesを表示");
                    ui.horizontal(|ui| {
                        ui.label("default local path");
                        ui.text_edit_singleline(&mut draft.default_local_path);
                        if ui.button("Browse").clicked() {
                            if let Some(path) = rfd::FileDialog::new().pick_folder() {
                                draft.default_local_path = path.display().to_string();
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("OpenSSH known_hosts");
                        ui.text_edit_singleline(&mut draft.openssh_known_hosts_path);
                        if ui.button("Browse").clicked() {
                            if let Some(path) = rfd::FileDialog::new().pick_file() {
                                draft.openssh_known_hosts_path = path.display().to_string();
                            }
                        }
                    });
                    ui.checkbox(
                        &mut draft.merge_openssh_known_hosts_on_connect,
                        "接続時にOpenSSH known_hostsをmerge",
                    );
                    ui.checkbox(&mut draft.known_hosts_strict_mode, "strict host key mode");
                    ui.checkbox(
                        &mut draft.fail_connect_on_openssh_merge_error,
                        "merge失敗時は接続しない",
                    );
                    ui.separator();
                    ui.heading("OS integration");
                    if ui.button("sftp:// URL handlerとして登録").clicked() {
                        match platform::register_sftp_url_handler() {
                            Ok(message) => self.action_message = Some(message),
                            Err(error) => self.action_error = Some(error),
                        }
                    }
                    ui.small("外部applicationからsftp:// URLを開けるようにOSへ登録します。");
                    ui.separator();
                    ui.heading("directory walk limits");
                    ui.horizontal(|ui| {
                        ui.label("max files");
                        ui.add(
                            egui::DragValue::new(&mut draft.directory_walk_max_files)
                                .range(1..=10_000_000),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label("max depth");
                        ui.add(
                            egui::DragValue::new(&mut draft.directory_walk_max_depth)
                                .range(1..=1_024),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label("max total bytes");
                        ui.add(
                            egui::DragValue::new(&mut draft.directory_walk_max_total_bytes)
                                .range(1..=u64::MAX),
                        );
                    });
                });
                ui.horizontal(|ui| {
                    if ui.button("Save").clicked() {
                        save = true;
                    }
                    if ui.button("Cancel").clicked() {
                        open = false;
                    }
                });
            });
        if save {
            self.settings = draft.normalized();
            self.persist_settings();
            if self.sessions.is_empty() {
                if let Ok(known_hosts) = data::known_hosts_path() {
                    self.backend_ready = false;
                    self.backend.send(BackendCommand::Initialize {
                        settings: Box::new(self.settings.clone()),
                        known_hosts_path: known_hosts.display().to_string(),
                    });
                }
            } else {
                self.action_message = Some(
                    "新しい設定は既存session切断後のclient再初期化で完全に適用されます".to_string(),
                );
            }
            self.show_settings = false;
        } else {
            self.settings_draft = Some(draft);
            self.show_settings = open;
        }
    }

    pub(super) fn draw_known_hosts_window(&mut self, ctx: &egui::Context) {
        if !self.show_known_hosts {
            return;
        }
        let mut open = true;
        let mut remove_entry = None;
        let mut reset = false;
        let mut repair = false;
        egui::Window::new("Known Hosts")
            .resizable(true)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(format!(
                        "status: {}",
                        self.known_hosts_status
                            .clone()
                            .unwrap_or_else(|| "unknown".to_string())
                    ));
                    if ui.button("Refresh").clicked() {
                        self.backend.send(BackendCommand::KnownHostsStatus);
                        self.backend.send(BackendCommand::KnownHostsEntries);
                    }
                    if ui.button("Repair permissions").clicked() {
                        repair = true;
                    }
                    if ui.button("Reset (backup)").clicked() {
                        reset = true;
                    }
                    if ui.button("Close").clicked() {
                        open = false;
                    }
                });
                ui.separator();
                egui::ScrollArea::vertical().show(ui, |ui| {
                    for entry in self.known_hosts_entries.clone() {
                        ui.horizontal(|ui| {
                            ui.label(format!("{}:{} {}", entry.host, entry.port, entry.algorithm));
                            ui.label(entry.fingerprint_sha256.clone());
                            if ui.small_button("remove").clicked() {
                                remove_entry = Some((entry.host.clone(), entry.port));
                            }
                        });
                    }
                });
            });
        if let Some((host, port)) = remove_entry {
            self.backend
                .send(BackendCommand::KnownHostsRemove { host, port });
        }
        if reset {
            self.backend
                .send(BackendCommand::KnownHostsReset { backup: true });
        }
        if repair {
            self.backend
                .send(BackendCommand::KnownHostsRepairPermissions);
        }
        self.show_known_hosts = open;
    }
}
