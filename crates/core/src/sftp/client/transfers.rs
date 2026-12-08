use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::config::{
    clamp_transfer_chunk_size, DEFAULT_TRANSFER_CHUNK_SIZE_BYTES,
    DEFAULT_TRANSFER_DOWNLOAD_PIPELINE_DEPTH,
};
use crate::error::SftpError;
use crate::sftp::path::parent_remote_path;
use crate::sftp::tree::{
    ensure_local_path_within_root, is_local_directory, join_remote_path, local_directories,
    local_entry_name, normalize_remote_path, remote_directories, walk_local_directory_with_options,
    walk_remote_directory_with_limits, RemoteFileEntry, WalkLocalDirectoryOptions,
};
use crate::transfer::TransferOverwritePolicy;

use super::pipeline::{
    download_pipelined_to_writer, pipeline_depth_for_chunk_budget, DownloadFlowError,
    PipelinableTransferWriter,
};
use super::{
    append_cleanup_context, default_chunk_size, find_resumable_download_offset, partial_file_name,
    resume_partial_suffix, PartialLocalTransfer, PartialRemoteTransfer, SftpClient,
};

async fn upload_from_reader(
    reader: &mut (impl AsyncReadExt + Unpin),
    partial: &mut PartialRemoteTransfer<'_>,
    chunk_size: usize,
    cancellation: &CancellationToken,
    on_progress: &mut impl FnMut(u64),
    local: &str,
    remote: &str,
) -> Result<(), SftpError> {
    let mut buffer = vec![0_u8; chunk_size];
    let mut transferred = 0_u64;
    let mut reported = 0_u64;
    // `File::write_all` queues at most `depth` packets. Subtracting the
    // maximum possible queued bytes gives a conservative lower bound for
    // acknowledged bytes without relying on unexposed ACK-ring internals.
    let max_unacknowledged = (partial.client.session.upload_pipeline_depth() as u64)
        .saturating_mul(DEFAULT_TRANSFER_CHUNK_SIZE_BYTES as u64);
    loop {
        if cancellation.is_cancelled() {
            partial.abort(true).await?;
            return Err(SftpError::Cancelled);
        }

        let bytes_read = match reader.read(&mut buffer).await {
            Ok(bytes_read) => bytes_read,
            Err(err) => {
                let cleanup_err = partial.abort(false).await?;
                return Err(SftpError::UploadFailed {
                    local: local.to_string(),
                    remote: remote.to_string(),
                    message: append_cleanup_context(err.to_string(), cleanup_err),
                });
            }
        };
        if bytes_read == 0 {
            break;
        }

        // `File::write_all` uses the SFTP session's configured write-ACK ring,
        // so successive chunks are pipelined up to
        // `transfer_upload_pipeline_depth`. Keep the timeout/cancellation race
        // around every chunk to preserve the existing stalled-server behavior.
        enum WriteFailure {
            Timeout,
            Io(io::Error),
        }
        let request_timeout = partial.client_timeout();
        let write_outcome = tokio::time::timeout(
            request_timeout,
            partial.remote_file_mut()?.write_all(&buffer[..bytes_read]),
        );
        tokio::pin!(write_outcome);

        let result = tokio::select! {
            biased;
            () = cancellation.cancelled() => {
                let _ = partial.abort(false).await;
                return Err(SftpError::Cancelled);
            }
            timed_write = &mut write_outcome => match timed_write {
                Ok(write_result) => write_result.map_err(WriteFailure::Io),
                Err(_) => Err(WriteFailure::Timeout),
            },
        };
        // A cancellation racing the request timeout must still be classified
        // as Cancelled (issue #654).
        if cancellation.is_cancelled() {
            let _ = partial.abort(false).await;
            return Err(SftpError::Cancelled);
        }
        if let Err(failure) = result {
            match failure {
                WriteFailure::Timeout => {
                    // The server may still have applied some of the in-flight
                    // bytes: keep the partial so a later attempt can resume
                    // instead of restarting (issue #313).
                    partial.mark_keep_on_error();
                    let _ = partial.abort(false).await;
                    return Err(SftpError::UploadFailed {
                        local: local.to_string(),
                        remote: remote.to_string(),
                        message: format!(
                            "timed out after {request_timeout:?} waiting for the server to acknowledge a remote write"
                        ),
                    });
                }
                WriteFailure::Io(err) => {
                    let cleanup_err = partial.abort(false).await?;
                    return Err(SftpError::UploadFailed {
                        local: local.to_string(),
                        remote: remote.to_string(),
                        message: append_cleanup_context(err.to_string(), cleanup_err),
                    });
                }
            }
        }
        transferred += bytes_read as u64;
        let acknowledged = transferred.saturating_sub(max_unacknowledged);
        if acknowledged > reported {
            reported = acknowledged;
            on_progress(reported);
        }
    }

    if cancellation.is_cancelled() {
        partial.abort(true).await?;
        return Err(SftpError::Cancelled);
    }

    let shutdown_result = {
        let mut shutdown = Box::pin(partial.shutdown());
        tokio::select! {
            result = &mut shutdown => Some(result),
            () = cancellation.cancelled() => None,
        }
    };
    let Some(shutdown_result) = shutdown_result else {
        let _ = partial.abort(false).await;
        return Err(SftpError::Cancelled);
    };
    if let Err(err) = shutdown_result {
        let cleanup_err = partial.abort(false).await?;
        return Err(SftpError::UploadFailed {
            local: local.to_string(),
            remote: remote.to_string(),
            message: append_cleanup_context(err.to_string(), cleanup_err),
        });
    }

    // `shutdown` drains every pending WRITE ACK, so the full byte count is
    // exact here. Avoid a duplicate callback when the lower bound caught up.
    if transferred > reported {
        on_progress(transferred);
    }

    Ok(())
}

