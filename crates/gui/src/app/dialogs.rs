use super::platform_events::spawn_local_operation;
use super::{zeroizing_into_string, DockBridgeApp};
use crate::backend::BackendCommand;
use crate::data::{validate_entry_name, ConnectionProfileData};
use crate::platform::LocalOperation;
use egui::{Color32, TextEdit};
use std::path::{Path, PathBuf};

impl DockBridgeApp {
    pub(super) fn draw_windows(&mut self, ctx: &egui::Context) {
        self.draw_profile_form_window(ctx);
        self.draw_connect_gate_window(ctx);
        self.draw_host_key_window(ctx);
        self.draw_kbd_window(ctx);
        self.draw_overwrite_window(ctx);
        self.draw_settings_window(ctx);
        self.draw_known_hosts_window(ctx);
        self.draw_go_to_windows(ctx);
        self.draw_rename_window(ctx);
        self.draw_mkdir_window(ctx);
        self.draw_chmod_window(ctx);
        self.draw_delete_windows(ctx);
        self.draw_info_window(ctx);
        self.draw_external_sftp_window(ctx);
        self.draw_update_windows(ctx);
    }

    fn draw_host_key_window(&mut self, ctx: &egui::Context) {
        let Some(mut prompt) = self.host_key_prompt.take() else {
            return;
        };
        let open = true;
        let mut answer = None;
        egui::Window::new("ホストキーを確認")
            .collapsible(false)
            .show(ctx, |ui| {
                if let Some(expected) = &prompt.expected {
                    ui.colored_label(Color32::LIGHT_RED, "保存済みホストキーと一致しません。中間者攻撃またはサーバー再構築の可能性があります。");
                    ui.label(format!("expected: {expected}"));
                } else {
                    ui.label("このホストはまだtrustされていません。fingerprintを確認してください。");
                }
                ui.label(format!("host: {}:{}", prompt.host, prompt.port));
                ui.label(format!("SHA256: {}", prompt.fingerprint));
                ui.horizontal(|ui| {
                    if ui.button("Trust").clicked() {
                        answer = Some(true);
                    }
                    if ui.button("Reject").clicked() {
                        answer = Some(false);
                    }
                });
            });
        if let Some(accepted) = answer {
            if let Some(responder) = prompt.responder.take() {
                let _ = responder.send(accepted);
            }
        } else if open {
            self.host_key_prompt = Some(prompt);
        }
    }

    fn draw_kbd_window(&mut self, ctx: &egui::Context) {
        let Some(mut prompt) = self.kbd_prompt.take() else {
            return;
        };
        let open = true;
        let mut answer = None;
        egui::Window::new("SSH認証チャレンジ")
            .collapsible(false)
            .show(ctx, |ui| {
                if !prompt.name.is_empty() {
                    ui.label(&prompt.name);
                }
                if !prompt.instructions.is_empty() {
                    ui.label(&prompt.instructions);
                }
                for (index, (text, echo)) in prompt.prompts.iter().enumerate() {
                    ui.label(text);
                    let answer_edit = &mut prompt.answers[index];
                    if *echo {
                        ui.text_edit_singleline(&mut **answer_edit);
                    } else {
                        ui.add(TextEdit::singleline(&mut **answer_edit).password(true));
                    }
                }
                ui.horizontal(|ui| {
                    if ui.button("送信").clicked() {
                        answer = Some(
                            prompt
                                .answers
                                .drain(..)
                                .map(zeroizing_into_string)
                                .map(Some)
                                .collect::<Vec<_>>(),
                        );
                    }
                    if ui.button("Cancel").clicked() {
                        answer = Some(vec![None; prompt.answers.len()]);
                    }
                });
            });
        if let Some(answers) = answer {
            if let Some(responder) = prompt.responder.take() {
                let _ = responder.send(answers);
            }
        } else if open {
            self.kbd_prompt = Some(prompt);
        }
    }

