use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use dockbridge_core::{inspect_private_key_algorithm, PrivateKeyAlgorithm};
use dockbridge_uniffi::{
    AuthTypeRecord, ConnectionProfileRecord, SecretCredential, TransferOverwritePolicyRecord,
};
use egui::{Align, Color32, Layout, RichText, TextEdit, Ui};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::backend::{
    spawn_backend, BackendCommand, BackendHandle, KnownHostEntryItem, LocalFileItem,
    LocalOperation, RemoteEditWatchEvent, RemoteFileItem, TransferDirectionItem,
    TransferEndpointItem, TransferStatusItem, TransferTaskItem, UiEvent, UpdateInfo,
};
use crate::data::{
    self, delete_profile_secrets, load_secret, parse_sftp_url, passphrase_account,
    password_account, save_secret, validate_entry_name, AuthKind, BookmarkPane,
    ConnectionProfileData, ExternalSftpRequest, GuiSettings, NavigationHistory,
    OverwritePreference, PathBookmarkData, TrustedEndpoint,
};
use crate::platform;
use crate::update;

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
        renderer: eframe::Renderer::Glow,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileSortColumn {
    Name,
    Size,
    Modified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileSortState {
    column: FileSortColumn,
    ascending: bool,
}

impl Default for FileSortState {
    fn default() -> Self {
        Self {
            column: FileSortColumn::Name,
            ascending: true,
        }
    }
}

impl FileSortState {
    fn click(&mut self, column: FileSortColumn) {
        if self.column == column {
            self.ascending = !self.ascending;
        } else {
            self.column = column;
            self.ascending = true;
        }
    }

    fn label(self, column: FileSortColumn) -> &'static str {
        if self.column != column {
            return match column {
                FileSortColumn::Name => "Name",
                FileSortColumn::Size => "Size",
                FileSortColumn::Modified => "Modified",
            };
        }
        match (column, self.ascending) {
            (FileSortColumn::Name, true) => "Name ↑",
            (FileSortColumn::Name, false) => "Name ↓",
            (FileSortColumn::Size, true) => "Size ↑",
            (FileSortColumn::Size, false) => "Size ↓",
            (FileSortColumn::Modified, true) => "Modified ↑",
            (FileSortColumn::Modified, false) => "Modified ↓",
        }
    }
}

fn sort_direction(ascending: bool, ordering: std::cmp::Ordering) -> std::cmp::Ordering {
    if ascending {
        ordering
    } else {
        ordering.reverse()
    }
}

fn sort_local_entries(entries: &mut [LocalFileItem], sort: FileSortState) {
    entries.sort_by(|left, right| {
        right.is_directory.cmp(&left.is_directory).then_with(|| {
            let ordering = match sort.column {
                FileSortColumn::Name => platform::compare_case_insensitive(&left.name, &right.name),
                FileSortColumn::Size => left.size.cmp(&right.size),
                FileSortColumn::Modified => left.modified_at_secs.cmp(&right.modified_at_secs),
            };
            sort_direction(sort.ascending, ordering)
                .then_with(|| platform::compare_case_insensitive(&left.name, &right.name))
        })
    });
}

fn sort_remote_entries(entries: &mut [RemoteFileItem], sort: FileSortState) {
    entries.sort_by(|left, right| {
        right.is_directory.cmp(&left.is_directory).then_with(|| {
            let ordering = match sort.column {
                FileSortColumn::Name => platform::compare_case_insensitive(&left.name, &right.name),
                FileSortColumn::Size => left.size.cmp(&right.size),
                FileSortColumn::Modified => left.modified_at_secs.cmp(&right.modified_at_secs),
            };
            sort_direction(sort.ascending, ordering)
                .then_with(|| platform::compare_case_insensitive(&left.name, &right.name))
        })
    });
}

fn visible_selected_paths(selected: &HashSet<String>, ordered_paths: &[String]) -> Vec<String> {
    ordered_paths
        .iter()
        .filter(|path| selected.contains(*path))
        .cloned()
        .collect()
}

fn select_file_item(
    selected: &mut HashSet<String>,
    anchor: &mut Option<String>,
    ordered_paths: &[String],
    target: &str,
    ctrl: bool,
    shift: bool,
) {
    if shift {
        if let Some(anchor_path) = anchor.as_deref() {
            let anchor_index = ordered_paths.iter().position(|path| path == anchor_path);
            let target_index = ordered_paths.iter().position(|path| path == target);
            if let (Some(anchor_index), Some(target_index)) = (anchor_index, target_index) {
                let start = anchor_index.min(target_index);
                let end = anchor_index.max(target_index);
                selected.clear();
                selected.extend(ordered_paths[start..=end].iter().cloned());
                return;
            }
        }
    }

    if ctrl {
        if !selected.insert(target.to_string()) {
            selected.remove(target);
        }
    } else {
        selected.clear();
        selected.insert(target.to_string());
    }
    *anchor = Some(target.to_string());
}

fn draw_file_sort_header(ui: &mut Ui, sort: &mut FileSortState) {
    let available_width = ui.available_width().min(ui.clip_rect().width());
    let spacing = ui.spacing().item_spacing.x * 2.0;
    let size_width = (available_width * 0.2).clamp(48.0, 90.0);
    let modified_width = (available_width * 0.3).clamp(70.0, 130.0);
    let name_width = (available_width - size_width - modified_width - spacing).max(48.0);
    ui.horizontal_wrapped(|ui| {
        for (column, width) in [
            (FileSortColumn::Name, name_width),
            (FileSortColumn::Size, size_width),
            (FileSortColumn::Modified, modified_width),
        ] {
            let button = egui::Button::new(sort.label(column)).frame(false);
            if ui.add_sized([width, 20.0], button).clicked() {
                sort.click(column);
            }
        }
    });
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

#[derive(Clone, Debug)]
struct LocalDragPayload {
    paths: Vec<String>,
}

#[derive(Clone, Debug)]
struct RemoteDragPayload {
    session_id: Uuid,
    paths: Vec<String>,
}

#[derive(Clone, Debug)]
enum FileDropPayload {
    Local(LocalDragPayload),
    Remote(RemoteDragPayload),
}

fn release_file_drop_payload(response: &egui::Response) -> Option<std::sync::Arc<FileDropPayload>> {
    response.dnd_release_payload()
}

fn visible_drop_target_rect(ui: &Ui, response: &egui::Response) -> Option<egui::Rect> {
    let rect = response.rect.intersect(ui.clip_rect());
    rect.is_positive().then_some(rect)
}

fn file_drop_hover_label(response: &egui::Response, is_remote_pane: bool) -> Option<&'static str> {
    if let Some(payload) = response.dnd_hover_payload::<FileDropPayload>() {
        return match (&*payload, is_remote_pane) {
            (FileDropPayload::Remote(_), false) => Some("Drop to download"),
            (FileDropPayload::Local(_), false) => Some("Drop to move"),
            (FileDropPayload::Local(_), true) => Some("Drop to upload"),
            (FileDropPayload::Remote(_), true) => Some("Drop to move"),
        };
    }
    let external_file_hover = response.contains_pointer()
        && !response
            .ctx
            .input(|input| input.raw.hovered_files.is_empty());
    (is_remote_pane && external_file_hover).then_some("Drop to upload")
}

fn paint_file_drop_target(ui: &Ui, response: &egui::Response, is_remote_pane: bool, label: bool) {
    let Some(hover_label) = file_drop_hover_label(response, is_remote_pane) else {
        return;
    };
    let Some(rect) = visible_drop_target_rect(ui, response) else {
        return;
    };
    let accent = Color32::from_rgb(40, 120, 220);
    ui.painter()
        .rect_filled(rect, 4.0, Color32::from_rgba_unmultiplied(40, 120, 220, 24));
    ui.painter().rect_stroke(
        rect,
        4.0,
        egui::Stroke::new(2.0, accent),
        egui::StrokeKind::Inside,
    );
    if label {
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            hover_label,
            egui::FontId::proportional(16.0),
            ui.visuals().strong_text_color(),
        );
    }
}