#[cfg(test)]
pub(super) async fn upload_from_reader_for_test(
    reader: &mut (impl AsyncReadExt + Unpin),
    partial: &mut PartialRemoteTransfer<'_>,
    chunk_size: usize,
    cancellation: &CancellationToken,
    on_progress: &mut impl FnMut(u64),
    local: &str,
    remote: &str,
) -> Result<(), SftpError> {
    upload_from_reader(
        reader,
        partial,
        chunk_size,
        cancellation,
        on_progress,
        local,
        remote,
    )
    .await
}

impl<'a> SftpClient<'a> {
    /// Uploads a local file to a remote path.
    pub async fn upload(&self, local_path: &Path, remote_path: &str) -> Result<(), SftpError> {
        self.upload_cancellable(
            local_path,
            remote_path,
            default_chunk_size(),
            TransferOverwritePolicy::default(),
            CancellationToken::new(),
            |_| {},
        )
        .await
    }

    /// Uploads a local file in chunks, monitoring `cancellation` during resume
    /// verification and before each chunk.
    pub async fn upload_cancellable(
        &self,
        local_path: &Path,
        remote_path: &str,
        chunk_size: usize,
        overwrite_policy: TransferOverwritePolicy,
        cancellation: CancellationToken,
        mut on_progress: impl FnMut(u64) + Send,
    ) -> Result<(), SftpError> {
        let remote_path = normalize_remote_path(remote_path)?;
        let local = local_path.display().to_string();
        let remote = remote_path.clone();
        let chunk_size = clamp_transfer_chunk_size(chunk_size);
        let parent = parent_remote_path(&remote_path)?.unwrap_or_else(|| "/".to_string());

        let mut local_file =
            tokio::fs::File::open(local_path)
                .await
                .map_err(|err| SftpError::UploadFailed {
                    local: local.clone(),
                    remote: remote.clone(),
                    message: err.to_string(),
                })?;

        // `metadata` follows symlinks, matching `File::open`: when a symlink is
        // uploaded, preserve the metadata of the file whose bytes are read.
        let local_metadata = match tokio::fs::metadata(local_path).await {
            Ok(metadata) => Some(metadata),
            Err(err) => {
                tracing::warn!(
                    local = %local_path.display(),
                    error = %err,
                    "failed to read source metadata before upload"
                );
                None
            }
        };

        // Reuse a leftover deterministic partial from a previous attempt so an
        // interrupted upload continues instead of restarting from zero
        // (issue #313). Once opened for transfer, cancellation deletes the
        // partial. Cancellation during verification returns before opening it
        // for writing.
        let local_size = local_metadata.as_ref().map(|metadata| metadata.len());
        let resume_offset = match local_size {
            Some(size) => {
                let offset = tokio::select! {
                    biased;
                    () = cancellation.cancelled() => return Err(SftpError::Cancelled),
                    offset = self.find_resumable_upload_offset(size, &parent, &local, &remote) => offset,
                };
                if cancellation.is_cancelled() {
                    return Err(SftpError::Cancelled);
                }
                offset?
            }
            None => None,
        };
        let mut partial = match resume_offset {
            Some(offset) => {
                let partial_path = join_remote_path(
                    &parent,
                    Path::new(&partial_file_name(&resume_partial_suffix(&local, &remote))),
                )?;
                use tokio::io::AsyncSeekExt;
                local_file
                    .seek(std::io::SeekFrom::Start(offset))
                    .await
                    .map_err(|err| SftpError::UploadFailed {
                        local: local.clone(),
                        remote: remote.clone(),
                        message: format!("failed to seek source file for resume: {err}"),
                    })?;
                match PartialRemoteTransfer::begin_resume(
                    self,
                    partial_path,
                    offset,
                    &local,
                    &remote,
                    overwrite_policy,
                )
                .await?
                {
                    Some(partial) => partial,
                    None => {
                        local_file
                            .seek(std::io::SeekFrom::Start(0))
                            .await
                            .map_err(|err| SftpError::UploadFailed {
                                local: local.clone(),
                                remote: remote.clone(),
                                message: format!("failed to seek source file to start: {err}"),
                            })?;
                        PartialRemoteTransfer::begin(
                            self,
                            &parent,
                            &local,
                            &remote,
                            overwrite_policy,
                        )
                        .await?
                    }
                }
            }
            None => {
                PartialRemoteTransfer::begin(self, &parent, &local, &remote, overwrite_policy)
                    .await?
            }
        };
        let base_offset = if partial.keep_on_error {
            resume_offset.unwrap_or(0)
        } else {
            0
        };

        upload_from_reader(
            &mut local_file,
            &mut partial,
            chunk_size,
            &cancellation,
            &mut |progress| on_progress(base_offset + progress),
            &local,
            &remote,
        )
        .await?;

        if cancellation.is_cancelled() {
            // Cleanup must not replace the caller's cancellation result.
            if let Err(err) = partial.abort(true).await {
                tracing::warn!(
                    remote = %remote,
                    local = %local,
                    error = %err,
                    "failed to clean up the remote partial after cancellation"
                );
            }
            return Err(SftpError::Cancelled);
        }

        partial.finalize_rename(&remote_path, local_metadata).await
    }

