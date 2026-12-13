use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use futures_util::stream::{self, StreamExt};
use tokio_util::sync::CancellationToken;

use crate::config::{AppConfig, DirectoryWalkLimits};
use crate::error::{SftpError, TransferError};
use crate::sftp::path::{local_path_identity_key, normalization_insensitive_key};
use crate::sftp::{
    ensure_local_path_within_root, is_local_directory, join_remote_path, local_entry_name,
    normalize_remote_path, parent_remote_path, walk_local_directory_with_options,
    walk_remote_directory_with_limits, SftpClient, WalkLocalDirectoryOptions,
};
use crate::ssh::SshSession;
use crate::transfer_overwrite::TransferOverwritePolicy;

mod retry;

/// Direction of a file transfer task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferDirection {
    Upload,
    Download,
}

/// Lifecycle status of a transfer task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferStatus {
    Pending,
    InProgress,
    Completed,
    Failed { message: String },
    Cancelled,
}

/// Stable SSH endpoint identity associated with a transfer task.
///
/// Unlike a session id, this survives disconnect/reconnect and is used to
/// prevent retrying bytes against a different server or account.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TransferEndpoint {
    pub host: String,
    pub port: u16,
    pub username: String,
}

impl TransferEndpoint {
    pub fn new(host: impl Into<String>, port: u16, username: impl Into<String>) -> Self {
        Self {
            host: host.into().to_lowercase(),
            port,
            username: username.into(),
        }
    }

    pub fn from_session(session: &SshSession) -> Self {
        Self::new(session.host(), session.port(), session.username())
    }

    pub fn label(&self) -> String {
        format!("{}@{}:{}", self.username, self.host, self.port)
    }
}

/// A queued file transfer operation.
#[derive(Debug, Clone)]
pub struct TransferTask {
    pub id: u64,
    /// ID of the SSH session that most recently executed this transfer.
    pub session_id: u64,
    /// Stable endpoint that originally accepted this transfer.
    pub endpoint: TransferEndpoint,
    pub direction: TransferDirection,
    pub local_path: PathBuf,
    pub remote_path: String,
    pub status: TransferStatus,
    pub bytes_transferred: u64,
    pub total_bytes: u64,
}

/// Outcome of a directory (batch) transfer: per-file counts and skipped
/// entries (unreadable during the walk).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BatchResult {
    /// Tasks that completed successfully.
    pub succeeded: u64,
    /// Tasks that finished with a failure.
    pub failed: u64,
    /// Entries that were skipped during the walk and never enqueued.
    pub skipped: u64,
}

enum BatchTaskOutcome {
    Success(TransferTask),
    Error(Option<TransferTask>),
}

/// Transfer tasks that have been registered in the queue but not started yet.
#[derive(Debug)]
pub struct PreparedEntryTasks {
    pub tasks: Vec<TransferTask>,
    /// Directory-walk entries that were skipped before task registration.
    pub skipped: u64,
}

/// Bounded-parallel transfer queue manager.
pub struct TransferManager {
    next_id: AtomicU64,
    retry_count: u32,
    chunk_size: usize,
    download_pipeline_depth: usize,
    file_parallelism: usize,
    directory_walk_limits: DirectoryWalkLimits,
    tasks: Mutex<Vec<TransferTask>>,
    overwrite_policies: Mutex<HashMap<u64, TransferOverwritePolicy>>,
    cancellation_tokens: Mutex<HashMap<u64, CancellationToken>>,
    /// Task ids whose transfer future has not finished yet. `retry_transfer`
    /// refuses to retry a task while it is in this set, so a cancelled task
    /// cannot be re-enqueued while its original future is still unwinding
    /// (which used to revive the cancelled transfer: issue #307).
    in_flight: Mutex<HashSet<u64>>,
    /// Task ids explicitly removed from the queue. Prevents a stale batch loop
    /// from re-registering a task after clear-all or clear-completed.
    removed_task_ids: Mutex<HashSet<u64>>,
    /// Fixed backoff delay in milliseconds between retries, used by tests to
    /// avoid real sleeping. `None` uses the exponential jittered backoff.
    #[cfg(test)]
    backoff_override_ms: Option<u64>,
    /// Signals entry into the retry wait, after the failed attempt has settled.
    #[cfg(test)]
    backoff_started: tokio::sync::Notify,
}

impl TransferManager {
    /// Creates a manager using retry settings from application config.
    pub fn new(config: &AppConfig) -> Self {
        Self {
            next_id: AtomicU64::new(1),
            retry_count: config.transfer_retry_count,
            chunk_size: config.transfer_chunk_size_bytes,
            download_pipeline_depth: config.transfer_download_pipeline_depth,
            file_parallelism: crate::config::clamp_transfer_file_parallelism(
                config.transfer_file_parallelism,
            ),
            directory_walk_limits: config.directory_walk_limits(),
            tasks: Mutex::new(Vec::new()),
            overwrite_policies: Mutex::new(HashMap::new()),
            cancellation_tokens: Mutex::new(HashMap::new()),
            in_flight: Mutex::new(HashSet::new()),
            removed_task_ids: Mutex::new(HashSet::new()),
            #[cfg(test)]
            backoff_override_ms: None,
            #[cfg(test)]
            backoff_started: tokio::sync::Notify::new(),
        }
    }

    /// Returns a snapshot of all transfer tasks.
    pub fn get_transfer_queue(&self) -> Vec<TransferTask> {
        self.tasks
            .lock()
            .map(|tasks| tasks.clone())
            .unwrap_or_default()
    }

    /// Removes completed, failed, and cancelled tasks from the queue.
    pub fn clear_completed_transfers(&self) {
        if let Ok(mut tasks) = self.tasks.lock() {
            let mut retained_ids = HashSet::new();
            let mut removed_ids = HashSet::new();
            tasks.retain(|task| {
                let retain = matches!(
                    task.status,
                    TransferStatus::Pending | TransferStatus::InProgress
                );
                if retain {
                    retained_ids.insert(task.id);
                } else {
                    removed_ids.insert(task.id);
                }
                retain
            });
            if let Ok(mut removed) = self.removed_task_ids.lock() {
                removed.extend(removed_ids);
            }
            if let Ok(mut policies) = self.overwrite_policies.lock() {
                policies.retain(|task_id, _| retained_ids.contains(task_id));
            }
        }
    }

    /// Removes every task from the queue, cancelling active transfers first.
    pub fn clear_all_transfers(&self) -> Result<(), TransferError> {
        let mut tasks = self
            .tasks
            .lock()
            .map_err(|_| TransferError::TaskNotFound { task_id: 0 })?;
        let mut flags = self
            .cancellation_tokens
            .lock()
            .map_err(|_| TransferError::TaskNotFound { task_id: 0 })?;

        for task in tasks.iter_mut() {
            if !matches!(
                task.status,
                TransferStatus::Pending | TransferStatus::InProgress
            ) {
                continue;
            }
            flags
                .entry(task.id)
                .or_insert_with(CancellationToken::new)
                .cancel();
            task.status = TransferStatus::Cancelled;
        }
        if let Ok(mut removed) = self.removed_task_ids.lock() {
            removed.extend(tasks.iter().map(|task| task.id));
        }
        tasks.clear();
        if let Ok(mut policies) = self.overwrite_policies.lock() {
            policies.clear();
        }

        Ok(())
    }

    /// Re-enqueues a failed or cancelled transfer task.
    pub async fn retry_transfer(
        &self,
        session: &SshSession,
        session_id: u64,
        task_id: u64,
    ) -> Result<TransferTask, TransferError> {
        // Atomically verify the task is retryable and remove it so concurrent
        // retries of the same id cannot both enqueue a replacement (issue #757).
        let (task, overwrite_policy) = self
            .remove_retryable_task(task_id)
            .ok_or(TransferError::TaskNotFound { task_id })?;

        let session_endpoint = TransferEndpoint::from_session(session);
        if let Err(error) =
            Self::validate_endpoint_match(task_id, &task.endpoint, &session_endpoint)
        {
            self.restore_removed_task(task, overwrite_policy);
            return Err(error);
        }

        // Reject the retry while the original transfer future is still
        // unwinding. `cancel_transfer` flips the task status synchronously but
        // the future itself keeps running until it observes the cancellation;
        // re-enqueueing here would start a second transfer against the same
        // destination while the first one is still active (issue #307).
        if self.is_in_flight(task_id) {
            // Restore the task so a later retry (after the future unwinds)
            // can still find it.
            self.restore_removed_task(task, overwrite_policy);
            return Err(TransferError::TaskStillRunning { task_id });
        }
        // Once the original future has settled, its cancellation token cannot
        // belong to a live transfer. Remove any stale entry left by a task that
        // was cancelled before it started; captured clones still retain their
        // cancellation state independently of this map.
        if let Ok(mut tokens) = self.cancellation_tokens.lock() {
            tokens.remove(&task_id);
        }

        match task.direction {
            TransferDirection::Upload => {
                self.enqueue_upload_for_session_with_policy(
                    session,
                    session_id,
                    &task.local_path,
                    &task.remote_path,
                    overwrite_policy,
                )
                .await
            }
            TransferDirection::Download => {
                self.enqueue_download_for_session_with_policy(
                    session,
                    session_id,
                    &task.remote_path,
                    &task.local_path,
                    overwrite_policy,
                )
                .await
            }
        }
    }

    /// Cancels every pending or in-progress transfer task owned by a session.
    ///
    /// Used when a session is being torn down (explicit disconnect, connection
    /// loss) so transfers keep writing to a server the user has left (issue #570).
    pub fn cancel_session_transfers(&self, session_id: u64) {
        let task_ids: Vec<u64> = self
            .get_transfer_queue()
            .into_iter()
            .filter(|task| {
                task.session_id == session_id
                    && matches!(
                        task.status,
                        TransferStatus::Pending | TransferStatus::InProgress
                    )
            })
            .map(|task| task.id)
            .collect();
        for task_id in task_ids {
            let _ = self.cancel_transfer(task_id);
        }
    }

    /// Returns the session id that most recently executed the given task.
    pub fn task_session_id(&self, task_id: u64) -> Option<u64> {
        self.tasks.lock().ok().and_then(|tasks| {
            tasks
                .iter()
                .find(|task| task.id == task_id)
                .map(|t| t.session_id)
        })
    }

    /// Returns the stable endpoint identity that originally accepted the task.
    pub fn task_endpoint(&self, task_id: u64) -> Option<TransferEndpoint> {
        self.tasks.lock().ok().and_then(|tasks| {
            tasks
                .iter()
                .find(|task| task.id == task_id)
                .map(|task| task.endpoint.clone())
        })
    }

    /// Validates that a retry through `session` targets the task's original endpoint.
    pub fn validate_retry_endpoint(
        &self,
        session: &SshSession,
        task_id: u64,
    ) -> Result<(), TransferError> {
        let task_endpoint = self
            .task_endpoint(task_id)
            .ok_or(TransferError::TaskNotFound { task_id })?;
        let session_endpoint = TransferEndpoint::from_session(session);
        Self::validate_endpoint_match(task_id, &task_endpoint, &session_endpoint)
    }

    fn validate_endpoint_match(
        task_id: u64,
        task_endpoint: &TransferEndpoint,
        session_endpoint: &TransferEndpoint,
    ) -> Result<(), TransferError> {
        if task_endpoint == session_endpoint {
            return Ok(());
        }
        Err(TransferError::EndpointMismatch {
            task_id,
            task_endpoint: task_endpoint.label(),
            session_endpoint: session_endpoint.label(),
        })
    }

    /// Cancels a pending or in-progress transfer task.
    pub fn cancel_transfer(&self, task_id: u64) -> Result<(), TransferError> {
        let mut tasks = self
            .tasks
            .lock()
            .map_err(|_| TransferError::TaskNotFound { task_id })?;

        let task = tasks
            .iter_mut()
            .find(|task| task.id == task_id)
            .ok_or(TransferError::TaskNotFound { task_id })?;

        match task.status {
            TransferStatus::Pending | TransferStatus::InProgress => {
                self.request_cancellation(task_id);
                task.status = TransferStatus::Cancelled;
                Ok(())
            }
            _ => Err(TransferError::TaskNotFound { task_id }),
        }
    }

    #[cfg(test)]
    fn insert_task(&self, task: TransferTask) {
        self.register_task(task, TransferOverwritePolicy::default());
    }

    fn register_task(&self, task: TransferTask, overwrite_policy: TransferOverwritePolicy) {
        if let Ok(mut tasks) = self.tasks.lock() {
            if let Ok(removed) = self.removed_task_ids.lock() {
                if removed.contains(&task.id) {
                    return;
                }
            }
            if let Ok(mut policies) = self.overwrite_policies.lock() {
                policies.insert(task.id, overwrite_policy);
                tasks.push(task);
            }
        }
    }

