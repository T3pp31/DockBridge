use super::{
    nonempty_string, ConnectGate, DockBridgeApp, GuiSession, PendingConnect, ProfileFormState,
    SessionConnectionStatus,
};
use crate::backend::{BackendCommand, ConnectAuth, ConnectProfile};
use crate::data;
use crate::data::{
    delete_profile_secrets, load_secret, passphrase_account, password_account, save_secret,
    AuthKind, ConnectionProfileData,
};
use dockbridge_core::{inspect_private_key_algorithm, PrivateKeyAlgorithm};
use egui::{Align, Color32, Layout, TextEdit};
use std::path::Path;
use uuid::Uuid;
use zeroize::Zeroizing;

impl DockBridgeApp {
    pub(super) fn persist_profiles(&mut self) {
        let Some(base) = self.profiles_disk_snapshot.clone() else {
            self.action_error = Some(
                "既存の接続プロファイルを読み込めないため、上書き保存を停止しました".to_string(),
            );
            return;
        };
        let disk = match data::load_profiles() {
            Ok(profiles) => profiles,
            Err(error) => {
                self.action_error = Some(format!(
                    "保存前に接続プロファイルを再読込できません: {error}"
                ));
                return;
            }
        };
        let merged = data::merge_profile_snapshots(&base, &self.profiles, &disk);
        match data::save_profiles(&merged) {
            Ok(()) => {
                self.profiles = merged.clone();
                self.profiles_disk_snapshot = Some(merged);
            }
            Err(error) => {
                self.action_error = Some(format!("接続プロファイルを保存できません: {error}"));
            }
        }
    }

    fn save_profile_form(&mut self) {
        let Some(form) = self.profile_form.take() else {
            return;
        };
        let port = match form.port.trim().parse::<u16>() {
            Ok(port) if port != 0 => port,
            _ => {
                let mut form = form;
                form.error = Some("ポートは1〜65535の数値で入力してください".to_string());
                self.profile_form = Some(form);
                return;
            }
        };
        if form.host.trim().is_empty() || form.username.trim().is_empty() {
            let mut form = form;
            form.error = Some("ホストとユーザー名は必須です".to_string());
            self.profile_form = Some(form);
            return;
        }
        if form.host.chars().any(char::is_control) || form.username.chars().any(char::is_control) {
            let mut form = form;
            form.error = Some("ホストとユーザー名に制御文字は使えません".to_string());
            self.profile_form = Some(form);
            return;
        }
        if form.auth_kind == AuthKind::PrivateKey {
            let key_path = form.private_key_path.trim();
            if key_path.is_empty() {
                let mut form = form;
                form.error = Some("秘密鍵pathは必須です".to_string());
                self.profile_form = Some(form);
                return;
            }
            if !Path::new(key_path).is_file() {
                let mut form = form;
                form.error = Some("秘密鍵ファイルが見つかりません".to_string());
                self.profile_form = Some(form);
                return;
            }
        }
        let id = form.editing_id.unwrap_or_else(Uuid::new_v4);
        let existing_index = self.profiles.iter().position(|profile| profile.id == id);
        let mut profile = if let Some(index) = existing_index {
            self.profiles[index].clone()
        } else {
            ConnectionProfileData::new(form.name.clone(), form.host.clone(), form.username.clone())
        };
        profile.id = id;
        profile.name = form.name.trim().to_string();
        profile.host = form.host.trim().to_string();
        profile.port = port;
        profile.username = form.username.trim().to_string();
        profile.auth_kind = form.auth_kind;
        profile.private_key_path =
            if form.auth_kind == AuthKind::PrivateKey && !form.private_key_path.trim().is_empty() {
                Some(form.private_key_path.trim().to_string())
            } else {
                None
            };
        profile.initial_remote_path = nonempty_string(&form.initial_remote_path);
        profile.initial_local_path = nonempty_string(&form.initial_local_path);

        let endpoint_changed = profile
            .trusted_endpoint
            .as_ref()
            .is_some_and(|trusted| *trusted != profile.endpoint());
        if endpoint_changed {
            profile.trusted_endpoint = None;
        }

        if let Some(index) = existing_index {
            self.profiles[index] = profile.clone();
        } else {
            self.profiles.push(profile.clone());
        }
        self.selected_profile_id = Some(id);

        let password_account = password_account(id);
        let passphrase_account = passphrase_account(id);
        if form.save_secrets {
            if form.auth_kind == AuthKind::Password && !form.password.is_empty() {
                if let Err(error) = save_secret(&password_account, form.password.as_str()) {
                    self.action_error = Some(format!(
                        "パスワードをOS credential storeへ保存できません: {error}"
                    ));
                }
            }
            if form.auth_kind == AuthKind::PrivateKey && !form.passphrase.is_empty() {
                if let Err(error) = save_secret(&passphrase_account, form.passphrase.as_str()) {
                    self.action_error = Some(format!("秘密鍵passphraseを保存できません: {error}"));
                }
            }
        } else if let Err(error) = delete_profile_secrets(id) {
            self.action_error = Some(format!("保存済み認証情報を削除できません: {error}"));
        }
        if form.auth_kind == AuthKind::PrivateKey {
            let _ = data::delete_secret(&password_account);
        } else {
            let _ = data::delete_secret(&passphrase_account);
        }
        self.persist_profiles();
    }

