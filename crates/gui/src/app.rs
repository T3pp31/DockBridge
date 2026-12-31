mod dialogs;
mod panes;
mod platform_events;
mod profiles;
mod remote_edit;
mod settings;
mod shortcuts;
mod transfers;

use crate::backend::{
    spawn_backend, BackendCommand, BackendHandle, KnownHostEntryItem, RemoteFileItem,
    TransferDirectionItem, TransferEndpointItem, TransferTaskItem, UiEvent, UpdateInfo,
};
use crate::data;
use crate::data::{
    parse_sftp_url, AuthKind, ConnectionProfileData, ExternalSftpRequest, GuiSettings,
    NavigationHistory, PathBookmarkData, TrustedEndpoint,
};
use crate::platform;
use crate::platform::LocalFileItem;
use crate::update;
use egui::{Color32, RichText};
use panes::FileSortState;
use platform_events::spawn_list_local_directory;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};
use uuid::Uuid;
use zeroize::Zeroizing;

fn configure_platform_fonts(ctx: &egui::Context) {
    #[cfg(target_os = "macos")]
    const CANDIDATES: &[&str] = &[
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
    ];
    #[cfg(target_os = "windows")]
    const CANDIDATES: &[&str] = &[
        "C:/Windows/Fonts/yugothr.ttc",
        "C:/Windows/Fonts/msgothic.ttc",
        "C:/Windows/Fonts/meiryo.ttc",
        "C:/Windows/Fonts/msmincho.ttc",
    ];
    #[cfg(all(unix, not(target_os = "macos")))]
    const CANDIDATES: &[&str] = &[
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansJP-Regular.otf",
        "/usr/share/fonts/truetype/noto/NotoSansJP-Regular.otf",
    ];
    #[cfg(not(any(unix, windows)))]
    const CANDIDATES: &[&str] = &[];

    let Some((path, bytes)) = CANDIDATES
        .iter()
        .find_map(|path| std::fs::read(path).ok().map(|bytes| (*path, bytes)))
    else {
        return;
    };
    let mut fonts = egui::FontDefinitions::default();
    let mut data = egui::FontData::from_owned(bytes);
    data.index = 0;
    fonts
        .font_data
        .insert("platform-cjk".to_string(), std::sync::Arc::new(data));
    if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
        family.push("platform-cjk".to_string());
    }
    if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
        family.push("platform-cjk".to_string());
    }
    ctx.set_fonts(fonts);
    tracing::debug!("loaded platform CJK font fallback from {path}");
}

