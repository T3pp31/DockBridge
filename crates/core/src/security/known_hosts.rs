use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use hmac::{Hmac, KeyInit, Mac};
use russh::keys::{HashAlg, PublicKey};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use ssh_key::known_hosts::{
    HostPatterns, KnownHosts as OpenSshKnownHosts, Marker as OpenSshMarker,
};
use subtle::ConstantTimeEq;

use crate::config::{ensure_known_hosts_parent, AppConfig};
use crate::error::SecurityError;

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
    /// 5. Same port and matching fingerprint (hostname/IP alias normalization; skipped in strict mode)
    /// 6. Unknown
    pub fn check_host_key(
        &self,
        host: &str,
        port: u16,
        key: &PublicKey,
        strict_mode: bool,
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

        if !strict_mode
            && self
                .find_trusted_entry_by_fingerprint(host, port, &actual)
                .is_some()
        {
            return HostKeyCheckResult::Trust;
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
                    let (hosts, excluded_aliases) = openssh_host_patterns(
                        entry.host_patterns(),
                        marker == Some(KnownHostMarker::CertAuthority),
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
            if entry.marker.is_some() {
                continue;
            }

            let Some(public_key_openssh) = entry.public_key_openssh.as_deref() else {
                continue;
            };

            let mut host_patterns = vec![openssh_host_pattern(&entry.host, entry.port)];
            for alias in &entry.aliases {
                host_patterns.push(openssh_host_pattern(&alias.host, alias.port));
            }
            for excluded in &entry.excluded_aliases {
                host_patterns.push(openssh_negated_host_pattern(&excluded.host, excluded.port));
            }

            lines.push(format!(
                "{} {}",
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

    fn find_trusted_entry_by_fingerprint(
        &self,
        host: &str,
        port: u16,
        fingerprint: &str,
    ) -> Option<&KnownHostEntry> {
        self.entries.values().find(|entry| {
            entry.port == port
                && fingerprints_match(&entry.fingerprint_sha256, fingerprint)
                && !entry_has_non_trusting_marker(entry.marker)
                && !entry_is_excluded_for_host(entry, host, port)
        })
    }

    fn is_revoked(&self, host: &str, port: u16, fingerprint: &str) -> bool {
        if self.entries.values().any(|entry| {
            entry.marker == Some(KnownHostMarker::Revoked)
                && fingerprints_match(&entry.fingerprint_sha256, fingerprint)
                && entry_matches_host(entry, host, port)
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
        } = imported;

        if entry_has_non_trusting_marker(marker) {
            if let Some(entry) = self.entries.values_mut().find(|entry| {
                entry.marker == marker
                    && entry_matches_host(entry, &host, port)
                    && fingerprints_match(&entry.fingerprint_sha256, &fingerprint_sha256)
            }) {
                // A duplicate marked key may still extend the source file's
                // scope. Merge it just as for a plain import into a marked row.
                let mut changed = false;
                for alias in aliases {
                    changed |= merge_trusted_alias(entry, &alias.host, alias.port);
                }
                changed |= merge_excluded_aliases(entry, &excluded_aliases);
                if entry.public_key_openssh.is_none() && public_key_openssh.is_some() {
                    entry.public_key_openssh = public_key_openssh;
                    changed = true;
                }
                return Ok(MergeOutcome {
                    added: false,
                    changed,
                });
            }

            let insert_key = marked_entry_key(&host, port, marker, &fingerprint_sha256);

            self.entries.insert(
                insert_key,
                KnownHostEntry {
                    host,
                    port,
                    fingerprint_sha256,
                    algorithm,
                    aliases,
                    excluded_aliases,
                    public_key_openssh,
                    marker,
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

        if let Some(existing) = self.find_trusted_entry(&host, port).or_else(|| {
            self.entries.values().find(|entry| {
                entry.marker == Some(KnownHostMarker::Revoked)
                    && entry_matches_host(entry, &host, port)
                    && fingerprints_match(&entry.fingerprint_sha256, &fingerprint_sha256)
            })
        }) {
            let canonical_key = storage_key(existing);
            let entry = self.entries.get_mut(&canonical_key).ok_or_else(|| {
                SecurityError::KnownHostsWriteFailed {
                    path: self.path.display().to_string(),
                    message: format!(
                        "internal known hosts index inconsistency: canonical key {canonical_key} missing"
                    ),
                }
            })?;

            if !fingerprints_match(&entry.fingerprint_sha256, &fingerprint_sha256) {
                return Ok(MergeOutcome::default());
            }

            // Only revoked entries can be marked merge targets here: preserve
            // revocation and merge its scope. CA records must remain separate
            // so importing ordinary host trust never changes the CA's scope.
            if entry_has_non_trusting_marker(entry.marker) {
                let mut changed = false;
                for alias in aliases {
                    changed |= merge_trusted_alias(entry, &alias.host, alias.port);
                }
                changed |= merge_excluded_aliases(entry, &excluded_aliases);
                if entry.public_key_openssh.is_none() {
                    entry.public_key_openssh = public_key_openssh;
                    changed = true;
                }
                return Ok(MergeOutcome {
                    added: false,
                    changed,
                });
            }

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

fn marked_entry_key(
    host: &str,
    port: u16,
    marker: Option<KnownHostMarker>,
    fingerprint: &str,
) -> String {
    let canonical = entry_key(host, port);
    match marker {
        Some(KnownHostMarker::Revoked) => format!("{canonical}#revoked:{fingerprint}"),
        Some(KnownHostMarker::CertAuthority) => format!("{canonical}#ca:{fingerprint}"),
        None => canonical,
    }
}

fn storage_key(entry: &KnownHostEntry) -> String {
    marked_entry_key(
        &entry.host,
        entry.port,
        entry.marker,
        &entry.fingerprint_sha256,
    )
}

fn load_store_contents(
    path: &Path,
) -> Result<(HashMap<String, KnownHostEntry>, Vec<HashedHostEntry>), SecurityError> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok((HashMap::new(), Vec::new()));
        }
        Err(err) => {
            return Err(SecurityError::KnownHostsReadFailed {
                path: path.display().to_string(),
                message: err.to_string(),
            });
        }
        Ok(_) => {}
    }

    let contents = read_secure_known_hosts_file(path, KnownHostsReadPolicy::DockBridgeStore)?;
    let file: KnownHostsFile =
        serde_json::from_str(&contents).map_err(|err| SecurityError::KnownHostsReadFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        })?;
    let entries = file
        .entries
        .into_iter()
        .map(normalize_entry_case)
        .map(|entry| (storage_key(&entry), entry))
        .collect();
    Ok((entries, file.hashed_entries))
}

fn store_lock_path(path: &Path) -> PathBuf {
    let mut lock_path = path.as_os_str().to_os_string();
    lock_path.push(".lock");
    PathBuf::from(lock_path)
}

/// Acquires an exclusive advisory lock on a stable sidecar file. The JSON
/// store itself is atomically replaced on save, so locking that inode would not
/// coordinate later writers.
fn acquire_store_lock(path: &Path) -> Result<File, SecurityError> {
    ensure_known_hosts_parent(path)?;
    let lock_path = store_lock_path(path);
    let path_string = lock_path.display().to_string();
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }

    let file = options
        .open(&lock_path)
        .map_err(|err| SecurityError::KnownHostsWriteFailed {
            path: path_string.clone(),
            message: format!("failed to open known hosts lock file: {err}"),
        })?;

    let metadata = file
        .metadata()
        .map_err(|err| SecurityError::KnownHostsWriteFailed {
            path: path_string.clone(),
            message: format!("failed to inspect known hosts lock file: {err}"),
        })?;
    if !metadata.is_file() {
        return Err(SecurityError::KnownHostsWriteFailed {
            path: path_string,
            message: "known hosts lock path is not a regular file".to_string(),
        });
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let effective_uid = unsafe { libc::geteuid() };
        if metadata.uid() != effective_uid {
            return Err(SecurityError::KnownHostsWriteFailed {
                path: path_string.clone(),
                message: format!(
                    "lock owner uid {} does not match effective uid {effective_uid}",
                    metadata.uid()
                ),
            });
        }
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| SecurityError::KnownHostsWriteFailed {
                path: path_string.clone(),
                message: format!("failed to secure known hosts lock file: {err}"),
            })?;
    }

    file.lock()
        .map_err(|err| SecurityError::KnownHostsWriteFailed {
            path: path_string,
            message: format!("failed to lock known hosts store: {err}"),
        })?;
    Ok(file)
}

fn backup_store_if_present(path: &Path) -> Result<Option<PathBuf>, SecurityError> {
    let metadata = match fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(SecurityError::KnownHostsReadFailed {
                path: path.display().to_string(),
                message: err.to_string(),
            });
        }
        Ok(metadata) => metadata,
    };
    if !metadata.is_file() {
        return Err(SecurityError::KnownHostsReadFailed {
            path: path.display().to_string(),
            message: "known hosts store is not a regular file".to_string(),
        });
    }
    if metadata.len() > MAX_KNOWN_HOSTS_FILE_BYTES {
        return Err(SecurityError::KnownHostsReadFailed {
            path: path.display().to_string(),
            message: "known hosts file is too large to back up".to_string(),
        });
    }

    let mut source_options = OpenOptions::new();
    source_options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        source_options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut source =
        source_options
            .open(path)
            .map_err(|err| SecurityError::KnownHostsReadFailed {
                path: path.display().to_string(),
                message: err.to_string(),
            })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        let source_metadata =
            source
                .metadata()
                .map_err(|err| SecurityError::KnownHostsReadFailed {
                    path: path.display().to_string(),
                    message: err.to_string(),
                })?;
        let effective_uid = unsafe { libc::geteuid() };
        if source_metadata.uid() != effective_uid {
            return Err(SecurityError::KnownHostsReadFailed {
                path: path.display().to_string(),
                message: format!(
                    "owner uid {} does not match effective uid {effective_uid}",
                    source_metadata.uid()
                ),
            });
        }
    }

    let mut suffix = 0_u64;
    let (backup_path, mut backup_file) = loop {
        let candidate = backup_path_for(path, suffix);
        match open_exclusive_local_file_sync(&candidate) {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                suffix =
                    suffix
                        .checked_add(1)
                        .ok_or_else(|| SecurityError::KnownHostsWriteFailed {
                            path: path.display().to_string(),
                            message: "exhausted known hosts backup suffixes".to_string(),
                        })?;
            }
            Err(err) => {
                return Err(SecurityError::KnownHostsWriteFailed {
                    path: candidate.display().to_string(),
                    message: err.to_string(),
                });
            }
        }
    };

    if let Err(err) =
        std::io::copy(&mut source, &mut backup_file).and_then(|_| backup_file.sync_all())
    {
        let _ = fs::remove_file(&backup_path);
        return Err(SecurityError::KnownHostsWriteFailed {
            path: backup_path.display().to_string(),
            message: err.to_string(),
        });
    }

    Ok(Some(backup_path))
}

#[cfg(unix)]
fn repair_store_permissions(path: &Path) -> Result<(), SecurityError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    let path_string = path.display().to_string();
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| SecurityError::KnownHostsWriteFailed {
            path: path_string.clone(),
            message: format!("failed to open known hosts store for permission repair: {err}"),
        })?;
    let metadata = file
        .metadata()
        .map_err(|err| SecurityError::KnownHostsWriteFailed {
            path: path_string.clone(),
            message: err.to_string(),
        })?;
    if !metadata.is_file() {
        return Err(SecurityError::KnownHostsWriteFailed {
            path: path_string,
            message: "known hosts store is not a regular file".to_string(),
        });
    }
    let effective_uid = unsafe { libc::geteuid() };
    if metadata.uid() != effective_uid {
        return Err(SecurityError::KnownHostsWriteFailed {
            path: path_string.clone(),
            message: format!(
                "owner uid {} does not match effective uid {effective_uid}",
                metadata.uid()
            ),
        });
    }
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|err| SecurityError::KnownHostsWriteFailed {
            path: path_string,
            message: format!("failed to repair known hosts permissions: {err}"),
        })
}

#[cfg(not(unix))]
fn repair_store_permissions(path: &Path) -> Result<(), SecurityError> {
    let metadata =
        fs::symlink_metadata(path).map_err(|err| SecurityError::KnownHostsWriteFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        })?;
    if metadata.is_file() {
        Ok(())
    } else {
        Err(SecurityError::KnownHostsWriteFailed {
            path: path.display().to_string(),
            message: "known hosts store is not a regular file".to_string(),
        })
    }
}

fn fingerprint_check(entry: &KnownHostEntry, actual: &str) -> HostKeyCheckResult {
    if fingerprints_match(&entry.fingerprint_sha256, actual) {
        HostKeyCheckResult::Trust
    } else {
        HostKeyCheckResult::Mismatch {
            expected_fingerprint: entry.fingerprint_sha256.clone(),
            actual_fingerprint: actual.to_string(),
        }
    }
}

fn fingerprint_check_hashed(entry: &HashedHostEntry, actual: &str) -> HostKeyCheckResult {
    if fingerprints_match(&entry.fingerprint_sha256, actual) {
        HostKeyCheckResult::Trust
    } else {
        HostKeyCheckResult::Mismatch {
            expected_fingerprint: entry.fingerprint_sha256.clone(),
            actual_fingerprint: actual.to_string(),
        }
    }
}

fn entry_matches_host(entry: &KnownHostEntry, host: &str, port: u16) -> bool {
    if entry_is_excluded_for_host(entry, host, port) {
        return false;
    }

    entry.host.eq_ignore_ascii_case(host) && entry.port == port
        || entry
            .aliases
            .iter()
            .any(|alias| alias.host.eq_ignore_ascii_case(host) && alias.port == port)
}

fn entry_is_excluded_for_host(entry: &KnownHostEntry, host: &str, port: u16) -> bool {
    entry
        .excluded_aliases
        .iter()
        .any(|alias| alias.host.eq_ignore_ascii_case(host) && alias.port == port)
}

/// Appends `alias` to `entry.aliases` unless the host is already covered
/// (as canonical host, an existing alias, or an exclusion). Returns `true`
/// when the alias list changed.
///
/// A host in `excluded_aliases` must never also become a trusted alias:
/// `entry_matches_host` treats exclusions as taking precedence, so a host in
/// both lists would be silently untrusted while still looking like an alias.
fn merge_trusted_alias(entry: &mut KnownHostEntry, host: &str, port: u16) -> bool {
    if entry_matches_host(entry, host, port) || entry_is_excluded_for_host(entry, host, port) {
        return false;
    }
    entry.aliases.push(HostAlias {
        host: host.to_string(),
        port,
    });
    true
}

fn merge_excluded_aliases(entry: &mut KnownHostEntry, excluded: &[HostAlias]) -> bool {
    let mut changed = false;
    for alias in excluded {
        if entry_matches_host(entry, &alias.host, alias.port)
            || entry_is_excluded_for_host(entry, &alias.host, alias.port)
        {
            // A host that is already trusted (or excluded) must not be added
            // to exclusions as well: precedence would silently untrust it.
            continue;
        }
        if !entry
            .excluded_aliases
            .iter()
            .any(|existing| existing.host == alias.host && existing.port == alias.port)
        {
            entry.excluded_aliases.push(alias.clone());
            changed = true;
        }
    }
    changed
}

fn entry_key(host: &str, port: u16) -> String {
    format!("{}:{port}", host.to_ascii_lowercase())
}

/// Returns the sibling backup path for a known hosts store file
/// (`<file>.bak`, then `<file>.bak.1`, ...), used by `reset(backup: true)`.
fn backup_path_for(path: &Path, suffix: u64) -> PathBuf {
    let mut os = path.as_os_str().to_owned();
    os.push(".bak");
    if suffix > 0 {
        os.push(format!(".{suffix}"));
    }
    PathBuf::from(os)
}

/// Lowercases a stored entry's host identifiers so lookups are case-insensitive,
/// matching OpenSSH behaviour. Used when loading existing stores to migrate
/// entries written by older versions.
fn normalize_entry_case(mut entry: KnownHostEntry) -> KnownHostEntry {
    entry.host = entry.host.to_ascii_lowercase();
    for alias in &mut entry.aliases {
        alias.host = alias.host.to_ascii_lowercase();
    }
    for alias in &mut entry.excluded_aliases {
        alias.host = alias.host.to_ascii_lowercase();
    }
    entry
}

/// Returns `true` when the entry's marker means the key must NOT be trusted
/// for ordinary host verification: `@revoked` (always reject) or
/// `@cert-authority` (CA keys are out of scope for direct host trust). Such
/// entries must not be used for fingerprint alias matching or as merge targets.
fn entry_has_non_trusting_marker(marker: Option<KnownHostMarker>) -> bool {
    matches!(
        marker,
        Some(KnownHostMarker::Revoked) | Some(KnownHostMarker::CertAuthority)
    )
}

