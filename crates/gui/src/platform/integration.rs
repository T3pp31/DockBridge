#[cfg(all(unix, not(target_os = "macos")))]
use std::fs;
use std::path::Path;
#[cfg(all(unix, not(target_os = "macos")))]
use std::path::PathBuf;
use std::process::Command;
use std::thread;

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

    extern "C-unwind" fn application_open_urls(
        _this: &AnyObject,
        _cmd: Sel,
        _application: &NSApplication,
        urls: &NSArray<NSURL>,
    ) {
        for index in 0..urls.count() {
            let url = urls.objectAtIndex(index);
            if let Some(text) = url.absoluteString() {
                if let Some(queue) = OPEN_URLS.get() {
                    queue.lock().expect("open URL queue").push(text.to_string());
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
        let class_name = CString::new("WinitApplicationDelegate").expect("class name");
        let Some(class) = AnyClass::get(&class_name) else {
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
                extern "C-unwind" fn(&AnyObject, Sel, &NSApplication, &NSArray<NSURL>),
                Imp,
            >(application_open_urls)
        };
        // SAFETY: The method is absent from winit's delegate class and `imp` matches `types`.
        let added = unsafe {
            ffi::class_addMethod(
                class as *const AnyClass as *mut AnyClass,
                selector,
                imp,
                types.as_ptr(),
            )
        };
        if added.as_bool() {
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
pub(super) fn command_preferring_absolute(candidates: &[&str], fallback: &str) -> Command {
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
pub(super) fn gio_command() -> Command {
    command_preferring_absolute(&["/usr/bin/gio", "/bin/gio"], "gio")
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
        spawn_reaped(Command::new("open").args(["-a", "TextEdit"]).arg(path))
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

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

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

    #[test]
    fn desktop_exec_quote_escapes_desktop_entry_metacharacters() {
        assert_eq!(
            desktop_exec_quote(Path::new("/opt/a b/100%/dock\"bridge")),
            "\"/opt/a b/100%%/dock\\\"bridge\""
        );
    }
}
