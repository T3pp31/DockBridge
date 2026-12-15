use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use russh::keys::{HashAlg, PublicKey};
use serde::{Deserialize, Serialize};
use ssh_key::known_hosts::{HostPatterns, KnownHosts as OpenSshKnownHosts};

use crate::config::{ensure_known_hosts_parent, AppConfig};
use crate::error::SecurityError;

mod matching;
mod openssh;
mod secure_io;
mod storage;

use matching::{
    entry_has_non_trusting_marker, entry_is_excluded_for_host, entry_key, entry_matches_host,
    fingerprint_check, fingerprint_check_hashed, fingerprints_match, hashed_entry_matches_host,
    merge_excluded_aliases, merge_trusted_alias, normalize_entry_case, revoked_entry_matches_host,
};
pub use openssh::fingerprint_sha256;
use openssh::{
    openssh_host_pattern, openssh_host_patterns, openssh_marker_to_known_host_marker,
    openssh_negated_host_pattern,
};
use secure_io::{read_secure_known_hosts_file, write_file_mode_0600, KnownHostsReadPolicy};
use storage::{
    acquire_store_lock, backup_store_if_present, load_store_contents, repair_store_permissions,
    storage_key,
};

/// Result of importing an OpenSSH `known_hosts` file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ImportSummary {
    /// Number of entries newly merged into the store.
    pub merged: usize,
    /// Number of lines skipped because they could not be parsed.
    pub skipped: usize,
}

impl ImportSummary {
    /// Returns `true` when nothing was imported *and* no lines were skipped
    /// (i.e. the store contents are untouched).
    pub fn is_empty(self) -> bool {
        self.merged == 0 && self.skipped == 0
    }

    /// Returns `true` when at least one entry was merged into the store.
    pub fn has_merged_entries(self) -> bool {
        self.merged > 0
    }
}

/// Result of checking a host key against the known hosts store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyCheckResult {
    /// The host key matches a stored trusted key.
    Trust,
    /// The user or policy rejected the host key.
    Reject,
    /// No stored key exists for this host.
    Unknown,
    /// A stored key exists but does not match the presented key.
    Mismatch {
        expected_fingerprint: String,
        actual_fingerprint: String,
    },
}

/// Health of the known hosts trust store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnownHostsStatus {
    /// The store was loaded or created successfully and is writable.
    Available,
    /// The store could not be read (corrupt JSON, insecure permissions, etc.).
    /// The manager operates with an in-memory snapshot; `reason` explains how
    /// to recover (repair permissions or recreate the file).
    Unavailable { reason: String },
}

/// An alternate host identifier associated with a trusted key entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostAlias {
    pub host: String,
    pub port: u16,
}

/// OpenSSH known_hosts marker stored alongside a host key entry.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum KnownHostMarker {
    /// `@revoked` — matching keys must be rejected.
    Revoked,
    /// `@cert-authority` — imported for compatibility; not used for host trust in v0.2.
    CertAuthority,
}

/// Results of merging one imported plain entry into the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct MergeOutcome {
    /// New entry was inserted into the store.
    added: bool,
    /// An existing entry was modified (aliases, excluded aliases, or public key).
    changed: bool,
}

/// Plain host entry parsed from OpenSSH `known_hosts` during import.
struct ImportedPlainEntry {
    host: String,
    port: u16,
    fingerprint_sha256: String,
    algorithm: String,
    public_key_openssh: Option<String>,
    aliases: Vec<HostAlias>,
    excluded_aliases: Vec<HostAlias>,
    marker: Option<KnownHostMarker>,
    openssh_host_patterns: Option<Vec<String>>,
}

/// A hashed OpenSSH known_hosts entry (`|1|salt|hash`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HashedHostEntry {
    pub salt: Vec<u8>,
    pub hash: [u8; 20],
    pub fingerprint_sha256: String,
    pub algorithm: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_key_openssh: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker: Option<KnownHostMarker>,
}

/// Manages trusted host keys in a DockBridge-specific JSON store.
///
/// When the underlying file cannot be read (e.g. corrupt JSON or drifted
/// permissions), the manager can still be constructed empty via
/// [`KnownHostsManager::load_or_empty`], keeping the app operable while
/// remembering why the store is unavailable so the UI can surface recovery
/// steps.
#[derive(Debug, Clone)]
pub struct KnownHostsManager {
    path: PathBuf,
    entries: HashMap<String, KnownHostEntry>,
    hashed_entries: Vec<HashedHostEntry>,
    unavailable_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KnownHostEntry {
    pub host: String,
    pub port: u16,
    pub fingerprint_sha256: String,
    pub algorithm: String,
    #[serde(default)]
    pub aliases: Vec<HostAlias>,
    #[serde(default)]
    pub excluded_aliases: Vec<HostAlias>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_key_openssh: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker: Option<KnownHostMarker>,
    /// Original OpenSSH host patterns for marker entries. Keeping the line's
    /// positive and negated patterns together preserves OpenSSH line-scoped
    /// revocation semantics when several rows cover overlapping hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openssh_host_patterns: Option<Vec<String>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct KnownHostsFile {
    entries: Vec<KnownHostEntry>,
    #[serde(default)]
    hashed_entries: Vec<HashedHostEntry>,
}

impl KnownHostsManager {
    /// Creates a manager and loads entries from the given path.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, SecurityError> {
        let path = path.into();
        let (entries, hashed_entries) = load_store_contents(&path)?;
        Ok(Self {
            path,
            entries,
            hashed_entries,
            unavailable_reason: None,
        })
    }

