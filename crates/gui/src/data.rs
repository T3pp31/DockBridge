use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine as _;
use dockbridge_uniffi::AppConfigRecord;
use rand::TryRng as _;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;
use zeroize::Zeroizing;

#[cfg(target_os = "macos")]
pub const SERVICE_NAME: &str = "com.dockbridge.egui";
#[cfg(not(target_os = "macos"))]
pub const SERVICE_NAME: &str = "com.dockbridge";
const PROFILE_MASTER_KEY_ACCOUNT: &str = "encryption-key.profiles.master-key";
const PROFILE_STORE_VERSION: u32 = 1;
const AES_NONCE_BYTES: usize = 12;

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

fn io_error(path: &Path, error: std::io::Error) -> DataError {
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

fn atomic_write_secure(path: &Path, bytes: &[u8]) -> Result<(), DataError> {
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

fn read_secure_file(path: &Path) -> Result<Option<Vec<u8>>, DataError> {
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

fn open_credential_store() -> keyring_core::Result<Arc<keyring_core::CredentialStore>> {
    #[cfg(target_os = "macos")]
    let store = apple_native_keyring_store::keychain::Store::new()?;
    #[cfg(windows)]
    let store = windows_native_keyring_store::Store::new()?;
    #[cfg(all(
        unix,
        not(any(target_os = "macos", target_os = "ios", target_os = "android"))
    ))]
    let store = zbus_secret_service_keyring_store::Store::new()?;
    #[cfg(all(any(unix, windows), not(any(target_os = "ios", target_os = "android"))))]
    {
        Ok(store)
    }

    #[cfg(not(all(any(unix, windows), not(any(target_os = "ios", target_os = "android")))))]
    Err(keyring_core::Error::Invalid(
        "platform".to_string(),
        "must be macOS, Windows, or a non-iOS, non-Android *nix variant".to_string(),
    ))
}

fn keyring_entry(account: &str) -> Result<keyring_core::Entry, DataError> {
    static STORE: LazyLock<keyring_core::Result<Arc<keyring_core::CredentialStore>>> =
        LazyLock::new(open_credential_store);
    let store = STORE
        .as_ref()
        .map_err(|_| DataError::CredentialStore(keyring_core::Error::NoDefaultStore.to_string()))?;
    keyring_core::Entry::new_in_store(store, SERVICE_NAME, account)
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
        Err(keyring_core::Error::NoEntry) => Ok(None),
        Err(error) => Err(DataError::CredentialStore(error.to_string())),
    }
}

pub fn delete_secret(account: &str) -> Result<(), DataError> {
    match keyring_entry(account)?.delete_credential() {
        Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
        Err(error) => Err(DataError::CredentialStore(error.to_string())),
    }
}

pub fn password_account(profile_id: Uuid) -> String {
    format!("profile.{profile_id}.password")
}

pub fn passphrase_account(profile_id: Uuid) -> String {
    format!("profile.{profile_id}.key-passphrase")
}

fn random_bytes<const N: usize>() -> Result<[u8; N], DataError> {
    let mut bytes = [0_u8; N];
    rand::rng().try_fill_bytes(&mut bytes).map_err(|error| {
        DataError::Encryption(format!("failed to generate random bytes: {error}"))
    })?;
    Ok(bytes)
}

fn decode_master_key(encoded: &str) -> Result<Zeroizing<[u8; 32]>, DataError> {
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.as_bytes())
        .map_err(|error| DataError::Encryption(format!("invalid master key encoding: {error}")))?;
    let decoded = Zeroizing::new(decoded);
    let bytes: [u8; 32] = decoded
        .as_slice()
        .try_into()
        .map_err(|_| DataError::Encryption("master key must be 32 bytes".to_string()))?;
    Ok(Zeroizing::new(bytes))
}

fn load_master_key() -> Result<Option<Zeroizing<[u8; 32]>>, DataError> {
    load_secret(PROFILE_MASTER_KEY_ACCOUNT)?
        .as_deref()
        .map(|encoded| decode_master_key(encoded))
        .transpose()
}

fn load_or_create_master_key() -> Result<Zeroizing<[u8; 32]>, DataError> {
    if let Some(key) = load_master_key()? {
        return Ok(key);
    }
    let key = random_bytes::<32>()?;
    save_secret(
        PROFILE_MASTER_KEY_ACCOUNT,
        &base64::engine::general_purpose::STANDARD.encode(key),
    )?;
    Ok(Zeroizing::new(key))
}

