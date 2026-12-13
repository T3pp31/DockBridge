use std::collections::HashMap;
#[cfg(test)]
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(test)]
use std::time::Instant;

use crate::sftp::path::normalize_remote_path;
use russh::keys::{Algorithm, PrivateKey};
use russh::server::{Auth, Msg, Server as _, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId};
use russh::{MethodKind, MethodSet};
use russh_sftp::de;
use russh_sftp::extensions::{PosixRenameExtension, POSIX_RENAME};
use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, Packet, Status, StatusCode, Version,
};
use tokio::fs::{self, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::net::TcpListener;
#[cfg(test)]
use tokio::net::TcpStream;
use tokio::sync::Mutex as AsyncMutex;

use crate::config::AppConfig;
use crate::security::KnownHostsManager;
use crate::ssh::{ConnectionProfile, HostKeyPrompt, SshSession};

pub const TEST_USERNAME: &str = "test";
pub const TEST_PASSWORD: &str = "test";
pub const TEST_UPLOAD_REMOTE_PATH: &str = "/upload";
pub const TEST_DOWNLOAD_REMOTE_PATH: &str = "/download";

#[derive(Default)]
pub struct FailureConfig {
    /// Post-handshake connection phases that can stop replying in timeout tests.
    pub hang_auth: AtomicBool,
    pub hang_keyboard_interactive_response: AtomicBool,
    pub hang_channel_open: AtomicBool,
    pub hang_subsystem_request: AtomicBool,
    pub hang_sftp_init: AtomicBool,
    pub connection_phase_started: tokio::sync::Notify,
    pub fail_remote_write: AtomicBool,
    /// When set, one WRITE terminates the SFTP handler with a connection-lost error.
    pub fail_remote_write_connection_lost: AtomicBool,
    /// Number of consecutive WRITEs to fail with `SSH_FX_FAILURE` (F34).
    pub fail_remote_write_remaining: AtomicU64,
    /// Fail the first WRITE attempted after this many successful WRITEs; zero disables it.
    pub fail_remote_write_after_successes: AtomicU64,
    pub successful_write_count: AtomicU64,
    /// Total WRITE requests handled by the test server (F34).
    pub write_count: AtomicU64,
    /// Total OPEN requests handled by the test server.
    pub open_count: AtomicU64,
    /// Recorded `(offset, len)` of every successful WRITE request (F44).
    pub write_requests: Mutex<Vec<(u64, usize)>>,
    /// Recorded `(offset, len)` of every successful READ request (F44).
    pub read_requests: Mutex<Vec<(u64, usize)>>,
    /// Signals that a WRITE handler has started (before optional hang, F41).
    pub write_started: tokio::sync::Notify,
    pub fail_remote_read: AtomicBool,
    /// When set, one READ terminates the SFTP handler with a connection-lost error.
    pub fail_remote_read_connection_lost: AtomicBool,
    /// Fail the first READ attempted after this many successful READs; zero disables it.
    pub fail_remote_read_after_successes: AtomicU64,
    pub successful_read_count: AtomicU64,
    pub fail_remote_close: AtomicBool,
    pub fail_remote_remove: AtomicBool,
    pub fail_remote_rename: AtomicBool,
    /// One-shot STAT failure / missing size for upload resume validation.
    pub fail_stat: AtomicBool,
    pub omit_stat_size: AtomicBool,
    /// One-shot preopen and opened-handle resume validation failures.
    pub fail_lstat: AtomicBool,
    pub omit_lstat_size: AtomicBool,
    pub fail_fstat: AtomicBool,
    pub omit_fstat_size: AtomicBool,
    /// When set, `realpath` reports a connection-lost style failure so tests
    /// can exercise health-monitor cleanup.
    pub fail_realpath_connection_lost: AtomicBool,
    /// When set, `opendir` reports a connection-lost style failure so tests
    /// can exercise error-driven session cleanup through directory listing.
    pub fail_opendir_connection_lost: AtomicBool,
    pub fail_setstat: AtomicBool,
    pub fail_mkdir: AtomicBool,
    pub opendir_count: AtomicU64,
    /// Repeat each READDIR entry to exercise directory-walk deduplication.
    pub duplicate_readdir_entries: AtomicBool,
    /// Extra entry filenames injected into READDIR responses (F30).
    pub extra_readdir_entries: Mutex<Vec<String>>,
    /// Number of SSH_FXP_MKDIR requests handled, used to assert that
    /// directory mirrors issue at most one mkdir per directory (issue #312).
    pub mkdir_count: AtomicU64,
    /// Ordered paths passed to SSH_FXP_MKDIR requests (F58).
    pub mkdir_paths: Mutex<Vec<String>>,
    /// Number of SSH_FXP_REMOVE requests, used to detect delete-then-rename
    /// regressions when finalizing uploads.
    pub remove_count: AtomicU64,
    /// When set, a single OPENDIR for exactly this path fails (one-shot),
    /// letting tests simulate an unreadable remote subdirectory during a walk
    /// (issue #316).
    pub fail_opendir_path: Mutex<Option<String>>,
    /// Artificial delay applied to every SSH_FXP_READ reply, used by benchmarks
    /// to emulate a high-latency link (milliseconds).
    pub read_delay_ms: AtomicU64,
    /// Signals that a READ handler has started, before its optional pause/delay.
    pub read_started: tokio::sync::Notify,
    /// Pauses one READ so tests can change a local partial during verification.
    pub pause_before_read_reply: AtomicBool,
    pub continue_read: tokio::sync::Notify,
    /// Pauses a single opened file so tests can replace its pathname.
    pub pause_after_open: AtomicBool,
    pub file_opened: tokio::sync::Notify,
    pub continue_open: tokio::sync::Notify,
    /// When `true`, `open` with `SSH_FX_EXCLUDE` reports `SSH_FX_PERMISSION_DENIED`
    /// for an already-existing exclusive path (some servers' EEXIST).
    pub exclude_exists_permission_denied: AtomicBool,
    /// When `true`, the server receives WRITEs but does not acknowledge them
    /// until [`write_unhang`](Self::write_unhang) is notified, simulating a
    /// stalled link (issue #306). Clients must break out via timeout or
    /// cancellation.
    pub hang_write: AtomicBool,
    /// Notifies a single blocked WRITE handler to stop hanging and reply.
    pub write_unhang: tokio::sync::Notify,
    /// When `true`, CLOSE requests are received but not acknowledged until
    /// [`close_unhang`](Self::close_unhang) is notified.
    pub hang_close: AtomicBool,
    /// Notifies a single blocked CLOSE handler to stop hanging and reply.
    pub close_unhang: tokio::sync::Notify,
    /// Whether the server advertises `posix-rename@openssh.com` in its
    /// SSH_FXP_VERSION and serves the extension. Defaults to `true` so tests
    /// exercise the OpenSSH-compatible atomic-overwrite path; set to `false`
    /// to simulate a server that lacks the extension.
    pub advertise_posix_rename: AtomicBool,
    /// When `true`, password authentication is rejected with
    /// keyboard-interactive listed as a remaining method, and the secret must
    /// be supplied via a keyboard-interactive round (issue #317).
    pub require_keyboard_interactive: AtomicBool,
    /// When `true`, every authentication method is rejected with no remaining
    /// methods offered at all (issue #317 `MethodUnavailable` case).
    pub reject_all_auth: AtomicBool,
    /// The secret expected by the keyboard-interactive challenge when
    /// [`Self::require_keyboard_interactive`] is set.
    pub keyboard_interactive_secret: Mutex<String>,
    /// Signature algorithm names accepted by `auth_publickey`, in order.
    pub publickey_algorithms: Mutex<Vec<String>>,
}

/// Secret required by the test server's keyboard-interactive challenge.
pub const KEYBOARD_INTERACTIVE_SECRET: &str = "kbd-interactive-secret";

#[derive(serde::Deserialize)]
struct TestServerSettings {
    accept_retry_delay_ms: u64,
}

struct AcceptAllPrompt;
#[async_trait::async_trait]
impl HostKeyPrompt for AcceptAllPrompt {
    async fn prompt_unknown_host(&self, _: &str, _: u16, _: &str) -> bool {
        true
    }
}

#[cfg(test)]
async fn delay_copy<R, W>(mut reader: R, mut writer: W, delay: Duration)
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut pending: VecDeque<(Instant, Vec<u8>)> = VecDeque::new();
    let mut buf = vec![0_u8; 64 * 1024];
    let mut eof = false;
    loop {
        while let Some((when, _)) = pending.front() {
            if Instant::now() < *when {
                break;
            }
            let data = pending.pop_front().unwrap().1;
            if writer.write_all(&data).await.is_err() {
                return;
            }
        }
        if eof && pending.is_empty() {
            let _ = writer.shutdown().await;
            return;
        }
        if eof {
            let wait = pending
                .front()
                .map(|(when, _)| when.saturating_duration_since(Instant::now()))
                .unwrap_or(Duration::ZERO);
            tokio::time::sleep(wait).await;
            continue;
        }
        if let Some((when, _)) = pending.front() {
            let wait = when.saturating_duration_since(Instant::now());
            tokio::select! {
                n = reader.read(&mut buf) => {
                    match n {
                        Ok(0) | Err(_) => eof = true,
                        Ok(n) => pending.push_back((Instant::now() + delay, buf[..n].to_vec())),
                    }
                }
                _ = tokio::time::sleep(wait) => {}
            }
        } else {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => eof = true,
                Ok(n) => pending.push_back((Instant::now() + delay, buf[..n].to_vec())),
            }
        }
    }
}

