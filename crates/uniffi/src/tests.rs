use std::sync::atomic::Ordering;
use std::time::Duration;

use dockbridge_core::{TransferDirection, TransferEndpoint, TransferStatus, TransferTask};

use super::session::finish_disconnected_monitor;
use super::*;
use dockbridge_core::sftp::test_server::TestSftpServer;

#[test]
fn secret_credential_into_inner_preserves_value() {
    let inner = SecretCredential::new_for_test("ffi-secret".to_string()).into_inner();
    assert_eq!(inner.as_str(), "ffi-secret");
}

#[derive(Default)]
struct RecordingDisconnectHandler {
    events: std::sync::Mutex<Vec<(u64, String)>>,
}

impl ConnectionEventHandler for RecordingDisconnectHandler {
    fn on_session_disconnected(&self, session_id: u64, reason: String) {
        self.events.lock().unwrap().push((session_id, reason));
    }
}

struct NoopHostKeyHandler;

#[async_trait::async_trait]
impl HostKeyHandler for NoopHostKeyHandler {
    async fn prompt_unknown_host(&self, _: HostKeyChallenge) -> bool {
        false
    }
}

struct NoopAuthPromptHandler;

#[async_trait::async_trait]
impl KeyboardInteractivePromptHandler for NoopAuthPromptHandler {
    async fn prompt(
        &self,
        _: String,
        _: String,
        _: Vec<KbdInteractivePromptRecord>,
    ) -> Vec<Option<String>> {
        Vec::new()
    }
}

fn client_with_session(
    session: SshSession,
    handler: Arc<dyn ConnectionEventHandler>,
) -> Arc<DockBridgeClient> {
    client_with_session_and_known_hosts(
        session,
        handler,
        std::path::PathBuf::from("/tmp/nonexistent"),
    )
}

fn client_with_session_and_known_hosts(
    session: SshSession,
    handler: Arc<dyn ConnectionEventHandler>,
    known_hosts_path: std::path::PathBuf,
) -> Arc<DockBridgeClient> {
    Arc::new(DockBridgeClient {
        config: AppConfig {
            session_health_check_interval_secs: 1,
            transfer_retry_count: 0,
            ..AppConfig::default()
        },
        known_hosts: Arc::new(AsyncMutex::new(KnownHostsManager::load_or_empty(
            known_hosts_path,
        ))),
        host_key_handler: Arc::new(NoopHostKeyHandler),
        auth_prompt_handler: Arc::new(NoopAuthPromptHandler),
        connection_event_handler: handler,
        sessions: Arc::new(AsyncMutex::new(HashMap::from([(1u64, Arc::new(session))]))),
        monitors: Arc::new(AsyncMutex::new(HashMap::new())),
        next_session_id: AtomicU64::new(2),
        transfer_manager: Arc::new(TransferManager::new(&AppConfig {
            session_health_check_interval_secs: 1,
            transfer_retry_count: 0,
            ..AppConfig::default()
        })),
    })
}

#[tokio::test]
async fn known_hosts_methods_are_safe_on_tokio_runtime_and_preserve_operations() {
    let server = TestSftpServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let known_hosts_path = directory.path().join("known_hosts.json");
    std::fs::write(
        &known_hosts_path,
        r#"{"entries":[{"host":"example.com","port":22,"fingerprint_sha256":"fingerprint","algorithm":"ssh-ed25519"}],"hashed_entries":[]}"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&known_hosts_path, std::fs::Permissions::from_mode(0o600))
            .unwrap();
    }
    let client = client_with_session_and_known_hosts(
        server.connect_session().await,
        Arc::new(RecordingDisconnectHandler::default()),
        known_hosts_path.clone(),
    );

    assert!(matches!(
        client.known_hosts_status().await,
        KnownHostsStatusRecord::Available
    ));
    assert_eq!(client.known_hosts_entries().await.len(), 1);
    assert!(client
        .known_hosts_remove("example.com".to_string(), 22)
        .await
        .unwrap());
    assert!(client.known_hosts_entries().await.is_empty());
    client.known_hosts_reset(true).await.unwrap();
    client.known_hosts_repair_permissions().await.unwrap();
    assert!(matches!(
        client.known_hosts_status().await,
        KnownHostsStatusRecord::Available
    ));
    assert!(known_hosts_path.exists());
}

#[tokio::test]
async fn session_endpoint_returns_connected_session_identity() {
    let server = TestSftpServer::start().await;
    let session = server.connect_session().await;
    let expected = TransferEndpoint::from_session(&session);
    let client = client_with_session(session, Arc::new(RecordingDisconnectHandler::default()));

    let endpoint = client
        .session_endpoint(1)
        .await
        .expect("session endpoint should be available");

    assert_eq!(endpoint.host, expected.host);
    assert_eq!(endpoint.port, expected.port);
    assert_eq!(endpoint.username, expected.username);
}

#[tokio::test]
async fn list_directory_async_returns_remote_files() {
    let server = TestSftpServer::start().await;
    server.write_remote_file("/list/item.txt", b"payload").await;
    let handler = Arc::new(RecordingDisconnectHandler::default());
    let client = client_with_session(server.connect_session().await, handler);

    let files = client
        .list_directory(1, "/list".to_string())
        .await
        .expect("async list_directory should return remote entries");

    assert_eq!(files.len(), 1);
    assert_eq!(files[0].name, "item.txt");
    assert_eq!(files[0].path, "/list/item.txt");
    assert!(!files[0].is_directory);
}

#[tokio::test]
async fn list_directory_invalid_path_preserves_structured_error() {
    let server = TestSftpServer::start().await;
    let client = client_with_session(
        server.connect_session().await,
        Arc::new(RecordingDisconnectHandler::default()),
    );

    let error = match client.list_directory(1, "../bad".to_string()).await {
        Err(error) => error,
        Ok(_) => panic!("parent traversal must be rejected"),
    };

    assert_eq!(
        error,
        DockBridgeError::InvalidRemotePath {
            path: "../bad".to_string(),
        }
    );
}