fn openssh_marker_to_known_host_marker(marker: &OpenSshMarker) -> KnownHostMarker {
    match marker {
        OpenSshMarker::Revoked => KnownHostMarker::Revoked,
        OpenSshMarker::CertAuthority => KnownHostMarker::CertAuthority,
    }
}

fn openssh_hostname_hash(salt: &[u8], host: &str, port: u16) -> [u8; 20] {
    // OpenSSH |1| entries use HMAC-SHA1 with the salt as the HMAC key.
    let mut hasher = Hmac::<Sha1>::new_from_slice(salt).expect("HMAC accepts keys of any length");
    hasher.update(openssh_host_pattern(host, port).as_bytes());
    hasher.finalize().into_bytes().into()
}

/// Constant-time comparison of two fingerprint strings to mitigate timing
/// attacks on fingerprint comparisons (CWE-208). Uses `subtle::ConstantTimeEq`
/// which is resistant to compiler optimizations that could short-circuit
/// the comparison.
fn fingerprints_match(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

fn hashed_entry_matches_host(entry: &HashedHostEntry, host: &str, port: u16) -> bool {
    let computed = openssh_hostname_hash(&entry.salt, host, port);
    computed.as_slice().ct_eq(&entry.hash).into()
}

fn openssh_host_pattern(host: &str, port: u16) -> String {
    if port == 22 {
        host.to_string()
    } else {
        format!("[{host}]:{port}")
    }
}

fn openssh_host_patterns(
    patterns: &HostPatterns,
    allow_wildcards: bool,
) -> (Vec<(String, u16)>, Vec<HostAlias>) {
    match patterns {
        HostPatterns::HashedName { .. } => (Vec::new(), Vec::new()),
        HostPatterns::Patterns(items) => {
            let mut positive = Vec::new();
            let mut excluded = Vec::new();
            for pattern in items {
                let Some(parsed) = parse_openssh_host_pattern(pattern) else {
                    continue;
                };
                if !allow_wildcards && (parsed.host.contains('*') || parsed.host.contains('?')) {
                    tracing::warn!(
                        pattern = %pattern,
                        "unsupported wildcard pattern in known_hosts line skipped"
                    );
                    continue;
                }
                if parsed.negated {
                    excluded.push(HostAlias {
                        host: parsed.host,
                        port: parsed.port,
                    });
                } else {
                    positive.push((parsed.host, parsed.port));
                }
            }
            (positive, excluded)
        }
    }
}

struct ParsedOpenSshHostPattern {
    host: String,
    port: u16,
    negated: bool,
}

fn parse_openssh_host_pattern(pattern: &str) -> Option<ParsedOpenSshHostPattern> {
    let negated = pattern.starts_with('!');
    let pattern = pattern.strip_prefix('!').unwrap_or(pattern);
    if pattern.starts_with("|1|") {
        return None;
    }

    let (host, port) = if let Some(rest) = pattern.strip_prefix('[') {
        if let Some((host, port_str)) = rest.split_once("]:") {
            let port = port_str.parse().ok()?;
            (host.to_string(), port)
        } else {
            return None;
        }
    } else {
        (pattern.to_string(), 22)
    };

    Some(ParsedOpenSshHostPattern {
        host,
        port,
        negated,
    })
}

fn openssh_negated_host_pattern(host: &str, port: u16) -> String {
    format!("!{}", openssh_host_pattern(host, port))
}

/// Computes an OpenSSH-style SHA256 fingerprint (`SHA256:base64...`).
pub fn fingerprint_sha256(key: &PublicKey) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

const KNOWN_HOSTS_PARTIAL_SUFFIX_BYTES: usize = 16;
const MAX_KNOWN_HOSTS_PARTIAL_CREATE_ATTEMPTS: usize = 5;

/// Maximum byte size accepted when reading a known hosts file (16 MiB).
/// Guards the store/import readers against accidentally pointing at a huge
/// file; owner-only permission checks already limit exposure.
const MAX_KNOWN_HOSTS_FILE_BYTES: u64 = 16 * 1024 * 1024;

fn random_known_hosts_partial_suffix(path: &Path) -> Result<String, SecurityError> {
    use rand::TryRng;

    let mut bytes = [0_u8; KNOWN_HOSTS_PARTIAL_SUFFIX_BYTES];
    rand::rng()
        .try_fill_bytes(&mut bytes)
        .map_err(|err| SecurityError::KnownHostsWriteFailed {
            path: path.display().to_string(),
            message: format!("failed to generate random partial suffix: {err}"),
        })?;
    Ok(bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>())
}

fn known_hosts_partial_file_name(suffix: &str) -> String {
    format!(".dockbridge-{suffix}.partial")
}

/// Permission policy applied when reading a known hosts file on Unix.
enum KnownHostsReadPolicy {
    /// DockBridge `known_hosts.json`: owner-only `0600` or `0400`.
    DockBridgeStore,
    /// External OpenSSH `known_hosts`: owner match, no group/other write (`0644` OK).
    OpenSshImport,
}

fn read_secure_known_hosts_file(
    path: &Path,
    policy: KnownHostsReadPolicy,
) -> Result<String, SecurityError> {
    #[cfg(unix)]
    {
        read_secure_known_hosts_file_unix(path, policy)
    }
    #[cfg(not(unix))]
    {
        let _ = policy;
        let metadata = fs::metadata(path).map_err(|err| SecurityError::KnownHostsReadFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        })?;
        if metadata.len() > MAX_KNOWN_HOSTS_FILE_BYTES {
            return Err(SecurityError::KnownHostsReadFailed {
                path: path.display().to_string(),
                message: "known hosts file is too large".to_string(),
            });
        }
        fs::read_to_string(path).map_err(|err| SecurityError::KnownHostsReadFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        })
    }
}

#[cfg(unix)]
fn read_secure_known_hosts_file_unix(
    path: &Path,
    policy: KnownHostsReadPolicy,
) -> Result<String, SecurityError> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    let path_str = path.display().to_string();
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| SecurityError::KnownHostsReadFailed {
            path: path_str.clone(),
            message: err.to_string(),
        })?;

    validate_known_hosts_fd_metadata(&file, &path_str, policy)?;

    let size = file
        .metadata()
        .map_err(|err| SecurityError::KnownHostsReadFailed {
            path: path_str.clone(),
            message: err.to_string(),
        })?
        .len();
    if size > MAX_KNOWN_HOSTS_FILE_BYTES {
        return Err(SecurityError::KnownHostsReadFailed {
            path: path_str,
            message: format!(
                "known hosts file is too large ({size} bytes, limit {MAX_KNOWN_HOSTS_FILE_BYTES})"
            ),
        });
    }

    let mut contents = String::new();
    file.read_to_string(&mut contents)
        .map_err(|err| SecurityError::KnownHostsReadFailed {
            path: path_str,
            message: err.to_string(),
        })?;

    Ok(contents)
}

#[cfg(unix)]
fn validate_known_hosts_fd_metadata(
    file: &std::fs::File,
    path_str: &str,
    policy: KnownHostsReadPolicy,
) -> Result<(), SecurityError> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let metadata = file
        .metadata()
        .map_err(|err| SecurityError::KnownHostsReadFailed {
            path: path_str.to_string(),
            message: err.to_string(),
        })?;

    let file_uid = metadata.uid();
    let effective_uid = unsafe { libc::geteuid() };
    if file_uid != effective_uid {
        return Err(SecurityError::KnownHostsReadFailed {
            path: path_str.to_string(),
            message: format!("owner uid {file_uid} does not match effective uid {effective_uid}"),
        });
    }

    let mode = metadata.permissions().mode() & 0o777;
    match policy {
        KnownHostsReadPolicy::DockBridgeStore => {
            if mode != 0o600 && mode != 0o400 {
                return Err(SecurityError::KnownHostsReadFailed {
                    path: path_str.to_string(),
                    message: format!("insecure permissions {mode:04o} (expected 0600 or 0400)"),
                });
            }
        }
        KnownHostsReadPolicy::OpenSshImport => {
            if mode & 0o022 != 0 {
                return Err(SecurityError::KnownHostsReadFailed {
                    path: path_str.to_string(),
                    message: format!(
                        "insecure permissions {mode:04o} (group/other write not permitted)"
                    ),
                });
            }
        }
    }

    Ok(())
}

#[cfg(unix)]
fn open_exclusive_local_file_sync(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    let mut options = OpenOptions::new();
    options.create_new(true).write(true).mode(0o600);
    options.custom_flags(libc::O_NOFOLLOW);
    options.open(path)
}

#[cfg(not(unix))]
fn open_exclusive_local_file_sync(path: &Path) -> std::io::Result<std::fs::File> {
    OpenOptions::new().create_new(true).write(true).open(path)
}

#[cfg(unix)]
fn write_file_mode_0600(path: &Path, data: &[u8]) -> Result<(), SecurityError> {
    use std::os::unix::fs::PermissionsExt;

    let parent = path
        .parent()
        .ok_or_else(|| SecurityError::KnownHostsWriteFailed {
            path: path.display().to_string(),
            message: "known hosts path has no parent directory".to_string(),
        })?;

    let mut temp_path = None;
    let mut file = None;

    for _ in 0..MAX_KNOWN_HOSTS_PARTIAL_CREATE_ATTEMPTS {
        let candidate = parent.join(known_hosts_partial_file_name(
            &random_known_hosts_partial_suffix(path)?,
        ));
        match open_exclusive_local_file_sync(&candidate) {
            Ok(opened) => {
                temp_path = Some(candidate);
                file = Some(opened);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(SecurityError::KnownHostsWriteFailed {
                    path: path.display().to_string(),
                    message: err.to_string(),
                });
            }
        }
    }

    let temp_path = temp_path.ok_or_else(|| SecurityError::KnownHostsWriteFailed {
        path: path.display().to_string(),
        message: format!(
            "failed to create exclusive partial file after {MAX_KNOWN_HOSTS_PARTIAL_CREATE_ATTEMPTS} attempts"
        ),
    })?;
    let mut file = file.ok_or_else(|| SecurityError::KnownHostsWriteFailed {
        path: path.display().to_string(),
        message: "partial file handle missing after exclusive create".to_string(),
    })?;

    if let Err(err) = file.write_all(data) {
        let _ = fs::remove_file(&temp_path);
        return Err(SecurityError::KnownHostsWriteFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        });
    }

    // Complete all fallible file updates before the atomic replacement. A
    // caller must not see Err after the new trust store has been committed.
    if let Err(err) = file.set_permissions(fs::Permissions::from_mode(0o600)) {
        let _ = fs::remove_file(&temp_path);
        return Err(SecurityError::KnownHostsWriteFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        });
    }

    if let Err(err) = file.sync_all() {
        let _ = fs::remove_file(&temp_path);
        return Err(SecurityError::KnownHostsWriteFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        });
    }

    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(SecurityError::KnownHostsWriteFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        });
    }

    if let Some(parent) = path.parent() {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }

    Ok(())
}

