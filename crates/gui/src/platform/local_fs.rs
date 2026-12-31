use std::fs;
use std::io::Read as _;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
#[cfg(any(unix, windows))]
use std::process::Command;
use std::time::UNIX_EPOCH;

use sha2::{Digest, Sha256};

#[cfg(unix)]
use super::integration::command_preferring_absolute;
#[cfg(all(unix, not(target_os = "macos")))]
use super::integration::gio_command;

pub fn compare_case_insensitive(left: &str, right: &str) -> std::cmp::Ordering {
    left.chars()
        .flat_map(char::to_lowercase)
        .cmp(right.chars().flat_map(char::to_lowercase))
}

#[derive(Debug, Clone)]
pub struct LocalFileItem {
    pub name: String,
    pub path: String,
    pub is_directory: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub modified_at_secs: Option<u64>,
    pub permissions: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalOperation {
    CreateDirectory,
    Rename,
    Move,
    Delete,
}

#[cfg(unix)]
fn mv_command() -> Command {
    command_preferring_absolute(&["/usr/bin/mv", "/bin/mv"], "mv")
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

pub fn perform_local_operation(
    operation: LocalOperation,
    path: &Path,
    destination: Option<&Path>,
) -> std::io::Result<()> {
    match operation {
        LocalOperation::CreateDirectory => fs::create_dir(path),
        LocalOperation::Rename | LocalOperation::Move => {
            if let Some(destination) = destination {
                if operation == LocalOperation::Move {
                    move_local_entry(path, destination)
                } else if fs::symlink_metadata(destination).is_ok() {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "rename destination already exists",
                    ))
                } else {
                    fs::rename(path, destination)
                }
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "rename destination is missing",
                ))
            }
        }
        LocalOperation::Delete => move_local_to_trash(path),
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
}
