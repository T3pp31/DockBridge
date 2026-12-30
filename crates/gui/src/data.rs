mod bookmarks;
mod profiles;
mod remote_edit;
mod settings;
mod ssh_config;
mod store;

pub use bookmarks::{load_bookmarks, save_bookmarks, BookmarkPane, PathBookmarkData};
pub use profiles::{
    delete_profile_secrets, load_profiles, merge_profile_snapshots, passphrase_account,
    password_account, save_profiles, AuthKind, ConnectionProfileData, TrustedEndpoint,
};
pub use remote_edit::{
    cleanup_remote_edit_leftovers, write_remote_edit_metadata, RemoteEditMetadata,
};
pub use settings::{load_settings, save_settings, GuiSettings, OverwritePreference};
pub use ssh_config::{parse_ssh_config, profiles_from_ssh_config};
pub use store::{delete_secret, known_hosts_path, load_secret, remote_edit_root, save_secret};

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
    use super::*;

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
}