    fn delete_profile(&mut self, id: Uuid) {
        self.profiles.retain(|profile| profile.id != id);
        if let Err(error) = delete_profile_secrets(id) {
            self.action_error = Some(format!("認証情報を削除できません: {error}"));
        }
        self.persist_profiles();
        self.selected_profile_id = self.profiles.first().map(|profile| profile.id);
    }

    fn import_ssh_config(&mut self) {
        let Some(path) = rfd::FileDialog::new()
            .set_title("OpenSSH configを選択")
            .pick_file()
        else {
            return;
        };
        match std::fs::read_to_string(&path) {
            Ok(contents) => {
                let hosts = data::parse_ssh_config(&contents);
                let imported = data::profiles_from_ssh_config(&hosts);
                let mut added = 0;
                for mut profile in imported {
                    let duplicate = self.profiles.iter().any(|existing| {
                        existing.host.eq_ignore_ascii_case(&profile.host)
                            && existing.port == profile.port
                            && existing.username.eq_ignore_ascii_case(&profile.username)
                    });
                    if duplicate {
                        continue;
                    }
                    if self
                        .profiles
                        .iter()
                        .any(|existing| existing.name.eq_ignore_ascii_case(&profile.name))
                    {
                        profile.name = format!("{} (imported)", profile.name);
                    }
                    self.profiles.push(profile);
                    added += 1;
                }
                self.persist_profiles();
                self.action_message = Some(format!(
                    "{added}件の接続をimportしました（{}件を検出）",
                    hosts.len()
                ));
            }
            Err(error) => {
                self.action_error = Some(format!("SSH configを読めません: {error}"));
            }
        }
    }

    pub(super) fn start_connect_selected(&mut self) {
        let Some(profile) = self.active_profile().cloned() else {
            self.action_error = Some("接続するプロファイルを選択してください".to_string());
            return;
        };
        self.prepare_connect(profile);
    }

    pub(super) fn prepare_connect(&mut self, profile: ConnectionProfileData) {
        let password = if profile.auth_kind == AuthKind::Password {
            match load_secret(&password_account(profile.id)) {
                Ok(value) => value,
                Err(error) => {
                    self.action_error = Some(format!("保存済みパスワードを読めません: {error}"));
                    None
                }
            }
        } else {
            None
        };
        let passphrase = if profile.auth_kind == AuthKind::PrivateKey {
            match load_secret(&passphrase_account(profile.id)) {
                Ok(value) => value,
                Err(error) => {
                    self.action_error = Some(format!("保存済みpassphraseを読めません: {error}"));
                    None
                }
            }
        } else {
            None
        };
        let pending = PendingConnect {
            profile,
            password,
            passphrase,
            gate: ConnectGate::Credentials,
            root_accepted: false,
            rsa_accepted: false,
        };
        self.continue_pending_connect(pending);
    }