    /// Creates a manager, falling back to an empty in-memory store when the
    /// on-disk store cannot be read. The failure reason is retained so callers
    /// can surface recovery steps through [`KnownHostsManager::status`].
    pub fn load_or_empty(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        match Self::load(&path) {
            Ok(manager) => manager,
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "known_hosts store unreadable; continuing with empty in-memory store"
                );
                Self {
                    path,
                    entries: HashMap::new(),
                    hashed_entries: Vec::new(),
                    unavailable_reason: Some(err.to_string()),
                }
            }
        }
    }

    /// Returns the current health of the trust store.
    pub fn status(&self) -> KnownHostsStatus {
        match &self.unavailable_reason {
            Some(reason) => KnownHostsStatus::Unavailable {
                reason: reason.clone(),
            },
            None => KnownHostsStatus::Available,
        }
    }

    /// Returns a snapshot of the stored host key entries.
    pub fn entries(&self) -> Vec<KnownHostEntry> {
        let mut entries: Vec<_> = self.entries.values().cloned().collect();
        entries.sort_by(|left, right| {
            left.host
                .cmp(&right.host)
                .then_with(|| left.port.cmp(&right.port))
        });
        entries
    }

    /// Removes (host, port) from every matching plain entry, including marker
    /// records, and persists the change. Returns `false` when no entry matched.
    ///
    /// When the removed host is the canonical host, the first remaining alias
    /// is promoted to canonical (mirroring the accept-changed-key detach logic).
    pub fn remove(&mut self, host: &str, port: u16) -> Result<bool, SecurityError> {
        let _store_lock = acquire_store_lock(&self.path)?;
        self.reload_for_update()?;

        let matching_keys: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry_matches_host(entry, host, port))
            .map(|(key, _)| key.clone())
            .collect();
        let removed_hashed = self
            .hashed_entries
            .iter()
            .any(|entry| hashed_entry_matches_host(entry, host, port));
        self.hashed_entries
            .retain(|entry| !hashed_entry_matches_host(entry, host, port));
        if matching_keys.is_empty() && !removed_hashed {
            return Ok(false);
        }

        for canonical_key in matching_keys {
            let Some(mut entry) = self.entries.remove(&canonical_key) else {
                continue;
            };
            let host_is_canonical = entry.host.eq_ignore_ascii_case(host) && entry.port == port;
            if let Some(patterns) = &mut entry.openssh_host_patterns {
                let target_pattern = openssh_host_pattern(host, port);
                patterns.retain(|pattern| {
                    pattern.starts_with('!') || !pattern.eq_ignore_ascii_case(&target_pattern)
                });
            }
            let mut remaining: Vec<HostAlias> = entry
                .aliases
                .drain(..)
                .filter(|alias| !(alias.host.eq_ignore_ascii_case(host) && alias.port == port))
                .collect();

            if host_is_canonical {
                // Promote the first remaining alias to canonical so the other hosts
                // keep their trust. When no aliases remain the old entry is dropped.
                if let Some(index) = remaining
                    .iter()
                    .position(|alias| !entry_is_excluded_for_host(&entry, &alias.host, alias.port))
                {
                    let promoted = remaining.remove(index);
                    entry.host = promoted.host.to_ascii_lowercase();
                    entry.port = promoted.port;
                    entry.aliases = remaining;
                    entry.excluded_aliases.retain(|excluded| {
                        !(excluded.host.eq_ignore_ascii_case(&entry.host)
                            && excluded.port == entry.port)
                    });
                    self.entries.insert(storage_key(&entry), entry);
                }
            } else {
                entry.aliases = remaining;
                let entry = normalize_entry_case(entry);
                self.entries.insert(storage_key(&entry), entry);
            }
        }

        self.persist()?;
        Ok(true)
    }

    /// Resets the store, optionally backing up the current file first.
    ///
    /// When `backup` is `true`, the current file is copied to
    /// `known_hosts.json.bak` before the store is replaced with an empty one.
    /// Missing files are treated as a successful reset with no backup.
    pub fn reset(&mut self, backup: bool) -> Result<(), SecurityError> {
        let _store_lock = acquire_store_lock(&self.path)?;
        if backup {
            backup_store_if_present(&self.path)?;
        }
        self.entries.clear();
        self.hashed_entries.clear();
        self.persist()?;
        self.unavailable_reason = None;
        Ok(())
    }

    /// Repairs owner-only permissions where supported and reloads the store.
    /// A missing store is recreated empty. Malformed contents remain
    /// unavailable and must be recovered with [`KnownHostsManager::reset`].
    pub fn repair_permissions(&mut self) -> Result<(), SecurityError> {
        let _store_lock = acquire_store_lock(&self.path)?;

        match fs::symlink_metadata(&self.path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.entries.clear();
                self.hashed_entries.clear();
                self.persist()?;
            }
            Err(err) => {
                return Err(SecurityError::KnownHostsWriteFailed {
                    path: self.path.display().to_string(),
                    message: err.to_string(),
                });
            }
            Ok(_) => {
                repair_store_permissions(&self.path)?;
                self.reload_for_update()?;
            }
        }

        self.unavailable_reason = None;
        Ok(())
    }

    /// Returns the store path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Checks a host key against the store without modifying it.
    ///
    /// Lookup order:
    /// 1. `@revoked` entries (plain or hashed) matching host and fingerprint
    /// 2. Exact canonical host/port or stored alias (excluding cert-authority markers)
    /// 3. Hashed entries matching host and fingerprint
    /// 4. Hashed entry host mismatch (issue #566)
    /// 5. Unknown
    ///
    /// `_strict_mode` is retained for compatibility with existing callers;
    /// fingerprint-only cross-host trust has been removed and the value is ignored.
    pub fn check_host_key(
        &self,
        host: &str,
        port: u16,
        key: &PublicKey,
        _strict_mode: bool,
    ) -> HostKeyCheckResult {
        let actual = fingerprint_sha256(key);

        if self.is_revoked(host, port, &actual) {
            return HostKeyCheckResult::Reject;
        }

        if let Some(entry) = self.find_trusted_entry(host, port) {
            return fingerprint_check(entry, &actual);
        }

        if self
            .find_matching_hashed_entry(host, port, &actual)
            .is_some()
        {
            return HostKeyCheckResult::Trust;
        }

        // A hashed entry can also match this host with a *different* key:
        // detect that as a Mismatch so accept-new / ask policies never treat
        // a changed key as an unknown host (issue #566).
        if let Some(entry) = self.find_hashed_entry_for_host(host, port) {
            return fingerprint_check_hashed(entry, &actual);
        }

        HostKeyCheckResult::Unknown
    }

    /// Re-reads the latest store while the caller holds the sidecar lock.
    /// Existing unreadable or malformed files fail closed so stale in-memory
    /// contents can never overwrite an external update.
    fn reload_for_update(&mut self) -> Result<(), SecurityError> {
        let (entries, hashed_entries) = load_store_contents(&self.path)?;
        self.entries = entries;
        self.hashed_entries = hashed_entries;
        self.unavailable_reason = None;
        Ok(())
    }

    /// Saves a trusted host key to the store with file mode `0600`.
    ///
    /// When the fingerprint already exists for the same port under another host,
    /// the new host is recorded as an alias instead of creating a duplicate entry.
    /// Failed acceptance leaves the latest successfully reloaded snapshot intact;
    /// new trust is published in memory only after it has been persisted.
    pub fn accept_host_key(
        &mut self,
        host: &str,
        port: u16,
        key: &PublicKey,
    ) -> Result<(), SecurityError> {
        self.accept_host_key_with_persist(host, port, key, Self::persist)
    }

    fn accept_host_key_with_persist(
        &mut self,
        host: &str,
        port: u16,
        key: &PublicKey,
        persist: impl FnOnce(&Self) -> Result<(), SecurityError>,
    ) -> Result<(), SecurityError> {
        let _store_lock = acquire_store_lock(&self.path)?;
        self.reload_for_update()?;

        // Stage against the latest locked snapshot. Neither validation errors
        // nor persistence failures may publish uncommitted trust changes.
        let mut working = self.clone();
        if working.stage_host_key(host, port, key)? {
            persist(&working)?;
            self.entries = working.entries;
        }
        Ok(())
    }

    /// Applies an acceptance in memory, returning whether persistence is needed.
    fn stage_host_key(
        &mut self,
        host: &str,
        port: u16,
        key: &PublicKey,
    ) -> Result<bool, SecurityError> {
        let fingerprint = fingerprint_sha256(key);
        let public_key_openssh = key.to_openssh().ok();

        // Marker entries are security policy records, not ordinary trusted
        // host rows. Never overwrite an @revoked or @cert-authority entry via
        // the interactive acceptance path: doing so would silently discard
        // the old policy record because the store permits one canonical row
        // per (host, port). Re-accepting the exact same key is an idempotent
        // no-op and leaves the marker intact.
        if let Some(existing) = self.find_entry(host, port) {
            if let Some(marker) = existing.marker {
                let revocation_applies = marker == KnownHostMarker::Revoked
                    && revoked_entry_matches_host(existing, host, port);
                if marker == KnownHostMarker::CertAuthority || revocation_applies {
                    if fingerprints_match(&existing.fingerprint_sha256, &fingerprint) {
                        return Ok(false);
                    }
                    return Err(SecurityError::KnownHostsWriteFailed {
                        path: self.path.display().to_string(),
                        message: format!(
                            "cannot replace a {marker:?} known-hosts entry through host-key acceptance"
                        ),
                    });
                }
            }
        }

        if let Some(existing) = self.find_trusted_entry(host, port) {
            let canonical_key = entry_key(&existing.host, existing.port);

            // The presented key is already trusted for this exact (host, port).
            if fingerprints_match(&existing.fingerprint_sha256, &fingerprint) {
                return Ok(false);
            }

            let host_is_canonical =
                existing.host.eq_ignore_ascii_case(host) && existing.port == port;
            let has_promotable_alias = existing.aliases.iter().any(|alias| {
                let is_detached = alias.host.eq_ignore_ascii_case(host) && alias.port == port;
                let is_excluded = entry_is_excluded_for_host(existing, &alias.host, alias.port);
                !(is_detached || is_excluded)
            });
            let has_remaining_exclusion = existing
                .excluded_aliases
                .iter()
                .any(|alias| !(alias.host.eq_ignore_ascii_case(host) && alias.port == port));

            // With no positive alias to promote, retaining exclusions for the
            // old key would require two canonical rows for the same host, which
            // the current on-disk schema cannot represent. Fail closed instead
            // of silently dropping a negative trust rule.
            if host_is_canonical && !has_promotable_alias && has_remaining_exclusion {
                return Err(SecurityError::KnownHostsWriteFailed {
                    path: self.path.display().to_string(),
                    message: "cannot replace this host key without losing excluded host patterns"
                        .to_string(),
                });
            }

            // The user accepted a CHANGED key for (host, port). Only that
            // (host, port) may trust the new key; the other hosts attached to
            // this entry (aliases) keep the old key. Detach (host, port) into a
            // dedicated entry with the new key instead of rewriting the shared
            // fingerprint for every alias.
            let mut old_entry = self.entries.remove(&canonical_key).ok_or_else(|| {
                SecurityError::KnownHostsWriteFailed {
                    path: self.path.display().to_string(),
                    message: "internal known hosts index inconsistency".to_string(),
                }
            })?;

            let mut remaining_aliases: Vec<HostAlias> = old_entry
                .aliases
                .drain(..)
                .filter(|alias| !(alias.host.eq_ignore_ascii_case(host) && alias.port == port))
                .collect();

            // The detached (host, port) is now explicitly trusted with the new
            // key, so drop any exclusion that previously carved it out of this
            // entry. Every other exclusion keeps applying to the hosts that
            // still trust the old key.
            let remaining_excluded: Vec<HostAlias> = old_entry
                .excluded_aliases
                .drain(..)
                .filter(|alias| !(alias.host.eq_ignore_ascii_case(host) && alias.port == port))
                .collect();

            if host_is_canonical {
                // Promote the first remaining alias to canonical so the old key
                // stays trusted for the other hosts of this entry. When no
                // aliases remain the old entry covered only (host, port) and is
                // dropped entirely.
                if !remaining_aliases.is_empty() {
                    let Some(promoted_index) = remaining_aliases.iter().position(|alias| {
                        !entry_is_excluded_for_host(&old_entry, &alias.host, alias.port)
                    }) else {
                        return Err(SecurityError::KnownHostsWriteFailed {
                            path: self.path.display().to_string(),
                            message:
                                "cannot replace this host key without losing excluded host patterns"
                                    .to_string(),
                        });
                    };
                    let promoted = remaining_aliases.remove(promoted_index);
                    old_entry.host = promoted.host;
                    old_entry.port = promoted.port;
                    old_entry.aliases = remaining_aliases;
                    old_entry.excluded_aliases = remaining_excluded;
                    old_entry.excluded_aliases.retain(|excluded| {
                        !(excluded.host.eq_ignore_ascii_case(&old_entry.host)
                            && excluded.port == old_entry.port)
                    });
                    self.entries
                        .insert(entry_key(&old_entry.host, old_entry.port), old_entry);
                }
            } else {
                // The detached host is an alias of the old entry, so the old
                // entry keeps its original canonical host/port unchanged; the
                // re-insertion key and the stored host/port therefore stay
                // consistent (host_is_canonical was false above).
                old_entry.aliases = remaining_aliases;
                old_entry.excluded_aliases = remaining_excluded;
                self.entries.insert(canonical_key, old_entry);
            }

            let normalized_host = host.to_ascii_lowercase();
            let entry = KnownHostEntry {
                host: normalized_host.clone(),
                port,
                fingerprint_sha256: fingerprint,
                algorithm: format!("{:?}", key.algorithm()),
                aliases: Vec::new(),
                excluded_aliases: Vec::new(),
                // The new key is a different key than the old entry's; keeping
                // the old entry's OpenSSH representation here would pair the
                // wrong key bytes with the new fingerprint, so when the new key
                // cannot be serialized we store None (such entries are omitted
                // from OpenSSH export but still trusted in the JSON store).
                public_key_openssh,
                marker: None,
                openssh_host_patterns: None,
            };
            self.entries
                .insert(entry_key(&normalized_host, port), entry);

            return Ok(true);
        }

        if let Some(canonical_key) = self.find_canonical_key_by_fingerprint(port, &fingerprint) {
            let entry = self.entries.get_mut(&canonical_key).ok_or_else(|| {
                SecurityError::KnownHostsWriteFailed {
                    path: self.path.display().to_string(),
                    message: "internal known hosts index inconsistency".to_string(),
                }
            })?;

            if !entry_matches_host(entry, host, port) {
                entry.aliases.push(HostAlias {
                    host: host.to_ascii_lowercase(),
                    port,
                });
            }

            if entry.public_key_openssh.is_none() {
                entry.public_key_openssh = public_key_openssh;
            }

            return Ok(true);
        }

        let entry = KnownHostEntry {
            host: host.to_ascii_lowercase(),
            port,
            fingerprint_sha256: fingerprint,
            algorithm: format!("{:?}", key.algorithm()),
            aliases: Vec::new(),
            excluded_aliases: Vec::new(),
            public_key_openssh,
            marker: None,
            openssh_host_patterns: None,
        };

        self.entries.insert(entry_key(host, port), entry);
        Ok(true)
    }

    /// Merges the configured OpenSSH `known_hosts` file into this store before connecting.
    ///
    /// When merging is disabled, returns an empty summary without reading the file.
    /// When the file does not exist, returns an empty summary without error.
    /// Read failures are logged and return `0` so connection is not blocked unless
    /// [`AppConfig::fail_connect_on_openssh_merge_error`] is enabled.
    pub fn merge_openssh_on_connect(
        &mut self,
        config: &AppConfig,
    ) -> Result<ImportSummary, SecurityError> {
        if !config.merge_openssh_known_hosts_on_connect {
            return Ok(ImportSummary::default());
        }

        let path = &config.openssh_known_hosts_path;
        if !path.exists() {
            return Ok(ImportSummary::default());
        }

        match self.import_openssh(path) {
            Ok(summary) => Ok(summary),
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "failed to merge OpenSSH known_hosts on connect"
                );
                if config.fail_connect_on_openssh_merge_error {
                    Err(err)
                } else {
                    Ok(ImportSummary::default())
                }
            }
        }
    }

    /// Merges trusted keys from an OpenSSH `known_hosts` file into this store.
    ///
    /// Imports plain and hashed entries, including `@revoked` and `@cert-authority` markers.
    /// Returns an [`ImportSummary`] with the number of newly merged entries and the number of
    /// lines skipped because they could not be parsed.
    ///
    /// Line-level parse errors are tolerated: the offending line is logged and skipped while
    /// the remaining lines are still imported. Errors returned are file-level failures only
    /// (unreadable file, insecure permissions, or persistence failure).
    pub fn import_openssh(&mut self, path: &Path) -> Result<ImportSummary, SecurityError> {
        let contents = read_secure_known_hosts_file(path, KnownHostsReadPolicy::OpenSshImport)?;
        let _store_lock = acquire_store_lock(&self.path)?;
        self.reload_for_update()?;

        let mut merged = 0;
        let mut changed = false;
        let mut skipped = 0;
        for line_result in OpenSshKnownHosts::new(&contents) {
            let entry = match line_result {
                Ok(entry) => entry,
                Err(err) => {
                    // Log only the file path and error kind, never the raw line
                    // contents (a known_hosts line embeds the public key).
                    tracing::warn!(
                        path = %path.display(),
                        error = %err,
                        "skipping unparseable known_hosts line"
                    );
                    skipped += 1;
                    continue;
                }
            };

            let marker = entry.marker().map(openssh_marker_to_known_host_marker);
            let fingerprint = entry.public_key().fingerprint(HashAlg::Sha256).to_string();
            let public_key_openssh = entry.public_key().to_openssh().ok();
            let algorithm = format!("{:?}", entry.public_key().algorithm());

            match entry.host_patterns() {
                HostPatterns::HashedName { salt, hash } => {
                    if self.merge_imported_hashed_entry(HashedHostEntry {
                        salt: salt.clone(),
                        hash: *hash,
                        fingerprint_sha256: fingerprint,
                        algorithm,
                        public_key_openssh,
                        marker,
                    }) {
                        merged += 1;
                    }
                }
                HostPatterns::Patterns(_) => {
                    let (hosts, excluded_aliases, valid_patterns) = openssh_host_patterns(
                        entry.host_patterns(),
                        matches!(
                            marker,
                            Some(KnownHostMarker::CertAuthority | KnownHostMarker::Revoked)
                        ),
                    );
                    if hosts.is_empty() {
                        continue;
                    }

                    let (primary_host, primary_port) = hosts[0].clone();
                    let aliases: Vec<HostAlias> = hosts[1..]
                        .iter()
                        .map(|(host, port)| HostAlias {
                            host: host.clone(),
                            port: *port,
                        })
                        .collect();

                    let outcome = self.merge_imported_entry(ImportedPlainEntry {
                        host: primary_host,
                        port: primary_port,
                        fingerprint_sha256: fingerprint,
                        algorithm,
                        public_key_openssh,
                        aliases,
                        excluded_aliases,
                        marker,
                        openssh_host_patterns: marker.is_some().then_some(valid_patterns),
                    })?;
                    if outcome.added {
                        merged += 1;
                    }
                    changed |= outcome.changed;
                }
            }
        }

        let summary = ImportSummary { merged, skipped };
        // Persist when anything changed OR lines were skipped. Skipped lines
        // don't currently mutate the store, but persisting ensures a future
        // side effect on the skipped path cannot be missed (e.g. if a parse
        // failure were recorded in the store).
        if summary.has_merged_entries() || changed || summary.skipped > 0 {
            self.persist()?;
        }

        Ok(summary)
    }

    /// Writes host keys to an OpenSSH `known_hosts` file with mode `0600`.
    ///
    /// Hashed entries retain their `@revoked` and `@cert-authority` markers.
    /// Entries without a stored OpenSSH public key representation are omitted.
    pub fn export_openssh(&self, path: &Path) -> Result<(), SecurityError> {
        ensure_known_hosts_parent(path)?;

        let mut lines = Vec::new();
        let mut entries: Vec<&KnownHostEntry> = self.entries.values().collect();
        entries.sort_by(|left, right| {
            left.host
                .cmp(&right.host)
                .then_with(|| left.port.cmp(&right.port))
        });

        for entry in entries {
            let Some(public_key_openssh) = entry.public_key_openssh.as_deref() else {
                continue;
            };
            let marker = match entry.marker {
                Some(KnownHostMarker::Revoked) => "@revoked ",
                Some(KnownHostMarker::CertAuthority) => "@cert-authority ",
                None => "",
            };

            let host_patterns = entry.openssh_host_patterns.clone().unwrap_or_else(|| {
                let mut patterns = vec![openssh_host_pattern(&entry.host, entry.port)];
                for alias in &entry.aliases {
                    patterns.push(openssh_host_pattern(&alias.host, alias.port));
                }
                for excluded in &entry.excluded_aliases {
                    patterns.push(openssh_negated_host_pattern(&excluded.host, excluded.port));
                }
                patterns
            });

            lines.push(format!(
                "{marker}{} {}",
                host_patterns.join(","),
                public_key_openssh
            ));
        }

        let mut hashed_entries = self.hashed_entries.iter().collect::<Vec<_>>();
        hashed_entries.sort_by(|left, right| {
            left.fingerprint_sha256
                .cmp(&right.fingerprint_sha256)
                .then_with(|| left.hash.cmp(&right.hash))
        });
        for entry in hashed_entries {
            let Some(public_key_openssh) = entry.public_key_openssh.as_deref() else {
                continue;
            };
            let marker = match entry.marker {
                Some(KnownHostMarker::Revoked) => "@revoked ",
                Some(KnownHostMarker::CertAuthority) => "@cert-authority ",
                None => "",
            };
            let encode = base64::engine::general_purpose::STANDARD;
            let salt = base64::Engine::encode(&encode, &entry.salt);
            let hash = base64::Engine::encode(&encode, entry.hash);
            lines.push(format!("{marker}|1|{salt}|{hash} {public_key_openssh}"));
        }

        let payload = if lines.is_empty() {
            String::new()
        } else {
            format!("{}\n", lines.join("\n"))
        };

        write_file_mode_0600(path, payload.as_bytes())
    }

    fn find_entry(&self, host: &str, port: u16) -> Option<&KnownHostEntry> {
        // Ordinary trust is the acceptance/update target when policy records
        // coexist. Revocation checks still run first in check_host_key.
        self.entries
            .values()
            .filter(|entry| entry_matches_host(entry, host, port))
            .min_by(|left, right| {
                let priority = |entry: &KnownHostEntry| {
                    (
                        entry_has_non_trusting_marker(entry.marker),
                        entry.marker == Some(KnownHostMarker::CertAuthority),
                    )
                };
                priority(left)
                    .cmp(&priority(right))
                    .then_with(|| left.fingerprint_sha256.cmp(&right.fingerprint_sha256))
            })
    }

    fn find_trusted_entry(&self, host: &str, port: u16) -> Option<&KnownHostEntry> {
        self.entries.values().find(|entry| {
            entry_matches_host(entry, host, port) && !entry_has_non_trusting_marker(entry.marker)
        })
    }

    fn is_revoked(&self, host: &str, port: u16, fingerprint: &str) -> bool {
        if self.entries.values().any(|entry| {
            entry.marker == Some(KnownHostMarker::Revoked)
                && fingerprints_match(&entry.fingerprint_sha256, fingerprint)
                && revoked_entry_matches_host(entry, host, port)
        }) {
            return true;
        }

        self.hashed_entries.iter().any(|entry| {
            entry.marker == Some(KnownHostMarker::Revoked)
                && fingerprints_match(&entry.fingerprint_sha256, fingerprint)
                && hashed_entry_matches_host(entry, host, port)
        })
    }

    fn find_matching_hashed_entry(
        &self,
        host: &str,
        port: u16,
        fingerprint: &str,
    ) -> Option<&HashedHostEntry> {
        self.hashed_entries.iter().find(|entry| {
            fingerprints_match(&entry.fingerprint_sha256, fingerprint)
                && entry.marker != Some(KnownHostMarker::Revoked)
                && entry.marker != Some(KnownHostMarker::CertAuthority)
                && hashed_entry_matches_host(entry, host, port)
        })
    }

    /// Finds a trusted (non-revoked, non-cert-authority) hashed entry that
    /// matches the given host, regardless of whether the presented key matches.
    fn find_hashed_entry_for_host(&self, host: &str, port: u16) -> Option<&HashedHostEntry> {
        self.hashed_entries.iter().find(|entry| {
            entry.marker != Some(KnownHostMarker::Revoked)
                && entry.marker != Some(KnownHostMarker::CertAuthority)
                && hashed_entry_matches_host(entry, host, port)
        })
    }
    fn find_canonical_key_by_fingerprint(&self, port: u16, fingerprint: &str) -> Option<String> {
        self.entries.iter().find_map(|(key, entry)| {
            if entry.port == port
                && fingerprints_match(&entry.fingerprint_sha256, fingerprint)
                && !entry_has_non_trusting_marker(entry.marker)
            {
                Some(key.clone())
            } else {
                None
            }
        })
    }

    fn merge_imported_hashed_entry(&mut self, entry: HashedHostEntry) -> bool {
        if self.hashed_entries.iter().any(|existing| {
            existing.salt == entry.salt
                && existing.hash == entry.hash
                && fingerprints_match(&existing.fingerprint_sha256, &entry.fingerprint_sha256)
                && existing.marker == entry.marker
        }) {
            return false;
        }

        self.hashed_entries.push(entry);
        true
    }

    fn merge_imported_entry(
        &mut self,
        imported: ImportedPlainEntry,
    ) -> Result<MergeOutcome, SecurityError> {
        let ImportedPlainEntry {
            host,
            port,
            fingerprint_sha256,
            algorithm,
            public_key_openssh,
            aliases,
            excluded_aliases,
            marker,
            openssh_host_patterns,
        } = imported;

        if entry_has_non_trusting_marker(marker) {
            let entry = KnownHostEntry {
                host,
                port,
                fingerprint_sha256,
                algorithm,
                aliases,
                excluded_aliases,
                public_key_openssh,
                marker,
                openssh_host_patterns,
            };
            let insert_key = storage_key(&entry);

            if let Some(existing) = self.entries.get_mut(&insert_key) {
                let mut changed = false;
                if existing.public_key_openssh.is_none() && entry.public_key_openssh.is_some() {
                    existing.public_key_openssh = entry.public_key_openssh.clone();
                    changed = true;
                }
                return Ok(MergeOutcome {
                    added: false,
                    changed,
                });
            }

            self.entries.insert(insert_key, entry);
            return Ok(MergeOutcome {
                added: true,
                changed: false,
            });
        }

        if let Some((
            existing_host,
            existing_port,
            existing_fingerprint,
            existing_has_aliases,
            existing_has_exclusions,
        )) = self.find_trusted_entry(&host, port).map(|entry| {
            (
                entry.host.clone(),
                entry.port,
                entry.fingerprint_sha256.clone(),
                !entry.aliases.is_empty(),
                !entry.excluded_aliases.is_empty(),
            )
        }) {
            let canonical_key = entry_key(&existing_host, existing_port);
            if fingerprints_match(&existing_fingerprint, &fingerprint_sha256) {
                let entry = self.entries.get_mut(&canonical_key).ok_or_else(|| {
                    SecurityError::KnownHostsWriteFailed {
                        path: self.path.display().to_string(),
                        message: format!(
                            "internal known hosts index inconsistency: canonical key {canonical_key} missing"
                        ),
                    }
                })?;

                let mut changed = false;
                for alias in aliases {
                    changed |= merge_trusted_alias(entry, &alias.host, alias.port);
                }
                changed |= merge_excluded_aliases(entry, &excluded_aliases);

                // Fingerprints must match here (checked above), so backfilling the
                // OpenSSH representation cannot swap in an untrusted key.
                if entry.public_key_openssh.is_none() {
                    entry.public_key_openssh = public_key_openssh;
                    changed = true;
                }

                return Ok(MergeOutcome {
                    added: false,
                    changed,
                });
            }

            let covers_only_target = existing_host.eq_ignore_ascii_case(&host)
                && existing_port == port
                && !existing_has_aliases
                && !existing_has_exclusions;
            let target_is_excluded = excluded_aliases
                .iter()
                .any(|alias| alias.host.eq_ignore_ascii_case(&host) && alias.port == port);
            if !covers_only_target
                || target_is_excluded
                || !self.is_revoked(&host, port, &existing_fingerprint)
            {
                return Ok(MergeOutcome::default());
            }

            let replacement_aliases = aliases
                .into_iter()
                .filter(|alias| self.find_trusted_entry(&alias.host, alias.port).is_none())
                .collect();

            self.entries.remove(&canonical_key);
            self.entries.insert(
                entry_key(&host, port),
                KnownHostEntry {
                    host,
                    port,
                    fingerprint_sha256,
                    algorithm,
                    aliases: replacement_aliases,
                    excluded_aliases,
                    public_key_openssh,
                    marker: None,
                    openssh_host_patterns: None,
                },
            );
            return Ok(MergeOutcome {
                added: true,
                changed: false,
            });
        }

        if let Some(canonical_key) =
            self.find_canonical_key_by_fingerprint(port, &fingerprint_sha256)
        {
            let entry = self.entries.get_mut(&canonical_key).ok_or_else(|| {
                SecurityError::KnownHostsWriteFailed {
                    path: self.path.display().to_string(),
                    message: format!(
                        "internal known hosts index inconsistency: canonical key {canonical_key} missing"
                    ),
                }
            })?;

            let mut changed = false;
            changed |= merge_trusted_alias(entry, &host, port);

            for alias in aliases {
                changed |= merge_trusted_alias(entry, &alias.host, alias.port);
            }
            changed |= merge_excluded_aliases(entry, &excluded_aliases);

            // The fingerprint of this entry is guaranteed to match the imported
            // key (find_canonical_key_by_fingerprint matched on port +
            // fingerprint), so backfilling the OpenSSH representation cannot
            // replace a trusted key with an untrusted one.
            if entry.public_key_openssh.is_none() {
                entry.public_key_openssh = public_key_openssh;
                changed = true;
            }

            return Ok(MergeOutcome {
                added: false,
                changed,
            });
        }

        self.entries.insert(
            entry_key(&host, port),
            KnownHostEntry {
                host,
                port,
                fingerprint_sha256,
                algorithm,
                aliases,
                excluded_aliases,
                public_key_openssh,
                marker: None,
                openssh_host_patterns: None,
            },
        );

        Ok(MergeOutcome {
            added: true,
            changed: false,
        })
    }

    fn persist(&self) -> Result<(), SecurityError> {
        ensure_known_hosts_parent(&self.path)?;

        let mut entries: Vec<KnownHostEntry> = self.entries.values().cloned().collect();
        entries.sort_by(|left, right| {
            left.host
                .cmp(&right.host)
                .then_with(|| left.port.cmp(&right.port))
        });

        let mut hashed_entries = self.hashed_entries.clone();
        hashed_entries.sort_by(|left, right| {
            left.fingerprint_sha256
                .cmp(&right.fingerprint_sha256)
                .then_with(|| left.hash.cmp(&right.hash))
        });

        let payload = KnownHostsFile {
            entries,
            hashed_entries,
        };
        let json = serde_json::to_string_pretty(&payload).map_err(|err| {
            SecurityError::KnownHostsWriteFailed {
                path: self.path.display().to_string(),
                message: err.to_string(),
            }
        })?;

        write_file_mode_0600(&self.path, format!("{json}\n").as_bytes())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
