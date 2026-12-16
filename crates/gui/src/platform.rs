use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use notify::{EventKind, RecursiveMode, Watcher as _};
use sha2::{Digest, Sha256};

use crate::backend::{LocalFileItem, LocalOperation, RemoteEditWatchEvent, UiEvent};

pub(crate) fn compare_case_insensitive(left: &str, right: &str) -> std::cmp::Ordering {
    left.chars()
        .flat_map(char::to_lowercase)
        .cmp(right.chars().flat_map(char::to_lowercase))
}

#[cfg(target_os = "macos")]
mod macos_url_handler {
    use std::ffi::CString;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock};

    use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
    use objc2::{ffi, sel};
    use objc2_app_kit::NSApplication;
    use objc2_foundation::{NSArray, NSURL};

    static OPEN_URLS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    static INSTALLED: AtomicBool = AtomicBool::new(false);

    extern "C" fn application_open_urls(
        _this: &AnyObject,
        _cmd: Sel,
        _application: &NSApplication,
        urls: &NSArray<NSURL>,
    ) {
        for index in 0..urls.count() {
            // SAFETY: `index` is bounded by `urls.count()` for this AppKit callback.
            unsafe {
                let url = urls.objectAtIndex(index);
                if let Some(text) = url.absoluteString() {
                    if let Some(queue) = OPEN_URLS.get() {
                        queue.lock().expect("open URL queue").push(text.to_string());
                    }
                }
            }
        }
    }

    pub fn install() {
        OPEN_URLS.get_or_init(|| Mutex::new(Vec::new()));
        if INSTALLED.load(Ordering::SeqCst) {
            return;
        }
        let selector = sel!(application:openURLs:);
        let Some(class) = AnyClass::get("WinitApplicationDelegate") else {
            return;
        };
        if class.instance_method(selector).is_some() {
            INSTALLED.store(true, Ordering::SeqCst);
            return;
        }
        let types = CString::new("v@:@@").expect("method encoding");
        // SAFETY: The function implements `application:openURLs:` with the encoding in `types`.
        let imp: Imp = unsafe {
            std::mem::transmute::<
                extern "C" fn(&AnyObject, Sel, &NSApplication, &NSArray<NSURL>),
                Imp,
            >(application_open_urls)
        };
        // SAFETY: The method is absent from winit's delegate class and `imp` matches `types`.
        let added = unsafe {
            ffi::class_addMethod(
                class as *const AnyClass as *mut ffi::objc_class,
                selector.as_ptr(),
                Some(imp),
                types.as_ptr(),
            )
        };
        if added == ffi::YES {
            INSTALLED.store(true, Ordering::SeqCst);
        } else {
            tracing::error!("failed to register macOS sftp URL handler");
        }
    }

    pub fn take_open_urls() -> Vec<String> {
        OPEN_URLS
            .get()
            .map(|queue| std::mem::take(&mut *queue.lock().expect("open URL queue")))
            .unwrap_or_default()
    }
}

#[cfg(target_os = "macos")]
pub fn install_macos_url_handler() {
    macos_url_handler::install();
}

#[cfg(target_os = "macos")]
pub fn take_macos_open_urls() -> Vec<String> {
    macos_url_handler::take_open_urls()
}

fn spawn_reaped(command: &mut Command) -> Result<(), String> {
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(unix)]
fn command_preferring_absolute(candidates: &[&str], fallback: &str) -> Command {
    for path in candidates {
        if Path::new(path).is_file() {
            return Command::new(path);
        }
    }
    Command::new(fallback)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn xdg_mime_command() -> Command {
    command_preferring_absolute(&["/usr/bin/xdg-mime", "/bin/xdg-mime"], "xdg-mime")
}

#[cfg(all(unix, not(target_os = "macos")))]
fn gio_command() -> Command {
    command_preferring_absolute(&["/usr/bin/gio", "/bin/gio"], "gio")
}

#[cfg(unix)]
fn mv_command() -> Command {
    command_preferring_absolute(&["/usr/bin/mv", "/bin/mv"], "mv")
}

#[cfg(all(unix, not(target_os = "macos")))]
fn xdg_applications_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME") {
        dirs.push(PathBuf::from(data_home).join("applications"));
    } else if let Some(home) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join(".local/share/applications"));
    }
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .unwrap_or_else(|_| "/usr/local/share:/usr/share".to_string());
    for data_dir in data_dirs.split(':').filter(|dir| !dir.is_empty()) {
        dirs.push(PathBuf::from(data_dir).join("applications"));
    }
    dirs
}