pub fn run() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id("com.dockbridge.app")
            .with_title("DockBridge")
            .with_inner_size(egui::vec2(1180.0, 760.0))
            .with_min_inner_size(egui::vec2(760.0, 480.0)),
        ..Default::default()
    };
    eframe::run_native(
        "DockBridge",
        options,
        Box::new(|creation_context| {
            configure_platform_fonts(&creation_context.egui_ctx);
            creation_context.egui_ctx.global_style_mut(|style| {
                style.spacing.interact_size.y = 24.0;
                style.spacing.button_padding = egui::vec2(10.0, 5.0);
            });
            Ok(Box::new(DockBridgeApp::new(
                creation_context.egui_ctx.clone(),
            )))
        }),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionConnectionStatus {
    Connecting,
    Connected,
    Disconnected,
    Failed,
}

struct GuiSession {
    ui_id: Uuid,
    rust_id: Option<u64>,
    profile_id: Uuid,
    endpoint: Option<TransferEndpointItem>,
    status: SessionConnectionStatus,
    error: Option<String>,
    remote_path: String,
    remote_path_edit: String,
    remote_entries: Vec<RemoteFileItem>,
    selected_remote: HashSet<String>,
    selection_anchor: Option<String>,
    remote_filter: String,
    remote_history: NavigationHistory,
    remote_loading: bool,
    show_hidden: bool,
    remote_sort: FileSortState,
}

impl GuiSession {
    fn connecting(ui_id: Uuid, profile_id: Uuid) -> Self {
        Self {
            ui_id,
            rust_id: None,
            profile_id,
            endpoint: None,
            status: SessionConnectionStatus::Connecting,
            error: None,
            remote_path: "/".to_string(),
            remote_path_edit: "/".to_string(),
            remote_entries: Vec::new(),
            selected_remote: HashSet::new(),
            selection_anchor: None,
            remote_filter: String::new(),
            remote_history: NavigationHistory::default(),
            remote_loading: false,
            show_hidden: false,
            remote_sort: FileSortState::default(),
        }
    }

    fn is_connected(&self) -> bool {
        self.status == SessionConnectionStatus::Connected && self.rust_id.is_some()
    }
}

struct LocalPaneState {
    current_path: String,
    path_edit: String,
    entries: Vec<LocalFileItem>,
    selected: HashSet<String>,
    selection_anchor: Option<String>,
    filter: String,
    history: NavigationHistory,
    loading: bool,
    error: Option<String>,
    sort: FileSortState,
}

impl LocalPaneState {
    fn new(initial_path: String) -> Self {
        Self {
            current_path: initial_path.clone(),
            path_edit: initial_path,
            entries: Vec::new(),
            selected: HashSet::new(),
            selection_anchor: None,
            filter: String::new(),
            history: NavigationHistory::default(),
            loading: false,
            error: None,
            sort: FileSortState::default(),
        }
    }
}

struct ProfileFormState {
    editing_id: Option<Uuid>,
    name: String,
    host: String,
    port: String,
    username: String,
    auth_kind: AuthKind,
    private_key_path: String,
    password: Zeroizing<String>,
    passphrase: Zeroizing<String>,
    save_secrets: bool,
    initial_remote_path: String,
    initial_local_path: String,
    error: Option<String>,
}

impl Default for ProfileFormState {
    fn default() -> Self {
        Self {
            editing_id: None,
            name: String::new(),
            host: String::new(),
            port: "22".to_string(),
            username: std::env::var("USER")
                .or_else(|_| std::env::var("USERNAME"))
                .unwrap_or_default(),
            auth_kind: AuthKind::Password,
            private_key_path: String::new(),
            password: Zeroizing::default(),
            passphrase: Zeroizing::default(),
            save_secrets: true,
            initial_remote_path: String::new(),
            initial_local_path: String::new(),
            error: None,
        }
    }
}

impl ProfileFormState {
    fn from_profile(profile: &ConnectionProfileData) -> Self {
        Self {
            editing_id: Some(profile.id),
            name: profile.name.clone(),
            host: profile.host.clone(),
            port: profile.port.to_string(),
            username: profile.username.clone(),
            auth_kind: profile.auth_kind,
            private_key_path: profile.private_key_path.clone().unwrap_or_default(),
            password: Zeroizing::default(),
            passphrase: Zeroizing::default(),
            save_secrets: true,
            initial_remote_path: profile.initial_remote_path.clone().unwrap_or_default(),
            initial_local_path: profile.initial_local_path.clone().unwrap_or_default(),
            error: None,
        }
    }
}

enum ConnectGate {
    TrustNewEndpoint,
    EndpointChanged { trusted: TrustedEndpoint },
    RootWarning,
    RsaKeyWarning,
    Credentials,
}

struct PendingConnect {
    profile: ConnectionProfileData,
    password: Option<Zeroizing<String>>,
    passphrase: Option<Zeroizing<String>>,
    gate: ConnectGate,
    root_accepted: bool,
    rsa_accepted: bool,
}

struct HostKeyPromptState {
    host: String,
    port: u16,
    fingerprint: String,
    expected: Option<String>,
    responder: Option<tokio::sync::oneshot::Sender<bool>>,
}

struct KbdPromptState {
    name: String,
    instructions: String,
    prompts: Vec<(String, bool)>,
    answers: Vec<Zeroizing<String>>,
    responder: Option<tokio::sync::oneshot::Sender<Vec<Option<String>>>>,
}

#[derive(Clone)]
struct RenameTarget {
    is_local: bool,
    path: String,
    name: String,
    session_id: Option<u64>,
}

#[derive(Clone)]
struct MkdirTarget {
    is_local: bool,
    name: String,
    session_id: Option<u64>,
    remote_directory: Option<String>,
}

#[derive(Clone)]
struct ChmodTarget {
    path: String,
    mode_text: String,
    session_id: u64,
}

#[derive(Clone)]
struct RemoteDeleteTarget {
    path: String,
    recursive: bool,
    session_id: u64,
}

#[derive(Clone)]
struct PendingOverwrite {
    session_id: u64,
    direction: TransferDirectionItem,
    source_path: String,
    destination_directory: String,
    destination_label: String,
}

struct RemoteEditState {
    id: Uuid,
    session_id: u64,
    remote_path: String,
    remote_directory: String,
    local_path: PathBuf,
    watcher: Option<platform::RemoteEditWatcher>,
    hash: Option<String>,
    upload_hash: Option<String>,
    upload_min_task_id: Option<u64>,
    dirty_while_uploading: bool,
    status: String,
    downloading: bool,
    uploading: bool,
    error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PaneFocus {
    Local,
    Remote,
}

pub struct DockBridgeApp {
    backend: BackendHandle,
    events: Receiver<UiEvent>,
    event_sender: std::sync::mpsc::Sender<UiEvent>,
    backend_ready: bool,
    settings: GuiSettings,
    settings_draft: Option<GuiSettings>,
    profiles: Vec<ConnectionProfileData>,
    profiles_disk_snapshot: Option<Vec<ConnectionProfileData>>,
    selected_profile_id: Option<Uuid>,
    sessions: Vec<GuiSession>,
    active_session_ui_id: Option<Uuid>,
    local: LocalPaneState,
    bookmarks: Vec<PathBookmarkData>,
    transfers: Vec<TransferTaskItem>,
    last_transfer_poll: Instant,
    had_active_transfers: bool,
    startup_error: Option<String>,
    action_error: Option<String>,
    action_message: Option<String>,
    profile_form: Option<ProfileFormState>,
    pending_connect: Option<PendingConnect>,
    host_key_prompt: Option<HostKeyPromptState>,
    kbd_prompt: Option<KbdPromptState>,
    pending_overwrites: VecDeque<PendingOverwrite>,
    remote_existence_checks: HashMap<u64, PendingOverwrite>,
    next_remote_existence_check: u64,
    show_settings: bool,
    show_known_hosts: bool,
    known_hosts_entries: Vec<KnownHostEntryItem>,
    known_hosts_status: Option<String>,
    show_go_to_local: bool,
    show_go_to_remote: bool,
    go_to_input: String,
    rename_target: Option<RenameTarget>,
    mkdir_target: Option<MkdirTarget>,
    chmod_target: Option<ChmodTarget>,
    info_item: Option<String>,
    local_delete_target: Option<String>,
    remote_delete_target: Option<RemoteDeleteTarget>,
    external_sftp_requests: VecDeque<ExternalSftpRequest>,
    update_info: Option<UpdateInfo>,
    update_message: Option<String>,
    remote_edits: HashMap<Uuid, RemoteEditState>,
    transfer_queue_expanded: bool,
    filter_transfer_session_only: bool,
    local_pane_rect: Option<egui::Rect>,
    remote_pane_rect: Option<egui::Rect>,
    remote_directory_drop_targets: Vec<(egui::Rect, String)>,
    focused_pane: PaneFocus,
}

fn zeroizing_into_string(mut value: Zeroizing<String>) -> String {
    std::mem::take(&mut *value)
}

impl DockBridgeApp {
    fn new(ctx: egui::Context) -> Self {
        let (event_sender, backend_events) = std::sync::mpsc::channel();
        let (repaint_sender, events) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(event) = backend_events.recv() {
                let _ = repaint_sender.send(event);
                ctx.request_repaint();
            }
        });
        let backend = spawn_backend(event_sender.clone());
        let mut startup_error = None;
        let settings = match data::load_settings() {
            Ok(settings) => settings,
            Err(error) => {
                startup_error = Some(error.to_string());
                GuiSettings::default()
            }
        };
        let (profiles, profiles_disk_snapshot) = match data::load_profiles() {
            Ok(profiles) => {
                let snapshot = profiles.clone();
                (profiles, Some(snapshot))
            }
            Err(error) => {
                startup_error = Some(error.to_string());
                (Vec::new(), None)
            }
        };
        let bookmarks = match data::load_bookmarks() {
            Ok(bookmarks) => bookmarks,
            Err(error) => {
                startup_error = Some(error.to_string());
                Vec::new()
            }
        };
        if let Ok(known_hosts) = data::known_hosts_path() {
            backend.send(BackendCommand::Initialize {
                settings: Box::new(settings.clone()),
                known_hosts_path: known_hosts.display().to_string(),
            });
        } else {
            startup_error = Some("known_hosts path could not be prepared".to_string());
        }

        let local_path = settings.default_local_path.clone();
        spawn_list_local_directory(PathBuf::from(&local_path), event_sender.clone());

        #[cfg(target_os = "macos")]
        platform::install_macos_url_handler();
        let external_sftp_requests = std::env::args()
            .nth(1)
            .filter(|arg| arg.starts_with("sftp://"))
            .and_then(|arg| parse_sftp_url(&arg).ok())
            .into_iter()
            .collect();

        if let Ok((removed, preserved)) = data::cleanup_remote_edit_leftovers() {
            if removed > 0 || preserved > 0 {
                tracing::debug!(removed, preserved, "remote edit leftovers processed");
            }
        }

        let now = unix_now();
        let backoff_active = settings
            .update_check_backoff_until_unix
            .is_some_and(|until| until > now && until <= now + 86_400);
        let checked_recently = settings
            .last_update_check_unix
            .is_some_and(|checked| now >= checked && now - checked < 86_400);
        if !backoff_active && !checked_recently {
            update::spawn_update_check(
                event_sender.clone(),
                settings.skipped_update_version.clone(),
                false,
            );
        }

        Self {
            backend,
            events,
            event_sender,
            backend_ready: false,
            settings,
            settings_draft: None,
            profiles,
            profiles_disk_snapshot,
            selected_profile_id: None,
            sessions: Vec::new(),
            active_session_ui_id: None,
            local: LocalPaneState::new(local_path),
            bookmarks,
            transfers: Vec::new(),
            last_transfer_poll: Instant::now() - Duration::from_secs(2),
            had_active_transfers: false,
            startup_error,
            action_error: None,
            action_message: None,
            profile_form: None,
            pending_connect: None,
            host_key_prompt: None,
            kbd_prompt: None,
            pending_overwrites: VecDeque::new(),
            remote_existence_checks: HashMap::new(),
            next_remote_existence_check: 1,
            show_settings: false,
            show_known_hosts: false,
            known_hosts_entries: Vec::new(),
            known_hosts_status: None,
            show_go_to_local: false,
            show_go_to_remote: false,
            go_to_input: String::new(),
            rename_target: None,
            mkdir_target: None,
            chmod_target: None,
            info_item: None,
            local_delete_target: None,
            remote_delete_target: None,
            external_sftp_requests,
            update_info: None,
            update_message: None,
            remote_edits: HashMap::new(),
            transfer_queue_expanded: true,
            filter_transfer_session_only: false,
            local_pane_rect: None,
            remote_pane_rect: None,
            remote_directory_drop_targets: Vec::new(),
            focused_pane: PaneFocus::Local,
        }
    }

    fn set_active_session(&mut self, ui_id: Option<Uuid>) {
        if self.active_session_ui_id == ui_id {
            return;
        }
        self.active_session_ui_id = ui_id;
    }

    fn active_session(&self) -> Option<&GuiSession> {
        self.active_session_ui_id
            .and_then(|id| self.sessions.iter().find(|session| session.ui_id == id))
            .or_else(|| {
                self.sessions
                    .iter()
                    .rev()
                    .find(|session| session.is_connected())
            })
    }

    fn active_session_index(&self) -> Option<usize> {
        if let Some(id) = self.active_session_ui_id {
            if let Some(index) = self.sessions.iter().position(|session| session.ui_id == id) {
                return Some(index);
            }
        }
        self.sessions
            .iter()
            .rposition(|session| session.is_connected())
    }

    fn active_session_mut(&mut self) -> Option<&mut GuiSession> {
        let index = self.active_session_index()?;
        self.sessions.get_mut(index)
    }

    fn session_origin_label(&self, rust_id: u64) -> String {
        let Some((index, session)) = self
            .sessions
            .iter()
            .enumerate()
            .find(|(_, session)| session.rust_id == Some(rust_id))
        else {
            return format!("session #{rust_id}");
        };
        let endpoint = if let Some(endpoint) = &session.endpoint {
            format!("{}@{}:{}", endpoint.username, endpoint.host, endpoint.port)
        } else {
            self.profiles
                .iter()
                .find(|profile| profile.id == session.profile_id)
                .map(ConnectionProfileData::endpoint_label)
                .unwrap_or_else(|| format!("session #{rust_id}"))
        };
        format!("#{} {endpoint}", index + 1)
    }

    fn connected_session_for_endpoint(
        &self,
        endpoint: &TransferEndpointItem,
    ) -> Option<&GuiSession> {
        self.sessions
            .iter()
            .find(|session| session.is_connected() && session.endpoint.as_ref() == Some(endpoint))
    }

    fn active_profile(&self) -> Option<&ConnectionProfileData> {
        self.selected_profile_id
            .and_then(|id| self.profiles.iter().find(|profile| profile.id == id))
    }

    fn save_session_paths(&mut self, profile_id: Uuid, remote_path: &str) {
        if let Some(profile) = self
            .profiles
            .iter_mut()
            .find(|profile| profile.id == profile_id)
        {
            profile.last_local_path = Some(self.local.current_path.clone());
            profile.last_remote_path = Some(remote_path.to_string());
        }
        self.persist_profiles();
    }

    fn persist_bookmarks(&mut self) {
        if let Err(error) = data::save_bookmarks(&self.bookmarks) {
            self.action_error = Some(format!("ブックマークを保存できません: {error}"));
        }
    }

    fn discard_session_pending_actions(&mut self, session_id: u64) {
        self.pending_overwrites
            .retain(|pending| pending.session_id != session_id);
        self.remote_existence_checks
            .retain(|_, pending| pending.session_id != session_id);
        if self
            .rename_target
            .as_ref()
            .is_some_and(|target| target.session_id == Some(session_id))
        {
            self.rename_target = None;
        }
        if self
            .mkdir_target
            .as_ref()
            .is_some_and(|target| target.session_id == Some(session_id))
        {
            self.mkdir_target = None;
        }
        if self
            .chmod_target
            .as_ref()
            .is_some_and(|target| target.session_id == session_id)
        {
            self.chmod_target = None;
        }
        if self
            .remote_delete_target
            .as_ref()
            .is_some_and(|target| target.session_id == session_id)
        {
            self.remote_delete_target = None;
        }
    }

    fn process_events(&mut self, ctx: &egui::Context) {
        while let Ok(event) = self.events.try_recv() {
            self.handle_event(event);
        }
        if self.backend_ready {
            if self.last_transfer_poll.elapsed() >= Duration::from_millis(300) {
                self.backend.send(BackendCommand::TransferQueue);
                self.last_transfer_poll = Instant::now();
            }
            ctx.request_repaint_after(Duration::from_millis(300));
        }
    }

    fn handle_event(&mut self, event: UiEvent) {
        match event {
            UiEvent::BackendReady => self.backend_ready = true,
            UiEvent::BackendError(error) => self.action_error = Some(error),
            UiEvent::HostKeyPrompt {
                challenge,
                responder,
            } => {
                self.host_key_prompt = Some(HostKeyPromptState {
                    host: challenge.host,
                    port: challenge.port,
                    fingerprint: challenge.fingerprint_sha256,
                    expected: challenge.expected_fingerprint_sha256,
                    responder: Some(responder),
                });
            }
            UiEvent::KeyboardInteractivePrompt { request, responder } => {
                let prompts = request.prompts;
                let answers = vec![Zeroizing::default(); prompts.len()];
                self.kbd_prompt = Some(KbdPromptState {
                    name: request.name,
                    instructions: request.instructions,
                    prompts,
                    answers,
                    responder: Some(responder),
                });
            }
            UiEvent::SessionDisconnected { session_id, reason } => {
                self.discard_session_pending_actions(session_id);
                let snapshot = self
                    .sessions
                    .iter()
                    .find(|session| session.rust_id == Some(session_id))
                    .map(|session| (session.profile_id, session.remote_path.clone()));
                if let Some((profile_id, remote_path)) = snapshot {
                    self.save_session_paths(profile_id, &remote_path);
                }
                if let Some(session) = self
                    .sessions
                    .iter_mut()
                    .find(|session| session.rust_id == Some(session_id))
                {
                    session.status = SessionConnectionStatus::Disconnected;
                    session.error = if reason.is_empty() {
                        None
                    } else {
                        Some(reason)
                    };
                    session.rust_id = None;
                }
            }
            UiEvent::ConnectFinished { request_id, result } => {
                if let Some(index) = self
                    .sessions
                    .iter()
                    .position(|session| session.ui_id == request_id)
                {
                    match result {
                        Ok(rust_id) => {
                            let session = &mut self.sessions[index];
                            session.rust_id = Some(rust_id);
                            session.status = SessionConnectionStatus::Connected;
                            session.error = None;
                            self.backend.send(BackendCommand::SessionEndpoint {
                                session_id: rust_id,
                            });
                            self.backend.send(BackendCommand::GetInitialDirectory {
                                session_id: rust_id,
                            });
                            let profile_id = self.sessions[index].profile_id;
                            let target_local = self
                                .profiles
                                .iter()
                                .find(|profile| profile.id == profile_id)
                                .and_then(|profile| {
                                    profile
                                        .initial_local_path
                                        .clone()
                                        .or(profile.last_local_path.clone())
                                });
                            if let Some(path) = target_local {
                                if Path::new(&path).is_dir() {
                                    self.navigate_local(path);
                                }
                            }
                        }
                        Err(error) => {
                            let session = &mut self.sessions[index];
                            session.status = SessionConnectionStatus::Failed;
                            session.error = Some(error.clone());
                            self.action_error = Some(error);
                        }
                    }
                }
            }
            UiEvent::DisconnectFinished { session_id, result } => {
                if let Err(error) = result {
                    self.action_error = Some(format!("切断に失敗しました: {error}"));
                }
                if let Some(position) = self
                    .sessions
                    .iter()
                    .position(|session| session.rust_id == Some(session_id))
                {
                    self.discard_session_pending_actions(session_id);
                    let removed_ui_id = self.sessions[position].ui_id;
                    let profile_id = self.sessions[position].profile_id;
                    let remote_path = self.sessions[position].remote_path.clone();
                    self.save_session_paths(profile_id, &remote_path);
                    self.sessions.remove(position);
                    if self.active_session_ui_id == Some(removed_ui_id) {
                        let fallback = self
                            .sessions
                            .iter()
                            .rev()
                            .find(|session| session.is_connected())
                            .map(|session| session.ui_id);
                        self.set_active_session(fallback);
                    }
                }
            }
            UiEvent::SessionEndpointFinished { session_id, result } => {
                if let Ok(endpoint) = result {
                    if let Some(session) = self
                        .sessions
                        .iter_mut()
                        .find(|session| session.rust_id == Some(session_id))
                    {
                        session.endpoint = Some(endpoint);
                    }
                }
            }
            UiEvent::InitialDirectoryFinished { session_id, result } => {
                if let Some(session) = self
                    .sessions
                    .iter_mut()
                    .find(|session| session.rust_id == Some(session_id))
                {
                    match result {
                        Ok(initial) => {
                            let target = self
                                .profiles
                                .iter()
                                .find(|profile| profile.id == session.profile_id)
                                .and_then(|profile| {
                                    profile
                                        .initial_remote_path
                                        .clone()
                                        .or(profile.last_remote_path.clone())
                                })
                                .unwrap_or(initial);
                            session.remote_path = target.clone();
                            session.remote_loading = true;
                            self.backend.send(BackendCommand::ListDirectory {
                                session_id,
                                path: target,
                            });
                        }
                        Err(error) => {
                            session.error = Some(error);
                        }
                    }
                }
            }
            UiEvent::ListDirectoryFinished {
                session_id,
                path,
                result,
            } => {
                if let Some(session) = self
                    .sessions
                    .iter_mut()
                    .find(|session| session.rust_id == Some(session_id))
                {
                    if session.remote_path != path {
                        return;
                    }
                    session.remote_loading = false;
                    match result {
                        Ok(mut entries) => {
                            entries.sort_by(|left, right| {
                                right.is_directory.cmp(&left.is_directory).then_with(|| {
                                    platform::compare_case_insensitive(&left.name, &right.name)
                                })
                            });
                            session.remote_path = path;
                            session.remote_entries = entries;
                            session.error = None;
                        }
                        Err(error) => {
                            session.error = Some(error.clone());
                            self.action_error = Some(error);
                        }
                    }
                }
            }
            UiEvent::RemotePathExistsFinished { check_id, result } => {
                if let Some(pending) = self.remote_existence_checks.remove(&check_id) {
                    match result {
                        Ok(true) => self.pending_overwrites.push_back(pending),
                        Ok(false) => self.enqueue_transfer(pending, false),
                        Err(error) => {
                            self.action_error = Some(format!(
                                "上書き確認のためのremote path確認に失敗しました: {error}"
                            ));
                        }
                    }
                }
            }
            UiEvent::MutationFinished {
                session_id,
                operation,
                result,
            } => match result {
                Ok(()) => {
                    if self.active_session().and_then(|session| session.rust_id) == Some(session_id)
                    {
                        self.refresh_remote();
                    }
                }
                Err(error) => {
                    self.action_error = Some(format!("remote {operation:?} failed: {error}"));
                }
            },
            UiEvent::DeleteFinished {
                session_id,
                path,
                result,
            } => match result {
                Ok(deleted) => {
                    self.action_message =
                        Some(format!("{path} を削除しました（{deleted} entries）"));
                    if self.active_session().and_then(|session| session.rust_id) == Some(session_id)
                    {
                        self.refresh_remote();
                    }
                }
                Err(error) => {
                    self.action_error = Some(format!("{path} を削除できません: {error}"));
                }
            },
            UiEvent::TransferEnqueueFinished {
                session_id,
                operation,
                result,
            } => {
                if let Err(error) = result {
                    self.action_error = Some(format!(
                        "{operation:?}をsession {session_id}で開始できません: {error}"
                    ));
                }
                self.backend.send(BackendCommand::TransferQueue);
            }
            UiEvent::TransferQueueUpdated(queue) => self.handle_transfer_queue(queue),
            UiEvent::TransferActionFinished { action, result } => {
                if let Err(error) = result {
                    self.action_error = Some(format!("transfer {action:?} failed: {error}"));
                }
                self.backend.send(BackendCommand::TransferQueue);
            }
            UiEvent::KnownHostsStatusFinished(result) => {
                self.known_hosts_status = Some(result.unwrap_or_else(|error| error));
            }
            UiEvent::KnownHostsEntriesFinished(entries) => self.known_hosts_entries = entries,
            UiEvent::KnownHostsActionFinished { action, result } => {
                if let Err(error) = result {
                    self.action_error = Some(format!("known hosts {action:?} failed: {error}"));
                }
                self.backend.send(BackendCommand::KnownHostsEntries);
                self.backend.send(BackendCommand::KnownHostsStatus);
            }
            UiEvent::LocalDirectoryLoaded { path, result } => {
                if path == self.local.current_path {
                    self.local.loading = false;
                    match result {
                        Ok(entries) => {
                            self.local.entries = entries;
                            self.local.error = None;
                        }
                        Err(error) => self.local.error = Some(error),
                    }
                }
            }
            UiEvent::LocalOperationFinished {
                operation,
                path,
                result,
            } => match result {
                Ok(()) => self.reload_local(),
                Err(error) => {
                    self.action_error =
                        Some(format!("local {operation:?} failed for {path}: {error}"));
                }
            },
            UiEvent::UpdateCheckFinished { result, manual } => match result {
                Ok(info) => {
                    self.settings.last_update_check_unix = Some(unix_now());
                    self.settings.update_check_backoff_until_unix = None;
                    self.persist_settings();
                    self.update_info = Some(info);
                }
                Err(message) => {
                    if message.contains("rate limit") {
                        let retry = retry_after_secs(&message).unwrap_or(3_600).min(86_400);
                        self.settings.update_check_backoff_until_unix = Some(unix_now() + retry);
                        self.persist_settings();
                    } else if message.contains("最新バージョン") {
                        self.settings.last_update_check_unix = Some(unix_now());
                        self.settings.update_check_backoff_until_unix = None;
                        self.persist_settings();
                    }
                    if manual {
                        self.update_message = Some(message);
                    }
                }
            },
            UiEvent::UpdateDownloadFinished(result) => match result {
                Ok(path) => {
                    self.update_message = Some(format!("検証済みの更新をdownloadしました: {path}"));
                    if let Err(error) = platform::reveal_path(Path::new(&path)) {
                        self.action_error = Some(error);
                    }
                }
                Err(message) => self.update_message = Some(message),
            },
            UiEvent::RemoteEditWatch(watch_event) => self.handle_remote_edit_watch(watch_event),
        }
    }
}

