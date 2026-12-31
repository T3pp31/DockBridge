use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use thiserror::Error;
use zeroize::Zeroizing;

#[cfg(target_os = "macos")]
pub const SERVICE_NAME: &str = "com.dockbridge.egui";
#[cfg(not(target_os = "macos"))]
pub const SERVICE_NAME: &str = "com.dockbridge";
#[derive(Debug, Error)]
pub enum DataError {
    #[error("application data directory is unavailable")]
    DataDirectoryUnavailable,
    #[error("I/O error at {path}: {message}")]
    Io { path: String, message: String },
    #[error("invalid stored data: {0}")]
    InvalidData(String),
    #[error("OS credential store error: {0}; LinuxではGNOME Keyring/KWalletなどのSecret Serviceが必要です")]
    CredentialStore(String),
    #[error("profile encryption error: {0}")]
    Encryption(String),
    #[error("refusing to use symbolic link as a sensitive store: {0}")]
    SymlinkedStore(String),
}

pub(super) fn io_error(path: &Path, error: std::io::Error) -> DataError {
    DataError::Io {
        path: path.display().to_string(),
        message: error.to_string(),
    }
}

pub fn app_data_dir() -> Result<PathBuf, DataError> {
    let base = dirs::config_dir().ok_or(DataError::DataDirectoryUnavailable)?;
    #[cfg(target_os = "macos")]
    let dir = base.join("DockBridge-egui");
    #[cfg(not(target_os = "macos"))]
    let dir = base.join("DockBridge");
    fs::create_dir_all(&dir).map_err(|error| io_error(&dir, error))?;
    Ok(dir)
}

pub fn known_hosts_path() -> Result<PathBuf, DataError> {
    Ok(app_data_dir()?.join("known_hosts.json"))
}

pub fn remote_edit_root() -> Result<PathBuf, DataError> {
    let dir = app_data_dir()?.join("remote-edit");
    fs::create_dir_all(&dir).map_err(|error| io_error(&dir, error))?;
    Ok(dir)
}

fn reject_symlink(path: &Path) -> Result<(), DataError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(DataError::SymlinkedStore(path.display().to_string()))
        }
        Ok(_) | Err(_) => Ok(()),
    }
}

fn set_owner_only(_path: &Path) -> Result<(), DataError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(_path, fs::Permissions::from_mode(0o600))
            .map_err(|error| io_error(_path, error))?;
    }
    Ok(())
}

pub(super) fn atomic_write_secure(path: &Path, bytes: &[u8]) -> Result<(), DataError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| io_error(parent, error))?;
    }
    reject_symlink(path)?;
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().unwrap_or_else(|| Path::new(".")))
        .map_err(|error| io_error(path, error))?;
    temp.write_all(bytes)
        .map_err(|error| io_error(path, error))?;
    temp.flush().map_err(|error| io_error(path, error))?;
    let temp_path = temp.into_temp_path();
    fs::rename(&temp_path, path).map_err(|error| io_error(path, error))?;
    set_owner_only(path)
}

pub(super) fn read_secure_file(path: &Path) -> Result<Option<Vec<u8>>, DataError> {
    reject_symlink(path)?;
    match fs::read(path) {
        Ok(bytes) => {
            set_owner_only(path)?;
            Ok(Some(bytes))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(path, error)),
    }
}

fn keyring_entry(account: &str) -> Result<keyring::Entry, DataError> {
    keyring::Entry::new(SERVICE_NAME, account)
        .map_err(|error| DataError::CredentialStore(error.to_string()))
}

pub fn save_secret(account: &str, secret: &str) -> Result<(), DataError> {
    keyring_entry(account)?
        .set_password(secret)
        .map_err(|error| DataError::CredentialStore(error.to_string()))
}

pub fn load_secret(account: &str) -> Result<Option<Zeroizing<String>>, DataError> {
    match keyring_entry(account)?.get_password() {
        Ok(secret) => Ok(Some(Zeroizing::new(secret))),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(DataError::CredentialStore(error.to_string())),
    }
}

pub fn delete_secret(account: &str) -> Result<(), DataError> {
    match keyring_entry(account)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(error) => Err(DataError::CredentialStore(error.to_string())),
    }
}