#[tokio::test]
async fn async_connect_path_methods_round_trip() {
    let server = TestSftpServer::start().await;
    server
        .write_remote_file("/connect/item.txt", b"payload")
        .await;
    let host_key_handler = RecordingHostKeyHandler {
        accept: true,
        challenges: std::sync::Mutex::new(Vec::new()),
    };
    let config = app_config_record_with_chunk_size(4096, &server.known_hosts_path());
    let client = DockBridgeClient::new(
        config,
        Box::new(host_key_handler),
        Box::new(NoopAuthPromptHandler),
        Box::new(RecordingDisconnectHandler::default()),
    )
    .expect("client construction must succeed");
    let profile = ConnectionProfileRecord {
        host: "127.0.0.1".to_string(),
        port: server.addr.port(),
        username: "test".to_string(),
        auth_type: AuthTypeRecord::Password {
            password: SecretCredential::new_for_test("test".to_string()),
        },
    };

    let session_id = client
        .connect(profile)
        .await
        .expect("async connect must succeed");
    assert!(
        client.monitors.lock().await.contains_key(&session_id),
        "successful connect must register a health monitor"
    );
    let initial = client
        .get_initial_directory(session_id)
        .await
        .expect("initial directory must load");
    assert!(!initial.is_empty());
    let files = client
        .list_directory(session_id, "/connect".to_string())
        .await
        .expect("list directory must succeed");
    assert_eq!(files.len(), 1);
    let stat = client
        .stat(session_id, "/connect/item.txt".to_string(), false)
        .await
        .expect("stat must succeed");
    assert_eq!(stat.name, "item.txt");
    client
        .disconnect(session_id)
        .await
        .expect("disconnect must succeed");
    assert!(
        client.get_initial_directory(session_id).await.is_err(),
        "disconnected session must be removed"
    );
    assert!(
        !client.monitors.lock().await.contains_key(&session_id),
        "disconnect must remove the health monitor registration"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn async_stat_follow_symlinks_resolves_target_metadata() {
    let server = TestSftpServer::start().await;
    server
        .write_remote_file("/links/target.txt", b"symlink target payload")
        .await;
    std::os::unix::fs::symlink(
        server.root.join("links/target.txt"),
        server.root.join("links/link.txt"),
    )
    .unwrap();
    let client = client_with_session(
        server.connect_session().await,
        Arc::new(RecordingDisconnectHandler::default()),
    );

    let link_stat = client
        .stat(1, "/links/link.txt".to_string(), false)
        .await
        .expect("symlink metadata must load");
    assert_eq!(link_stat.name, "link.txt");
    assert!(link_stat.is_symlink);

    let target_stat = client
        .stat(1, "/links/link.txt".to_string(), true)
        .await
        .expect("followed symlink metadata must load");
    assert_eq!(target_stat.name, "link.txt");
    assert!(!target_stat.is_symlink);
    assert!(!target_stat.is_directory);
    assert_eq!(target_stat.size, b"symlink target payload".len() as u64);
}

#[cfg(unix)]
#[tokio::test]
async fn async_remote_namespace_methods_round_trip() {
    let server = TestSftpServer::start().await;
    let client = client_with_session(
        server.connect_session().await,
        Arc::new(RecordingDisconnectHandler::default()),
    );
    server.write_remote_file("/ops/item.txt", b"payload").await;
    assert!(client
        .remote_path_exists(1, "/ops/item.txt".to_string())
        .await
        .expect("existing file check must succeed"));
    assert!(!client
        .remote_path_exists(1, "/ops/missing.txt".to_string())
        .await
        .expect("missing path check must succeed"));

    client
        .create_directory(1, "/ops".to_string())
        .await
        .expect_err("create_directory must fail when the directory already exists");
    client
        .create_directory(1, "/ops/nested".to_string())
        .await
        .expect("create_directory must succeed");
    let nested_stat = client
        .stat(1, "/ops/nested".to_string(), false)
        .await
        .expect("created directory must be visible");
    assert!(nested_stat.is_directory);
    client
        .rename_no_overwrite(
            1,
            "/ops/item.txt".to_string(),
            "/ops/renamed.txt".to_string(),
        )
        .await
        .expect("rename_no_overwrite must succeed");
    server
        .write_remote_file("/ops/other.txt", b"replacement payload")
        .await;
    client
        .rename_no_overwrite(
            1,
            "/ops/other.txt".to_string(),
            "/ops/renamed.txt".to_string(),
        )
        .await
        .expect_err("rename_no_overwrite must refuse an existing destination");
    let protected_stat = client
        .stat(1, "/ops/renamed.txt".to_string(), false)
        .await
        .expect("protected destination must remain visible");
    assert_eq!(protected_stat.size, b"payload".len() as u64);
    client
        .delete(1, "/ops/other.txt".to_string())
        .await
        .expect("rename source must remain removable after refusal");
    client
        .set_permissions(1, "/ops/renamed.txt".to_string(), 0o600)
        .await
        .expect("set_permissions must succeed");
    let stat = client
        .stat(1, "/ops/renamed.txt".to_string(), false)
        .await
        .expect("stat must succeed");
    assert_eq!(stat.permissions.map(|mode| mode & 0o777), Some(0o600));

    tokio::fs::symlink(
        server.root.join("ops/renamed.txt"),
        server.root.join("ops/link"),
    )
    .await
    .unwrap();
    let target = client
        .read_link(1, "/ops/link".to_string())
        .await
        .expect("read_link must succeed");
    assert_eq!(target, "/ops/renamed.txt");
    tokio::fs::symlink(
        server.root.join("missing-target"),
        server.root.join("ops/dangling"),
    )
    .await
    .unwrap();
    assert!(
        client
            .remote_path_exists(1, "/ops/dangling".to_string())
            .await
            .expect("dangling symlink check must succeed"),
        "dangling symlink must count as an occupied destination"
    );

    client
        .rename(
            1,
            "/ops/renamed.txt".to_string(),
            "/ops/final.txt".to_string(),
        )
        .await
        .expect("rename must succeed");
    client
        .delete(1, "/ops/final.txt".to_string())
        .await
        .expect("delete must succeed");
    assert!(
        client
            .stat(1, "/ops/final.txt".to_string(), false)
            .await
            .is_err(),
        "deleted file must no longer exist"
    );
    client
        .delete_entry(1, "/ops".to_string(), false)
        .await
        .expect_err("non-recursive delete_entry must reject a non-empty directory");
    let removed = client
        .delete_entry(1, "/ops".to_string(), true)
        .await
        .expect("recursive delete_entry must succeed");
    assert_eq!(removed, 4, "expected links, nested directory, and /ops");
    assert!(
        client.stat(1, "/ops".to_string(), false).await.is_err(),
        "recursive delete_entry must remove /ops itself"
    );
}

async fn wait_for_transfer_queue_condition(
    client: &DockBridgeClient,
    timeout_message: &str,
    mut condition: impl FnMut(&[TransferTaskRecord]) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let queue = client.get_transfer_queue();
            if condition(&queue) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect(timeout_message);
}

async fn wait_for_completed_transfers(client: &DockBridgeClient, expected: usize) {
    wait_for_transfer_queue_condition(client, "transfer tasks must complete", |queue| {
        assert!(
            !queue
                .iter()
                .any(|task| matches!(task.status, TransferStatusRecord::Failed { .. })),
            "transfer task must not fail"
        );
        queue
            .iter()
            .filter(|task| matches!(task.status, TransferStatusRecord::Completed))
            .count()
            >= expected
    })
    .await;
}

async fn wait_for_failed_transfer_id(client: &DockBridgeClient) -> u64 {
    let mut failed_id = None;
    wait_for_transfer_queue_condition(client, "transfer task must fail", |queue| {
        failed_id = queue
            .iter()
            .find(|task| matches!(task.status, TransferStatusRecord::Failed { .. }))
            .map(|task| task.id);
        failed_id.is_some()
    })
    .await;
    failed_id.expect("failed transfer id must be observed")
}

async fn wait_for_disconnect_events(handler: &RecordingDisconnectHandler) -> Vec<(u64, String)> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let events = handler.events.lock().unwrap().clone();
            if !events.is_empty() {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("session disconnect event must be observed")
}

fn assert_other_error_contains(error: DockBridgeError, expected: &str) {
    match error {
        DockBridgeError::Other { message } => assert!(
            message.contains(expected),
            "error message must contain {expected:?}: {message}"
        ),
        other => panic!("expected Other error containing {expected:?}, got {other:?}"),
    }
}

#[tokio::test]
async fn async_upload_and_download_entries_complete() {
    let server = TestSftpServer::start().await;
    let client = client_with_session(
        server.connect_session().await,
        Arc::new(RecordingDisconnectHandler::default()),
    );
    let local = tempfile::tempdir().unwrap();
    let upload_path = local.path().join("upload-input.txt");
    std::fs::write(&upload_path, b"transfer round trip").unwrap();
    let download_dir = local.path().join("download");
    std::fs::create_dir(&download_dir).unwrap();

    client
        .upload_entry(
            1,
            upload_path.to_string_lossy().into_owned(),
            "/upload".to_string(),
            TransferOverwritePolicyRecord::Replace,
        )
        .await
        .expect("upload registration must succeed");
    wait_for_completed_transfers(&client, 1).await;
    assert_eq!(
        std::fs::read(server.root.join("upload/upload-input.txt")).unwrap(),
        b"transfer round trip"
    );

    client
        .download_entry(
            1,
            "/upload/upload-input.txt".to_string(),
            download_dir.to_string_lossy().into_owned(),
            TransferOverwritePolicyRecord::Replace,
        )
        .await
        .expect("download registration must succeed");
    wait_for_completed_transfers(&client, 2).await;
    assert_eq!(
        std::fs::read(download_dir.join("upload-input.txt")).unwrap(),
        b"transfer round trip"
    );
}

#[tokio::test]
async fn async_upload_and_download_wrappers_round_trip() {
    let server = TestSftpServer::start().await;
    let client = client_with_session(
        server.connect_session().await,
        Arc::new(RecordingDisconnectHandler::default()),
    );
    let local = tempfile::tempdir().unwrap();
    let upload_path = local.path().join("wrapper-input.txt");
    std::fs::write(&upload_path, b"wrapper round trip").unwrap();
    let download_dir = local.path().join("download");
    std::fs::create_dir(&download_dir).unwrap();

    client
        .upload(
            1,
            upload_path.to_string_lossy().into_owned(),
            "/upload".to_string(),
            TransferOverwritePolicyRecord::Replace,
        )
        .await
        .expect("upload wrapper registration must succeed");
    wait_for_completed_transfers(&client, 1).await;
    assert_eq!(
        std::fs::read(server.root.join("upload/wrapper-input.txt")).unwrap(),
        b"wrapper round trip"
    );

    client
        .download(
            1,
            "/upload/wrapper-input.txt".to_string(),
            download_dir.to_string_lossy().into_owned(),
            TransferOverwritePolicyRecord::Replace,
        )
        .await
        .expect("download wrapper registration must succeed");
    wait_for_completed_transfers(&client, 2).await;
    assert_eq!(
        std::fs::read(download_dir.join("wrapper-input.txt")).unwrap(),
        b"wrapper round trip"
    );
}

#[tokio::test]
async fn upload_connection_lost_removes_session_and_notifies_once() {
    let server = TestSftpServer::start().await;
    server
        .failures
        .fail_remote_write_connection_lost
        .store(true, Ordering::SeqCst);
    let handler = Arc::new(RecordingDisconnectHandler::default());
    let client = client_with_session(server.connect_session().await, handler.clone());
    let local = tempfile::tempdir().unwrap();
    let upload_path = local.path().join("disconnect-input.txt");
    std::fs::write(&upload_path, b"disconnect during upload").unwrap();

    client
        .upload_entry(
            1,
            upload_path.to_string_lossy().into_owned(),
            "/upload".to_string(),
            TransferOverwritePolicyRecord::Replace,
        )
        .await
        .expect("upload registration must succeed");
    wait_for_failed_transfer_id(&client).await;

    let events = wait_for_disconnect_events(&handler).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, 1);
    assert!(events[0].1.to_lowercase().contains("connection lost"));
    assert!(!client.sessions.lock().await.contains_key(&1));
}

#[tokio::test]
async fn download_connection_lost_removes_session_and_notifies_once() {
    let server = TestSftpServer::start().await;
    server
        .write_remote_file(
            "/download/disconnect-input.txt",
            b"disconnect during download",
        )
        .await;
    server
        .failures
        .fail_remote_read_connection_lost
        .store(true, Ordering::SeqCst);
    let handler = Arc::new(RecordingDisconnectHandler::default());
    let client = client_with_session(server.connect_session().await, handler.clone());
    let local = tempfile::tempdir().unwrap();

    client
        .download_entry(
            1,
            "/download/disconnect-input.txt".to_string(),
            local.path().to_string_lossy().into_owned(),
            TransferOverwritePolicyRecord::Replace,
        )
        .await
        .expect("download registration must succeed");
    wait_for_failed_transfer_id(&client).await;

    let events = wait_for_disconnect_events(&handler).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, 1);
    assert!(events[0].1.to_lowercase().contains("connection lost"));
    assert!(!client.sessions.lock().await.contains_key(&1));
}