#[cfg(all(unix, not(target_os = "macos")))]
fn desktop_file_categories(path: &Path) -> Vec<String> {
    let Ok(contents) = fs::read_to_string(path) else {
        return Vec::new();
    };
    contents
        .lines()
        .filter_map(|line| line.strip_prefix("Categories="))
        .flat_map(|categories| categories.split(';'))
        .filter(|category| !category.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(all(unix, not(target_os = "macos")))]
fn desktop_file_is_probably_text_editor(path: &Path) -> bool {
    desktop_file_categories(path)
        .iter()
        .any(|category| category == "TextEditor")
        || !desktop_file_categories(path)
            .iter()
            .any(|category| category == "Viewer")
}

#[cfg(all(unix, not(target_os = "macos")))]
fn default_text_editor_desktop_file() -> Option<PathBuf> {
    let output = xdg_mime_command()
        .args(["query", "default", "text/plain"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let desktop_id = String::from_utf8(output.stdout).ok()?;
    let desktop_id = desktop_id.trim();
    if desktop_id.is_empty()
        || !desktop_id.ends_with(".desktop")
        || desktop_id.contains('/')
        || desktop_id.contains('\\')
    {
        return None;
    }
    xdg_applications_dirs()
        .into_iter()
        .map(|directory| directory.join(desktop_id))
        .find(|path| path.is_file())
}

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
        let metadata = if symlink_metadata.file_type().is_symlink() {
            fs::metadata(entry.path()).unwrap_or_else(|_| symlink_metadata.clone())
        } else {
            symlink_metadata.clone()
        };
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
            .then_with(|| compare_case_insensitive(&left.name, &right.name))
    });
    Ok(items)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn move_local_to_trash(path: &Path) -> std::io::Result<()> {
    let output = gio_command()
        .arg("trash")
        .arg("--")
        .arg(path)
        .output()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                std::io::Error::other(
                    "gio commandが見つかりません。GLib utilitiesをinstallしてください",
                )
            } else {
                error
            }
        })?;
    if output.status.success() {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if detail.is_empty() {
        Err(std::io::Error::other(format!(
            "gio trash exited with {}",
            output.status
        )))
    } else {
        Err(std::io::Error::other(detail))
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn move_local_to_trash(path: &Path) -> std::io::Result<()> {
    trash::delete(path).map_err(|error| std::io::Error::other(error.to_string()))
}

#[cfg(not(any(unix, windows)))]
fn move_local_to_trash(_path: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other(
        "このplatformではTrash/Recycle Binを利用できません",
    ))
}

#[cfg(unix)]
fn move_across_devices(source: &Path, destination: &Path) -> std::io::Result<()> {
    let output = mv_command()
        .arg("-n")
        .arg("--")
        .arg(source)
        .arg(destination)
        .output()?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(std::io::Error::other(if detail.is_empty() {
            format!("mv exited with {}", output.status)
        } else {
            detail
        }));
    }

    let source_exists = fs::symlink_metadata(source).is_ok();
    let destination_exists = fs::symlink_metadata(destination).is_ok();
    match (source_exists, destination_exists) {
        (false, true) => Ok(()),
        (true, true) => Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "move destination already exists",
        )),
        (true, false) => Err(std::io::Error::other(
            "cross-device move did not create the destination",
        )),
        (false, false) => Err(std::io::Error::other(
            "cross-device move removed the source without creating the destination",
        )),
    }
}

#[cfg(windows)]
fn push_wide_str(target: &mut Vec<u16>, value: &str) {
    target.extend(value.encode_utf16());
}

#[cfg(windows)]
fn windows_wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt as _;

    const BACKSLASH: u16 = 0x5c;

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    for unit in &mut wide {
        if *unit == u16::from(b'/') {
            *unit = BACKSLASH;
        }
    }
    let is_unc = wide.len() >= 2 && wide[0] == BACKSLASH && wide[1] == BACKSLASH;
    let is_verbatim =
        wide.len() >= 4 && wide[..4] == [BACKSLASH, BACKSLASH, u16::from(b'?'), BACKSLASH];
    let is_device =
        wide.len() >= 4 && wide[..4] == [BACKSLASH, BACKSLASH, u16::from(b'.'), BACKSLASH];
    let is_drive_absolute = wide.len() >= 3
        && wide[1] == u16::from(b':')
        && (wide[2] == BACKSLASH || wide[2] == u16::from(b'/'));
    let mut prefixed = Vec::new();
    if is_verbatim || is_device {
        prefixed = wide;
    } else if is_unc {
        push_wide_str(&mut prefixed, "\\\\?\\UNC\\");
        prefixed.extend_from_slice(&wide[2..]);
    } else if is_drive_absolute {
        push_wide_str(&mut prefixed, "\\\\?\\");
        prefixed.extend_from_slice(&wide);
    } else {
        prefixed = wide;
    }
    prefixed.push(0);
    prefixed
}

