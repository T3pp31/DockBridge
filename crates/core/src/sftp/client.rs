use std::time::Duration;

#[cfg(test)]
use russh_sftp::client::fs::File as RemoteFileHandle;
use russh_sftp::client::SftpSession;

use crate::config::{DirectoryWalkLimits, DEFAULT_TRANSFER_CHUNK_SIZE_BYTES};
#[cfg(test)]
use crate::error::SftpError;
use crate::ssh::session::SshSession;

mod errors;
mod metadata;
mod namespace;
mod partial_local;
mod partial_remote;
mod pipeline;
mod transfer_common;
mod transfer_resume;
mod transfers;
mod upload_io;

use transfer_common::UPLOAD_REQUEST_TIMEOUT;

#[cfg(test)]
use super::path::normalize_remote_path;

/// Maximum entries collected for one interactive remote directory listing.
///
/// Recursive walks still apply their own tree-wide `DirectoryWalkLimits`; this
/// separate bound prevents one malicious READDIR stream from growing memory
/// before those walk limits can run.
const DEFAULT_DIRECTORY_LISTING_MAX_ENTRIES: usize = 100_000;
const DEFAULT_DIRECTORY_LISTING_MAX_METADATA_BYTES: usize = 16 * 1024 * 1024;

/// Metadata for a remote file or directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFile {
    pub name: String,
    pub path: String,
    pub is_directory: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub modified_at_secs: Option<u64>,
    /// POSIX permission bits (e.g. `0o755`) when the server reports them.
    pub permissions: Option<u32>,
    /// Numeric owner id when reported by the server.
    pub uid: Option<u32>,
    /// Numeric group id when reported by the server.
    pub gid: Option<u32>,
    /// Resolved symlink target for a single-entry `lstat`; `None` for listings
    /// (resolving every link would require one extra round-trip per entry).
    pub symlink_target: Option<String>,
    /// Whether the symlink target resolves to a directory (only meaningful
    /// when `symlink_target` is set).
    pub symlink_target_is_dir: Option<bool>,
}

/// High-level SFTP client built on top of an SSH session.
pub struct SftpClient<'a> {
    session: &'a SshSession,
    directory_walk_limits: DirectoryWalkLimits,
    directory_listing_max_entries: usize,
    directory_listing_max_metadata_bytes: usize,
    /// Per-request timeout applied to upload WRITE acks and shutdown when the
    /// underlying session timeout is unavailable. Tests can shorten it.
    upload_request_timeout: Duration,
    #[cfg(test)]
    fail_next_local_download_write: bool,
    #[cfg(test)]
    fail_next_local_download_flush: bool,
}

impl<'a> SftpClient<'a> {
    /// Creates a new SFTP client for the given SSH session.
    pub fn new(session: &'a SshSession) -> Self {
        Self {
            session,
            directory_walk_limits: DirectoryWalkLimits::default(),
            directory_listing_max_entries: DEFAULT_DIRECTORY_LISTING_MAX_ENTRIES,
            directory_listing_max_metadata_bytes: DEFAULT_DIRECTORY_LISTING_MAX_METADATA_BYTES,
            upload_request_timeout: UPLOAD_REQUEST_TIMEOUT,
            #[cfg(test)]
            fail_next_local_download_write: false,
            #[cfg(test)]
            fail_next_local_download_flush: false,
        }
    }

    /// Sets resource limits applied during recursive directory walks.
    pub fn with_directory_walk_limits(mut self, limits: DirectoryWalkLimits) -> Self {
        self.directory_walk_limits = limits;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_directory_listing_max_entries(mut self, max_entries: usize) -> Self {
        self.directory_listing_max_entries = max_entries;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_directory_listing_max_metadata_bytes(
        mut self,
        max_metadata_bytes: usize,
    ) -> Self {
        self.directory_listing_max_metadata_bytes = max_metadata_bytes;
        self
    }

    /// Overrides the per-request timeout applied to upload WRITE acks and
    /// shutdown. Primarily for tests that inject a hung server.
    #[cfg(test)]
    pub(crate) fn with_upload_request_timeout(mut self, timeout: Duration) -> Self {
        self.upload_request_timeout = timeout;
        self
    }

    /// Injects a local write error on the first chunk written during
    /// `download_cancellable`, exercising production error-to-abort cleanup
    /// wiring end to end (issue #839 F40).
    #[cfg(test)]
    pub(crate) fn with_fail_next_local_download_write(mut self) -> Self {
        self.fail_next_local_download_write = true;
        self
    }

    /// Injects a local flush error after the first chunk written during
    /// `download_cancellable`, exercising production error-to-abort cleanup
    /// wiring for deferred write failures.
    #[cfg(test)]
    pub(crate) fn with_fail_next_local_download_flush(mut self) -> Self {
        self.fail_next_local_download_flush = true;
        self
    }

    fn sftp(&self) -> &SftpSession {
        self.session.sftp()
    }
}

fn default_chunk_size() -> usize {
    DEFAULT_TRANSFER_CHUNK_SIZE_BYTES
}

#[cfg(test)]
#[allow(dead_code)]
impl<'a> SftpClient<'a> {
    async fn open_remote_for_test(&self, path: &str) -> Result<RemoteFileHandle, SftpError> {
        let path = normalize_remote_path(path)?;
        self.sftp()
            .open(&path)
            .await
            .map_err(|err| SftpError::DownloadFailed {
                remote: path.clone(),
                local: String::new(),
                message: err.to_string(),
            })
    }
}

#[cfg(test)]
mod tests;