/// Starts a loopback TCP proxy that delays every byte stream by `one_way` in
/// each direction, letting transfer benchmarks measure RTT-sensitive behavior.
#[cfg(test)]
pub(crate) async fn spawn_tcp_delay_proxy(upstream: SocketAddr, one_way: Duration) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((client, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let Ok(server) = TcpStream::connect(upstream).await else {
                    return;
                };
                let _ = client.set_nodelay(true);
                let _ = server.set_nodelay(true);
                let (client_reader, client_writer) = client.into_split();
                let (server_reader, server_writer) = server.into_split();
                let to_server = tokio::spawn(delay_copy(client_reader, server_writer, one_way));
                let to_client = tokio::spawn(delay_copy(server_reader, client_writer, one_way));
                let _ = tokio::join!(to_server, to_client);
            });
        }
    });
    addr
}

pub struct TestSftpServer {
    pub addr: SocketAddr,
    pub root: PathBuf,
    #[allow(dead_code)]
    pub failures: Arc<FailureConfig>,
    _root_dir: tempfile::TempDir,
    _known_hosts_dir: tempfile::TempDir,
    _server_task: tokio::task::JoinHandle<()>,
}

struct ServerFactory {
    root: PathBuf,
    failures: Arc<FailureConfig>,
}

struct ServerImpl {
    // Channel IDs are scoped to a single SSH connection.
    channels: HashMap<ChannelId, Channel<Msg>>,
    root: PathBuf,
    failures: Arc<FailureConfig>,
}

impl russh::server::Server for ServerFactory {
    type Handler = ServerImpl;

    fn new_client(&mut self, _: Option<SocketAddr>) -> Self::Handler {
        ServerImpl {
            channels: HashMap::new(),
            root: self.root.clone(),
            failures: Arc::clone(&self.failures),
        }
    }
}

impl russh::server::Handler for ServerImpl {
    type Error = anyhow::Error;

    async fn auth_password(&mut self, _user: &str, _password: &str) -> Result<Auth, Self::Error> {
        if self.failures.hang_auth.load(Ordering::SeqCst) {
            self.failures.connection_phase_started.notify_one();
            std::future::pending::<()>().await;
        }
        if self.failures.reject_all_auth.load(Ordering::SeqCst) {
            // An explicit empty set: no method is offered afterwards, which
            // the client must map to AuthError::MethodUnavailable.
            return Ok(Auth::Reject {
                proceed_with_methods: Some(MethodSet::empty()),
                partial_success: false,
            });
        }
        if self
            .failures
            .require_keyboard_interactive
            .load(Ordering::SeqCst)
        {
            // Mirror `PasswordAuthentication no`: steer the client to
            // keyboard-interactive instead of hard-failing.
            let mut methods = MethodSet::empty();
            methods.push(MethodKind::KeyboardInteractive);
            return Ok(Auth::Reject {
                proceed_with_methods: Some(methods),
                partial_success: false,
            });
        }
        Ok(Auth::Accept)
    }

    async fn auth_publickey(
        &mut self,
        _user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        self.failures
            .publickey_algorithms
            .lock()
            .unwrap()
            .push(key.algorithm.to_string());
        if self.failures.reject_all_auth.load(Ordering::SeqCst) {
            return Ok(Auth::Reject {
                proceed_with_methods: Some(MethodSet::empty()),
                partial_success: false,
            });
        }
        Ok(Auth::Accept)
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        _user: &str,
        _submethods: &str,
        response: Option<russh::server::Response<'a>>,
    ) -> Result<Auth, Self::Error> {
        let Some(response) = response else {
            return Ok(Auth::Partial {
                name: "DockBridge test".into(),
                instructions: "Enter the test secret".into(),
                prompts: std::borrow::Cow::Owned(vec![(
                    std::borrow::Cow::Borrowed("Password: "),
                    false,
                )]),
            });
        };
        let answers: Vec<Vec<u8>> = response.map(|item| item.to_vec()).collect();
        if self
            .failures
            .hang_keyboard_interactive_response
            .load(Ordering::SeqCst)
        {
            self.failures.connection_phase_started.notify_one();
            std::future::pending::<()>().await;
        }
        let expected = self
            .failures
            .keyboard_interactive_secret
            .lock()
            .unwrap()
            .clone();
        if answers.len() == 1 && answers[0] == expected.as_bytes() {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::Reject {
                proceed_with_methods: None,
                partial_success: false,
            })
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if self.failures.hang_channel_open.load(Ordering::SeqCst) {
            self.failures.connection_phase_started.notify_one();
            std::future::pending::<()>().await;
        }
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if self.failures.hang_subsystem_request.load(Ordering::SeqCst) {
            self.failures.connection_phase_started.notify_one();
            std::future::pending::<()>().await;
        }
        if name != "sftp" {
            session.channel_failure(channel_id)?;
            return Ok(());
        }

        let Some(channel) = self.channels.remove(&channel_id) else {
            session.channel_failure(channel_id)?;
            return Ok(());
        };
        let sftp = SftpHandler {
            root: self.root.clone(),
            failures: Arc::clone(&self.failures),
            handles: HashMap::new(),
            dir_handles: HashMap::new(),
            next_handle: 1,
        };
        session.channel_success(channel_id)?;
        russh_sftp::server::run(channel.into_stream(), sftp).await;
        Ok(())
    }
}

struct OpenHandle {
    file: tokio::fs::File,
}

struct DirHandle {
    entries: Vec<File>,
    read_offset: usize,
}

struct SftpHandler {
    root: PathBuf,
    failures: Arc<FailureConfig>,
    handles: HashMap<String, OpenHandle>,
    dir_handles: HashMap<String, DirHandle>,
    next_handle: u64,
}

impl SftpHandler {
    /// Resolves a remote path inside the sandbox, rejecting paths that escape
    /// via lexical components (issue #657).
    fn resolve(&self, path: &str) -> PathBuf {
        let mut components: Vec<String> = vec![];
        for raw in path.split('/') {
            match raw {
                "" | "." => continue,
                ".." => {
                    components.pop();
                }
                other => components.push(other.to_string()),
            }
        }
        components
            .iter()
            .fold(self.root.clone(), |acc, component| acc.join(component))
    }

    /// Returns whether the resolved path is still inside the sandbox root.
    fn is_within_root(&self, path: &Path) -> bool {
        path.starts_with(&self.root)
    }

    fn attrs_for(path: &Path) -> FileAttributes {
        let mut attrs = FileAttributes::empty();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;

            let metadata = match std::fs::symlink_metadata(path) {
                Ok(metadata) => metadata,
                Err(_) => return attrs,
            };
            attrs.uid = Some(metadata.uid());
            attrs.gid = Some(metadata.gid());
            attrs.permissions = Some(metadata.mode());
            attrs.mtime = metadata.mtime().try_into().ok();
            if metadata.is_file() {
                attrs.size = Some(metadata.len());
            }
            attrs
        }
        #[cfg(not(unix))]
        {
            if path.is_dir() {
                attrs.set_dir(true);
            } else if path.is_file() {
                attrs.set_regular(true);
                attrs.size = std::fs::metadata(path).ok().map(|meta| meta.len());
            }
            attrs
        }
    }

    fn metadata_error_status(err: std::io::Error) -> StatusCode {
        match err.kind() {
            std::io::ErrorKind::NotFound => StatusCode::NoSuchFile,
            std::io::ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
            _ => StatusCode::Failure,
        }
    }

    /// Like `attrs_for`, but follows symlinks (matching SFTP `STAT`, which
    /// resolves the target for the attributes).
    fn attrs_for_follow(path: &Path) -> FileAttributes {
        let mut attrs = FileAttributes::empty();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = match std::fs::metadata(path) {
                Ok(meta) => meta,
                Err(_) => return Self::attrs_for(path),
            };
            attrs.uid = Some(metadata.uid());
            attrs.gid = Some(metadata.gid());
            attrs.permissions = Some(metadata.mode());
            if metadata.is_file() {
                attrs.size = Some(metadata.len());
            }
            attrs.mtime = metadata.mtime().try_into().ok();
            attrs
        }
        #[cfg(not(unix))]
        {
            Self::attrs_for(path)
        }
    }

    async fn read_directory_entries(&self, path: &str) -> Result<Vec<File>, StatusCode> {
        let local = self.resolve(path);
        if !local.exists() {
            return Err(StatusCode::NoSuchFile);
        }
        if !local.is_dir() {
            return Err(StatusCode::Failure);
        }

        let mut entries = Vec::new();
        let mut read_dir = fs::read_dir(&local)
            .await
            .map_err(|_| StatusCode::Failure)?;
        while let Some(entry) = read_dir
            .next_entry()
            .await
            .map_err(|_| StatusCode::Failure)?
        {
            let file_name = entry.file_name().to_string_lossy().into_owned();
            if file_name == "." || file_name == ".." {
                continue;
            }
            let child_remote = if path == "/" {
                format!("/{file_name}")
            } else {
                format!("{path}/{file_name}")
            };
            let local = self.resolve(&child_remote);
            entries.push(File::new(file_name, Self::attrs_for(&local)));
        }
        entries.sort_by(|left, right| left.filename.cmp(&right.filename));
        Ok(entries)
    }

    fn mkdir_error_status(err: std::io::Error) -> StatusCode {
        match err.kind() {
            std::io::ErrorKind::NotFound => StatusCode::NoSuchFile,
            std::io::ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
            _ => StatusCode::Failure,
        }
    }

    fn ok_status(id: u32) -> Status {
        Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "Ok".to_string(),
            language_tag: "en-US".to_string(),
        }
    }

    fn io_error_status(err: std::io::Error) -> StatusCode {
        match err.kind() {
            std::io::ErrorKind::NotFound => StatusCode::NoSuchFile,
            std::io::ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
            _ => StatusCode::Failure,
        }
    }

    fn err_status(id: u32, code: StatusCode, message: impl Into<String>) -> Status {
        Status {
            id,
            status_code: code,
            error_message: message.into(),
            language_tag: "en-US".to_string(),
        }
    }
}