#[derive(Serialize, Deserialize)]
struct EncryptedProfilesEnvelope {
    version: u32,
    nonce_base64: String,
    ciphertext_base64: String,
}

fn encrypt_profiles(profiles: &[ConnectionProfileData]) -> Result<Vec<u8>, DataError> {
    let key = load_or_create_master_key()?;
    let cipher = Aes256Gcm::new_from_slice(&*key)
        .map_err(|error| DataError::Encryption(error.to_string()))?;
    let nonce_bytes = random_bytes::<AES_NONCE_BYTES>()?;
    let plaintext =
        serde_json::to_vec(profiles).map_err(|error| DataError::InvalidData(error.to_string()))?;
    let nonce: &Nonce<aes_gcm::aead::consts::U12> = nonce_bytes
        .as_slice()
        .try_into()
        .map_err(|error| DataError::Encryption(format!("invalid nonce length: {error:?}")))?;
    let ciphertext = cipher
        .encrypt(nonce, plaintext.as_slice())
        .map_err(|error| DataError::Encryption(error.to_string()))?;
    let envelope = EncryptedProfilesEnvelope {
        version: PROFILE_STORE_VERSION,
        nonce_base64: base64::engine::general_purpose::STANDARD.encode(nonce_bytes),
        ciphertext_base64: base64::engine::general_purpose::STANDARD.encode(ciphertext),
    };
    serde_json::to_vec_pretty(&envelope).map_err(|error| DataError::InvalidData(error.to_string()))
}