#[tokio::test]
async fn retry_connection_lost_removes_session_after_non_connection_failure_keeps_it() {
    let server = TestSftpServer::start().await;
    server
        .failures
        .fail_remote_write_remaining
        .store(2, Ordering::SeqCst);
    let handler = Arc::new(RecordingDisconnectHandler::default());
    let client = client_with_session(server.connect_session().await, handler.clone());
    let local = tempfile::tempdir().unwrap();
    let upload_path = local.path().join("retry-disconnect-input.txt");
    std::fs::write(&upload_path, b"retry disconnect").unwrap();

    client
        .upload_entry(
            1,
            upload_path.to_string_lossy().into_owned(),
            "/upload".to_string(),
            TransferOverwritePolicyRecord::Replace,
        )
        .await
        .expect("upload registration must succeed");
    let failed_task_id = wait_for_failed_transfer_id(&client).await;
    assert!(client.sessions.lock().await.contains_key(&1));
    assert!(handler.events.lock().unwrap().is_empty());

    client
        .retry_transfer(1, failed_task_id)
        .await
        .expect("non-connection retry registration must succeed");
    let non_connection_retry_id = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let replacement = client.get_transfer_queue().into_iter().find(|task| {
                task.id != failed_task_id
                    && matches!(task.status, TransferStatusRecord::Failed { .. })
            });
            if let Some(task) = replacement {
                break task.id;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("non-connection retry failure must be observed");
    assert!(client.sessions.lock().await.contains_key(&1));
    assert!(handler.events.lock().unwrap().is_empty());

    server
        .failures
        .fail_remote_write_connection_lost
        .store(true, Ordering::SeqCst);
    client
        .retry_transfer(1, non_connection_retry_id)
        .await
        .expect("connection-loss retry registration must succeed");

    let events = wait_for_disconnect_events(&handler).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, 1);
    assert!(events[0].1.to_lowercase().contains("connection lost"));
    assert!(!client.sessions.lock().await.contains_key(&1));
}

#[tokio::test]
async fn async_transfer_preparation_errors_do_not_enqueue_tasks() {
    let server = TestSftpServer::start().await;
    let client = client_with_session(
        server.connect_session().await,
        Arc::new(RecordingDisconnectHandler::default()),
    );
    let local = tempfile::tempdir().unwrap();
    let download_dir = local.path().join("download");
    std::fs::create_dir(&download_dir).unwrap();

    let error = client
        .upload_entry(
            1,
            local
                .path()
                .join("missing.txt")
                .to_string_lossy()
                .into_owned(),
            "/upload".to_string(),
            TransferOverwritePolicyRecord::Replace,
        )
        .await
        .unwrap_err();
    assert_other_error_contains(error, "missing.txt");
    assert!(
        client.get_transfer_queue().is_empty(),
        "failed upload preparation must not enqueue a task"
    );

    let error = client
        .download_entry(
            1,
            "/upload/missing.txt".to_string(),
            download_dir.to_string_lossy().into_owned(),
            TransferOverwritePolicyRecord::Replace,
        )
        .await
        .unwrap_err();
    assert_other_error_contains(error, "/upload/missing.txt");
    assert!(
        client.get_transfer_queue().is_empty(),
        "failed download preparation must not enqueue a task"
    );

    let error = client.retry_transfer(1, 999_999).await.unwrap_err();
    assert_other_error_contains(error, "task 999999 not found");
}