    fn next_connect_gate(pending: &PendingConnect) -> Option<ConnectGate> {
        let endpoint = pending.profile.endpoint();
        match &pending.profile.trusted_endpoint {
            None => return Some(ConnectGate::TrustNewEndpoint),
            Some(trusted) if *trusted != endpoint => {
                return Some(ConnectGate::EndpointChanged {
                    trusted: trusted.clone(),
                });
            }
            Some(_) => {}
        }
        if pending.profile.username == "root" && !pending.root_accepted {
            return Some(ConnectGate::RootWarning);
        }
        if pending.profile.auth_kind == AuthKind::PrivateKey && !pending.rsa_accepted {
            if let Some(path) = &pending.profile.private_key_path {
                if let Ok(PrivateKeyAlgorithm::Rsa) = inspect_private_key_algorithm(
                    Path::new(path),
                    pending.passphrase.as_ref().map(|value| value.as_str()),
                ) {
                    return Some(ConnectGate::RsaKeyWarning);
                }
            }
        }
        let needs_password =
            pending.profile.auth_kind == AuthKind::Password && pending.password.is_none();
        let needs_key_passphrase = pending.profile.auth_kind == AuthKind::PrivateKey
            && pending.passphrase.is_none()
            && pending
                .profile
                .private_key_path
                .as_ref()
                .is_some_and(|path| inspect_private_key_algorithm(Path::new(path), None).is_err());
        if needs_password || needs_key_passphrase {
            return Some(ConnectGate::Credentials);
        }
        None
    }

    fn continue_pending_connect(&mut self, mut pending: PendingConnect) {
        if let Some(gate) = Self::next_connect_gate(&pending) {
            pending.gate = gate;
            self.pending_connect = Some(pending);
        } else {
            self.connect_now(pending);
        }
    }

    fn accept_pending_connect_gate(&mut self) {
        let Some(mut pending) = self.pending_connect.take() else {
            return;
        };
        match &pending.gate {
            ConnectGate::TrustNewEndpoint | ConnectGate::EndpointChanged { .. } => {
                pending.profile.trusted_endpoint = Some(pending.profile.endpoint());
                if let Some(index) = self
                    .profiles
                    .iter()
                    .position(|profile| profile.id == pending.profile.id)
                {
                    self.profiles[index] = pending.profile.clone();
                    self.persist_profiles();
                }
            }
            ConnectGate::RootWarning => pending.root_accepted = true,
            ConnectGate::RsaKeyWarning => pending.rsa_accepted = true,
            ConnectGate::Credentials => {}
        }
        self.continue_pending_connect(pending);
    }

    fn connect_now(&mut self, mut pending: PendingConnect) {
        if !self.backend_ready {
            self.action_error = Some("backendの初期化が完了していません".to_string());
            return;
        }
        let auth = match pending.profile.auth_kind {
            AuthKind::Password => {
                ConnectAuth::Password(pending.password.take().unwrap_or_default())
            }
            AuthKind::PrivateKey => ConnectAuth::PrivateKey {
                key_path: pending.profile.private_key_path.clone().unwrap_or_default(),
                passphrase: pending.passphrase.take(),
            },
        };
        let profile = ConnectProfile {
            host: pending.profile.host.clone(),
            port: pending.profile.port,
            username: pending.profile.username.clone(),
            auth,
        };
        let request_id = Uuid::new_v4();
        self.sessions
            .push(GuiSession::connecting(request_id, pending.profile.id));
        self.set_active_session(Some(request_id));
        self.backend.send(BackendCommand::Connect {
            request_id,
            profile,
        });
    }

    fn disconnect_ui_session(&mut self, ui_id: Uuid) {
        let rust_id = self
            .sessions
            .iter()
            .find(|session| session.ui_id == ui_id)
            .and_then(|session| session.rust_id);
        if let Some(rust_id) = rust_id {
            self.backend.send(BackendCommand::Disconnect {
                session_id: rust_id,
            });
        }
    }

    pub(super) fn disconnect_active(&mut self) {
        if let Some(ui_id) = self.active_session().map(|session| session.ui_id) {
            self.disconnect_ui_session(ui_id);
        }
    }

