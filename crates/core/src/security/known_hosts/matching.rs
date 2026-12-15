use super::openssh::{openssh_host_pattern, openssh_hostname_hash, openssh_negated_host_pattern};
use subtle::ConstantTimeEq;

use super::{HashedHostEntry, HostAlias, HostKeyCheckResult, KnownHostEntry, KnownHostMarker};

/// Constant-time comparison of two fingerprint strings to mitigate timing
/// attacks on fingerprint comparisons (CWE-208). Uses `subtle::ConstantTimeEq`
/// which is resistant to compiler optimizations that could short-circuit
/// the comparison.
pub(super) fn fingerprints_match(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

pub(super) fn hashed_entry_matches_host(entry: &HashedHostEntry, host: &str, port: u16) -> bool {
    let computed = openssh_hostname_hash(&entry.salt, host, port);
    computed.as_slice().ct_eq(&entry.hash).into()
}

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

pub(super) fn openssh_host_pattern_matches(pattern: &str, host: &str) -> bool {
    if !pattern.contains('*') && !pattern.contains('?') {
        return pattern.eq_ignore_ascii_case(host);
    }

    let pattern = pattern.as_bytes();
    let host = host.as_bytes();
    let mut pattern_index = 0;
    let mut host_index = 0;
    let mut star_index = None;
    let mut star_host_index = 0;

    while host_index < host.len() {
        if pattern_index < pattern.len()
            && (pattern[pattern_index] == b'?'
                || pattern[pattern_index].eq_ignore_ascii_case(&host[host_index]))
        {
            pattern_index += 1;
            host_index += 1;
        } else if pattern_index < pattern.len() && pattern[pattern_index] == b'*' {
            star_index = Some(pattern_index);
            star_host_index = host_index;
            pattern_index += 1;
        } else if let Some(star) = star_index {
            pattern_index = star + 1;
            star_host_index += 1;
            host_index = star_host_index;
        } else {
            return false;
        }
    }

    while pattern_index < pattern.len() && pattern[pattern_index] == b'*' {
        pattern_index += 1;
    }
    pattern_index == pattern.len()
}

pub(super) fn revoked_entry_matches_host(entry: &KnownHostEntry, host: &str, port: u16) -> bool {
    if let Some(patterns) = &entry.openssh_host_patterns {
        let lookup = openssh_host_pattern(host, port);
        let mut matched = false;
        for raw_pattern in patterns {
            let (negated, pattern) = raw_pattern
                .strip_prefix('!')
                .map_or((false, raw_pattern.as_str()), |pattern| (true, pattern));
            if openssh_host_pattern_matches(pattern, &lookup) {
                if negated {
                    return false;
                }
                matched = true;
            }
        }
        return matched;
    }

    if entry
        .excluded_aliases
        .iter()
        .any(|alias| alias.port == port && openssh_host_pattern_matches(&alias.host, host))
    {
        return false;
    }

    entry.port == port && openssh_host_pattern_matches(&entry.host, host)
        || entry
            .aliases
            .iter()
            .any(|alias| alias.port == port && openssh_host_pattern_matches(&alias.host, host))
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
    if entry.marker.is_some() && entry.openssh_host_patterns.is_none() {
        entry.openssh_host_patterns = Some(synthesize_openssh_host_patterns(&entry));
    }
    entry
}

pub(super) fn synthesize_openssh_host_patterns(entry: &KnownHostEntry) -> Vec<String> {
    let mut patterns = vec![openssh_host_pattern(&entry.host, entry.port)];
    for alias in &entry.aliases {
        patterns.push(openssh_host_pattern(&alias.host, alias.port));
    }
    for excluded in &entry.excluded_aliases {
        patterns.push(openssh_negated_host_pattern(&excluded.host, excluded.port));
    }
    patterns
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
