use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::store::{app_data_dir, atomic_write_secure, read_secure_file, DataError};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OverwritePreference {
    Ask,
    #[default]
    Replace,
    FailIfExists,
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