impl russh_sftp::server::Handler for SftpHandler {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        _version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        if self.failures.hang_sftp_init.load(Ordering::SeqCst) {
            self.failures.connection_phase_started.notify_one();
            std::future::pending::<()>().await;
        }
        let mut version = Version::new();
        if self.failures.advertise_posix_rename.load(Ordering::SeqCst) {
            version
                .extensions
                .insert(POSIX_RENAME.to_string(), "1".to_string());
        }
        Ok(version)
    }

    async fn realpath(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
        if self
            .failures
            .fail_realpath_connection_lost
            .load(Ordering::SeqCst)
        {
            return Err(StatusCode::ConnectionLost);
        }
        // Match real servers: the resolved path must exist and the returned
        // remote path must be a normalized absolute form (issue #795).
        let local = self.resolve(&path);
        if !local.exists() {
            return Err(StatusCode::NoSuchFile);
        }
        Ok(Name {
            id,
            files: vec![File::dummy(
                normalize_remote_path(&path).unwrap_or_else(|_| format!("/{path}")),
            )],
        })
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        if self.failures.fail_stat.swap(false, Ordering::SeqCst) {
            return Err(StatusCode::Failure);
        }
        let local = self.resolve(&path);
        std::fs::metadata(&local).map_err(Self::metadata_error_status)?;
        let mut attrs = Self::attrs_for_follow(&local);
        if self.failures.omit_stat_size.swap(false, Ordering::SeqCst) {
            attrs.size = None;
        }
        Ok(Attrs { id, attrs })
    }

    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        if self.failures.fail_lstat.swap(false, Ordering::SeqCst) {
            return Err(StatusCode::Failure);
        }
        let local = self.resolve(&path);
        std::fs::symlink_metadata(&local).map_err(Self::metadata_error_status)?;
        let mut attrs = Self::attrs_for(&local);
        if self.failures.omit_lstat_size.swap(false, Ordering::SeqCst) {
            attrs.size = None;
        }
        Ok(Attrs { id, attrs })
    }

    async fn fstat(&mut self, id: u32, handle: String) -> Result<Attrs, Self::Error> {
        if self.failures.fail_fstat.swap(false, Ordering::SeqCst) {
            return Err(StatusCode::Failure);
        }
        let open = self.handles.get(&handle).ok_or(StatusCode::Failure)?;
        let metadata = open
            .file
            .metadata()
            .await
            .map_err(|_| StatusCode::Failure)?;
        let mut attrs = FileAttributes::empty();
        if metadata.is_file() {
            attrs.set_regular(true);
            attrs.size = Some(metadata.len());
        } else if metadata.is_dir() {
            attrs.set_dir(true);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            attrs.uid = Some(metadata.uid());
            attrs.gid = Some(metadata.gid());
            attrs.permissions = Some(metadata.mode());
            attrs.mtime = metadata.mtime().try_into().ok();
        }
        if self.failures.omit_fstat_size.swap(false, Ordering::SeqCst) {
            attrs.size = None;
        }
        Ok(Attrs { id, attrs })
    }

    async fn open(
        &mut self,
        id: u32,
        filename: String,
        pflags: OpenFlags,
        attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        self.failures.open_count.fetch_add(1, Ordering::SeqCst);
        let local = self.resolve(&filename);
        if !self.is_within_root(&local) {
            return Err(StatusCode::PermissionDenied);
        }
        // Missing parents must fail instead of being created by OPEN.
        if let Some(parent) = local.parent() {
            if !parent.is_dir() {
                return Err(StatusCode::NoSuchFile);
            }
        }
        let mut options = OpenOptions::new();
        if pflags.contains(OpenFlags::READ) {
            options.read(true);
        }
        if pflags.contains(OpenFlags::WRITE) {
            options.write(true);
        }
        if pflags.contains(OpenFlags::CREATE) {
            options.create(true);
        }
        if pflags.contains(OpenFlags::EXCLUDE) {
            options.create_new(true);
        }
        if pflags.contains(OpenFlags::TRUNCATE) {
            options.truncate(true);
        }
        if pflags.contains(OpenFlags::APPEND) {
            options.append(true);
        }
        #[cfg(unix)]
        if pflags.contains(OpenFlags::CREATE) {
            if let Some(mode) = attrs.permissions {
                options.mode(mode & 0o7777);
            }
        }

        let file = options.open(&local).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::AlreadyExists {
                if self
                    .failures
                    .exclude_exists_permission_denied
                    .load(Ordering::Relaxed)
                {
                    // Some servers report EEXIST as permission denied.
                    StatusCode::PermissionDenied
                } else {
                    StatusCode::Failure
                }
            } else if err.kind() == std::io::ErrorKind::NotFound {
                StatusCode::NoSuchFile
            } else if err.kind() == std::io::ErrorKind::PermissionDenied {
                StatusCode::PermissionDenied
            } else {
                StatusCode::Failure
            }
        })?;

        if self.failures.pause_after_open.swap(false, Ordering::SeqCst) {
            self.failures.file_opened.notify_one();
            self.failures.continue_open.notified().await;
        }

        let handle_id = self.next_handle;
        self.next_handle += 1;
        let handle = format!("handle-{handle_id}");
        self.handles.insert(handle.clone(), OpenHandle { file });
        Ok(Handle { id, handle })
    }

    async fn read(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        if self
            .failures
            .fail_remote_read_connection_lost
            .swap(false, Ordering::SeqCst)
        {
            return Err(StatusCode::ConnectionLost);
        }
        if self.failures.fail_remote_read.swap(false, Ordering::SeqCst) {
            return Err(StatusCode::Failure);
        }
        let fail_after = self
            .failures
            .fail_remote_read_after_successes
            .load(Ordering::SeqCst);
        if fail_after != 0
            && self.failures.successful_read_count.load(Ordering::SeqCst) >= fail_after
            && self
                .failures
                .fail_remote_read_after_successes
                .compare_exchange(fail_after, 0, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            return Err(StatusCode::Failure);
        }

        #[cfg(test)]
        self.failures.read_started.notify_one();
        if self
            .failures
            .pause_before_read_reply
            .swap(false, Ordering::SeqCst)
        {
            self.failures.continue_read.notified().await;
        }
        let delay = self.failures.read_delay_ms.load(Ordering::Relaxed);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }

        let open = self.handles.get_mut(&handle).ok_or(StatusCode::Failure)?;
        open.file
            .seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|_| StatusCode::Failure)?;
        let mut buffer = vec![0_u8; len as usize];
        let bytes_read = open
            .file
            .read(&mut buffer)
            .await
            .map_err(|_| StatusCode::Failure)?;
        buffer.truncate(bytes_read);
        self.failures
            .successful_read_count
            .fetch_add(1, Ordering::SeqCst);
        self.failures
            .read_requests
            .lock()
            .unwrap()
            .push((offset, bytes_read));
        Ok(Data { id, data: buffer })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        self.failures.write_count.fetch_add(1, Ordering::SeqCst);
        self.failures.write_started.notify_one();
        if self
            .failures
            .fail_remote_write_connection_lost
            .swap(false, Ordering::SeqCst)
        {
            return Err(StatusCode::ConnectionLost);
        }
        let remaining_fail = self
            .failures
            .fail_remote_write_remaining
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if remaining_fail
            || self
                .failures
                .fail_remote_write
                .swap(false, Ordering::SeqCst)
        {
            return Ok(Self::err_status(id, StatusCode::Failure, "write failed"));
        }
        let fail_after = self
            .failures
            .fail_remote_write_after_successes
            .load(Ordering::SeqCst);
        if fail_after != 0
            && self.failures.successful_write_count.load(Ordering::SeqCst) >= fail_after
            && self
                .failures
                .fail_remote_write_after_successes
                .compare_exchange(fail_after, 0, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            return Ok(Self::err_status(id, StatusCode::Failure, "write failed"));
        }

        // Simulate a server that stalls on a WRITE ack (issue #306): block
        // this handler until `write_unhang` is notified. The client must time
        // out or cancel out of the write rather than hang forever.
        if self.failures.hang_write.load(Ordering::Relaxed) {
            // Register the waiter before yielding; notify_waiters would
            // otherwise lose the wakeup if it fires before the first poll
            // (issue #659).
            let unhang = self.failures.write_unhang.notified();
            tokio::pin!(unhang);
            unhang.as_mut().enable();
            unhang.await;
        }

        let open = self.handles.get_mut(&handle).ok_or(StatusCode::Failure)?;
        open.file
            .seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|_| StatusCode::Failure)?;
        open.file
            .write_all(&data)
            .await
            .map_err(|_| StatusCode::Failure)?;
        self.failures
            .successful_write_count
            .fetch_add(1, Ordering::SeqCst);
        self.failures
            .write_requests
            .lock()
            .unwrap()
            .push((offset, data.len()));
        Ok(Self::ok_status(id))
    }

    async fn close(&mut self, id: u32, handle: String) -> Result<Status, Self::Error> {
        if self.failures.hang_close.load(Ordering::Relaxed) {
            let unhang = self.failures.close_unhang.notified();
            tokio::pin!(unhang);
            unhang.as_mut().enable();
            unhang.await;
        }
        if self
            .failures
            .fail_remote_close
            .swap(false, Ordering::SeqCst)
        {
            self.handles.remove(&handle);
            self.dir_handles.remove(&handle);
            return Ok(Self::err_status(id, StatusCode::Failure, "close failed"));
        }
        self.handles.remove(&handle);
        self.dir_handles.remove(&handle);
        Ok(Self::ok_status(id))
    }

    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, Self::Error> {
        self.failures.opendir_count.fetch_add(1, Ordering::Relaxed);
        if self
            .failures
            .fail_opendir_connection_lost
            .load(Ordering::SeqCst)
        {
            return Err(StatusCode::ConnectionLost);
        }
        let should_fail = {
            let mut target = self.failures.fail_opendir_path.lock().unwrap();
            match target.as_ref() {
                Some(candidate) if *candidate == path => {
                    *target = None;
                    true
                }
                _ => false,
            }
        };
        if should_fail {
            return Err(StatusCode::Failure);
        }
        let entries = self.read_directory_entries(&path).await?;
        let handle_id = self.next_handle;
        self.next_handle += 1;
        let handle = format!("dir-{handle_id}");
        self.dir_handles.insert(
            handle.clone(),
            DirHandle {
                entries,
                read_offset: 0,
            },
        );
        Ok(Handle { id, handle })
    }

    async fn readdir(&mut self, id: u32, handle: String) -> Result<Name, Self::Error> {
        let dir = self
            .dir_handles
            .get_mut(&handle)
            .ok_or(StatusCode::Failure)?;
        if dir.read_offset >= dir.entries.len() {
            return Err(StatusCode::Eof);
        }
        let mut files = dir.entries[dir.read_offset..].to_vec();
        if self
            .failures
            .duplicate_readdir_entries
            .load(Ordering::Relaxed)
        {
            files.extend_from_within(..);
        }
        let extra = self.failures.extra_readdir_entries.lock().unwrap().clone();
        for name in extra {
            files.push(File::new(name, FileAttributes::default()));
        }
        dir.read_offset = dir.entries.len();
        Ok(Name { id, files })
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: String,
        _attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        if self.failures.fail_mkdir.swap(false, Ordering::SeqCst) {
            return Ok(Self::err_status(id, StatusCode::Failure, "Failure"));
        }
        self.failures.mkdir_count.fetch_add(1, Ordering::Relaxed);
        self.failures.mkdir_paths.lock().unwrap().push(path.clone());

        let local = self.resolve(&path);
        if local.exists() {
            return Ok(Self::err_status(id, StatusCode::Failure, "already exists"));
        }

        fs::create_dir(&local)
            .await
            .map_err(Self::mkdir_error_status)?;
        Ok(Self::ok_status(id))
    }

    async fn remove(&mut self, id: u32, path: String) -> Result<Status, Self::Error> {
        self.failures.remove_count.fetch_add(1, Ordering::Relaxed);
        if self
            .failures
            .fail_remote_remove
            .swap(false, Ordering::SeqCst)
        {
            return Ok(Self::err_status(
                id,
                StatusCode::PermissionDenied,
                "simulated remove failure",
            ));
        }
        let local = self.resolve(&path);
        if let Err(err) = fs::remove_file(&local).await {
            // Match real servers: only a missing target is NoSuchFile; other
            // failures (EISDIR/EPERM/I/O) map to their own statuses (issue #794).
            let code = match err.kind() {
                std::io::ErrorKind::NotFound => StatusCode::NoSuchFile,
                std::io::ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
                _ => StatusCode::Failure,
            };
            return Ok(Self::err_status(id, code, "remove failed"));
        }
        Ok(Self::ok_status(id))
    }

    async fn rmdir(&mut self, id: u32, path: String) -> Result<Status, Self::Error> {
        let local = self.resolve(&path);
        if let Err(err) = fs::remove_dir(&local).await {
            let status = match err.kind() {
                std::io::ErrorKind::NotFound => StatusCode::NoSuchFile,
                std::io::ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
                _ => StatusCode::Failure,
            };
            return Ok(Self::err_status(id, status, "rmdir failed"));
        }
        Ok(Self::ok_status(id))
    }

    async fn symlink(
        &mut self,
        id: u32,
        linkpath: String,
        targetpath: String,
    ) -> Result<Status, Self::Error> {
        #[cfg(unix)]
        {
            let link = self.resolve(&linkpath);
            if let Some(parent) = link.parent() {
                if !parent.is_dir() {
                    return Ok(Self::err_status(
                        id,
                        StatusCode::NoSuchFile,
                        "symlink parent does not exist",
                    ));
                }
            }
            // Absolute remote targets need translating into the test server's
            // local root. Relative targets must be stored verbatim because
            // READLINK returns the original value and resolution is relative
            // to the link's parent directory.
            let target_local = if targetpath.starts_with('/') {
                self.resolve(&targetpath)
            } else {
                PathBuf::from(&targetpath)
            };
            if std::os::unix::fs::symlink(&target_local, &link).is_err() {
                return Ok(Self::err_status(id, StatusCode::Failure, "symlink failed"));
            }
            Ok(Self::ok_status(id))
        }
        #[cfg(not(unix))]
        {
            let _ = (linkpath, targetpath);
            Err(self.unimplemented())
        }
    }

    async fn rename(
        &mut self,
        id: u32,
        oldpath: String,
        newpath: String,
    ) -> Result<Status, Self::Error> {
        if self
            .failures
            .fail_remote_rename
            .swap(false, Ordering::SeqCst)
        {
            return Ok(Self::err_status(id, StatusCode::Failure, "rename failed"));
        }
        let from = self.resolve(&oldpath);
        let to = self.resolve(&newpath);
        // Mirror OpenSSH's sftp-server: regular-file renames go through
        // link()+unlink() and refuse to replace an existing destination, so
        // a plain SSH_FXP_RENAME onto an existing file fails (issue #565).
        if let Ok(metadata) = fs::symlink_metadata(&to).await {
            if !metadata.is_dir() {
                return Ok(Self::err_status(
                    id,
                    StatusCode::Failure,
                    "rename: destination exists",
                ));
            }
        }
        if let Some(parent) = to.parent() {
            if !parent.is_dir() {
                return Ok(Self::err_status(
                    id,
                    StatusCode::NoSuchFile,
                    "rename parent does not exist",
                ));
            }
        }
        fs::rename(&from, &to)
            .await
            .map_err(|_| StatusCode::Failure)?;
        Ok(Self::ok_status(id))
    }

    async fn extended(
        &mut self,
        id: u32,
        request: String,
        data: Vec<u8>,
    ) -> Result<Packet, Self::Error> {
        match request.as_str() {
            POSIX_RENAME => {
                if !self.failures.advertise_posix_rename.load(Ordering::SeqCst) {
                    return Err(StatusCode::OpUnsupported);
                }
                if self
                    .failures
                    .fail_remote_rename
                    .swap(false, Ordering::SeqCst)
                {
                    return Ok(Packet::Status(Self::err_status(
                        id,
                        StatusCode::Failure,
                        "rename failed",
                    )));
                }
                let parsed = de::from_bytes::<PosixRenameExtension>(&mut data.into())
                    .map_err(|_| StatusCode::BadMessage)?;
                let from = self.resolve(&parsed.oldpath);
                let to = self.resolve(&parsed.newpath);
                if let Some(parent) = to.parent() {
                    if !parent.is_dir() {
                        return Ok(Packet::Status(Self::err_status(
                            id,
                            StatusCode::NoSuchFile,
                            "rename parent does not exist",
                        )));
                    }
                }
                // posix-rename replaces an existing destination atomically.
                fs::rename(&from, &to)
                    .await
                    .map_err(Self::io_error_status)?;
                Ok(Packet::Status(Self::ok_status(id)))
            }
            _ => Err(StatusCode::OpUnsupported),
        }
    }

    async fn setstat(
        &mut self,
        id: u32,
        path: String,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let local = self.resolve(&path);
        if self.failures.fail_setstat.swap(false, Ordering::SeqCst) {
            return Err(StatusCode::Failure);
        }

        if let Some(size) = attrs.size {
            // Match real servers: SETSTAT with size truncates/extends the file
            // (issue #793).
            let file = fs::OpenOptions::new()
                .write(true)
                .open(&local)
                .await
                .map_err(Self::io_error_status)?;
            file.set_len(size).await.map_err(Self::io_error_status)?;
        }

        if attrs.atime.is_some() || attrs.mtime.is_some() {
            #[cfg(unix)]
            {
                set_file_times_by_path(&local, attrs.atime, attrs.mtime)
                    .map_err(Self::io_error_status)?;
            }
            #[cfg(not(unix))]
            {
                let mut times = std::fs::FileTimes::new();
                if let Some(atime) = attrs.atime {
                    times = times.set_accessed(
                        std::time::UNIX_EPOCH + std::time::Duration::from_secs(atime as u64),
                    );
                }
                if let Some(mtime) = attrs.mtime {
                    times = times.set_modified(
                        std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime as u64),
                    );
                }
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&local)
                    .and_then(|file| file.set_times(times))
                    .map_err(Self::io_error_status)?;
            }
        }

        if let Some(mode) = attrs.permissions {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&local, std::fs::Permissions::from_mode(mode))
                    .await
                    .map_err(Self::io_error_status)?;
            }
            #[cfg(not(unix))]
            {
                let _ = &local;
            }
        }
        Ok(Self::ok_status(id))
    }

    async fn readlink(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
        #[cfg(unix)]
        {
            let local = self.resolve(&path);
            let target = std::fs::read_link(&local).map_err(|err| match err.kind() {
                std::io::ErrorKind::NotFound => StatusCode::NoSuchFile,
                std::io::ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
                _ => StatusCode::Failure,
            })?;
            // Return the link target as the remote-relative path.
            let remote_target = target
                .strip_prefix(&self.root)
                .map(|t| format!("/{}", t.display()))
                .unwrap_or_else(|_| target.display().to_string());
            Ok(Name {
                id,
                files: vec![File::dummy(remote_target)],
            })
        }
        #[cfg(not(unix))]
        {
            let _ = (id, path);
            Err(self.unimplemented())
        }
    }
}