impl Drop for DockBridgeApp {
    fn drop(&mut self) {
        self.stop_all_remote_edits();
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn retry_after_secs(message: &str) -> Option<u64> {
    let marker = "retry after ";
    let start = message.find(marker)? + marker.len();
    let digits: String = message[start..]
        .chars()
        .take_while(|character| character.is_ascii_digit())
        .collect();
    digits.parse::<u64>().ok()
}

fn nonempty_string(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn error_recovery_label(error: &str) -> Option<&'static str> {
    let lower = error.to_lowercase();
    if lower.contains("authentication failed") || lower.contains("private key") {
        Some("接続設定を編集")
    } else if lower.contains("connection")
        || lower.contains("disconnect")
        || lower.contains("timeout")
    {
        Some("再接続")
    } else if lower.contains("transfer") {
        Some("転送キューを表示")
    } else {
        None
    }
}

impl DockBridgeApp {
    fn draw_top_panel(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("top_status_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("DockBridge").strong());
                ui.separator();
                let status_text = if let Some(session) = self.active_session() {
                    match session.status {
                        SessionConnectionStatus::Connecting => "接続中…".to_string(),
                        SessionConnectionStatus::Connected => session
                            .endpoint
                            .as_ref()
                            .map(|endpoint| {
                                format!("{}@{}:{}", endpoint.username, endpoint.host, endpoint.port)
                            })
                            .unwrap_or_else(|| "接続済み".to_string()),
                        SessionConnectionStatus::Disconnected => "切断".to_string(),
                        SessionConnectionStatus::Failed => "接続失敗".to_string(),
                    }
                } else {
                    "未接続".to_string()
                };
                ui.label(status_text);

                if self.sessions.len() > 1 {
                    let mut selected = self.active_session_ui_id;
                    egui::ComboBox::from_id_salt("session_selector")
                        .selected_text(
                            self.active_session()
                                .and_then(|session| session.endpoint.as_ref())
                                .map(|endpoint| {
                                    format!(
                                        "{}@{}:{}",
                                        endpoint.username, endpoint.host, endpoint.port
                                    )
                                })
                                .unwrap_or_else(|| "session".to_string()),
                        )
                        .show_ui(ui, |ui| {
                            for (index, session) in self.sessions.iter().enumerate() {
                                let endpoint = session
                                    .endpoint
                                    .as_ref()
                                    .map(|endpoint| {
                                        format!(
                                            "{}@{}:{}",
                                            endpoint.username, endpoint.host, endpoint.port
                                        )
                                    })
                                    .unwrap_or_else(|| "endpoint不明".to_string());
                                let profile_name = self
                                    .profiles
                                    .iter()
                                    .find(|profile| profile.id == session.profile_id)
                                    .map(|profile| profile.display_name())
                                    .unwrap_or_else(|| "接続".to_string());
                                let status = match session.status {
                                    SessionConnectionStatus::Connecting => "接続中",
                                    SessionConnectionStatus::Connected => "接続済み",
                                    SessionConnectionStatus::Disconnected => "切断",
                                    SessionConnectionStatus::Failed => "失敗",
                                };
                                ui.horizontal(|ui| {
                                    ui.selectable_value(
                                        &mut selected,
                                        Some(session.ui_id),
                                        format!(
                                            "#{} {} {} [{}]",
                                            index + 1,
                                            profile_name,
                                            endpoint,
                                            status
                                        ),
                                    );
                                });
                            }
                        });
                    if selected != self.active_session_ui_id {
                        self.set_active_session(selected);
                    }
                }

                ui.separator();
                let connected = self.active_session().is_some_and(GuiSession::is_connected);
                if ui
                    .add_enabled(
                        !self.local.selected.is_empty() && connected,
                        egui::Button::new("Upload"),
                    )
                    .clicked()
                {
                    self.upload_selected();
                }
                if ui
                    .add_enabled(
                        connected
                            && self
                                .active_session()
                                .is_some_and(|session| !session.selected_remote.is_empty()),
                        egui::Button::new("Download"),
                    )
                    .clicked()
                {
                    self.download_selected();
                }
                if ui
                    .add_enabled(connected, egui::Button::new("New Folder"))
                    .clicked()
                {
                    self.mkdir_target = Some(if let Some(session) = self.active_session() {
                        MkdirTarget {
                            is_local: false,
                            name: String::new(),
                            session_id: session.rust_id,
                            remote_directory: Some(session.remote_path.clone()),
                        }
                    } else {
                        MkdirTarget {
                            is_local: false,
                            name: String::new(),
                            session_id: None,
                            remote_directory: None,
                        }
                    });
                }
                if ui.button("Settings").clicked() {
                    self.settings_draft = Some(self.settings.clone());
                    self.show_settings = true;
                }
                if ui.button("更新確認").clicked() {
                    self.update_message = Some("更新を確認しています…".to_string());
                    update::spawn_update_check(self.event_sender.clone(), None, true);
                }
            });

            let mut recovery_action = None;
            if let Some(error) = self
                .startup_error
                .clone()
                .or_else(|| self.action_error.clone())
            {
                ui.horizontal(|ui| {
                    ui.colored_label(Color32::LIGHT_RED, &error);
                    if let Some(label) = error_recovery_label(&error) {
                        if ui.button(label).clicked() {
                            recovery_action = Some(label);
                        }
                    }
                    if ui.small_button("閉じる").clicked() {
                        self.action_error = None;
                        self.startup_error = None;
                    }
                });
            }
            if let Some(label) = recovery_action {
                match label {
                    "接続設定を編集" => {
                        if let Some(profile) = self.active_profile().cloned() {
                            self.profile_form = Some(ProfileFormState::from_profile(&profile));
                        }
                    }
                    "再接続" => self.start_connect_selected(),
                    "転送キューを表示" => self.transfer_queue_expanded = true,
                    _ => {}
                }
            }
            if let Some(message) = self.action_message.clone() {
                ui.horizontal(|ui| {
                    ui.colored_label(Color32::LIGHT_GREEN, &message);
                    if ui.small_button("閉じる").clicked() {
                        self.action_message = None;
                    }
                });
            }
        });
    }
}

