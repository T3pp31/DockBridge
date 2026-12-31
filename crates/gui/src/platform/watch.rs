use std::{
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use notify::{EventKind, RecursiveMode, Watcher as _};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteEditWatchEvent {
    Changed(String),
    Error(String),
}

pub struct RemoteEditWatcher {
    stop_tx: std::sync::mpsc::Sender<()>,
}

impl RemoteEditWatcher {
    pub fn stop(self) {
        let _ = self.stop_tx.send(());
    }
}

pub fn watch_remote_edit_file(
    path: PathBuf,
    on_event: impl Fn(RemoteEditWatchEvent) + Send + Sync + 'static,
) -> Result<RemoteEditWatcher, String> {
    let (stop_tx, stop_rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let watch_path = path.clone();
        let on_event = std::sync::Arc::new(on_event);
        let callback = on_event.clone();
        let mut watcher =
            match notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                match event {
                    Ok(event) => {
                        if matches!(
                            event.kind,
                            EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_)
                        ) && event.paths.iter().any(|changed| changed == &watch_path)
                        {
                            callback(RemoteEditWatchEvent::Changed(
                                watch_path.display().to_string(),
                            ));
                        }
                    }
                    Err(error) => {
                        callback(RemoteEditWatchEvent::Error(error.to_string()));
                    }
                }
            }) {
                Ok(watcher) => watcher,
                Err(error) => {
                    on_event(RemoteEditWatchEvent::Error(error.to_string()));
                    return;
                }
            };
        let watch_parent = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        if let Err(error) = watcher.watch(&watch_parent, RecursiveMode::NonRecursive) {
            on_event(RemoteEditWatchEvent::Error(error.to_string()));
            return;
        }
        loop {
            if stop_rx.recv_timeout(Duration::from_millis(200)).is_ok() {
                break;
            }
        }
    });
    Ok(RemoteEditWatcher { stop_tx })
}