fn random_test_host_key(algorithm: Algorithm) -> PrivateKey {
    if matches!(&algorithm, Algorithm::Rsa { .. }) {
        // `PrivateKey::random` always generates a 4096-bit RSA key. Use the
        // minimum modern size instead so host-key algorithm coverage does not
        // make the integration suite disproportionately slow.
        let keypair = russh::keys::ssh_key::private::RsaKeypair::random(&mut rand::rng(), 2048)
            .expect("RSA test host key generation must succeed");
        return PrivateKey::from(keypair);
    }
    PrivateKey::random(&mut rand::rng(), algorithm).expect("test host key generation must succeed")
}

impl TestSftpServer {
    pub async fn start() -> Self {
        Self::start_with_host_key_algorithm(Algorithm::Ed25519).await
    }

    pub async fn start_with_host_key_algorithm(host_key_algorithm: Algorithm) -> Self {
        let root_dir = tempfile::tempdir().unwrap();
        let root = root_dir.path().to_path_buf();
        fs::create_dir_all(&root).await.unwrap();
        // Tests commonly upload into /upload; create the standard sandbox
        // directories up front (issue #658).
        fs::create_dir_all(root.join(TEST_UPLOAD_REMOTE_PATH.trim_start_matches('/')))
            .await
            .unwrap();
        fs::create_dir_all(root.join(TEST_DOWNLOAD_REMOTE_PATH.trim_start_matches('/')))
            .await
            .unwrap();

        let failures = Arc::new(FailureConfig::default());
        // Advertise posix-rename@openssh.com by default (OpenSSH-compatible);
        // tests opt out via `advertise_posix_rename.store(false, ..)`.
        failures
            .advertise_posix_rename
            .store(true, Ordering::SeqCst);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server_root = root.clone();
        let server_failures = Arc::clone(&failures);
        let settings: TestServerSettings =
            toml::from_str(include_str!("../../../../config/test-server.toml"))
                .expect("valid test server settings");
        assert!(settings.accept_retry_delay_ms > 0);
        let accept_retry_delay = Duration::from_millis(settings.accept_retry_delay_ms);
        let server_task = tokio::spawn(async move {
            let config = Arc::new(russh::server::Config {
                auth_rejection_time: Duration::from_secs(1),
                auth_rejection_time_initial: Some(Duration::from_secs(0)),
                keys: vec![random_test_host_key(host_key_algorithm)],
                ..Default::default()
            });

            loop {
                let (socket, _) = match listener.accept().await {
                    Ok(connection) => connection,
                    Err(err) => {
                        if !is_transient_accept_error(&err) {
                            tracing::error!(error = %err, "test SFTP server accept failed");
                            panic!("test SFTP server accept failed: {err}");
                        }
                        tracing::warn!(error = %err, "test SFTP server accept retrying");
                        tokio::time::sleep(accept_retry_delay).await;
                        continue;
                    }
                };
                let mut factory = ServerFactory {
                    root: server_root.clone(),
                    failures: Arc::clone(&server_failures),
                };
                let handler = factory.new_client(None);
                let config = Arc::clone(&config);
                tokio::spawn(async move {
                    let _ = russh::server::run_stream(config, socket, handler).await;
                });
            }
        });

        let known_hosts_dir = tempfile::tempdir().unwrap();
        Self {
            addr,
            root,
            failures,
            _root_dir: root_dir,
            _known_hosts_dir: known_hosts_dir,
            _server_task: server_task,
        }
    }

