use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};

use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio_util::sync::CancellationToken;

use crate::config::{clamp_transfer_chunk_size, DEFAULT_TRANSFER_DOWNLOAD_PIPELINE_DEPTH};
use crate::error::SftpError;
use crate::sftp::path::{
    ensure_local_path_within_root, join_remote_path, local_path_identity_key,
    normalization_insensitive_key, normalize_remote_path,
};
use crate::sftp::tree::{
    is_local_directory, local_entry_name, walk_local_directory_with_options,
    walk_remote_directory_with_limits, RemoteFileEntry, WalkLocalDirectoryOptions,
};
use crate::transfer_overwrite::TransferOverwritePolicy;

use super::pipeline::{
    download_pipelined_to_writer, pipeline_depth_for_chunk_budget, DownloadFlowError,
    PipelinableTransferWriter,
};
use crate::sftp::path::parent_remote_path;

use super::partial_local::PartialLocalTransfer;
use super::partial_remote::PartialRemoteTransfer;
use super::transfer_common::{append_cleanup_context, partial_file_name, resume_partial_suffix};
use super::transfer_resume::{find_resumable_download_offset, find_resumable_upload_offset};
use super::upload_io::upload_from_reader;
use super::{default_chunk_size, SftpClient};

async fn drain_completed_transfer_results<T, F, H>(
    in_flight: &mut FuturesUnordered<F>,
    mut on_result: H,
) where
    F: Future<Output = Result<T, SftpError>>,
    H: FnMut(Result<T, SftpError>),
{
    futures_util::future::poll_fn(|cx| {
        while let std::task::Poll::Ready(Some(result)) = in_flight.poll_next_unpin(cx) {
            on_result(result);
        }
        std::task::Poll::Ready(())
    })
    .await
}

impl<'a> SftpClient<'a> {
    /// Uploads a local file to a remote path.
    pub async fn upload(&self, local_path: &Path, remote_path: &str) -> Result<(), SftpError> {
        self.upload_with_defaults_cancellable(local_path, remote_path, CancellationToken::new())
            .await
    }