fn decrypt_profiles(bytes: &[u8]) -> Result<Vec<ConnectionProfileData>, DataError> {
    let envelope: EncryptedProfilesEnvelope = serde_json::from_slice(bytes).map_err(|error| {
        DataError::InvalidData(format!("profiles store is not encrypted JSON: {error}"))
    })?;
    if envelope.version != PROFILE_STORE_VERSION {
        return Err(DataError::InvalidData(format!(
            "unsupported profiles store version {}",
            envelope.version
        )));
    }
    let nonce = base64::engine::general_purpose::STANDARD
        .decode(envelope.nonce_base64)
        .map_err(|error| DataError::InvalidData(format!("invalid nonce: {error}")))?;
    let ciphertext = base64::engine::general_purpose::STANDARD
        .decode(envelope.ciphertext_base64)
        .map_err(|error| DataError::InvalidData(format!("invalid ciphertext: {error}")))?;
    let key = load_master_key()?
        .ok_or_else(|| DataError::Encryption("profile master key is missing".to_string()))?;
    let cipher = Aes256Gcm::new_from_slice(&*key)
        .map_err(|error| DataError::Encryption(error.to_string()))?;
    let nonce: &Nonce<aes_gcm::aead::consts::U12> = nonce
        .as_slice()
        .try_into()
        .map_err(|error| DataError::InvalidData(format!("invalid nonce length: {error:?}")))?;
    let plaintext = cipher
        .decrypt(nonce, ciphertext.as_slice())
        .map_err(|error| DataError::Encryption(format!("profiles cannot be decrypted: {error}")))?;
    serde_json::from_slice(&plaintext).map_err(|error| DataError::InvalidData(error.to_string()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AuthKind {
    Password,
    PrivateKey,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OverwritePreference {
    Ask,
    #[default]
    Replace,
    FailIfExists,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustedEndpoint {
    pub host: String,
    pub port: u16,
    pub username: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionProfileData {
    pub id: Uuid,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth_kind: AuthKind,
    pub private_key_path: Option<String>,
    pub last_connected_at_unix: Option<u64>,
    pub last_local_path: Option<String>,
    pub last_remote_path: Option<String>,
    pub initial_remote_path: Option<String>,
    pub initial_local_path: Option<String>,
    /// Stored inside the AES-GCM authenticated profile envelope. Unlike a
    /// plain JSON trust list, endpoint trust cannot be altered without the OS
    /// credential store's master key.
    pub trusted_endpoint: Option<TrustedEndpoint>,
}

impl ConnectionProfileData {
    pub fn new(name: String, host: String, username: String) -> Self {
        Self {
            id: Uuid::new_v4(),
            name,
            host,
            port: 22,
            username,
            auth_kind: AuthKind::Password,
            private_key_path: None,
            last_connected_at_unix: None,
            last_local_path: None,
            last_remote_path: None,
            initial_remote_path: None,
            initial_local_path: None,
            trusted_endpoint: None,
        }
    }

    pub fn display_name(&self) -> String {
        if self.name.trim().is_empty() {
            format!("{}@{}", self.username, self.host)
        } else {
            self.name.clone()
        }
    }

    pub fn endpoint(&self) -> TrustedEndpoint {
        TrustedEndpoint {
            host: self.host.clone(),
            port: self.port,
            username: self.username.clone(),
        }
    }

    pub fn endpoint_label(&self) -> String {
        format!("{}@{}:{}", self.username, self.host, self.port)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuiSettings {
    pub connection_timeout_secs: u64,
    pub session_health_check_interval_secs: u64,
    pub transfer_retry_count: u32,
    pub transfer_chunk_size_bytes: u64,
    pub transfer_download_pipeline_depth: u64,
    pub transfer_upload_pipeline_depth: u64,
    pub transfer_file_parallelism: u64,
    pub ssh_inactivity_timeout_secs: Option<u64>,
    pub ssh_keepalive_interval_secs: u64,
    pub default_local_path: String,
    pub show_hidden_files: bool,
    pub merge_openssh_known_hosts_on_connect: bool,
    pub openssh_known_hosts_path: String,
    pub known_hosts_strict_mode: bool,
    pub fail_connect_on_openssh_merge_error: bool,
    pub directory_walk_max_files: u64,
    pub directory_walk_max_depth: u32,
    pub directory_walk_max_total_bytes: u64,
    pub transfer_overwrite_policy: OverwritePreference,
    pub notify_when_transfers_finish: bool,
    pub play_transfer_notification_sound: bool,
    pub skipped_update_version: Option<String>,
    pub last_update_check_unix: Option<u64>,
    pub update_check_backoff_until_unix: Option<u64>,
}

impl Default for GuiSettings {
    fn default() -> Self {
        Self {
            connection_timeout_secs: 30,
            session_health_check_interval_secs: 10,
            transfer_retry_count: 3,
            transfer_chunk_size_bytes: 262_144,
            transfer_download_pipeline_depth: 64,
            transfer_upload_pipeline_depth: 64,
            transfer_file_parallelism: 2,
            ssh_inactivity_timeout_secs: Some(600),
            ssh_keepalive_interval_secs: 30,
            default_local_path: dirs::home_dir()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| ".".to_string()),
            show_hidden_files: false,
            merge_openssh_known_hosts_on_connect: true,
            openssh_known_hosts_path: "~/.ssh/known_hosts".to_string(),
            known_hosts_strict_mode: true,
            fail_connect_on_openssh_merge_error: true,
            directory_walk_max_files: 100_000,
            directory_walk_max_depth: 64,
            directory_walk_max_total_bytes: 100 * 1024 * 1024 * 1024,
            transfer_overwrite_policy: OverwritePreference::Replace,
            notify_when_transfers_finish: true,
            play_transfer_notification_sound: true,
            skipped_update_version: None,
            last_update_check_unix: None,
            update_check_backoff_until_unix: None,
        }
    }
}

impl GuiSettings {
    pub fn normalized(mut self) -> Self {
        self.connection_timeout_secs = self.connection_timeout_secs.clamp(1, 3_600);
        self.session_health_check_interval_secs =
            self.session_health_check_interval_secs.clamp(1, 3_600);
        if let Some(timeout) = self.ssh_inactivity_timeout_secs {
            self.ssh_inactivity_timeout_secs = Some(timeout.clamp(1, 86_400));
        }
        self.ssh_keepalive_interval_secs = self.ssh_keepalive_interval_secs.clamp(0, 3_600);
        self.transfer_retry_count = self.transfer_retry_count.min(10);
        self.transfer_chunk_size_bytes = self.transfer_chunk_size_bytes.clamp(4_096, 8_388_608);
        self.transfer_download_pipeline_depth = self.transfer_download_pipeline_depth.clamp(1, 256);
        self.transfer_upload_pipeline_depth = self.transfer_upload_pipeline_depth.clamp(1, 256);
        self.transfer_file_parallelism = self.transfer_file_parallelism.clamp(1, 4);
        self.directory_walk_max_files = self.directory_walk_max_files.max(1);
        self.directory_walk_max_depth = self.directory_walk_max_depth.clamp(1, 1_024);
        self.directory_walk_max_total_bytes = self.directory_walk_max_total_bytes.max(1);
        if self.default_local_path.trim().is_empty() {
            self.default_local_path = Self::default().default_local_path;
        }
        if self.openssh_known_hosts_path.trim().is_empty() {
            self.openssh_known_hosts_path = Self::default().openssh_known_hosts_path;
        }
        self
    }

    pub fn to_record(&self, known_hosts_path: String) -> AppConfigRecord {
        AppConfigRecord {
            connection_timeout_secs: self.connection_timeout_secs,
            session_health_check_interval_secs: self.session_health_check_interval_secs,
            transfer_retry_count: self.transfer_retry_count,
            transfer_chunk_size_bytes: self.transfer_chunk_size_bytes,
            transfer_download_pipeline_depth: self.transfer_download_pipeline_depth,
            transfer_upload_pipeline_depth: self.transfer_upload_pipeline_depth,
            transfer_file_parallelism: self.transfer_file_parallelism,
            ssh_inactivity_timeout_secs: self.ssh_inactivity_timeout_secs,
            ssh_keepalive_interval_secs: self.ssh_keepalive_interval_secs,
            known_hosts_path,
            openssh_known_hosts_path: self.openssh_known_hosts_path.clone(),
            merge_openssh_known_hosts_on_connect: self.merge_openssh_known_hosts_on_connect,
            known_hosts_strict_mode: self.known_hosts_strict_mode,
            fail_connect_on_openssh_merge_error: self.fail_connect_on_openssh_merge_error,
            directory_walk_max_files: self.directory_walk_max_files,
            directory_walk_max_depth: self.directory_walk_max_depth,
            directory_walk_max_total_bytes: self.directory_walk_max_total_bytes,
        }
    }
}

fn settings_path() -> Result<PathBuf, DataError> {
    Ok(app_data_dir()?.join("settings.json"))
}

pub fn load_settings() -> Result<GuiSettings, DataError> {
    let path = settings_path()?;
    let Some(bytes) = read_secure_file(&path)? else {
        return Ok(GuiSettings::default());
    };
    let settings: GuiSettings = serde_json::from_slice(&bytes)
        .map_err(|error| DataError::InvalidData(format!("settings cannot be decoded: {error}")))?;
    Ok(settings.normalized())
}

pub fn save_settings(settings: &GuiSettings) -> Result<(), DataError> {
    let normalized = settings.clone().normalized();
    let bytes = serde_json::to_vec_pretty(&normalized)
        .map_err(|error| DataError::InvalidData(error.to_string()))?;
    atomic_write_secure(&settings_path()?, &bytes)
}

fn profiles_path() -> Result<PathBuf, DataError> {
    Ok(app_data_dir()?.join("profiles.json"))
}

pub fn load_profiles() -> Result<Vec<ConnectionProfileData>, DataError> {
    let path = profiles_path()?;
    let Some(bytes) = read_secure_file(&path)? else {
        return Ok(Vec::new());
    };
    decrypt_profiles(&bytes)
}

pub fn merge_profile_snapshots(
    base: &[ConnectionProfileData],
    current: &[ConnectionProfileData],
    disk: &[ConnectionProfileData],
) -> Vec<ConnectionProfileData> {
    let mut merged = disk.to_vec();
    for base_profile in base {
        if !current.iter().any(|profile| profile.id == base_profile.id) {
            merged.retain(|profile| profile.id != base_profile.id);
        }
    }
    for current_profile in current {
        let changed = base
            .iter()
            .find(|profile| profile.id == current_profile.id)
            .is_none_or(|base_profile| base_profile != current_profile);
        if !changed {
            continue;
        }
        if let Some(existing) = merged
            .iter_mut()
            .find(|profile| profile.id == current_profile.id)
        {
            *existing = current_profile.clone();
        } else {
            merged.push(current_profile.clone());
        }
    }
    merged
}

pub fn save_profiles(profiles: &[ConnectionProfileData]) -> Result<(), DataError> {
    let encrypted = encrypt_profiles(profiles)?;
    atomic_write_secure(&profiles_path()?, &encrypted)
}

pub fn delete_profile_secrets(profile_id: Uuid) -> Result<(), DataError> {
    delete_secret(&password_account(profile_id))?;
    delete_secret(&passphrase_account(profile_id))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshConfigHost {
    pub alias: String,
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_files: Vec<String>,
}

fn strip_ssh_config_comment(line: &str) -> &str {
    let mut escaped = false;
    let mut quoted = false;
    for (index, character) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            '"' => quoted = !quoted,
            '#' if !quoted => return &line[..index],
            _ => {}
        }
    }
    line
}

fn ssh_tokens(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for character in strip_ssh_config_comment(line).chars() {
        if escaped {
            current.push(character);
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            '=' if !quoted && current.is_empty() => {}
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn expand_identity_file(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest).display().to_string();
        }
    }
    path.to_string()
}

/// Parses the OpenSSH `Host` subset DockBridge imports. Exact aliases are
/// importable; wildcard/negated blocks are retained as matching defaults.
pub fn parse_ssh_config(contents: &str) -> Vec<SshConfigHost> {
    #[derive(Default)]
    struct Block {
        patterns: Vec<String>,
        directives: Vec<(String, Vec<String>)>,
        global: bool,
    }

    let mut blocks = vec![Block {
        global: true,
        ..Block::default()
    }];
    let mut aliases: Vec<String> = Vec::new();
    let mut seen_aliases = HashSet::new();

    for raw in contents.lines() {
        let tokens = ssh_tokens(raw);
        if tokens.is_empty() {
            continue;
        }
        let keyword = tokens[0].to_ascii_lowercase();
        if keyword == "host" {
            let patterns = tokens[1..].to_vec();
            blocks.push(Block {
                patterns: patterns.clone(),
                directives: Vec::new(),
                global: false,
            });
            for pattern in &patterns {
                if !pattern.contains('*') && !pattern.contains('?') && !pattern.starts_with('!') {
                    let normalized = pattern.to_ascii_lowercase();
                    if seen_aliases.insert(normalized) {
                        aliases.push(pattern.clone());
                    }
                }
            }
        } else if keyword == "match" {
            blocks.push(Block::default());
        } else {
            let index = blocks.len().saturating_sub(1);
            blocks[index]
                .directives
                .push((keyword, tokens[1..].to_vec()));
        }
    }

    aliases
        .into_iter()
        .filter_map(|alias| {
            let alias_lower = alias.to_ascii_lowercase();
            let mut result = SshConfigHost {
                alias: alias.clone(),
                hostname: None,
                user: None,
                port: None,
                identity_files: Vec::new(),
            };
            for block in &blocks {
                if !block.global {
                    let mut positive = false;
                    for pattern in &block.patterns {
                        if let Some(negated) = pattern.strip_prefix('!') {
                            if wildcard_match(negated, &alias_lower) {
                                positive = false;
                                break;
                            }
                        } else if wildcard_match(&pattern.to_ascii_lowercase(), &alias_lower) {
                            positive = true;
                        }
                    }
                    if !positive {
                        continue;
                    }
                }
                for (key, arguments) in &block.directives {
                    match (key.as_str(), arguments.first()) {
                        ("hostname", Some(value)) if result.hostname.is_none() => {
                            if !value.contains('%') && !value.contains('\0') {
                                result.hostname = Some(value.clone());
                            }
                        }
                        ("user", Some(value)) if result.user.is_none() => {
                            if !value.contains('%') && !value.contains('\0') {
                                result.user = Some(value.clone());
                            }
                        }
                        ("port", Some(value)) if result.port.is_none() => {
                            if let Ok(port) = value.parse::<u16>() {
                                if port != 0 {
                                    result.port = Some(port);
                                }
                            }
                        }
                        ("identityfile", Some(value)) => {
                            result.identity_files.push(expand_identity_file(value));
                        }
                        _ => {}
                    }
                }
            }
            if result.hostname.is_some()
                || result.user.is_some()
                || result.port.is_some()
                || !result.identity_files.is_empty()
            {
                Some(result)
            } else {
                None
            }
        })
        .collect()
}

fn wildcard_match(pattern: &str, value: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if !pattern.contains('*') && !pattern.contains('?') {
        return pattern == value;
    }
    let pattern = pattern.as_bytes();
    let value = value.as_bytes();
    let mut p = 0;
    let mut v = 0;
    let mut star = None;
    let mut star_value = 0;
    while v < value.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == value[v]) {
            p += 1;
            v += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            star_value = v;
            p += 1;
        } else if let Some(star_index) = star {
            p = star_index + 1;
            star_value += 1;
            v = star_value;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

pub fn profiles_from_ssh_config(hosts: &[SshConfigHost]) -> Vec<ConnectionProfileData> {
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "user".to_string());
    hosts
        .iter()
        .map(|host| {
            let mut profile = ConnectionProfileData::new(
                host.alias.clone(),
                host.hostname.clone().unwrap_or_else(|| host.alias.clone()),
                host.user.clone().unwrap_or_else(|| user.clone()),
            );
            profile.port = host.port.unwrap_or(22);
            if let Some(key) = host.identity_files.first() {
                profile.auth_kind = AuthKind::PrivateKey;
                profile.private_key_path = Some(key.clone());
            }
            profile
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct ExternalSftpRequest {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub remote_path: Option<String>,
}

fn contains_control(value: &str) -> bool {
    value.chars().any(char::is_control)
}

fn raw_url_path(input: &str) -> &str {
    let Some(after_scheme) = input.split_once("://").map(|(_, rest)| rest) else {
        return "";
    };
    let Some(path_start) = after_scheme.find('/') else {
        return "";
    };
    let path_and_suffix = &after_scheme[path_start..];
    let end = path_and_suffix
        .find(['?', '#'])
        .unwrap_or(path_and_suffix.len());
    &path_and_suffix[..end]
}

fn raw_path_has_parent_traversal(input: &str) -> bool {
    let raw_path = raw_url_path(input);
    let decoded = urlencoding_decode(raw_path).unwrap_or_else(|_| raw_path.to_string());
    decoded.split('/').any(|segment| segment == "..")
}

pub fn parse_sftp_url(input: &str) -> Result<ExternalSftpRequest, String> {
    let url = url::Url::parse(input).map_err(|error| format!("invalid SFTP URL: {error}"))?;
    if url.scheme() != "sftp" {
        return Err("URL scheme must be sftp".to_string());
    }
    if raw_path_has_parent_traversal(input) {
        return Err("remote path must not contain parent traversal".to_string());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "SFTP URL has no host".to_string())?;
    if url.username().is_empty() {
        return Err("SFTP URL has no username".to_string());
    }
    let username = url.username().to_string();
    if contains_control(host) || contains_control(&username) {
        return Err("SFTP URL contains control characters".to_string());
    }
    let path = url.path();
    let remote_path = if path.is_empty() || path == "/" {
        None
    } else {
        let decoded = urlencoding_decode(path)?;
        if contains_control(&decoded) {
            return Err("remote path contains control characters".to_string());
        }
        Some(
            dockbridge_core::normalize_remote_path(&decoded)
                .map_err(|error| format!("invalid remote path: {error}"))?,
        )
    };
    Ok(ExternalSftpRequest {
        host: host.to_string(),
        port: url.port().unwrap_or(22),
        username,
        remote_path,
    })
}

fn urlencoding_decode(value: &str) -> Result<String, String> {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err("truncated percent escape".to_string());
            }
            let hex_value = std::str::from_utf8(&bytes[index + 1..index + 3])
                .map_err(|_| "invalid percent escape".to_string())?;
            let byte = u8::from_str_radix(hex_value, 16)
                .map_err(|_| "invalid percent escape".to_string())?;
            output.push(byte);
            index += 3;
        } else {
            output.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(output).map_err(|_| "remote path is not UTF-8".to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteEditMetadata {
    pub remote_path: String,
    pub file_name: String,
    pub sha256: String,
}

pub const REMOTE_EDIT_METADATA_DIR: &str = ".dockbridge-meta";
pub const REMOTE_EDIT_METADATA_FILE: &str = "remote-edit.json";

pub fn write_remote_edit_metadata(
    directory: &Path,
    metadata: &RemoteEditMetadata,
) -> Result<(), DataError> {
    if validate_entry_name(&metadata.file_name).is_err() {
        return Err(DataError::InvalidData(
            "remote edit file name is not a plain entry name".to_string(),
        ));
    }
    let bytes = serde_json::to_vec_pretty(metadata)
        .map_err(|error| DataError::InvalidData(error.to_string()))?;
    let metadata_directory = directory.join(REMOTE_EDIT_METADATA_DIR);
    fs::create_dir_all(&metadata_directory)
        .map_err(|error| io_error(&metadata_directory, error))?;
    atomic_write_secure(&metadata_directory.join(REMOTE_EDIT_METADATA_FILE), &bytes)
}

pub fn read_remote_edit_metadata(directory: &Path) -> Result<RemoteEditMetadata, DataError> {
    let path = directory
        .join(REMOTE_EDIT_METADATA_DIR)
        .join(REMOTE_EDIT_METADATA_FILE);
    let bytes = fs::read(&path).map_err(|error| io_error(&path, error))?;
    serde_json::from_slice(&bytes).map_err(|error| DataError::InvalidData(error.to_string()))
}

pub fn cleanup_remote_edit_leftovers() -> Result<(usize, usize), DataError> {
    cleanup_remote_edit_leftovers_at(&remote_edit_root()?)
}

fn cleanup_remote_edit_leftovers_at(root: &Path) -> Result<(usize, usize), DataError> {
    let mut removed = 0;
    let mut preserved = 0;
    for entry in fs::read_dir(root).map_err(|error| io_error(root, error))? {
        let entry = entry.map_err(|error| io_error(root, error))?;
        let directory = entry.path();
        let metadata =
            fs::symlink_metadata(&directory).map_err(|error| io_error(&directory, error))?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            preserved += 1;
            continue;
        }
        let clean = read_remote_edit_metadata(&directory)
            .ok()
            .filter(|metadata| validate_entry_name(&metadata.file_name).is_ok())
            .is_some_and(|metadata| {
                let file = directory.join(&metadata.file_name);
                crate::platform::sha256_file(&file)
                    .map(|hash| hash == metadata.sha256)
                    .unwrap_or(false)
            });
        if clean {
            fs::remove_dir_all(&directory).map_err(|error| io_error(&directory, error))?;
            removed += 1;
        } else {
            preserved += 1;
        }
    }
    Ok((removed, preserved))
}

#[derive(Debug, Clone)]
pub struct PathBookmarkData {
    pub id: Uuid,
    pub pane: BookmarkPane,
    pub profile_id: Option<Uuid>,
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BookmarkPane {
    Local,
    Remote,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredBookmark {
    id: Uuid,
    pane: BookmarkPane,
    profile_id: Option<Uuid>,
    name: String,
    path: String,
}

fn bookmarks_path() -> Result<PathBuf, DataError> {
    Ok(app_data_dir()?.join("bookmarks.json"))
}

pub fn load_bookmarks() -> Result<Vec<PathBookmarkData>, DataError> {
    let path = bookmarks_path()?;
    let Some(bytes) = read_secure_file(&path)? else {
        return Ok(Vec::new());
    };
    let stored: Vec<StoredBookmark> = serde_json::from_slice(&bytes)
        .map_err(|error| DataError::InvalidData(format!("bookmarks cannot be decoded: {error}")))?;
    Ok(stored
        .into_iter()
        .map(|bookmark| PathBookmarkData {
            id: bookmark.id,
            pane: bookmark.pane,
            profile_id: bookmark.profile_id,
            name: bookmark.name,
            path: bookmark.path,
        })
        .collect())
}

pub fn save_bookmarks(bookmarks: &[PathBookmarkData]) -> Result<(), DataError> {
    let stored: Vec<StoredBookmark> = bookmarks
        .iter()
        .map(|bookmark| StoredBookmark {
            id: bookmark.id,
            pane: bookmark.pane,
            profile_id: bookmark.profile_id,
            name: bookmark.name.clone(),
            path: bookmark.path.clone(),
        })
        .collect();
    let bytes = serde_json::to_vec_pretty(&stored)
        .map_err(|error| DataError::InvalidData(error.to_string()))?;
    atomic_write_secure(&bookmarks_path()?, &bytes)
}

#[derive(Debug, Clone, Default)]
pub struct NavigationHistory {
    back: Vec<String>,
    forward: Vec<String>,
}

impl NavigationHistory {
    pub fn record(&mut self, path: &str) {
        if self.back.last().is_some_and(|last| last == path) {
            return;
        }
        self.back.push(path.to_string());
        self.forward.clear();
    }

    pub fn back(&mut self, current: &str) -> Option<String> {
        let target = self.back.pop()?;
        self.forward.push(current.to_string());
        Some(target)
    }

    pub fn forward(&mut self, current: &str) -> Option<String> {
        let target = self.forward.pop()?;
        self.back.push(current.to_string());
        Some(target)
    }
}

pub fn validate_entry_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err("名前に path separator、null byte、'.'、'..' は使えません".to_string());
    }
    if name.chars().any(char::is_control) {
        return Err("名前に制御文字は使えません".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use sha2::Digest as _;

    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires the isolated GNOME Keyring fixture: scripts/test-linux-secret-service.sh"]
    fn linux_secret_service_interoperability() {
        let fixture_bus = std::env::var("DOCKBRIDGE_SECRET_SERVICE_FIXTURE_BUS")
            .expect("run scripts/test-linux-secret-service.sh, not on a login session");
        assert!(fixture_bus.starts_with("unix:"));
        assert_eq!(
            std::env::var("DBUS_SESSION_BUS_ADDRESS").as_deref(),
            Ok(fixture_bus.as_str()),
        );

        let profile_id = Uuid::nil();
        let account = password_account(profile_id);
        assert_eq!(
            load_secret(&account)
                .expect("read old password")
                .as_deref()
                .map(String::as_str),
            Some("old-fixture-password"),
        );
        assert!(
            *load_or_create_master_key().expect("read old profile master key") == [0; 32],
            "must reuse the existing profile master key"
        );

        save_secret(&account, "updated-fixture-password").expect("update old password");
        let passphrase = passphrase_account(profile_id);
        save_secret(&passphrase, "new-fixture-passphrase").expect("save new passphrase");
        assert_eq!(
            load_secret(&passphrase)
                .expect("read new passphrase")
                .as_deref()
                .map(String::as_str),
            Some("new-fixture-passphrase"),
        );
        delete_secret(&passphrase).expect("delete passphrase");
        delete_secret(&passphrase).expect("delete absent passphrase");
        assert!(load_secret(&passphrase).expect("check absence").is_none());
    }

    #[test]
    fn ssh_config_exact_host_import() {
        let parsed = parse_ssh_config("Host example\n  HostName example.com\n  User deploy\n  Port 2222\n  IdentityFile ~/.ssh/id_ed25519\n");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].hostname.as_deref(), Some("example.com"));
        assert_eq!(parsed[0].user.as_deref(), Some("deploy"));
        assert_eq!(parsed[0].port, Some(2222));
        assert_eq!(parsed[0].identity_files.len(), 1);
    }

    #[test]
    fn ssh_config_wildcard_defaults_apply() {
        let parsed = parse_ssh_config("Host *\n  User default\nHost web\n  HostName web.example\n");
        assert_eq!(parsed[0].user.as_deref(), Some("default"));
        assert_eq!(parsed[0].hostname.as_deref(), Some("web.example"));
    }

    #[test]
    fn sftp_url_rejects_parent_traversal() {
        assert!(parse_sftp_url("sftp://user@example.com/../etc").is_err());
        assert!(parse_sftp_url("sftp://user@example.com/%2e%2e/etc").is_err());
        assert!(parse_sftp_url("sftp://user@example.com/a/%2E%2E/etc").is_err());
        assert!(parse_sftp_url("sftp://example.com/etc").is_err());
    }

    #[test]
    fn sftp_url_accepts_normal_path() {
        let parsed = parse_sftp_url("sftp://user@example.com:2222/var/www").expect("valid URL");
        assert_eq!(parsed.host, "example.com");
        assert_eq!(parsed.port, 2222);
        assert_eq!(parsed.username, "user");
        assert_eq!(parsed.remote_path.as_deref(), Some("/var/www"));
        let dotted = parse_sftp_url("sftp://user@example.com/a/./b").expect("dot segment URL");
        assert_eq!(dotted.remote_path.as_deref(), Some("/a/b"));
    }

    #[test]
    fn entry_name_validation_rejects_separators() {
        assert!(validate_entry_name("a/b").is_err());
        assert!(validate_entry_name("normal.txt").is_ok());
    }

    #[test]
    fn remote_edit_cleanup_removes_clean_and_preserves_dirty() {
        let temp = tempfile::tempdir().expect("tempdir");
        let clean = temp.path().join("clean");
        let dirty = temp.path().join("dirty");
        fs::create_dir(&clean).expect("clean dir");
        fs::create_dir(&dirty).expect("dirty dir");
        fs::write(clean.join("file.txt"), b"synced").expect("clean file");
        fs::write(dirty.join("file.txt"), b"changed").expect("dirty file");
        for (directory, hash_content) in [(&clean, &b"synced"[..]), (&dirty, &b"original"[..])] {
            let hash = hex::encode(sha2::Sha256::digest(hash_content));
            write_remote_edit_metadata(
                directory,
                &RemoteEditMetadata {
                    remote_path: "/remote/file.txt".to_string(),
                    file_name: "file.txt".to_string(),
                    sha256: hash,
                },
            )
            .expect("metadata");
        }
        let (removed, preserved) = cleanup_remote_edit_leftovers_at(temp.path()).expect("cleanup");
        assert_eq!((removed, preserved), (1, 1));
        assert!(!clean.exists());
        assert!(dirty.exists());
    }

    #[test]
    fn profile_merge_preserves_external_additions_and_applies_deletions() {
        let first = ConnectionProfileData::new("first".into(), "one.example".into(), "u".into());
        let removed =
            ConnectionProfileData::new("removed".into(), "two.example".into(), "u".into());
        let external =
            ConnectionProfileData::new("external".into(), "three.example".into(), "u".into());
        let base = vec![first.clone(), removed.clone()];
        let current = vec![first.clone()];
        let disk = vec![first.clone(), removed, external.clone()];
        let merged = merge_profile_snapshots(&base, &current, &disk);
        assert_eq!(merged.len(), 2);
        assert!(merged.iter().any(|profile| profile.id == first.id));
        assert!(merged.iter().any(|profile| profile.id == external.id));
    }
}
