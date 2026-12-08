use hmac::{Hmac, KeyInit, Mac};
use russh::keys::{HashAlg, PublicKey};
use sha1::Sha1;
use ssh_key::known_hosts::{HostPatterns, Marker as OpenSshMarker};
use subtle::ConstantTimeEq;

use super::{HashedHostEntry, HostAlias, KnownHostMarker};

pub(super) fn openssh_marker_to_known_host_marker(marker: &OpenSshMarker) -> KnownHostMarker {
    match marker {
        OpenSshMarker::Revoked => KnownHostMarker::Revoked,
        OpenSshMarker::CertAuthority => KnownHostMarker::CertAuthority,
    }
}

pub(super) fn openssh_hostname_hash(salt: &[u8], host: &str, port: u16) -> [u8; 20] {
    // OpenSSH |1| entries use HMAC-SHA1 with the salt as the HMAC key.
    let mut hasher = Hmac::<Sha1>::new_from_slice(salt).expect("HMAC accepts keys of any length");
    hasher.update(openssh_host_pattern(host, port).as_bytes());
    hasher.finalize().into_bytes().into()
}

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

pub(super) fn openssh_host_pattern(host: &str, port: u16) -> String {
    if port == 22 {
        host.to_string()
    } else {
        format!("[{host}]:{port}")
    }
}

pub(super) fn openssh_host_patterns(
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

pub(super) struct ParsedOpenSshHostPattern {
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) negated: bool,
}

pub(super) fn parse_openssh_host_pattern(pattern: &str) -> Option<ParsedOpenSshHostPattern> {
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

pub(super) fn openssh_negated_host_pattern(host: &str, port: u16) -> String {
    format!("!{}", openssh_host_pattern(host, port))
}

/// Computes an OpenSSH-style SHA256 fingerprint (`SHA256:base64...`).
pub fn fingerprint_sha256(key: &PublicKey) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}