    pub async fn connect_session(&self) -> SshSession {
        self.connect_session_to(self.addr.port()).await
    }

    pub async fn connect_session_to(&self, port: u16) -> SshSession {
        self.connect_session_to_with_upload_pipeline_depth(
            port,
            AppConfig::default().transfer_upload_pipeline_depth,
        )
        .await
    }

    pub async fn connect_session_to_with_upload_pipeline_depth(
        &self,
        port: u16,
        upload_pipeline_depth: usize,
    ) -> SshSession {
        let config = AppConfig {
            known_hosts_path: self._known_hosts_dir.path().join("known_hosts.json"),
            merge_openssh_known_hosts_on_connect: false,
            transfer_upload_pipeline_depth: upload_pipeline_depth,
            ..AppConfig::default()
        };
        let known_hosts = Arc::new(AsyncMutex::new(
            KnownHostsManager::load(&config.known_hosts_path).unwrap(),
        ));
        let profile =
            ConnectionProfile::with_password("127.0.0.1", port, TEST_USERNAME, TEST_PASSWORD);

        SshSession::connect(
            profile,
            &config,
            known_hosts,
            Arc::new(AcceptAllPrompt),
            None,
        )
        .await
        .expect("test SFTP connection should succeed")
    }

    pub async fn connect_session_with_profile(
        &self,
        profile: ConnectionProfile,
    ) -> Result<SshSession, crate::error::AppError> {
        let config = AppConfig {
            known_hosts_path: self._known_hosts_dir.path().join("known_hosts.json"),
            merge_openssh_known_hosts_on_connect: false,
            ..AppConfig::default()
        };
        let known_hosts = Arc::new(AsyncMutex::new(
            KnownHostsManager::load(&config.known_hosts_path).unwrap(),
        ));

        SshSession::connect(
            profile,
            &config,
            known_hosts,
            Arc::new(AcceptAllPrompt),
            None,
        )
        .await
    }

    /// Enables the keyboard-interactive-only auth mode and connects with the
    /// given prompt handler (issue #317).
    pub async fn connect_session_with_auth_prompt(
        &self,
        auth_prompt: Arc<dyn crate::ssh::AuthPromptHandler>,
        password: &str,
    ) -> Result<SshSession, crate::error::AppError> {
        self.failures
            .require_keyboard_interactive
            .store(true, Ordering::SeqCst);
        *self.failures.keyboard_interactive_secret.lock().unwrap() =
            KEYBOARD_INTERACTIVE_SECRET.to_string();

        let config = AppConfig {
            known_hosts_path: self._known_hosts_dir.path().join("known_hosts.json"),
            merge_openssh_known_hosts_on_connect: false,
            ..AppConfig::default()
        };
        let known_hosts = Arc::new(AsyncMutex::new(
            KnownHostsManager::load(&config.known_hosts_path).unwrap(),
        ));
        let profile = ConnectionProfile::with_password(
            "127.0.0.1",
            self.addr.port(),
            TEST_USERNAME,
            password,
        );

        SshSession::connect(
            profile,
            &config,
            known_hosts,
            Arc::new(AcceptAllPrompt),
            Some(auth_prompt),
        )
        .await
    }

