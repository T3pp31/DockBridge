use std::io::Write as _;
use std::sync::mpsc::Sender;
use std::thread;
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use crate::backend::{UiEvent, UpdateInfo};

const GITHUB_REPO: &str = "T3pp31/DockBridge";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = concat!("DockBridge/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    html_url: String,
    body: Option<String>,
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

fn version_components(version: &str) -> Option<Vec<u64>> {
    let normalized = version.strip_prefix('v').unwrap_or(version);
    if normalized.is_empty() {
        return None;
    }
    normalized
        .split('.')
        .map(|part| {
            if part.is_empty() || !part.chars().all(|c| c.is_ascii_digit()) {
                None
            } else {
                part.parse::<u64>().ok()
            }
        })
        .collect()
}

pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    let Some(left) = version_components(candidate) else {
        return false;
    };
    let Some(right) = version_components(current) else {
        return false;
    };
    for index in 0..left.len().max(right.len()) {
        let l = left.get(index).copied().unwrap_or(0);
        let r = right.get(index).copied().unwrap_or(0);
        if l > r {
            return true;
        }
        if l < r {
            return false;
        }
    }
    false
}

fn validate_release_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.scheme() == "https"
        && parsed.host_str() == Some("github.com")
        && parsed
            .path()
            .starts_with(&format!("/{GITHUB_REPO}/releases/"))
    {
        Some(url.to_string())
    } else {
        None
    }
}

fn validate_download_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if parsed.scheme() == "https"
        && (host == "github.com" || host == "objects.githubusercontent.com")
    {
        Some(url.to_string())
    } else {
        None
    }
}

fn expected_asset_name(version: &str) -> String {
    #[cfg(target_os = "macos")]
    return format!("DockBridge-{version}-egui-macOS.zip");
    #[cfg(target_os = "windows")]
    return format!("DockBridge-{version}-Windows.zip");
    #[cfg(all(unix, not(target_os = "macos")))]
    return format!("DockBridge-{version}-Linux.tar.gz");
    #[cfg(not(any(unix, windows)))]
    return format!("DockBridge-{version}.zip");
}

fn release_eligibility(
    version: &str,
    current_version: &str,
    skipped_version: Option<&str>,
) -> Result<(), &'static str> {
    if !is_newer_version(version, current_version) {
        return Err("最新バージョンを利用中です");
    }
    if skipped_version == Some(version) {
        return Err("このバージョンはスキップされています");
    }
    Ok(())
}

async fn check_update(skipped_version: Option<String>) -> Result<UpdateInfo, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|error| error.to_string())?;
    let response = client
        .get(format!(
            "https://api.github.com/repos/{GITHUB_REPO}/releases/latest"
        ))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header("User-Agent", USER_AGENT)
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let status = response.status();
    if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        let retry_after = response
            .headers()
            .get("Retry-After")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("3600")
            .to_string();
        return Err(format!(
            "GitHub API rate limit exceeded (retry after {retry_after})"
        ));
    }
    if !status.is_success() {
        return Err(format!("GitHub release check failed with HTTP {status}"));
    }
    let release: GitHubRelease = response.json().await.map_err(|error| error.to_string())?;
    let version = release
        .tag_name
        .strip_prefix('v')
        .unwrap_or(&release.tag_name)
        .to_string();
    release_eligibility(&version, CURRENT_VERSION, skipped_version.as_deref())
        .map_err(str::to_string)?;
    let release_url = validate_release_url(&release.html_url)
        .ok_or_else(|| "release page URL failed validation".to_string())?;
    let expected = expected_asset_name(&version);
    let download_url = release
        .assets
        .iter()
        .find(|asset| asset.name == expected)
        .and_then(|asset| validate_download_url(&asset.browser_download_url));
    let checksum_name = format!("{expected}.sha256");
    let checksum_url = release
        .assets
        .iter()
        .find(|asset| asset.name == checksum_name)
        .and_then(|asset| validate_download_url(&asset.browser_download_url));
    let asset_name = download_url.as_ref().map(|_| expected);
    Ok(UpdateInfo {
        version,
        release_url,
        download_url,
        checksum_url,
        asset_name,
        notes: release.body.unwrap_or_default(),
    })
}

pub fn spawn_update_check(events: Sender<UiEvent>, skipped_version: Option<String>, manual: bool) {
    thread::spawn(move || {
        let result = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime.block_on(check_update(skipped_version)),
            Err(error) => Err(error.to_string()),
        };
        let _ = events.send(UiEvent::UpdateCheckFinished { result, manual });
    });
}

fn checksum_from_text(text: &str) -> Option<String> {
    let checksum = text.split_whitespace().next()?.to_ascii_lowercase();
    if checksum.len() == 64 && checksum.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(checksum)
    } else {
        None
    }
}