    async fn upload_with_defaults_cancellable(
        &self,
        local_path: &Path,
        remote_path: &str,
        cancellation: CancellationToken,
    ) -> Result<(), SftpError> {
        self.upload_cancellable(
            local_path,
            remote_path,
            default_chunk_size(),
            TransferOverwritePolicy::default(),
            cancellation,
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
                    offset = find_resumable_upload_offset(
                        self,
                        size,
                        &parent,
                        &local,
                        &remote,
                        self.session.upload_pipeline_depth(),
                    ) => offset,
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
        let base_offset = if partial.keeps_partial_on_error() {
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
        self.download_with_defaults_cancellable(remote_path, local_path, CancellationToken::new())
            .await
    }

    async fn download_with_defaults_cancellable(
        &self,
        remote_path: &str,
        local_path: &Path,
        cancellation: CancellationToken,
    ) -> Result<(), SftpError> {
        self.download_cancellable(
            remote_path,
            local_path,
            default_chunk_size(),
            DEFAULT_TRANSFER_DOWNLOAD_PIPELINE_DEPTH,
            TransferOverwritePolicy::default(),
            cancellation,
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
        let (mut partial, download_start_offset) = {
            // Reuse a leftover deterministic local partial from a previous
            // attempt so an interrupted download continues instead of
            // restarting from zero (issue #313).
            let remote_size = remote_metadata.as_ref().and_then(|metadata| metadata.size);
            let resume_offset = match remote_size {
                Some(size) => {
                    let offset = tokio::select! {
                        biased;
                        () = cancellation.cancelled() => return Err(SftpError::Cancelled),
                        offset = find_resumable_download_offset(&mut remote_file, local_parent, size, &local, &remote, pipeline_depth) => offset,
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
                        self.upload_request_timeout,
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
            let partial = match resumed_partial {
                Some(partial) => partial,
                None => {
                    PartialLocalTransfer::begin(
                        local_parent,
                        &remote,
                        &local,
                        overwrite_policy,
                        remote_metadata,
                        self.upload_request_timeout,
                    )
                    .await?
                }
            };
            (partial, start_offset)
        };

        let writer_file =
            partial
                .clone_file_for_write()
                .await
                .map_err(|err| SftpError::DownloadFailed {
                    remote: remote.clone(),
                    local: local.clone(),
                    message: err.to_string(),
                })?;

        let mut writer = PipelinableTransferWriter::new_at_offset(
            writer_file,
            cancellation.clone(),
            &mut on_progress,
            download_start_offset,
        )
        .await;
        #[cfg(test)]
        if self.fail_next_local_download_write {
            writer = writer.with_fail_next_write();
        }
        #[cfg(test)]
        if self.fail_next_local_download_flush {
            writer = writer.with_fail_next_flush();
        }
        let result =
            download_pipelined_to_writer(&mut remote_file, &mut writer, pipeline_depth).await;

        // Drop the writer (and its cloned file handle / any pending write)
        // before rename or abort so cleanup does not race with an open clone.
        let written_bytes = writer.transferred_bytes();
        drop(writer);

        if let Err(err) = result {
            let cancelled =
                matches!(err, DownloadFlowError::Cancelled) || cancellation.is_cancelled();
            if cancelled {
                let _ = partial.abort(true, &mut remote_file).await;
                return Err(SftpError::Cancelled);
            }
            if written_bytes > 0 {
                // INVARIANT: Bytes already written are an ordered prefix of the remote file, so the deterministic partial is resumable (issue #1598).
                partial.mark_keep_on_error();
            }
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
            let result = walk_local_directory_with_options(
                local_path,
                WalkLocalDirectoryOptions {
                    limits: self.directory_walk_limits,
                    ..Default::default()
                },
            )
            .await?;

            // Create the whole remote directory tree exactly once (parents
            // first), including EMPTY directories, before uploading any files
            // — no per-file `create_directory_all` from "/" (issue #312).
            if created.is_none() {
                *created = Some(HashSet::new());
            }
            self.create_directory_all_cached(&remote_root, created)
                .await?;
            for relative_dir in &result.directories {
                let remote_dir = join_remote_path(&remote_root, relative_dir)?;
                self.create_directory_all_cached(&remote_dir, created)
                    .await?;
            }

            let skipped = result.skipped;
            let mut files = Vec::with_capacity(result.files.len());
            let mut remote_destinations = HashSet::new();
            let mut duplicate_remote_destinations = false;
            for entry in result.files {
                let remote_path = join_remote_path(&remote_root, &entry.relative_path)?;
                if !remote_destinations.insert(normalization_insensitive_key(&remote_path)) {
                    duplicate_remote_destinations = true;
                }
                files.push((entry.local_path, remote_path));
            }

            let parallelism = if duplicate_remote_destinations {
                1
            } else {
                self.session.file_parallelism()
            };
            let cancellation = CancellationToken::new();
            let mut pending = files.into_iter();
            let mut in_flight = FuturesUnordered::new();
            let mut first_error = None;
            loop {
                // INVARIANT: Observe every already-completed transfer before
                // admitting more work so a ready failure cannot be overtaken
                // by a successful completion.
                drain_completed_transfer_results::<String, _, _>(&mut in_flight, |result| {
                    match result {
                        Ok(remote_path) => on_file_completed(&remote_path),
                        Err(error) => {
                            if first_error.is_none() {
                                first_error = Some(error);
                                cancellation.cancel();
                            }
                        }
                    }
                })
                .await;
                while first_error.is_none() && in_flight.len() < parallelism {
                    let Some((local_path, remote_path)) = pending.next() else {
                        break;
                    };
                    let cancellation = cancellation.clone();
                    in_flight.push(async move {
                        self.upload_with_defaults_cancellable(
                            &local_path,
                            &remote_path,
                            cancellation,
                        )
                        .await
                        .map(|()| remote_path)
                    });
                }
                let Some(result) = in_flight.next().await else {
                    break;
                };
                match result {
                    Ok(remote_path) => on_file_completed(&remote_path),
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(error);
                            cancellation.cancel();
                        }
                    }
                }
            }
            if let Some(error) = first_error {
                return Err(error);
            }
            if !skipped.is_empty() {
                tracing::warn!(
                    skipped = ?skipped,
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
    /// Reports each remote entry via `on_entry` when it is admitted for transfer
    /// so the caller (e.g. the transfer manager) can enqueue a Pending task.
    /// With parallelism above one, admission can run ahead of completion; a
    /// reported entry can still be cancelled before transferring bytes when an
    /// earlier file fails.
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
            let result =
                walk_remote_directory_with_limits(self, &normalized, self.directory_walk_limits)
                    .await?;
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
            for relative_dir in &result.directories {
                let local_dir = local_root.join(relative_dir);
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

            let mut files = Vec::with_capacity(result.files.len());
            let mut local_destinations = HashSet::new();
            let mut duplicate_local_destinations = false;
            for entry in result.files {
                let local_path = local_root.join(&entry.relative_path);
                ensure_local_path_within_root(&local_root, &local_path).await?;
                if !local_destinations.insert(local_path_identity_key(&local_path).await) {
                    duplicate_local_destinations = true;
                }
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
                files.push((entry, local_path));
            }

            let parallelism = if duplicate_local_destinations {
                1
            } else {
                self.session.file_parallelism()
            };
            let cancellation = CancellationToken::new();
            let mut pending = files.into_iter();
            let mut in_flight = FuturesUnordered::new();
            let mut first_error = None;
            loop {
                // INVARIANT: Observe every already-completed transfer before
                // admitting more work so a ready failure cannot be overtaken
                // by a successful completion.
                drain_completed_transfer_results::<(), _, _>(&mut in_flight, |result| {
                    if let Err(error) = result {
                        if first_error.is_none() {
                            first_error = Some(error);
                            cancellation.cancel();
                        }
                    }
                })
                .await;
                while first_error.is_none() && in_flight.len() < parallelism {
                    let Some((entry, local_path)) = pending.next() else {
                        break;
                    };
                    let remote_path = entry.remote_path.clone();
                    on_entry(entry);
                    let cancellation = cancellation.clone();
                    in_flight.push(async move {
                        self.download_with_defaults_cancellable(
                            &remote_path,
                            &local_path,
                            cancellation,
                        )
                        .await
                    });
                }
                let Some(result) = in_flight.next().await else {
                    break;
                };
                if let Err(error) = result {
                    if first_error.is_none() {
                        first_error = Some(error);
                        cancellation.cancel();
                    }
                }
            }
            if let Some(error) = first_error {
                return Err(error);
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