#[tokio::test]
async fn async_retry_transfer_rejects_foreign_endpoint_and_retries_failed_task() {
    let server = TestSftpServer::start().await;
    let other_server = TestSftpServer::start().await;
    let client = client_with_session(
        server.connect_session().await,
        Arc::new(RecordingDisconnectHandler::default()),
    );
    client
        .sessions
        .lock()
        .await
        .insert(2, Arc::new(other_server.connect_session().await));
    let local = tempfile::tempdir().unwrap();
    let upload_path = local.path().join("retry-input.txt");
    std::fs::write(&upload_path, b"retry round trip").unwrap();
    server
        .failures
        .fail_remote_write_remaining
        .store(10, Ordering::SeqCst);

    client
        .upload_entry(
            1,
            upload_path.to_string_lossy().into_owned(),
            "/upload".to_string(),
            TransferOverwritePolicyRecord::Replace,
        )
        .await
        .expect("upload registration must succeed");
    let failed_task_id = wait_for_failed_transfer_id(&client).await;
    server
        .failures
        .fail_remote_write_remaining
        .store(0, Ordering::SeqCst);

    let error = client.retry_transfer(2, failed_task_id).await.unwrap_err();
    assert_other_error_contains(error, "belongs to test@127.0.0.1");
    assert!(
        !other_server.remote_file_exists("/upload/retry-input.txt"),
        "rejected retry must not perform I/O on the other endpoint"
    );

    client
        .retry_transfer(1, failed_task_id)
        .await
        .expect("same-endpoint retry registration must succeed");
    wait_for_transfer_queue_condition(&client, "retried transfer must complete", |queue| {
        assert!(
            !queue.iter().any(|task| {
                task.id != failed_task_id
                    && matches!(task.status, TransferStatusRecord::Failed { .. })
            }),
            "retried transfer task must not fail"
        );
        queue.iter().all(|task| task.id != failed_task_id)
            && queue
                .iter()
                .any(|task| matches!(task.status, TransferStatusRecord::Completed))
    })
    .await;
    assert_eq!(
        std::fs::read(server.root.join("upload/retry-input.txt")).unwrap(),
        b"retry round trip"
    );
}

#[tokio::test]
async fn async_retry_transfer_allows_same_endpoint_after_reconnect() {
    let server = TestSftpServer::start().await;
    let client = client_with_session(
        server.connect_session().await,
        Arc::new(RecordingDisconnectHandler::default()),
    );
    let local = tempfile::tempdir().unwrap();
    let upload_path = local.path().join("retry-reconnect-input.txt");
    std::fs::write(&upload_path, b"retry after reconnect").unwrap();
    server
        .failures
        .fail_remote_write_remaining
        .store(10, Ordering::SeqCst);

    client
        .upload_entry(
            1,
            upload_path.to_string_lossy().into_owned(),
            "/upload".to_string(),
            TransferOverwritePolicyRecord::Replace,
        )
        .await
        .expect("upload registration must succeed");
    let failed_task_id = wait_for_failed_transfer_id(&client).await;
    server
        .failures
        .fail_remote_write_remaining
        .store(0, Ordering::SeqCst);
    client
        .sessions
        .lock()
        .await
        .insert(2, Arc::new(server.connect_session().await));

    client
        .retry_transfer(2, failed_task_id)
        .await
        .expect("same-endpoint reconnect retry registration must succeed");

    wait_for_transfer_queue_condition(&client, "reconnected retry must complete", |queue| {
        queue.iter().any(|task| {
            task.id != failed_task_id
                && task.session_id == 2
                && matches!(task.status, TransferStatusRecord::Completed)
        })
    })
    .await;
    assert_eq!(
        std::fs::read(server.root.join("upload/retry-reconnect-input.txt")).unwrap(),
        b"retry after reconnect"
    );
}

#[tokio::test]
async fn list_directory_connection_lost_removes_session_and_notifies_once() {
    let server = TestSftpServer::start().await;
    server
        .failures
        .fail_opendir_connection_lost
        .store(true, Ordering::SeqCst);
    let handler = Arc::new(RecordingDisconnectHandler::default());
    let client = client_with_session(server.connect_session().await, handler.clone());

    let err = match client.list_directory(1, "/list".to_string()).await {
        Ok(_) => panic!("connection-lost OPENDIR must fail the listing"),
        Err(err) => err,
    };

    assert!(
        err.to_string().contains("connection lost") || err.to_string().contains("Connection lost"),
        "unexpected error: {err}"
    );
    assert!(!client.sessions.lock().await.contains_key(&1));
    let events = handler.events.lock().unwrap().clone();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, 1);
    assert!(events[0].1.to_lowercase().contains("connection lost"));
}