    pub fn remote_partial_paths(&self) -> Vec<PathBuf> {
        list_partial_paths(&self.root)
    }

    /// Path of the per-server known-hosts store used by `connect_session*`.
    pub fn known_hosts_path(&self) -> PathBuf {
        self._known_hosts_dir.path().join("known_hosts.json")
    }

    pub async fn write_remote_file(&self, remote_path: &str, contents: &[u8]) {
        let local = self.resolve(remote_path);
        if let Some(parent) = local.parent() {
            fs::create_dir_all(parent).await.unwrap();
        }
        fs::write(local, contents).await.unwrap();
    }

    pub async fn create_remote_dir(&self, remote_path: &str) {
        fs::create_dir_all(self.resolve(remote_path)).await.unwrap();
    }

    pub fn remote_file_exists(&self, remote_path: &str) -> bool {
        self.resolve(remote_path).is_file()
    }

    /// Returns how many OPENDIR requests this server has handled.
    pub fn opendir_count(&self) -> u64 {
        self.failures.opendir_count.load(Ordering::Relaxed)
    }

    /// Returns how many MKDIR requests this server has handled.
    pub fn mkdir_count(&self) -> u64 {
        self.failures.mkdir_count.load(Ordering::Relaxed)
    }

    /// Returns true when the remote path exists as a directory.
    pub fn remote_dir_exists(&self, remote_path: &str) -> bool {
        self.resolve(remote_path).is_dir()
    }

    fn resolve(&self, path: &str) -> PathBuf {
        let trimmed = path.trim_start_matches('/');
        if trimmed.is_empty() {
            self.root.clone()
        } else {
            self.root.join(trimmed)
        }
    }
}

pub fn list_partial_paths(dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if !dir.exists() {
        return paths;
    }
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        // Inspect the entry itself: directory symlinks may form cycles or point outside the root.
        if entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
            paths.extend(list_partial_paths(&path));
        } else if is_partial_file_name(
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default(),
        ) {
            paths.push(path);
        }
    }
    paths
}

pub fn is_partial_file_name(name: &str) -> bool {
    name.starts_with(".dockbridge-") && name.ends_with(".partial")
}

fn is_transient_accept_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ResourceBusy
            | std::io::ErrorKind::TimedOut
    ) || matches!(
        err.raw_os_error(),
        Some(libc::EMFILE) | Some(libc::ENFILE) | Some(libc::ENOBUFS) | Some(libc::ENOMEM)
    )
}

