use std::path::PathBuf;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine as _;
use rand::TryRng as _;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::store::{app_data_dir, atomic_write_secure, read_secure_file, DataError};

use super::store::{delete_secret, load_secret, save_secret};

const PROFILE_MASTER_KEY_ACCOUNT: &str = "encryption-key.profiles.master-key";
const PROFILE_STORE_VERSION: u32 = 1;
const AES_NONCE_BYTES: usize = 12;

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

#[cfg(test)]
mod tests {
    use super::*;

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