    fn draw_go_to_windows(&mut self, ctx: &egui::Context) {
        if self.show_go_to_local {
            let mut open = true;
            let mut jump = false;
            egui::Window::new("Local pathへ移動")
                .collapsible(false)
                .show(ctx, |ui| {
                    ui.text_edit_singleline(&mut self.go_to_input);
                    ui.horizontal(|ui| {
                        if ui.button("Go").clicked() {
                            jump = true;
                        }
                        if ui.button("Cancel").clicked() {
                            open = false;
                        }
                    });
                });
            if jump {
                let expanded = dockbridge_core::expand_tilde(Path::new(&self.go_to_input))
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|_| self.go_to_input.clone());
                if Path::new(&expanded).is_dir() {
                    self.navigate_local(expanded);
                    self.show_go_to_local = false;
                } else {
                    self.action_error = Some("local pathはディレクトリではありません".to_string());
                    self.show_go_to_local = false;
                }
            } else {
                self.show_go_to_local = open;
            }
        }
        if self.show_go_to_remote {
            let mut open = true;
            let mut jump = false;
            egui::Window::new("Remote pathへ移動")
                .collapsible(false)
                .show(ctx, |ui| {
                    ui.text_edit_singleline(&mut self.go_to_input);
                    ui.horizontal(|ui| {
                        if ui.button("Go").clicked() {
                            jump = true;
                        }
                        if ui.button("Cancel").clicked() {
                            open = false;
                        }
                    });
                });
            if jump {
                match dockbridge_core::normalize_remote_path(&self.go_to_input) {
                    Ok(path) => self.navigate_remote(path),
                    Err(error) => self.action_error = Some(error.to_string()),
                }
                self.show_go_to_remote = false;
            } else {
                self.show_go_to_remote = open;
            }
        }
    }

    fn draw_rename_window(&mut self, ctx: &egui::Context) {
        let Some(mut target) = self.rename_target.take() else {
            return;
        };
        let mut open = true;
        let mut apply = false;
        egui::Window::new("Rename")
            .collapsible(false)
            .default_width(360.0)
            .show(ctx, |ui| {
                ui.label(&target.path);
                ui.text_edit_singleline(&mut target.name);
                ui.horizontal(|ui| {
                    if ui.button("Rename").clicked() {
                        apply = true;
                    }
                    if ui.button("Cancel").clicked() {
                        open = false;
                    }
                });
            });
        if apply {
            match validate_entry_name(&target.name) {
                Ok(()) => {
                    if target.is_local {
                        let source = PathBuf::from(&target.path);
                        let destination = source
                            .parent()
                            .unwrap_or_else(|| Path::new("."))
                            .join(&target.name);
                        spawn_local_operation(
                            LocalOperation::Rename,
                            source,
                            Some(destination),
                            self.event_sender.clone(),
                        );
                    } else if let Some(rust_id) = target.session_id {
                        let parent = Self::remote_dirname(&target.path);
                        self.backend.send(BackendCommand::RenameNoOverwrite {
                            session_id: rust_id,
                            from: target.path.clone(),
                            to: Self::join_remote(&parent, &target.name),
                        });
                    }
                }
                Err(error) => self.action_error = Some(error),
            }
        } else if open {
            self.rename_target = Some(target);
        }
    }

    fn draw_mkdir_window(&mut self, ctx: &egui::Context) {
        let Some(mut target) = self.mkdir_target.take() else {
            return;
        };
        let mut open = true;
        let mut apply = false;
        egui::Window::new("New Folder")
            .collapsible(false)
            .default_width(300.0)
            .show(ctx, |ui| {
                ui.label("folder name");
                ui.text_edit_singleline(&mut target.name);
                ui.horizontal(|ui| {
                    if ui.button("Create").clicked() {
                        apply = true;
                    }
                    if ui.button("Cancel").clicked() {
                        open = false;
                    }
                });
            });
        if apply {
            match validate_entry_name(&target.name) {
                Ok(()) => {
                    if target.is_local {
                        let path = Path::new(&self.local.current_path).join(&target.name);
                        spawn_local_operation(
                            LocalOperation::CreateDirectory,
                            path,
                            None,
                            self.event_sender.clone(),
                        );
                    } else if let (Some(rust_id), Some(directory)) =
                        (target.session_id, target.remote_directory.as_ref())
                    {
                        self.backend.send(BackendCommand::CreateDirectory {
                            session_id: rust_id,
                            remote_path: Self::join_remote(directory, &target.name),
                        });
                    }
                }
                Err(error) => self.action_error = Some(error),
            }
        } else if open {
            self.mkdir_target = Some(target);
        }
    }

    fn draw_chmod_window(&mut self, ctx: &egui::Context) {
        let Some(mut target) = self.chmod_target.take() else {
            return;
        };
        let mut open = true;
        let mut apply = false;
        egui::Window::new("Permissions")
            .collapsible(false)
            .default_width(360.0)
            .show(ctx, |ui| {
                ui.label(&target.path);
                ui.label("octal mode");
                ui.text_edit_singleline(&mut target.mode_text);
                ui.horizontal(|ui| {
                    if ui.button("Apply").clicked() {
                        apply = true;
                    }
                    if ui.button("Cancel").clicked() {
                        open = false;
                    }
                });
            });
        if apply {
            match u32::from_str_radix(&target.mode_text, 8) {
                Ok(mode) if mode <= 0o7777 => {
                    self.backend.send(BackendCommand::SetPermissions {
                        session_id: target.session_id,
                        path: target.path.clone(),
                        mode,
                    });
                }
                _ => self.action_error = Some("octal permissionが不正です".to_string()),
            }
        } else if open {
            self.chmod_target = Some(target);
        }
    }

    fn draw_delete_windows(&mut self, ctx: &egui::Context) {
        if let Some(path) = self.local_delete_target.clone() {
            let mut open = true;
            let mut confirm = false;
            egui::Window::new("Move local item to Trash?")
                .collapsible(false)
                .show(ctx, |ui| {
                    ui.label("このローカル項目をOSのTrash/Recycle Binへ移動します。");
                    ui.label(&path);
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            open = false;
                        }
                        if ui.button("Delete").clicked() {
                            confirm = true;
                        }
                    });
                });
            if confirm {
                self.local_delete_target = None;
                spawn_local_operation(
                    LocalOperation::Delete,
                    PathBuf::from(path),
                    None,
                    self.event_sender.clone(),
                );
            } else if !open {
                self.local_delete_target = None;
            }
        }
        if let Some(target) = self.remote_delete_target.clone() {
            let origin = self.session_origin_label(target.session_id);
            let mut open = true;
            let mut confirm = false;
            egui::Window::new("Delete remote item?")
                .collapsible(false)
                .show(ctx, |ui| {
                    ui.label("このリモート項目を削除します。この操作は元に戻せません。");
                    ui.label(format!("接続: {origin}"));
                    ui.label(&target.path);
                    if target.recursive {
                        ui.colored_label(
                            Color32::YELLOW,
                            "ディレクトリの内容も再帰的に削除されます。",
                        );
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            open = false;
                        }
                        if ui.button("Delete").clicked() {
                            confirm = true;
                        }
                    });
                });
            if confirm {
                self.remote_delete_target = None;
                self.backend.send(BackendCommand::DeleteEntry {
                    session_id: target.session_id,
                    remote_path: target.path,
                    recursive: target.recursive,
                });
            } else if !open {
                self.remote_delete_target = None;
            }
        }
    }

    fn draw_info_window(&mut self, ctx: &egui::Context) {
        let Some(info) = self.info_item.take() else {
            return;
        };
        let mut open = true;
        egui::Window::new("Info")
            .collapsible(false)
            .show(ctx, |ui| {
                ui.label(info.clone());
                if ui.button("Close").clicked() {
                    open = false;
                }
            });
        if open {
            self.info_item = Some(info);
        }
    }

    fn draw_external_sftp_window(&mut self, ctx: &egui::Context) {
        let Some(request) = self.external_sftp_requests.pop_front() else {
            return;
        };
        let mut open = true;
        let mut save_only = false;
        let mut connect = false;
        egui::Window::new("SFTPリンクを開きますか？")
            .collapsible(false)
            .show(ctx, |ui| {
                ui.label(format!(
                    "{}@{}:{}",
                    request.username, request.host, request.port
                ));
                if let Some(path) = &request.remote_path {
                    ui.label(format!("path: {path}"));
                }
                ui.horizontal(|ui| {
                    if ui.button("保存").clicked() {
                        save_only = true;
                    }
                    if ui.button("保存して接続").clicked() {
                        connect = true;
                    }
                    if ui.button("Cancel").clicked() {
                        open = false;
                    }
                });
            });
        if save_only || connect {
            let mut profile = ConnectionProfileData::new(
                format!("{}@{}", request.username, request.host),
                request.host.clone(),
                request.username.clone(),
            );
            profile.port = request.port;
            profile.initial_remote_path = request.remote_path.clone();
            self.profiles.push(profile.clone());
            self.selected_profile_id = Some(profile.id);
            self.persist_profiles();
            if connect {
                self.prepare_connect(profile);
            }
        } else if open {
            self.external_sftp_requests.push_front(request);
        }
    }
}