async fn download_verified_update(info: UpdateInfo) -> Result<String, String> {
    let download_url = info
        .download_url
        .ok_or_else(|| "このplatform向けのdownload assetがありません".to_string())?;
    let checksum_url = info
        .checksum_url
        .ok_or_else(|| "checksum assetがないため安全にdownloadできません".to_string())?;
    let asset_name = info
        .asset_name
        .filter(|name| !name.contains('/') && !name.contains('\\') && name != "." && name != "..")
        .ok_or_else(|| "download asset名が不正です".to_string())?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| error.to_string())?;
    let checksum_text = client
        .get(&checksum_url)
        .header("User-Agent", USER_AGENT)
        .send()
        .await
        .map_err(|error| error.to_string())?
        .error_for_status()
        .map_err(|error| error.to_string())?
        .text()
        .await
        .map_err(|error| error.to_string())?;
    let expected_checksum = checksum_from_text(&checksum_text)
        .ok_or_else(|| "checksum assetの形式が不正です".to_string())?;

    let download_dir = dirs::download_dir()
        .or_else(dirs::home_dir)
        .ok_or_else(|| "download directoryを決定できません".to_string())?;
    let destination = download_dir.join(&asset_name);
    if destination.exists() || std::fs::symlink_metadata(&destination).is_ok() {
        let actual = crate::platform::sha256_file(&destination)?;
        if actual == expected_checksum {
            return Ok(destination.display().to_string());
        }
        return Err("同名ファイルが既に存在し、checksumが一致しません。移動または削除してから再試行してください".to_string());
    }

    let mut response = client
        .get(&download_url)
        .header("User-Agent", USER_AGENT)
        .send()
        .await
        .map_err(|error| error.to_string())?
        .error_for_status()
        .map_err(|error| error.to_string())?;
    let mut temp =
        tempfile::NamedTempFile::new_in(&download_dir).map_err(|error| error.to_string())?;
    let mut hasher = Sha256::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        hasher.update(&chunk);
        temp.write_all(&chunk).map_err(|error| error.to_string())?;
    }
    temp.flush().map_err(|error| error.to_string())?;
    let actual_checksum = hex::encode(hasher.finalize());
    if actual_checksum != expected_checksum {
        return Err(format!(
            "checksumが一致しません (expected {expected_checksum}, actual {actual_checksum})"
        ));
    }
    temp.persist(&destination)
        .map_err(|error| error.error.to_string())?;
    Ok(destination.display().to_string())
}

pub fn spawn_update_download(events: Sender<UiEvent>, info: UpdateInfo) {
    thread::spawn(move || {
        let result = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime.block_on(download_verified_update(info)),
            Err(error) => Err(error.to_string()),
        };
        let _ = events.send(UiEvent::UpdateDownloadFinished(result));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_comparison() {
        assert!(is_newer_version("1.2.1", "1.2.0"));
        assert!(is_newer_version("v2.0", "1.9.9"));
        assert!(!is_newer_version("1.2.0", "1.2.0"));
        assert!(!is_newer_version("bad", "1.2.0"));
    }

    #[test]
    fn checksum_text_parsing() {
        assert_eq!(
            checksum_from_text(&format!("{}  DockBridge.dmg", "a".repeat(64))),
            Some("a".repeat(64))
        );
        assert_eq!(checksum_from_text("bad"), None);
    }

    #[test]
    fn release_eligibility_rejects_current_and_skipped_versions() {
        assert!(release_eligibility("1.3.0", "1.2.0", None).is_ok());
        assert_eq!(
            release_eligibility("1.2.0", "1.2.0", None),
            Err("最新バージョンを利用中です")
        );
        assert_eq!(
            release_eligibility("1.3.0", "1.2.0", Some("1.3.0")),
            Err("このバージョンはスキップされています")
        );
        assert!(release_eligibility("1.3.0", "1.2.0", Some("1.4.0")).is_ok());
    }

    #[test]
    fn release_and_download_url_validation() {
        assert!(
            validate_release_url("https://github.com/T3pp31/DockBridge/releases/tag/v1.3.0")
                .is_some()
        );
        assert!(
            validate_release_url("http://github.com/T3pp31/DockBridge/releases/tag/v1.3.0")
                .is_none()
        );
        assert!(validate_release_url(
            "https://github.com.evil.example/T3pp31/DockBridge/releases/tag/v1.3.0"
        )
        .is_none());
        assert!(validate_download_url(
            "https://github.com/T3pp31/DockBridge/releases/download/v1.3.0/a.zip"
        )
        .is_some());
        assert!(validate_download_url("https://objects.githubusercontent.com/asset").is_some());
        assert!(validate_download_url("http://github.com/a.zip").is_none());
        assert!(validate_download_url("https://evil.example/a.zip").is_none());
    }

    #[test]
    fn expected_asset_name_matches_platform_archive() {
        #[cfg(target_os = "macos")]
        assert_eq!(
            expected_asset_name("1.3.0"),
            "DockBridge-1.3.0-egui-macOS.zip"
        );
        #[cfg(target_os = "windows")]
        assert_eq!(expected_asset_name("1.3.0"), "DockBridge-1.3.0-Windows.zip");
        #[cfg(all(unix, not(target_os = "macos")))]
        assert_eq!(
            expected_asset_name("1.3.0"),
            "DockBridge-1.3.0-Linux.tar.gz"
        );
    }
}
