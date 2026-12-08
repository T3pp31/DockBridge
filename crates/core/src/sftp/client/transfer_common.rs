use std::path::{Path, PathBuf};
use std::time::Duration;

use rand::TryRng;

use crate::error::SftpError;

const PARTIAL_SUFFIX_BYTES: usize = 16;
pub(super) const MAX_PARTIAL_CREATE_ATTEMPTS: usize = 5;

/// Timeout applied to each SFTP WRITE acknowledgement and to `shutdown`
/// (drain pending acks) during uploads and download cleanup.
///
/// The fork's `File::write_all` waits for the WRITE ack without a timeout,
/// so a server that stops responding would hang the upload forever. This
/// mirrors the session-level `connection_timeout_secs` applied to other
/// outgoing requests (issue #306).
pub(super) const UPLOAD_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) fn append_cleanup_context(
    original: impl Into<String>,
    cleanup: Option<SftpError>,
) -> String {
    let original = original.into();
    match cleanup {
        Some(cleanup) => format!("{original} (partial cleanup failed: {cleanup})"),
        None => original,
    }
}

pub(super) fn random_partial_suffix() -> Result<String, SftpError> {
    let mut bytes = [0_u8; PARTIAL_SUFFIX_BYTES];
    rand::rng()
        .try_fill_bytes(&mut bytes)
        .map_err(|err| SftpError::UploadFailed {
            local: String::new(),
            remote: String::new(),
            message: format!("failed to generate random partial suffix: {err}"),
        })?;
    Ok(bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>())
}

/// Deterministic partial suffix derived from the `(local, remote)` pair so an
/// interrupted transfer's partial can be found and continued on a later
/// attempt (issue #313). Stable across processes; truncated SHA-1 hex.
pub(super) fn resume_partial_suffix(local: &str, remote: &str) -> String {
    use sha1::{Digest, Sha1};
    let mut hasher = Sha1::new();
    hasher.update(local.as_bytes());
    hasher.update(b"|");
    hasher.update(remote.as_bytes());
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    hex[..32].to_string()
}

pub(super) fn partial_file_name(suffix: &str) -> String {
    format!(".dockbridge-{suffix}.partial")
}

pub(super) fn partial_local_path_for_suffix(parent: &Path, suffix: &str) -> PathBuf {
    parent.join(partial_file_name(suffix))
}
