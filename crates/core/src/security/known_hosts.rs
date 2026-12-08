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

        // SAFETY: geteuid has no pointer inputs, ownership requirements, or memory-safety failure modes.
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
        // SAFETY: geteuid has no pointer inputs, ownership requirements, or memory-safety failure modes.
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
    // SAFETY: geteuid has no pointer inputs, ownership requirements, or memory-safety failure modes.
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
    // SAFETY: geteuid has no pointer inputs, ownership requirements, or memory-safety failure modes.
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
mod tests;