fn full_width_file_row(ui: &mut Ui, selected: bool, label: String) -> egui::Response {
    let size = [ui.available_width(), ui.spacing().interact_size.y];
    ui.add_sized(
        size,
        egui::Button::selectable(selected, RichText::new(label).monospace())
            .sense(egui::Sense::click_and_drag()),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MoveValidation {
    Valid,
    NoOp,
    Invalid,
}

fn canonical_or_original(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn normalize_preserving_final_component(path: &Path) -> PathBuf {
    if let Some(file_name) = path.file_name() {
        let parent = path.parent().unwrap_or_else(|| Path::new("/"));
        canonical_or_original(parent).join(file_name)
    } else {
        canonical_or_original(path)
    }
}

fn validate_local_move(source: &str, target_directory: &str) -> MoveValidation {
    let source_path = Path::new(source);
    let Some(file_name) = source_path.file_name() else {
        return MoveValidation::Invalid;
    };
    let parent = source_path.parent().unwrap_or_else(|| Path::new("/"));
    let canonical_parent = canonical_or_original(parent);
    let normalized_source = canonical_parent.join(file_name);
    let target_path = Path::new(target_directory);
    let normalized_target = normalize_preserving_final_component(target_path);
    let resolved_target = canonical_or_original(target_path);

    if canonical_parent == resolved_target {
        return MoveValidation::NoOp;
    }
    if normalized_source == normalized_target || normalized_target.starts_with(&normalized_source) {
        return MoveValidation::Invalid;
    }
    let source_is_symlink = std::fs::symlink_metadata(source_path)
        .is_ok_and(|metadata| metadata.file_type().is_symlink());
    if !source_is_symlink {
        if let Ok(resolved_source) = std::fs::canonicalize(source_path) {
            if resolved_target == resolved_source || resolved_target.starts_with(&resolved_source) {
                return MoveValidation::Invalid;
            }
        }
    }
    MoveValidation::Valid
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
                config: settings.to_record(known_hosts.display().to_string()),
            });
        } else {
            startup_error = Some("known_hosts path could not be prepared".to_string());
        }

        let local_path = settings.default_local_path.clone();
        platform::spawn_list_local_directory(PathBuf::from(&local_path), event_sender.clone());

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

    fn reload_local(&mut self) {
        self.local.loading = true;
        platform::spawn_list_local_directory(
            PathBuf::from(&self.local.current_path),
            self.event_sender.clone(),
        );
    }

    fn navigate_local(&mut self, path: String) {
        if path == self.local.current_path {
            self.reload_local();
            return;
        }
        self.local.history.record(&self.local.current_path.clone());
        self.local.current_path = path;
        self.local.selected.clear();
        self.local.selection_anchor = None;
        self.reload_local();
    }

    fn local_parent(&self) -> Option<String> {
        Path::new(&self.local.current_path)
            .parent()
            .map(|path| path.display().to_string())
    }

    fn remote_parent(path: &str) -> Option<String> {
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() || trimmed == "/" {
            return None;
        }
        match trimmed.rfind('/') {
            Some(0) => Some("/".to_string()),
            Some(index) => Some(trimmed[..index].to_string()),
            None => None,
        }
    }

    fn join_remote(parent: &str, name: &str) -> String {
        if parent.ends_with('/') {
            format!("{parent}{name}")
        } else {
            format!("{parent}/{name}")
        }
    }

    fn remote_dirname(path: &str) -> String {
        Self::remote_parent(path).unwrap_or_else(|| "/".to_string())
    }

    fn remote_basename(path: &str) -> String {
        path.trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(path)
            .to_string()
    }

    fn validate_remote_move(source: &str, target_directory: &str) -> MoveValidation {
        let normalized_source = source.trim_end_matches('/');
        if normalized_source.is_empty() || normalized_source == "/" {
            return MoveValidation::Invalid;
        }
        let target_trimmed = target_directory.trim_end_matches('/');
        let normalized_target = if target_trimmed.is_empty() {
            "/"
        } else {
            target_trimmed
        };
        if normalized_source == normalized_target {
            return MoveValidation::Invalid;
        }
        if Self::remote_parent(normalized_source).as_deref() == Some(normalized_target) {
            return MoveValidation::NoOp;
        }
        if normalized_target != "/"
            && normalized_target.starts_with(&format!("{normalized_source}/"))
        {
            return MoveValidation::Invalid;
        }
        MoveValidation::Valid
    }

    fn move_local_paths(&mut self, paths: &[String], target_directory: &str) {
        let mut has_invalid_move = false;
        for source in paths {
            match validate_local_move(source, target_directory) {
                MoveValidation::NoOp => {}
                MoveValidation::Invalid => has_invalid_move = true,
                MoveValidation::Valid => {
                    if let Some(name) = Path::new(source).file_name() {
                        platform::spawn_local_operation(
                            LocalOperation::Move,
                            PathBuf::from(source),
                            Some(Path::new(target_directory).join(name)),
                            self.event_sender.clone(),
                        );
                    }
                }
            }
        }
        if has_invalid_move {
            self.action_error = Some("移動先がsource自身またはsourceの配下です".to_string());
        }
    }

    fn move_remote_paths(&mut self, paths: &[String], target_directory: &str, rust_id: u64) {
        let mut has_invalid_move = false;
        for source in paths {
            match Self::validate_remote_move(source, target_directory) {
                MoveValidation::NoOp => {}
                MoveValidation::Invalid => has_invalid_move = true,
                MoveValidation::Valid => {
                    let name = Self::remote_basename(source);
                    self.backend.send(BackendCommand::RenameNoOverwrite {
                        session_id: rust_id,
                        from: source.clone(),
                        to: Self::join_remote(target_directory, &name),
                    });
                }
            }
        }
        if has_invalid_move {
            self.action_error = Some("移動先がsource自身またはsourceの配下です".to_string());
        }
    }

    fn handle_local_drop_payload(&mut self, payload: &FileDropPayload, target_directory: &str) {
        match payload {
            FileDropPayload::Local(payload) => {
                self.move_local_paths(&payload.paths, target_directory);
            }
            FileDropPayload::Remote(payload) => {
                let active_id = self.active_session().map(|session| session.ui_id);
                if active_id != Some(payload.session_id) {
                    self.action_error =
                        Some("ドラッグ元のセッションがアクティブではありません".to_string());
                    return;
                }
                let Some(rust_id) = self.active_session().and_then(|session| session.rust_id)
                else {
                    return;
                };
                for remote_path in payload.paths.iter() {
                    let name = Self::remote_basename(remote_path);
                    self.request_transfer(PendingOverwrite {
                        session_id: rust_id,
                        direction: TransferDirectionItem::Download,
                        source_path: remote_path.to_string(),
                        destination_directory: target_directory.to_string(),
                        destination_label: Path::new(target_directory)
                            .join(name)
                            .display()
                            .to_string(),
                    });
                }
            }
        }
    }

    fn handle_remote_drop_payload(&mut self, payload: &FileDropPayload, target_directory: &str) {
        let Some((active_ui_id, rust_id)) = self
            .active_session()
            .and_then(|session| session.rust_id.map(|rust_id| (session.ui_id, rust_id)))
        else {
            return;
        };
        match payload {
            FileDropPayload::Local(payload) => {
                for local_path in payload.paths.iter() {
                    let name = Path::new(local_path)
                        .file_name()
                        .map(|name| name.to_string_lossy().to_string())
                        .unwrap_or_else(|| "item".to_string());
                    self.request_transfer(PendingOverwrite {
                        session_id: rust_id,
                        direction: TransferDirectionItem::Upload,
                        source_path: local_path.clone(),
                        destination_directory: target_directory.to_string(),
                        destination_label: Self::join_remote(target_directory, &name),
                    });
                }
            }
            FileDropPayload::Remote(payload) => {
                if active_ui_id != payload.session_id {
                    self.action_error =
                        Some("ドラッグ元のセッションがアクティブではありません".to_string());
                    return;
                }
                self.move_remote_paths(&payload.paths, target_directory, rust_id);
            }
        }
    }

    fn navigate_remote(&mut self, path: String) {
        let mut command = None;
        if let Some(session) = self.active_session_mut() {
            if session.remote_path != path {
                session.remote_history.record(&session.remote_path.clone());
                session.remote_path = path.clone();
                session.selected_remote.clear();
                session.selection_anchor = None;
            }
            session.remote_loading = true;
            if let Some(rust_id) = session.rust_id {
                command = Some((rust_id, path));
            }
        }
        if let Some((session_id, path)) = command {
            self.backend
                .send(BackendCommand::ListDirectory { session_id, path });
        }
    }

    fn refresh_remote(&mut self) {
        let mut command = None;
        if let Some(session) = self.active_session_mut() {
            session.remote_loading = true;
            if let Some(rust_id) = session.rust_id {
                command = Some((rust_id, session.remote_path.clone()));
            }
        }
        if let Some((session_id, path)) = command {
            self.backend
                .send(BackendCommand::ListDirectory { session_id, path });
        }
    }

    fn persist_profiles(&mut self) {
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

    fn persist_bookmarks(&mut self) {
        if let Err(error) = data::save_bookmarks(&self.bookmarks) {
            self.action_error = Some(format!("ブックマークを保存できません: {error}"));
        }
    }

    fn persist_settings(&mut self) {
        if let Err(error) = data::save_settings(&self.settings) {
            self.action_error = Some(format!("設定を保存できません: {error}"));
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

    fn start_connect_selected(&mut self) {
        let Some(profile) = self.active_profile().cloned() else {
            self.action_error = Some("接続するプロファイルを選択してください".to_string());
            return;
        };
        self.prepare_connect(profile);
    }

    fn prepare_connect(&mut self, profile: ConnectionProfileData) {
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
        let auth_type = match pending.profile.auth_kind {
            AuthKind::Password => AuthTypeRecord::Password {
                password: SecretCredential::new(
                    pending
                        .password
                        .take()
                        .map(zeroizing_into_string)
                        .unwrap_or_default(),
                ),
            },
            AuthKind::PrivateKey => AuthTypeRecord::PrivateKey {
                key_path: pending.profile.private_key_path.clone().unwrap_or_default(),
                passphrase: pending
                    .passphrase
                    .take()
                    .map(zeroizing_into_string)
                    .map(SecretCredential::new),
            },
        };
        let record = ConnectionProfileRecord {
            host: pending.profile.host.clone(),
            port: pending.profile.port,
            username: pending.profile.username.clone(),
            auth_type,
        };
        let request_id = Uuid::new_v4();
        self.sessions
            .push(GuiSession::connecting(request_id, pending.profile.id));
        self.set_active_session(Some(request_id));
        self.backend.send(BackendCommand::Connect {
            request_id,
            profile: record,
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

    fn disconnect_active(&mut self) {
        if let Some(ui_id) = self.active_session().map(|session| session.ui_id) {
            self.disconnect_ui_session(ui_id);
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

    fn overwrite_policy(&self, replace_confirmed: bool) -> TransferOverwritePolicyRecord {
        match self.settings.transfer_overwrite_policy {
            OverwritePreference::Replace => TransferOverwritePolicyRecord::Replace,
            OverwritePreference::Ask if replace_confirmed => TransferOverwritePolicyRecord::Replace,
            OverwritePreference::Ask | OverwritePreference::FailIfExists => {
                TransferOverwritePolicyRecord::FailIfExists
            }
        }
    }

    fn enqueue_transfer(&mut self, pending: PendingOverwrite, replace_confirmed: bool) {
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

    fn request_transfer(&mut self, pending: PendingOverwrite) {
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

    fn upload_selected(&mut self) {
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

    fn download_selected(&mut self) {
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

    fn start_remote_edit(&mut self, remote_path: String) {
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
            overwrite_policy: TransferOverwritePolicyRecord::Replace,
        });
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
                let prompts: Vec<(String, bool)> = request
                    .prompts
                    .into_iter()
                    .map(|prompt| (prompt.text, prompt.echo))
                    .collect();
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
                            session.error = Some(error.to_string());
                            self.action_error = Some(error.to_string());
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
                            session.error = Some(error.to_string());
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
                            session.error = Some(error.to_string());
                            self.action_error = Some(error.to_string());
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
                self.known_hosts_status = Some(match result {
                    Ok(status) => status,
                    Err(error) => error.to_string(),
                });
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

    fn handle_transfer_queue(&mut self, queue: Vec<TransferTaskItem>) {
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

    fn update_remote_edits_from_transfers(&mut self) {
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
        match platform::watch_remote_edit_file(edit.local_path.clone(), self.event_sender.clone()) {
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
                overwrite_policy: TransferOverwritePolicyRecord::Replace,
            });
            true
        } else {
            false
        }
    }

    fn handle_remote_edit_watch(&mut self, event: RemoteEditWatchEvent) {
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

    fn stop_remote_edit(&mut self, id: Uuid) {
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

    fn stop_all_remote_edits(&mut self) {
        let ids: Vec<Uuid> = self.remote_edits.keys().copied().collect();
        for id in ids {
            self.stop_remote_edit(id);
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

fn format_bytes(bytes: u64) -> String {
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

fn format_time(seconds: Option<u64>) -> String {
    let Some(seconds) = seconds else {
        return "-".to_string();
    };
    let Ok(time) = time::OffsetDateTime::from_unix_timestamp(seconds as i64) else {
        return "-".to_string();
    };
    time.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| seconds.to_string())
}

fn ellipsize_middle(text: &str, max_chars: usize) -> String {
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

fn local_info_text(item: &LocalFileItem) -> String {
    format!(
        "path: {}\nsize: {}\nmodified: {}\npermissions: {}\nsymlink: {}",
        item.path,
        format_bytes(item.size),
        format_time(item.modified_at_secs),
        item.permissions
            .map(|mode| format!("{mode:o}"))
            .unwrap_or_else(|| "-".to_string()),
        item.is_symlink
    )
}

fn file_item_visible(name: &str, show_hidden: bool, filter: &str) -> bool {
    (show_hidden || !name.starts_with('.'))
        && (filter.is_empty() || name.to_lowercase().contains(filter))
}

fn remote_info_text(item: &RemoteFileItem) -> String {
    format!(
        "path: {}\nsize: {}\nmodified: {}\npermissions: {}\nuid/gid: {}/{}\nsymlink: {}",
        item.path,
        format_bytes(item.size),
        format_time(item.modified_at_secs),
        item.permissions
            .map(|mode| format!("{mode:o}"))
            .unwrap_or_else(|| "-".to_string()),
        item.uid
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".to_string()),
        item.gid
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".to_string()),
        item.symlink_target
            .clone()
            .unwrap_or_else(|| "-".to_string())
    )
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

fn main_text_input_focused(ctx: &egui::Context) -> bool {
    const TEXT_INPUT_IDS: &[&str] = &[
        "local-path-edit",
        "local-filter-edit",
        "remote-path-edit",
        "remote-filter-edit",
    ];
    ctx.memory(|memory| memory.focused())
        .is_some_and(|focused| {
            TEXT_INPUT_IDS
                .iter()
                .any(|id| focused == egui::Id::new(*id))
        })
}

fn file_open_enter_allowed(ctx: &egui::Context) -> bool {
    ctx.memory(|memory| memory.focused().is_none())
}

impl DockBridgeApp {
    fn clear_keyboard_focus(ctx: &egui::Context) {
        if let Some(id) = ctx.memory(|memory| memory.focused()) {
            ctx.memory_mut(|memory| memory.surrender_focus(id));
        }
    }

    fn update_focused_pane(&mut self, ctx: &egui::Context) {
        let Some(pointer) = ctx.pointer_hover_pos() else {
            return;
        };
        if self
            .remote_pane_rect
            .is_some_and(|rect| rect.contains(pointer))
            && self.active_session().is_some_and(GuiSession::is_connected)
        {
            self.focused_pane = PaneFocus::Remote;
        } else if self
            .local_pane_rect
            .is_some_and(|rect| rect.contains(pointer))
        {
            self.focused_pane = PaneFocus::Local;
        }
    }

    fn navigate_back_local(&mut self) {
        if let Some(target) = self.local.history.back(&self.local.current_path) {
            self.local.current_path = target;
            self.local.selected.clear();
            self.local.selection_anchor = None;
            self.reload_local();
        }
    }

    fn navigate_forward_local(&mut self) {
        if let Some(target) = self.local.history.forward(&self.local.current_path) {
            self.local.current_path = target;
            self.local.selected.clear();
            self.local.selection_anchor = None;
            self.reload_local();
        }
    }

    fn navigate_up_local(&mut self) {
        if let Some(parent) = self.local_parent() {
            self.navigate_local(parent);
        }
    }

    fn navigate_back_remote(&mut self) {
        if let Some(session) = self.active_session_mut() {
            if let Some(target) = session.remote_history.back(&session.remote_path) {
                session.remote_path = target;
                session.selected_remote.clear();
                session.selection_anchor = None;
                session.remote_loading = true;
            }
        }
        self.refresh_remote();
    }

    fn navigate_forward_remote(&mut self) {
        if let Some(session) = self.active_session_mut() {
            if let Some(target) = session.remote_history.forward(&session.remote_path) {
                session.remote_path = target;
                session.selected_remote.clear();
                session.selection_anchor = None;
                session.remote_loading = true;
            }
        }
        self.refresh_remote();
    }

    fn navigate_up_remote(&mut self) {
        let parent = self
            .active_session()
            .and_then(|session| Self::remote_parent(&session.remote_path));
        if let Some(parent) = parent {
            self.navigate_remote(parent);
        }
    }

    fn focused_remote_is_connected(&self) -> bool {
        self.focused_pane == PaneFocus::Remote
            && self.active_session().is_some_and(GuiSession::is_connected)
    }

    fn request_delete_focused(&mut self) {
        match self.focused_pane {
            PaneFocus::Local => {
                if self.local.selected.len() != 1 {
                    return;
                }
                let Some(path) = self.local.selected.iter().next() else {
                    return;
                };
                let filter = self.local.filter.to_lowercase();
                let visible = self.local.entries.iter().any(|item| {
                    item.path == *path
                        && file_item_visible(&item.name, self.settings.show_hidden_files, &filter)
                });
                if visible {
                    self.local_delete_target = Some(path.clone());
                }
            }
            PaneFocus::Remote => {
                let Some(session) = self.active_session() else {
                    return;
                };
                if session.selected_remote.len() != 1 {
                    return;
                }
                let Some(path) = session.selected_remote.iter().next().cloned() else {
                    return;
                };
                let Some(item) = session.remote_entries.iter().find(|item| item.path == path)
                else {
                    return;
                };
                let filter = session.remote_filter.to_lowercase();
                if !file_item_visible(&item.name, session.show_hidden, &filter) {
                    return;
                }
                self.remote_delete_target = session.rust_id.map(|session_id| RemoteDeleteTarget {
                    path,
                    recursive: item.is_directory,
                    session_id,
                });
            }
        }
    }

    fn show_info_focused(&mut self) {
        match self.focused_pane {
            PaneFocus::Local => {
                if self.local.selected.len() != 1 {
                    return;
                }
                let Some(path) = self.local.selected.iter().next() else {
                    return;
                };
                let filter = self.local.filter.to_lowercase();
                if let Some(item) = self.local.entries.iter().find(|item| {
                    item.path == *path
                        && file_item_visible(&item.name, self.settings.show_hidden_files, &filter)
                }) {
                    self.info_item = Some(local_info_text(item));
                }
            }
            PaneFocus::Remote => {
                let Some(session) = self.active_session() else {
                    return;
                };
                if session.selected_remote.len() != 1 {
                    return;
                }
                let Some(path) = session.selected_remote.iter().next() else {
                    return;
                };
                let filter = session.remote_filter.to_lowercase();
                if let Some(item) = session.remote_entries.iter().find(|item| {
                    item.path == *path
                        && file_item_visible(&item.name, session.show_hidden, &filter)
                }) {
                    self.info_item = Some(remote_info_text(item));
                }
            }
        }
    }

    fn open_focused_selection(&mut self) {
        match self.focused_pane {
            PaneFocus::Local => {
                if self.local.selected.len() != 1 {
                    return;
                }
                let Some(path) = self.local.selected.iter().next().cloned() else {
                    return;
                };
                let filter = self.local.filter.to_lowercase();
                let Some(item) = self.local.entries.iter().find(|item| {
                    item.path == path
                        && file_item_visible(&item.name, self.settings.show_hidden_files, &filter)
                }) else {
                    return;
                };
                if item.is_directory {
                    self.navigate_local(item.path.clone());
                } else if let Err(error) = platform::open_path(Path::new(&item.path)) {
                    self.action_error = Some(error);
                }
            }
            PaneFocus::Remote => {
                let Some(session) = self.active_session() else {
                    return;
                };
                if session.selected_remote.len() != 1 {
                    return;
                }
                let Some(path) = session.selected_remote.iter().next().cloned() else {
                    return;
                };
                let filter = session.remote_filter.to_lowercase();
                let Some(item) = session.remote_entries.iter().find(|item| {
                    item.path == path && file_item_visible(&item.name, session.show_hidden, &filter)
                }) else {
                    return;
                };
                if item.is_directory || item.symlink_target_is_dir == Some(true) {
                    self.navigate_remote(item.path.clone());
                } else {
                    self.start_remote_edit(item.path.clone());
                }
            }
        }
    }

    fn handle_keyboard_shortcuts(&mut self, ctx: &egui::Context) {
        let dialog_open = self.profile_form.is_some()
            || self.pending_connect.is_some()
            || self.host_key_prompt.is_some()
            || self.kbd_prompt.is_some()
            || !self.pending_overwrites.is_empty()
            || self.show_settings
            || self.show_go_to_local
            || self.show_go_to_remote
            || self.rename_target.is_some()
            || self.mkdir_target.is_some()
            || self.chmod_target.is_some()
            || self.info_item.is_some()
            || self.local_delete_target.is_some()
            || self.remote_delete_target.is_some()
            || !self.external_sftp_requests.is_empty()
            || self.update_message.is_some();
        if dialog_open || main_text_input_focused(ctx) {
            return;
        }
        let enter = file_open_enter_allowed(ctx)
            && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
        let (
            command,
            shift,
            refresh,
            upload,
            download,
            connect_key,
            copy_event,
            settings,
            new_folder,
            hidden,
            go_to,
            navigate_back,
            navigate_forward,
            navigate_up,
            delete,
            info,
        ) = ctx.input_mut(|input| {
            (
                input.modifiers.command,
                input.modifiers.shift,
                input.consume_key(egui::Modifiers::COMMAND, egui::Key::R),
                input.consume_key(egui::Modifiers::COMMAND, egui::Key::U),
                input.consume_key(
                    egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
                    egui::Key::D,
                ),
                input.consume_key(
                    egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
                    egui::Key::C,
                ),
                input
                    .events
                    .iter()
                    .any(|event| matches!(event, egui::Event::Copy)),
                input.consume_key(egui::Modifiers::COMMAND, egui::Key::Comma),
                input.consume_key(
                    egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
                    egui::Key::N,
                ),
                input.consume_key(
                    egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
                    egui::Key::Period,
                ),
                input.consume_key(
                    egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
                    egui::Key::G,
                ),
                input.consume_key(egui::Modifiers::COMMAND, egui::Key::OpenBracket),
                input.consume_key(egui::Modifiers::COMMAND, egui::Key::CloseBracket),
                input.consume_key(egui::Modifiers::COMMAND, egui::Key::ArrowUp),
                input.consume_key(egui::Modifiers::COMMAND, egui::Key::Delete)
                    || input.consume_key(egui::Modifiers::COMMAND, egui::Key::Backspace),
                input.consume_key(egui::Modifiers::COMMAND, egui::Key::I),
            )
        });
        if enter {
            self.open_focused_selection();
        }
        if !command {
            return;
        }
        if refresh {
            self.reload_local();
            self.refresh_remote();
        }
        if upload {
            self.upload_selected();
        }
        if download {
            self.download_selected();
        }
        let connect_copy_event = copy_event && command && shift;
        if connect_key || connect_copy_event {
            if self.active_session().is_some_and(GuiSession::is_connected) {
                self.disconnect_active();
            } else {
                self.start_connect_selected();
            }
        }
        if settings {
            self.settings_draft = Some(self.settings.clone());
            self.show_settings = true;
        }
        if navigate_back {
            if self.focused_remote_is_connected() {
                self.navigate_back_remote();
            } else {
                self.navigate_back_local();
            }
        }
        if navigate_forward {
            if self.focused_remote_is_connected() {
                self.navigate_forward_remote();
            } else {
                self.navigate_forward_local();
            }
        }
        if navigate_up {
            if self.focused_remote_is_connected() {
                self.navigate_up_remote();
            } else {
                self.navigate_up_local();
            }
        }
        if delete {
            self.request_delete_focused();
        }
        if info {
            self.show_info_focused();
        }
        if new_folder {
            self.mkdir_target = Some(if self.focused_remote_is_connected() {
                if let Some(session) = self.active_session() {
                    MkdirTarget {
                        is_local: false,
                        name: String::new(),
                        session_id: session.rust_id,
                        remote_directory: Some(session.remote_path.clone()),
                    }
                } else {
                    MkdirTarget {
                        is_local: true,
                        name: String::new(),
                        session_id: None,
                        remote_directory: None,
                    }
                }
            } else {
                MkdirTarget {
                    is_local: true,
                    name: String::new(),
                    session_id: None,
                    remote_directory: None,
                }
            });
        }
        if hidden {
            self.settings.show_hidden_files = !self.settings.show_hidden_files;
            let show_hidden = self.settings.show_hidden_files;
            if let Some(session) = self.active_session_mut() {
                session.show_hidden = show_hidden;
            }
            self.persist_settings();
        }
        if go_to {
            if self.focused_remote_is_connected() {
                self.go_to_input = self
                    .active_session()
                    .map(|session| session.remote_path.clone())
                    .unwrap_or_else(|| "/".to_string());
                self.show_go_to_remote = true;
            } else {
                self.go_to_input = self.local.current_path.clone();
                self.show_go_to_local = true;
            }
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped = ctx.input(|input| input.raw.dropped_files.clone());
        if dropped.is_empty() {
            return;
        }
        let pointer = ctx.input(|input| input.pointer.hover_pos());
        let drop_on_remote = self
            .remote_pane_rect
            .zip(pointer)
            .is_some_and(|(rect, pos)| rect.contains(pos));
        if !drop_on_remote || self.active_session().is_none() {
            return;
        }
        let Some(session) = self.active_session() else {
            return;
        };
        let Some(rust_id) = session.rust_id else {
            return;
        };
        let current_remote_dir = session.remote_path.clone();
        let remote_dir = pointer
            .and_then(|pos| {
                self.remote_directory_drop_targets
                    .iter()
                    .find(|(rect, _)| rect.contains(pos))
                    .map(|(_, path)| path.clone())
            })
            .unwrap_or(current_remote_dir);
        for file in dropped {
            let path = file.path();
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| "dropped-item".to_string());
            self.request_transfer(PendingOverwrite {
                session_id: rust_id,
                direction: TransferDirectionItem::Upload,
                source_path: path.display().to_string(),
                destination_directory: remote_dir.clone(),
                destination_label: Self::join_remote(&remote_dir, &name),
            });
        }
    }

    fn draw_top_panel(&mut self, ui: &mut Ui) {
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

    fn draw_sidebar(&mut self, ui: &mut Ui) {
        egui::Panel::left("connection_sidebar")
            .resizable(true)
            .default_size(260.0)
            .min_size(210.0)
            .show(ui, |ui| {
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

    fn draw_local_pane(&mut self, ui: &mut Ui) {
        let pane_response = ui.vertical(|ui| {
            ui.horizontal(|ui| {
                ui.heading("Local");
                if self.local.loading {
                    ui.spinner();
                }
            });
            ui.horizontal_wrapped(|ui| {
                if ui.button("←").clicked() {
                    self.navigate_back_local();
                }
                if ui.button("→").clicked() {
                    self.navigate_forward_local();
                }
                if ui.button("Up").clicked() {
                    self.navigate_up_local();
                }
                if ui.button("Reload").clicked() {
                    self.reload_local();
                }
                if ui.button("Go To").clicked() {
                    self.go_to_input = self.local.current_path.clone();
                    self.show_go_to_local = true;
                }
                if ui.button("Bookmark").clicked() {
                    self.add_bookmark(BookmarkPane::Local, self.local.current_path.clone(), None);
                }
                if ui.button("New Folder").clicked() {
                    self.mkdir_target = Some(MkdirTarget {
                        is_local: true,
                        name: String::new(),
                        session_id: None,
                        remote_directory: None,
                    });
                }
            });
            let mut navigate_path = None;
            {
                let response = ui.add_sized(
                    [ui.available_width(), 22.0],
                    TextEdit::singleline(&mut self.local.path_edit)
                        .id(egui::Id::new("local-path-edit")),
                );
                if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                    navigate_path = Some(self.local.path_edit.clone());
                }
                if !response.has_focus() {
                    self.local.path_edit = self.local.current_path.clone();
                }
            }
            if let Some(path) = navigate_path {
                self.navigate_local(path);
            }
            ui.horizontal(|ui| {
                ui.label("Filter");
                ui.add(
                    TextEdit::singleline(&mut self.local.filter)
                        .id(egui::Id::new("local-filter-edit"))
                        .desired_width(180.0),
                );
                ui.checkbox(&mut self.settings.show_hidden_files, "hidden files");
            });
            self.draw_bookmark_menu(ui, BookmarkPane::Local);
            if let Some(error) = &self.local.error {
                ui.colored_label(Color32::LIGHT_RED, error);
            }

            draw_file_sort_header(ui, &mut self.local.sort);
            let mut entries = self.local.entries.clone();
            sort_local_entries(&mut entries, self.local.sort);
            let selected_local_paths = self.local.selected.clone();
            let filter = self.local.filter.to_lowercase();
            let show_hidden = self.settings.show_hidden_files;
            let mut navigate_to = None;
            let mut open_item = None;
            #[cfg(target_os = "macos")]
            let mut quick_look_item = None;
            let mut reveal_item = None;
            let mut rename_item = None;
            let mut delete_item = None;
            let mut upload_items = Vec::new();
            let mut local_info_item = None;
            let mut local_row_drops = Vec::new();
            let visible_local_paths = entries
                .iter()
                .filter(|item| {
                    (show_hidden || !item.name.starts_with('.'))
                        && (filter.is_empty() || item.name.to_lowercase().contains(&filter))
                })
                .map(|item| item.path.clone())
                .collect::<Vec<_>>();
            let selected_visible_local_paths =
                visible_selected_paths(&selected_local_paths, &visible_local_paths);
            let (local_drop_response, dropped_payload) =
                ui.dnd_drop_zone(egui::Frame::default(), |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("local-file-list")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            if let Some(parent) = self.local_parent() {
                                let response = full_width_file_row(
                                    ui,
                                    false,
                                    "[..] 親ディレクトリ".to_string(),
                                );
                                if response.double_clicked() {
                                    navigate_to = Some(parent.clone());
                                }
                                if let Some(payload) = release_file_drop_payload(&response) {
                                    local_row_drops.push((parent, payload));
                                }
                                paint_file_drop_target(ui, &response, false, false);
                            }
                            for item in entries.iter().filter(|item| {
                                (show_hidden || !item.name.starts_with('.'))
                                    && (filter.is_empty()
                                        || item.name.to_lowercase().contains(&filter))
                            }) {
                                let selected = self.local.selected.contains(&item.path);
                                let kind = if item.is_directory {
                                    "dir"
                                } else if item.is_symlink {
                                    "link"
                                } else {
                                    "file"
                                };
                                let label = format!(
                                    "{kind:4} {:42} {:>10} {}",
                                    item.name,
                                    format_bytes(item.size),
                                    format_time(item.modified_at_secs)
                                );
                                let response = full_width_file_row(ui, selected, label);
                                if response.drag_started() {
                                    let drag_paths = if selected
                                        && selected_visible_local_paths.contains(&item.path)
                                    {
                                        selected_visible_local_paths.clone()
                                    } else {
                                        vec![item.path.clone()]
                                    };
                                    response.dnd_set_drag_payload(FileDropPayload::Local(
                                        LocalDragPayload { paths: drag_paths },
                                    ));
                                }
                                if item.is_directory {
                                    if let Some(payload) = release_file_drop_payload(&response) {
                                        local_row_drops.push((item.path.clone(), payload));
                                    }
                                    paint_file_drop_target(ui, &response, false, false);
                                }
                                if response.clicked() {
                                    Self::clear_keyboard_focus(ui.ctx());
                                    let multi = ui.input(|input| {
                                        input.modifiers.ctrl || input.modifiers.mac_cmd
                                    });
                                    let shift = ui.input(|input| input.modifiers.shift);
                                    select_file_item(
                                        &mut self.local.selected,
                                        &mut self.local.selection_anchor,
                                        &visible_local_paths,
                                        &item.path,
                                        multi,
                                        shift,
                                    );
                                }
                                if response.double_clicked() {
                                    if item.is_directory {
                                        navigate_to = Some(item.path.clone());
                                    } else {
                                        open_item = Some(item.path.clone());
                                    }
                                }
                                response.context_menu(|ui| {
                                    if ui.button("Copy Path").clicked() {
                                        ui.ctx().copy_text(item.path.clone());
                                        ui.close();
                                    }
                                    if ui.button("開く").clicked() {
                                        open_item = Some(item.path.clone());
                                        ui.close();
                                    }
                                    #[cfg(target_os = "macos")]
                                    if !item.is_directory && ui.button("Quick Look").clicked() {
                                        quick_look_item = Some(item.path.clone());
                                        ui.close();
                                    }
                                    if ui.button("ファイルマネージャーで表示").clicked()
                                    {
                                        reveal_item = Some(item.path.clone());
                                        ui.close();
                                    }
                                    let upload_selection = selected
                                        && selected_visible_local_paths.len() > 1
                                        && selected_visible_local_paths.contains(&item.path);
                                    let upload_label = if upload_selection {
                                        format!(
                                            "Upload {} Items",
                                            selected_visible_local_paths.len()
                                        )
                                    } else {
                                        "Upload".to_string()
                                    };
                                    if ui.button(upload_label).clicked() {
                                        upload_items = if upload_selection {
                                            selected_visible_local_paths.clone()
                                        } else {
                                            vec![item.path.clone()]
                                        };
                                        ui.close();
                                    }
                                    if ui.button("Rename").clicked() {
                                        rename_item = Some((item.path.clone(), item.name.clone()));
                                        ui.close();
                                    }
                                    if ui.button("Delete").clicked() {
                                        delete_item = Some(item.path.clone());
                                        ui.close();
                                    }
                                    if ui.button("Info").clicked() {
                                        local_info_item = Some(format!(
                                "path: {}\nsize: {}\nmodified: {}\npermissions: {}\nsymlink: {}",
                                item.path,
                                format_bytes(item.size),
                                format_time(item.modified_at_secs),
                                item.permissions
                                    .map(|mode| format!("{mode:o}"))
                                    .unwrap_or_else(|| "-".to_string()),
                                item.is_symlink
                            ));
                                        ui.close();
                                    }
                                });
                            }
                        });
                });
            self.local_pane_rect = Some(local_drop_response.response.rect);
            paint_file_drop_target(ui, &local_drop_response.response, false, true);

            for (target_directory, payload) in local_row_drops {
                self.handle_local_drop_payload(&payload, &target_directory);
            }
            if let Some(payload) = dropped_payload {
                let target_directory = self.local.current_path.clone();
                self.handle_local_drop_payload(&payload, &target_directory);
            }

            if let Some(path) = navigate_to {
                self.navigate_local(path);
            }
            if let Some(path) = open_item {
                if let Err(error) = platform::open_path(Path::new(&path)) {
                    self.action_error = Some(error);
                }
            }
            #[cfg(target_os = "macos")]
            if let Some(path) = quick_look_item {
                if let Err(error) = platform::quick_look_path(Path::new(&path)) {
                    self.action_error = Some(error);
                }
            }
            if let Some(path) = reveal_item {
                if let Err(error) = platform::reveal_path(Path::new(&path)) {
                    self.action_error = Some(error);
                }
            }
            if let Some((path, name)) = rename_item {
                self.rename_target = Some(RenameTarget {
                    is_local: true,
                    path,
                    name,
                    session_id: None,
                });
            }
            if let Some(path) = delete_item {
                self.local_delete_target = Some(path);
            }
            if !upload_items.is_empty() {
                if let Some((session, rust_id)) = self
                    .active_session()
                    .and_then(|session| session.rust_id.map(|rust_id| (session, rust_id)))
                {
                    let remote_dir = session.remote_path.clone();
                    for path in upload_items {
                        let name = Path::new(&path)
                            .file_name()
                            .map(|name| name.to_string_lossy().to_string())
                            .unwrap_or_else(|| "item".to_string());
                        self.request_transfer(PendingOverwrite {
                            session_id: rust_id,
                            direction: TransferDirectionItem::Upload,
                            source_path: path,
                            destination_directory: remote_dir.clone(),
                            destination_label: Self::join_remote(&remote_dir, &name),
                        });
                    }
                }
            }
            if let Some(info) = local_info_item {
                self.info_item = Some(info);
            }
        });
        self.local_pane_rect = Some(pane_response.response.rect);
    }

    fn draw_remote_pane(&mut self, ui: &mut Ui) {
        self.remote_directory_drop_targets.clear();
        let pane_response = ui.vertical(|ui| {
            ui.horizontal(|ui| {
                ui.heading("Remote");
                if self.active_session().is_some_and(|session| session.remote_loading) {
                    ui.spinner();
                }
            });
            let connected = self.active_session().is_some_and(GuiSession::is_connected);
            if !connected {
                ui.label("接続するとリモートファイルを表示できます。");
                return;
            }
            ui.horizontal_wrapped(|ui| {
                if ui.button("←").clicked() {
                    self.navigate_back_remote();
                }
                if ui.button("→").clicked() {
                    self.navigate_forward_remote();
                }
                if ui.button("Up").clicked() {
                    self.navigate_up_remote();
                }
                if ui.button("Reload").clicked() {
                    self.refresh_remote();
                }
                if ui.button("Go To").clicked() {
                    self.go_to_input = self
                        .active_session()
                        .map(|session| session.remote_path.clone())
                        .unwrap_or_else(|| "/".to_string());
                    self.show_go_to_remote = true;
                }
                if ui.button("Bookmark").clicked() {
                    if let Some(session) = self.active_session() {
                        self.add_bookmark(BookmarkPane::Remote, session.remote_path.clone(), Some(session.profile_id));
                    }
                }
                if ui.button("New Folder").clicked() {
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
            });

            let mut navigate_path = None;
            if let Some(session) = self.active_session_mut() {
                let response = ui.add_sized(
                    [ui.available_width(), 22.0],
                    TextEdit::singleline(&mut session.remote_path_edit)
                        .id(egui::Id::new("remote-path-edit")),
                );
                if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                    navigate_path = Some(session.remote_path_edit.clone());
                }
                if !response.has_focus() {
                    session.remote_path_edit = session.remote_path.clone();
                }
            }
            if let Some(path) = navigate_path {
                self.navigate_remote(path);
            }
            ui.horizontal(|ui| {
                ui.label("Filter");
                if let Some(session) = self.active_session_mut() {
                    ui.add(
                        TextEdit::singleline(&mut session.remote_filter)
                            .id(egui::Id::new("remote-filter-edit"))
                            .desired_width(180.0),
                    );
                    ui.checkbox(&mut session.show_hidden, "hidden files");
                }
            });
            self.draw_bookmark_menu(ui, BookmarkPane::Remote);
            if let Some(session) = self.active_session_mut() {
                draw_file_sort_header(ui, &mut session.remote_sort);
            }

            let (mut entries, filter, show_hidden, remote_path, selected_paths, session_id, remote_sort) = self
                .active_session()
                .map(|session| {
                    (
                        session.remote_entries.clone(),
                        session.remote_filter.to_lowercase(),
                        session.show_hidden,
                        session.remote_path.clone(),
                        session.selected_remote.clone(),
                        Some(session.ui_id),
                        session.remote_sort,
                    )
                })
                .unwrap_or_default();
            sort_remote_entries(&mut entries, remote_sort);
            let mut navigate_to = None;
            let mut download_items = Vec::new();
            let mut edit_item = None;
            let mut rename_item = None;
            let mut delete_item = None;
            let mut chmod_item = None;
            let mut info_item = None;
            let mut remote_row_drops = Vec::new();
            let visible_remote_paths = entries
                .iter()
                .filter(|item| {
                    (show_hidden || !item.name.starts_with('.'))
                        && (filter.is_empty() || item.name.to_lowercase().contains(&filter))
                })
                .map(|item| item.path.clone())
                .collect::<Vec<_>>();
            let selected_visible_remote_paths =
                visible_selected_paths(&selected_paths, &visible_remote_paths);
            let (remote_drop_response, dropped_payload) =
                ui.dnd_drop_zone(egui::Frame::default(), |ui| {
                    egui::ScrollArea::vertical()
                    .id_salt("remote-file-list")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                if let Some(parent) = Self::remote_parent(&remote_path) {
                    let response =
                        full_width_file_row(ui, false, "[..] 親ディレクトリ".to_string());
                    if response.double_clicked() {
                        navigate_to = Some(parent.clone());
                    }
                    if let Some(rect) = visible_drop_target_rect(ui, &response) {
                        self.remote_directory_drop_targets
                            .push((rect, parent.clone()));
                    }
                    if let Some(payload) = release_file_drop_payload(&response) {
                        remote_row_drops.push((parent, payload));
                    }
                    paint_file_drop_target(ui, &response, true, false);
                }
                for item in entries.iter().filter(|item| {
                    (show_hidden || !item.name.starts_with('.'))
                        && (filter.is_empty() || item.name.to_lowercase().contains(&filter))
                }) {
                    let selected = selected_paths.contains(&item.path);
                    let kind = if item.is_directory { "dir" } else if item.is_symlink { "link" } else { "file" };
                    let label = format!(
                        "{kind:4} {:42} {:>10} {}",
                        item.name,
                        format_bytes(item.size),
                        format_time(item.modified_at_secs)
                    );
                    let response = full_width_file_row(ui, selected, label);
                    if response.drag_started() {
                        let drag_paths = if selected
                            && selected_visible_remote_paths.contains(&item.path)
                        {
                            selected_visible_remote_paths.clone()
                        } else {
                            vec![item.path.clone()]
                        };
                        if let Some(session_id) = session_id {
                            response.dnd_set_drag_payload(FileDropPayload::Remote(
                                RemoteDragPayload {
                                    session_id,
                                    paths: drag_paths,
                                },
                            ));
                        }
                    }
                    if item.is_directory {
                        if let Some(rect) = visible_drop_target_rect(ui, &response) {
                            self.remote_directory_drop_targets
                                .push((rect, item.path.clone()));
                        }
                        if let Some(payload) = release_file_drop_payload(&response) {
                            remote_row_drops.push((item.path.clone(), payload));
                        }
                        paint_file_drop_target(ui, &response, true, false);
                    }
                    if response.clicked() {
                        Self::clear_keyboard_focus(ui.ctx());
                        let multi = ui.input(|input| input.modifiers.ctrl || input.modifiers.mac_cmd);
                        if let Some(session) = self.active_session_mut() {
                            let shift = ui.input(|input| input.modifiers.shift);
                            select_file_item(
                                &mut session.selected_remote,
                                &mut session.selection_anchor,
                                &visible_remote_paths,
                                &item.path,
                                multi,
                                shift,
                            );
                        }
                    }
                    if response.double_clicked() {
                        if item.is_directory || item.symlink_target_is_dir == Some(true) {
                            navigate_to = Some(item.path.clone());
                        } else {
                            edit_item = Some(item.path.clone());
                        }
                    }
                    response.context_menu(|ui| {
                        if ui.button("Copy Path").clicked() {
                            ui.ctx().copy_text(item.path.clone());
                            ui.close();
                        }
                        let download_selection = selected
                            && selected_visible_remote_paths.len() > 1
                            && selected_visible_remote_paths.contains(&item.path);
                        let download_label = if download_selection {
                            format!("Download {} Items", selected_visible_remote_paths.len())
                        } else {
                            "Download".to_string()
                        };
                        if ui.button(download_label).clicked() {
                            download_items = if download_selection {
                                selected_visible_remote_paths.clone()
                            } else {
                                vec![item.path.clone()]
                            };
                            ui.close();
                        }
                        if !item.is_directory && ui.button("外部アプリで編集").clicked() {
                            edit_item = Some(item.path.clone());
                            ui.close();
                        }
                        if ui.button("Rename").clicked() {
                            rename_item = Some((item.path.clone(), item.name.clone()));
                            ui.close();
                        }
                        if ui.button("Delete").clicked() {
                            delete_item = Some((item.path.clone(), item.is_directory));
                            ui.close();
                        }
                        if ui.button("Permissions").clicked() {
                            chmod_item = Some((
                                item.path.clone(),
                                item.permissions.map(|mode| format!("{mode:o}")).unwrap_or_else(|| "755".to_string()),
                            ));
                            ui.close();
                        }
                        if ui.button("Info").clicked() {
                            info_item = Some(format!(
                                "path: {}\nsize: {}\nmodified: {}\npermissions: {}\nuid/gid: {}/{}\nsymlink: {}",
                                item.path,
                                format_bytes(item.size),
                                format_time(item.modified_at_secs),
                                item.permissions.map(|mode| format!("{mode:o}")).unwrap_or_else(|| "-".to_string()),
                                item.uid.map(|v| v.to_string()).unwrap_or_else(|| "-".to_string()),
                                item.gid.map(|v| v.to_string()).unwrap_or_else(|| "-".to_string()),
                                item.symlink_target.clone().unwrap_or_else(|| "-".to_string())
                            ));
                            ui.close();
                        }
                    });
                }
                    });
                });
            self.remote_pane_rect = Some(remote_drop_response.response.rect);
            paint_file_drop_target(ui, &remote_drop_response.response, true, true);

            for (target_directory, payload) in remote_row_drops {
                self.handle_remote_drop_payload(&payload, &target_directory);
            }
            if let Some(payload) = dropped_payload {
                if let Some(target_directory) = self
                    .active_session()
                    .map(|session| session.remote_path.clone())
                {
                    self.handle_remote_drop_payload(&payload, &target_directory);
                }
            }

            if let Some(path) = navigate_to {
                self.navigate_remote(path);
            }
            if !download_items.is_empty() {
                if let Some(rust_id) = self
                    .active_session()
                    .and_then(|session| session.rust_id)
                {
                    let local_dir = self.local.current_path.clone();
                    for path in download_items {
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
            }
            if let Some(path) = edit_item {
                self.start_remote_edit(path);
            }
            if let Some((path, name)) = rename_item {
                self.rename_target = Some(RenameTarget {
                    is_local: false,
                    path,
                    name,
                    session_id: self
                        .active_session()
                        .and_then(|session| session.rust_id),
                });
            }
            if let Some((path, is_directory)) = delete_item {
                self.remote_delete_target = self
                    .active_session()
                    .and_then(|session| session.rust_id)
                    .map(|session_id| RemoteDeleteTarget {
                        path,
                        recursive: is_directory,
                        session_id,
                    });
            }
            if let Some((path, mode)) = chmod_item {
                self.chmod_target = self
                    .active_session()
                    .and_then(|session| session.rust_id)
                    .map(|session_id| ChmodTarget {
                        path,
                        mode_text: mode,
                        session_id,
                    });
            }
            if let Some(info) = info_item {
                self.info_item = Some(info);
            }
        });
        self.remote_pane_rect = Some(pane_response.response.rect);
    }

    fn draw_main_panel(&mut self, ui: &mut Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.columns(2, |columns| {
                self.draw_local_pane(&mut columns[0]);
                self.draw_remote_pane(&mut columns[1]);
            });
        });
    }

    fn add_bookmark(&mut self, pane: BookmarkPane, path: String, profile_id: Option<Uuid>) {
        let bookmark = PathBookmarkData {
            id: Uuid::new_v4(),
            pane,
            profile_id,
            name: path.clone(),
            path,
        };
        self.bookmarks.push(bookmark);
        self.persist_bookmarks();
    }

    fn draw_bookmark_menu(&mut self, ui: &mut Ui, pane: BookmarkPane) {
        let active_profile = self.active_session().map(|session| session.profile_id);
        let bookmarks: Vec<PathBookmarkData> = self
            .bookmarks
            .iter()
            .filter(|bookmark| {
                bookmark.pane == pane
                    && (pane == BookmarkPane::Local
                        || bookmark.profile_id.is_none()
                        || bookmark.profile_id == active_profile)
            })
            .cloned()
            .collect();
        if bookmarks.is_empty() {
            return;
        }
        let mut jump = None;
        let mut remove = None;
        ui.menu_button("Bookmarks", |ui| {
            egui::ScrollArea::vertical()
                .max_height(320.0)
                .show(ui, |ui| {
                    for bookmark in &bookmarks {
                        let label = ellipsize_middle(&bookmark.name, 72);
                        if ui.button(label).on_hover_text(&bookmark.name).clicked() {
                            jump = Some(bookmark.path.clone());
                            ui.close();
                        }
                    }
                });
            ui.separator();
            ui.menu_button("Remove Bookmark", |ui| {
                egui::ScrollArea::vertical()
                    .max_height(320.0)
                    .show(ui, |ui| {
                        for bookmark in &bookmarks {
                            let label = ellipsize_middle(&bookmark.name, 72);
                            if ui.button(label).on_hover_text(&bookmark.name).clicked() {
                                remove = Some(bookmark.id);
                                ui.close();
                            }
                        }
                    });
            });
        });
        if let Some(path) = jump {
            match pane {
                BookmarkPane::Local => self.navigate_local(path),
                BookmarkPane::Remote => self.navigate_remote(path),
            }
        }
        if let Some(id) = remove {
            self.bookmarks.retain(|bookmark| bookmark.id != id);
            self.persist_bookmarks();
        }
    }

    fn draw_transfer_panel(&mut self, ui: &mut Ui) {
        egui::Panel::bottom("transfer_queue").show(ui, |ui| {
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
        let ctx = ui.ctx().clone();
        self.update_focused_pane(&ctx);
        self.handle_keyboard_shortcuts(&ctx);
        self.draw_top_panel(ui);
        self.draw_sidebar(ui);
        self.draw_transfer_panel(ui);
        self.draw_main_panel(ui);
        self.handle_dropped_files(&ctx);
        self.draw_windows(&ctx);
    }
}

impl DockBridgeApp {
    fn draw_windows(&mut self, ctx: &egui::Context) {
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

    fn draw_profile_form_window(&mut self, ctx: &egui::Context) {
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

    fn draw_connect_gate_window(&mut self, ctx: &egui::Context) {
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

    fn draw_overwrite_window(&mut self, ctx: &egui::Context) {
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

    fn draw_settings_window(&mut self, ctx: &egui::Context) {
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
        let max_scroll_height = (ctx.content_rect().height() - 180.0).max(240.0);
        egui::Window::new("Settings")
            .collapsible(false)
            .resizable(true)
            .show(ctx, |ui| {
                let scroll_area = egui::ScrollArea::vertical().max_height(max_scroll_height);
                scroll_area.show(ui, |ui| {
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
                        config: self.settings.to_record(known_hosts.display().to_string()),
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

    fn draw_known_hosts_window(&mut self, ctx: &egui::Context) {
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
                        platform::spawn_local_operation(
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
                        platform::spawn_local_operation(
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
                platform::spawn_local_operation(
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

#[cfg(test)]
mod tests {
    use super::{
        ellipsize_middle, file_open_enter_allowed, main_text_input_focused, select_file_item,
        sort_local_entries, sort_remote_entries, validate_local_move, visible_selected_paths,
        DockBridgeApp, FileSortColumn, FileSortState, LocalFileItem, MoveValidation,
        RemoteFileItem,
    };

    fn local_item(
        name: &str,
        is_directory: bool,
        size: u64,
        modified: Option<u64>,
    ) -> LocalFileItem {
        LocalFileItem {
            name: name.to_string(),
            path: format!("/local/{name}"),
            is_directory,
            is_symlink: false,
            size,
            modified_at_secs: modified,
            permissions: None,
        }
    }

    fn remote_item(
        name: &str,
        is_directory: bool,
        size: u64,
        modified: Option<u64>,
    ) -> RemoteFileItem {
        RemoteFileItem {
            name: name.to_string(),
            path: format!("/remote/{name}"),
            is_directory,
            is_symlink: false,
            size,
            modified_at_secs: modified,
            permissions: None,
            uid: None,
            gid: None,
            symlink_target: None,
            symlink_target_is_dir: None,
        }
    }

    #[test]
    fn file_sort_preserves_folder_first_ordering() {
        let mut entries = vec![
            local_item("z-file", false, 1, Some(1)),
            local_item("a-dir", true, 0, Some(1)),
            local_item("b-file", false, 999, Some(1)),
        ];
        let sort = FileSortState {
            column: FileSortColumn::Size,
            ascending: false,
        };
        sort_local_entries(&mut entries, sort);
        let names = entries
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["a-dir", "b-file", "z-file"]);
    }

    #[test]
    fn remote_file_sort_toggles_name_direction() {
        let mut entries = vec![
            remote_item("alpha", false, 1, Some(1)),
            remote_item("charlie", false, 1, Some(1)),
            remote_item("bravo", false, 1, Some(1)),
        ];
        let mut sort = FileSortState::default();
        sort_remote_entries(&mut entries, sort);
        let names = entries
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["alpha", "bravo", "charlie"]);

        sort.click(FileSortColumn::Name);
        sort_remote_entries(&mut entries, sort);
        let names = entries
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["charlie", "bravo", "alpha"]);
    }

    #[test]
    fn local_move_validation_rejects_self_and_descendant_targets() {
        let temp = tempfile::tempdir().expect("tempdir");
        let source_dir = temp.path().join("source");
        let nested = source_dir.join("nested");
        let sibling = temp.path().join("sibling");
        std::fs::create_dir_all(&nested).expect("nested");
        std::fs::create_dir_all(&sibling).expect("sibling");
        let file = temp.path().join("file.txt");
        std::fs::write(&file, "fixture").expect("file");

        assert_eq!(
            validate_local_move(
                file.to_str().expect("utf8"),
                sibling.to_str().expect("utf8")
            ),
            MoveValidation::Valid
        );
        assert_eq!(
            validate_local_move(
                file.to_str().expect("utf8"),
                temp.path().to_str().expect("utf8")
            ),
            MoveValidation::NoOp
        );
        assert_eq!(
            validate_local_move(
                source_dir.to_str().expect("utf8"),
                nested.to_str().expect("utf8")
            ),
            MoveValidation::Invalid
        );
        assert_eq!(
            validate_local_move(
                source_dir.to_str().expect("utf8"),
                source_dir.to_str().expect("utf8")
            ),
            MoveValidation::Invalid
        );
    }

    #[cfg(unix)]
    #[test]
    fn local_move_validation_rejects_symlink_target_self_move() {
        let temp = tempfile::tempdir().expect("tempdir");
        let target = temp.path().join("target");
        std::fs::create_dir(&target).expect("target");
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");

        assert_eq!(
            validate_local_move(link.to_str().expect("utf8"), link.to_str().expect("utf8")),
            MoveValidation::Invalid
        );
        assert_eq!(
            validate_local_move(link.to_str().expect("utf8"), target.to_str().expect("utf8")),
            MoveValidation::Valid
        );
    }

    #[cfg(unix)]
    #[test]
    fn local_move_validation_rejects_directory_into_symlinked_descendant() {
        let temp = tempfile::tempdir().expect("tempdir");
        let target = temp.path().join("target");
        std::fs::create_dir(&target).expect("target");
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(&target, &alias).expect("symlink");

        assert_eq!(
            validate_local_move(
                target.to_str().expect("utf8"),
                alias.to_str().expect("utf8")
            ),
            MoveValidation::Invalid
        );
    }

    #[test]
    fn remote_move_validation_rejects_self_and_descendant_targets() {
        assert_eq!(
            DockBridgeApp::validate_remote_move("/upload/file.txt", "/archive"),
            MoveValidation::Valid
        );
        assert_eq!(
            DockBridgeApp::validate_remote_move("/upload/file.txt", "/upload"),
            MoveValidation::NoOp
        );
        assert_eq!(
            DockBridgeApp::validate_remote_move("/upload", "/upload/nested"),
            MoveValidation::Invalid
        );
        assert_eq!(
            DockBridgeApp::validate_remote_move("/upload", "/upload"),
            MoveValidation::Invalid
        );
    }

    #[test]
    fn main_text_input_focused_ignores_non_text_widget_focus() {
        let ctx = egui::Context::default();
        assert!(!main_text_input_focused(&ctx));
        assert!(file_open_enter_allowed(&ctx));

        ctx.memory_mut(|memory| memory.request_focus(egui::Id::new("file-row-button")));
        assert!(!main_text_input_focused(&ctx));
        assert!(!file_open_enter_allowed(&ctx));

        ctx.memory_mut(|memory| memory.request_focus(egui::Id::new("local-path-edit")));
        assert!(main_text_input_focused(&ctx));
    }

    #[test]
    fn middle_ellipsis_preserves_unicode_boundaries() {
        assert_eq!(ellipsize_middle("short", 10), "short");
        let long = "averylongprefix-日本語の長いディレクトリ名-with-a-long-suffix";
        let shortened = ellipsize_middle(long, 20);
        assert_eq!(shortened.chars().count(), 20);
        assert!(shortened.contains('…'));
    }

    #[test]
    fn shift_selection_uses_display_order_in_both_directions() {
        use std::collections::HashSet;

        let ordered = vec![
            "/one".to_string(),
            "/two".to_string(),
            "/three".to_string(),
            "/four".to_string(),
        ];
        let mut selected = HashSet::new();
        let mut anchor = None;
        select_file_item(&mut selected, &mut anchor, &ordered, "/two", false, false);
        select_file_item(&mut selected, &mut anchor, &ordered, "/four", false, true);
        assert_eq!(selected.len(), 3);
        assert!(selected.contains("/two"));
        assert!(selected.contains("/three"));
        assert!(selected.contains("/four"));
        assert_eq!(anchor.as_deref(), Some("/two"));

        select_file_item(&mut selected, &mut anchor, &ordered, "/one", false, true);
        assert_eq!(selected.len(), 2);
        assert!(selected.contains("/one"));
        assert!(selected.contains("/two"));
    }

    #[test]
    fn visible_selection_excludes_hidden_or_stale_paths() {
        use std::collections::HashSet;

        let ordered = vec!["/visible".to_string(), "/other".to_string()];
        let selected = HashSet::from([
            "/visible".to_string(),
            "/hidden".to_string(),
            "/stale".to_string(),
        ]);
        assert_eq!(
            visible_selected_paths(&selected, &ordered),
            vec!["/visible"]
        );
    }
}