    /// Publishes a prepared batch atomically with respect to cancellation and clearing.
    fn register_prepared_tasks<'a>(
        &self,
        prepared: impl IntoIterator<Item = &'a TransferTask>,
        overwrite_policy: TransferOverwritePolicy,
    ) {
        // Match clear_all_transfers' lock order. Keep the queue locked for the
        // whole batch so a clear cannot remove a prefix and leave the rest queued.
        let Ok(mut tasks) = self.tasks.lock() else {
            return;
        };
        let Ok(mut flags) = self.cancellation_tokens.lock() else {
            return;
        };
        let Ok(removed) = self.removed_task_ids.lock() else {
            return;
        };
        let Ok(mut policies) = self.overwrite_policies.lock() else {
            return;
        };

        for task in prepared {
            if removed.contains(&task.id) {
                continue;
            }
            flags.entry(task.id).or_insert_with(CancellationToken::new);
            policies.insert(task.id, overwrite_policy);
            tasks.push(task.clone());
        }
    }

    /// Atomically verifies that `task_id` refers to a failed or cancelled task
    /// and removes it from the queue. Returns `None` when the task is missing,
    /// not retryable, or already removed by a concurrent retry (issue #757).
    fn remove_retryable_task(
        &self,
        task_id: u64,
    ) -> Option<(TransferTask, TransferOverwritePolicy)> {
        let mut tasks = self.tasks.lock().ok()?;
        let index = tasks.iter().position(|task| task.id == task_id)?;
        let task = tasks[index].clone();
        match task.status {
            TransferStatus::Failed { .. } | TransferStatus::Cancelled => {}
            _ => return None,
        }
        tasks.remove(index);
        let policy = self
            .overwrite_policies
            .lock()
            .ok()
            .and_then(|mut policies| policies.remove(&task_id))
            .unwrap_or_default();
        Some((task, policy))
    }

    /// Puts a previously removed task back into the queue when a retry was
    /// rejected after the atomic removal (e.g. still in flight).
    fn restore_removed_task(&self, task: TransferTask, policy: TransferOverwritePolicy) {
        let task_id = task.id;
        if let Ok(mut tasks) = self.tasks.lock() {
            tasks.push(task);
        }
        if let Ok(mut policies) = self.overwrite_policies.lock() {
            policies.insert(task_id, policy);
        }
    }

    fn update_task_status(&self, task_id: u64, status: TransferStatus) {
        if let Ok(mut tasks) = self.tasks.lock() {
            if let Some(task) = tasks.iter_mut().find(|task| task.id == task_id) {
                task.status = status;
            }
        }
    }

    fn set_task_total_bytes(&self, task_id: u64, total_bytes: u64) {
        if let Ok(mut tasks) = self.tasks.lock() {
            if let Some(task) = tasks.iter_mut().find(|task| task.id == task_id) {
                task.total_bytes = total_bytes;
            }
        }
    }

    fn reset_task_progress(&self, task_id: u64) {
        if let Ok(mut tasks) = self.tasks.lock() {
            if let Some(task) = tasks.iter_mut().find(|task| task.id == task_id) {
                task.bytes_transferred = 0;
            }
        }
    }

    fn update_task_progress(&self, task_id: u64, bytes_transferred: u64) {
        if let Ok(mut tasks) = self.tasks.lock() {
            if let Some(task) = tasks.iter_mut().find(|task| task.id == task_id) {
                task.bytes_transferred = bytes_transferred;
            }
        }
    }

    #[cfg(test)]
    fn mark_task_progress_complete(&self, task_id: u64) {
        if let Ok(mut tasks) = self.tasks.lock() {
            if let Some(task) = tasks.iter_mut().find(|task| task.id == task_id) {
                if task.total_bytes > 0 {
                    task.bytes_transferred = task.total_bytes;
                }
            }
        }
    }

    fn find_task(&self, task_id: u64) -> Option<TransferTask> {
        self.tasks
            .lock()
            .ok()
            .and_then(|tasks| tasks.iter().find(|task| task.id == task_id).cloned())
    }

    fn register_cancellation_token(&self, task_id: u64) {
        if let Ok(mut flags) = self.cancellation_tokens.lock() {
            flags.entry(task_id).or_insert_with(CancellationToken::new);
        }
    }

    #[cfg(test)]
    fn remove_cancellation_token(&self, task_id: u64) {
        if let Ok(mut flags) = self.cancellation_tokens.lock() {
            flags.remove(&task_id);
        }
    }

    /// Returns the cancellation token for a task, or a fresh uncancelled
    /// token when the task has not registered one. Callers capture this clone
    /// once rather than re-looking-up by id: a removed map entry would
    /// otherwise silently revive the cancellation state (issue #307).
    fn cancellation_token(&self, task_id: u64) -> CancellationToken {
        self.cancellation_tokens
            .lock()
            .ok()
            .and_then(|tokens| tokens.get(&task_id).cloned())
            .unwrap_or_default()
    }

    fn request_cancellation(&self, task_id: u64) {
        if let Ok(mut tokens) = self.cancellation_tokens.lock() {
            tokens
                .entry(task_id)
                .or_insert_with(CancellationToken::new)
                .cancel();
        }
    }

    fn is_cancelled(&self, task_id: u64) -> bool {
        self.cancellation_token(task_id).is_cancelled()
    }

    fn mark_in_flight(&self, task_id: u64) {
        if let Ok(mut in_flight) = self.in_flight.lock() {
            in_flight.insert(task_id);
        }
    }

    fn is_in_flight(&self, task_id: u64) -> bool {
        self.in_flight
            .lock()
            .ok()
            .is_some_and(|in_flight| in_flight.contains(&task_id))
    }

    /// Returns the final task snapshot while holding the queue lock, so a
    /// concurrent clear cannot replace the result with a stale Pending task.
    fn finalize_task_result(
        &self,
        task_id: u64,
        result: Result<(), TransferError>,
    ) -> Result<TransferTask, TransferError> {
        let mut tasks = self
            .tasks
            .lock()
            .map_err(|_| TransferError::TaskNotFound { task_id })?;
        let mut flags = self
            .cancellation_tokens
            .lock()
            .map_err(|_| TransferError::TaskNotFound { task_id })?;
        let mut in_flight = self
            .in_flight
            .lock()
            .map_err(|_| TransferError::TaskNotFound { task_id })?;

        let was_cancelled = flags
            .get(&task_id)
            .map(CancellationToken::is_cancelled)
            .unwrap_or(false);
        flags.remove(&task_id);
        in_flight.remove(&task_id);

        let Some(task) = tasks.iter_mut().find(|task| task.id == task_id) else {
            // Preserve transfer errors (especially cleanup failures) even if
            // the task was cleared, but never report success without a task.
            return result.and(Err(TransferError::TaskNotFound { task_id }));
        };

        let final_status = match (&result, was_cancelled) {
            (Ok(()), true) => TransferStatus::Completed,
            (Err(TransferError::Cancelled), true) => TransferStatus::Cancelled,
            // A cancel raced with an actual partial-file cleanup failure.
            (Err(TransferError::CleanupFailed { message }), true) => TransferStatus::Failed {
                message: TransferError::CleanupFailed {
                    message: message.clone(),
                }
                .to_string(),
            },
            // Any other error that surfaces after a cancel is reported as
            // itself, never relabeled as a cleanup failure (issue #319).
            (Err(err), true) => TransferStatus::Failed {
                message: err.to_string(),
            },
            (Ok(()), false) => {
                if task.total_bytes > 0 {
                    task.bytes_transferred = task.total_bytes;
                }
                TransferStatus::Completed
            }
            (Err(TransferError::Cancelled), false) => TransferStatus::Cancelled,
            (Err(err), false) => TransferStatus::Failed {
                message: err.to_string(),
            },
        };
        task.status = final_status;

        result.map(|()| task.clone())
    }

    /// Enqueues and immediately executes a single upload task.
    pub async fn enqueue_upload(
        &self,
        session: &SshSession,
        local_path: impl AsRef<Path>,
        remote_path: impl Into<String>,
    ) -> Result<TransferTask, TransferError> {
        self.enqueue_upload_for_session(session, 0, local_path, remote_path)
            .await
    }

    /// Enqueues an upload and associates it with the originating SSH session.
    pub async fn enqueue_upload_for_session(
        &self,
        session: &SshSession,
        session_id: u64,
        local_path: impl AsRef<Path>,
        remote_path: impl Into<String>,
    ) -> Result<TransferTask, TransferError> {
        self.enqueue_upload_for_session_with_policy(
            session,
            session_id,
            local_path,
            remote_path,
            TransferOverwritePolicy::default(),
        )
        .await
    }

    pub async fn enqueue_upload_with_policy(
        &self,
        session: &SshSession,
        local_path: impl AsRef<Path>,
        remote_path: impl Into<String>,
        overwrite_policy: TransferOverwritePolicy,
    ) -> Result<TransferTask, TransferError> {
        self.enqueue_upload_for_session_with_policy(
            session,
            0,
            local_path,
            remote_path,
            overwrite_policy,
        )
        .await
    }

    pub async fn enqueue_upload_for_session_with_policy(
        &self,
        session: &SshSession,
        session_id: u64,
        local_path: impl AsRef<Path>,
        remote_path: impl Into<String>,
        overwrite_policy: TransferOverwritePolicy,
    ) -> Result<TransferTask, TransferError> {
        let task = self.make_task(
            session_id,
            session,
            TransferDirection::Upload,
            local_path.as_ref(),
            &remote_path.into(),
        );
        self.run_upload_task(session, task, overwrite_policy).await
    }

    /// Builds a Pending task without registering it.
    fn make_task(
        &self,
        session_id: u64,
        session: &SshSession,
        direction: TransferDirection,
        local_path: &Path,
        remote_path: &str,
    ) -> TransferTask {
        TransferTask {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            session_id,
            endpoint: TransferEndpoint::from_session(session),
            direction,
            local_path: local_path.to_path_buf(),
            remote_path: remote_path.to_string(),
            status: TransferStatus::Pending,
            bytes_transferred: 0,
            total_bytes: 0,
        }
    }

    /// Registers an already-built task and executes it to completion.
    async fn run_upload_task(
        &self,
        session: &SshSession,
        task: TransferTask,
        overwrite_policy: TransferOverwritePolicy,
    ) -> Result<TransferTask, TransferError> {
        let task_id = task.id;
        let local_path = task.local_path.clone();
        let remote_path = task.remote_path.clone();

        if self.find_task(task_id).is_none() {
            self.register_task(task, overwrite_policy);
        }
        if self.find_task(task_id).is_none() {
            return Err(TransferError::TaskNotFound { task_id });
        }
        self.register_cancellation_token(task_id);
        self.mark_in_flight(task_id);
        self.update_task_status(task_id, TransferStatus::InProgress);

        if self.is_cancelled(task_id) {
            self.finalize_task_result(task_id, Err(TransferError::Cancelled))?;
        }

        let result = self
            .run_upload_with_retries(
                session,
                task_id,
                &local_path,
                &remote_path,
                overwrite_policy,
            )
            .await;

        self.finalize_task_result(task_id, result)
    }

    /// Enqueues and immediately executes a single download task.
    pub async fn enqueue_download(
        &self,
        session: &SshSession,
        remote_path: impl Into<String>,
        local_path: impl AsRef<Path>,
    ) -> Result<TransferTask, TransferError> {
        self.enqueue_download_for_session(session, 0, remote_path, local_path)
            .await
    }

    /// Enqueues a download and associates it with the originating SSH session.
    pub async fn enqueue_download_for_session(
        &self,
        session: &SshSession,
        session_id: u64,
        remote_path: impl Into<String>,
        local_path: impl AsRef<Path>,
    ) -> Result<TransferTask, TransferError> {
        self.enqueue_download_for_session_with_policy(
            session,
            session_id,
            remote_path,
            local_path,
            TransferOverwritePolicy::default(),
        )
        .await
    }

    pub async fn enqueue_download_with_policy(
        &self,
        session: &SshSession,
        remote_path: impl Into<String>,
        local_path: impl AsRef<Path>,
        overwrite_policy: TransferOverwritePolicy,
    ) -> Result<TransferTask, TransferError> {
        self.enqueue_download_for_session_with_policy(
            session,
            0,
            remote_path,
            local_path,
            overwrite_policy,
        )
        .await
    }

    pub async fn enqueue_download_for_session_with_policy(
        &self,
        session: &SshSession,
        session_id: u64,
        remote_path: impl Into<String>,
        local_path: impl AsRef<Path>,
        overwrite_policy: TransferOverwritePolicy,
    ) -> Result<TransferTask, TransferError> {
        let task = self.make_task(
            session_id,
            session,
            TransferDirection::Download,
            local_path.as_ref(),
            &remote_path.into(),
        );
        self.run_download_task(session, task, overwrite_policy)
            .await
    }

    /// Registers an already-built task and executes it to completion.
    async fn run_download_task(
        &self,
        session: &SshSession,
        task: TransferTask,
        overwrite_policy: TransferOverwritePolicy,
    ) -> Result<TransferTask, TransferError> {
        let task_id = task.id;
        let local_path = task.local_path.clone();
        let remote_path = task.remote_path.clone();

        if self.find_task(task_id).is_none() {
            self.register_task(task, overwrite_policy);
        }
        if self.find_task(task_id).is_none() {
            return Err(TransferError::TaskNotFound { task_id });
        }
        self.register_cancellation_token(task_id);
        self.mark_in_flight(task_id);
        self.update_task_status(task_id, TransferStatus::InProgress);

        if self.is_cancelled(task_id) {
            self.finalize_task_result(task_id, Err(TransferError::Cancelled))?;
        }

        let result = self
            .run_download_with_retries(
                session,
                task_id,
                &remote_path,
                &local_path,
                overwrite_policy,
            )
            .await;

        self.finalize_task_result(task_id, result)
    }

    /// Enqueues and executes upload tasks for a local file or directory tree.
    ///
    /// All discovered files are registered as `Pending` tasks first (so they
    /// are immediately visible in the queue), then executed with bounded
    /// file-level parallelism. A per-file transfer failure does NOT abort the batch: the task is left
    /// `Failed` and remaining files still transfer (issue #311). A
    /// [`BatchResult`] summarizes success / failure / skipped counts.
    pub async fn enqueue_upload_entry(
        &self,
        session: &SshSession,
        local_path: impl AsRef<std::path::Path>,
        remote_directory: impl Into<String>,
    ) -> Result<(Vec<TransferTask>, BatchResult), TransferError> {
        self.enqueue_upload_entry_for_session(session, 0, local_path, remote_directory)
            .await
    }

    pub async fn enqueue_upload_entry_for_session(
        &self,
        session: &SshSession,
        session_id: u64,
        local_path: impl AsRef<std::path::Path>,
        remote_directory: impl Into<String>,
    ) -> Result<(Vec<TransferTask>, BatchResult), TransferError> {
        self.enqueue_upload_entry_for_session_with_policy(
            session,
            session_id,
            local_path,
            remote_directory,
            TransferOverwritePolicy::default(),
        )
        .await
    }

    pub async fn enqueue_upload_entry_with_policy(
        &self,
        session: &SshSession,
        local_path: impl AsRef<std::path::Path>,
        remote_directory: impl Into<String>,
        overwrite_policy: TransferOverwritePolicy,
    ) -> Result<(Vec<TransferTask>, BatchResult), TransferError> {
        self.enqueue_upload_entry_for_session_with_policy(
            session,
            0,
            local_path,
            remote_directory,
            overwrite_policy,
        )
        .await
    }

    pub async fn enqueue_upload_entry_for_session_with_policy(
        &self,
        session: &SshSession,
        session_id: u64,
        local_path: impl AsRef<std::path::Path>,
        remote_directory: impl Into<String>,
        overwrite_policy: TransferOverwritePolicy,
    ) -> Result<(Vec<TransferTask>, BatchResult), TransferError> {
        let prepared = self
            .prepare_upload_entry_for_session_with_policy(
                session,
                session_id,
                local_path,
                remote_directory,
                overwrite_policy,
            )
            .await?;
        self.execute_upload_tasks(session, prepared.tasks, overwrite_policy)
            .await
            .map(|(tasks, mut batch)| {
                batch.skipped = prepared.skipped;
                (tasks, batch)
            })
    }

    /// Validates an upload entry and registers its transfer tasks without starting them.
    ///
    /// This lets an FFI caller observe queue-registration errors synchronously while the
    /// potentially long transfer itself remains on a background task (issue #867).
    pub async fn prepare_upload_entry_for_session_with_policy(
        &self,
        session: &SshSession,
        session_id: u64,
        local_path: impl AsRef<std::path::Path>,
        remote_directory: impl Into<String>,
        overwrite_policy: TransferOverwritePolicy,
    ) -> Result<PreparedEntryTasks, TransferError> {
        let local_path = local_path.as_ref();
        let remote_directory = remote_directory.into();
        let client = SftpClient::new(session);

        if is_local_directory(local_path)
            .await
            .map_err(transfer_error_from_sftp)?
        {
            let directory_name = local_entry_name(local_path);
            let remote_root =
                join_remote_path(&remote_directory, std::path::Path::new(&directory_name))
                    .map_err(transfer_error_from_sftp)?;
            let result = walk_local_directory_with_options(
                local_path,
                WalkLocalDirectoryOptions {
                    limits: self.directory_walk_limits,
                    ..Default::default()
                },
            )
            .await
            .map_err(transfer_error_from_sftp)?;

            let mut created_dirs = Some(HashSet::new());
            client
                .create_directory_all_cached(&remote_root, &mut created_dirs)
                .await
                .map_err(transfer_error_from_sftp)?;

            for relative_dir in &result.directories {
                let remote_dir = join_remote_path(&remote_root, relative_dir)
                    .map_err(transfer_error_from_sftp)?;
                client
                    .create_directory_all_cached(&remote_dir, &mut created_dirs)
                    .await
                    .map_err(transfer_error_from_sftp)?;
            }

            let tasks: Vec<TransferTask> = result
                .files
                .iter()
                .map(|entry| {
                    join_remote_path(&remote_root, &entry.relative_path)
                        .map_err(transfer_error_from_sftp)
                        .map(|remote_path| {
                            self.make_task(
                                session_id,
                                session,
                                TransferDirection::Upload,
                                &entry.local_path,
                                &remote_path,
                            )
                        })
                })
                .collect::<Result<_, _>>()?;

            for task in &tasks {
                if let Some(parent) =
                    parent_remote_path(&task.remote_path).map_err(transfer_error_from_sftp)?
                {
                    client
                        .create_directory_all_cached(&parent, &mut created_dirs)
                        .await
                        .map_err(transfer_error_from_sftp)?;
                }
            }

            self.register_prepared_tasks(&tasks, overwrite_policy);

            return Ok(PreparedEntryTasks {
                tasks,
                skipped: result.skipped.len() as u64,
            });
        }

        let remote_path = join_remote_path(
            &remote_directory,
            std::path::Path::new(&local_entry_name(local_path)),
        )
        .map_err(transfer_error_from_sftp)?;
        if let Some(parent) = parent_remote_path(&remote_path).map_err(transfer_error_from_sftp)? {
            client
                .create_directory_all(&parent)
                .await
                .map_err(transfer_error_from_sftp)?;
        }
        let task = self.make_task(
            session_id,
            session,
            TransferDirection::Upload,
            local_path,
            &remote_path,
        );
        self.register_prepared_tasks(std::iter::once(&task), overwrite_policy);
        Ok(PreparedEntryTasks {
            tasks: vec![task],
            skipped: 0,
        })
    }

    async fn execute_task_batch<F, Fut>(
        &self,
        tasks: Vec<TransferTask>,
        parallelism: usize,
        execute: F,
    ) -> Result<(Vec<TransferTask>, BatchResult), TransferError>
    where
        F: Fn(TransferTask) -> Fut,
        Fut: Future<Output = Result<TransferTask, TransferError>>,
    {
        let outcomes: Vec<(usize, BatchTaskOutcome)> = stream::iter(tasks.into_iter().enumerate())
            .map(|(index, task)| {
                let task_id = task.id;
                let execution = execute(task);
                async move {
                    let outcome = match execution.await {
                        Ok(final_task) => BatchTaskOutcome::Success(final_task),
                        Err(_) => BatchTaskOutcome::Error(self.find_task(task_id)),
                    };
                    (index, outcome)
                }
            })
            .buffer_unordered(parallelism)
            .collect()
            .await;

        let mut ordered = outcomes;
        ordered.sort_unstable_by_key(|(index, _)| *index);
        let mut batch = BatchResult::default();
        let mut executed = Vec::with_capacity(ordered.len());
        for (_, outcome) in ordered {
            match outcome {
                BatchTaskOutcome::Success(final_task) => {
                    match final_task.status {
                        TransferStatus::Completed => batch.succeeded += 1,
                        TransferStatus::Cancelled | TransferStatus::Failed { .. } => {
                            batch.failed += 1
                        }
                        _ => {}
                    }
                    executed.push(final_task);
                }
                BatchTaskOutcome::Error(current) => {
                    batch.failed += 1;
                    if let Some(current) = current {
                        executed.push(current);
                    }
                }
            }
        }
        Ok((executed, batch))
    }

    pub async fn execute_upload_tasks(
        &self,
        session: &SshSession,
        tasks: Vec<TransferTask>,
        overwrite_policy: TransferOverwritePolicy,
    ) -> Result<(Vec<TransferTask>, BatchResult), TransferError> {
        let parallelism = if has_duplicate_remote_destinations(&tasks) {
            1
        } else {
            self.file_parallelism
        };
        self.execute_task_batch(tasks, parallelism, |task| {
            self.run_upload_task(session, task, overwrite_policy)
        })
        .await
    }

    /// Enqueues and executes download tasks for a remote file or directory tree.
    ///
    /// All discovered files are registered as `Pending` first, then executed with
    /// bounded file-level parallelism; a per-file failure does not abort the batch (issue #311).
    pub async fn enqueue_download_entry(
        &self,
        session: &SshSession,
        remote_path: impl Into<String>,
        local_directory: impl AsRef<std::path::Path>,
    ) -> Result<(Vec<TransferTask>, BatchResult), TransferError> {
        self.enqueue_download_entry_for_session(session, 0, remote_path, local_directory)
            .await
    }

    pub async fn enqueue_download_entry_for_session(
        &self,
        session: &SshSession,
        session_id: u64,
        remote_path: impl Into<String>,
        local_directory: impl AsRef<std::path::Path>,
    ) -> Result<(Vec<TransferTask>, BatchResult), TransferError> {
        self.enqueue_download_entry_for_session_with_policy(
            session,
            session_id,
            remote_path,
            local_directory,
            TransferOverwritePolicy::default(),
        )
        .await
    }

    pub async fn enqueue_download_entry_with_policy(
        &self,
        session: &SshSession,
        remote_path: impl Into<String>,
        local_directory: impl AsRef<std::path::Path>,
        overwrite_policy: TransferOverwritePolicy,
    ) -> Result<(Vec<TransferTask>, BatchResult), TransferError> {
        self.enqueue_download_entry_for_session_with_policy(
            session,
            0,
            remote_path,
            local_directory,
            overwrite_policy,
        )
        .await
    }

    pub async fn enqueue_download_entry_for_session_with_policy(
        &self,
        session: &SshSession,
        session_id: u64,
        remote_path: impl Into<String>,
        local_directory: impl AsRef<std::path::Path>,
        overwrite_policy: TransferOverwritePolicy,
    ) -> Result<(Vec<TransferTask>, BatchResult), TransferError> {
        let prepared = self
            .prepare_download_entry_for_session_with_policy(
                session,
                session_id,
                remote_path,
                local_directory,
                overwrite_policy,
            )
            .await?;
        self.execute_download_tasks(session, prepared.tasks, overwrite_policy)
            .await
            .map(|(tasks, mut batch)| {
                batch.skipped = prepared.skipped;
                (tasks, batch)
            })
    }

    /// Validates a download entry and registers its transfer tasks without starting them.
    ///
    /// This lets an FFI caller observe queue-registration errors synchronously while the
    /// potentially long transfer itself remains on a background task (issue #867).
    pub async fn prepare_download_entry_for_session_with_policy(
        &self,
        session: &SshSession,
        session_id: u64,
        remote_path: impl Into<String>,
        local_directory: impl AsRef<std::path::Path>,
        overwrite_policy: TransferOverwritePolicy,
    ) -> Result<PreparedEntryTasks, TransferError> {
        let remote_path = remote_path.into();
        let local_directory = local_directory.as_ref();
        let normalized = normalize_remote_path(&remote_path).map_err(transfer_error_from_sftp)?;
        let client = SftpClient::new(session);

        if client
            .remote_is_directory(&normalized)
            .await
            .map_err(transfer_error_from_sftp)?
        {
            let directory_name = normalized
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
                .unwrap_or("download");
            let local_root = local_directory.join(directory_name);
            let result =
                walk_remote_directory_with_limits(&client, &normalized, self.directory_walk_limits)
                    .await
                    .map_err(transfer_error_from_sftp)?;
            tokio::fs::create_dir_all(&local_root)
                .await
                .map_err(|err| transfer_error_from_message(err.to_string()))?;

            let mut created_dirs = HashSet::new();
            created_dirs.insert(local_root.clone());
            for relative_dir in &result.directories {
                let local_dir = local_root.join(relative_dir);
                ensure_local_path_within_root(&local_root, &local_dir)
                    .await
                    .map_err(transfer_error_from_sftp)?;
                tokio::fs::create_dir_all(&local_dir)
                    .await
                    .map_err(|err| transfer_error_from_message(err.to_string()))?;
                created_dirs.insert(local_dir);
            }

            let mut tasks = Vec::with_capacity(result.files.len());
            for entry in &result.files {
                let local_path = local_root.join(&entry.relative_path);
                ensure_local_path_within_root(&local_root, &local_path)
                    .await
                    .map_err(transfer_error_from_sftp)?;
                tasks.push(self.make_task(
                    session_id,
                    session,
                    TransferDirection::Download,
                    &local_path,
                    &entry.remote_path,
                ));
            }

            for task in &tasks {
                if let Some(parent) = task.local_path.parent() {
                    if created_dirs.contains(parent) {
                        continue;
                    }
                    tokio::fs::create_dir_all(parent)
                        .await
                        .map_err(|err| transfer_error_from_message(err.to_string()))?;
                    created_dirs.insert(parent.to_path_buf());
                }
            }

            self.register_prepared_tasks(&tasks, overwrite_policy);

            return Ok(PreparedEntryTasks {
                tasks,
                skipped: result.skipped.len() as u64,
            });
        }

        let file_name = normalized
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or("download");
        let local_path = local_directory.join(file_name);
        let task = self.make_task(
            session_id,
            session,
            TransferDirection::Download,
            &local_path,
            &normalized,
        );
        self.register_prepared_tasks(std::iter::once(&task), overwrite_policy);
        Ok(PreparedEntryTasks {
            tasks: vec![task],
            skipped: 0,
        })
    }

    pub async fn execute_download_tasks(
        &self,
        session: &SshSession,
        tasks: Vec<TransferTask>,
        overwrite_policy: TransferOverwritePolicy,
    ) -> Result<(Vec<TransferTask>, BatchResult), TransferError> {
        let parallelism = if has_duplicate_local_destinations(&tasks).await {
            1
        } else {
            self.file_parallelism
        };
        self.execute_task_batch(tasks, parallelism, |task| {
            self.run_download_task(session, task, overwrite_policy)
        })
        .await
    }

    #[cfg(test)]
    fn make_test_task(
        &self,
        session_id: u64,
        direction: TransferDirection,
        local_path: &Path,
        remote_path: &str,
    ) -> TransferTask {
        TransferTask {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            session_id,
            endpoint: TransferEndpoint::new("example.com", 22, "test"),
            direction,
            local_path: local_path.to_path_buf(),
            remote_path: remote_path.to_string(),
            status: TransferStatus::Pending,
            bytes_transferred: 0,
            total_bytes: 0,
        }
    }
}