    /// Downloads a remote file to a local path.
    pub async fn download(&self, remote_path: &str, local_path: &Path) -> Result<(), SftpError> {
        self.download_cancellable(
            remote_path,
            local_path,
            default_chunk_size(),
            DEFAULT_TRANSFER_DOWNLOAD_PIPELINE_DEPTH,
            TransferOverwritePolicy::default(),
            CancellationToken::new(),
            |_| {},
        )
        .await
    }

    /// Downloads a remote file using concurrent pipelined READ requests,
    /// checking `cancellation` between chunks.
    ///
    /// `pipeline_depth` is the caller's preferred concurrency. Actual in-flight
    /// READs are scaled with [`pipeline_depth_for_chunk_budget`] so peak memory
    /// stays near `pipeline_depth × chunk_size` (the library sizes each READ
    /// from the SFTP packet ceiling, typically ~256 KiB).
    ///
    /// Progress callbacks report bytes successfully written to the local
    /// partial file (not speculative in-flight READ payloads).
    #[allow(clippy::too_many_arguments)]
    pub async fn download_cancellable(
        &self,
        remote_path: &str,
        local_path: &Path,
        chunk_size: usize,
        pipeline_depth: usize,
        overwrite_policy: TransferOverwritePolicy,
        cancellation: CancellationToken,
        mut on_progress: impl FnMut(u64) + Send,
    ) -> Result<(), SftpError> {
        let remote_path = normalize_remote_path(remote_path)?;
        let remote = remote_path.clone();
        let local = local_path.display().to_string();
        let pipeline_depth = pipeline_depth_for_chunk_budget(pipeline_depth, chunk_size);

        if let Some(parent) = local_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|err| SftpError::DownloadFailed {
                    remote: remote.clone(),
                    local: local.clone(),
                    message: err.to_string(),
                })?;
        }

        let mut remote_file =
            self.sftp()
                .open(&remote_path)
                .await
                .map_err(|err| SftpError::DownloadFailed {
                    remote: remote.clone(),
                    local: local.clone(),
                    message: err.to_string(),
                })?;

        let local_parent = local_path.parent().unwrap_or_else(|| Path::new("."));
        // Read metadata from the same handle as the content, even if another
        // process replaces the remote pathname after open.
        let remote_metadata = match remote_file.metadata().await {
            Ok(metadata) => Some(metadata),
            Err(err) => {
                tracing::warn!(
                    remote = %remote_path,
                    error = %err,
                    "failed to read source metadata before download"
                );
                None
            }
        };
        let mut partial = {
            // Reuse a leftover deterministic local partial from a previous
            // attempt so an interrupted download continues instead of
            // restarting from zero (issue #313).
            let remote_size = remote_metadata.as_ref().and_then(|metadata| metadata.size);
            let resume_offset = match remote_size {
                Some(size) => {
                    let offset = tokio::select! {
                        biased;
                        () = cancellation.cancelled() => return Err(SftpError::Cancelled),
                        offset = find_resumable_download_offset(&mut remote_file, local_parent, size, &local, &remote) => offset,
                    };
                    if cancellation.is_cancelled() {
                        return Err(SftpError::Cancelled);
                    }
                    offset
                }
                None => None,
            };
            let resumed_partial = match resume_offset {
                Some(_) => {
                    PartialLocalTransfer::begin_resume(
                        local_parent,
                        &remote,
                        &local,
                        overwrite_policy,
                        remote_metadata.clone(),
                    )
                    .await?
                }
                None => None,
            };
            // Verification consumes this handle. If the partial disappeared
            // before reopen, restart at zero rather than skipping saved bytes
            // that no longer exist locally.
            let start_offset = if resumed_partial.is_some() {
                resume_offset.unwrap_or(0)
            } else {
                0
            };
            use tokio::io::AsyncSeekExt;
            remote_file
                .seek(std::io::SeekFrom::Start(start_offset))
                .await
                .map_err(|err| SftpError::DownloadFailed {
                    remote: remote.clone(),
                    local: local.clone(),
                    message: format!("failed to seek remote file to the download offset: {err}"),
                })?;
            match resumed_partial {
                Some(partial) => partial,
                None => {
                    PartialLocalTransfer::begin(
                        local_parent,
                        &remote,
                        &local,
                        overwrite_policy,
                        remote_metadata,
                    )
                    .await?
                }
            }
        }
        .with_request_timeout(self.upload_request_timeout);

        let writer_file =
            partial
                .clone_file_for_write()
                .await
                .map_err(|err| SftpError::DownloadFailed {
                    remote: remote.clone(),
                    local: local.clone(),
                    message: err.to_string(),
                })?;

        let mut writer =
            PipelinableTransferWriter::new(writer_file, cancellation.clone(), &mut on_progress);
        #[cfg(test)]
        if self.fail_next_local_download_write {
            writer = writer.with_fail_next_write();
        }
        let result =
            download_pipelined_to_writer(&mut remote_file, &mut writer, pipeline_depth).await;

        // Drop the writer (and its cloned file handle / any pending write)
        // before rename or abort so cleanup does not race with an open clone.
        drop(writer);

        if let Err(err) = result {
            // Best-effort remote close + local partial delete. `abort(false)`
            // never fails hard on remote shutdown (already closed handles are
            // logged and ignored) so cleanup of the local partial can proceed.
            // A cleanup failure must not mask the original transfer error
            // (issue #792); record it and keep the original `err` as primary.
            let cleanup_err = match partial.abort(false, &mut remote_file).await {
                Ok(note) => note,
                Err(e) => Some(e),
            };
            return Err(match err {
                DownloadFlowError::Cancelled => SftpError::Cancelled,
                DownloadFlowError::Write(message) => SftpError::DownloadFailed {
                    remote: remote.clone(),
                    local: local.clone(),
                    message: append_cleanup_context(message, cleanup_err),
                },
            });
        }

        if cancellation.is_cancelled() {
            if let Err(err) = partial.abort(true, &mut remote_file).await {
                tracing::warn!(
                    remote = %remote,
                    local = %local,
                    error = %err,
                    "failed to clean up the local partial after cancellation"
                );
            }
            return Err(SftpError::Cancelled);
        }

        partial.finalize_rename(local_path, &mut remote_file).await
    }

    /// Uploads a local file or directory tree into a remote directory.
    pub async fn upload_entry(
        &self,
        local_path: &Path,
        remote_directory: &str,
    ) -> Result<(), SftpError> {
        let mut created = None;
        self.upload_entries(local_path, remote_directory, &mut created, &mut |_| {})
            .await
    }

    /// Uploads a local file or directory tree into a remote directory,
    /// creating directories once (cached) and reporting each completed file
    /// through `on_file_completed` (remote path per file).
    pub(crate) async fn upload_entries(
        &self,
        local_path: &Path,
        remote_directory: &str,
        created: &mut Option<HashSet<String>>,
        on_file_completed: &mut (dyn FnMut(&str) + Send),
    ) -> Result<(), SftpError> {
        if is_local_directory(local_path).await? {
            let directory_name = local_entry_name(local_path);
            let remote_root = join_remote_path(remote_directory, Path::new(&directory_name))?;
            // Create the whole remote directory tree exactly once (parents
            // first), including EMPTY directories, before uploading any files
            // — no per-file `create_directory_all` from "/" (issue #312).
            if created.is_none() {
                *created = Some(HashSet::new());
            }
            self.create_directory_all_cached(&remote_root, created)
                .await?;
            for relative_dir in local_directories(
                local_path,
                WalkLocalDirectoryOptions {
                    limits: self.directory_walk_limits,
                    ..Default::default()
                },
            )
            .await?
            {
                let remote_dir = join_remote_path(&remote_root, &relative_dir)?;
                self.create_directory_all_cached(&remote_dir, created)
                    .await?;
            }

            let result = walk_local_directory_with_options(
                local_path,
                WalkLocalDirectoryOptions {
                    limits: self.directory_walk_limits,
                    ..Default::default()
                },
            )
            .await?;
            for entry in result.files {
                let remote_path = join_remote_path(&remote_root, &entry.relative_path)?;
                self.upload(&entry.local_path, &remote_path).await?;
                on_file_completed(&remote_path);
            }
            if !result.skipped.is_empty() {
                tracing::warn!(
                    skipped = ?result.skipped,
                    "local directory walk skipped unreadable entries"
                );
            }
            return Ok(());
        }

        let remote_path =
            join_remote_path(remote_directory, Path::new(&local_entry_name(local_path)))?;
        if let Some(parent) = parent_remote_path(&remote_path)? {
            self.create_directory_all_cached(&parent, created).await?;
        }
        self.upload(local_path, &remote_path).await?;
        on_file_completed(&remote_path);
        Ok(())
    }

    /// Downloads a remote file or directory tree into a local directory,
    /// creating local directories once per batch. Mirrors empty directories.
    ///
    /// Reports each remote entry via `on_entry` before its transfer runs so
    /// the caller (e.g. the transfer manager) can enqueue a Pending task.
    pub async fn download_entries<F>(
        &self,
        remote_path: &str,
        local_directory: &Path,
        mut on_entry: F,
    ) -> Result<(), SftpError>
    where
        F: FnMut(RemoteFileEntry) + Send,
    {
        let normalized = normalize_remote_path(remote_path)?;
        if self.remote_is_directory(&normalized).await? {
            let directory_name = normalized
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
                .unwrap_or("download");
            let local_root = local_directory.join(directory_name);
            tokio::fs::create_dir_all(&local_root)
                .await
                .map_err(|err| SftpError::DownloadFailed {
                    remote: normalized.clone(),
                    local: local_root.display().to_string(),
                    message: err.to_string(),
                })?;

            // Mirror the remote directory structure once (parents first),
            // including EMPTY directories, before downloading any files.
            let mut created_dirs = HashSet::new();
            created_dirs.insert(local_root.clone());
            for relative_dir in
                remote_directories(self, &normalized, self.directory_walk_limits).await?
            {
                let local_dir = local_root.join(&relative_dir);
                ensure_local_path_within_root(&local_root, &local_dir).await?;
                tokio::fs::create_dir_all(&local_dir).await.map_err(|err| {
                    SftpError::DownloadFailed {
                        remote: normalized.clone(),
                        local: local_dir.display().to_string(),
                        message: err.to_string(),
                    }
                })?;
                created_dirs.insert(local_dir);
            }

            let result =
                walk_remote_directory_with_limits(self, &normalized, self.directory_walk_limits)
                    .await?;

            for entry in result.files {
                let local_path = local_root.join(&entry.relative_path);
                ensure_local_path_within_root(&local_root, &local_path).await?;
                if let Some(parent) = local_path.parent() {
                    let mut ancestor = parent.to_path_buf();
                    while !created_dirs.contains(&ancestor) {
                        created_dirs.insert(ancestor.clone());
                        tokio::fs::create_dir_all(&ancestor).await.map_err(|err| {
                            SftpError::DownloadFailed {
                                remote: entry.remote_path.clone(),
                                local: ancestor.display().to_string(),
                                message: err.to_string(),
                            }
                        })?;
                        // Stop at the filesystem root ("/"); parent() is None
                        // there, and treating it as an empty PathBuf would
                        // otherwise call create_dir_all("") forever.
                        match ancestor.parent() {
                            Some(next) if !next.as_os_str().is_empty() => {
                                ancestor = next.to_path_buf()
                            }
                            _ => break,
                        }
                    }
                }

                on_entry(RemoteFileEntry {
                    remote_path: entry.remote_path.clone(),
                    relative_path: entry.relative_path.clone(),
                });
                self.download(&entry.remote_path, &local_path).await?;
            }
            if !result.skipped.is_empty() {
                tracing::warn!(
                    skipped = ?result.skipped,
                    "remote directory walk skipped unreadable entries"
                );
            }
            Ok(())
        } else {
            let file_name = normalized
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
                .unwrap_or("download");
            let local_path = local_directory.join(file_name);
            on_entry(RemoteFileEntry {
                remote_path: normalized.clone(),
                relative_path: PathBuf::from(&file_name),
            });
            self.download(&normalized, &local_path).await
        }
    }

    /// Downloads a remote file or directory tree into a local directory
    /// (legacy wrapper delegating to [`Self::download_entries`]).
    pub async fn download_entry(
        &self,
        remote_path: &str,
        local_directory: &Path,
    ) -> Result<(), SftpError> {
        self.download_entries(remote_path, local_directory, |_| {})
            .await
    }
}