impl eframe::App for DockBridgeApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        #[cfg(target_os = "macos")]
        {
            platform::install_macos_url_handler();
            self.external_sftp_requests.extend(
                platform::take_macos_open_urls()
                    .into_iter()
                    .filter_map(|url| parse_sftp_url(&url).ok()),
            );
        }
        self.process_events(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.update_focused_pane(ui.ctx());
        self.handle_keyboard_shortcuts(ui.ctx());
        self.draw_top_panel(ui);
        self.draw_sidebar(ui);
        self.draw_transfer_panel(ui);
        self.draw_main_panel(ui);
        self.handle_dropped_files(ui.ctx());
        self.draw_windows(ui.ctx());
    }
}

impl DockBridgeApp {
    fn draw_update_windows(&mut self, ctx: &egui::Context) {
        if let Some(info) = self.update_info.clone() {
            let mut open = true;
            let mut skip = false;
            egui::Window::new("DockBridgeの更新があります")
                .collapsible(false)
                .show(ctx, |ui| {
                    ui.label(format!("version {}", info.version));
                    if !info.notes.is_empty() {
                        egui::ScrollArea::vertical()
                            .max_height(180.0)
                            .show(ui, |ui| {
                                ui.label(&info.notes);
                            });
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Release pageを開く").clicked() {
                            if let Err(error) = platform::open_path(Path::new(&info.release_url)) {
                                self.action_error = Some(error);
                            }
                        }
                        if info.download_url.is_some() && ui.button("Downloadして検証").clicked()
                        {
                            self.update_message = Some("更新をdownloadしています…".to_string());
                            update::spawn_update_download(self.event_sender.clone(), info.clone());
                        }
                        if ui.button("このversionをスキップ").clicked() {
                            skip = true;
                        }
                        if ui.button("Later").clicked() {
                            open = false;
                        }
                    });
                    if info.checksum_url.is_some() {
                        ui.small("checksum assetが公開されています。install前に検証してください。");
                    } else {
                        ui.small(
                            "checksum assetがないため、release pageの手順で確認してください。",
                        );
                    }
                });
            if skip {
                self.settings.skipped_update_version = Some(info.version.clone());
                self.persist_settings();
                self.update_info = None;
            } else if !open {
                self.update_info = None;
            }
        }
        if let Some(message) = self.update_message.clone() {
            let mut open = true;
            egui::Window::new("更新確認")
                .collapsible(false)
                .show(ctx, |ui| {
                    ui.label(&message);
                    if ui.button("閉じる").clicked() {
                        open = false;
                    }
                });
            if !open {
                self.update_message = None;
            }
        }
    }
}