fn transfer_error_from_sftp(error: SftpError) -> TransferError {
    match error {
        SftpError::Cancelled => TransferError::Cancelled,
        other => TransferError::Sftp(other),
    }
}

/// Duplicate upload destinations must stay input-ordered so overwrite checks
/// observe earlier completions. Case and Unicode normalization are folded
/// conservatively because remote filesystems do not advertise those rules.
fn has_duplicate_remote_destinations(tasks: &[TransferTask]) -> bool {
    let mut seen = HashSet::new();
    tasks
        .iter()
        .any(|task| !seen.insert(normalization_insensitive_key(&task.remote_path)))
}

/// Duplicate download destinations must stay input-ordered so overwrite checks
/// observe earlier completions. The key resolves existing local symlinks and
/// folds case/Unicode normalization for filesystems such as APFS.
async fn has_duplicate_local_destinations(tasks: &[TransferTask]) -> bool {
    let mut seen = HashSet::new();
    for task in tasks {
        if !seen.insert(local_path_identity_key(&task.local_path).await) {
            return true;
        }
    }
    false
}

fn transfer_error_from_message(message: String) -> TransferError {
    TransferError::RetriesExhausted {
        attempts: 1,
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::retry::{backoff_delay_ms, is_non_retryable_error};
    use crate::error::RemoteStatusCode;

    use crate::sftp::test_server::{spawn_tcp_delay_proxy, TestSftpServer};

    fn test_endpoint() -> TransferEndpoint {
        TransferEndpoint::new("example.com", 22, "test")
    }

    #[test]
    fn creates_monotonic_task_ids() {
        // Issue #839 F33: verify production make_task allocates strictly increasing unique IDs.
        let manager = TransferManager::new(&AppConfig::default());
        let first = manager.make_test_task(
            1,
            TransferDirection::Upload,
            Path::new("/tmp/a.txt"),
            "/remote/a.txt",
        );
        let second = manager.make_test_task(
            1,
            TransferDirection::Download,
            Path::new("/tmp/b.txt"),
            "/remote/b.txt",
        );
        let third = manager.make_test_task(
            2,
            TransferDirection::Upload,
            Path::new("/tmp/c.txt"),
            "/remote/c.txt",
        );
        assert_eq!(first.id, 1);
        assert_eq!(second.id, 2);
        assert_eq!(third.id, 3);
    }

    #[test]
    fn make_task_records_originating_session_id() {
        let manager = TransferManager::new(&AppConfig::default());
        let task = manager.make_test_task(
            42,
            TransferDirection::Upload,
            Path::new("/tmp/file.txt"),
            "/remote/file.txt",
        );

        assert_eq!(task.session_id, 42);
    }

    #[test]
    fn insert_task_records_pending_status() {
        let manager = TransferManager::new(&AppConfig::default());
        let task = TransferTask {
            id: 1,
            session_id: 1,
            endpoint: test_endpoint(),
            direction: TransferDirection::Upload,
            local_path: PathBuf::from("/tmp/file.txt"),
            remote_path: "/remote/file.txt".to_string(),
            status: TransferStatus::Pending,
            bytes_transferred: 0,
            total_bytes: 0,
        };

        manager.insert_task(task);

        let queue = manager.get_transfer_queue();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].status, TransferStatus::Pending);
    }

    #[test]
    fn update_task_status_changes_recorded_task() {
        let manager = TransferManager::new(&AppConfig::default());
        let task = TransferTask {
            id: 42,
            session_id: 1,
            endpoint: test_endpoint(),
            direction: TransferDirection::Download,
            local_path: PathBuf::from("/tmp/file.txt"),
            remote_path: "/remote/file.txt".to_string(),
            status: TransferStatus::Pending,
            bytes_transferred: 0,
            total_bytes: 0,
        };

        manager.insert_task(task);
        manager.update_task_status(42, TransferStatus::InProgress);

        let queue = manager.get_transfer_queue();
        assert_eq!(queue[0].status, TransferStatus::InProgress);
    }

    #[test]
    fn cancel_pending_task_marks_cancelled() {
        let manager = TransferManager::new(&AppConfig::default());
        let task = TransferTask {
            id: 7,
            session_id: 1,
            endpoint: test_endpoint(),
            direction: TransferDirection::Upload,
            local_path: PathBuf::from("/tmp/file.txt"),
            remote_path: "/remote/file.txt".to_string(),
            status: TransferStatus::Pending,
            bytes_transferred: 0,
            total_bytes: 0,
        };

        manager.insert_task(task);
        manager.cancel_transfer(7).unwrap();

        let queue = manager.get_transfer_queue();
        assert_eq!(queue[0].status, TransferStatus::Cancelled);
    }

    #[test]
    fn backoff_delay_is_exponential_and_capped() {
        // Jitter range is 50%..100% of the base delay:
        // first retry 0.5-1s, second 1-2s, third 2-4s.
        let d1 = backoff_delay_ms(1);
        assert!(
            (500..=1_000).contains(&d1),
            "first retry delay should be 0.5-1s: {d1}ms"
        );

        let d2 = backoff_delay_ms(2);
        assert!(
            (1_000..=2_000).contains(&d2),
            "second retry delay should be 1-2s: {d2}ms"
        );

        let d3 = backoff_delay_ms(3);
        assert!(
            (2_000..=4_000).contains(&d3),
            "third retry delay should be 2-4s: {d3}ms"
        );

        for index in [8, 20, 100] {
            let delay = backoff_delay_ms(index);
            assert!(
                (15_000..=30_000).contains(&delay),
                "large retry indexes must be capped at 30s, got {delay}ms (index {index})"
            );
        }
    }

    #[test]
    fn cancel_unknown_task_returns_not_found() {
        let manager = TransferManager::new(&AppConfig::default());
        let err = manager.cancel_transfer(999).unwrap_err();
        assert!(matches!(err, TransferError::TaskNotFound { task_id: 999 }));
    }

    #[test]
    fn cancel_in_progress_task_sets_cancel_token() {
        let manager = TransferManager::new(&AppConfig::default());
        let task = TransferTask {
            id: 8,
            session_id: 1,
            endpoint: test_endpoint(),
            direction: TransferDirection::Upload,
            local_path: PathBuf::from("/tmp/file.txt"),
            remote_path: "/remote/file.txt".to_string(),
            status: TransferStatus::InProgress,
            bytes_transferred: 0,
            total_bytes: 0,
        };

        manager.insert_task(task);
        manager.register_cancellation_token(8);
        manager.cancel_transfer(8).unwrap();

        assert!(manager.is_cancelled(8));
        let queue = manager.get_transfer_queue();
        assert_eq!(queue[0].status, TransferStatus::Cancelled);
    }

    #[test]
    fn sftp_cancelled_maps_to_transfer_cancelled() {
        let err = transfer_error_from_sftp(SftpError::Cancelled);
        assert!(matches!(err, TransferError::Cancelled));
    }

    #[test]
    fn sftp_validation_errors_keep_their_variant() {
        let err = transfer_error_from_sftp(SftpError::InvalidRemotePath {
            path: "../bad".to_string(),
        });
        assert!(matches!(
            err,
            TransferError::Sftp(SftpError::InvalidRemotePath { ref path }) if path == "../bad"
        ));
    }

    #[test]
    fn typed_retryability_is_decided_by_status_code_not_message() {
        // A generic SSH_FX_FAILURE (OpenSSH's "Failure") IS retryable.
        assert!(!is_non_retryable_error(&SftpError::RemoteStatus {
            code: RemoteStatusCode::Failure,
            path: "/upload/file.txt".to_string(),
        }));
        // Typed non-retryable codes short-circuit regardless of message text.
        assert!(is_non_retryable_error(&SftpError::RemoteStatus {
            code: RemoteStatusCode::PermissionDenied,
            path: "/upload/file.txt".to_string(),
        }));
        assert!(is_non_retryable_error(&SftpError::RemoteStatus {
            code: RemoteStatusCode::NoSuchFile,
            path: "/upload/missing.txt".to_string(),
        }));
        assert!(!is_non_retryable_error(&SftpError::RemoteStatus {
            code: RemoteStatusCode::Failure,
            path: "/Documents/failure.txt".to_string(),
        }));
        assert!(is_non_retryable_error(
            &SftpError::DirectoryListingLimitExceeded {
                path: "/tree".to_string(),
                message: "directory listing exceeds 100000 entries".to_string(),
            }
        ));
        // UploadFailed wrapping a permission text remains non-retryable.
        assert!(is_non_retryable_error(&SftpError::UploadFailed {
            local: "/a".to_string(),
            remote: "/b".to_string(),
            message: "permission denied".to_string(),
        }));
    }

    #[test]
    fn cancellation_token_is_captured_and_survives_map_removal() {
        // Given: a task with a registered cancellation token
        let manager = TransferManager::new(&AppConfig::default());
        manager.register_cancellation_token(21);

        // A running transfer captures the token once (issue #307), then the
        // manager signals cancellation through the same shared token.
        let captured = manager.cancellation_token(21);
        manager.request_cancellation(21);
        assert!(captured.is_cancelled());

        // When: the task becomes terminal and the map entry is removed
        manager.remove_cancellation_token(21);
        assert!(
            !manager.is_cancelled(21),
            "id-based lookup now returns false"
        );

        // Then: the captured clone still reflects the original cancellation, so
        // a cancelled future cannot be revived by the token's removal.
        assert!(
            captured.is_cancelled(),
            "the captured token must stay cancelled after map removal"
        );
    }

    #[test]
    fn finalize_clears_in_flight_marking() {
        let manager = TransferManager::new(&AppConfig::default());
        let task = TransferTask {
            id: 23,
            session_id: 1,
            endpoint: test_endpoint(),
            direction: TransferDirection::Upload,
            local_path: PathBuf::from("/tmp/file.txt"),
            remote_path: "/remote/file.txt".to_string(),
            status: TransferStatus::InProgress,
            bytes_transferred: 0,
            total_bytes: 0,
        };
        manager.insert_task(task);
        manager.mark_in_flight(23);
        assert!(manager.is_in_flight(23));

        manager
            .finalize_task_result(23, Ok(()))
            .expect("finalize should succeed");
        assert!(!manager.is_in_flight(23), "finalize must clear in-flight");
        let queue = manager.get_transfer_queue();
        assert!(matches!(queue[0].status, TransferStatus::Completed));
    }

    #[test]
    fn finalize_cleared_task_reports_missing_or_preserves_error_and_clears_tracking() {
        for direction in [TransferDirection::Upload, TransferDirection::Download] {
            for clear_completed in [false, true] {
                for result in [
                    Ok(()),
                    Err(TransferError::Cancelled),
                    Err(TransferError::CleanupFailed {
                        message: "cleanup failed".into(),
                    }),
                    Err(TransferError::RetriesExhausted {
                        attempts: 1,
                        message: "transfer failed".into(),
                    }),
                ] {
                    let manager = TransferManager::new(&AppConfig::default());
                    let task = manager.make_test_task(
                        42,
                        direction,
                        Path::new("/tmp/file.txt"),
                        "/remote/file.txt",
                    );
                    let task_id = task.id;
                    manager.insert_task(task);
                    manager.register_cancellation_token(task_id);
                    manager.mark_in_flight(task_id);
                    manager.update_task_status(task_id, TransferStatus::InProgress);

                    // Clear-completed can remove a synchronously cancelled task
                    // while its transfer future is still unwinding.
                    if clear_completed {
                        manager.cancel_transfer(task_id).unwrap();
                        manager.clear_completed_transfers();
                    } else {
                        manager.clear_all_transfers().unwrap();
                    }
                    assert!(manager.get_transfer_queue().is_empty());
                    assert!(manager.is_cancelled(task_id));
                    assert!(manager.is_in_flight(task_id));
                    let expected = match &result {
                        Ok(()) => TransferError::TaskNotFound { task_id }.to_string(),
                        Err(error) => error.to_string(),
                    };

                    let error = manager
                        .finalize_task_result(task_id, result)
                        .expect_err("a cleared task must never return a stale Pending task");

                    assert_eq!(error.to_string(), expected);
                    assert!(!manager.is_in_flight(task_id));
                    assert!(manager.cancellation_tokens.lock().unwrap().is_empty());
                    assert!(manager.get_transfer_queue().is_empty());
                }
            }
        }
    }

    #[test]
    fn finalized_task_snapshot_survives_queue_clear() {
        for direction in [TransferDirection::Upload, TransferDirection::Download] {
            for clear_completed in [false, true] {
                let manager = TransferManager::new(&AppConfig::default());
                let original = manager.make_test_task(
                    42,
                    direction,
                    Path::new("/tmp/file.txt"),
                    "/remote/file.txt",
                );
                let task_id = original.id;
                manager.insert_task(original.clone());
                manager.register_cancellation_token(task_id);
                manager.mark_in_flight(task_id);
                manager.update_task_status(task_id, TransferStatus::InProgress);
                manager.set_task_total_bytes(task_id, 1024);
                manager.update_task_progress(task_id, 512);

                let finalized = manager.finalize_task_result(task_id, Ok(())).unwrap();
                // A clear after finalization must not affect the value returned
                // to run_upload_task/run_download_task's caller.
                if clear_completed {
                    manager.clear_completed_transfers();
                } else {
                    manager.clear_all_transfers().unwrap();
                }

                assert!(manager.get_transfer_queue().is_empty());
                assert_eq!(finalized.id, original.id);
                assert_eq!(finalized.session_id, original.session_id);
                assert_eq!(finalized.direction, original.direction);
                assert_eq!(finalized.local_path, original.local_path);
                assert_eq!(finalized.remote_path, original.remote_path);
                assert_eq!(finalized.status, TransferStatus::Completed);
                assert_eq!(finalized.total_bytes, 1024);
                assert_eq!(finalized.bytes_transferred, 1024);
                assert!(!manager.is_in_flight(task_id));
                assert!(manager.cancellation_tokens.lock().unwrap().is_empty());
            }
        }
    }

    #[test]
    fn finalize_task_result_clears_cancel_token() {
        let manager = TransferManager::new(&AppConfig::default());
        manager.insert_task(TransferTask {
            id: 24,
            session_id: 1,
            endpoint: test_endpoint(),
            direction: TransferDirection::Upload,
            local_path: PathBuf::from("/tmp/file.txt"),
            remote_path: "/remote/file.txt".to_string(),
            status: TransferStatus::InProgress,
            bytes_transferred: 0,
            total_bytes: 0,
        });
        manager.register_cancellation_token(24);
        manager.mark_in_flight(24);

        manager.finalize_task_result(24, Ok(())).unwrap();

        assert!(!manager.is_cancelled(24));
        assert!(!manager.is_in_flight(24));
    }

    #[test]
    fn finalize_task_result_marks_completed_when_transfer_succeeds_despite_cancel_token() {
        let manager = TransferManager::new(&AppConfig::default());
        let task = TransferTask {
            id: 11,
            session_id: 1,
            endpoint: test_endpoint(),
            direction: TransferDirection::Upload,
            local_path: PathBuf::from("/tmp/file.txt"),
            remote_path: "/remote/file.txt".to_string(),
            status: TransferStatus::InProgress,
            bytes_transferred: 0,
            total_bytes: 0,
        };

        manager.insert_task(task);
        manager.register_cancellation_token(11);
        manager.request_cancellation(11);

        manager
            .finalize_task_result(11, Ok(()))
            .expect("successful transfer should finalize as completed");

        let queue = manager.get_transfer_queue();
        assert_eq!(queue[0].status, TransferStatus::Completed);
    }

    #[test]
    fn finalize_task_result_marks_cancelled_when_transfer_returns_cancelled() {
        let manager = TransferManager::new(&AppConfig::default());
        let task = TransferTask {
            id: 12,
            session_id: 1,
            endpoint: test_endpoint(),
            direction: TransferDirection::Upload,
            local_path: PathBuf::from("/tmp/file.txt"),
            remote_path: "/remote/file.txt".to_string(),
            status: TransferStatus::InProgress,
            bytes_transferred: 0,
            total_bytes: 0,
        };

        manager.insert_task(task);
        manager.register_cancellation_token(12);
        manager.request_cancellation(12);

        let err = manager
            .finalize_task_result(12, Err(TransferError::Cancelled))
            .expect_err("cancelled transfer should not finalize as completed");

        assert!(matches!(err, TransferError::Cancelled));
        let queue = manager.get_transfer_queue();
        assert_eq!(queue[0].status, TransferStatus::Cancelled);
    }

    #[test]
    fn cancel_session_transfers_cancels_only_that_session() {
        // Given: tasks owned by two different sessions
        // When: the session-owned tasks are cancelled
        // Then: only that session.s tasks become Cancelled; the other session is untouched
        let config = AppConfig::default();
        let manager = TransferManager::new(&config);
        manager.insert_task(TransferTask {
            id: 1,
            session_id: 10,
            endpoint: test_endpoint(),
            direction: TransferDirection::Upload,
            local_path: PathBuf::from("a"),
            remote_path: "/a".to_string(),
            status: TransferStatus::InProgress,
            bytes_transferred: 0,
            total_bytes: 100,
        });
        manager.insert_task(TransferTask {
            id: 2,
            session_id: 20,
            endpoint: test_endpoint(),
            direction: TransferDirection::Upload,
            local_path: PathBuf::from("b"),
            remote_path: "/b".to_string(),
            status: TransferStatus::Pending,
            bytes_transferred: 0,
            total_bytes: 100,
        });

        manager.cancel_session_transfers(10);

        let queue = manager.get_transfer_queue();
        assert_eq!(
            queue.iter().find(|t| t.id == 1).unwrap().status,
            TransferStatus::Cancelled
        );
        assert_eq!(
            queue.iter().find(|t| t.id == 2).unwrap().status,
            TransferStatus::Pending
        );
    }

    #[test]
    fn task_session_id_returns_enqueuing_session() {
        let config = AppConfig::default();
        let manager = TransferManager::new(&config);
        manager.insert_task(TransferTask {
            id: 42,
            session_id: 7,
            endpoint: test_endpoint(),
            direction: TransferDirection::Upload,
            local_path: PathBuf::from("a"),
            remote_path: "/a".to_string(),
            status: TransferStatus::Failed {
                message: "boom".to_string(),
            },
            bytes_transferred: 0,
            total_bytes: 0,
        });

        assert_eq!(manager.task_session_id(42), Some(7));
        assert_eq!(manager.task_session_id(999), None);
    }

    #[test]
    fn cancel_race_with_generic_error_reports_the_error_not_cleanup_message() {
        // Given: a task that was cancelled while its transfer returned a
        // non-cleanup error (e.g. remote write timeout) racing with the cancel.
        let manager = TransferManager::new(&AppConfig::default());
        let task = TransferTask {
            id: 14,
            session_id: 1,
            endpoint: test_endpoint(),
            direction: TransferDirection::Upload,
            local_path: PathBuf::from("/tmp/file.txt"),
            remote_path: "/remote/file.txt".to_string(),
            status: TransferStatus::InProgress,
            bytes_transferred: 0,
            total_bytes: 1000,
        };
        manager.insert_task(task);
        manager.register_cancellation_token(14);
        manager.request_cancellation(14);

        let raced_error = TransferError::RetriesExhausted {
            attempts: 1,
            message: "timed out waiting for the SFTP server".to_string(),
        };

        let err = manager
            .finalize_task_result(14, Err(raced_error))
            .expect_err("a failed transfer must stay failed");

        // Then: the original error is reported, NOT relabeled as a cleanup
        // failure. The Japanese cleanup-only message must never appear.
        let message = err.to_string();
        assert!(
            !message.contains("部分ファイルの削除に失敗"),
            "generic errors must not be relabeled as cleanup failures: {message}"
        );
        assert!(
            message.contains("timed out waiting for the SFTP server"),
            "the original error must be preserved: {message}"
        );

        let queue = manager.get_transfer_queue();
        assert!(matches!(
            queue[0].status,
            TransferStatus::Failed { ref message } if message.contains("timed out")
        ));
    }

    #[test]
    fn cancel_race_with_cleanup_failed_reports_cleanup_message() {
        // Given: a task that was cancelled while the partial-file deletion
        // genuinely failed.
        let manager = TransferManager::new(&AppConfig::default());
        let task = TransferTask {
            id: 15,
            session_id: 1,
            endpoint: test_endpoint(),
            direction: TransferDirection::Download,
            local_path: PathBuf::from("/tmp/file.txt"),
            remote_path: "/remote/file.txt".to_string(),
            status: TransferStatus::InProgress,
            bytes_transferred: 0,
            total_bytes: 1000,
        };
        manager.insert_task(task);
        manager.register_cancellation_token(15);
        manager.request_cancellation(15);

        let cleanup_error = TransferError::CleanupFailed {
            message: "permission denied".to_string(),
        };
        let err = manager
            .finalize_task_result(15, Err(cleanup_error))
            .expect_err("cleanup failure must stay failed");

        assert!(
            matches!(err, TransferError::CleanupFailed { ref message } if message == "permission denied"),
            "unexpected error: {err:?}"
        );
        let queue = manager.get_transfer_queue();
        assert!(matches!(
            queue[0].status,
            TransferStatus::Failed { ref message } if message.contains("failed to clean up the partial file")
        ));
    }

    #[test]
    fn finalize_cancelled_error_without_cancel_token_marks_cancelled() {
        // Given: a task whose transfer returned Cancelled, but whose cancel
        // token was not/is no longer set (e.g. late detection after the token
        // was consumed).
        let manager = TransferManager::new(&AppConfig::default());
        let task = TransferTask {
            id: 16,
            session_id: 1,
            endpoint: test_endpoint(),
            direction: TransferDirection::Upload,
            local_path: PathBuf::from("/tmp/file.txt"),
            remote_path: "/remote/file.txt".to_string(),
            status: TransferStatus::InProgress,
            bytes_transferred: 0,
            total_bytes: 1000,
        };
        manager.insert_task(task);

        // No cancellation was requested/registered for this task.
        let err = manager
            .finalize_task_result(16, Err(TransferError::Cancelled))
            .expect_err("cancelled transfer does not finalize as completed");

        // Then: the task is Cancelled, never Failed.
        assert!(matches!(err, TransferError::Cancelled));
        let queue = manager.get_transfer_queue();
        assert_eq!(queue[0].status, TransferStatus::Cancelled);
    }

    #[test]
    fn failed_status_is_persisted_in_queue() {
        let manager = TransferManager::new(&AppConfig::default());
        let task = TransferTask {
            id: 3,
            session_id: 1,
            endpoint: test_endpoint(),
            direction: TransferDirection::Upload,
            local_path: PathBuf::from("/tmp/file.txt"),
            remote_path: "/remote/file.txt".to_string(),
            status: TransferStatus::Pending,
            bytes_transferred: 0,
            total_bytes: 0,
        };

        manager.insert_task(task);
        manager.update_task_status(
            3,
            TransferStatus::Failed {
                message: "permission denied".to_string(),
            },
        );

        let queue = manager.get_transfer_queue();
        assert_eq!(
            queue[0].status,
            TransferStatus::Failed {
                message: "permission denied".to_string(),
            }
        );
    }

    #[test]
    fn set_task_total_bytes_updates_recorded_task() {
        // Given: a queued transfer task
        let manager = TransferManager::new(&AppConfig::default());
        let task = TransferTask {
            id: 100,
            session_id: 1,
            endpoint: test_endpoint(),
            direction: TransferDirection::Download,
            local_path: PathBuf::from("/tmp/file.bin"),
            remote_path: "/remote/file.bin".to_string(),
            status: TransferStatus::InProgress,
            bytes_transferred: 0,
            total_bytes: 0,
        };
        manager.insert_task(task);

        // When: total bytes are set
        manager.set_task_total_bytes(100, 1_024);

        // Then: the queue reflects the total
        let queue = manager.get_transfer_queue();
        assert_eq!(queue[0].total_bytes, 1_024);
    }

    #[test]
    fn update_task_progress_updates_transferred_bytes() {
        // Given: a queued transfer task with a known total
        let manager = TransferManager::new(&AppConfig::default());
        let task = TransferTask {
            id: 101,
            session_id: 1,
            endpoint: test_endpoint(),
            direction: TransferDirection::Upload,
            local_path: PathBuf::from("/tmp/file.bin"),
            remote_path: "/remote/file.bin".to_string(),
            status: TransferStatus::InProgress,
            bytes_transferred: 0,
            total_bytes: 2_048,
        };
        manager.insert_task(task);

        // When: progress is updated
        manager.update_task_progress(101, 512);

        // Then: transferred bytes are recorded
        let queue = manager.get_transfer_queue();
        assert_eq!(queue[0].bytes_transferred, 512);
    }

    #[test]
    fn reset_task_progress_clears_transferred_bytes_on_retry() {
        // Given: a task with partial progress
        let manager = TransferManager::new(&AppConfig::default());
        let task = TransferTask {
            id: 102,
            session_id: 1,
            endpoint: test_endpoint(),
            direction: TransferDirection::Download,
            local_path: PathBuf::from("/tmp/file.bin"),
            remote_path: "/remote/file.bin".to_string(),
            status: TransferStatus::InProgress,
            bytes_transferred: 900,
            total_bytes: 1_000,
        };
        manager.insert_task(task);

        // When: progress is reset before a retry
        manager.reset_task_progress(102);

        // Then: transferred bytes return to zero
        let queue = manager.get_transfer_queue();
        assert_eq!(queue[0].bytes_transferred, 0);
        assert_eq!(queue[0].total_bytes, 1_000);
    }

    #[test]
    fn mark_task_progress_complete_sets_transferred_to_total() {
        // Given: a task with total bytes set
        let manager = TransferManager::new(&AppConfig::default());
        let task = TransferTask {
            id: 103,
            session_id: 1,
            endpoint: test_endpoint(),
            direction: TransferDirection::Download,
            local_path: PathBuf::from("/tmp/file.bin"),
            remote_path: "/remote/file.bin".to_string(),
            status: TransferStatus::InProgress,
            bytes_transferred: 500,
            total_bytes: 1_000,
        };
        manager.insert_task(task);

        // When: completion progress is applied
        manager.mark_task_progress_complete(103);

        // Then: transferred bytes match total
        let queue = manager.get_transfer_queue();
        assert_eq!(queue[0].bytes_transferred, 1_000);
    }

    #[test]
    fn clear_completed_transfers_removes_finished_tasks() {
        let manager = TransferManager::new(&AppConfig::default());
        manager.insert_task(TransferTask {
            id: 1,
            session_id: 1,
            endpoint: test_endpoint(),
            direction: TransferDirection::Upload,
            local_path: PathBuf::from("/tmp/a.txt"),
            remote_path: "/remote/a.txt".to_string(),
            status: TransferStatus::Completed,
            bytes_transferred: 10,
            total_bytes: 10,
        });
        manager.insert_task(TransferTask {
            id: 2,
            session_id: 1,
            endpoint: test_endpoint(),
            direction: TransferDirection::Download,
            local_path: PathBuf::from("/tmp/b.txt"),
            remote_path: "/remote/b.txt".to_string(),
            status: TransferStatus::InProgress,
            bytes_transferred: 5,
            total_bytes: 10,
        });

        let stale_completed = manager.get_transfer_queue()[0].clone();
        manager.clear_completed_transfers();
        // A stale batch must not resurrect a task removed by the user.
        manager.insert_task(stale_completed);
        // Retained work must remain eligible for registration.
        let active = manager.get_transfer_queue()[0].clone();
        manager.tasks.lock().unwrap().clear();
        manager.insert_task(active);

        let queue = manager.get_transfer_queue();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].id, 2);
    }

    #[test]
    fn clear_all_transfers_cancels_active_and_empties_queue() {
        let manager = TransferManager::new(&AppConfig::default());
        manager.insert_task(TransferTask {
            id: 1,
            session_id: 1,
            endpoint: test_endpoint(),
            direction: TransferDirection::Upload,
            local_path: PathBuf::from("/tmp/a.txt"),
            remote_path: "/remote/a.txt".to_string(),
            status: TransferStatus::InProgress,
            bytes_transferred: 0,
            total_bytes: 10,
        });
        manager.register_cancellation_token(1);

        manager.clear_all_transfers().unwrap();

        assert!(manager.get_transfer_queue().is_empty());
        assert!(manager.is_cancelled(1));
    }

    #[test]
    fn prepared_batch_registration_is_atomic_with_clear_all() {
        let manager = TransferManager::new(&AppConfig::default());
        let batch = [TransferDirection::Upload, TransferDirection::Download].map(|direction| {
            manager.make_test_task(42, direction, Path::new("local.txt"), "/remote.txt")
        });

        std::thread::scope(|scope| {
            let (clear_tx, clear_rx) = std::sync::mpsc::channel();
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let manager_ref = &manager;
            let clear = scope.spawn(move || {
                clear_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                // The first task has been inserted, but the second has not.
                // Neither clear nor cancel may observe this partial batch.
                assert!(manager_ref.tasks.try_lock().is_err());
                assert!(manager_ref.cancellation_tokens.try_lock().is_err());
                started_tx.send(()).unwrap();
                manager_ref.clear_all_transfers().unwrap();
            });

            manager.register_prepared_tasks(
                batch.iter().enumerate().map(|(index, task)| {
                    if index == 1 {
                        clear_tx.send(()).unwrap();
                        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    }
                    task
                }),
                TransferOverwritePolicy::FailIfExists,
            );
            clear.join().unwrap();
        });

        assert!(manager.get_transfer_queue().is_empty());
        assert!(manager.overwrite_policies.lock().unwrap().is_empty());
        for task in &batch {
            assert!(manager.is_cancelled(task.id));
            assert!(manager.removed_task_ids.lock().unwrap().contains(&task.id));
            // Stale execution must not resurrect any member of the batch.
            manager.register_task(task.clone(), TransferOverwritePolicy::FailIfExists);
        }
        manager.register_prepared_tasks(&batch, TransferOverwritePolicy::FailIfExists);
        assert!(manager.get_transfer_queue().is_empty());
        assert!(manager.overwrite_policies.lock().unwrap().is_empty());

        // A new batch registered after the clear remains valid.
        let later = manager.make_test_task(42, TransferDirection::Upload, Path::new("new"), "/new");
        manager.register_prepared_tasks(std::iter::once(&later), TransferOverwritePolicy::Replace);
        assert_eq!(manager.get_transfer_queue().len(), 1);
        assert_eq!(manager.get_transfer_queue()[0].id, later.id);
        assert!(!manager.is_cancelled(later.id));
    }

    #[test]
    fn prepared_registration_preserves_existing_cancellation_token() {
        let manager = TransferManager::new(&AppConfig::default());
        let task =
            manager.make_test_task(42, TransferDirection::Upload, Path::new("local"), "/remote");
        manager.request_cancellation(task.id);
        let captured = manager.cancellation_token(task.id);

        manager.register_prepared_tasks(std::iter::once(&task), TransferOverwritePolicy::Replace);

        assert!(captured.is_cancelled());
        assert!(manager.cancellation_token(task.id).is_cancelled());
    }

    #[tokio::test]
    async fn enqueue_download_transfers_remote_file_end_to_end() {
        // Given: a remote file, a session, and a manager fed by default config
        let server = TestSftpServer::start().await;
        let payload: Vec<u8> = (0..5 * 1024 * 1024).map(|i| (i * 13) as u8).collect();
        server
            .write_remote_file("/download/e2e.bin", &payload)
            .await;
        let session = server.connect_session().await;
        let manager = TransferManager::new(&AppConfig::default());
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("e2e.bin");

        // When: a download task is enqueued (goes through the retry loop and the
        // pipelined download path)
        let task = manager
            .enqueue_download_for_session(&session, 1, "/download/e2e.bin", &local_path)
            .await
            .expect("download should succeed");

        // Then: the task is completed and the local bytes match the source
        assert!(matches!(task.status, TransferStatus::Completed));
        assert_eq!(task.total_bytes, payload.len() as u64);
        assert_eq!(task.bytes_transferred, payload.len() as u64);
        let downloaded = tokio::fs::read(&local_path).await.unwrap();
        assert_eq!(downloaded, payload);
        assert!(
            crate::sftp::test_server::list_partial_paths(local_dir.path()).is_empty(),
            "no partial files may remain"
        );
    }
    #[tokio::test]
    async fn enqueue_download_with_fail_if_exists_policy_rejects_existing_destination() {
        // Given: a remote file and an existing local destination
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/download/fie.bin", b"remote data")
            .await;
        let session = server.connect_session().await;
        let manager = TransferManager::new(&AppConfig::default());
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("fie.bin");
        tokio::fs::write(&local_path, b"existing local data")
            .await
            .unwrap();

        // When: downloading with FailIfExists
        let err = manager
            .enqueue_download_with_policy(
                &session,
                "/download/fie.bin",
                &local_path,
                TransferOverwritePolicy::FailIfExists,
            )
            .await
            .expect_err("FailIfExists download should fail");

        // Then: the transfer failed and the local bytes are untouched
        assert!(matches!(err, TransferError::RetriesExhausted { .. }));
        let local_contents = tokio::fs::read(&local_path).await.unwrap();
        assert_eq!(local_contents, b"existing local data");
        assert!(
            crate::sftp::test_server::list_partial_paths(local_dir.path()).is_empty(),
            "no partial files may remain"
        );
    }

    #[tokio::test]
    async fn enqueue_upload_with_fail_if_exists_policy_rejects_existing_remote() {
        // Given: an existing remote file and a local source
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/upload/fie.txt", b"old remote")
            .await;
        let session = server.connect_session().await;
        let manager = TransferManager::new(&AppConfig::default());
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("source.txt");
        tokio::fs::write(&local_path, b"new local").await.unwrap();

        // When: uploading with FailIfExists
        let err = manager
            .enqueue_upload_with_policy(
                &session,
                &local_path,
                "/upload/fie.txt",
                TransferOverwritePolicy::FailIfExists,
            )
            .await
            .expect_err("FailIfExists upload should fail");

        // Then: the transfer failed and the remote file keeps its old contents
        assert!(matches!(err, TransferError::RetriesExhausted { .. }));
        assert!(server.remote_file_exists("/upload/fie.txt"));
        assert_eq!(
            tokio::fs::read(server.root.join("upload/fie.txt"))
                .await
                .unwrap(),
            b"old remote"
        );
    }

    #[tokio::test]
    async fn retry_transfer_preserves_fail_if_exists_policy() {
        // Given: a failed upload task whose original policy forbids replacing
        // an existing destination.
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/upload/retry-policy.txt", b"existing remote")
            .await;
        let session = server.connect_session().await;
        let manager = TransferManager::new(&AppConfig::default());
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("retry-policy.txt");
        tokio::fs::write(&local_path, b"replacement").await.unwrap();

        let mut task = manager.make_test_task(
            1,
            TransferDirection::Upload,
            &local_path,
            "/upload/retry-policy.txt",
        );
        task.endpoint = TransferEndpoint::from_session(&session);
        task.status = TransferStatus::Failed {
            message: "initial failure".to_string(),
        };
        let task_id = task.id;
        manager.register_task(task, TransferOverwritePolicy::FailIfExists);

        // When: the user retries the failed task.
        let err = manager
            .retry_transfer(&session, 1, task_id)
            .await
            .expect_err("retry must retain FailIfExists");

        // Then: the existing remote file remains untouched. If retry had
        // fallen back to Replace, this assertion would observe "replacement".
        assert!(matches!(err, TransferError::RetriesExhausted { .. }));
        assert_eq!(
            tokio::fs::read(server.root.join("upload/retry-policy.txt"))
                .await
                .unwrap(),
            b"existing remote"
        );
    }

    #[tokio::test]
    async fn retry_transfer_is_rejected_while_original_future_is_in_flight() {
        // Given: a task that was cancelled; the transfer future is still
        // unwinding (in_flight) and the cancellation token is still set.
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let manager = TransferManager::new(&AppConfig::default());

        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("retry-race.txt");
        tokio::fs::write(&local_path, b"payload").await.unwrap();

        let task = TransferTask {
            id: 42,
            session_id: 1,
            endpoint: TransferEndpoint::from_session(&session),
            direction: TransferDirection::Upload,
            local_path: local_path.clone(),
            remote_path: "/upload/retry-race.txt".to_string(),
            status: TransferStatus::Cancelled,
            bytes_transferred: 0,
            total_bytes: 0,
        };
        manager.insert_task(task);
        manager.register_cancellation_token(42);
        manager.mark_in_flight(42);
        manager.request_cancellation(42);

        // When: a retry is requested immediately after the cancel (mirroring
        // cancel_transfer returning synchronously while the future runs)
        let err = manager
            .retry_transfer(&session, 1, 42)
            .await
            .expect_err("retry while the original future is in flight must be rejected");

        // Then: retry is refused with TaskStillRunning, and the cancelled task
        // is NOT removed from the queue (no second transfer is spawned).
        assert!(
            matches!(err, TransferError::TaskStillRunning { task_id: 42 }),
            "unexpected error: {err:?}"
        );
        let queue = manager.get_transfer_queue();
        assert_eq!(queue.len(), 1, "the cancelled task must remain queued");
        assert_eq!(queue[0].id, 42);
        assert!(!server.remote_file_exists("/upload/retry-race.txt"));
    }

    #[tokio::test]
    async fn retry_transfer_succeeds_after_future_settles() {
        // Given: a fully finalized (cancelled, no longer in-flight) task
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let manager = TransferManager::new(&AppConfig::default());

        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("retry-ok.txt");
        tokio::fs::write(&local_path, b"retry payload")
            .await
            .unwrap();

        let task = TransferTask {
            id: 43,
            session_id: 1,
            endpoint: TransferEndpoint::from_session(&session),
            direction: TransferDirection::Upload,
            local_path: local_path.clone(),
            remote_path: "/upload/retry-ok.txt".to_string(),
            status: TransferStatus::Cancelled,
            bytes_transferred: 0,
            total_bytes: 0,
        };
        manager.insert_task(task.clone());
        manager.register_cancellation_token(43);
        // The original future has fully settled: not in-flight anymore, and
        // finalize_task_result removed the token.
        manager
            .finalize_task_result(43, Err(TransferError::Cancelled))
            .unwrap_err();
        assert!(!manager.is_in_flight(43));

        // When: retry is requested after the future has settled
        let retried = manager
            .retry_transfer(&session, 1, 43)
            .await
            .expect("retry after settle should succeed");

        // Then: a NEW task id is enqueued and the transfer completes; only one
        // final file exists remotely (no duplicate).
        assert_ne!(retried.id, 43, "retry must create a fresh task");
        assert!(matches!(retried.status, TransferStatus::Completed));
        assert!(server.remote_file_exists("/upload/retry-ok.txt"));
        let remote_bytes = tokio::fs::read(server.root.join("upload/retry-ok.txt"))
            .await
            .unwrap();
        assert_eq!(remote_bytes, b"retry payload");
    }

    #[tokio::test]
    async fn upload_retries_and_succeeds_after_one_write_failure() {
        // Given: a manager configured for exactly one retry, no backoff delay,
        // and a server whose first WRITE fails (one-shot).
        let config = AppConfig {
            transfer_retry_count: 1,
            ..AppConfig::default()
        };
        let mut manager = TransferManager::new(&config);
        manager.backoff_override_ms = Some(0);

        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("retry.bin");
        let payload = vec![0x5Au8; 512 * 1024];
        tokio::fs::write(&local_path, &payload).await.unwrap();

        server
            .failures
            .fail_remote_write
            .store(true, Ordering::SeqCst);

        // When: an upload task is enqueued; the first attempt fails mid-write,
        // and the retry (with backoff) succeeds.
        let task = manager
            .enqueue_upload(&session, &local_path, "/upload/retry.bin")
            .await
            .expect("upload should succeed after one retry");

        // Then: the task completes and the remote bytes match.
        assert!(matches!(task.status, TransferStatus::Completed));
        let remote_bytes = tokio::fs::read(server.root.join("upload/retry.bin"))
            .await
            .unwrap();
        assert_eq!(remote_bytes, payload);
    }

    #[tokio::test]
    async fn upload_retry_count_zero_does_not_retry() {
        // Given: a manager with retries disabled and a server whose first
        // WRITE fails.
        let config = AppConfig {
            transfer_retry_count: 0,
            ..AppConfig::default()
        };
        let manager = TransferManager::new(&config);

        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("no-retry.bin");
        tokio::fs::write(&local_path, b"payload").await.unwrap();

        server
            .failures
            .fail_remote_write
            .store(true, Ordering::SeqCst);

        // When: an upload task is enqueued with retries disabled
        let task = manager
            .enqueue_upload(&session, &local_path, "/upload/no-retry.bin")
            .await
            .expect_err("upload should fail without retries");

        // Then: it fails with RetriesExhausted and exactly 1 attempt reported.
        assert!(matches!(
            task,
            TransferError::RetriesExhausted { attempts: 1, .. }
        ));
    }

    #[tokio::test]
    async fn retry_sleep_aborts_when_cancelled_during_backoff() {
        // Given: a manager with retries enabled, a server whose first WRITE
        // fails (one-shot), and a fixed backoff longer than the test deadlines.
        let config = AppConfig {
            transfer_retry_count: 5,
            ..AppConfig::default()
        };
        let mut manager = TransferManager::new(&config);
        manager.backoff_override_ms = Some(60_000);
        let manager = Arc::new(manager);

        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("cancelled-retry.bin");
        tokio::fs::write(&local_path, b"payload").await.unwrap();

        server
            .failures
            .fail_remote_write
            .store(true, Ordering::SeqCst);

        // When: an upload task is spawned, then cancelled while it waits on
        // the backoff before retrying.
        let manager_for_task = Arc::clone(&manager);
        let upload = tokio::spawn(async move {
            manager_for_task
                .enqueue_upload(&session, &local_path, "/upload/cancelled-retry.bin")
                .await
        });

        // Wait for the client to finish handling the failed attempt, not just
        // for the server to consume fail_remote_write. notify_one retains a
        // permit even if the spawned task reaches backoff before this waiter.
        tokio::time::timeout(Duration::from_secs(10), manager.backoff_started.notified())
            .await
            .expect("upload must enter retry backoff after the first WRITE failure");
        assert!(
            !server.failures.fail_remote_write.load(Ordering::SeqCst),
            "the injected WRITE failure must have been consumed"
        );
        assert!(!upload.is_finished(), "upload must still be in backoff");
        let task = manager
            .get_transfer_queue()
            .into_iter()
            .find(|task| task.local_path.ends_with("cancelled-retry.bin"))
            .expect("a task entering retry backoff must already be registered");
        let task_id = task.id;
        assert_eq!(task.status, TransferStatus::InProgress);
        assert!(manager.is_in_flight(task_id));

        manager
            .cancel_transfer(task_id)
            .expect("task waiting in backoff must be cancellable");

        // Then: cancellation interrupts the wait rather than waiting for the
        // full backoff, and the upload future settles with the precise error.
        let result = tokio::time::timeout(Duration::from_secs(10), upload)
            .await
            .expect("cancellation must interrupt the 60-second retry backoff")
            .expect("upload task must not panic");
        assert!(
            matches!(result, Err(TransferError::Cancelled)),
            "expected cancellation, got {result:?}"
        );
        assert_eq!(
            manager.find_task(task_id).unwrap().status,
            TransferStatus::Cancelled
        );
        assert!(!manager.is_in_flight(task_id));
        assert!(!server.remote_file_exists("/upload/cancelled-retry.bin"));
        // Issue #839 F34: verify zero additional server WRITEs occur after cancel during backoff.
        assert_eq!(
            server.failures.write_count.load(Ordering::SeqCst),
            1,
            "cancelled retry must not issue another WRITE attempt"
        );
    }

    #[tokio::test]
    async fn upload_persistent_write_failure_executes_exactly_retry_count_plus_one_attempts() {
        // Issue #839 F34: verify transfer_retry_count=N translates to exactly N+1
        // real server WRITE attempts on persistent failure.
        let config = AppConfig {
            transfer_retry_count: 2,
            ..AppConfig::default()
        };
        let mut manager = TransferManager::new(&config);
        manager.backoff_override_ms = Some(1);

        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("persistent-fail.bin");
        tokio::fs::write(&local_path, b"payload").await.unwrap();

        server
            .failures
            .fail_remote_write_remaining
            .store(10, Ordering::SeqCst);

        let err = manager
            .enqueue_upload(&session, &local_path, "/upload/persistent-fail.bin")
            .await
            .expect_err("persistent write failure must exhaust retries");
        assert!(
            matches!(err, TransferError::RetriesExhausted { attempts: 3, .. }),
            "expected 3 attempts (retry_count=2 + 1), got {err:?}"
        );
        assert_eq!(
            server.failures.write_count.load(Ordering::SeqCst),
            3,
            "server must observe exactly retry_count + 1 WRITE attempts"
        );
    }

    #[tokio::test]
    async fn batches_skip_removed_tasks_and_complete_remaining_transfers() {
        for direction in [TransferDirection::Upload, TransferDirection::Download] {
            let manager = TransferManager::new(&AppConfig::default());
            let server = TestSftpServer::start().await;
            let session = server.connect_session().await;
            let directory = tempfile::tempdir().unwrap();
            let first_path = directory.path().join("first");
            let second_path = directory.path().join("second");
            match direction {
                TransferDirection::Upload => {
                    tokio::fs::write(&first_path, b"first").await.unwrap();
                    tokio::fs::write(&second_path, b"second").await.unwrap();
                }
                TransferDirection::Download => {
                    server.write_remote_file("/upload/first", b"first").await;
                    server.write_remote_file("/upload/second", b"second").await;
                }
            }
            let mut first = manager.make_test_task(0, direction, &first_path, "/upload/first");
            first.status = TransferStatus::Cancelled;
            let second = manager.make_test_task(0, direction, &second_path, "/upload/second");
            manager.insert_task(first.clone());
            manager.insert_task(second.clone());
            manager.clear_completed_transfers();

            let tasks = vec![first.clone(), second.clone()];
            let (finished, batch) = match direction {
                TransferDirection::Upload => {
                    manager
                        .execute_upload_tasks(&session, tasks, TransferOverwritePolicy::default())
                        .await
                }
                TransferDirection::Download => {
                    manager
                        .execute_download_tasks(&session, tasks, TransferOverwritePolicy::default())
                        .await
                }
            }
            .unwrap();

            assert_eq!(batch.failed, 1);
            assert_eq!(batch.succeeded, 1);
            assert_eq!(finished.len(), 1);
            assert_eq!(finished[0].id, second.id);
            assert!(manager.find_task(first.id).is_none());
            assert_eq!(
                manager.find_task(second.id).unwrap().status,
                TransferStatus::Completed
            );
            match direction {
                TransferDirection::Upload => assert!(!server.remote_file_exists("/upload/first")),
                TransferDirection::Download => assert!(!first_path.exists()),
            }
        }
    }

    #[test]
    fn duplicate_remote_destination_detection_folds_case_and_unicode_normalization() {
        let manager = TransferManager::new(&AppConfig::default());
        let first = manager.make_test_task(
            0,
            TransferDirection::Upload,
            Path::new("first.txt"),
            "/upload/Report.txt",
        );
        let case_variant = manager.make_test_task(
            0,
            TransferDirection::Upload,
            Path::new("second.txt"),
            "/upload/report.txt",
        );
        assert!(has_duplicate_remote_destinations(&[first, case_variant]));

        let composed = manager.make_test_task(
            0,
            TransferDirection::Upload,
            Path::new("first.txt"),
            "/upload/e\u{301}.txt",
        );
        let precomposed = manager.make_test_task(
            0,
            TransferDirection::Upload,
            Path::new("second.txt"),
            "/upload/\u{e9}.txt",
        );
        assert!(has_duplicate_remote_destinations(&[composed, precomposed,]));
    }

    #[tokio::test]
    async fn duplicate_local_destination_detection_folds_case_and_unicode_normalization() {
        let directory = tempfile::tempdir().unwrap();
        let manager = TransferManager::new(&AppConfig::default());
        let first = manager.make_test_task(
            0,
            TransferDirection::Download,
            &directory.path().join("Report.txt"),
            "/download/first.txt",
        );
        let case_variant = manager.make_test_task(
            0,
            TransferDirection::Download,
            &directory.path().join("report.txt"),
            "/download/second.txt",
        );
        assert!(has_duplicate_local_destinations(&[first, case_variant]).await);

        let composed = manager.make_test_task(
            0,
            TransferDirection::Download,
            &directory.path().join("e\u{301}.txt"),
            "/download/first.txt",
        );
        let precomposed = manager.make_test_task(
            0,
            TransferDirection::Download,
            &directory.path().join("\u{e9}.txt"),
            "/download/second.txt",
        );
        assert!(has_duplicate_local_destinations(&[composed, precomposed]).await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn duplicate_local_destination_detection_resolves_existing_symlinks() {
        let directory = tempfile::tempdir().unwrap();
        let actual = directory.path().join("actual");
        tokio::fs::create_dir(&actual).await.unwrap();
        std::os::unix::fs::symlink(&actual, directory.path().join("link")).unwrap();
        let manager = TransferManager::new(&AppConfig::default());
        let through_link = manager.make_test_task(
            0,
            TransferDirection::Download,
            &directory.path().join("link/shared.txt"),
            "/download/first.txt",
        );
        let direct = manager.make_test_task(
            0,
            TransferDirection::Download,
            &actual.join("shared.txt"),
            "/download/second.txt",
        );

        assert!(has_duplicate_local_destinations(&[through_link, direct]).await);
    }

    #[tokio::test]
    async fn upload_batch_file_parallelism_is_configurable_and_bounded() {
        for (parallelism, expected_max_in_progress) in [(1_usize, 1_usize), (2, 2)] {
            let config = AppConfig {
                transfer_retry_count: 0,
                transfer_file_parallelism: parallelism,
                ..AppConfig::default()
            };
            let manager = TransferManager::new(&config);
            let server = TestSftpServer::start().await;
            let session = server.connect_session().await;
            let directory = tempfile::tempdir().unwrap();
            let first_path = directory.path().join("first.txt");
            let second_path = directory.path().join("second.txt");
            tokio::fs::write(&first_path, b"first").await.unwrap();
            tokio::fs::write(&second_path, b"second").await.unwrap();
            let tasks = [
                manager.make_test_task(
                    0,
                    TransferDirection::Upload,
                    &first_path,
                    "/upload/first.txt",
                ),
                manager.make_test_task(
                    0,
                    TransferDirection::Upload,
                    &second_path,
                    "/upload/second.txt",
                ),
            ]
            .to_vec();
            server.failures.hang_write.store(true, Ordering::SeqCst);

            let execution = manager.execute_upload_tasks(
                &session,
                tasks,
                TransferOverwritePolicy::FailIfExists,
            );
            let observation = async {
                let mut max_in_progress = 0_usize;
                let wait_result = tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        let in_progress = manager
                            .get_transfer_queue()
                            .iter()
                            .filter(|task| task.status == TransferStatus::InProgress)
                            .count();
                        max_in_progress = max_in_progress.max(in_progress);
                        let write_started = server.failures.write_count.load(Ordering::SeqCst) != 0;
                        if in_progress >= expected_max_in_progress && write_started {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await;
                assert!(
                    wait_result.is_ok(),
                    "parallelism {parallelism} did not reach the expected transfer state"
                );

                if expected_max_in_progress == 1 {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    let in_progress = manager
                        .get_transfer_queue()
                        .iter()
                        .filter(|task| task.status == TransferStatus::InProgress)
                        .count();
                    max_in_progress = max_in_progress.max(in_progress);
                }

                server.failures.hang_write.store(false, Ordering::SeqCst);
                server.failures.write_unhang.notify_waiters();
                max_in_progress
            };
            let (execution_result, max_in_progress) = tokio::join!(execution, observation);
            let (finished, batch) = execution_result.unwrap();

            assert_eq!(max_in_progress, expected_max_in_progress);
            assert_eq!(batch.succeeded, 2);
            assert_eq!(batch.failed, 0);
            assert!(finished
                .iter()
                .all(|task| task.status == TransferStatus::Completed));
            assert_eq!(finished[0].remote_path, "/upload/first.txt");
            assert_eq!(finished[1].remote_path, "/upload/second.txt");
        }
    }

    #[tokio::test]
    async fn execute_task_batch_restores_input_order_after_out_of_order_completion() {
        let manager = TransferManager::new(&AppConfig::default());
        let first = manager.make_test_task(
            0,
            TransferDirection::Upload,
            Path::new("first.txt"),
            "/upload/first.txt",
        );
        let second = manager.make_test_task(
            0,
            TransferDirection::Upload,
            Path::new("second.txt"),
            "/upload/second.txt",
        );
        let first_id = first.id;
        let second_id = second.id;

        let (finished, batch) = manager
            .execute_task_batch(vec![first, second], 2, |mut task| async move {
                let delay = if task.remote_path.ends_with("first.txt") {
                    Duration::from_millis(30)
                } else {
                    Duration::ZERO
                };
                tokio::time::sleep(delay).await;
                task.status = TransferStatus::Completed;
                Ok(task)
            })
            .await
            .unwrap();

        assert_eq!(batch.succeeded, 2);
        assert_eq!(
            finished.iter().map(|task| task.id).collect::<Vec<_>>(),
            vec![first_id, second_id]
        );
    }

    #[tokio::test]
    async fn upload_batch_duplicate_remote_destinations_stay_ordered() {
        let config = AppConfig {
            transfer_retry_count: 0,
            transfer_file_parallelism: 4,
            ..AppConfig::default()
        };
        let manager = TransferManager::new(&config);
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let directory = tempfile::tempdir().unwrap();
        let first_path = directory.path().join("first.txt");
        let second_path = directory.path().join("second.txt");
        tokio::fs::write(&first_path, b"first").await.unwrap();
        tokio::fs::write(&second_path, b"second").await.unwrap();
        let remote = "/upload/duplicate-destination.txt";
        let tasks = [
            manager.make_test_task(0, TransferDirection::Upload, &first_path, remote),
            manager.make_test_task(0, TransferDirection::Upload, &second_path, remote),
        ]
        .to_vec();
        server.failures.hang_write.store(true, Ordering::SeqCst);

        let execution =
            manager.execute_upload_tasks(&session, tasks, TransferOverwritePolicy::FailIfExists);
        let observation = async {
            let mut max_in_progress = 0_usize;
            let wait_result = tokio::time::timeout(Duration::from_secs(2), async {
                while server.failures.write_count.load(Ordering::SeqCst) == 0 {
                    let in_progress = manager
                        .get_transfer_queue()
                        .iter()
                        .filter(|task| task.status == TransferStatus::InProgress)
                        .count();
                    max_in_progress = max_in_progress.max(in_progress);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
            assert!(
                wait_result.is_ok(),
                "the first upload did not start writing"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
            let in_progress = manager
                .get_transfer_queue()
                .iter()
                .filter(|task| task.status == TransferStatus::InProgress)
                .count();
            max_in_progress = max_in_progress.max(in_progress);

            server.failures.hang_write.store(false, Ordering::SeqCst);
            server.failures.write_unhang.notify_waiters();
            max_in_progress
        };
        let (execution_result, max_in_progress) = tokio::join!(execution, observation);
        let (finished, batch) = execution_result.unwrap();

        assert_eq!(max_in_progress, 1);
        assert_eq!(batch.succeeded, 1);
        assert_eq!(batch.failed, 1);
        assert_eq!(finished.len(), 2);
        assert_eq!(finished[0].status, TransferStatus::Completed);
        assert!(matches!(finished[1].status, TransferStatus::Failed { .. }));
        assert_eq!(
            std::fs::read(server.root.join("upload/duplicate-destination.txt")).unwrap(),
            b"first"
        );
    }

    #[tokio::test]
    async fn download_batch_duplicate_local_destinations_stay_ordered() {
        let config = AppConfig {
            transfer_retry_count: 0,
            transfer_file_parallelism: 4,
            ..AppConfig::default()
        };
        let manager = TransferManager::new(&config);
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/download/duplicate-source-a.txt", b"first")
            .await;
        server
            .write_remote_file("/download/duplicate-source-b.txt", b"second")
            .await;
        let session = server.connect_session().await;
        let directory = tempfile::tempdir().unwrap();
        let local_path = directory.path().join("shared.txt");
        let tasks = [
            manager.make_test_task(
                0,
                TransferDirection::Download,
                &local_path,
                "/download/duplicate-source-a.txt",
            ),
            manager.make_test_task(
                0,
                TransferDirection::Download,
                &local_path,
                "/download/duplicate-source-b.txt",
            ),
        ]
        .to_vec();
        server
            .failures
            .pause_before_read_reply
            .store(true, Ordering::SeqCst);

        let execution =
            manager.execute_download_tasks(&session, tasks, TransferOverwritePolicy::FailIfExists);
        let observation = async {
            let mut max_in_progress = 0_usize;
            let wait_result = tokio::time::timeout(Duration::from_secs(2), async {
                while server
                    .failures
                    .pause_before_read_reply
                    .load(Ordering::SeqCst)
                {
                    let in_progress = manager
                        .get_transfer_queue()
                        .iter()
                        .filter(|task| task.status == TransferStatus::InProgress)
                        .count();
                    max_in_progress = max_in_progress.max(in_progress);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
            assert!(
                wait_result.is_ok(),
                "the first download did not start reading"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
            let in_progress = manager
                .get_transfer_queue()
                .iter()
                .filter(|task| task.status == TransferStatus::InProgress)
                .count();
            max_in_progress = max_in_progress.max(in_progress);

            server.failures.continue_read.notify_one();
            max_in_progress
        };
        let (execution_result, max_in_progress) = tokio::join!(execution, observation);
        let (finished, batch) = execution_result.unwrap();

        assert_eq!(max_in_progress, 1);
        assert_eq!(batch.succeeded, 1);
        assert_eq!(batch.failed, 1);
        assert_eq!(finished.len(), 2);
        assert_eq!(finished[0].status, TransferStatus::Completed);
        assert!(matches!(finished[1].status, TransferStatus::Failed { .. }));
        assert_eq!(std::fs::read(&local_path).unwrap(), b"first");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn bench_small_file_batch_file_parallelism() {
        const FILE_COUNT: usize = 8;
        let one_way = Duration::from_millis(20);
        let server = TestSftpServer::start().await;
        let proxy_addr = spawn_tcp_delay_proxy(server.addr, one_way).await;
        let session = server.connect_session_to(proxy_addr.port()).await;
        let local_dir = tempfile::tempdir().unwrap();
        let upload_root = local_dir.path().join("batchsrc");
        std::fs::create_dir_all(&upload_root).unwrap();
        for index in 0..FILE_COUNT {
            tokio::fs::write(upload_root.join(format!("file{index}.txt")), b"small")
                .await
                .unwrap();
            server
                .write_remote_file(&format!("/bench-download-source/file{index}.txt"), b"small")
                .await;
        }

        for parallelism in [1_usize, 2, 4] {
            let config = AppConfig {
                transfer_retry_count: 0,
                transfer_file_parallelism: parallelism,
                ..AppConfig::default()
            };
            let manager = TransferManager::new(&config);

            let started = Instant::now();
            let (_, batch) = manager
                .enqueue_upload_entry(
                    &session,
                    &upload_root,
                    format!("/bench-upload-file-parallelism/p{parallelism}"),
                )
                .await
                .unwrap();
            let upload_ms = started.elapsed().as_millis();
            assert_eq!(batch.succeeded, FILE_COUNT as u64);

            let download_dir = local_dir.path().join(format!("download-p{parallelism}"));
            std::fs::create_dir_all(&download_dir).unwrap();
            let started = Instant::now();
            let (_, batch) = manager
                .enqueue_download_entry(&session, "/bench-download-source", &download_dir)
                .await
                .unwrap();
            let download_ms = started.elapsed().as_millis();
            assert_eq!(batch.succeeded, FILE_COUNT as u64);

            eprintln!(
                "bench_small_file_batch_file_parallelism files={FILE_COUNT} parallelism={parallelism} upload_ms={upload_ms} download_ms={download_ms}"
            );
        }
    }

    #[tokio::test]
    async fn enqueue_upload_entry_continues_after_one_file_failure() {
        // Given: a manager without retries, a directory with 3 files, and a
        // server whose first WRITE fails (one-shot).
        let config = AppConfig {
            transfer_retry_count: 0,
            ..AppConfig::default()
        };
        let manager = TransferManager::new(&config);
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let local_dir = tempfile::tempdir().unwrap();
        let root = local_dir.path().join("batchsrc");
        std::fs::create_dir_all(&root).unwrap();
        tokio::fs::write(root.join("a.txt"), b"aaaa").await.unwrap();
        tokio::fs::write(root.join("b.txt"), b"bbbb").await.unwrap();
        tokio::fs::write(root.join("c.txt"), b"cccc").await.unwrap();

        server
            .failures
            .fail_remote_write
            .store(true, Ordering::SeqCst);

        // When: the whole directory is uploaded as a batch
        let (tasks, batch) = manager
            .enqueue_upload_entry(&session, &root, "/batchero")
            .await
            .expect("batch must complete even when a file fails");

        // Then: exactly one file failed, the other two completed, and ALL
        // files were enqueued (none silently dropped) (issue #311).
        assert_eq!(tasks.len(), 3, "all discovered files must be enqueued");
        assert_eq!(manager.get_transfer_queue().len(), 3);
        let failed = tasks
            .iter()
            .filter(|task| matches!(task.status, TransferStatus::Failed { .. }))
            .count();
        let completed = tasks
            .iter()
            .filter(|task| matches!(task.status, TransferStatus::Completed))
            .count();
        assert_eq!(failed, 1, "exactly one file should fail: {tasks:?}");
        assert_eq!(
            completed, 2,
            "the other files must still complete: {tasks:?}"
        );
        assert_eq!(batch.succeeded, 2);
        assert_eq!(batch.failed, 1);

        let remote_found = ["a.txt", "b.txt", "c.txt"]
            .iter()
            .filter(|name| server.remote_file_exists(&format!("/batchero/batchsrc/{name}")))
            .count();
        assert_eq!(remote_found, 2, "two remote files should be uploaded");
    }

    #[tokio::test]
    async fn prepared_entries_remain_pending_and_honor_individual_cancellation() {
        for direction in [TransferDirection::Upload, TransferDirection::Download] {
            for directory in [false, true] {
                let server = TestSftpServer::start().await;
                let session = server.connect_session().await;
                let manager = TransferManager::new(&AppConfig::default());
                let local_dir = tempfile::tempdir().unwrap();
                let names: &[&str] = if directory {
                    &["a.txt", "b.txt"]
                } else {
                    &["a.txt"]
                };
                let policy = TransferOverwritePolicy::FailIfExists;
                for name in names {
                    match direction {
                        TransferDirection::Upload => {
                            tokio::fs::write(local_dir.path().join(name), b"payload")
                                .await
                                .unwrap();
                        }
                        TransferDirection::Download => {
                            server
                                .write_remote_file(&format!("/source/{name}"), b"payload")
                                .await;
                        }
                    }
                }

                let prepared = match direction {
                    TransferDirection::Upload => {
                        let source = if directory {
                            local_dir.path().to_path_buf()
                        } else {
                            local_dir.path().join("a.txt")
                        };
                        manager
                            .prepare_upload_entry_for_session_with_policy(
                                &session, 42, &source, "/target", policy,
                            )
                            .await
                    }
                    TransferDirection::Download => {
                        let source = if directory {
                            "/source"
                        } else {
                            "/source/a.txt"
                        };
                        manager
                            .prepare_download_entry_for_session_with_policy(
                                &session,
                                42,
                                source,
                                local_dir.path(),
                                policy,
                            )
                            .await
                    }
                }
                .unwrap();

                assert_eq!(prepared.skipped, 0);
                assert_eq!(prepared.tasks.len(), names.len());
                let queue = manager.get_transfer_queue();
                assert_eq!(queue.len(), names.len());
                assert_eq!(
                    manager.cancellation_tokens.lock().unwrap().len(),
                    names.len()
                );
                for task in &queue {
                    assert_eq!(task.status, TransferStatus::Pending);
                    assert_eq!(task.session_id, 42);
                    assert_eq!(task.direction, direction);
                    assert!(!manager.is_cancelled(task.id));
                    assert_eq!(manager.overwrite_policies.lock().unwrap()[&task.id], policy);
                    match direction {
                        TransferDirection::Upload => {
                            assert!(!server.remote_file_exists(&task.remote_path));
                        }
                        TransferDirection::Download => assert!(!task.local_path.exists()),
                    }
                }

                let cancelled_id = prepared.tasks[0].id;
                manager.cancel_transfer(cancelled_id).unwrap();
                let (finished, batch) = match direction {
                    TransferDirection::Upload => {
                        manager
                            .execute_upload_tasks(&session, prepared.tasks, policy)
                            .await
                    }
                    TransferDirection::Download => {
                        manager
                            .execute_download_tasks(&session, prepared.tasks, policy)
                            .await
                    }
                }
                .unwrap();

                assert_eq!(batch.failed, 1);
                assert_eq!(batch.succeeded, (names.len() - 1) as u64);
                assert_eq!(finished.len(), names.len());
                for task in finished {
                    let destination = match direction {
                        TransferDirection::Upload => {
                            server.root.join(task.remote_path.trim_start_matches('/'))
                        }
                        TransferDirection::Download => task.local_path,
                    };
                    if task.id == cancelled_id {
                        assert_eq!(task.status, TransferStatus::Cancelled);
                        assert!(!destination.exists());
                    } else {
                        assert_eq!(task.status, TransferStatus::Completed);
                        assert_eq!(tokio::fs::read(destination).await.unwrap(), b"payload");
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn retry_transfer_after_pending_cancellation_uses_fresh_uncancelled_task() {
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let manager = TransferManager::new(&AppConfig::default());
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("retry-pending.txt");
        tokio::fs::write(&local_path, b"retry payload")
            .await
            .unwrap();

        let prepared = manager
            .prepare_upload_entry_for_session_with_policy(
                &session,
                42,
                &local_path,
                "/target",
                TransferOverwritePolicy::Replace,
            )
            .await
            .unwrap();
        let original_id = prepared.tasks[0].id;
        manager.cancel_transfer(original_id).unwrap();
        assert!(manager.is_cancelled(original_id));

        let retried = manager
            .retry_transfer(&session, 1, original_id)
            .await
            .expect("retrying a pending cancellation must start a fresh transfer");

        assert_ne!(retried.id, original_id);
        assert!(matches!(retried.status, TransferStatus::Completed));
        assert!(!manager.is_cancelled(retried.id));
        assert!(
            !manager
                .cancellation_tokens
                .lock()
                .unwrap()
                .contains_key(&original_id),
            "the stale token for the cancelled pending task must be removed"
        );
        assert_eq!(
            tokio::fs::read(server.root.join("target/retry-pending.txt"))
                .await
                .unwrap(),
            b"retry payload"
        );
    }

    #[tokio::test]
    async fn prepare_upload_entry_reports_missing_local_before_starting() {
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let manager = TransferManager::new(&AppConfig::default());

        let result = manager
            .prepare_upload_entry_for_session_with_policy(
                &session,
                1,
                "/does/not/exist",
                "/upload",
                TransferOverwritePolicy::default(),
            )
            .await;

        assert!(result.is_err());
        assert!(manager.get_transfer_queue().is_empty());
    }

    #[tokio::test]
    async fn prepare_download_entry_reports_missing_remote_before_starting() {
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let manager = TransferManager::new(&AppConfig::default());
        let local_dir = tempfile::tempdir().unwrap();

        let result = manager
            .prepare_download_entry_for_session_with_policy(
                &session,
                1,
                "/does/not/exist",
                local_dir.path(),
                TransferOverwritePolicy::default(),
            )
            .await;

        assert!(result.is_err());
        assert!(manager.get_transfer_queue().is_empty());
    }

    #[tokio::test]
    async fn enqueue_download_entry_continues_after_one_file_failure() {
        // Given: a manager without retries and three remote files whose first
        // READ fails (one-shot).
        let config = AppConfig {
            transfer_retry_count: 0,
            ..AppConfig::default()
        };
        let manager = TransferManager::new(&config);
        let server = TestSftpServer::start().await;
        for name in ["a.txt", "b.txt", "c.txt"] {
            server
                .write_remote_file(&format!("/batchdir/{name}"), b"data")
                .await;
        }
        let session = server.connect_session().await;
        let local_dir = tempfile::tempdir().unwrap();

        server
            .failures
            .fail_remote_read
            .store(true, Ordering::SeqCst);

        // When: the whole remote directory is downloaded as a batch
        let (tasks, batch) = manager
            .enqueue_download_entry(&session, "/batchdir", local_dir.path())
            .await
            .expect("batch must complete even when a file fails");

        // Then: exactly one file failed, the other two completed, and ALL
        // files were enqueued (issue #311).
        assert_eq!(tasks.len(), 3, "all discovered files must be enqueued");
        assert_eq!(manager.get_transfer_queue().len(), 3);
        let failed = tasks
            .iter()
            .filter(|task| matches!(task.status, TransferStatus::Failed { .. }))
            .count();
        let completed = tasks
            .iter()
            .filter(|task| matches!(task.status, TransferStatus::Completed))
            .count();
        assert_eq!(failed, 1, "exactly one file should fail: {tasks:?}");
        assert_eq!(
            completed, 2,
            "the other files must still complete: {tasks:?}"
        );
        assert_eq!(batch.succeeded, 2);
        assert_eq!(batch.failed, 1);
        assert_eq!(
            server.opendir_count(),
            1,
            "directory preparation must reuse one walk for files and directories"
        );

        let local_found = ["a.txt", "b.txt", "c.txt"]
            .iter()
            .filter(|name| local_dir.path().join("batchdir").join(name).is_file())
            .count();
        assert_eq!(local_found, 2, "two local files should be downloaded");
    }

    #[tokio::test]
    async fn retry_transfer_re_enqueues_failed_upload_and_completes() {
        // Given: a manager configured for no retries (so the first attempt
        // fails permanently) and a server whose first WRITE fails one-shot.
        let config = AppConfig {
            transfer_retry_count: 0,
            ..AppConfig::default()
        };
        let manager = TransferManager::new(&config);
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("retry.txt");
        tokio::fs::write(&local_path, b"retry me").await.unwrap();

        server
            .failures
            .fail_remote_write
            .store(true, Ordering::SeqCst);
        manager
            .enqueue_upload(&session, &local_path, "/upload/retry.txt")
            .await
            .expect_err("the first upload should fail");
        let failed_task = manager
            .get_transfer_queue()
            .into_iter()
            .find(|task| task.remote_path == "/upload/retry.txt")
            .expect("failed task must remain in the queue");
        assert!(
            matches!(failed_task.status, TransferStatus::Failed { .. }),
            "first attempt should fail: {:?}",
            failed_task.status
        );

        // When: the failed task is retried after its future has settled.
        let retried = manager
            .retry_transfer(&session, 1, failed_task.id)
            .await
            .expect("retry of a finished task should succeed");

        // Then: the retry uses a fresh task id and completes.
        assert_ne!(retried.id, failed_task.id, "retry must create a fresh task");
        assert!(matches!(retried.status, TransferStatus::Completed));
        assert!(server.remote_file_exists("/upload/retry.txt"));
    }

    #[tokio::test]
    async fn retry_transfer_rejects_different_endpoint_without_io() {
        // Given: a terminal upload task created for server A and a live session to server B.
        let server_a = TestSftpServer::start().await;
        let server_b = TestSftpServer::start().await;
        let session_a = server_a.connect_session().await;
        let session_b = server_b.connect_session().await;
        let manager = TransferManager::new(&AppConfig::default());
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("retry-endpoint.txt");
        tokio::fs::write(&local_path, b"must not reach server b")
            .await
            .unwrap();
        let task = TransferTask {
            id: 45,
            session_id: 1,
            endpoint: TransferEndpoint::from_session(&session_a),
            direction: TransferDirection::Upload,
            local_path,
            remote_path: "/upload/retry-endpoint.txt".to_string(),
            status: TransferStatus::Failed {
                message: "initial failure".to_string(),
            },
            bytes_transferred: 0,
            total_bytes: 0,
        };
        manager.insert_task(task);

        // When: retrying that task through server B.
        let err = manager
            .retry_transfer(&session_b, 2, 45)
            .await
            .expect_err("retry through a different endpoint must be rejected");

        // Then: rejection happens before any I/O and the original failed task remains inspectable.
        assert!(
            matches!(err, TransferError::EndpointMismatch { task_id: 45, .. }),
            "unexpected error: {err:?}"
        );
        assert!(!server_b.remote_file_exists("/upload/retry-endpoint.txt"));
        let queue = manager.get_transfer_queue();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].id, 45);
        assert!(matches!(queue[0].status, TransferStatus::Failed { .. }));
    }

    #[test]
    fn transfer_endpoint_normalizes_host_case() {
        assert_eq!(
            TransferEndpoint::new("Example.COM", 22, "test"),
            TransferEndpoint::new("example.com", 22, "test")
        );
    }

    #[tokio::test]
    async fn retry_transfer_rejects_host_and_username_mismatches() {
        // Given: terminal tasks whose endpoint differs from the live session by exactly one field.
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let manager = TransferManager::new(&AppConfig::default());
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("retry-endpoint-fields.txt");
        tokio::fs::write(&local_path, b"must not transfer")
            .await
            .unwrap();
        let mismatches = [
            (
                47,
                TransferEndpoint::new("other.example.com", session.port(), session.username()),
            ),
            (
                48,
                TransferEndpoint::new(session.host(), session.port(), "other-user"),
            ),
        ];

        for (task_id, endpoint) in mismatches {
            manager.insert_task(TransferTask {
                id: task_id,
                session_id: 1,
                endpoint,
                direction: TransferDirection::Upload,
                local_path: local_path.clone(),
                remote_path: format!("/upload/retry-{task_id}.txt"),
                status: TransferStatus::Failed {
                    message: "initial failure".to_string(),
                },
                bytes_transferred: 0,
                total_bytes: 0,
            });

            let err = manager
                .retry_transfer(&session, 1, task_id)
                .await
                .expect_err("host/username mismatch must be rejected");

            assert!(
                matches!(err, TransferError::EndpointMismatch { task_id: actual, .. } if actual == task_id),
                "unexpected error for task {task_id}: {err:?}"
            );
            assert!(manager.find_task(task_id).is_some());
        }
    }

    #[tokio::test]
    async fn retry_transfer_allows_same_endpoint_reconnect_and_records_current_session() {
        // Given: a terminal task for a server, followed by a new session to the same endpoint.
        let server = TestSftpServer::start().await;
        let original_session = server.connect_session().await;
        let manager = TransferManager::new(&AppConfig::default());
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("retry-reconnect.txt");
        tokio::fs::write(&local_path, b"retry after reconnect")
            .await
            .unwrap();
        let task = TransferTask {
            id: 46,
            session_id: 1,
            endpoint: TransferEndpoint::from_session(&original_session),
            direction: TransferDirection::Upload,
            local_path,
            remote_path: "/upload/retry-reconnect.txt".to_string(),
            status: TransferStatus::Failed {
                message: "initial failure".to_string(),
            },
            bytes_transferred: 0,
            total_bytes: 0,
        };
        manager.insert_task(task);
        drop(original_session);
        let reconnected_session = server.connect_session().await;

        // When: retrying through the same endpoint on the replacement session.
        let retried = manager
            .retry_transfer(&reconnected_session, 2, 46)
            .await
            .expect("same-endpoint reconnect must be retryable");

        // Then: the new execution records the session that actually performed it.
        assert_eq!(retried.session_id, 2);
        assert!(matches!(retried.status, TransferStatus::Completed));
        assert!(server.remote_file_exists("/upload/retry-reconnect.txt"));
    }

    #[tokio::test]
    async fn retry_transfer_rejects_in_progress_task() {
        // Given: a task that is currently InProgress and already in the queue.
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let manager = TransferManager::new(&AppConfig::default());
        manager.insert_task(TransferTask {
            id: 44,
            session_id: 1,
            endpoint: test_endpoint(),
            direction: TransferDirection::Upload,
            local_path: PathBuf::from("/tmp/x.txt"),
            remote_path: "/upload/x.txt".to_string(),
            status: TransferStatus::InProgress,
            bytes_transferred: 0,
            total_bytes: 0,
        });

        // When: retry is requested for a non-terminal task.
        let err = manager
            .retry_transfer(&session, 1, 44)
            .await
            .expect_err("retry of an in-progress task must be rejected");

        // Then: the public contract reports that no retryable task exists.
        assert!(
            matches!(err, TransferError::TaskNotFound { task_id: 44 }),
            "in-progress tasks are not retryable: {err:?}"
        );
    }
}
