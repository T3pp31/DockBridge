use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use notify::{EventKind, RecursiveMode, Watcher as _};
use sha2::{Digest, Sha256};

use crate::backend::{LocalFileItem, LocalOperation, RemoteEditWatchEvent, UiEvent};

pub fn spawn_list_local_directory(path: PathBuf, events: Sender<UiEvent>) {
    thread::spawn(move || {
        let event_path = path.display().to_string();
        let result = list_local_directory(&path).map_err(|error| error.to_string());
        let _ = events.send(UiEvent::LocalDirectoryLoaded {
            path: event_path,
            result,
        });
    });
}

pub fn list_local_directory(path: &Path) -> std::io::Result<Vec<LocalFileItem>> {
    let mut items = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let symlink_metadata = fs::symlink_metadata(entry.path())?;
        let metadata = fs::metadata(entry.path()).unwrap_or_else(|_| symlink_metadata.clone());
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs());
        #[cfg(unix)]
        let permissions = {
            use std::os::unix::fs::PermissionsExt as _;
            Some(metadata.permissions().mode())
        };
        #[cfg(not(unix))]
        let permissions = None;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Some(item_path) = entry.path().to_str().map(str::to_owned) else {
            continue;
        };
        items.push(LocalFileItem {
            name,
            path: item_path,
            is_directory: metadata.is_dir(),
            is_symlink: symlink_metadata.file_type().is_symlink(),
            size: if metadata.is_file() {
                metadata.len()
            } else {
                0
            },
            modified_at_secs: modified,
            permissions,
        });
    }
    items.sort_by(|left, right| {
        right
            .is_directory
            .cmp(&left.is_directory)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
    });
    Ok(items)
}

pub fn spawn_local_operation(
    operation: LocalOperation,
    path: PathBuf,
    destination: Option<PathBuf>,
    events: Sender<UiEvent>,
) {
    thread::spawn(move || {
        let event_path = path.display().to_string();
        let result = match operation {
            LocalOperation::CreateDirectory => fs::create_dir(&path),
            LocalOperation::Rename => {
                if let Some(destination) = destination {
                    if fs::symlink_metadata(&destination).is_ok() {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::AlreadyExists,
                            "rename destination already exists",
                        ))
                    } else {
                        fs::rename(&path, destination)
                    }
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "rename destination is missing",
                    ))
                }
            }
            LocalOperation::Delete => {
                let metadata = fs::symlink_metadata(&path);
                match metadata {
                    Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                        fs::remove_dir_all(&path)
                    }
                    Ok(_) => fs::remove_file(&path),
                    Err(error) => Err(error),
                }
            }
        }
        .map_err(|error| error.to_string());
        let _ = events.send(UiEvent::LocalOperationFinished {
            operation,
            path: event_path,
            result,
        });
    });
}

#[cfg(target_os = "linux")]
fn desktop_exec_quote(path: &Path) -> String {
    let raw = path.as_os_str().to_string_lossy();
    let mut quoted = String::from("\"");
    for character in raw.chars() {
        match character {
            '\\' | '"' | '`' | '$' => {
                quoted.push('\\');
                quoted.push(character);
            }
            '%' => quoted.push_str("%%"),
            _ => quoted.push(character),
        }
    }
    quoted.push('\"');
    quoted
}

#[cfg(target_os = "linux")]
pub fn register_sftp_url_handler() -> Result<String, String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let data_dir =
        dirs::data_dir().ok_or_else(|| "XDG data directoryを決定できません".to_string())?;
    let applications = data_dir.join("applications");
    fs::create_dir_all(&applications).map_err(|error| error.to_string())?;
    let desktop_path = applications.join("dockbridge.desktop");
    let contents = format!(
        "[Desktop Entry]\nType=Application\nName=DockBridge\nComment=SFTP client\nExec={} %u\nTerminal=false\nCategories=Network;FileTransfer;\nMimeType=x-scheme-handler/sftp;\n",
        desktop_exec_quote(&executable)
    );
    fs::write(&desktop_path, contents).map_err(|error| error.to_string())?;
    let _ = Command::new("update-desktop-database")
        .arg(&applications)
        .status();
    let status = Command::new("xdg-mime")
        .args(["default", "dockbridge.desktop", "x-scheme-handler/sftp"])
        .status()
        .map_err(|error| error.to_string())?;
    if !status.success() {
        return Err(format!(
            "desktop fileを{}へ作成しましたが、xdg-mime登録が{status}で失敗しました",
            desktop_path.display()
        ));
    }
    Ok(format!(
        "sftp:// URL handlerを登録しました: {}",
        desktop_path.display()
    ))
}

