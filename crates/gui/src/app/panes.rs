use super::platform_events::{spawn_list_local_directory, spawn_local_operation};
use super::transfers::{ellipsize_middle, format_bytes, format_time};
use super::{
    ChmodTarget, DockBridgeApp, GuiSession, MkdirTarget, PendingOverwrite, RemoteDeleteTarget,
    RenameTarget,
};
use crate::backend::{BackendCommand, RemoteFileItem, TransferDirectionItem};
use crate::data::{BookmarkPane, PathBookmarkData};
use crate::platform;
use crate::platform::{LocalFileItem, LocalOperation};
use egui::{Color32, RichText, TextEdit, Ui};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileSortColumn {
    Name,
    Size,
    Modified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FileSortState {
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

pub(super) fn local_info_text(item: &LocalFileItem) -> String {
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

pub(super) fn file_item_visible(name: &str, show_hidden: bool, filter: &str) -> bool {
    (show_hidden || !name.starts_with('.'))
        && (filter.is_empty() || name.to_lowercase().contains(filter))
}

pub(super) fn remote_info_text(item: &RemoteFileItem) -> String {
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

impl DockBridgeApp {
    pub(super) fn reload_local(&mut self) {
        self.local.loading = true;
        spawn_list_local_directory(
            PathBuf::from(&self.local.current_path),
            self.event_sender.clone(),
        );
    }

    pub(super) fn navigate_local(&mut self, path: String) {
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

    pub(super) fn join_remote(parent: &str, name: &str) -> String {
        if parent.ends_with('/') {
            format!("{parent}{name}")
        } else {
            format!("{parent}/{name}")
        }
    }

    pub(super) fn remote_dirname(path: &str) -> String {
        Self::remote_parent(path).unwrap_or_else(|| "/".to_string())
    }

    pub(super) fn remote_basename(path: &str) -> String {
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
                        spawn_local_operation(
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

    pub(super) fn navigate_remote(&mut self, path: String) {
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

    pub(super) fn refresh_remote(&mut self) {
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

    pub(super) fn navigate_back_local(&mut self) {
        if let Some(target) = self.local.history.back(&self.local.current_path) {
            self.local.current_path = target;
            self.local.selected.clear();
            self.local.selection_anchor = None;
            self.reload_local();
        }
    }

    pub(super) fn navigate_forward_local(&mut self) {
        if let Some(target) = self.local.history.forward(&self.local.current_path) {
            self.local.current_path = target;
            self.local.selected.clear();
            self.local.selection_anchor = None;
            self.reload_local();
        }
    }

    pub(super) fn navigate_up_local(&mut self) {
        if let Some(parent) = self.local_parent() {
            self.navigate_local(parent);
        }
    }

    pub(super) fn navigate_back_remote(&mut self) {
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

    pub(super) fn navigate_forward_remote(&mut self) {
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

    pub(super) fn navigate_up_remote(&mut self) {
        let parent = self
            .active_session()
            .and_then(|session| Self::remote_parent(&session.remote_path));
        if let Some(parent) = parent {
            self.navigate_remote(parent);
        }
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

    pub(super) fn draw_main_panel(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default().show(ctx, |ui| {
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
