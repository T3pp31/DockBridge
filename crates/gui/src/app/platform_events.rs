use std::path::PathBuf;
use std::sync::mpsc::Sender;

use crate::backend::UiEvent;
use crate::platform::{self, LocalOperation};

pub(super) fn spawn_list_local_directory(path: PathBuf, events: Sender<UiEvent>) {
    std::thread::spawn(move || {
        let event_path = path.display().to_string();
        let result = platform::list_local_directory(&path).map_err(|error| error.to_string());
        let _ = events.send(UiEvent::LocalDirectoryLoaded {
            path: event_path,
            result,
        });
    });
}

pub(super) fn spawn_local_operation(
    operation: LocalOperation,
    path: PathBuf,
    destination: Option<PathBuf>,
    events: Sender<UiEvent>,
) {
    std::thread::spawn(move || {
        let event_path = path.display().to_string();
        let result = platform::perform_local_operation(operation, &path, destination.as_deref())
            .map_err(|error| error.to_string());
        let _ = events.send(UiEvent::LocalOperationFinished {
            operation,
            path: event_path,
            result,
        });
    });
}

pub(super) fn watch_remote_edit_file(
    path: PathBuf,
    events: Sender<UiEvent>,
) -> Result<platform::RemoteEditWatcher, String> {
    platform::watch_remote_edit_file(path, move |event| {
        let _ = events.send(UiEvent::RemoteEditWatch(event));
    })
}