#[cfg(target_os = "windows")]
pub fn register_sftp_url_handler() -> Result<String, String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (protocol, _) = hkcu
        .create_subkey("Software\\Classes\\sftp")
        .map_err(|error| error.to_string())?;
    protocol
        .set_value("", &"URL:SFTP Protocol")
        .map_err(|error| error.to_string())?;
    protocol
        .set_value("URL Protocol", &"")
        .map_err(|error| error.to_string())?;
    let (command, _) = hkcu
        .create_subkey("Software\\Classes\\sftp\\shell\\open\\command")
        .map_err(|error| error.to_string())?;
    command
        .set_value("", &format!("\"{}\" \"%1\"", executable.display()))
        .map_err(|error| error.to_string())?;
    Ok("sftp:// URL handlerを現在のユーザーのWindows registryへ登録しました".to_string())
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn register_sftp_url_handler() -> Result<String, String> {
    #[cfg(target_os = "macos")]
    {
        Err("macOSではapp bundleのInfo.plistでsftp URL schemeを登録する必要があります".to_string())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("このplatformではsftp URL handler登録をサポートしていません".to_string())
    }
}

pub fn open_remote_edit_path(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        return Command::new("notepad.exe")
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|error| error.to_string());
    }
    #[cfg(target_os = "macos")]
    {
        return Command::new("open")
            .args(["-a", "TextEdit"])
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|error| error.to_string());
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for editor in [
            "gnome-text-editor",
            "gedit",
            "kwrite",
            "kate",
            "mousepad",
            "xed",
            "leafpad",
            "code",
        ] {
            if Command::new(editor).arg(path).spawn().is_ok() {
                return Ok(());
            }
        }
        return Err(
            "GUI text editorが見つかりません。gedit、KWrite、VS Codeなどをinstallしてください"
                .to_string(),
        );
    }
    #[cfg(not(any(unix, windows)))]
    {
        return Err("このplatformでは外部編集を開けません".to_string());
    }
}

pub fn open_path(path: &Path) -> Result<(), String> {
    open::that(path).map_err(|error| error.to_string())
}

pub fn reveal_path(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg("-R")
            .arg(path)
            .status()
            .map_err(|error| error.to_string())
            .and_then(|status| {
                if status.success() {
                    Ok(())
                } else {
                    Err(format!("open -R exited with {status}"))
                }
            })
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
            .status()
            .map_err(|error| error.to_string())
            .and_then(|status| {
                if status.success() {
                    Ok(())
                } else {
                    Err(format!("explorer exited with {status}"))
                }
            })
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let parent = path.parent().unwrap_or(path);
        open_path(parent)
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err("reveal is not supported on this platform".to_string())
    }
}

pub fn notify_transfer_finished(count: usize, failed: usize, play_sound: bool) {
    let summary = if failed == 0 {
        format!("{count}件の転送が完了しました")
    } else {
        format!("{count}件の転送が完了し、{failed}件が失敗しました")
    };
    let mut notification = notify_rust::Notification::new();
    notification.summary("DockBridge").body(&summary);
    if play_sound {
        notification.sound_name("default");
    }
    if let Err(error) = notification.show() {
        tracing::debug!("desktop notification failed: {error}");
    }
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|error| error.to_string())?;
    Ok(hex::encode(Sha256::digest(bytes)))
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
    events: Sender<UiEvent>,
) -> Result<RemoteEditWatcher, String> {
    let (stop_tx, stop_rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let watch_path = path.clone();
        let callback_events = events.clone();
        let mut watcher =
            match notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                match event {
                    Ok(event) => {
                        if matches!(
                            event.kind,
                            EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_)
                        ) && event.paths.iter().any(|changed| changed == &watch_path)
                        {
                            let _ = callback_events.send(UiEvent::RemoteEditWatch(
                                RemoteEditWatchEvent::Changed(watch_path.display().to_string()),
                            ));
                        }
                    }
                    Err(error) => {
                        let _ = callback_events.send(UiEvent::RemoteEditWatch(
                            RemoteEditWatchEvent::Error(error.to_string()),
                        ));
                    }
                }
            }) {
                Ok(watcher) => watcher,
                Err(error) => {
                    let _ = events.send(UiEvent::RemoteEditWatch(RemoteEditWatchEvent::Error(
                        error.to_string(),
                    )));
                    return;
                }
            };
        let watch_parent = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        if let Err(error) = watcher.watch(&watch_parent, RecursiveMode::NonRecursive) {
            let _ = events.send(UiEvent::RemoteEditWatch(RemoteEditWatchEvent::Error(
                error.to_string(),
            )));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_entries_are_folder_first() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(temp.path().join("z-file"), b"").expect("file");
        fs::create_dir(temp.path().join("a-dir")).expect("dir");
        let entries = list_local_directory(temp.path()).expect("list");
        assert!(entries[0].is_directory);
    }

    #[cfg(unix)]
    #[test]
    fn local_entries_skip_non_utf8_names() {
        use std::os::unix::ffi::OsStrExt as _;

        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(temp.path().join("visible"), b"").expect("utf8 file");
        fs::write(
            temp.path()
                .join(std::ffi::OsStr::from_bytes(b"invalid-\xff")),
            b"",
        )
        .expect("nonutf8 file");
        let entries = list_local_directory(temp.path()).expect("list");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "visible");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn desktop_exec_quote_escapes_desktop_entry_metacharacters() {
        assert_eq!(
            desktop_exec_quote(Path::new("/opt/a b/100%/dock\"bridge")),
            "\"/opt/a b/100%%/dock\\\"bridge\""
        );
    }
}