#[tokio::test]
async fn list_directory_unknown_session_errors_without_cleanup() {
    let server = TestSftpServer::start().await;
    let handler = Arc::new(RecordingDisconnectHandler::default());
    let client = client_with_session(server.connect_session().await, handler.clone());

    let err = match client.list_directory(999, "/".to_string()).await {
        Ok(_) => panic!("an unknown session id must fail the listing"),
        Err(err) => err,
    };

    assert!(err.to_string().contains("session 999 not found"));
    assert!(client.sessions.lock().await.contains_key(&1));
    assert!(handler.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn async_connection_lost_result_removes_session_without_blocking_runtime() {
    let server = TestSftpServer::start().await;
    let handler = Arc::new(RecordingDisconnectHandler::default());
    let client = client_with_session(server.connect_session().await, handler.clone());

    let result = client
        .handle_session_result_async::<()>(
            1,
            Err(DockBridgeError::ConnectionLost {
                message: "connection lost during operation".to_string(),
            }),
        )
        .await;

    assert!(matches!(
        result,
        Err(DockBridgeError::ConnectionLost { .. })
    ));
    assert!(!client.sessions.lock().await.contains_key(&1));
    assert_eq!(
        *handler.events.lock().unwrap(),
        vec![(1, "connection lost during operation".to_string())]
    );
}

#[tokio::test]
async fn async_other_connection_lost_message_keeps_session() {
    let server = TestSftpServer::start().await;
    let handler = Arc::new(RecordingDisconnectHandler::default());
    let client = client_with_session(server.connect_session().await, handler.clone());

    let result = client
        .handle_session_result_async::<()>(
            1,
            Err(DockBridgeError::Other {
                message: "SFTP error: connection lost".to_string(),
            }),
        )
        .await;

    assert!(matches!(result, Err(DockBridgeError::Other { .. })));
    assert!(client.sessions.lock().await.contains_key(&1));
    assert!(handler.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn async_non_connection_error_keeps_session_without_notification() {
    let server = TestSftpServer::start().await;
    let handler = Arc::new(RecordingDisconnectHandler::default());
    let client = client_with_session(server.connect_session().await, handler.clone());

    let result = client
        .handle_session_result_async::<()>(
            1,
            Err(DockBridgeError::Other {
                message: "permission denied".to_string(),
            }),
        )
        .await;

    assert!(matches!(result, Err(DockBridgeError::Other { .. })));
    assert!(client.sessions.lock().await.contains_key(&1));
    assert!(handler.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn health_monitor_removes_session_and_emits_one_disconnect_event() {
    // Given: a monitor watching a session and a server that reports the
    // connection as lost on its next health check.
    let server = TestSftpServer::start().await;
    let handler = Arc::new(RecordingDisconnectHandler::default());
    let client = client_with_session(server.connect_session().await, handler.clone());
    server
        .failures
        .fail_realpath_connection_lost
        .store(true, Ordering::SeqCst);
    client.spawn_health_monitor_inner(1).await.unwrap();

    // When: the monitor observes the connection loss and runs cleanup.
    tokio::time::timeout(Duration::from_secs(2), async {
        while client.sessions.lock().await.contains_key(&1) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    // Then: the session is removed, the callback fired exactly once, and
    // the monitor completed rather than being aborted before cleanup.
    tokio::time::timeout(Duration::from_secs(1), async {
        while handler.events.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let events = handler.events.lock().unwrap().clone();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, 1);
    assert!(events[0].1.to_lowercase().contains("connection lost"));

    // An in-flight operation may report the same loss after the monitor
    // has won removal. Neither it nor a repeated failure may notify again.
    for _ in 0..2 {
        let result = client
            .handle_session_result_async::<()>(
                1,
                Err(DockBridgeError::ConnectionLost {
                    message: "connection lost during operation".to_string(),
                }),
            )
            .await;
        assert!(matches!(
            result,
            Err(DockBridgeError::ConnectionLost { .. })
        ));
    }
    assert_eq!(*handler.events.lock().unwrap(), events);
    assert!(!client.sessions.lock().await.contains_key(&1));
    assert!(!client.monitors.lock().await.contains_key(&1));
}

#[tokio::test]
async fn session_removal_suppresses_late_monitor_notifications() {
    // Exercise both error-driven removal and deliberate (silent) disconnect.
    for notify in [true, false] {
        let server = TestSftpServer::start().await;
        let handler = Arc::new(RecordingDisconnectHandler::default());
        let client = client_with_session(server.connect_session().await, handler.clone());
        let monitor = tokio::spawn(std::future::pending::<()>());
        client.monitors.lock().await.insert(1, monitor);

        if notify {
            let result = client
                .handle_session_result_async::<()>(
                    1,
                    Err(DockBridgeError::ConnectionLost {
                        message: "connection lost during operation".to_string(),
                    }),
                )
                .await;
            assert!(matches!(
                result,
                Err(DockBridgeError::ConnectionLost { .. })
            ));
        } else {
            client.disconnect(1).await.unwrap();
        }

        // Deterministically run the tail of a health check that already
        // observed failure, as if abort arrived after its last yield.
        finish_disconnected_monitor(
            1,
            "connection lost during health check".to_string(),
            &client.sessions,
            &client.monitors,
            &client.transfer_manager,
            client.connection_event_handler.as_ref(),
        )
        .await;

        let expected = if notify {
            vec![(1, "connection lost during operation".to_string())]
        } else {
            Vec::new()
        };
        assert_eq!(*handler.events.lock().unwrap(), expected);
        assert!(!client.sessions.lock().await.contains_key(&1));
        assert!(!client.monitors.lock().await.contains_key(&1));
    }
}

#[tokio::test]
async fn successful_and_non_connection_results_keep_session_without_notification() {
    let server = TestSftpServer::start().await;
    let handler = Arc::new(RecordingDisconnectHandler::default());
    let client = client_with_session(server.connect_session().await, handler.clone());
    assert_eq!(
        client.handle_session_result_async(1, Ok(42)).await.unwrap(),
        42
    );
    let result = client
        .handle_session_result_async::<()>(
            1,
            Err(DockBridgeError::Other {
                message: "permission denied".to_string(),
            }),
        )
        .await;
    assert!(matches!(result, Err(DockBridgeError::Other { .. })));
    assert!(client.sessions.lock().await.contains_key(&1));
    assert!(handler.events.lock().unwrap().is_empty());
}

fn task(status: TransferStatus) -> TransferTask {
    TransferTask {
        id: 1,
        session_id: 1,
        endpoint: TransferEndpoint::new("example.com", 22, "test"),
        direction: TransferDirection::Upload,
        local_path: PathBuf::from("/tmp/local.txt"),
        remote_path: "/remote.txt".to_string(),
        status,
        bytes_transferred: 0,
        total_bytes: 100,
    }
}

#[test]
fn background_transfer_result_prioritizes_connection_failure() {
    let first = task(TransferStatus::Failed {
        message: "permission denied".to_string(),
    });
    let mut second = task(TransferStatus::Failed {
        message: "write failed: connection lost".to_string(),
    });
    second.id = 2;

    let error = background_transfer_result(Ok((vec![first, second], BatchResult::default())))
        .expect_err("failed transfer tasks must become an error");

    match error {
        DockBridgeError::ConnectionLost { message } => {
            assert!(message.contains("connection lost"), "{message}");
            assert!(!message.contains("permission denied"), "{message}");
        }
        other => panic!("expected ConnectionLost error, got {other:?}"),
    }
}

#[test]
fn background_transfer_result_preserves_outer_transfer_error() {
    let error = background_transfer_result(Err(TransferError::RetriesExhausted {
        attempts: 1,
        message: "connection lost".to_string(),
    }))
    .expect_err("the outer transfer error must be preserved");

    match error {
        DockBridgeError::ConnectionLost { message } => {
            assert!(message.contains("connection lost"), "{message}")
        }
        other => panic!("expected ConnectionLost error, got {other:?}"),
    }
}

#[test]
fn transfer_task_record_maps_all_statuses() {
    // Given: every TransferStatus variant
    // When: converted to TransferTaskRecord
    // Then: each maps to the corresponding TransferStatusRecord variant
    let cases = [
        (TransferStatus::Pending, TransferStatusRecord::Pending),
        (TransferStatus::InProgress, TransferStatusRecord::InProgress),
        (TransferStatus::Completed, TransferStatusRecord::Completed),
        (TransferStatus::Cancelled, TransferStatusRecord::Cancelled),
    ];
    for (status, expected) in cases {
        let record = to_transfer_task_record(task(status));
        assert!(
            std::mem::discriminant(&record.status) == std::mem::discriminant(&expected),
            "status mapping mismatch"
        );
    }

    let failed = to_transfer_task_record(task(TransferStatus::Failed {
        message: "boom".to_string(),
    }));
    match failed.status {
        TransferStatusRecord::Failed { message } => assert_eq!(message, "boom"),
        _ => panic!("expected Failed status in record"),
    }
}

#[test]
fn transfer_task_record_maps_direction() {
    // Given: an upload and a download task
    // When: converted to TransferTaskRecord
    // Then: directions round-trip to the correct record variants
    let upload = to_transfer_task_record(task(TransferStatus::Pending));
    assert_eq!(upload.session_id, 1);
    assert!(
        std::mem::discriminant(&upload.direction)
            == std::mem::discriminant(&TransferDirectionRecord::Upload)
    );

    let mut t = task(TransferStatus::Pending);
    t.direction = TransferDirection::Download;
    let download = to_transfer_task_record(t);
    assert!(
        std::mem::discriminant(&download.direction)
            == std::mem::discriminant(&TransferDirectionRecord::Download)
    );
}

#[test]
fn batch_result_record_maps_counts() {
    // Given: a BatchResult with per-file outcomes
    // When: converted to the UniFFI record
    // Then: failed/skipped counts are preserved so Swift can surface them
    let batch = dockbridge_core::BatchResult {
        succeeded: 3,
        failed: 2,
        skipped: 1,
    };
    let record = BatchResultRecord::from(batch);
    assert_eq!(record.succeeded, 3);
    assert_eq!(record.failed, 2);
    assert_eq!(record.skipped, 1);
}

fn app_config_record_with_chunk_size(
    chunk_size_bytes: u64,
    known_hosts_path: &std::path::Path,
) -> AppConfigRecord {
    let defaults = AppConfig::default();
    AppConfigRecord {
        connection_timeout_secs: defaults.connection_timeout_secs,
        session_health_check_interval_secs: defaults.session_health_check_interval_secs,
        transfer_retry_count: defaults.transfer_retry_count,
        transfer_chunk_size_bytes: chunk_size_bytes,
        transfer_download_pipeline_depth: defaults.transfer_download_pipeline_depth as u64,
        transfer_upload_pipeline_depth: defaults.transfer_upload_pipeline_depth as u64,
        transfer_file_parallelism: defaults.transfer_file_parallelism as u64,
        ssh_inactivity_timeout_secs: defaults.ssh_inactivity_timeout_secs,
        ssh_keepalive_interval_secs: defaults.ssh_keepalive_interval_secs,
        known_hosts_path: known_hosts_path.to_string_lossy().into_owned(),
        openssh_known_hosts_path: defaults
            .openssh_known_hosts_path
            .to_string_lossy()
            .into_owned(),
        merge_openssh_known_hosts_on_connect: false,
        known_hosts_strict_mode: defaults.known_hosts_strict_mode,
        fail_connect_on_openssh_merge_error: defaults.fail_connect_on_openssh_merge_error,
        directory_walk_max_files: defaults.directory_walk_max_files,
        directory_walk_max_depth: defaults.directory_walk_max_depth,
        directory_walk_max_total_bytes: defaults.directory_walk_max_total_bytes,
    }
}

#[test]
fn dockbridge_client_new_clamps_chunk_size_below_minimum() {
    // Given: an AppConfigRecord whose chunk size is below the 4 KiB minimum
    let kh_path = std::env::temp_dir().join(format!(
        "dockbridge-uniffi-clamp-{}.json",
        std::process::id()
    ));
    let record = app_config_record_with_chunk_size(1, &kh_path);

    // When: constructing DockBridgeClient through the UniFFI boundary
    let client = DockBridgeClient::new(
        record,
        Box::new(NoopHostKeyHandler),
        Box::new(NoopAuthPromptHandler),
        Box::new(RecordingDisconnectHandler::default()),
    )
    .expect("below-minimum chunk size should be clamped");

    // Then: the resulting client stores the clamped minimum chunk size
    assert_eq!(
        client.config.transfer_chunk_size_bytes,
        MIN_TRANSFER_CHUNK_SIZE_BYTES
    );
}

#[test]
fn dockbridge_client_new_accepts_minimum_and_maximum_chunk_sizes() {
    // Given: AppConfigRecords at the exact minimum and maximum chunk boundaries
    let kh_path = std::env::temp_dir().join(format!(
        "dockbridge-uniffi-bounds-{}.json",
        std::process::id()
    ));
    for boundary in [
        MIN_TRANSFER_CHUNK_SIZE_BYTES as u64,
        MAX_TRANSFER_CHUNK_SIZE_BYTES as u64,
    ] {
        let client = DockBridgeClient::new(
            app_config_record_with_chunk_size(boundary, &kh_path),
            Box::new(NoopHostKeyHandler),
            Box::new(NoopAuthPromptHandler),
            Box::new(RecordingDisconnectHandler::default()),
        )
        .expect("boundary chunk size should be accepted");
        assert_eq!(client.config.transfer_chunk_size_bytes as u64, boundary);
    }
}

#[test]
fn dockbridge_client_new_rejects_chunk_size_above_maximum() {
    // Given: an AppConfigRecord whose chunk size exceeds the 8 MiB maximum
    let kh_path = std::env::temp_dir().join(format!(
        "dockbridge-uniffi-overmax-{}.json",
        std::process::id()
    ));
    let record =
        app_config_record_with_chunk_size((MAX_TRANSFER_CHUNK_SIZE_BYTES + 1) as u64, &kh_path);

    // When: constructing DockBridgeClient through the UniFFI boundary
    let err = match DockBridgeClient::new(
        record,
        Box::new(NoopHostKeyHandler),
        Box::new(NoopAuthPromptHandler),
        Box::new(RecordingDisconnectHandler::default()),
    ) {
        Ok(_) => panic!("above-maximum chunk size must be rejected"),
        Err(err) => err,
    };

    // Then: the UniFFI boundary rejects the oversized chunk size with a clear error
    assert!(
        matches!(
            err,
            DockBridgeError::Config { ref message }
                if message.contains("transfer_chunk_size_bytes")
                    && message.contains(&(MAX_TRANSFER_CHUNK_SIZE_BYTES + 1).to_string())
        ),
        "expected transfer_chunk_size_bytes rejection error, got: {err:?}"
    );
}

#[test]
fn map_app_error_classifies_connection_variants() {
    use dockbridge_core::{AppError, ConnectionError};

    let cases = [
        (
            AppError::Connection(ConnectionError::ConnectFailed {
                host: "example.com".to_string(),
                port: 2222,
                message: "no route".to_string(),
            }),
            DockBridgeError::ConnectFailed {
                host: "example.com".to_string(),
                port: 2222,
                message: "no route".to_string(),
            },
        ),
        (
            AppError::Connection(ConnectionError::ConnectFailed {
                host: "example.com".to_string(),
                port: 2222,
                message: "connection reset".to_string(),
            }),
            DockBridgeError::ConnectFailed {
                host: "example.com".to_string(),
                port: 2222,
                message: "connection reset".to_string(),
            },
        ),
        (
            AppError::Connection(ConnectionError::Timeout { timeout_secs: 30 }),
            DockBridgeError::Timeout {
                message: "connection timed out after 30 seconds".to_string(),
            },
        ),
        (
            AppError::Connection(ConnectionError::HostKeyRejected {
                host: "example.com".to_string(),
                port: 22,
            }),
            DockBridgeError::HostKeyRejected {
                host: "example.com".to_string(),
                port: 22,
            },
        ),
        (
            AppError::Connection(ConnectionError::Other(
                std::io::Error::other("plain connect failure").into(),
            )),
            DockBridgeError::Other {
                message: "plain connect failure".to_string(),
            },
        ),
        (
            AppError::Connection(ConnectionError::Other(
                std::io::Error::other("session closed").into(),
            )),
            DockBridgeError::ConnectionLost {
                message: "session closed".to_string(),
            },
        ),
    ];

    for (input, expected) in cases {
        assert_eq!(map_app_error(input), expected);
    }
}

#[test]
fn map_app_error_classifies_auth_variants() {
    use dockbridge_core::{AppError, AuthError};

    let cases = [
        (
            AppError::Auth(AuthError::Failed {
                username: "alice".to_string(),
            }),
            DockBridgeError::AuthFailed {
                username: "alice".to_string(),
            },
        ),
        (
            AppError::Auth(AuthError::MethodUnavailable),
            DockBridgeError::Other {
                message: "authentication is not supported by the server".to_string(),
            },
        ),
        (
            AppError::Auth(AuthError::PrivateKeyLoadFailed {
                path: "/key".to_string(),
                message: "bad key".to_string(),
            }),
            DockBridgeError::PrivateKeyLoadFailed {
                path: "/key".to_string(),
                message: "bad key".to_string(),
            },
        ),
    ];

    for (input, expected) in cases {
        assert_eq!(map_app_error(input), expected);
    }
}

#[test]
fn map_app_error_classifies_sftp_variants() {
    use dockbridge_core::error::RemoteStatusCode;
    use dockbridge_core::{AppError, SftpError};

    let other_cases = [
        (
            AppError::Sftp(SftpError::SubsystemFailed {
                message: "x".to_string(),
            }),
            "failed to open SFTP subsystem: x",
        ),
        (
            AppError::Sftp(SftpError::ListFailed {
                path: "/p".to_string(),
                message: "x".to_string(),
            }),
            "failed to list directory '/p': x",
        ),
        (
            AppError::Sftp(SftpError::DirectoryListingLimitExceeded {
                path: "/p".to_string(),
                message: "x".to_string(),
            }),
            "directory listing limit exceeded for '/p': x",
        ),
        (
            AppError::Sftp(SftpError::UploadFailed {
                local: "l".to_string(),
                remote: "r".to_string(),
                message: "x".to_string(),
            }),
            "failed to upload 'l' to 'r': x",
        ),
        (
            AppError::Sftp(SftpError::DownloadFailed {
                remote: "r".to_string(),
                local: "l".to_string(),
                message: "x".to_string(),
            }),
            "failed to download 'r' to 'l': x",
        ),
        (
            AppError::Sftp(SftpError::DeleteFailed {
                path: "/p".to_string(),
                message: "x".to_string(),
            }),
            "failed to delete '/p': x",
        ),
        (
            AppError::Sftp(SftpError::RenameFailed {
                from: "a".to_string(),
                to: "b".to_string(),
                message: "x".to_string(),
            }),
            "failed to rename 'a' to 'b': x",
        ),
        (
            AppError::Sftp(SftpError::MkdirFailed {
                path: "/p".to_string(),
                message: "x".to_string(),
            }),
            "failed to create directory '/p': x",
        ),
        (
            AppError::Sftp(SftpError::CanonicalizeFailed {
                path: "/p".to_string(),
                message: "x".to_string(),
            }),
            "failed to canonicalize remote path '/p': x",
        ),
        (
            AppError::Sftp(SftpError::StatFailed {
                path: "/p".to_string(),
                message: "x".to_string(),
            }),
            "failed to stat '/p': x",
        ),
        (
            AppError::Sftp(SftpError::WalkFailed {
                path: "/p".to_string(),
                message: "x".to_string(),
            }),
            "failed to walk directory '/p': x",
        ),
        (
            AppError::Sftp(SftpError::CleanupFailed {
                path: "/p".to_string(),
                message: "x".to_string(),
            }),
            "failed to clean up partial file at '/p': x",
        ),
        (
            AppError::Sftp(SftpError::DirectoryNotEmpty {
                path: "/p".to_string(),
            }),
            "directory is not empty: '/p' (use recursive delete to remove its contents)",
        ),
        (
            AppError::Sftp(SftpError::Other(
                std::io::Error::other("plain sftp failure").into(),
            )),
            "plain sftp failure",
        ),
    ];
    for (input, message) in other_cases {
        assert_eq!(
            map_app_error(input),
            DockBridgeError::Other {
                message: message.to_string(),
            }
        );
    }

    assert_eq!(
        map_app_error(AppError::Sftp(SftpError::ListFailed {
            path: "/p".to_string(),
            message: "session closed".to_string(),
        })),
        DockBridgeError::ConnectionLost {
            message: "failed to list directory '/p': session closed".to_string(),
        }
    );
    assert_eq!(
        map_app_error(AppError::Sftp(SftpError::InvalidRemotePath {
            path: "../bad".to_string(),
        })),
        DockBridgeError::InvalidRemotePath {
            path: "../bad".to_string(),
        }
    );
    assert_eq!(
        map_app_error(AppError::Sftp(SftpError::DirectoryWalkLimitExceeded {
            limit: "max_files".to_string(),
            value: 100,
            path: "/tree".to_string(),
        })),
        DockBridgeError::WalkLimitExceeded {
            limit: "max_files".to_string(),
            value: 100,
            path: "/tree".to_string(),
        }
    );
    assert_eq!(
        map_app_error(AppError::Sftp(SftpError::Timeout {
            path: "/p".to_string(),
        })),
        DockBridgeError::Timeout {
            message: "timed out waiting for the SFTP server to respond for '/p'".to_string(),
        }
    );
    assert_eq!(
        map_app_error(AppError::Sftp(SftpError::Cancelled)),
        DockBridgeError::Cancelled
    );

    for code in [
        RemoteStatusCode::NoConnection,
        RemoteStatusCode::ConnectionLost,
    ] {
        let input = AppError::Sftp(SftpError::RemoteStatus {
            code,
            path: "/p".to_string(),
        });
        let expected = input.to_string();
        assert!(matches!(
            map_app_error(input),
            DockBridgeError::ConnectionLost { message } if message == expected
        ));
    }
    assert_eq!(
        map_app_error(AppError::Sftp(SftpError::RemoteStatus {
            code: RemoteStatusCode::PermissionDenied,
            path: "/p".to_string(),
        })),
        DockBridgeError::Other {
            message: "SFTP server reported SSH_FX_PERMISSION_DENIED for '/p'".to_string(),
        }
    );
}

#[test]
fn map_app_error_classifies_transfer_variants() {
    use dockbridge_core::{AppError, TransferError};

    let cases = [
        (
            AppError::Transfer(TransferError::TaskNotFound { task_id: 7 }),
            "transfer task 7 not found",
        ),
        (
            AppError::Transfer(TransferError::RetriesExhausted {
                attempts: 3,
                message: "x".to_string(),
            }),
            "transfer failed after 3 attempts: x",
        ),
        (
            AppError::Transfer(TransferError::TaskStillRunning { task_id: 7 }),
            "transfer task 7 is still running and cannot be retried yet",
        ),
        (
            AppError::Transfer(TransferError::EndpointMismatch {
                task_id: 7,
                task_endpoint: "a".to_string(),
                session_endpoint: "b".to_string(),
            }),
            "transfer task 7 belongs to a, not b",
        ),
        (
            AppError::Transfer(TransferError::CleanupFailed {
                message: "x".to_string(),
            }),
            "failed to clean up the partial file after a transfer error: x",
        ),
    ];
    for (input, message) in cases {
        assert_eq!(
            map_app_error(input),
            DockBridgeError::Other {
                message: message.to_string(),
            }
        );
    }
    assert_eq!(
        map_app_error(AppError::Transfer(TransferError::Cancelled)),
        DockBridgeError::Cancelled
    );
    assert_eq!(
        map_app_error(AppError::Transfer(TransferError::Sftp(
            dockbridge_core::SftpError::InvalidRemotePath {
                path: "../bad".to_string(),
            }
        ))),
        DockBridgeError::InvalidRemotePath {
            path: "../bad".to_string(),
        }
    );
}

#[test]
fn map_app_error_classifies_security_variants() {
    use dockbridge_core::{AppError, SecurityError};

    assert_eq!(
        map_app_error(AppError::Security(SecurityError::HostKeyMismatch {
            host: "h".to_string(),
            port: 22,
            expected: "a".to_string(),
            actual: "b".to_string(),
        })),
        DockBridgeError::HostKeyMismatch {
            host: "h".to_string(),
            port: 22,
        }
    );
    assert_eq!(
        map_app_error(AppError::Security(SecurityError::HostKeyRejected {
            host: "h".to_string(),
            port: 22,
        })),
        DockBridgeError::HostKeyRejected {
            host: "h".to_string(),
            port: 22,
        }
    );
    let cases = [
        (
            AppError::Security(SecurityError::KnownHostsReadFailed {
                path: "/k".to_string(),
                message: "x".to_string(),
            }),
            "failed to read known hosts store at /k: x",
        ),
        (
            AppError::Security(SecurityError::KnownHostsWriteFailed {
                path: "/k".to_string(),
                message: "x".to_string(),
            }),
            "failed to write known hosts store at /k: x",
        ),
    ];
    for (input, message) in cases {
        assert_eq!(
            map_app_error(input),
            DockBridgeError::Other {
                message: message.to_string(),
            }
        );
    }
}

#[test]
fn map_app_error_classifies_config_variants() {
    use dockbridge_core::{AppError, ConfigError};

    let cases = [
        (
            AppError::Config(ConfigError::ParseFailed {
                path: "/c".to_string(),
                message: "x".to_string(),
            }),
            "failed to parse config at /c: x",
        ),
        (
            AppError::Config(ConfigError::NotFound {
                path: "/c".to_string(),
            }),
            "config file not found at /c",
        ),
        (
            AppError::Config(ConfigError::InvalidTransferChunkSize {
                value: 1,
                min: 2,
                max: 3,
            }),
            "invalid transfer_chunk_size_bytes 1: must be between 2 and 3 bytes inclusive",
        ),
        (
            AppError::Config(ConfigError::InvalidValue {
                field: "field",
                value: 9,
                reason: "bad",
            }),
            "invalid value for field (9): bad",
        ),
        (
            AppError::Config(ConfigError::InvalidPath {
                path: "/p".to_string(),
                reason: "bad".to_string(),
            }),
            "invalid path /p: bad",
        ),
    ];
    for (input, message) in cases {
        assert_eq!(
            map_app_error(input),
            DockBridgeError::Config {
                message: message.to_string(),
            }
        );
    }
}

#[test]
fn map_app_error_keeps_io_errors_untyped() {
    use std::io::ErrorKind;

    for kind in [
        ErrorKind::TimedOut,
        ErrorKind::UnexpectedEof,
        ErrorKind::ConnectionReset,
        ErrorKind::ConnectionAborted,
        ErrorKind::BrokenPipe,
        ErrorKind::NotConnected,
        ErrorKind::NotFound,
        ErrorKind::PermissionDenied,
    ] {
        let error = std::io::Error::new(kind, "local io failure");
        let message = error.to_string();
        assert_eq!(
            map_app_error(error.into()),
            DockBridgeError::Other { message },
            "{kind:?} must not be treated as an SSH session failure"
        );
    }
}

type RecordedHostKeyChallenge = (String, u16, String, Option<String>);

struct RecordingHostKeyHandler {
    accept: bool,
    challenges: std::sync::Mutex<Vec<RecordedHostKeyChallenge>>,
}

#[async_trait::async_trait]
impl HostKeyHandler for RecordingHostKeyHandler {
    async fn prompt_unknown_host(&self, challenge: HostKeyChallenge) -> bool {
        self.challenges.lock().unwrap().push((
            challenge.host,
            challenge.port,
            challenge.fingerprint_sha256,
            challenge.expected_fingerprint_sha256,
        ));
        self.accept
    }
}

#[tokio::test]
async fn host_key_prompt_adapter_preserves_mismatch_fields() {
    let handler = Arc::new(RecordingHostKeyHandler {
        accept: true,
        challenges: std::sync::Mutex::new(Vec::new()),
    });
    let prompt = UniffiHostKeyPrompt {
        handler: handler.clone(),
    };

    let accepted = dockbridge_core::HostKeyPrompt::prompt_mismatch_host(
        &prompt,
        "example.com",
        2222,
        "SHA256:expected",
        "SHA256:actual",
    )
    .await;

    assert!(accepted);
    let challenges = handler.challenges.lock().unwrap();
    assert_eq!(
        challenges.as_slice(),
        &[(
            "example.com".to_string(),
            2222,
            "SHA256:actual".to_string(),
            Some("SHA256:expected".to_string()),
        )]
    );
}

#[tokio::test]
async fn host_key_prompt_adapter_marks_unknown_host_without_expected_fingerprint() {
    let handler = Arc::new(RecordingHostKeyHandler {
        accept: false,
        challenges: std::sync::Mutex::new(Vec::new()),
    });
    let prompt = UniffiHostKeyPrompt {
        handler: handler.clone(),
    };

    let accepted = dockbridge_core::HostKeyPrompt::prompt_unknown_host(
        &prompt,
        "example.com",
        22,
        "SHA256:unknown",
    )
    .await;

    assert!(!accepted);
    let challenges = handler.challenges.lock().unwrap();
    assert_eq!(
        challenges.as_slice(),
        &[(
            "example.com".to_string(),
            22,
            "SHA256:unknown".to_string(),
            None,
        )]
    );
}

type RecordedAuthChallenge = (String, String, Vec<(String, bool)>);

struct RecordingAuthPromptHandler {
    answers: Vec<Option<String>>,
    challenges: std::sync::Mutex<Vec<RecordedAuthChallenge>>,
}

#[async_trait::async_trait]
impl KeyboardInteractivePromptHandler for RecordingAuthPromptHandler {
    async fn prompt(
        &self,
        name: String,
        instructions: String,
        prompts: Vec<KbdInteractivePromptRecord>,
    ) -> Vec<Option<String>> {
        self.challenges.lock().unwrap().push((
            name,
            instructions,
            prompts
                .into_iter()
                .map(|prompt| (prompt.text, prompt.echo))
                .collect(),
        ));
        self.answers.clone()
    }
}

#[tokio::test]
async fn auth_prompt_adapter_preserves_prompts_and_answers() {
    let handler = Arc::new(RecordingAuthPromptHandler {
        answers: vec![Some("otp".to_string()), None],
        challenges: std::sync::Mutex::new(Vec::new()),
    });
    let prompt = UniffiAuthPrompt {
        handler: handler.clone(),
    };
    let challenge = vec![
        dockbridge_core::KbdInteractivePrompt {
            text: "Password:".to_string(),
            echo: false,
        },
        dockbridge_core::KbdInteractivePrompt {
            text: "OTP:".to_string(),
            echo: true,
        },
    ];

    let answers =
        dockbridge_core::AuthPromptHandler::prompt(&prompt, "pam", "enter factors", &challenge)
            .await;

    assert_eq!(answers, vec![Some("otp".to_string()), None]);
    let challenges = handler.challenges.lock().unwrap();
    assert_eq!(
        challenges.as_slice(),
        &[(
            "pam".to_string(),
            "enter factors".to_string(),
            vec![("Password:".to_string(), false), ("OTP:".to_string(), true),],
        )]
    );
}
