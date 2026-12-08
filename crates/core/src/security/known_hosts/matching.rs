use std::path::{Path, PathBuf};

use super::openssh::fingerprints_match;
use super::{HashedHostEntry, HostAlias, HostKeyCheckResult, KnownHostEntry, KnownHostMarker};

pub(super) fn fingerprint_check(entry: &KnownHostEntry, actual: &str) -> HostKeyCheckResult {
    if fingerprints_match(&entry.fingerprint_sha256, actual) {
        HostKeyCheckResult::Trust
    } else {
        HostKeyCheckResult::Mismatch {
            expected_fingerprint: entry.fingerprint_sha256.clone(),
            actual_fingerprint: actual.to_string(),
        }
    }
}

pub(super) fn fingerprint_check_hashed(
    entry: &HashedHostEntry,
    actual: &str,
) -> HostKeyCheckResult {
    if fingerprints_match(&entry.fingerprint_sha256, actual) {
        HostKeyCheckResult::Trust
    } else {
        HostKeyCheckResult::Mismatch {
            expected_fingerprint: entry.fingerprint_sha256.clone(),
            actual_fingerprint: actual.to_string(),
        }
    }
}

pub(super) fn entry_matches_host(entry: &KnownHostEntry, host: &str, port: u16) -> bool {
    if entry_is_excluded_for_host(entry, host, port) {
        return false;
    }

    entry.host.eq_ignore_ascii_case(host) && entry.port == port
        || entry
            .aliases
            .iter()
            .any(|alias| alias.host.eq_ignore_ascii_case(host) && alias.port == port)
}

pub(super) fn entry_is_excluded_for_host(entry: &KnownHostEntry, host: &str, port: u16) -> bool {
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
pub(super) fn merge_trusted_alias(entry: &mut KnownHostEntry, host: &str, port: u16) -> bool {
    if entry_matches_host(entry, host, port) || entry_is_excluded_for_host(entry, host, port) {
        return false;
    }
    entry.aliases.push(HostAlias {
        host: host.to_string(),
        port,
    });
    true
}

pub(super) fn merge_excluded_aliases(entry: &mut KnownHostEntry, excluded: &[HostAlias]) -> bool {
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

pub(super) fn entry_key(host: &str, port: u16) -> String {
    format!("{}:{port}", host.to_ascii_lowercase())
}

/// Returns the sibling backup path for a known hosts store file
/// (`<file>.bak`, then `<file>.bak.1`, ...), used by `reset(backup: true)`.
pub(super) fn backup_path_for(path: &Path, suffix: u64) -> PathBuf {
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
pub(super) fn normalize_entry_case(mut entry: KnownHostEntry) -> KnownHostEntry {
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
pub(super) fn entry_has_non_trusting_marker(marker: Option<KnownHostMarker>) -> bool {
    matches!(
        marker,
        Some(KnownHostMarker::Revoked) | Some(KnownHostMarker::CertAuthority)
    )
}