    pub(super) fn draw_sidebar(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("connection_sidebar")
            .resizable(true)
            .default_width(260.0)
            .min_width(210.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("Connections");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("+").clicked() {
                            self.profile_form = Some(ProfileFormState::default());
                        }
                    });
                });
                ui.horizontal(|ui| {
                    if ui.button("New").clicked() {
                        self.profile_form = Some(ProfileFormState::default());
                    }
                    if ui.button("Import SSH Config").clicked() {
                        self.import_ssh_config();
                    }
                });
                ui.separator();

                let mut select_profile = None;
                let mut edit_profile = None;
                let mut delete_profile = None;
                egui::ScrollArea::vertical().show(ui, |ui| {
                    if self.profiles.is_empty() {
                        ui.label("保存された接続はありません");
                        ui.label("New または Import SSH Config から追加してください。");
                    }
                    for profile in &self.profiles {
                        let selected = self.selected_profile_id == Some(profile.id);
                        let trusted =
                            profile.trusted_endpoint.as_ref() == Some(&profile.endpoint());
                        let label = if trusted {
                            profile.display_name()
                        } else {
                            format!("{} (trust未確認)", profile.display_name())
                        };
                        let response = ui.selectable_label(selected, label);
                        if response.clicked() {
                            Self::clear_keyboard_focus(ui.ctx());
                            select_profile = Some(profile.id);
                        }
                        if response.double_clicked() {
                            Self::clear_keyboard_focus(ui.ctx());
                            select_profile = Some(profile.id);
                        }
                        response.context_menu(|ui| {
                            if ui.button("Edit").clicked() {
                                edit_profile = Some(profile.clone());
                                ui.close();
                            }
                            if ui.button("Delete").clicked() {
                                delete_profile = Some(profile.id);
                                ui.close();
                            }
                        });
                        ui.small(profile.endpoint_label());
                    }
                });
                if let Some(id) = select_profile {
                    self.selected_profile_id = Some(id);
                }
                if let Some(profile) = edit_profile {
                    self.profile_form = Some(ProfileFormState::from_profile(&profile));
                }
                if let Some(id) = delete_profile {
                    self.delete_profile(id);
                }

                ui.separator();
                let has_selection = self.selected_profile_id.is_some();
                let connecting = self
                    .sessions
                    .iter()
                    .any(|session| session.status == SessionConnectionStatus::Connecting);
                if ui
                    .add_enabled(has_selection && !connecting, egui::Button::new("Connect"))
                    .clicked()
                {
                    self.start_connect_selected();
                }
                if ui
                    .add_enabled(
                        self.active_session().is_some(),
                        egui::Button::new("Disconnect"),
                    )
                    .clicked()
                {
                    self.disconnect_active();
                }
                if ui
                    .add_enabled(has_selection && !connecting, egui::Button::new("Reconnect"))
                    .clicked()
                {
                    self.disconnect_active();
                    self.start_connect_selected();
                }
                ui.separator();
                if ui.button("Known Hosts").clicked() {
                    self.show_known_hosts = true;
                    self.backend.send(BackendCommand::KnownHostsStatus);
                    self.backend.send(BackendCommand::KnownHostsEntries);
                }
                ui.separator();
                ui.label("Sessions");
                let session_rows: Vec<(Uuid, String, bool)> = self
                    .sessions
                    .iter()
                    .enumerate()
                    .map(|(index, session)| {
                        let endpoint = session
                            .endpoint
                            .as_ref()
                            .map(|endpoint| {
                                format!("{}@{}:{}", endpoint.username, endpoint.host, endpoint.port)
                            })
                            .unwrap_or_else(|| "endpoint不明".to_string());
                        let status = match session.status {
                            SessionConnectionStatus::Connecting => "接続中",
                            SessionConnectionStatus::Connected => "接続済み",
                            SessionConnectionStatus::Disconnected => "切断",
                            SessionConnectionStatus::Failed => "失敗",
                        };
                        (
                            session.ui_id,
                            format!("#{} {} [{}]", index + 1, endpoint, status),
                            matches!(
                                session.status,
                                SessionConnectionStatus::Connecting
                                    | SessionConnectionStatus::Connected
                            ),
                        )
                    })
                    .collect();
                let mut activate_session = None;
                let mut disconnect_session = None;
                let delete_confirmation_open =
                    self.local_delete_target.is_some() || self.remote_delete_target.is_some();
                for (ui_id, label, can_disconnect) in session_rows {
                    ui.horizontal(|ui| {
                        if !delete_confirmation_open
                            && ui
                                .selectable_label(self.active_session_ui_id == Some(ui_id), label)
                                .clicked()
                        {
                            activate_session = Some(ui_id);
                        }
                        if can_disconnect && ui.button("切断").clicked() {
                            disconnect_session = Some(ui_id);
                        }
                    });
                }
                if let Some(ui_id) = activate_session {
                    self.set_active_session(Some(ui_id));
                }
                if let Some(ui_id) = disconnect_session {
                    self.disconnect_ui_session(ui_id);
                }
                ui.separator();
                ui.label("Remote edit sessions");
                let edit_rows: Vec<(Uuid, String, String)> = self
                    .remote_edits
                    .values()
                    .map(|edit| (edit.id, edit.remote_path.clone(), edit.status.clone()))
                    .collect();
                for (id, remote_path, status) in edit_rows {
                    let mut stop = false;
                    ui.horizontal(|ui| {
                        ui.label(format!("{remote_path}: {status}"));
                        if ui.small_button("停止").clicked() {
                            stop = true;
                        }
                    });
                    if stop {
                        self.stop_remote_edit(id);
                    }
                }
                if !self.remote_edits.is_empty() && ui.button("すべて停止").clicked() {
                    self.stop_all_remote_edits();
                }
            });
    }

    pub(super) fn draw_profile_form_window(&mut self, ctx: &egui::Context) {
        let Some(mut form) = self.profile_form.take() else {
            return;
        };
        let mut open = true;
        let mut save = false;
        egui::Window::new(if form.editing_id.is_some() {
            "接続を編集"
        } else {
            "新しい接続"
        })
        .collapsible(false)
        .resizable(true)
        .show(ctx, |ui| {
            egui::Grid::new("connection_form_grid")
                .num_columns(2)
                .spacing([10.0, 8.0])
                .show(ui, |ui| {
                    ui.label("名前");
                    ui.text_edit_singleline(&mut form.name);
                    ui.end_row();
                    ui.label("Host");
                    ui.text_edit_singleline(&mut form.host);
                    ui.end_row();
                    ui.label("Port");
                    ui.add(TextEdit::singleline(&mut form.port).desired_width(90.0));
                    ui.end_row();
                    ui.label("Username");
                    ui.text_edit_singleline(&mut form.username);
                    ui.end_row();
                    ui.label("認証方式");
                    ui.horizontal(|ui| {
                        ui.radio_value(&mut form.auth_kind, AuthKind::Password, "Password");
                        ui.radio_value(&mut form.auth_kind, AuthKind::PrivateKey, "Private Key");
                    });
                    ui.end_row();
                    if form.auth_kind == AuthKind::Password {
                        ui.label("Password");
                        ui.add(
                            TextEdit::singleline(&mut *form.password)
                                .password(true)
                                .desired_width(240.0),
                        );
                        ui.end_row();
                    } else {
                        ui.label("秘密鍵");
                        ui.horizontal(|ui| {
                            ui.text_edit_singleline(&mut form.private_key_path);
                            if ui.button("Browse").clicked() {
                                if let Some(path) = rfd::FileDialog::new().pick_file() {
                                    form.private_key_path = path.display().to_string();
                                }
                            }
                        });
                        ui.end_row();
                        ui.label("Passphrase");
                        ui.add(
                            TextEdit::singleline(&mut *form.passphrase)
                                .password(true)
                                .desired_width(240.0),
                        );
                        ui.end_row();
                    }
                    ui.label("初期remote path");
                    ui.text_edit_singleline(&mut form.initial_remote_path);
                    ui.end_row();
                    ui.label("初期local path");
                    ui.text_edit_singleline(&mut form.initial_local_path);
                    ui.end_row();
                    ui.label("認証情報");
                    ui.checkbox(&mut form.save_secrets, "OS credential storeへ保存");
                    ui.end_row();
                });
            if let Some(error) = &form.error {
                ui.colored_label(Color32::LIGHT_RED, error);
            }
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
            self.profile_form = Some(form);
            self.save_profile_form();
        } else if open {
            self.profile_form = Some(form);
        }
    }

    pub(super) fn draw_connect_gate_window(&mut self, ctx: &egui::Context) {
        let Some(mut pending) = self.pending_connect.take() else {
            return;
        };
        let mut open = true;
        let mut accept = false;
        let mut restore_endpoint = false;
        match &pending.gate {
            ConnectGate::TrustNewEndpoint => {
                egui::Window::new("接続endpointをtrustしますか？")
                    .collapsible(false)
                    .show(ctx, |ui| {
                        ui.label(
                            "この接続先のhost・port・usernameを保存し、後の変更を検出します。",
                        );
                        ui.label(pending.profile.endpoint_label());
                        ui.horizontal(|ui| {
                            if ui.button("Trustして接続").clicked() {
                                accept = true;
                            }
                            if ui.button("Cancel").clicked() {
                                open = false;
                            }
                        });
                    });
            }
            ConnectGate::EndpointChanged { trusted } => {
                egui::Window::new("接続endpointが変更されています")
                    .collapsible(false)
                    .show(ctx, |ui| {
                        ui.colored_label(Color32::YELLOW, "保存済みendpointと現在のendpointが一致しません。意図しない変更なら元に戻してください。");
                        ui.label(format!("trusted: {}@{}:{}", trusted.username, trusted.host, trusted.port));
                        ui.label(format!("current: {}", pending.profile.endpoint_label()));
                        ui.horizontal(|ui| {
                            if ui.button("元のendpointへ戻す").clicked() {
                                restore_endpoint = true;
                            }
                            if ui.button("新しいendpointをtrust").clicked() {
                                accept = true;
                            }
                            if ui.button("Cancel").clicked() {
                                open = false;
                            }
                        });
                    });
                if restore_endpoint {
                    pending.profile.host = trusted.host.clone();
                    pending.profile.port = trusted.port;
                    pending.profile.username = trusted.username.clone();
                    if let Some(index) = self
                        .profiles
                        .iter()
                        .position(|profile| profile.id == pending.profile.id)
                    {
                        self.profiles[index] = pending.profile.clone();
                        self.persist_profiles();
                    }
                    open = false;
                }
            }
            ConnectGate::RootWarning => {
                egui::Window::new("rootとして接続しますか？")
                    .collapsible(false)
                    .show(ctx, |ui| {
                        ui.label("rootでの接続は危険です。リスクを理解している場合だけ続行してください。");
                        ui.horizontal(|ui| {
                            if ui.button("Connect Anyway").clicked() {
                                accept = true;
                            }
                            if ui.button("Cancel").clicked() {
                                open = false;
                            }
                        });
                    });
            }
            ConnectGate::RsaKeyWarning => {
                egui::Window::new("RSA秘密鍵の警告")
                    .collapsible(false)
                    .show(ctx, |ui| {
                        ui.label("RSA秘密鍵はtiming attackのリスクが指摘されることがあります。可能ならEd25519またはECDSA鍵を使用してください。");
                        ui.horizontal(|ui| {
                            if ui.button("Connect Anyway").clicked() {
                                accept = true;
                            }
                            if ui.button("Cancel").clicked() {
                                open = false;
                            }
                        });
                    });
            }
            ConnectGate::Credentials => {
                egui::Window::new("認証情報")
                    .collapsible(false)
                    .show(ctx, |ui| {
                        ui.label(pending.profile.endpoint_label());
                        let value = if pending.profile.auth_kind == AuthKind::Password {
                            ui.label("Password");
                            pending.password.get_or_insert_with(Zeroizing::default)
                        } else {
                            ui.label("秘密鍵passphrase");
                            pending.passphrase.get_or_insert_with(Zeroizing::default)
                        };
                        ui.add(
                            TextEdit::singleline(&mut **value)
                                .password(true)
                                .desired_width(260.0),
                        );
                        ui.horizontal(|ui| {
                            let filled = match pending.profile.auth_kind {
                                AuthKind::Password => pending
                                    .password
                                    .as_ref()
                                    .is_some_and(|value| !value.is_empty()),
                                AuthKind::PrivateKey => true,
                            };
                            if ui
                                .add_enabled(filled, egui::Button::new("Connect"))
                                .clicked()
                            {
                                accept = true;
                            }
                            if ui.button("Cancel").clicked() {
                                open = false;
                            }
                        });
                    });
            }
        }
        if accept {
            match pending.gate {
                ConnectGate::Credentials => self.continue_pending_connect(pending),
                _ => {
                    self.pending_connect = Some(pending);
                    self.accept_pending_connect_gate();
                }
            }
        } else if open {
            self.pending_connect = Some(pending);
        }
    }
}