#[cfg(windows)]
fn move_file_across_devices(source: &Path, destination: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_COPY_ALLOWED};

    let source_wide = windows_wide_path(source);
    let destination_wide = windows_wide_path(destination);
    // SAFETY: both pointers are valid NUL-terminated UTF-16 strings that outlive the call.
    let moved = unsafe {
        MoveFileExW(
            source_wide.as_ptr(),
            destination_wide.as_ptr(),
            MOVEFILE_COPY_ALLOWED,
        )
    };
    if moved == 0 {
        return Err(std::io::Error::last_os_error());
    }
    if fs::symlink_metadata(source).is_ok() {
        let _ = fs::remove_file(destination);
        return Err(std::io::Error::other(
            "cross-device move copied the file but could not remove the source",
        ));
    }
    if fs::symlink_metadata(destination).is_err() {
        return Err(std::io::Error::other(
            "cross-device move did not create the destination",
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn move_symlink_across_devices(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::FileTypeExt as _;

    let metadata = fs::symlink_metadata(source)?;
    let original = fs::read_link(source)?;
    let is_directory = metadata.file_type().is_symlink_dir();
    if is_directory {
        std::os::windows::fs::symlink_dir(&original, destination)?;
    } else {
        std::os::windows::fs::symlink_file(&original, destination)?;
    }
    let remove_result = if is_directory {
        fs::remove_dir(source)
    } else {
        fs::remove_file(source)
    };
    match remove_result {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            if is_directory {
                let _ = fs::remove_dir(destination);
            } else {
                let _ = fs::remove_file(destination);
            }
            Err(error)
        }
    }
}

#[cfg(windows)]
fn move_directory_across_devices(source: &Path, destination: &Path) -> std::io::Result<()> {
    fs::create_dir(destination)?;
    let robocopy = std::env::var_os("SystemRoot")
        .map(|root| Path::new(&root).join("System32").join("robocopy.exe"))
        .unwrap_or_else(|| PathBuf::from("robocopy"));
    let output = Command::new(robocopy)
        .arg(source)
        .arg(destination)
        .args([
            "/E",
            "/MOVE",
            "/COPY:DAT",
            "/DCOPY:T",
            "/SL",
            "/SJ",
            "/NFL",
            "/NDL",
            "/NJH",
            "/NP",
            "/R:2",
            "/W:1",
        ])
        .output()?;
    let Some(code) = output.status.code() else {
        let _ = fs::remove_dir(destination);
        return Err(std::io::Error::other(
            "robocopy terminated without an exit code",
        ));
    };
    if code <= 1 && fs::symlink_metadata(source).is_err() {
        return Ok(());
    }
    if code <= 1 {
        return Err(std::io::Error::other(
            "cross-device directory move left the source in place",
        ));
    }
    if fs::symlink_metadata(destination).is_ok_and(|metadata| metadata.is_dir())
        && fs::read_dir(destination).is_ok_and(|mut entries| entries.next().is_none())
    {
        let _ = fs::remove_dir(destination);
    }
    let detail = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Err(std::io::Error::other(if detail.is_empty() {
        format!("robocopy exited with {code}")
    } else {
        detail
    }))
}

#[cfg(windows)]
fn move_across_devices(source: &Path, destination: &Path) -> std::io::Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    if metadata.file_type().is_symlink() {
        move_symlink_across_devices(source, destination)
    } else if metadata.is_dir() {
        move_directory_across_devices(source, destination)
    } else {
        move_file_across_devices(source, destination)
    }
}

fn move_local_entry(source: &Path, destination: &Path) -> std::io::Result<()> {
    if fs::symlink_metadata(destination).is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "move destination already exists",
        ));
    }
    match fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::CrossesDevices => {
            move_across_devices(source, destination)
        }
        Err(error) => Err(error),
    }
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
            LocalOperation::Rename | LocalOperation::Move => {
                if let Some(destination) = destination {
                    if operation == LocalOperation::Move {
                        move_local_entry(&path, &destination)
                    } else if fs::symlink_metadata(&destination).is_ok() {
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
            LocalOperation::Delete => move_local_to_trash(&path),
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
    let _ = command_preferring_absolute(
        &[
            "/usr/bin/update-desktop-database",
            "/bin/update-desktop-database",
        ],
        "update-desktop-database",
    )
    .arg(&applications)
    .status();
    let status = xdg_mime_command()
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
        return spawn_reaped(Command::new("notepad.exe").arg(path));
    }
    #[cfg(target_os = "macos")]
    {
        return spawn_reaped(Command::new("open").args(["-a", "TextEdit"]).arg(path));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let default_editor = default_text_editor_desktop_file()
            .filter(|desktop_file| desktop_file_is_probably_text_editor(desktop_file));
        if let Some(desktop_file) = default_editor {
            if gio_command()
                .arg("launch")
                .arg(desktop_file)
                .arg(path)
                .status()
                .is_ok_and(|status| status.success())
            {
                return Ok(());
            }
        }
        for editor in [
            "gnome-text-editor",
            "gedit",
            "kwrite",
            "kate",
            "pluma",
            "mousepad",
            "xed",
            "leafpad",
            "code",
        ] {
            if spawn_reaped(Command::new(editor).arg(path)).is_ok() {
                return Ok(());
            }
        }
        Err(
            "GUI text editorが見つかりません。既定のtext editor、gedit、KWrite、VS Codeなどをinstallしてください"
                .to_string(),
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        return Err("このplatformでは外部編集を開けません".to_string());
    }
}

pub fn open_path(path: &Path) -> Result<(), String> {
    open::that(path).map_err(|error| error.to_string())
}

#[cfg(target_os = "macos")]
pub fn quick_look_path(path: &Path) -> Result<(), String> {
    spawn_reaped(Command::new("qlmanage").arg("-p").arg(path))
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
    let file = fs::File::open(path).map_err(|error| error.to_string())?;
    let mut reader = std::io::BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| error.to_string())?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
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
        let nonutf8_result = fs::write(
            temp.path()
                .join(std::ffi::OsStr::from_bytes(b"invalid-\xff")),
            b"",
        );
        #[cfg(target_os = "macos")]
        if nonutf8_result.is_err() {
            return;
        }
        nonutf8_result.expect("nonutf8 file");
        let entries = list_local_directory(temp.path()).expect("list");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "visible");
    }

    #[test]
    fn move_local_entry_moves_nested_tree_without_overwrite() {
        let temp = tempfile::tempdir().expect("tempdir");
        let source = temp.path().join("source");
        let nested = source.join("nested");
        fs::create_dir_all(&nested).expect("source dirs");
        fs::write(nested.join("file.txt"), b"contents").expect("source file");
        let destination = temp.path().join("destination");

        move_local_entry(&source, &destination).expect("move");
        assert!(!source.exists());
        assert_eq!(
            fs::read(destination.join("nested/file.txt")).expect("moved file"),
            b"contents"
        );
    }

    #[test]
    fn move_local_entry_preserves_existing_destination_on_conflict() {
        let temp = tempfile::tempdir().expect("tempdir");
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        fs::write(&source, b"source").expect("source");
        fs::write(&destination, b"destination").expect("destination");

        assert!(move_local_entry(&source, &destination).is_err());
        assert_eq!(fs::read(&source).expect("source remains"), b"source");
        assert_eq!(
            fs::read(&destination).expect("destination remains"),
            b"destination"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn desktop_file_editor_category_detection_allows_unknown_editors() {
        let temp = tempfile::tempdir().expect("tempdir");
        let desktop = temp.path().join("app.desktop");
        fs::write(
            &desktop,
            "[Desktop Entry]\nType=Application\nCategories=Utility;TextEditor;\n",
        )
        .expect("editor desktop file");
        assert!(desktop_file_is_probably_text_editor(&desktop));
        fs::write(
            &desktop,
            "[Desktop Entry]\nType=Application\nCategories=Utility;Viewer;\n",
        )
        .expect("viewer desktop file");
        assert!(!desktop_file_is_probably_text_editor(&desktop));
        fs::write(&desktop, "[Desktop Entry]\nType=Application\n")
            .expect("uncategorized desktop file");
        assert!(desktop_file_is_probably_text_editor(&desktop));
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