#[cfg(unix)]
fn set_file_times_by_path(
    path: &Path,
    atime: Option<u32>,
    mtime: Option<u32>,
) -> Result<(), std::io::Error> {
    use std::os::unix::ffi::OsStrExt;

    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let to_timespec = |secs: Option<u32>| libc::timespec {
        tv_sec: secs.unwrap_or_default() as libc::time_t,
        tv_nsec: if secs.is_some() { 0 } else { libc::UTIME_OMIT },
    };
    let times = [to_timespec(atime), to_timespec(mtime)];

    // SAFETY: both pointers reference live values for the call, and utimensat does not retain them.
    let result = unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), times.as_ptr(), 0) };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh::client;
    use russh::ChannelMsg;
    use russh_sftp::client::SftpSession;
    struct AcceptServerKey;

    impl client::Handler for AcceptServerKey {
        type Error = russh::Error;

        async fn check_server_key(
            &mut self,
            _: &russh::keys::PublicKeyOrCertificate,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }

    async fn connect_ssh_client(addr: SocketAddr) -> client::Handle<AcceptServerKey> {
        let mut client =
            client::connect(Arc::new(client::Config::default()), addr, AcceptServerKey)
                .await
                .unwrap();
        assert!(client
            .authenticate_password(TEST_USERNAME, TEST_PASSWORD)
            .await
            .unwrap()
            .success());
        client
    }

    async fn start_sftp(mut channel: Channel<client::Msg>) -> SftpSession {
        channel.request_subsystem(true, "sftp").await.unwrap();
        assert!(matches!(channel.wait().await, Some(ChannelMsg::Success)));
        SftpSession::new(channel.into_stream()).await.unwrap()
    }

    #[tokio::test]
    async fn overlapping_connections_keep_channels_independent() {
        tokio::time::timeout(
            Duration::from_secs(AppConfig::default().connection_timeout_secs),
            async {
                let server = TestSftpServer::start().await;
                server
                    .write_remote_file("/first", b"first connection")
                    .await;
                server
                    .write_remote_file("/second", b"second connection")
                    .await;
                let first = connect_ssh_client(server.addr).await;
                let second = connect_ssh_client(server.addr).await;

                // Open BOTH channels before requesting either subsystem. A
                // shared map would overwrite the first entry deterministically.
                let first_channel = first.channel_open_session().await.unwrap();
                let second_channel = second.channel_open_session().await.unwrap();
                assert_eq!(first_channel.id(), second_channel.id());

                let first_sftp = start_sftp(first_channel).await;
                let second_sftp = start_sftp(second_channel).await;
                let (first_data, second_data) =
                    tokio::join!(first_sftp.read("/first"), second_sftp.read("/second"));
                assert_eq!(first_data.unwrap(), b"first connection");
                assert_eq!(second_data.unwrap(), b"second connection");

                // Later connections must remain usable as well.
                let third = connect_ssh_client(server.addr).await;
                let third_sftp = start_sftp(third.channel_open_session().await.unwrap()).await;
                assert_eq!(
                    third_sftp.read("/first").await.unwrap(),
                    b"first connection"
                );
            },
        )
        .await
        .expect("overlapping SFTP connections should not hang");
    }

    #[tokio::test]
    async fn subsystem_rejections_preserve_connection_and_active_sftp() {
        tokio::time::timeout(
            Duration::from_secs(AppConfig::default().connection_timeout_secs),
            async {
                let server = TestSftpServer::start().await;
                server.write_remote_file("/file", b"still usable").await;
                let client = connect_ssh_client(server.addr).await;
                let mut channel = client.channel_open_session().await.unwrap();

                // Unsupported subsystems must not consume the pending channel.
                channel
                    .request_subsystem(true, "unsupported")
                    .await
                    .unwrap();
                assert!(matches!(channel.wait().await, Some(ChannelMsg::Failure)));
                channel.request_subsystem(true, "sftp").await.unwrap();
                assert!(matches!(channel.wait().await, Some(ChannelMsg::Success)));

                // The first SFTP request has removed this channel from the map.
                // A repeated request must fail rather than panic on None.
                channel.request_subsystem(true, "sftp").await.unwrap();
                assert!(matches!(channel.wait().await, Some(ChannelMsg::Failure)));
                let sftp = SftpSession::new(channel.into_stream()).await.unwrap();
                assert_eq!(sftp.read("/file").await.unwrap(), b"still usable");

                // The rejection must not tear down the SSH connection or
                // interfere with a second channel on that same connection.
                let other_sftp = start_sftp(client.channel_open_session().await.unwrap()).await;
                assert_eq!(other_sftp.read("/file").await.unwrap(), b"still usable");
                assert_eq!(sftp.read("/file").await.unwrap(), b"still usable");
            },
        )
        .await
        .expect("rejected subsystem requests should not hang or kill the connection");
    }

    fn metadata_handler(root: &Path) -> SftpHandler {
        SftpHandler {
            root: root.to_path_buf(),
            failures: Arc::new(FailureConfig::default()),
            handles: HashMap::new(),
            dir_handles: HashMap::new(),
            next_handle: 1,
        }
    }

    #[test]
    fn metadata_errors_preserve_status_codes() {
        use std::io::ErrorKind;

        // Synthetic errors also cover permission denial when tests run as root.
        for (kind, expected) in [
            (ErrorKind::NotFound, StatusCode::NoSuchFile),
            (ErrorKind::PermissionDenied, StatusCode::PermissionDenied),
            (ErrorKind::InvalidInput, StatusCode::Failure),
            (ErrorKind::Other, StatusCode::Failure),
        ] {
            assert_eq!(
                SftpHandler::metadata_error_status(std::io::Error::from(kind)),
                expected
            );
        }
    }

    #[tokio::test]
    async fn stat_and_lstat_distinguish_missing_paths_from_other_errors() {
        let directory = tempfile::tempdir().unwrap();
        let mut handler = metadata_handler(directory.path());

        // A NUL in a pathname reliably produces InvalidInput without requiring
        // a particular filesystem or process privilege level.
        for (path, expected) in [
            ("/missing", StatusCode::NoSuchFile),
            ("/invalid\0path", StatusCode::Failure),
        ] {
            assert_eq!(handler.stat(1, path.into()).await.unwrap_err(), expected);
            assert_eq!(handler.lstat(2, path.into()).await.unwrap_err(), expected);
        }
    }

    #[tokio::test]
    async fn stat_and_lstat_preserve_file_and_directory_attributes() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("file"), b"data").unwrap();
        let mut handler = metadata_handler(directory.path());

        for (path, is_dir, size) in [("/file", false, Some(4)), ("/", true, None)] {
            let stat = handler.stat(7, path.into()).await.unwrap();
            let lstat = handler.lstat(8, path.into()).await.unwrap();
            assert_eq!(stat.id, 7);
            assert_eq!(lstat.id, 8);
            for attrs in [stat.attrs, lstat.attrs] {
                assert_eq!(attrs.file_type().is_dir(), is_dir);
                assert!(!attrs.file_type().is_symlink());
                assert_eq!(attrs.size, size);
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stat_and_lstat_preserve_symlink_following_behavior() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("target"), b"data").unwrap();
        std::os::unix::fs::symlink("target", directory.path().join("link")).unwrap();
        std::os::unix::fs::symlink("missing", directory.path().join("dangling")).unwrap();
        let mut handler = metadata_handler(directory.path());

        let stat = handler.stat(1, "/link".into()).await.unwrap();
        assert!(!stat.attrs.file_type().is_dir());
        assert!(!stat.attrs.file_type().is_symlink());
        assert_eq!(stat.attrs.size, Some(4));
        for path in ["/link", "/dangling"] {
            let lstat = handler.lstat(2, path.into()).await.unwrap();
            assert!(lstat.attrs.file_type().is_symlink());
        }
        assert_eq!(
            handler.stat(3, "/dangling".into()).await.unwrap_err(),
            StatusCode::NoSuchFile
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stat_and_lstat_report_permission_denied_for_unsearchable_parent() {
        use std::os::unix::fs::PermissionsExt;

        // Root bypasses directory search permissions; the mapping itself is
        // still tested unconditionally in metadata_errors_preserve_status_codes.
        // SAFETY: geteuid has no pointer inputs or memory-safety failure modes.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("directory search permissions cannot be tested as root");
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().join("restricted");
        std::fs::create_dir(&parent).unwrap();
        std::fs::write(parent.join("file"), b"data").unwrap();
        let mut handler = metadata_handler(directory.path());
        let permissions = std::fs::metadata(&parent).unwrap().permissions();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o600)).unwrap();

        let stat = handler.stat(1, "/restricted/file".into()).await;
        let lstat = handler.lstat(2, "/restricted/file".into()).await;

        // Restore permissions before assertions so failures do not break cleanup.
        std::fs::set_permissions(&parent, permissions).unwrap();
        assert_eq!(stat.unwrap_err(), StatusCode::PermissionDenied);
        assert_eq!(lstat.unwrap_err(), StatusCode::PermissionDenied);
    }
    use russh_sftp::client::error::Error as SftpClientError;

    #[test]
    fn mkdir_errors_are_classified() {
        use std::io::ErrorKind;

        // Synthetic errors also cover PermissionDenied when tests run as root,
        // without relying on platform-specific directory permissions.
        for (kind, expected) in [
            (ErrorKind::NotFound, StatusCode::NoSuchFile),
            (ErrorKind::PermissionDenied, StatusCode::PermissionDenied),
            (ErrorKind::AlreadyExists, StatusCode::Failure),
            (ErrorKind::Other, StatusCode::Failure),
        ] {
            assert_eq!(
                SftpHandler::mkdir_error_status(std::io::Error::from(kind)),
                expected,
                "unexpected MKDIR status for {kind:?}"
            );
        }
    }

    #[tokio::test]
    async fn mkdir_reports_missing_parent_and_succeeds_after_parent_is_created() {
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;
        let sftp = session.sftp();

        let err = sftp.create_dir("/missing/child").await.unwrap_err();
        assert!(
            matches!(
                err,
                SftpClientError::Status(ref status)
                    if status.status_code == StatusCode::NoSuchFile
            ),
            "unexpected MKDIR error: {err:?}"
        );
        assert!(!server.root.join("missing").exists());

        sftp.create_dir("/missing").await.unwrap();
        sftp.create_dir("/missing/child").await.unwrap();
        assert!(server.root.join("missing/child").is_dir());
    }

    #[tokio::test]
    async fn mkdir_preserves_existing_paths_and_one_shot_failure() {
        let server = TestSftpServer::start().await;
        server.write_remote_file("/existing-file", b"keep").await;
        let session = server.connect_session().await;
        let sftp = session.sftp();

        for path in ["/upload", "/existing-file"] {
            let err = sftp.create_dir(path).await.unwrap_err();
            assert!(
                matches!(
                    err,
                    SftpClientError::Status(ref status)
                        if status.status_code == StatusCode::Failure
                ),
                "unexpected MKDIR error for {path}: {err:?}"
            );
        }
        assert!(server.root.join("upload").is_dir());
        assert_eq!(
            fs::read(server.root.join("existing-file")).await.unwrap(),
            b"keep"
        );

        server.failures.fail_mkdir.store(true, Ordering::SeqCst);
        let err = sftp.create_dir("/injected").await.unwrap_err();
        assert!(
            matches!(
                err,
                SftpClientError::Status(ref status)
                    if status.status_code == StatusCode::Failure
            ),
            "unexpected injected MKDIR error: {err:?}"
        );
        assert!(!server.root.join("injected").exists());
        sftp.create_dir("/injected").await.unwrap();
        assert!(server.root.join("injected").is_dir());
    }
    use russh_sftp::server::Handler as _;

    fn sftp_handler(root: &Path) -> SftpHandler {
        SftpHandler {
            root: root.to_path_buf(),
            failures: Arc::new(FailureConfig::default()),
            handles: HashMap::new(),
            dir_handles: HashMap::new(),
            next_handle: 1,
        }
    }

    #[test]
    fn list_partial_paths_recurses_into_real_directories() {
        let directory = tempfile::tempdir().unwrap();
        assert!(list_partial_paths(directory.path()).is_empty());
        assert!(list_partial_paths(&directory.path().join("missing")).is_empty());

        let nested = directory
            .path()
            .join("nested/.dockbridge-directory.partial");
        std::fs::create_dir_all(&nested).unwrap();
        let mut expected = vec![
            directory.path().join(".dockbridge-root.partial"),
            nested.join(".dockbridge-nested.partial"),
        ];
        for path in &expected {
            std::fs::write(path, b"partial").unwrap();
        }
        for name in [
            "ordinary.txt",
            ".dockbridge-no-extension",
            "unrelated.partial",
        ] {
            std::fs::write(nested.join(name), b"not a partial").unwrap();
        }

        let mut actual = list_partial_paths(directory.path());
        actual.sort();
        expected.sort();
        assert_eq!(actual, expected);
    }

    #[cfg(unix)]
    #[test]
    fn list_partial_paths_does_not_follow_directory_symlinks() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let nested = directory.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        let partial = nested.join(".dockbridge-inside.partial");
        std::fs::write(&partial, b"inside").unwrap();
        std::fs::write(
            outside.path().join(".dockbridge-outside.partial"),
            b"outside",
        )
        .unwrap();

        // Isolate the links so a regression cannot expand multiple cycles exponentially.
        for (link, target) in [
            (directory.path().join("loop"), PathBuf::from(".")),
            (nested.join("self"), PathBuf::from(".")),
            (nested.join("parent"), PathBuf::from("..")),
            (directory.path().join("alias"), nested.clone()),
            (
                directory.path().join("outside"),
                outside.path().to_path_buf(),
            ),
        ] {
            symlink(target, &link).unwrap();
            assert_eq!(
                list_partial_paths(directory.path()),
                vec![partial.clone()],
                "link={link:?}"
            );
            std::fs::remove_file(link).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn list_partial_paths_preserves_partial_symlink_entries() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target");
        std::fs::write(&target, b"data").unwrap();
        let mut expected = vec![
            directory.path().join(".dockbridge-link.partial"),
            directory.path().join(".dockbridge-broken.partial"),
        ];
        symlink(&target, &expected[0]).unwrap();
        symlink("missing", &expected[1]).unwrap();
        symlink(&target, directory.path().join("ordinary-link")).unwrap();

        let mut actual = list_partial_paths(directory.path());
        actual.sort();
        expected.sort();
        assert_eq!(actual, expected);
    }

    #[test]
    fn setstat_io_errors_preserve_status_categories() {
        use std::io::{Error, ErrorKind};

        for (kind, expected) in [
            (ErrorKind::NotFound, StatusCode::NoSuchFile),
            (ErrorKind::PermissionDenied, StatusCode::PermissionDenied),
            (ErrorKind::InvalidInput, StatusCode::Failure),
            (ErrorKind::AlreadyExists, StatusCode::Failure),
            (ErrorKind::Other, StatusCode::Failure),
        ] {
            assert_eq!(SftpHandler::io_error_status(Error::from(kind)), expected);
        }
        #[cfg(unix)]
        for (errno, expected) in [
            (libc::ENOENT, StatusCode::NoSuchFile),
            (libc::EACCES, StatusCode::PermissionDenied),
            (libc::EPERM, StatusCode::PermissionDenied),
            (libc::EIO, StatusCode::Failure),
        ] {
            assert_eq!(
                SftpHandler::io_error_status(Error::from_raw_os_error(errno)),
                expected
            );
        }
    }

    #[tokio::test]
    async fn setstat_classifies_errors_for_each_attribute() {
        let directory = tempfile::tempdir().unwrap();
        let mut handler = sftp_handler(directory.path());

        for (path, expected) in [
            ("/missing", StatusCode::NoSuchFile),
            ("/missing/child", StatusCode::NoSuchFile),
            ("/invalid\0path", StatusCode::Failure),
        ] {
            for attribute in [
                "size",
                "atime",
                "mtime",
                #[cfg(unix)]
                "permissions",
            ] {
                // Send each attribute alone so an earlier operation cannot mask
                // a missing error mapping in a later SETSTAT branch.
                let mut attrs = FileAttributes::empty();
                match attribute {
                    "size" => attrs.size = Some(2),
                    "atime" => attrs.atime = Some(123),
                    "mtime" => attrs.mtime = Some(456),
                    "permissions" => attrs.permissions = Some(0o640),
                    _ => unreachable!(),
                }
                let result = handler.setstat(1, path.to_string(), attrs).await;
                assert_eq!(
                    result.unwrap_err(),
                    expected,
                    "attribute={attribute}, path={path:?}"
                );
            }
        }
        assert!(!directory.path().join("missing").exists());
    }

    #[tokio::test]
    async fn setstat_updates_attributes_and_preserves_injected_failure() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("file");
        std::fs::write(&path, b"data").unwrap();
        let mut handler = sftp_handler(directory.path());
        handler.failures.fail_setstat.store(true, Ordering::SeqCst);
        let mut attrs = FileAttributes::empty();
        attrs.size = Some(2);
        let result = handler.setstat(1, "/file".to_string(), attrs).await;
        assert_eq!(result.unwrap_err(), StatusCode::Failure);
        assert_eq!(std::fs::read(&path).unwrap(), b"data");

        // The injected failure remains one-shot; subsequent truncation and
        // extension succeed, and other attributes can still be applied together.
        for size in [2, 6] {
            let mut attrs = FileAttributes::empty();
            attrs.size = Some(size);
            attrs.atime = Some(123);
            attrs.mtime = Some(456);
            #[cfg(unix)]
            {
                attrs.permissions = Some(0o640);
            }
            let status = handler
                .setstat(7, "/file".to_string(), attrs)
                .await
                .unwrap();
            assert_eq!(status.id, 7);
            assert_eq!(status.status_code, StatusCode::Ok);
            let metadata = std::fs::metadata(&path).unwrap();
            assert_eq!(metadata.len(), size);
            assert_eq!(
                metadata.accessed().unwrap(),
                std::time::UNIX_EPOCH + Duration::from_secs(123)
            );
            assert_eq!(
                metadata.modified().unwrap(),
                std::time::UNIX_EPOCH + Duration::from_secs(456)
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(metadata.permissions().mode() & 0o7777, 0o640);
            }
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"da\0\0\0\0");
    }

    #[test]
    fn io_errors_map_to_sftp_status_codes() {
        use std::io::{Error, ErrorKind};

        for (kind, expected) in [
            (ErrorKind::NotFound, StatusCode::NoSuchFile),
            (ErrorKind::PermissionDenied, StatusCode::PermissionDenied),
            (ErrorKind::Other, StatusCode::Failure),
        ] {
            assert_eq!(SftpHandler::io_error_status(Error::from(kind)), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn rename_errno_maps_to_sftp_status_codes() {
        // Test permission errors without depending on the test runner's privileges.
        for (errno, expected) in [
            (libc::ENOENT, StatusCode::NoSuchFile),
            (libc::EACCES, StatusCode::PermissionDenied),
            (libc::EPERM, StatusCode::PermissionDenied),
            (libc::EISDIR, StatusCode::Failure),
            (libc::ENOTDIR, StatusCode::Failure),
            (libc::EXDEV, StatusCode::Failure),
        ] {
            assert_eq!(
                SftpHandler::io_error_status(std::io::Error::from_raw_os_error(errno)),
                expected,
                "errno {errno}"
            );
        }
    }

    #[tokio::test]
    async fn posix_rename_errors_preserve_status_and_files() {
        use russh_sftp::client::error::Error as SftpClientError;

        let server = TestSftpServer::start().await;
        server.write_remote_file("/source.txt", b"source").await;
        server.write_remote_file("/target.txt", b"original").await;
        server
            .write_remote_file("/directory/child.txt", b"child")
            .await;
        let session = server.connect_session().await;

        for (from, to, expected) in [
            ("/absent.txt", "/target.txt", StatusCode::NoSuchFile),
            ("/absent/source.txt", "/target.txt", StatusCode::NoSuchFile),
            ("/source.txt", "/absent/target.txt", StatusCode::NoSuchFile),
            ("/source.txt", "/directory", StatusCode::Failure),
        ] {
            let err = session.sftp().posix_rename(from, to).await.unwrap_err();
            let SftpClientError::Status(status) = err else {
                panic!("expected SFTP status for {from} -> {to}, got {err:?}");
            };
            assert_eq!(status.status_code, expected, "{from} -> {to}");
            assert_eq!(
                fs::read(server.root.join("source.txt")).await.unwrap(),
                b"source"
            );
            assert_eq!(
                fs::read(server.root.join("target.txt")).await.unwrap(),
                b"original"
            );
            assert_eq!(
                fs::read(server.root.join("directory/child.txt"))
                    .await
                    .unwrap(),
                b"child"
            );
            assert!(!server.root.join("absent").exists());
        }
    }

    #[tokio::test]
    async fn posix_rename_still_replaces_existing_destination() {
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/source.txt", b"replacement")
            .await;
        server.write_remote_file("/target.txt", b"original").await;
        let session = server.connect_session().await;

        assert!(session
            .sftp()
            .posix_rename("/source.txt", "/target.txt")
            .await
            .unwrap());
        assert!(!server.root.join("source.txt").exists());
        assert_eq!(
            fs::read(server.root.join("target.txt")).await.unwrap(),
            b"replacement"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn readlink_missing_paths_return_no_such_file() {
        let server = TestSftpServer::start().await;
        let session = server.connect_session().await;

        for path in ["/missing-link", "/missing-parent/link"] {
            let err = session.sftp().read_link(path).await.unwrap_err();
            assert!(
                matches!(
                    err,
                    russh_sftp::client::error::Error::Status(ref status)
                        if status.status_code == StatusCode::NoSuchFile
                ),
                "READLINK {path}: {err:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn readlink_non_symlink_paths_return_failure() {
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/download/file.txt", b"data")
            .await;
        let session = server.connect_session().await;

        for path in ["/download/file.txt", "/download"] {
            let err = session.sftp().read_link(path).await.unwrap_err();
            assert!(
                matches!(
                    err,
                    russh_sftp::client::error::Error::Status(ref status)
                        if status.status_code == StatusCode::Failure
                ),
                "READLINK {path}: {err:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn readlink_returns_stored_targets_including_dangling_links() {
        let server = TestSftpServer::start().await;
        server
            .write_remote_file("/download/target.txt", b"data")
            .await;
        let session = server.connect_session().await;

        for (link, target) in [
            ("/download/absolute-link", "/download/target.txt"),
            ("/download/relative-link", "target.txt"),
            ("/download/dangling-absolute-link", "/download/missing.txt"),
            ("/download/dangling-relative-link", "missing.txt"),
        ] {
            session.sftp().symlink(link, target).await.unwrap();
            assert_eq!(session.sftp().read_link(link).await.unwrap(), target);
        }
    }

    #[cfg(unix)]
    #[test]
    fn path_timestamp_updates_preserve_omitted_times_and_follow_symlinks() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target");
        let link = directory.path().join("link");
        std::fs::write(&target, b"data").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        set_file_times_by_path(&target, Some(123), Some(456)).unwrap();

        set_file_times_by_path(&link, None, Some(789)).unwrap();

        let metadata = std::fs::metadata(&target).unwrap();
        assert_eq!(
            metadata.accessed().unwrap(),
            std::time::UNIX_EPOCH + Duration::from_secs(123)
        );
        assert_eq!(
            metadata.modified().unwrap(),
            std::time::UNIX_EPOCH + Duration::from_secs(789)
        );
        set_file_times_by_path(&link, Some(321), None).unwrap();
        let metadata = std::fs::metadata(&target).unwrap();
        assert_eq!(
            metadata.accessed().unwrap(),
            std::time::UNIX_EPOCH + Duration::from_secs(321)
        );
        assert_eq!(
            metadata.modified().unwrap(),
            std::time::UNIX_EPOCH + Duration::from_secs(789)
        );
    }

    #[test]
    fn transient_accept_errors_are_classified() {
        // Given: a connection aborted before accept
        let aborted = std::io::Error::from(std::io::ErrorKind::ConnectionAborted);

        // Then: it is retried rather than silently stopping the server task
        assert!(is_transient_accept_error(&aborted));
        for code in [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM] {
            assert!(is_transient_accept_error(
                &std::io::Error::from_raw_os_error(code)
            ));
        }
        assert!(!is_transient_accept_error(&std::io::Error::from(
            std::io::ErrorKind::PermissionDenied
        )));
    }
}
