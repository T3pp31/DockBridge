use super::panes::{file_item_visible, local_info_text, remote_info_text};
use super::{
    DockBridgeApp, GuiSession, MkdirTarget, PaneFocus, PendingOverwrite, RemoteDeleteTarget,
};
use crate::backend::TransferDirectionItem;
use crate::platform;
use std::path::Path;

pub(super) fn main_text_input_focused(ctx: &egui::Context) -> bool {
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

pub(super) fn file_open_enter_allowed(ctx: &egui::Context) -> bool {
    ctx.memory(|memory| memory.focused().is_none())
}

impl DockBridgeApp {
    pub(super) fn clear_keyboard_focus(ctx: &egui::Context) {
        if let Some(id) = ctx.memory(|memory| memory.focused()) {
            ctx.memory_mut(|memory| memory.surrender_focus(id));
        }
    }

    pub(super) fn update_focused_pane(&mut self, ctx: &egui::Context) {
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

    pub(super) fn handle_keyboard_shortcuts(&mut self, ctx: &egui::Context) {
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

    pub(super) fn handle_dropped_files(&mut self, ctx: &egui::Context) {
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
            let Some(path) = file.path else {
                continue;
            };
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