#[cfg(not(unix))]
fn write_file_mode_0600(path: &Path, data: &[u8]) -> Result<(), SecurityError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    ensure_known_hosts_parent(path)?;
    let mut temp_path = None;
    for attempt in 0..MAX_KNOWN_HOSTS_PARTIAL_CREATE_ATTEMPTS {
        let candidate = parent.join(format!(
            "{}.{}.{}.tmp",
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "known_hosts".to_string()),
            std::process::id(),
            attempt
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                temp_path = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(SecurityError::KnownHostsWriteFailed {
                    path: path.display().to_string(),
                    message: err.to_string(),
                })
            }
        }
    }
    let (temp_path, mut file) = temp_path.ok_or_else(|| SecurityError::KnownHostsWriteFailed {
        path: path.display().to_string(),
        message: format!(
            "failed to create exclusive partial file after {MAX_KNOWN_HOSTS_PARTIAL_CREATE_ATTEMPTS} attempts"
        ),
    })?;

    if let Err(err) = file.write_all(data).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&temp_path);
        return Err(SecurityError::KnownHostsWriteFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        });
    }

    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(SecurityError::KnownHostsWriteFailed {
            path: path.display().to_string(),
            message: err.to_string(),
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rng;
    use russh::keys::PrivateKey;
    use ssh_key::Algorithm;
    use tempfile::tempdir;

    fn test_public_key() -> PublicKey {
        PrivateKey::random(&mut rng(), Algorithm::Ed25519)
            .unwrap()
            .public_key()
            .clone()
    }

    fn test_other_public_key() -> PublicKey {
        PrivateKey::random(&mut rng(), Algorithm::Ed25519)
            .unwrap()
            .public_key()
            .clone()
    }

    fn write_test_file_mode_0600(path: &Path, contents: impl AsRef<[u8]>) {
        fs::write(path, contents).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    #[cfg(unix)]
    fn set_test_file_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn accept_and_trust_host_key() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();

        let mut manager = KnownHostsManager::load(&path).unwrap();
        assert_eq!(
            manager.check_host_key("localhost", 22, &key, false),
            HostKeyCheckResult::Unknown
        );

        manager.accept_host_key("localhost", 22, &key).unwrap();
        assert!(path.exists());

        let reloaded = KnownHostsManager::load(&path).unwrap();
        assert_eq!(
            reloaded.check_host_key("localhost", 22, &key, false),
            HostKeyCheckResult::Trust
        );
    }

    #[test]
    fn mismatch_detects_changed_key() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let first = test_public_key();
        let second = test_public_key();

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.accept_host_key("example.com", 22, &first).unwrap();

        match manager.check_host_key("example.com", 22, &second, false) {
            HostKeyCheckResult::Mismatch { .. } => {}
            other => panic!("expected mismatch, got {other:?}"),
        }
    }

    #[test]
    fn trusts_same_fingerprint_under_different_host_alias() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.accept_host_key("example.com", 22, &key).unwrap();

        assert_eq!(
            manager.check_host_key("203.0.113.1", 22, &key, false),
            HostKeyCheckResult::Trust
        );
    }

    #[test]
    fn accept_merges_same_fingerprint_into_aliases() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.accept_host_key("example.com", 22, &key).unwrap();
        manager.accept_host_key("203.0.113.1", 22, &key).unwrap();

        let reloaded = KnownHostsManager::load(&path).unwrap();
        let entry = reloaded.find_entry("example.com", 22).unwrap();
        assert_eq!(entry.aliases.len(), 1);
        assert_eq!(entry.aliases[0].host, "203.0.113.1");
        assert_eq!(entry.aliases[0].port, 22);
    }

    #[test]
    fn load_missing_file_returns_empty_store() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("missing.json");

        let manager = KnownHostsManager::load(&path).unwrap();
        assert_eq!(
            manager.check_host_key("localhost", 22, &test_public_key(), false),
            HostKeyCheckResult::Unknown
        );
        assert!(!path.exists());
    }

    #[test]
    fn load_empty_entries_array_succeeds() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        write_test_file_mode_0600(&path, r#"{"entries":[]}"#);

        let manager = KnownHostsManager::load(&path).unwrap();
        assert_eq!(
            manager.check_host_key("localhost", 22, &test_public_key(), false),
            HostKeyCheckResult::Unknown
        );
    }

    #[test]
    fn load_invalid_empty_object_returns_read_failed() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        write_test_file_mode_0600(&path, "{}");

        let err = KnownHostsManager::load(&path).unwrap_err();
        assert!(matches!(err, SecurityError::KnownHostsReadFailed { .. }));
    }

    #[test]
    fn import_openssh_merges_comma_separated_hosts() {
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();

        write_test_file_mode_0600(
            &openssh_path,
            format!("example.com,203.0.113.1 {openssh_key}\n"),
        );

        let mut manager = KnownHostsManager::load(&json_path).unwrap();
        let summary = manager.import_openssh(&openssh_path).unwrap();
        assert_eq!(summary.merged, 1);
        assert_eq!(summary.skipped, 0);

        // Stored aliases must survive reload and work with the default policy,
        // not just with fingerprint-only alias fallback enabled.
        let manager = KnownHostsManager::load(&json_path).unwrap();
        let default_strict_mode = AppConfig::default().known_hosts_strict_mode;
        assert!(default_strict_mode);
        let other_key = test_other_public_key();

        for strict_mode in [default_strict_mode, false] {
            for host in ["example.com", "203.0.113.1"] {
                assert_eq!(
                    manager.check_host_key(host, 22, &key, strict_mode),
                    HostKeyCheckResult::Trust
                );
                assert!(matches!(
                    manager.check_host_key(host, 22, &other_key, strict_mode),
                    HostKeyCheckResult::Mismatch { .. }
                ));
                assert_eq!(
                    manager.check_host_key(host, 2222, &key, strict_mode),
                    HostKeyCheckResult::Unknown
                );
            }
            assert_eq!(
                manager.check_host_key("203.0.113.2", 22, &key, strict_mode),
                if strict_mode {
                    HostKeyCheckResult::Unknown
                } else {
                    HostKeyCheckResult::Trust
                }
            );
            assert_eq!(
                manager.check_host_key("203.0.113.2", 22, &other_key, strict_mode),
                HostKeyCheckResult::Unknown
            );
        }
    }

    #[test]
    fn export_openssh_writes_comma_separated_hosts() {
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("exported_known_hosts");
        let key = test_public_key();

        let mut manager = KnownHostsManager::load(&json_path).unwrap();
        manager.accept_host_key("example.com", 22, &key).unwrap();
        manager.accept_host_key("203.0.113.1", 22, &key).unwrap();
        manager.export_openssh(&openssh_path).unwrap();

        let exported = fs::read_to_string(&openssh_path).unwrap();
        assert!(exported.contains("example.com,203.0.113.1"));
        assert!(exported.contains("ssh-ed25519"));
    }

    #[test]
    fn hashed_export_round_trips_and_matches_openssh() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let exported_path = dir.path().join("exported_known_hosts");
        let key = test_public_key();
        let public_key = key.to_openssh().unwrap();
        let mut manager = KnownHostsManager::load(&path).unwrap();
        let salt = b"test-salt-bytes!!!!!";
        for port in [22, 2222] {
            let host = "hashed.example.com";
            let hash = openssh_hostname_hash(salt, host, port);
            manager.hashed_entries.push(HashedHostEntry {
                salt: salt.to_vec(),
                hash,
                fingerprint_sha256: fingerprint_sha256(&key),
                algorithm: "ssh-ed25519".into(),
                public_key_openssh: Some(public_key.clone()),
                marker: None,
            });
        }
        manager.export_openssh(&exported_path).unwrap();
        let exported = fs::read_to_string(&exported_path).unwrap();
        assert_eq!(exported.lines().count(), 2);
        for line in exported.lines() {
            assert!(line.starts_with("|1|dGVzdC1zYWx0LWJ5dGVzISEhISE=|"));
            assert!(line.ends_with(&public_key));
        }
        let mut reloaded = KnownHostsManager::load(dir.path().join("reimported.json")).unwrap();
        reloaded.import_openssh(&exported_path).unwrap();
        for host in ["hashed.example.com", "[hashed.example.com]:2222"] {
            match std::process::Command::new("ssh-keygen")
                .args(["-F", host, "-f"])
                .arg(&exported_path)
                .output()
            {
                Ok(output) => assert!(
                    output.status.success(),
                    "OpenSSH could not match {host}: {:?}",
                    output
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("ssh-keygen failed: {error}"),
            }
        }
        for port in [22, 2222] {
            assert_eq!(
                reloaded.check_host_key("hashed.example.com", port, &key, true),
                HostKeyCheckResult::Trust
            );
        }
    }

    #[test]
    fn hashed_export_preserves_markers_on_round_trip() {
        for (prefix, marker, expected) in [
            (
                "@revoked",
                KnownHostMarker::Revoked,
                HostKeyCheckResult::Reject,
            ),
            (
                "@cert-authority",
                KnownHostMarker::CertAuthority,
                HostKeyCheckResult::Unknown,
            ),
        ] {
            for port in [22, 2222] {
                let dir = tempdir().unwrap();
                let path = dir.path().join("known_hosts.json");
                let source_path = dir.path().join("known_hosts");
                let exported_path = dir.path().join("exported_known_hosts");
                let restored_path = dir.path().join("restored.json");
                let key = test_public_key();
                let public_key = key.to_openssh().unwrap();
                let host = "hashed.example.com";
                let salt = b"test-salt-bytes!!!!!";
                let hash = openssh_hostname_hash(salt, host, port);
                let encode = base64::engine::general_purpose::STANDARD;
                let salt_b64 = base64::Engine::encode(&encode, salt);
                let hash_b64 = base64::Engine::encode(&encode, hash);
                let source = format!("{prefix} |1|{salt_b64}|{hash_b64} {public_key}\n");
                write_test_file_mode_0600(&source_path, &source);

                let mut manager = KnownHostsManager::load(&path).unwrap();
                let summary = manager.import_openssh(&source_path).unwrap();
                assert_eq!(summary.merged, 1);
                assert_eq!(summary.skipped, 0);
                let manager = KnownHostsManager::load(&path).unwrap();
                assert_eq!(manager.hashed_entries[0].marker, Some(marker));
                manager.export_openssh(&exported_path).unwrap();
                assert_eq!(fs::read_to_string(&exported_path).unwrap(), source);

                let mut restored = KnownHostsManager::load(&restored_path).unwrap();
                let summary = restored.import_openssh(&exported_path).unwrap();
                assert_eq!(summary.merged, 1);
                assert_eq!(summary.skipped, 0);
                let restored = KnownHostsManager::load(&restored_path).unwrap();
                assert_eq!(restored.hashed_entries, manager.hashed_entries);
                for strict_mode in [false, true] {
                    assert_eq!(
                        manager.check_host_key(host, port, &key, strict_mode),
                        expected
                    );
                    assert_eq!(
                        restored.check_host_key(host, port, &key, strict_mode),
                        expected
                    );
                    assert_eq!(
                        restored.check_host_key("other.example.com", port, &key, strict_mode),
                        HostKeyCheckResult::Unknown
                    );
                    let other_port = if port == 22 { 2222 } else { 22 };
                    assert_eq!(
                        restored.check_host_key(host, other_port, &key, strict_mode),
                        HostKeyCheckResult::Unknown
                    );
                }
            }
        }
    }

    #[test]
    fn hashed_export_omits_unexportable_keys() {
        let dir = tempdir().unwrap();
        let mut manager = KnownHostsManager::load(dir.path().join("known_hosts.json")).unwrap();
        let key = test_public_key();
        for marker in [
            None,
            Some(KnownHostMarker::Revoked),
            Some(KnownHostMarker::CertAuthority),
        ] {
            manager.hashed_entries.push(HashedHostEntry {
                salt: b"test-salt-bytes!!".to_vec(),
                hash: [0; 20],
                fingerprint_sha256: fingerprint_sha256(&key),
                algorithm: "ssh-ed25519".into(),
                public_key_openssh: None,
                marker,
            });
        }
        let exported_path = dir.path().join("exported_known_hosts");

        manager.export_openssh(&exported_path).unwrap();

        assert!(fs::read_to_string(exported_path).unwrap().is_empty());
    }

    #[test]
    fn parse_openssh_host_pattern_handles_bracketed_port() {
        let parsed = parse_openssh_host_pattern("[example.com]:2222").unwrap();
        assert_eq!(parsed.host, "example.com");
        assert_eq!(parsed.port, 2222);
        assert!(!parsed.negated);

        let parsed = parse_openssh_host_pattern("example.com").unwrap();
        assert_eq!(parsed.host, "example.com");
        assert_eq!(parsed.port, 22);
        assert!(!parsed.negated);
    }

    #[test]
    fn parse_openssh_host_pattern_handles_negated_hosts() {
        let parsed = parse_openssh_host_pattern("!.bad.example.com").unwrap();
        assert_eq!(parsed.host, ".bad.example.com");
        assert_eq!(parsed.port, 22);
        assert!(parsed.negated);

        let parsed = parse_openssh_host_pattern("![bad.example.com]:2222").unwrap();
        assert_eq!(parsed.host, "bad.example.com");
        assert_eq!(parsed.port, 2222);
        assert!(parsed.negated);
    }

    #[test]
    fn import_openssh_honors_negated_host_patterns() {
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();

        write_test_file_mode_0600(
            &openssh_path,
            format!("bad.example.com,!bad.example.com {openssh_key}\n"),
        );

        let mut manager = KnownHostsManager::load(&json_path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();

        assert_eq!(
            manager.check_host_key("bad.example.com", 22, &key, false),
            HostKeyCheckResult::Unknown
        );
    }

    #[test]
    fn import_openssh_exports_negated_host_patterns() {
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();

        write_test_file_mode_0600(
            &openssh_path,
            format!("example.com,!bad.example.com {openssh_key}\n"),
        );

        let mut manager = KnownHostsManager::load(&json_path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();
        manager.export_openssh(&openssh_path).unwrap();

        let exported = fs::read_to_string(&openssh_path).unwrap();
        assert!(exported.contains("example.com"));
        assert!(exported.contains("!bad.example.com"));
        assert_eq!(
            manager.check_host_key("example.com", 22, &key, false),
            HostKeyCheckResult::Trust
        );
        assert_eq!(
            manager.check_host_key("bad.example.com", 22, &key, false),
            HostKeyCheckResult::Unknown
        );
    }

    #[test]
    fn import_openssh_persists_excluded_alias_added_to_existing_entry() {
        // Given: an existing trusted entry for example.com, and an OpenSSH file
        //        referencing only that host with a negation for bad.example.com
        // When: the file is imported (no NEW entries)
        // Then: the excluded alias is persisted to disk
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();

        // Seed the store with only example.com.
        {
            let mut manager = KnownHostsManager::load(&json_path).unwrap();
            let seed = dir.path().join("seed_known_hosts");
            write_test_file_mode_0600(&seed, format!("example.com {openssh_key}\n"));
            manager.import_openssh(&seed).unwrap();
        }

        // Import a file whose only effect is adding bad.example.com as excluded.
        write_test_file_mode_0600(
            &openssh_path,
            format!("example.com,!bad.example.com {openssh_key}\n"),
        );

        let mut manager = KnownHostsManager::load(&json_path).unwrap();
        let summary = manager.import_openssh(&openssh_path).unwrap();
        // No new entry — the change is a modification of the existing entry.
        assert_eq!(summary.merged, 0);
        assert_eq!(summary.skipped, 0);

        // The modification must have been persisted: reload and verify.
        let reloaded = KnownHostsManager::load(&json_path).unwrap();
        let entry = reloaded.find_entry("example.com", 22).unwrap();
        assert_eq!(
            entry.excluded_aliases,
            vec![HostAlias {
                host: "bad.example.com".to_string(),
                port: 22,
            }]
        );
    }

    #[test]
    fn import_openssh_persists_public_key_added_to_existing_entry() {
        // Given: an existing trusted entry whose store row lacks a stored OpenSSH key
        //        (e.g. written by an older version), and an OpenSSH file with the plain key
        // When: the file is imported (no NEW entries)
        // Then: public_key_openssh is backfilled and persisted to disk
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();

        // Build a store row without public_key_openssh for example.com.
        {
            let mut manager = KnownHostsManager::load(&json_path).unwrap();
            manager.accept_host_key("example.com", 22, &key).unwrap();
        }
        // Strip the public_key_openssh field from the entry.
        let inner = {
            let raw = fs::read_to_string(&json_path).unwrap();
            let mut value: serde_json::Value = serde_json::from_str(&raw).unwrap();
            for entry in value["entries"]
                .as_array_mut()
                .expect("entries array exists")
            {
                if let serde_json::Value::Object(map) = entry {
                    map.remove("public_key_openssh");
                }
            }
            value
        };
        write_test_file_mode_0600(&json_path, serde_json::to_string_pretty(&inner).unwrap());
        {
            let manager = KnownHostsManager::load(&json_path).unwrap();
            let entry = manager.find_entry("example.com", 22).unwrap();
            assert!(entry.public_key_openssh.is_none());
        }

        write_test_file_mode_0600(&openssh_path, format!("example.com {openssh_key}\n"));

        let mut manager = KnownHostsManager::load(&json_path).unwrap();
        let summary = manager.import_openssh(&openssh_path).unwrap();
        assert_eq!(summary.merged, 0);
        assert_eq!(summary.skipped, 0);

        // The public key backfill must have been persisted.
        let reloaded = KnownHostsManager::load(&json_path).unwrap();
        let entry = reloaded.find_entry("example.com", 22).unwrap();
        assert_eq!(
            entry.public_key_openssh.as_deref(),
            Some(openssh_key.as_str())
        );
    }

    #[test]
    fn import_openssh_does_not_alias_a_host_that_is_excluded() {
        // Given: an entry that excludes bad.example.com
        // When: a later import lists bad.example.com as a plain alias
        // Then: it is not added as a trusted alias (exclusion takes precedence)
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();

        // Seed with the exclusion first.
        {
            let mut manager = KnownHostsManager::load(&json_path).unwrap();
            let seed = dir.path().join("seed_known_hosts");
            write_test_file_mode_0600(
                &seed,
                format!("example.com,!bad.example.com {openssh_key}\n"),
            );
            manager.import_openssh(&seed).unwrap();
        }

        // Now import a file that adds bad.example.com as a plain alias.
        write_test_file_mode_0600(
            &openssh_path,
            format!("example.com,bad.example.com {openssh_key}\n"),
        );

        let mut manager = KnownHostsManager::load(&json_path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();

        let entry = manager.find_entry("example.com", 22).unwrap();
        assert!(
            !entry.aliases.iter().any(|a| a.host == "bad.example.com"),
            "excluded host must not become a trusted alias"
        );
        assert!(
            entry
                .excluded_aliases
                .iter()
                .any(|a| a.host == "bad.example.com"),
            "exclusion must be preserved"
        );
    }

    #[test]
    fn remove_forgets_all_plain_markers_and_preserves_other_aliases() {
        for target in ["example.com", "peer.example.com"] {
            let dir = tempdir().unwrap();
            let path = dir.path().join("known_hosts.json");
            let source = dir.path().join("known_hosts");
            let trusted = test_public_key();
            let revoked = test_public_key();
            let ca = test_public_key();
            write_test_file_mode_0600(
                &source,
                format!(
                    "example.com,peer.example.com {}\n@revoked example.com,peer.example.com {}\n@cert-authority example.com,peer.example.com {}\n",
                    trusted.to_openssh().unwrap(),
                    revoked.to_openssh().unwrap(),
                    ca.to_openssh().unwrap()
                ),
            );
            let mut manager = KnownHostsManager::load(&path).unwrap();
            manager.import_openssh(&source).unwrap();
            assert!(manager.remove(target, 22).unwrap());
            let mut reloaded = KnownHostsManager::load(&path).unwrap();
            assert_eq!(reloaded.entries().len(), 3);
            for key in [&trusted, &revoked, &ca] {
                assert_eq!(
                    reloaded.check_host_key(target, 22, key, true),
                    HostKeyCheckResult::Unknown
                );
            }
            let remaining = if target == "example.com" {
                "peer.example.com"
            } else {
                "example.com"
            };
            assert_eq!(
                reloaded.check_host_key(remaining, 22, &trusted, true),
                HostKeyCheckResult::Trust
            );
            assert_eq!(
                reloaded.check_host_key(remaining, 22, &revoked, true),
                HostKeyCheckResult::Reject
            );
            assert!(reloaded.remove(remaining, 22).unwrap());
            assert!(KnownHostsManager::load(&path).unwrap().entries().is_empty());
            assert!(!reloaded.remove(remaining, 22).unwrap());
        }
    }

    #[test]
    fn accept_changed_trusted_key_preserves_coexisting_markers() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let source = dir.path().join("known_hosts");
        let trusted = test_public_key();
        let replacement = test_public_key();
        let revoked = test_public_key();
        let ca = test_public_key();
        write_test_file_mode_0600(
            &source,
            format!(
                "@revoked example.com {}\n@cert-authority example.com {}\nexample.com {}\n",
                revoked.to_openssh().unwrap(),
                ca.to_openssh().unwrap(),
                trusted.to_openssh().unwrap()
            ),
        );
        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.import_openssh(&source).unwrap();
        for _ in 0..10 {
            manager = KnownHostsManager::load(&path).unwrap();
            assert_eq!(manager.find_entry("example.com", 22).unwrap().marker, None);
            manager
                .accept_host_key("example.com", 22, &replacement)
                .unwrap();
            assert_eq!(manager.entries().len(), 3);
            assert_eq!(
                manager.check_host_key("example.com", 22, &replacement, true),
                HostKeyCheckResult::Trust
            );
            assert_eq!(
                manager.check_host_key("example.com", 22, &revoked, true),
                HostKeyCheckResult::Reject
            );
            assert_eq!(
                manager
                    .entries()
                    .iter()
                    .filter(|entry| entry.marker.is_some())
                    .count(),
                2
            );
        }
    }

    #[test]
    fn importing_revoked_key_as_trusted_preserves_rejection() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let source = dir.path().join("known_hosts");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();
        let mut manager = KnownHostsManager::load(&path).unwrap();
        write_test_file_mode_0600(&source, format!("@revoked example.com {openssh_key}\n"));
        manager.import_openssh(&source).unwrap();
        write_test_file_mode_0600(
            &source,
            format!("example.com,revoked-alias.example.com {openssh_key}\n"),
        );
        assert_eq!(
            manager.import_openssh(&source).unwrap(),
            ImportSummary::default()
        );
        let reloaded = KnownHostsManager::load(&path).unwrap();
        assert_eq!(reloaded.entries().len(), 1);
        assert_eq!(reloaded.entries()[0].marker, Some(KnownHostMarker::Revoked));
        for host in ["example.com", "revoked-alias.example.com"] {
            assert_eq!(
                reloaded.check_host_key(host, 22, &key, true),
                HostKeyCheckResult::Reject
            );
        }
    }

    #[test]
    fn marked_and_trusted_keys_survive_import_order_and_reload() {
        for markers_first in [false, true] {
            let dir = tempdir().unwrap();
            let path = dir.path().join("known_hosts.json");
            let openssh_path = dir.path().join("known_hosts");
            let trusted = test_public_key();
            let revoked = test_public_key();
            let ca = test_public_key();
            let trusted_line = format!("example.com {}\n", trusted.to_openssh().unwrap());
            let marker_lines = format!(
                "@revoked example.com {}\n@cert-authority example.com {}\n",
                revoked.to_openssh().unwrap(),
                ca.to_openssh().unwrap()
            );
            let input = if markers_first {
                format!("{marker_lines}{trusted_line}")
            } else {
                format!("{trusted_line}{marker_lines}")
            };
            write_test_file_mode_0600(&openssh_path, input);
            let mut manager = KnownHostsManager::load(&path).unwrap();
            manager.import_openssh(&openssh_path).unwrap();
            assert_eq!(manager.entries().len(), 3);

            let mut reloaded = KnownHostsManager::load(&path).unwrap();
            assert_eq!(reloaded.entries().len(), 3);
            assert_eq!(
                reloaded.check_host_key("example.com", 22, &trusted, true),
                HostKeyCheckResult::Trust
            );
            assert_eq!(
                reloaded.check_host_key("example.com", 22, &revoked, true),
                HostKeyCheckResult::Reject
            );
            reloaded.import_openssh(&openssh_path).unwrap();
            assert_eq!(KnownHostsManager::load(&path).unwrap().entries().len(), 3);
        }
    }

    #[test]
    fn import_openssh_revoked_entry_merges_aliases_and_keeps_marker() {
        // Given: a @revoked entry for example.com
        // When: a later import lists the same host with an additional alias
        // Then: the marker is preserved and the alias ships the revocation scope
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();

        write_test_file_mode_0600(
            &openssh_path,
            format!("@revoked example.com,revoked-alias.example.com {openssh_key}\n"),
        );

        let mut manager = KnownHostsManager::load(&json_path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();

        let entry = manager.find_entry("example.com", 22).unwrap();
        assert_eq!(entry.marker, Some(KnownHostMarker::Revoked));
        assert!(
            entry
                .aliases
                .iter()
                .any(|a| a.host == "revoked-alias.example.com"),
            "revocation scope alias should be merged"
        );

        let reloaded = KnownHostsManager::load(&json_path).unwrap();
        let entry = reloaded
            .find_entry("revoked-alias.example.com", 22)
            .unwrap();
        assert_eq!(entry.marker, Some(KnownHostMarker::Revoked));
    }

    #[test]
    fn repeated_marked_import_persists_extended_scope() {
        for (marker_text, marker, expected) in [
            (
                "@revoked",
                KnownHostMarker::Revoked,
                HostKeyCheckResult::Reject,
            ),
            (
                "@cert-authority",
                KnownHostMarker::CertAuthority,
                HostKeyCheckResult::Unknown,
            ),
        ] {
            for port in [22, 2222] {
                for primary in ["example.com", "alias.example.com"] {
                    let dir = tempdir().unwrap();
                    let path = dir.path().join("known_hosts.json");
                    let source = dir.path().join("known_hosts");
                    let key = test_public_key();
                    let openssh_key = key.to_openssh().unwrap();
                    let pattern = |host| openssh_host_pattern(host, port);
                    write_test_file_mode_0600(
                        &source,
                        format!(
                            "{marker_text} {},{},!{} {openssh_key}\n",
                            pattern("example.com"),
                            pattern("alias.example.com"),
                            pattern("old-excluded.example.com"),
                        ),
                    );
                    let mut manager = KnownHostsManager::load(&path).unwrap();
                    assert_eq!(manager.import_openssh(&source).unwrap().merged, 1);
                    assert_eq!(
                        manager.check_host_key("new.example.com", port, &key, true),
                        HostKeyCheckResult::Unknown
                    );

                    // The primary host may match an existing alias. Conflicting
                    // positives/exclusions must keep the existing precedence.
                    write_test_file_mode_0600(
                        &source,
                        format!(
                            "{marker_text} {},{},{},!{},!{} {openssh_key}\n",
                            pattern(primary),
                            pattern("new.example.com"),
                            pattern("old-excluded.example.com"),
                            pattern("new-excluded.example.com"),
                            pattern("example.com"),
                        ),
                    );
                    let summary = manager.import_openssh(&source).unwrap();
                    assert_eq!(summary, ImportSummary::default());

                    // Alias-only changes must be saved even with merged == 0.
                    let mut reloaded = KnownHostsManager::load(&path).unwrap();
                    let entries = reloaded.entries();
                    assert_eq!(entries.len(), 1);
                    let entry = &entries[0];
                    assert_eq!(entry.host, "example.com");
                    assert_eq!(entry.port, port);
                    assert_eq!(entry.marker, Some(marker));
                    assert_eq!(entry.aliases.len(), 2);
                    assert_eq!(entry.excluded_aliases.len(), 2);
                    assert!(entry_matches_host(entry, "new.example.com", port));
                    assert!(entry_matches_host(entry, "example.com", port));
                    for excluded in ["old-excluded.example.com", "new-excluded.example.com"] {
                        assert!(entry_is_excluded_for_host(entry, excluded, port));
                        assert!(!entry_matches_host(entry, excluded, port));
                    }
                    for strict in [false, true] {
                        assert_eq!(
                            reloaded.check_host_key("new.example.com", port, &key, strict),
                            expected
                        );
                        assert_eq!(
                            reloaded.check_host_key("unrelated.example.com", port, &key, strict),
                            HostKeyCheckResult::Unknown
                        );
                        assert_eq!(
                            reloaded.check_host_key("new.example.com", 2223, &key, strict),
                            HostKeyCheckResult::Unknown
                        );
                    }
                    let saved = fs::read(&path).unwrap();
                    assert_eq!(reloaded.import_openssh(&source).unwrap(), summary);
                    assert_eq!(reloaded.entries(), entries);
                    assert_eq!(fs::read(&path).unwrap(), saved);
                }
            }
        }
    }

    #[test]
    fn marked_merge_reports_changes_and_only_updates_matching_marker_and_key() {
        for marker in [KnownHostMarker::Revoked, KnownHostMarker::CertAuthority] {
            let dir = tempdir().unwrap();
            let mut manager = KnownHostsManager::load(dir.path().join("known_hosts.json")).unwrap();
            let key = test_public_key();
            let other_key = test_other_public_key();
            let other_marker = match marker {
                KnownHostMarker::Revoked => KnownHostMarker::CertAuthority,
                KnownHostMarker::CertAuthority => KnownHostMarker::Revoked,
            };
            let imported = |marker, key: &PublicKey| ImportedPlainEntry {
                host: "example.com".to_string(),
                port: 22,
                fingerprint_sha256: fingerprint_sha256(key),
                algorithm: format!("{:?}", key.algorithm()),
                public_key_openssh: None,
                aliases: Vec::new(),
                excluded_aliases: Vec::new(),
                marker,
            };
            for (seed_marker, seed_key) in [
                (None, &key),
                (Some(other_marker), &key),
                (Some(marker), &other_key),
                (Some(marker), &key),
            ] {
                assert_eq!(
                    manager
                        .merge_imported_entry(imported(seed_marker, seed_key))
                        .unwrap(),
                    MergeOutcome {
                        added: true,
                        changed: false,
                    }
                );
            }
            assert_eq!(
                manager
                    .merge_imported_entry(imported(Some(marker), &key))
                    .unwrap(),
                MergeOutcome::default()
            );

            let mut backfill = imported(Some(marker), &key);
            backfill.public_key_openssh = Some(key.to_openssh().unwrap());
            assert_eq!(
                manager.merge_imported_entry(backfill).unwrap(),
                MergeOutcome {
                    added: false,
                    changed: true,
                }
            );
            let alias = HostAlias {
                host: "new.example.com".to_string(),
                port: 22,
            };
            let excluded = HostAlias {
                host: "excluded.example.com".to_string(),
                port: 22,
            };
            for (aliases, excluded_aliases, changed) in [
                (vec![alias.clone()], Vec::new(), true),
                (Vec::new(), vec![excluded.clone()], true),
                (vec![alias], vec![excluded], false),
            ] {
                let mut update = imported(Some(marker), &key);
                update.aliases = aliases;
                update.excluded_aliases = excluded_aliases;
                assert_eq!(
                    manager.merge_imported_entry(update).unwrap(),
                    MergeOutcome {
                        added: false,
                        changed,
                    }
                );
            }
            assert_eq!(manager.entries().len(), 4);
            for entry in manager.entries() {
                let is_target = entry.marker == Some(marker)
                    && entry.fingerprint_sha256 == fingerprint_sha256(&key);
                assert_eq!(entry.public_key_openssh.is_some(), is_target);
                assert_eq!(entry.aliases.len(), usize::from(is_target));
                assert_eq!(entry.excluded_aliases.len(), usize::from(is_target));
            }
        }
    }

    #[test]
    fn hashed_entry_trusts_matching_host() {
        // Given: a hashed OpenSSH entry for example.com
        // When: check_host_key is called with the matching host and key
        // Then: Trust is returned
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();
        let host = "hashed.example.com";
        let salt = b"test-salt-bytes!!";
        let hash = openssh_hostname_hash(salt, host, 22);

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager
            .import_openssh(&{
                let openssh_path = dir.path().join("known_hosts");
                let salt_b64 =
                    base64::Engine::encode(&base64::engine::general_purpose::STANDARD, salt);
                let hash_b64 =
                    base64::Engine::encode(&base64::engine::general_purpose::STANDARD, hash);
                write_test_file_mode_0600(
                    &openssh_path,
                    format!("|1|{salt_b64}|{hash_b64} {openssh_key}\n"),
                );
                openssh_path
            })
            .unwrap();

        assert_eq!(
            manager.check_host_key(host, 22, &key, false),
            HostKeyCheckResult::Trust
        );
    }

    #[test]
    fn hashed_entry_unknown_for_wrong_host() {
        // Given: a hashed entry for one host
        // When: check_host_key is called for a different host
        // Then: Unknown is returned
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();
        let salt = b"another-salt!!!!";
        let hash = openssh_hostname_hash(salt, "real.example.com", 22);
        let openssh_path = dir.path().join("known_hosts");
        let salt_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, salt);
        let hash_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, hash);
        write_test_file_mode_0600(
            &openssh_path,
            format!("|1|{salt_b64}|{hash_b64} {openssh_key}\n"),
        );

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();

        assert_eq!(
            manager.check_host_key("other.example.com", 22, &key, false),
            HostKeyCheckResult::Unknown
        );
    }

    #[test]
    fn hashed_entry_changed_key_is_mismatch_not_unknown() {
        // Given: a hashed OpenSSH entry for example.com with key K1
        // When: a different key K2 is presented for the same host
        // Then: Mismatch is returned so accept-new/ask never auto-approve it
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key1 = test_public_key();
        let key2 = test_other_public_key();
        let openssh_key = key1.to_openssh().unwrap();
        let host = "changed-hashed.example.com";
        let salt = b"change-salt-00001";
        let hash = openssh_hostname_hash(salt, host, 22);
        let openssh_path = dir.path().join("known_hosts");
        let salt_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, salt);
        let hash_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, hash);
        write_test_file_mode_0600(
            &openssh_path,
            format!("|1|{salt_b64}|{hash_b64} {openssh_key}"),
        );

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();

        assert_eq!(
            manager.check_host_key(host, 22, &key1, false),
            HostKeyCheckResult::Trust
        );
        match manager.check_host_key(host, 22, &key2, false) {
            HostKeyCheckResult::Mismatch { .. } => {}
            other => panic!("expected Mismatch, got {other:?}"),
        }
    }

    #[test]
    fn non_strict_fingerprint_alias_does_not_bypass_hashed_mismatch() {
        // Given: a hashed entry for one host with key K1 and a plain entry for
        //        another host on the same port with key K2
        // When: K2 is presented for the hashed host in non-strict mode
        // Then: the hashed host's key change is still reported as Mismatch,
        //       rather than trusting K2 via the unrelated plain entry
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let hashed_key = test_public_key();
        let other_key = test_other_public_key();
        let host = "changed-hashed.example.com";
        let salt = b"change-salt-00002";
        let hash = openssh_hostname_hash(salt, host, 22);
        let openssh_path = dir.path().join("known_hosts");
        let salt_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, salt);
        let hash_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, hash);
        write_test_file_mode_0600(
            &openssh_path,
            format!(
                "|1|{salt_b64}|{hash_b64} {}\nother.example.com {}\n",
                hashed_key.to_openssh().unwrap(),
                other_key.to_openssh().unwrap()
            ),
        );

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();

        assert_eq!(
            manager.check_host_key(host, 22, &hashed_key, false),
            HostKeyCheckResult::Trust
        );
        match manager.check_host_key(host, 22, &other_key, false) {
            HostKeyCheckResult::Mismatch {
                expected_fingerprint,
                ..
            } => {
                assert_eq!(expected_fingerprint, fingerprint_sha256(&hashed_key));
            }
            other => panic!("expected Mismatch, got {other:?}"),
        }
        assert_eq!(
            manager.check_host_key("other.example.com", 22, &other_key, false),
            HostKeyCheckResult::Trust
        );
    }

    #[test]
    fn revoked_plain_entry_rejects_matching_key() {
        // Given: a revoked plain host entry
        // When: the same key is presented for that host
        // Then: Reject is returned
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();
        let openssh_path = dir.path().join("known_hosts");
        write_test_file_mode_0600(
            &openssh_path,
            format!("@revoked example.com {openssh_key}\n"),
        );

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();

        assert_eq!(
            manager.check_host_key("example.com", 22, &key, false),
            HostKeyCheckResult::Reject
        );
    }

    #[test]
    fn cert_authority_entry_does_not_trust_host() {
        // Given: a cert-authority entry for a host pattern
        // When: check_host_key is called with the CA public key
        // Then: Unknown is returned (CA trust is out of scope)
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();
        let openssh_path = dir.path().join("known_hosts");
        write_test_file_mode_0600(
            &openssh_path,
            format!("@cert-authority *.example.com {openssh_key}\n"),
        );

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();

        assert_eq!(
            manager.check_host_key("server.example.com", 22, &key, false),
            HostKeyCheckResult::Unknown
        );
    }

    #[test]
    fn accept_host_key_with_revoked_same_key_creates_new_trusted_entry() {
        // Given: a revoked entry for hostA with key K
        // When: hostB (same key, same port) is accepted
        // Then: a new trusted entry for hostB is created, and hostB is Trusted
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();
        let openssh_path = dir.path().join("known_hosts");
        write_test_file_mode_0600(&openssh_path, format!("@revoked hostA {openssh_key}\n"));

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();

        // Revoked for hostA, but hostB is Unknown (host names do not match)
        assert_eq!(
            manager.check_host_key("hostB", 22, &key, false),
            HostKeyCheckResult::Unknown
        );

        manager.accept_host_key("hostB", 22, &key).unwrap();

        // The revoked entry must be untouched and hostB must be trusted,
        // NOT attached as an alias of the revoked entry.
        let revoked = manager.find_entry("hostA", 22).unwrap();
        assert_eq!(revoked.marker, Some(KnownHostMarker::Revoked));
        assert!(revoked.aliases.is_empty());

        assert_eq!(
            manager.check_host_key("hostB", 22, &key, false),
            HostKeyCheckResult::Trust
        );

        let reloaded = KnownHostsManager::load(&path).unwrap();
        assert_eq!(
            reloaded.check_host_key("hostB", 22, &key, false),
            HostKeyCheckResult::Trust
        );
    }

    #[test]
    fn import_openssh_plain_host_after_revoked_same_key_is_trusted() {
        // Given: OpenSSH file with `@revoked hostA KEY` followed by `hostB KEY` (same key)
        // When: the file is imported
        // Then: hostA rejects the key but hostB remains trusted (order-independent)
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();
        let openssh_path = dir.path().join("known_hosts");
        write_test_file_mode_0600(
            &openssh_path,
            format!("@revoked hostA {openssh_key}\nhostB {openssh_key}\n"),
        );

        let mut manager = KnownHostsManager::load(&path).unwrap();
        let merged = manager.import_openssh(&openssh_path).unwrap();
        assert_eq!(merged.merged, 2);

        assert_eq!(
            manager.check_host_key("hostA", 22, &key, false),
            HostKeyCheckResult::Reject
        );
        assert_eq!(
            manager.check_host_key("hostB", 22, &key, false),
            HostKeyCheckResult::Trust
        );
    }

    #[test]
    fn accept_host_key_with_cert_authority_same_key_does_not_merge_into_ca_entry() {
        // Given: a cert-authority entry for *.example.com with key K
        // When: a plain host with the same key is accepted
        // Then: a new trusted entry is created and the CA entry stays unchanged
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();
        let openssh_path = dir.path().join("known_hosts");
        write_test_file_mode_0600(
            &openssh_path,
            format!("@cert-authority *.example.com {openssh_key}\n"),
        );

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();

        manager
            .accept_host_key("server.example.com", 22, &key)
            .unwrap();

        let ca_entry = manager
            .entries
            .values()
            .find(|entry| {
                entry.host == "*.example.com"
                    && entry.marker == Some(KnownHostMarker::CertAuthority)
            })
            .unwrap();
        assert_eq!(ca_entry.marker, Some(KnownHostMarker::CertAuthority));
        assert!(ca_entry.aliases.is_empty());

        // Trust is persisted for the accepted host, not lost to the CA entry.
        assert_eq!(
            manager.check_host_key("server.example.com", 22, &key, false),
            HostKeyCheckResult::Trust
        );

        let reloaded = KnownHostsManager::load(&path).unwrap();
        assert_eq!(
            reloaded.check_host_key("server.example.com", 22, &key, false),
            HostKeyCheckResult::Trust
        );
    }

    #[test]
    fn check_host_key_revoked_entry_does_not_trust_other_host_via_fingerprint_alias() {
        // Given: `@revoked hostA KEY` (hostB is not an alias, same key)
        // When: check_host_key is called for hostB in non-strict mode
        // Then: it must NOT be trusted via the revoked entry's fingerprint
        //       (fingerprint alias lookup excludes non-trusting markers)
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();
        let openssh_path = dir.path().join("known_hosts");
        write_test_file_mode_0600(&openssh_path, format!("@revoked hostA {openssh_key}\n"));

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();

        assert_eq!(
            manager.check_host_key("hostB", 22, &key, false),
            HostKeyCheckResult::Unknown
        );
    }

    #[test]
    fn import_openssh_same_host_and_key_keeps_ca_and_plain_trust_separate() {
        for port in [22, 2222] {
            for ca_first in [true, false] {
                let dir = tempdir().unwrap();
                let path = dir.path().join("known_hosts.json");
                let source = dir.path().join("known_hosts");
                let key = test_public_key();
                let openssh_key = key.to_openssh().unwrap();
                let host = openssh_host_pattern("example.com", port);
                let ca_alias = openssh_host_pattern("ca-only.example.com", port);
                let ca_excluded = openssh_host_pattern("ca-excluded.example.com", port);
                let plain_alias = openssh_host_pattern("plain-alias.example.com", port);
                let plain_excluded = openssh_host_pattern("plain-excluded.example.com", port);
                let ca_patterns = format!("{host},{ca_alias},!{ca_excluded}");
                let plain_patterns = format!("{host},{plain_alias},!{plain_excluded}");
                let ca_line = format!("@cert-authority {ca_patterns} {openssh_key}\n");
                let plain_line = format!("{plain_patterns} {openssh_key}\n");
                let lines = if ca_first {
                    [&ca_line, &plain_line]
                } else {
                    [&plain_line, &ca_line]
                };
                let mut manager = KnownHostsManager::load(&path).unwrap();
                for line in lines {
                    write_test_file_mode_0600(&source, line);
                    assert_eq!(
                        manager.import_openssh(&source).unwrap(),
                        ImportSummary {
                            merged: 1,
                            skipped: 0,
                        }
                    );
                    manager = KnownHostsManager::load(&path).unwrap();
                }

                assert_eq!(manager.entries.len(), 2);
                let ca_key = marked_entry_key(
                    "example.com",
                    port,
                    Some(KnownHostMarker::CertAuthority),
                    &fingerprint_sha256(&key),
                );
                let ca = manager.entries.get(&ca_key).unwrap();
                assert_eq!(ca.marker, Some(KnownHostMarker::CertAuthority));
                assert_eq!(
                    ca.aliases,
                    vec![HostAlias {
                        host: "ca-only.example.com".to_string(),
                        port,
                    }]
                );
                assert_eq!(
                    ca.excluded_aliases,
                    vec![HostAlias {
                        host: "ca-excluded.example.com".to_string(),
                        port,
                    }]
                );
                let plain = manager
                    .entries
                    .get(&entry_key("example.com", port))
                    .unwrap();
                assert_eq!(plain.marker, None);
                assert_eq!(
                    plain.excluded_aliases,
                    vec![HostAlias {
                        host: "plain-excluded.example.com".to_string(),
                        port,
                    }]
                );
                for strict in [true, false] {
                    for host in ["example.com", "plain-alias.example.com"] {
                        assert_eq!(
                            manager.check_host_key(host, port, &key, strict),
                            HostKeyCheckResult::Trust
                        );
                    }
                    assert_eq!(
                        manager.check_host_key("plain-excluded.example.com", port, &key, strict),
                        HostKeyCheckResult::Unknown
                    );
                }
                assert_eq!(
                    manager.check_host_key("ca-only.example.com", port, &key, true),
                    HostKeyCheckResult::Unknown
                );
                assert!(matches!(
                    manager.check_host_key("example.com", port, &test_other_public_key(), true),
                    HostKeyCheckResult::Mismatch { .. }
                ));

                // Reimporting both records must not change either trust scope.
                let before = manager.entries.clone();
                write_test_file_mode_0600(&source, format!("{ca_line}{plain_line}"));
                assert_eq!(
                    manager.import_openssh(&source).unwrap(),
                    ImportSummary::default()
                );
                assert_eq!(KnownHostsManager::load(&path).unwrap().entries, before);
            }
        }
    }

    #[test]
    fn import_openssh_plain_host_not_attached_to_cert_authority_alias() {
        // Given: `@cert-authority *.example.com KEY` + `host1.example.com KEY`
        // When: the file is imported
        // Then: host1.example.com is a trusted plain entry, not an alias of the
        //       CA entry (so strict-mode checks still trust it)
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();
        let openssh_path = dir.path().join("known_hosts");
        write_test_file_mode_0600(
            &openssh_path,
            format!(
                "@cert-authority *.example.com {openssh_key}\nhost1.example.com {openssh_key}\n"
            ),
        );

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();

        let ca_entry = manager
            .entries
            .values()
            .find(|entry| {
                entry.host == "*.example.com"
                    && entry.marker == Some(KnownHostMarker::CertAuthority)
            })
            .unwrap();
        assert_eq!(ca_entry.marker, Some(KnownHostMarker::CertAuthority));
        assert!(ca_entry.aliases.is_empty());

        assert_eq!(
            manager.check_host_key("host1.example.com", 22, &key, true),
            HostKeyCheckResult::Trust
        );
    }

    #[test]
    fn merge_openssh_on_connect_missing_file_is_noop() {
        // Given: merge enabled and a missing OpenSSH file
        // When: merge_openssh_on_connect is called
        // Then: zero is returned without error
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let mut manager = KnownHostsManager::load(&path).unwrap();
        let config = AppConfig {
            openssh_known_hosts_path: dir.path().join("missing_known_hosts"),
            merge_openssh_known_hosts_on_connect: true,
            ..AppConfig::default()
        };

        let merged = manager.merge_openssh_on_connect(&config).unwrap();
        assert_eq!(merged.merged, 0);
        assert_eq!(merged.skipped, 0);
    }

    #[test]
    fn merge_openssh_on_connect_disabled_skips_import() {
        // Given: merge disabled and an existing OpenSSH file
        // When: merge_openssh_on_connect is called
        // Then: zero is returned and nothing is imported
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();
        let openssh_path = dir.path().join("known_hosts");
        write_test_file_mode_0600(&openssh_path, format!("example.com {openssh_key}\n"));

        let mut manager = KnownHostsManager::load(&path).unwrap();
        let config = AppConfig {
            known_hosts_path: path.clone(),
            openssh_known_hosts_path: openssh_path,
            merge_openssh_known_hosts_on_connect: false,
            ..AppConfig::default()
        };

        let merged = manager.merge_openssh_on_connect(&config).unwrap();
        assert_eq!(merged.merged, 0);
        assert_eq!(
            manager.check_host_key("example.com", 22, &key, false),
            HostKeyCheckResult::Unknown
        );
    }

    #[test]
    fn revoked_hashed_entry_rejects_matching_key() {
        // Given: a revoked hashed OpenSSH entry
        // When: check_host_key matches host and fingerprint
        // Then: Reject is returned
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();
        let host = "revoked-hashed.example.com";
        let salt = b"revoked-salt!!!!";
        let hash = openssh_hostname_hash(salt, host, 22);
        let openssh_path = dir.path().join("known_hosts");
        let salt_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, salt);
        let hash_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, hash);
        write_test_file_mode_0600(
            &openssh_path,
            format!("@revoked |1|{salt_b64}|{hash_b64} {openssh_key}\n"),
        );

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();

        assert_eq!(
            manager.check_host_key(host, 22, &key, false),
            HostKeyCheckResult::Reject
        );
    }

    #[test]
    fn merge_openssh_on_connect_imports_plain_entries() {
        // Given: merge enabled and a plain OpenSSH entry
        // When: merge_openssh_on_connect is called
        // Then: the host is trusted without manual import
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();

        write_test_file_mode_0600(&openssh_path, format!("example.com {openssh_key}\n"));

        let mut manager = KnownHostsManager::load(&json_path).unwrap();
        let config = AppConfig {
            openssh_known_hosts_path: openssh_path,
            merge_openssh_known_hosts_on_connect: true,
            ..AppConfig::default()
        };

        let merged = manager.merge_openssh_on_connect(&config).unwrap();
        assert_eq!(merged.merged, 1);
        assert_eq!(
            manager.check_host_key("example.com", 22, &key, false),
            HostKeyCheckResult::Trust
        );
    }

    #[test]
    fn accept_host_key_replaces_mismatched_fingerprint() {
        // Given: a trusted host with an old key
        // When: accept_host_key is called with a new key for the same host
        // Then: the new fingerprint is trusted
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let first = test_public_key();
        let second = test_public_key();

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.accept_host_key("example.com", 22, &first).unwrap();
        manager.accept_host_key("example.com", 22, &second).unwrap();

        assert_eq!(
            manager.check_host_key("example.com", 22, &second, false),
            HostKeyCheckResult::Trust
        );
        match manager.check_host_key("example.com", 22, &first, false) {
            HostKeyCheckResult::Mismatch { .. } => {}
            other => panic!("expected mismatch, got {other:?}"),
        }
    }

    #[test]
    fn accept_persist_failure_preserves_latest_committed_snapshot() {
        // Cover canonical/alias detachment, alias merging, and new entries.
        for (host, same_key) in [
            ("example.com", false),
            ("alias.example.com", false),
            ("another.example.com", true),
            ("new.example.com", false),
        ] {
            let dir = tempdir().unwrap();
            let path = dir.path().join("known_hosts.json");
            let export_path = dir.path().join("exported_known_hosts");
            let old_key = test_public_key();
            let new_key = test_other_public_key();
            let accepted_key = if same_key { &old_key } else { &new_key };

            // This manager is deliberately stale: rollback must retain the
            // locked reload, not the empty state from before the update.
            let mut manager = KnownHostsManager::load(&path).unwrap();
            let mut writer = KnownHostsManager::load(&path).unwrap();
            writer.accept_host_key("example.com", 22, &old_key).unwrap();
            writer
                .accept_host_key("alias.example.com", 22, &old_key)
                .unwrap();
            let before_entries = writer.entries();
            let before_disk = fs::read(&path).unwrap();
            writer.export_openssh(&export_path).unwrap();
            let before_export = fs::read(&export_path).unwrap();

            let err = manager
                .accept_host_key_with_persist(host, 22, accepted_key, |staged| {
                    // Fail only after the requested trust change was staged.
                    assert_ne!(staged.entries(), before_entries);
                    assert_eq!(
                        staged.check_host_key(host, 22, accepted_key, true),
                        HostKeyCheckResult::Trust
                    );
                    Err(SecurityError::KnownHostsWriteFailed {
                        path: staged.path.display().to_string(),
                        message: "injected persistence failure".to_string(),
                    })
                })
                .unwrap_err();
            match err {
                SecurityError::KnownHostsWriteFailed {
                    path: failed_path,
                    message,
                } => {
                    assert_eq!(failed_path, path.display().to_string());
                    assert_eq!(message, "injected persistence failure");
                }
                other => panic!("expected persistence failure, got {other:?}"),
            }

            assert_eq!(manager.entries(), before_entries);
            assert_eq!(manager.status(), KnownHostsStatus::Available);
            assert_eq!(fs::read(&path).unwrap(), before_disk);
            assert_eq!(
                KnownHostsManager::load(&path).unwrap().entries(),
                before_entries
            );
            for trusted_host in ["example.com", "alias.example.com"] {
                for strict_mode in [false, true] {
                    assert_eq!(
                        manager.check_host_key(trusted_host, 22, &old_key, strict_mode),
                        HostKeyCheckResult::Trust
                    );
                    assert_eq!(
                        manager.check_host_key(trusted_host, 22, &new_key, strict_mode),
                        HostKeyCheckResult::Mismatch {
                            expected_fingerprint: fingerprint_sha256(&old_key),
                            actual_fingerprint: fingerprint_sha256(&new_key),
                        }
                    );
                }
            }
            if host != "example.com" && host != "alias.example.com" {
                assert_eq!(
                    manager.check_host_key(host, 22, accepted_key, true),
                    HostKeyCheckResult::Unknown
                );
            }
            manager.export_openssh(&export_path).unwrap();
            assert_eq!(fs::read(&export_path).unwrap(), before_export);

            // A subsequent successful acceptance must still commit normally.
            manager.accept_host_key(host, 22, accepted_key).unwrap();
            let reloaded = KnownHostsManager::load(&path).unwrap();
            assert_ne!(manager.entries(), before_entries);
            assert_eq!(manager.entries(), reloaded.entries());
            assert_eq!(
                reloaded.check_host_key(host, 22, accepted_key, true),
                HostKeyCheckResult::Trust
            );
            for other_host in ["example.com", "alias.example.com"] {
                if other_host != host {
                    assert_eq!(
                        reloaded.check_host_key(other_host, 22, &old_key, true),
                        HostKeyCheckResult::Trust
                    );
                }
            }
        }
    }

    #[test]
    fn accept_same_key_does_not_require_persistence() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();
        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.accept_host_key("example.com", 22, &key).unwrap();
        let before_entries = manager.entries();
        let before_disk = fs::read(&path).unwrap();

        manager
            .accept_host_key_with_persist("example.com", 22, &key, |_| {
                panic!("idempotent acceptance must not attempt a write")
            })
            .unwrap();
        assert_eq!(manager.entries(), before_entries);
        assert_eq!(fs::read(&path).unwrap(), before_disk);
    }

    #[test]
    fn accept_changed_key_detaches_only_accepted_host_from_aliases() {
        // Given: example.com and 203.0.113.1 share one entry (same old key)
        // When: the user accepts a NEW key for example.com
        // Then: only example.com trusts the new key; 203.0.113.1 keeps the old
        //       key (Mismatch with new key, Trust with old key)
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let old_key = test_public_key();
        let new_key = test_public_key();

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager
            .accept_host_key("example.com", 22, &old_key)
            .unwrap();
        manager
            .accept_host_key("203.0.113.1", 22, &old_key)
            .unwrap();

        // Sanity: both share one entry as an alias pair.
        let entry = manager.find_entry("example.com", 22).unwrap();
        assert_eq!(entry.aliases.len(), 1);

        manager
            .accept_host_key("example.com", 22, &new_key)
            .unwrap();

        // example.com now trusts the new key only.
        assert_eq!(
            manager.check_host_key("example.com", 22, &new_key, false),
            HostKeyCheckResult::Trust
        );
        match manager.check_host_key("example.com", 22, &old_key, false) {
            HostKeyCheckResult::Mismatch { .. } => {}
            other => panic!("expected mismatch, got {other:?}"),
        }

        // 203.0.113.1 still trusts the old key, and warns on the new key.
        assert_eq!(
            manager.check_host_key("203.0.113.1", 22, &old_key, false),
            HostKeyCheckResult::Trust
        );
        match manager.check_host_key("203.0.113.1", 22, &new_key, false) {
            HostKeyCheckResult::Mismatch { .. } => {}
            other => panic!("expected mismatch, got {other:?}"),
        }
    }

    #[test]
    fn accept_changed_key_on_alias_preserves_canonical_entry() {
        // Given: example.com (canonical) and 203.0.113.1 (alias) share old key
        // When: the user accepts a NEW key for the ALIAS 203.0.113.1
        // Then: 203.0.113.1 gets a dedicated new-key entry; example.com keeps old key
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let old_key = test_public_key();
        let new_key = test_public_key();

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager
            .accept_host_key("example.com", 22, &old_key)
            .unwrap();
        manager
            .accept_host_key("203.0.113.1", 22, &old_key)
            .unwrap();

        manager
            .accept_host_key("203.0.113.1", 22, &new_key)
            .unwrap();

        assert_eq!(
            manager.check_host_key("203.0.113.1", 22, &new_key, false),
            HostKeyCheckResult::Trust
        );
        assert_eq!(
            manager.check_host_key("example.com", 22, &old_key, false),
            HostKeyCheckResult::Trust
        );
        match manager.check_host_key("203.0.113.1", 22, &old_key, false) {
            HostKeyCheckResult::Mismatch { .. } => {}
            other => panic!("expected mismatch, got {other:?}"),
        }
    }

    #[test]
    fn accept_changed_key_with_no_remaining_aliases_drops_old_entry() {
        // Given: a single-host entry with the old key (no aliases)
        // When: a new key is accepted for it
        // Then: only the new-key entry remains and is trusted after reload
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let old_key = test_public_key();
        let new_key = test_public_key();

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager
            .accept_host_key("example.com", 22, &old_key)
            .unwrap();
        manager
            .accept_host_key("example.com", 22, &new_key)
            .unwrap();

        assert_eq!(
            manager.check_host_key("example.com", 22, &new_key, false),
            HostKeyCheckResult::Trust
        );
        // The old entry covered only example.com and must be gone (issue #839 F16).
        assert_eq!(manager.entries().len(), 1);
        assert!(manager.find_entry("example.com", 22).is_some());
        assert!(matches!(
            manager.check_host_key("example.com", 22, &old_key, false),
            HostKeyCheckResult::Mismatch { .. }
        ));

        let reloaded = KnownHostsManager::load(&path).unwrap();
        assert_eq!(reloaded.entries().len(), 1);
        assert_eq!(
            reloaded.check_host_key("example.com", 22, &new_key, false),
            HostKeyCheckResult::Trust
        );
        assert!(matches!(
            reloaded.check_host_key("example.com", 22, &old_key, false),
            HostKeyCheckResult::Mismatch { .. }
        ));
    }

    #[test]
    fn accept_same_key_is_idempotent_and_keeps_aliases() {
        // Given: example.com + 203.0.113.1 share one entry (same key)
        // When: the same key is accepted again for example.com
        // Then: nothing changes; both hosts keep trusting the key
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.accept_host_key("example.com", 22, &key).unwrap();
        manager.accept_host_key("203.0.113.1", 22, &key).unwrap();

        manager.accept_host_key("example.com", 22, &key).unwrap();

        assert_eq!(
            manager.check_host_key("example.com", 22, &key, false),
            HostKeyCheckResult::Trust
        );
        assert_eq!(
            manager.check_host_key("203.0.113.1", 22, &key, false),
            HostKeyCheckResult::Trust
        );
        let entry = manager.find_entry("example.com", 22).unwrap();
        assert_eq!(entry.aliases.len(), 1);
    }

    #[test]
    fn accept_changed_key_on_canonical_keeps_multiple_aliases() {
        // Given: example.com (canonical) with aliases 203.0.113.1 and
        //        example.internal, all sharing the old key
        // When: the user accepts a NEW key for the canonical example.com
        // Then: example.com alone trusts the new key; both aliases keep the
        //       old key and are not silently removed
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let old_key = test_public_key();
        let new_key = test_public_key();

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager
            .accept_host_key("example.com", 22, &old_key)
            .unwrap();
        manager
            .accept_host_key("203.0.113.1", 22, &old_key)
            .unwrap();
        manager
            .accept_host_key("example.internal", 22, &old_key)
            .unwrap();

        assert_eq!(
            manager.find_entry("example.com", 22).unwrap().aliases.len(),
            2
        );

        manager
            .accept_host_key("example.com", 22, &new_key)
            .unwrap();

        assert_eq!(
            manager.check_host_key("example.com", 22, &new_key, false),
            HostKeyCheckResult::Trust
        );
        for alias in ["203.0.113.1", "example.internal"] {
            assert_eq!(
                manager.check_host_key(alias, 22, &old_key, false),
                HostKeyCheckResult::Trust,
                "{alias} should keep trusting the old key"
            );
            match manager.check_host_key(alias, 22, &new_key, false) {
                HostKeyCheckResult::Mismatch { .. } => {}
                other => panic!("expected mismatch for {alias}, got {other:?}"),
            }
        }

        // Both aliases are still attached to one old-key entry after reload.
        let reloaded = KnownHostsManager::load(&path).unwrap();
        assert_eq!(
            reloaded
                .find_entry("203.0.113.1", 22)
                .unwrap()
                .aliases
                .len(),
            1
        );
        assert_eq!(
            reloaded
                .find_entry("example.internal", 22)
                .unwrap()
                .aliases
                .len(),
            1
        );
    }

    #[test]
    fn accept_changed_key_on_alias_keeps_other_aliases() {
        // Given: example.com (canonical) with aliases 203.0.113.1 and
        //        example.internal, all sharing the old key
        // When: the user accepts a NEW key for the alias 203.0.113.1
        // Then: example.com and example.internal keep the old key as one entry
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let old_key = test_public_key();
        let new_key = test_public_key();

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager
            .accept_host_key("example.com", 22, &old_key)
            .unwrap();
        manager
            .accept_host_key("203.0.113.1", 22, &old_key)
            .unwrap();
        manager
            .accept_host_key("example.internal", 22, &old_key)
            .unwrap();

        manager
            .accept_host_key("203.0.113.1", 22, &new_key)
            .unwrap();

        assert_eq!(
            manager.check_host_key("203.0.113.1", 22, &new_key, false),
            HostKeyCheckResult::Trust
        );
        for host in ["example.com", "example.internal"] {
            assert_eq!(
                manager.check_host_key(host, 22, &old_key, false),
                HostKeyCheckResult::Trust,
                "{host} should keep trusting the old key"
            );
            match manager.check_host_key(host, 22, &new_key, false) {
                HostKeyCheckResult::Mismatch { .. } => {}
                other => panic!("expected mismatch for {host}, got {other:?}"),
            }
        }

        // example.com (promoted or kept canonical) still carries example.internal.
        let entry = manager.find_entry("example.com", 22).unwrap();
        assert!(entry
            .aliases
            .iter()
            .any(|alias| alias.host == "example.internal" && alias.port == 22));
    }

    #[test]
    fn accept_changed_key_preserves_excluded_aliases() {
        // Given: an entry with a trusted alias and an excluded host, and the
        //        key for the canonical host changes
        // When: the user accepts the NEW key for the canonical host
        // Then: the accepted host is not left excluded, and the remaining
        //       exclusions stay attached to the old-key entry that the other
        //       hosts still trust
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let old_key = test_public_key();
        let new_key = test_public_key();
        let openssh_key = old_key.to_openssh().unwrap();

        // @cert-authority would prevent find_trusted_entry; build the entry via
        // import of a pattern with a negated exclusion instead.
        let openssh_path = dir.path().join("known_hosts");
        write_test_file_mode_0600(
            &openssh_path,
            format!("example.com,old.example.com,!203.0.113.1 {openssh_key}\n"),
        );

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();

        // Sanity: the excluded alias is not trusted even though it shares the
        // same fingerprint (same key as example.com).
        assert_eq!(
            manager.check_host_key("203.0.113.1", 22, &old_key, false),
            HostKeyCheckResult::Unknown
        );

        manager
            .accept_host_key("example.com", 22, &new_key)
            .unwrap();

        // The accepted host trusts the new key and is not excluded.
        assert_eq!(
            manager.check_host_key("example.com", 22, &new_key, false),
            HostKeyCheckResult::Trust
        );
        assert_eq!(
            manager.check_host_key("old.example.com", 22, &old_key, false),
            HostKeyCheckResult::Trust
        );
        // The remaining exclusion still applies to the old key (203.0.113.1 is
        // not trusted via the old-key entry).
        match manager.check_host_key("203.0.113.1", 22, &old_key, false) {
            HostKeyCheckResult::Unknown => {}
            other => panic!("expected unknown for excluded alias, got {other:?}"),
        }
    }

    #[test]
    fn accept_changed_key_fails_closed_when_only_exclusions_would_remain() {
        // Given: a canonical host with an exclusion but no trusted alias that
        // can carry the old key and its negative rule after a split.
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        let old_key = test_public_key();
        let new_key = test_public_key();
        let openssh_key = old_key.to_openssh().unwrap();
        write_test_file_mode_0600(
            &openssh_path,
            format!("example.com,!203.0.113.1 {openssh_key}\n"),
        );

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();

        // When: replacing the canonical key would otherwise discard the only
        // stored copy of the exclusion.
        let err = manager
            .accept_host_key("example.com", 22, &new_key)
            .expect_err("the exclusion must not be silently dropped");

        // Then: the operation is rejected and the original policy is intact.
        assert!(matches!(err, SecurityError::KnownHostsWriteFailed { .. }));
        assert_eq!(
            manager.check_host_key("example.com", 22, &old_key, false),
            HostKeyCheckResult::Trust
        );
        assert_eq!(
            manager.check_host_key("example.com", 22, &new_key, false),
            HostKeyCheckResult::Mismatch {
                expected_fingerprint: fingerprint_sha256(&old_key),
                actual_fingerprint: fingerprint_sha256(&new_key),
            }
        );
        let reloaded = KnownHostsManager::load(&path).unwrap();
        assert_eq!(
            reloaded
                .find_entry("example.com", 22)
                .unwrap()
                .excluded_aliases,
            vec![HostAlias {
                host: "203.0.113.1".to_string(),
                port: 22,
            }]
        );
    }

    #[test]
    fn accept_changed_key_skips_excluded_alias_when_promoting() {
        // Given: an entry whose aliases include both a trusted host and the
        //        same host listed as an exclusion
        // When: the canonical host's key changes and an alias is promoted
        // Then: the excluded alias is never promoted into self-exclusion
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        let old_key = test_public_key();
        let new_key = test_public_key();
        let openssh_key = old_key.to_openssh().unwrap();
        write_test_file_mode_0600(
            &openssh_path,
            format!("example.com,old.example.com,bad.example.com,!bad.example.com {openssh_key}\n"),
        );

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();
        manager
            .accept_host_key("example.com", 22, &new_key)
            .unwrap();

        // Then: the next trusted alias keeps the old key and the exclusion
        //       still applies to the host it names.
        assert_eq!(
            manager.check_host_key("example.com", 22, &new_key, false),
            HostKeyCheckResult::Trust
        );
        assert_eq!(
            manager.check_host_key("old.example.com", 22, &old_key, false),
            HostKeyCheckResult::Trust
        );
        match manager.check_host_key("bad.example.com", 22, &old_key, false) {
            HostKeyCheckResult::Unknown => {}
            other => panic!("expected unknown for excluded alias, got {other:?}"),
        }

        let entry = manager.find_entry("old.example.com", 22).unwrap();
        assert_eq!(entry.host, "old.example.com");
        assert!(entry
            .excluded_aliases
            .iter()
            .any(|alias| alias.host == "bad.example.com" && alias.port == 22));
    }

    #[test]
    fn accept_changed_key_fails_closed_when_only_alias_is_excluded() {
        // Given: the only remaining alias is also stored as an exclusion
        // When: the canonical host's key changes
        // Then: promotion fails closed instead of creating self-exclusion
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        let old_key = test_public_key();
        let new_key = test_public_key();
        let openssh_key = old_key.to_openssh().unwrap();
        write_test_file_mode_0600(
            &openssh_path,
            format!("example.com,bad.example.com,!bad.example.com {openssh_key}\n"),
        );

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();

        let before_entries = manager.entries();
        let before_disk = fs::read(&path).unwrap();
        let err = manager
            .accept_host_key("example.com", 22, &new_key)
            .expect_err("an excluded alias must not be promoted");
        assert_eq!(manager.entries(), before_entries);
        assert_eq!(fs::read(&path).unwrap(), before_disk);
        assert!(matches!(err, SecurityError::KnownHostsWriteFailed { .. }));
        assert_eq!(
            manager.check_host_key("example.com", 22, &old_key, false),
            HostKeyCheckResult::Trust
        );
        assert_eq!(
            manager.check_host_key("bad.example.com", 22, &old_key, false),
            HostKeyCheckResult::Unknown
        );
    }

    #[test]
    fn accept_host_key_does_not_drop_revoked_marker() {
        // Given: a @revoked entry for a host
        // When: the same key is (re)accepted for that host
        // Then: the marker survives accept_host_key and the key stays rejected
        //       (fail-closed: the store never silently loses @revoked semantics)
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();
        let openssh_path = dir.path().join("known_hosts");
        write_test_file_mode_0600(
            &openssh_path,
            format!("@revoked example.com {openssh_key}\n"),
        );

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();

        let entry = manager.find_entry("example.com", 22).unwrap();
        assert_eq!(entry.marker, Some(KnownHostMarker::Revoked));

        manager.accept_host_key("example.com", 22, &key).unwrap();

        let entry = manager.find_entry("example.com", 22).unwrap();
        assert_eq!(entry.marker, Some(KnownHostMarker::Revoked));
        assert_eq!(
            manager.check_host_key("example.com", 22, &key, false),
            HostKeyCheckResult::Reject
        );
    }

    #[test]
    fn accept_different_key_cannot_overwrite_revoked_entry() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        let revoked_key = test_public_key();
        let replacement_key = test_public_key();
        write_test_file_mode_0600(
            &openssh_path,
            format!(
                "@revoked example.com {}\n",
                revoked_key.to_openssh().unwrap()
            ),
        );

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();

        let err = manager
            .accept_host_key("example.com", 22, &replacement_key)
            .expect_err("a revoked policy row must not be overwritten");

        assert!(matches!(err, SecurityError::KnownHostsWriteFailed { .. }));
        assert_eq!(
            manager.check_host_key("example.com", 22, &revoked_key, false),
            HostKeyCheckResult::Reject
        );
        assert_eq!(
            manager.check_host_key("example.com", 22, &replacement_key, false),
            HostKeyCheckResult::Unknown
        );
        let reloaded = KnownHostsManager::load(&path).unwrap();
        let entry = reloaded.find_entry("example.com", 22).unwrap();
        assert_eq!(entry.marker, Some(KnownHostMarker::Revoked));
        assert!(fingerprints_match(
            &entry.fingerprint_sha256,
            &fingerprint_sha256(&revoked_key)
        ));
    }

    #[test]
    fn accept_different_key_cannot_overwrite_cert_authority_entry() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        let ca_key = test_public_key();
        let replacement_key = test_public_key();
        write_test_file_mode_0600(
            &openssh_path,
            format!(
                "@cert-authority example.com {}\n",
                ca_key.to_openssh().unwrap()
            ),
        );

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();

        manager
            .accept_host_key("example.com", 22, &replacement_key)
            .expect_err("a certificate-authority row must not be overwritten");

        let entry = manager.find_entry("example.com", 22).unwrap();
        assert_eq!(entry.marker, Some(KnownHostMarker::CertAuthority));
        assert!(fingerprints_match(
            &entry.fingerprint_sha256,
            &fingerprint_sha256(&ca_key)
        ));
    }

    #[test]
    fn strict_mode_rejects_fingerprint_alias_without_exact_host() {
        // Given: a trusted host and strict mode enabled
        // When: the same key is presented under a different hostname
        // Then: Unknown is returned instead of fingerprint alias trust
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.accept_host_key("example.com", 22, &key).unwrap();

        assert_eq!(
            manager.check_host_key("203.0.113.1", 22, &key, false),
            HostKeyCheckResult::Trust
        );
        assert_eq!(
            manager.check_host_key("203.0.113.1", 22, &key, true),
            HostKeyCheckResult::Unknown
        );
    }

    #[test]
    fn merge_openssh_on_connect_skips_unparseable_lines_and_continues() {
        // Given: merge enabled, an OpenSSH file with one unparseable line
        //        plus one valid line
        // When: merge_openssh_on_connect is called
        // Then: the valid line is imported, the bad line is counted as skipped,
        //       and no error is returned
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();
        let openssh_path = dir.path().join("known_hosts");
        write_test_file_mode_0600(
            &openssh_path,
            format!("bad.line ssh-ed25519 AAAA\nexample.com {openssh_key}\n"),
        );

        let mut manager = KnownHostsManager::load(&path).unwrap();
        let config = AppConfig {
            openssh_known_hosts_path: openssh_path.clone(),
            merge_openssh_known_hosts_on_connect: true,
            fail_connect_on_openssh_merge_error: true,
            ..AppConfig::default()
        };

        let summary = manager.merge_openssh_on_connect(&config).unwrap();
        assert_eq!(summary.merged, 1);
        assert_eq!(summary.skipped, 1);
        assert_eq!(
            manager.check_host_key("example.com", 22, &key, false),
            HostKeyCheckResult::Trust
        );
        // The skipped line must not have created an entry for the unparseable host.
        assert!(manager.find_entry("bad.line", 22).is_none());
    }

    #[test]
    fn merge_openssh_on_connect_imports_tab_separated_entries() {
        // Given: merge enabled and an OpenSSH line separated with tabs, which
        //        OpenSSH accepts as whitespace
        // When: merge_openssh_on_connect is called
        // Then: the entry is imported instead of being counted as malformed
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();
        let openssh_path = dir.path().join("known_hosts");
        write_test_file_mode_0600(&openssh_path, format!("example.com\t{openssh_key}\n"));

        let mut manager = KnownHostsManager::load(&path).unwrap();
        let config = AppConfig {
            openssh_known_hosts_path: openssh_path.clone(),
            merge_openssh_known_hosts_on_connect: true,
            fail_connect_on_openssh_merge_error: true,
            ..AppConfig::default()
        };

        let summary = manager.merge_openssh_on_connect(&config).unwrap();
        assert_eq!(summary.merged, 1);
        assert_eq!(summary.skipped, 0);
        assert_eq!(
            manager.check_host_key("example.com", 22, &key, false),
            HostKeyCheckResult::Trust
        );
    }

    #[test]
    fn merge_openssh_on_connect_unparseable_only_file_skips_all_but_succeeds() {
        // Given: merge enabled and a file whose only line is unparseable
        // When: merge_openssh_on_connect is called with abort-on-failure enabled
        // Then: the line is skipped and no error is returned (line-level tolerance)
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        write_test_file_mode_0600(&openssh_path, "this is not a valid known_hosts line\n");

        let mut manager = KnownHostsManager::load(&path).unwrap();
        let config = AppConfig {
            openssh_known_hosts_path: openssh_path,
            merge_openssh_known_hosts_on_connect: true,
            fail_connect_on_openssh_merge_error: true,
            ..AppConfig::default()
        };

        let summary = manager.merge_openssh_on_connect(&config).unwrap();
        assert_eq!(summary.merged, 0);
        assert_eq!(summary.skipped, 1);
    }

    #[test]
    fn import_openssh_empty_file_imports_nothing() {
        // Given: an empty OpenSSH known_hosts file
        // When: it is imported
        // Then: the summary is empty (merged == 0, skipped == 0)
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        write_test_file_mode_0600(&openssh_path, "");

        let mut manager = KnownHostsManager::load(&json_path).unwrap();
        let summary = manager.import_openssh(&openssh_path).unwrap();
        assert_eq!(summary.merged, 0);
        assert_eq!(summary.skipped, 0);
        assert!(summary.is_empty());
    }

    #[test]
    fn import_openssh_comment_only_file_is_not_skipped() {
        // Given: a known_hosts file with only comment lines
        // When: it is imported
        // Then: comments are not counted as skipped or merged
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        write_test_file_mode_0600(&openssh_path, "# comment line 1\n# another comment\n");

        let mut manager = KnownHostsManager::load(&json_path).unwrap();
        let summary = manager.import_openssh(&openssh_path).unwrap();
        assert_eq!(summary.merged, 0);
        assert_eq!(summary.skipped, 0);
        assert!(summary.is_empty());
    }

    #[test]
    fn import_openssh_blank_line_file_is_not_skipped() {
        // Given: a known_hosts file with only blank lines
        // When: it is imported
        // Then: blank lines are not counted as skipped or merged
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        write_test_file_mode_0600(&openssh_path, "\n\n\n");

        let mut manager = KnownHostsManager::load(&json_path).unwrap();
        let summary = manager.import_openssh(&openssh_path).unwrap();
        assert_eq!(summary.merged, 0);
        assert_eq!(summary.skipped, 0);
        assert!(summary.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn merge_openssh_on_connect_file_level_failure_aborts_when_configured() {
        // Given: merge enabled, a file with insecure (world-writable) permissions,
        //        and abort-on-failure config
        // When: merge_openssh_on_connect is called
        // Then: the file-level read error is returned (fail_connect applies at file level)
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();
        let openssh_path = dir.path().join("known_hosts");
        fs::write(&openssh_path, format!("example.com {openssh_key}\n")).unwrap();
        set_test_file_mode(&openssh_path, 0o666);

        let mut manager = KnownHostsManager::load(&path).unwrap();
        let config = AppConfig {
            openssh_known_hosts_path: openssh_path,
            merge_openssh_known_hosts_on_connect: true,
            fail_connect_on_openssh_merge_error: true,
            ..AppConfig::default()
        };

        let err = manager.merge_openssh_on_connect(&config).unwrap_err();
        assert!(matches!(err, SecurityError::KnownHostsReadFailed { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn merge_openssh_on_connect_file_level_failure_skips_when_not_configured() {
        // Given: merge enabled, a file with insecure permissions, and abort disabled
        // When: merge_openssh_on_connect is called
        // Then: no error is returned (the empty summary) so connection can continue
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();
        let openssh_path = dir.path().join("known_hosts");
        fs::write(&openssh_path, format!("example.com {openssh_key}\n")).unwrap();
        set_test_file_mode(&openssh_path, 0o666);

        let mut manager = KnownHostsManager::load(&path).unwrap();
        let config = AppConfig {
            openssh_known_hosts_path: openssh_path,
            merge_openssh_known_hosts_on_connect: true,
            fail_connect_on_openssh_merge_error: false,
            ..AppConfig::default()
        };

        let summary = manager.merge_openssh_on_connect(&config).unwrap();
        assert_eq!(summary.merged, 0);
    }

    #[cfg(unix)]
    #[test]
    fn written_file_has_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.accept_host_key("localhost", 22, &key).unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Issue #744: the parent directory already existed (tempdir), so its
        // permissions must not be modified by the save path.
        let parent_mode = fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_ne!(parent_mode, 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn write_file_mode_0600_does_not_modify_symlink_target() {
        // Given: the destination path is a symlink to a secret file
        // When: write_file_mode_0600 persists new contents
        // Then: the symlink target is not truncated or overwritten
        let dir = tempdir().unwrap();
        let secret = dir.path().join("secret.txt");
        fs::write(&secret, b"untouched").unwrap();
        let path = dir.path().join("known_hosts.json");
        std::os::unix::fs::symlink(&secret, &path).unwrap();

        write_file_mode_0600(&path, br#"{"entries":[],"hashed_entries":[]}"#).unwrap();

        assert_eq!(fs::read(&secret).unwrap(), b"untouched");
        assert!(!path.is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn load_accepts_read_only_0400_permissions() {
        // Given: a store file with mode 0400 and correct owner
        // When: load is called
        // Then: the store loads successfully
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        write_test_file_mode_0600(&path, r#"{"entries":[],"hashed_entries":[]}"#);
        set_test_file_mode(&path, 0o400);

        let manager = KnownHostsManager::load(&path).unwrap();
        assert_eq!(
            manager.check_host_key("localhost", 22, &test_public_key(), false),
            HostKeyCheckResult::Unknown
        );
    }

    #[cfg(unix)]
    #[test]
    fn load_rejects_insecure_permissions_0664() {
        // Given: a store file with group-readable permissions
        // When: load is called
        // Then: KnownHostsReadFailed is returned
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        write_test_file_mode_0600(&path, r#"{"entries":[],"hashed_entries":[]}"#);
        set_test_file_mode(&path, 0o664);

        let err = KnownHostsManager::load(&path).unwrap_err();
        assert!(matches!(err, SecurityError::KnownHostsReadFailed { .. }));
        if let SecurityError::KnownHostsReadFailed { message, .. } = err {
            assert!(message.contains("insecure permissions"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn load_rejects_insecure_permissions_0666() {
        // Given: a world-writable store file
        // When: load is called
        // Then: KnownHostsReadFailed is returned
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        write_test_file_mode_0600(&path, r#"{"entries":[],"hashed_entries":[]}"#);
        set_test_file_mode(&path, 0o666);

        let err = KnownHostsManager::load(&path).unwrap_err();
        assert!(matches!(err, SecurityError::KnownHostsReadFailed { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn load_rejects_symlink_to_valid_file() {
        // Given: the store path is a symlink to a valid store file
        // When: load is called
        // Then: KnownHostsReadFailed is returned
        let dir = tempdir().unwrap();
        let secret = dir.path().join("secret.json");
        write_test_file_mode_0600(&secret, r#"{"entries":[],"hashed_entries":[]}"#);
        let path = dir.path().join("known_hosts.json");
        std::os::unix::fs::symlink(&secret, &path).unwrap();

        let err = KnownHostsManager::load(&path).unwrap_err();
        assert!(matches!(err, SecurityError::KnownHostsReadFailed { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn import_openssh_accepts_0644_permissions() {
        // Given: an OpenSSH known_hosts file with standard 0644 permissions
        // When: import_openssh is called
        // Then: the entry is merged successfully
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();
        fs::write(&openssh_path, format!("example.com {openssh_key}\n")).unwrap();
        set_test_file_mode(&openssh_path, 0o644);

        let mut manager = KnownHostsManager::load(&json_path).unwrap();
        let summary = manager.import_openssh(&openssh_path).unwrap();
        assert_eq!(summary.merged, 1);
        assert_eq!(
            manager.check_host_key("example.com", 22, &key, false),
            HostKeyCheckResult::Trust
        );
    }

    #[cfg(unix)]
    #[test]
    fn import_openssh_rejects_world_writable_permissions() {
        // Given: an OpenSSH known_hosts file with mode 0666
        // When: import_openssh is called
        // Then: KnownHostsReadFailed is returned
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();
        fs::write(&openssh_path, format!("example.com {openssh_key}\n")).unwrap();
        set_test_file_mode(&openssh_path, 0o666);

        let mut manager = KnownHostsManager::load(&json_path).unwrap();
        let err = manager.import_openssh(&openssh_path).unwrap_err();
        assert!(matches!(err, SecurityError::KnownHostsReadFailed { .. }));
        if let SecurityError::KnownHostsReadFailed { message, .. } = err {
            assert!(message.contains("group/other write"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn import_openssh_rejects_group_writable_permissions() {
        // Given: an OpenSSH known_hosts file with mode 0664
        // When: import_openssh is called
        // Then: KnownHostsReadFailed is returned
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();
        fs::write(&openssh_path, format!("example.com {openssh_key}\n")).unwrap();
        set_test_file_mode(&openssh_path, 0o664);

        let mut manager = KnownHostsManager::load(&json_path).unwrap();
        let err = manager.import_openssh(&openssh_path).unwrap_err();
        assert!(matches!(err, SecurityError::KnownHostsReadFailed { .. }));
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires root/chown capability; run in a root-capable job with --ignored (issue #839 F38)"]
    fn load_rejects_file_with_wrong_owner_when_chown_available() {
        // Given: a store file owned by another uid (requires root to set up)
        // When: load is called
        // Then: KnownHostsReadFailed is returned
        assert_eq!(
            unsafe { libc::geteuid() },
            0,
            "this capability-gated test must run as root so chown is exercised rather than silently skipped"
        );

        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        write_test_file_mode_0600(&path, r#"{"entries":[],"hashed_entries":[]}"#);
        let target_uid = 1_u32;
        std::os::unix::fs::chown(&path, Some(target_uid), None).expect("chown failed");

        let err = KnownHostsManager::load(&path).unwrap_err();
        assert!(matches!(err, SecurityError::KnownHostsReadFailed { .. }));
        if let SecurityError::KnownHostsReadFailed { message, .. } = err {
            assert!(message.contains("owner uid"));
        }
    }

    #[test]
    fn persist_leaves_no_partial_files_after_success() {
        // Given: an empty known hosts store
        // When: accept_host_key persists the store
        // Then: no .dockbridge-*.partial files remain in the parent directory
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.accept_host_key("localhost", 22, &key).unwrap();

        let partials = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name())
            .filter(|name| {
                name.to_string_lossy().starts_with(".dockbridge-")
                    && name.to_string_lossy().ends_with(".partial")
            })
            .collect::<Vec<_>>();
        assert!(
            partials.is_empty(),
            "partial files left behind: {partials:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_exclusive_local_file_sync_rejects_symlink_path() {
        use std::io::ErrorKind;

        // Given: a symlink path for a partial file
        // When: open_exclusive_local_file_sync tries to create it
        // Then: AlreadyExists is returned without following the symlink
        let dir = tempdir().unwrap();
        let target = dir.path().join("target.txt");
        fs::write(&target, b"secret").unwrap();
        let link = dir.path().join(".dockbridge-link.partial");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = open_exclusive_local_file_sync(&link).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AlreadyExists);
    }

    #[test]
    fn fingerprints_match_handles_equal_and_unequal_strings() {
        assert!(fingerprints_match("SHA256:abc", "SHA256:abc"));
        assert!(!fingerprints_match("SHA256:abc", "SHA256:abd"));
        assert!(!fingerprints_match("SHA256:abc", "SHA256:ab"));
        assert!(fingerprints_match("", ""));
    }
    #[test]
    fn load_or_empty_keeps_operable_when_store_is_corrupt() {
        // Given: a store file with corrupt JSON
        // When: load_or_empty is used
        // Then: an empty operable manager is returned with Unavailable status
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        write_test_file_mode_0600(&path, "not valid json");

        let manager = KnownHostsManager::load_or_empty(&path);
        match manager.status() {
            KnownHostsStatus::Unavailable { reason } => {
                assert!(!reason.is_empty(), "expected a recovery reason");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
        // The app can still ask about hosts (all Unknown) without panicking.
        let result = manager.check_host_key("example.com", 22, &test_public_key(), false);
        assert!(matches!(result, HostKeyCheckResult::Unknown));
    }

    #[cfg(unix)]
    #[test]
    fn load_or_empty_reports_insecure_permissions() {
        // Given: a store file with insecure (0644) permissions
        // When: load_or_empty is used
        // Then: status reports Unavailable with a permission-related reason
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        write_test_file_mode_0600(&path, r#"{"entries":[],"hashed_entries":[]}"#);
        set_test_file_mode(&path, 0o644);

        let manager = KnownHostsManager::load_or_empty(&path);
        match manager.status() {
            KnownHostsStatus::Unavailable { reason } => {
                assert!(
                    reason.contains("insecure permissions"),
                    "unexpected reason: {reason}"
                );
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    #[test]
    fn remove_forgets_host_and_persists() {
        // Given: a trusted host
        // When: remove is called for it
        // Then: it is no longer trusted and the change is persisted
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.accept_host_key("example.com", 22, &key).unwrap();
        assert_eq!(
            manager.check_host_key("example.com", 22, &key, false),
            HostKeyCheckResult::Trust
        );

        assert!(manager.remove("example.com", 22).unwrap());
        assert_eq!(
            manager.check_host_key("example.com", 22, &key, false),
            HostKeyCheckResult::Unknown
        );

        let reloaded = KnownHostsManager::load(&path).unwrap();
        assert_eq!(
            reloaded.check_host_key("example.com", 22, &key, false),
            HostKeyCheckResult::Unknown
        );
    }

    #[test]
    fn locked_updates_preserve_entries_written_by_another_instance() {
        // Given: two KnownHostsManager instances sharing one store path
        // When: they accept keys for different hosts
        // Then: every update reloads under the sidecar lock and keeps both hosts
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key_a = test_public_key();
        let key_b = test_public_key();

        let mut manager_a = KnownHostsManager::load(&path).unwrap();
        let mut manager_b = KnownHostsManager::load(&path).unwrap();

        // Process A accepts host A first.
        manager_a
            .accept_host_key("alpha.example.com", 22, &key_a)
            .unwrap();

        // Process B has a stale view; accepting writes its entry too.
        manager_b
            .accept_host_key("beta.example.com", 22, &key_b)
            .unwrap();

        // Process A accepts another host and picks up B's entry under the lock.
        manager_a
            .accept_host_key("gamma.example.com", 22, &key_a)
            .unwrap();

        // All hosts must be trusted after the interleaving.
        let reloaded = KnownHostsManager::load(&path).unwrap();
        assert_eq!(
            reloaded.check_host_key("alpha.example.com", 22, &key_a, false),
            HostKeyCheckResult::Trust
        );
        assert_eq!(
            reloaded.check_host_key("beta.example.com", 22, &key_b, false),
            HostKeyCheckResult::Trust
        );
        assert_eq!(
            reloaded.check_host_key("gamma.example.com", 22, &key_a, false),
            HostKeyCheckResult::Trust
        );
    }

    #[test]
    fn locked_import_preserves_entries_written_by_another_instance() {
        // Given: a stale manager and an entry persisted by another manager
        // When: the stale manager imports an OpenSSH entry
        // Then: the import reloads under the lock and preserves both entries
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        let accepted_key = test_public_key();
        let imported_key = test_public_key();
        let imported_openssh = imported_key.to_openssh().unwrap();
        write_test_file_mode_0600(
            &openssh_path,
            format!("imported.example.com {imported_openssh}\n"),
        );

        let mut stale_manager = KnownHostsManager::load(&path).unwrap();
        let mut writer = KnownHostsManager::load(&path).unwrap();
        writer
            .accept_host_key("accepted.example.com", 22, &accepted_key)
            .unwrap();

        stale_manager.import_openssh(&openssh_path).unwrap();

        let reloaded = KnownHostsManager::load(&path).unwrap();
        assert_eq!(
            reloaded.check_host_key("accepted.example.com", 22, &accepted_key, false),
            HostKeyCheckResult::Trust
        );
        assert_eq!(
            reloaded.check_host_key("imported.example.com", 22, &imported_key, false),
            HostKeyCheckResult::Trust
        );
    }

    #[test]
    fn concurrent_locked_updates_preserve_all_writers_without_lost_entries() {
        // Issue #839 F39: exercise real concurrent writers synchronized by a
        // Barrier so flock serialization is tested under actual contention.
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let thread_count = 6usize;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(thread_count));
        let keys: Vec<_> = (0..thread_count).map(|_| test_public_key()).collect();

        let handles: Vec<_> = (0..thread_count)
            .map(|idx| {
                let path = path.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                let key = keys[idx].clone();
                std::thread::spawn(move || {
                    let mut manager = KnownHostsManager::load(&path).unwrap();
                    barrier.wait();
                    manager
                        .accept_host_key(&format!("host-{idx}.example.com"), 22, &key)
                        .unwrap();
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap();
        }

        let reloaded = KnownHostsManager::load(&path).unwrap();
        assert_eq!(reloaded.entries().len(), thread_count);
        for (idx, key) in keys.iter().enumerate() {
            assert_eq!(
                reloaded.check_host_key(&format!("host-{idx}.example.com"), 22, key, true),
                HostKeyCheckResult::Trust
            );
        }
    }

    #[test]
    fn import_openssh_matches_real_ssh_keygen_hashed_vectors_for_default_and_custom_ports() {
        // Issue #839 F36: independent vectors generated by real `ssh-keygen -H`
        // for `example.com` (port 22) and `[example.com]:2222` (port 2222),
        // without calling production `openssh_hostname_hash` to construct the fixture.
        const VECTOR_KEY: &str =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBzi637JIlYbY3+dFskF8I6jcFJ4Hil8GxwMczQjdKAf";
        const KNOWN_HOSTS_VECTORS: &str = "\
|1|nWlGiN62e44f1TiSGJdY05gXe4U=|d9AxrGwJy3GD4BnwQt5RbWJVVVA= ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBzi637JIlYbY3+dFskF8I6jcFJ4Hil8GxwMczQjdKAf
|1|cNzPl7X9VbSOYgO02pzL87Gxt4k=|9Gu2pEktEnuFWamrCdLAba06LgM= ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBzi637JIlYbY3+dFskF8I6jcFJ4Hil8GxwMczQjdKAf
";
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        write_test_file_mode_0600(&openssh_path, KNOWN_HOSTS_VECTORS);

        let key = ssh_key::PublicKey::from_openssh(VECTOR_KEY).unwrap();
        let other_key = test_public_key();
        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.import_openssh(&openssh_path).unwrap();

        assert_eq!(
            manager.check_host_key("example.com", 22, &key, true),
            HostKeyCheckResult::Trust
        );
        assert_eq!(
            manager.check_host_key("example.com", 2222, &key, true),
            HostKeyCheckResult::Trust
        );
        assert_eq!(
            manager.check_host_key("example.com", 2200, &key, true),
            HostKeyCheckResult::Unknown
        );
        assert!(matches!(
            manager.check_host_key("example.com", 22, &other_key, true),
            HostKeyCheckResult::Mismatch { .. }
        ));
        assert!(matches!(
            manager.check_host_key("example.com", 2222, &other_key, true),
            HostKeyCheckResult::Mismatch { .. }
        ));
    }

    #[test]
    fn remove_of_missing_host_returns_false() {
        // Given: an empty store
        // When: remove is called for a nonexistent host
        // Then: false is returned without error
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let mut manager = KnownHostsManager::load(&path).unwrap();
        assert!(!manager.remove("example.com", 22).unwrap());
    }

    #[test]
    fn reset_with_backup_creates_bak_and_clears_store() {
        // Given: a store with one trusted host
        // When: reset(backup: true) is called
        // Then: a .bak file exists and the store is empty
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.accept_host_key("example.com", 22, &key).unwrap();
        let original = fs::read(&path).unwrap();

        manager.reset(true).unwrap();

        assert_eq!(fs::read(backup_path_for(&path, 0)).unwrap(), original);
        assert_eq!(
            manager.check_host_key("example.com", 22, &key, false),
            HostKeyCheckResult::Unknown
        );
        assert!(KnownHostsManager::load(&path).unwrap().entries().is_empty());
    }

    #[test]
    fn reset_recovers_corrupt_store_and_preserves_backup() {
        // Given: a corrupt store loaded through the recovery path
        // When: reset with backup is requested
        // Then: the original bytes are preserved and a valid empty store replaces them
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let corrupt_contents = b"{not valid json";
        write_test_file_mode_0600(&path, corrupt_contents);
        let mut manager = KnownHostsManager::load_or_empty(&path);

        manager.reset(true).unwrap();

        assert_eq!(
            fs::read(backup_path_for(&path, 0)).unwrap(),
            corrupt_contents
        );
        assert_eq!(manager.status(), KnownHostsStatus::Available);
        assert!(KnownHostsManager::load(&path).unwrap().entries().is_empty());
    }

    #[test]
    fn corrupted_external_update_is_not_overwritten() {
        // Given: a manager with stale state and a store corrupted externally
        // When: the manager attempts another mutation
        // Then: the update fails closed and leaves the external bytes untouched
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager
            .accept_host_key("alpha.example.com", 22, &key)
            .unwrap();
        let corrupt_contents = b"{not valid json";
        fs::write(&path, corrupt_contents).unwrap();

        let err = manager
            .accept_host_key("beta.example.com", 22, &key)
            .unwrap_err();
        assert!(matches!(err, SecurityError::KnownHostsReadFailed { .. }));
        assert_eq!(fs::read(&path).unwrap(), corrupt_contents);
    }

    #[test]
    fn remove_canonical_promotes_alias_and_persists() {
        // Given: one key trusted for a canonical host and an alias
        // When: the canonical host is removed
        // Then: the alias is promoted and remains trusted after reload
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();
        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager
            .accept_host_key("canonical.example.com", 22, &key)
            .unwrap();
        manager
            .accept_host_key("alias.example.com", 22, &key)
            .unwrap();

        assert!(manager.remove("canonical.example.com", 22).unwrap());

        let reloaded = KnownHostsManager::load(&path).unwrap();
        assert_eq!(
            reloaded.check_host_key("canonical.example.com", 22, &key, true),
            HostKeyCheckResult::Unknown
        );
        assert_eq!(
            reloaded.check_host_key("alias.example.com", 22, &key, true),
            HostKeyCheckResult::Trust
        );
        assert_eq!(reloaded.entries()[0].host, "alias.example.com");
    }

    #[test]
    fn reset_backup_does_not_overwrite_existing_backup() {
        // Given: an existing backup from a previous reset
        // When: reset with backup is requested again
        // Then: a numbered backup preserves both snapshots
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager
            .accept_host_key("first.example.com", 22, &test_public_key())
            .unwrap();
        let first_snapshot = fs::read(&path).unwrap();
        manager.reset(true).unwrap();

        manager
            .accept_host_key("second.example.com", 22, &test_public_key())
            .unwrap();
        let second_snapshot = fs::read(&path).unwrap();
        manager.reset(true).unwrap();

        assert_eq!(fs::read(backup_path_for(&path, 0)).unwrap(), first_snapshot);
        assert_eq!(
            fs::read(backup_path_for(&path, 1)).unwrap(),
            second_snapshot
        );
    }

    #[test]
    fn entries_are_sorted_by_host_and_port() {
        // Given: entries inserted in reverse host and port order (issue #839 F16)
        // When: a snapshot is requested
        // Then: the order is sorted by host ascending, then port ascending
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager
            .accept_host_key("beta.example.com", 22, &test_public_key())
            .unwrap();
        manager
            .accept_host_key("alpha.example.com", 2222, &test_public_key())
            .unwrap();
        manager
            .accept_host_key("alpha.example.com", 22, &test_public_key())
            .unwrap();

        let host_ports: Vec<_> = manager
            .entries()
            .into_iter()
            .map(|entry| (entry.host, entry.port))
            .collect();
        assert_eq!(
            host_ports,
            [
                ("alpha.example.com".to_string(), 22),
                ("alpha.example.com".to_string(), 2222),
                ("beta.example.com".to_string(), 22),
            ]
        );
    }

    #[test]
    fn repair_permissions_recreates_missing_store() {
        // Given: a recovery manager whose store file does not exist
        // When: permissions repair is requested
        // Then: a valid empty store is created and reported available
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let mut manager = KnownHostsManager::load_or_empty(&path);

        manager.repair_permissions().unwrap();

        assert_eq!(manager.status(), KnownHostsStatus::Available);
        assert!(path.is_file());
        assert!(KnownHostsManager::load(&path).unwrap().entries().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn repair_permissions_reloads_existing_entries() {
        // Given: a valid store whose permissions drifted
        // When: permissions are repaired
        // Then: status and the in-memory snapshot become available again
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();
        let mut writer = KnownHostsManager::load(&path).unwrap();
        writer.accept_host_key("example.com", 22, &key).unwrap();
        set_test_file_mode(&path, 0o644);

        let mut manager = KnownHostsManager::load_or_empty(&path);
        assert!(matches!(
            manager.status(),
            KnownHostsStatus::Unavailable { .. }
        ));
        manager.repair_permissions().unwrap();

        assert_eq!(manager.status(), KnownHostsStatus::Available);
        assert_eq!(
            manager.check_host_key("example.com", 22, &key, true),
            HostKeyCheckResult::Trust
        );
    }

    #[test]
    fn changed_key_with_mixed_case_keeps_alias_on_original_key() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let old_key = test_public_key();
        let new_key = test_public_key();
        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager
            .accept_host_key("Example.COM", 22, &old_key)
            .unwrap();
        manager
            .accept_host_key("Alias.Example.COM", 22, &old_key)
            .unwrap();

        manager
            .accept_host_key("EXAMPLE.com", 22, &new_key)
            .unwrap();

        let reloaded = KnownHostsManager::load(&path).unwrap();
        assert_eq!(reloaded.entries().len(), 2);
        assert_eq!(
            reloaded.check_host_key("example.COM", 22, &new_key, true),
            HostKeyCheckResult::Trust
        );
        assert!(matches!(
            reloaded.check_host_key("Example.com", 22, &old_key, true),
            HostKeyCheckResult::Mismatch { .. }
        ));
        assert_eq!(
            reloaded.check_host_key("ALIAS.example.com", 22, &old_key, true),
            HostKeyCheckResult::Trust
        );
        assert!(matches!(
            reloaded.check_host_key("alias.example.com", 22, &new_key, true),
            HostKeyCheckResult::Mismatch { .. }
        ));
    }

    #[test]
    fn changed_key_with_mixed_case_without_alias_rejects_old_key() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let old_key = test_public_key();
        let new_key = test_public_key();
        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager
            .accept_host_key("Example.COM", 22, &old_key)
            .unwrap();
        manager
            .accept_host_key("EXAMPLE.com", 22, &new_key)
            .unwrap();

        for store in [&manager, &KnownHostsManager::load(&path).unwrap()] {
            assert_eq!(store.entries().len(), 1);
            for host in ["example.com", "Example.COM", "EXAMPLE.com"] {
                assert_eq!(
                    store.check_host_key(host, 22, &new_key, true),
                    HostKeyCheckResult::Trust
                );
                assert!(matches!(
                    store.check_host_key(host, 22, &old_key, true),
                    HostKeyCheckResult::Mismatch { .. }
                ));
            }
        }
    }

    #[test]
    fn host_matching_is_case_insensitive() {
        // Given: a trusted host stored in mixed case
        // When: checked with different casing
        // Then: the same entry matches regardless of case
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();

        let mut manager = KnownHostsManager::load(&path).unwrap();
        manager.accept_host_key("Example.COM", 22, &key).unwrap();

        assert_eq!(
            manager.check_host_key("example.com", 22, &key, false),
            HostKeyCheckResult::Trust
        );
        assert_eq!(
            manager.check_host_key("EXAMPLE.com", 22, &key, false),
            HostKeyCheckResult::Trust
        );
        assert_eq!(
            manager.check_host_key("Example.Com", 22, &key, true),
            HostKeyCheckResult::Trust
        );

        // The stored entry is normalized to lowercase.
        let entry = manager.find_entry("EXAMPLE.com", 22).unwrap();
        assert_eq!(entry.host, "example.com");
    }

    #[test]
    fn loaded_store_migrates_mixed_case_entries() {
        // Given: a store file written with a mixed-case host
        // When: loaded
        // Then: the entry is normalized to lowercase and still matches
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let key = test_public_key();
        let fingerprint = fingerprint_sha256(&key);
        let openssh_key = key.to_openssh().unwrap();

        write_test_file_mode_0600(
            &path,
            format!(
                r#"{{"entries":[{{"host":"Example.COM","port":22,"fingerprint_sha256":"{fingerprint}","algorithm":"Ed25519","aliases":[],"excluded_aliases":[],"public_key_openssh":"{openssh_key}"}}],"hashed_entries":[]}}"#
            ),
        );

        let manager = KnownHostsManager::load(&path).unwrap();
        assert_eq!(
            manager.check_host_key("example.com", 22, &key, false),
            HostKeyCheckResult::Trust
        );
        assert_eq!(
            manager.check_host_key("EXAMPLE.COM", 22, &key, false),
            HostKeyCheckResult::Trust
        );
    }

    #[test]
    fn import_openssh_skips_wildcard_plain_patterns() {
        // Given: an OpenSSH line with a non-CA wildcard pattern
        // When: imported
        // Then: the wildcard host is skipped (no dead entry) without aborting
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("known_hosts.json");
        let openssh_path = dir.path().join("known_hosts");
        let key = test_public_key();
        let openssh_key = key.to_openssh().unwrap();

        write_test_file_mode_0600(&openssh_path, format!("*.example.com {openssh_key}\n"));

        let mut manager = KnownHostsManager::load(&json_path).unwrap();
        let merged = manager.import_openssh(&openssh_path).unwrap();
        assert_eq!(merged.merged, 0);

        assert_eq!(
            manager.check_host_key("host.example.com", 22, &key, false),
            HostKeyCheckResult::Unknown
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_known_hosts_rejects_oversized_file() {
        // Given: an OpenSSH known_hosts file larger than the size limit
        // When: read_secure_known_hosts_file is called
        // Then: a "file too large" error is returned instead of reading it all
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        write_test_file_mode_0600(&path, vec![b' '; (MAX_KNOWN_HOSTS_FILE_BYTES as usize) + 1]);

        let err =
            read_secure_known_hosts_file(&path, KnownHostsReadPolicy::OpenSshImport).unwrap_err();
        assert!(
            matches!(err, SecurityError::KnownHostsReadFailed { ref message, .. } if message.contains("too large")),
            "unexpected error: {err:?}"
        );
    }
}
