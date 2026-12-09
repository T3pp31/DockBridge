use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use russh::client::{self, AuthResult, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::PrivateKeyWithHashAlg;
use russh::MethodKind;
use russh_sftp::client::{Config as SftpConfig, SftpSession};
use tokio::sync::Mutex;
use tokio::time::{Instant as TokioInstant, Sleep};
use zeroize::{Zeroize, ZeroizeOnDrop};

use super::algorithm_policy::build_client_config;
use super::key_file::load_private_key;
use crate::config::AppConfig;
use crate::error::{AuthError, ConnectionError, SecurityError, SftpError};
use crate::security::{fingerprint_sha256, HostKeyCheckResult, KnownHostsManager};

/// Callback invoked when a host key is not yet trusted.
///
/// Implementations are asynchronous and may wait for user input. While a
/// prompt is active the connection deadline is paused, then resumed with its
/// remaining budget when the prompt completes.
#[async_trait::async_trait]
pub trait HostKeyPrompt: Send + Sync {
    /// Prompts the user to accept or reject an unknown host key.
    async fn prompt_unknown_host(&self, host: &str, port: u16, fingerprint_sha256: &str) -> bool;

    /// Prompts the user to accept or reject a changed host key.
    ///
    /// The default implementation rejects mismatches.
    async fn prompt_mismatch_host(
        &self,
        host: &str,
        port: u16,
        expected_fingerprint_sha256: &str,
        actual_fingerprint_sha256: &str,
    ) -> bool {
        let _ = (
            host,
            port,
            expected_fingerprint_sha256,
            actual_fingerprint_sha256,
        );
        false
    }
}

/// One challenge prompt from a keyboard-interactive authentication round.
#[derive(Debug, Clone)]
pub struct KbdInteractivePrompt {
    pub text: String,
    pub echo: bool,
}

/// Callback invoked when the server requests keyboard-interactive input
/// (PAM/2FA challenges, `KbdInteractiveAuthentication yes` servers).
///
/// Implementations are asynchronous and may wait for user input. As with
/// host-key prompts, the connection deadline is paused while the prompt is
/// active and resumed with its remaining budget when it completes.
#[async_trait::async_trait]
pub trait AuthPromptHandler: Send + Sync {
    /// Shows the challenge to the user and returns one answer per prompt.
    /// `None` answers mean the user cancelled; authentication is abandoned.
    async fn prompt(
        &self,
        name: &str,
        instructions: &str,
        prompts: &[KbdInteractivePrompt],
    ) -> Vec<Option<String>>;
}

/// SSH authentication method.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub enum AuthType {
    /// Password-based authentication.
    Password { password: SecretPassword },
    /// Private key file authentication.
    PrivateKey {
        #[zeroize(skip)]
        key_path: PathBuf,
        passphrase: Option<SecretPassword>,
    },
}

/// SSH connection parameters.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct ConnectionProfile {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: AuthType,
}

impl ConnectionProfile {
    /// Creates a password-authenticated connection profile.
    pub fn with_password(
        host: impl Into<String>,
        port: u16,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        Self {
            host: host.into(),
            port,
            username: username.into(),
            auth: AuthType::Password {
                password: SecretPassword::new(password),
            },
        }
    }
}

/// Password wrapper that avoids accidental logging.
///
/// Holds the plaintext in `Zeroizing`, which wipes the String's buffer on
/// drop; this covers the value moved across the FFI boundary as well as
/// locally constructed ones (issue #1144).
#[derive(Clone)]
pub struct SecretPassword(zeroize::Zeroizing<String>);

impl SecretPassword {
    /// Creates a new secret password value.
    pub fn new(password: impl Into<String>) -> Self {
        Self(zeroize::Zeroizing::new(password.into()))
    }

    /// Takes ownership of a zeroizing buffer without copying the plaintext.
    pub fn from_zeroizing(password: zeroize::Zeroizing<String>) -> Self {
        Self(password)
    }

    /// Returns the password for authentication.
    pub fn expose(&self) -> &str {
        self.0.as_str()
    }
}

impl Zeroize for SecretPassword {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

impl ZeroizeOnDrop for SecretPassword {}

impl std::fmt::Debug for SecretPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

impl std::fmt::Debug for AuthType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Password { password } => f
                .debug_struct("AuthType::Password")
                .field("password", password)
                .finish(),
            Self::PrivateKey {
                key_path,
                passphrase,
            } => f
                .debug_struct("AuthType::PrivateKey")
                .field("key_path", key_path)
                .field("passphrase", passphrase)
                .finish(),
        }
    }
}

impl std::fmt::Debug for ConnectionProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionProfile")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("auth", &self.auth)
            .finish()
    }
}

/// Established SSH session with an open SFTP channel.
pub struct SshSession {
    #[allow(dead_code)]
    handle: Handle<SshClientHandler>,
    pub(crate) sftp: SftpSession,
    host: String,
    port: u16,
    upload_pipeline_depth: usize,
}

struct SshClientHandler {
    host: String,
    port: u16,
    known_hosts: Arc<Mutex<KnownHostsManager>>,
    prompt: Arc<dyn HostKeyPrompt>,
    prompt_deadline: Arc<PromptAwareDeadline>,
    known_hosts_strict_mode: bool,
}

impl client::Handler for SshClientHandler {
    type Error = ConnectionError;

    async fn check_server_key(
        &mut self,
        server_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        if server_key.certificate().is_some() {
            // DockBridge imports @cert-authority rows for compatibility but does
            // not yet validate CA signatures, validity windows, certificate type,
            // or host principals. Never fall back to trusting the embedded raw
            // key: a certificate replaces the bare-key check in SSH.
            return Err(ConnectionError::HostKeyRejected {
                host: self.host.clone(),
                port: self.port,
            });
        }

        let server_public_key = server_key.public_key();
        let server_public_key = &server_public_key;
        let fingerprint = fingerprint_sha256(server_public_key);
        let check = {
            let manager = self.known_hosts.lock().await;
            manager.check_host_key(
                &self.host,
                self.port,
                server_public_key,
                self.known_hosts_strict_mode,
            )
        };

        match check {
            HostKeyCheckResult::Trust => Ok(true),
            HostKeyCheckResult::Reject => Err(ConnectionError::HostKeyRejected {
                host: self.host.clone(),
                port: self.port,
            }),
            HostKeyCheckResult::Mismatch {
                expected_fingerprint,
                actual_fingerprint,
            } => {
                let accept = {
                    let _pause = self.prompt_deadline.pause();
                    self.prompt
                        .prompt_mismatch_host(
                            &self.host,
                            self.port,
                            &expected_fingerprint,
                            &actual_fingerprint,
                        )
                        .await
                };

                if !accept {
                    return Err(SecurityError::HostKeyMismatch {
                        host: self.host.clone(),
                        port: self.port,
                        expected: expected_fingerprint,
                        actual: actual_fingerprint,
                    }
                    .into());
                }

                let mut manager = self.known_hosts.lock().await;
                manager
                    .accept_host_key(&self.host, self.port, server_public_key)
                    .map_err(ConnectionError::from)?;
                Ok(true)
            }
            HostKeyCheckResult::Unknown => {
                let accept = {
                    let _pause = self.prompt_deadline.pause();
                    self.prompt
                        .prompt_unknown_host(&self.host, self.port, &fingerprint)
                        .await
                };

                if !accept {
                    return Err(SecurityError::HostKeyRejected {
                        host: self.host.clone(),
                        port: self.port,
                    }
                    .into());
                }

                let mut manager = self.known_hosts.lock().await;
                manager
                    .accept_host_key(&self.host, self.port, server_public_key)
                    .map_err(ConnectionError::from)?;
                Ok(true)
            }
        }
    }
}

impl From<SecurityError> for ConnectionError {
    fn from(value: SecurityError) -> Self {
        Self::Other(value.into())
    }
}

/// A deadline that pauses while asynchronous user prompts are active.
#[derive(Debug)]
struct PromptAwareDeadline {
    state: std::sync::Mutex<PromptDeadlineState>,
}

#[derive(Debug)]
enum PromptDeadlineState {
    Active(TokioInstant),
    Paused {
        remaining: Duration,
        count: usize,
        wakers: Vec<std::task::Waker>,
    },
}

impl PromptAwareDeadline {
    fn from_duration(duration: Duration) -> Self {
        Self {
            state: std::sync::Mutex::new(PromptDeadlineState::Active(
                TokioInstant::now() + duration,
            )),
        }
    }

    fn from_secs(secs: u64) -> Self {
        Self::from_duration(Duration::from_secs(secs))
    }

    fn pause(&self) -> PromptDeadlinePause<'_> {
        let mut state = self.state.lock().expect("prompt deadline lock poisoned");
        let paused = match &mut *state {
            PromptDeadlineState::Active(deadline) => {
                let remaining = deadline.saturating_duration_since(TokioInstant::now());
                Some(PromptDeadlineState::Paused {
                    remaining,
                    count: 1,
                    wakers: Vec::new(),
                })
            }
            PromptDeadlineState::Paused { count, .. } => {
                *count += 1;
                None
            }
        };
        if let Some(paused) = paused {
            *state = paused;
        }
        PromptDeadlinePause { deadline: self }
    }

    fn resume(&self) {
        let mut wakers = Vec::new();
        {
            let mut state = self.state.lock().expect("prompt deadline lock poisoned");
            let mut activation = None;
            match &mut *state {
                PromptDeadlineState::Paused { count, .. } if *count > 1 => {
                    *count -= 1;
                }
                PromptDeadlineState::Paused {
                    remaining,
                    wakers: paused_wakers,
                    ..
                } => {
                    activation = Some((*remaining, std::mem::take(paused_wakers)));
                }
                PromptDeadlineState::Active(_) => {}
            }
            if let Some((remaining, paused_wakers)) = activation {
                *state = PromptDeadlineState::Active(TokioInstant::now() + remaining);
                wakers = paused_wakers;
            }
        }
        for waker in wakers {
            waker.wake();
        }
    }

    fn current_deadline_or_register_waker(&self, waker: &std::task::Waker) -> Option<TokioInstant> {
        let mut state = self.state.lock().expect("prompt deadline lock poisoned");
        match &mut *state {
            PromptDeadlineState::Active(deadline) => Some(*deadline),
            PromptDeadlineState::Paused { wakers, .. } => {
                if !wakers.iter().any(|registered| registered.will_wake(waker)) {
                    wakers.push(waker.clone());
                }
                None
            }
        }
    }

    fn current_deadline(&self) -> Option<TokioInstant> {
        match *self.state.lock().expect("prompt deadline lock poisoned") {
            PromptDeadlineState::Active(deadline) => Some(deadline),
            PromptDeadlineState::Paused { .. } => None,
        }
    }
}

struct PromptDeadlinePause<'a> {
    deadline: &'a PromptAwareDeadline,
}

impl Drop for PromptDeadlinePause<'_> {
    fn drop(&mut self) {
        self.deadline.resume();
    }
}

/// Applies a timeout whose deadline pauses while a user prompt is active.
struct PromptAwareTimeout<F> {
    future: std::pin::Pin<Box<F>>,
    deadline: Arc<PromptAwareDeadline>,
    sleep: std::pin::Pin<Box<Sleep>>,
}

impl<F: std::future::Future> PromptAwareTimeout<F> {
    fn new(future: F, deadline: Arc<PromptAwareDeadline>) -> Self {
        let initial_deadline = deadline.current_deadline().expect("deadline starts active");
        Self {
            future: Box::pin(future),
            deadline,
            sleep: Box::pin(tokio::time::sleep_until(initial_deadline)),
        }
    }
}

impl<F: std::future::Future> std::future::Future for PromptAwareTimeout<F> {
    type Output = Result<F::Output, ()>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        if let std::task::Poll::Ready(output) = self.future.as_mut().poll(cx) {
            return std::task::Poll::Ready(Ok(output));
        }

        let Some(current_deadline) = self.deadline.current_deadline_or_register_waker(cx.waker())
        else {
            return std::task::Poll::Pending;
        };
        if self.sleep.as_ref().get_ref().deadline() != current_deadline {
            self.sleep = Box::pin(tokio::time::sleep_until(current_deadline));
        }
        if self.sleep.as_mut().poll(cx).is_ready() {
            return std::task::Poll::Ready(Err(()));
        }

        std::task::Poll::Pending
    }
}

impl SshSession {
    /// Connects to a remote host and opens an SFTP subsystem.
    pub async fn connect(
        profile: ConnectionProfile,
        config: &AppConfig,
        known_hosts: Arc<Mutex<KnownHostsManager>>,
        prompt: Arc<dyn HostKeyPrompt>,
        auth_prompt: Option<Arc<dyn AuthPromptHandler>>,
    ) -> Result<Self, crate::error::AppError> {
        let host = profile.host.clone();
        let port = profile.port;
        let username = profile.username.clone();

        {
            let mut manager = known_hosts.lock().await;
            manager.merge_openssh_on_connect(config)?;
        }

        let russh_config = build_client_config(config);

        let prompt_deadline = Arc::new(PromptAwareDeadline::from_secs(
            config.connection_timeout_secs,
        ));

        let handler = SshClientHandler {
            host: host.clone(),
            port,
            known_hosts,
            prompt,
            prompt_deadline: prompt_deadline.clone(),
            known_hosts_strict_mode: config.known_hosts_strict_mode,
        };

        let connect_future =
            client::connect(Arc::new(russh_config), (host.as_str(), port), handler);

        let mut handle = PromptAwareTimeout::new(connect_future, prompt_deadline)
            .await
            .map_err(|_| ConnectionError::Timeout {
                timeout_secs: config.connection_timeout_secs,
            })?
            .map_err(|err| preserve_connection_error(err, &host, port))?;

        // TCP/SSH handshake and post-handshake startup have separate budgets.
        // Authentication, channel open, subsystem request and SFTP INIT share
        // this second deadline, so no server-response wait is unbounded (#663).
        // Only synchronous user-prompt time is excluded from this budget.
        let deadline = Arc::new(PromptAwareDeadline::from_secs(
            config.connection_timeout_secs,
        ));

        let authenticated = PromptAwareTimeout::new(
            authenticate(
                &mut handle,
                &username,
                &profile.auth,
                &host,
                port,
                auth_prompt.as_ref(),
                deadline.as_ref(),
            ),
            deadline.clone(),
        )
        .await
        .map_err(|_| ConnectionError::Timeout {
            timeout_secs: config.connection_timeout_secs,
        })??;

        if !authenticated {
            return Err(AuthError::Failed { username }.into());
        }

        let channel = PromptAwareTimeout::new(handle.channel_open_session(), deadline.clone())
            .await
            .map_err(|_| ConnectionError::Timeout {
                timeout_secs: config.connection_timeout_secs,
            })?
            .map_err(|err| ConnectionError::ConnectFailed {
                host: host.clone(),
                port,
                message: err.to_string(),
            })?;

        PromptAwareTimeout::new(channel.request_subsystem(true, "sftp"), deadline.clone())
            .await
            .map_err(|_| ConnectionError::Timeout {
                timeout_secs: config.connection_timeout_secs,
            })?
            .map_err(|err| SftpError::SubsystemFailed {
                message: err.to_string(),
            })?;

        let sftp = PromptAwareTimeout::new(
            SftpSession::new_with_config(
                channel.into_stream(),
                SftpConfig {
                    max_concurrent_writes: config.transfer_upload_pipeline_depth,
                    ..SftpConfig::default()
                },
            ),
            deadline,
        )
        .await
        .map_err(|_| ConnectionError::Timeout {
            timeout_secs: config.connection_timeout_secs,
        })?
        .map_err(|err| SftpError::SubsystemFailed {
            message: err.to_string(),
        })?;

        sftp.set_timeout(config.connection_timeout_secs);

        Ok(Self {
            handle,
            sftp,
            host,
            port,
            upload_pipeline_depth: config.transfer_upload_pipeline_depth,
        })
    }

    /// Returns the connected host name.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Returns the connected port.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Returns a reference to the underlying SFTP session.
    pub fn sftp(&self) -> &SftpSession {
        &self.sftp
    }

    /// Maximum number of concurrent in-flight SFTP WRITE requests configured
    /// when this session was created.
    pub(crate) fn upload_pipeline_depth(&self) -> usize {
        self.upload_pipeline_depth
    }
}

async fn authenticate(
    handle: &mut Handle<SshClientHandler>,
    username: &str,
    auth: &AuthType,
    host: &str,
    port: u16,
    auth_prompt: Option<&Arc<dyn AuthPromptHandler>>,
    prompt_deadline: &PromptAwareDeadline,
) -> Result<bool, crate::error::AppError> {
    match auth {
        AuthType::Password { password } => {
            let result = handle
                .authenticate_password(username, password.expose())
                .await
                .map_err(|err| ConnectionError::ConnectFailed {
                    host: host.to_string(),
                    port,
                    message: err.to_string(),
                })?;
            if result.success() {
                return Ok(true);
            }
            // The server rejected the password but may still offer
            // keyboard-interactive (PAM/2FA, or `PasswordAuthentication no`
            // with `KbdInteractiveAuthentication yes`). Fall through to it
            // when offered and a prompt handler is wired up; otherwise
            // surface the plain failure — or, when the server no longer
            // offers any method at all, the dedicated error.
            match &result {
                AuthResult::Failure {
                    remaining_methods, ..
                } => {
                    if remaining_methods.contains(&MethodKind::KeyboardInteractive) {
                        if let Some(handler) = auth_prompt {
                            return keyboard_interactive_auth(
                                handle,
                                username,
                                host,
                                port,
                                handler,
                                prompt_deadline,
                            )
                            .await;
                        }
                        return Ok(false);
                    }
                    if remaining_methods.is_empty() {
                        return Err(AuthError::MethodUnavailable.into());
                    }
                    Ok(false)
                }
                _ => Ok(false),
            }
        }
        AuthType::PrivateKey {
            key_path,
            passphrase,
        } => {
            let passphrase = passphrase.as_ref().map(|value| value.expose());
            let private_key = load_private_key(key_path, passphrase)?;
            let rsa_hash = handle.best_supported_rsa_hash().await.map_err(|err| {
                ConnectionError::ConnectFailed {
                    host: host.to_string(),
                    port,
                    message: err.to_string(),
                }
            })?;
            let signing_key = PrivateKeyWithHashAlg::new(Arc::new(private_key), rsa_hash.flatten());
            let result = handle
                .authenticate_publickey(username, signing_key)
                .await
                .map_err(|err| ConnectionError::ConnectFailed {
                    host: host.to_string(),
                    port,
                    message: err.to_string(),
                })?;
            // Public key accepted but the server still requires an additional
            // challenge (e.g. TOTP via keyboard-interactive). Fall through to
            // keyboard-interactive when offered and a prompt handler is wired
            // up (issue #800).
            if result.success() {
                return Ok(true);
            }
            match &result {
                AuthResult::Failure {
                    remaining_methods, ..
                } => {
                    if remaining_methods.contains(&MethodKind::KeyboardInteractive) {
                        if let Some(handler) = auth_prompt {
                            return keyboard_interactive_auth(
                                handle,
                                username,
                                host,
                                port,
                                handler,
                                prompt_deadline,
                            )
                            .await;
                        }
                        return Ok(false);
                    }
                    if remaining_methods.is_empty() {
                        return Err(AuthError::MethodUnavailable.into());
                    }
                    Ok(false)
                }
                _ => Ok(false),
            }
        }
    }
}

/// Keeps structured connection errors intact and only flattens low-level
/// transport errors into `ConnectFailed`. This preserves host-key rejection and
/// mismatch details across `client::connect`.
fn preserve_connection_error(
    error: ConnectionError,
    host: &str,
    port: u16,
) -> crate::error::AppError {
    match error {
        err @ (ConnectionError::HostKeyRejected { .. } | ConnectionError::Timeout { .. }) => {
            err.into()
        }
        ConnectionError::Other(source) => match source.downcast::<SecurityError>() {
            Ok(security) => security.into(),
            Err(source) => ConnectionError::ConnectFailed {
                host: host.to_string(),
                port,
                message: source.to_string(),
            }
            .into(),
        },
        error => ConnectionError::ConnectFailed {
            host: host.to_string(),
            port,
            message: error.to_string(),
        }
        .into(),
    }
}

/// Runs a keyboard-interactive authentication round against the server,
/// relaying each `USERAUTH_INFO_REQUEST` to the user-facing prompt handler.
async fn keyboard_interactive_auth(
    handle: &mut Handle<SshClientHandler>,
    username: &str,
    host: &str,
    port: u16,
    auth_prompt: &Arc<dyn AuthPromptHandler>,
    prompt_deadline: &PromptAwareDeadline,
) -> Result<bool, crate::error::AppError> {
    let connect_failed = |err: russh::Error| ConnectionError::ConnectFailed {
        host: host.to_string(),
        port,
        message: err.to_string(),
    };
    let mut response = handle
        .authenticate_keyboard_interactive_start(username, None)
        .await
        .map_err(connect_failed)?;
    loop {
        let prompts = match response {
            KeyboardInteractiveAuthResponse::Success => return Ok(true),
            KeyboardInteractiveAuthResponse::Failure { .. } => {
                // The server rejected the answers; report plain failure.
                return Ok(false);
            }
            KeyboardInteractiveAuthResponse::InfoRequest {
                name,
                instructions,
                prompts,
            } => (name, instructions, prompts),
        };
        let (name, instructions, raw_prompts) = prompts;
        let challenge: Vec<KbdInteractivePrompt> = raw_prompts
            .iter()
            .map(|prompt| KbdInteractivePrompt {
                text: prompt.prompt.clone(),
                echo: prompt.echo,
            })
            .collect();
        let mut answers = {
            let _pause = prompt_deadline.pause();
            auth_prompt.prompt(&name, &instructions, &challenge).await
        };
        if answers.len() != challenge.len() || answers.iter().any(Option::is_none) {
            // Cancelled: abandon the round instead of sending partial answers.
            answers.zeroize();
            return Ok(false);
        }
        // russh owns Vec<String> while sending the round. Move the answers
        // directly rather than retaining an extra plaintext clone. Cancellation
        // above is zeroized here; russh's internal buffers are outside our control.
        let responses = answers
            .into_iter()
            .map(|answer| answer.unwrap_or_default())
            .collect();
        response = handle
            .authenticate_keyboard_interactive_respond(responses)
            .await
            .map_err(connect_failed)?;
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;

    use super::*;

    #[test]
    fn secret_password_zeroizes_when_zeroize_is_called() {
        // This only verifies explicit `zeroize()` delegation. Drop-time wiping
        // is guaranteed structurally by holding `Zeroizing<String>` (and the
        // marker assertions below); byte-level wiping after drop cannot be
        // observed safely in a unit test.
        let mut password = SecretPassword::new("a-much-longer-secret-password-value");
        password.zeroize();
        assert_eq!(password.expose(), "");
    }

    #[test]
    fn secret_types_implement_zeroize_on_drop() {
        fn assert_zeroize_on_drop<T: Zeroize + ZeroizeOnDrop>() {}
        fn assert_zeroizing_inner(_: &zeroize::Zeroizing<String>) {}
        assert_zeroize_on_drop::<SecretPassword>();
        assert_zeroize_on_drop::<AuthType>();
        assert_zeroize_on_drop::<ConnectionProfile>();
        // Fails to compile if the inner representation stops being `Zeroizing`.
        assert_zeroizing_inner(&SecretPassword::new("x").0);
    }

    #[test]
    fn connection_profile_zeroize_wipes_password_and_passphrase() {
        let mut profile = ConnectionProfile::with_password("h", 22, "u", "profile-secret");
        profile.zeroize();
        match &profile.auth {
            AuthType::Password { password } => assert_eq!(password.expose(), ""),
            AuthType::PrivateKey { .. } => panic!("expected password auth"),
        }

        let mut auth = AuthType::PrivateKey {
            key_path: PathBuf::from("/tmp/id"),
            passphrase: Some(SecretPassword::new("passphrase-secret")),
        };
        auth.zeroize();
        if let AuthType::PrivateKey {
            passphrase: Some(passphrase),
            ..
        } = &auth
        {
            assert_eq!(passphrase.expose(), "");
        }
    }

    #[test]
    fn secret_password_from_zeroizing_takes_ownership() {
        let password =
            SecretPassword::from_zeroizing(zeroize::Zeroizing::new("ffi-secret-value".to_string()));
        assert_eq!(password.expose(), "ffi-secret-value");
    }

    #[test]
    fn preserve_connection_error_keeps_host_key_rejection() {
        // Given: a structured host-key rejection from the SSH handler
        let original = ConnectionError::HostKeyRejected {
            host: "example.com".to_string(),
            port: 2222,
        };

        // When: the connect future is flattened for reporting
        let mapped = preserve_connection_error(original, "example.com", 2222);

        // Then: the typed rejection is preserved instead of becoming ConnectFailed
        assert!(matches!(
            mapped,
            crate::error::AppError::Connection(ConnectionError::HostKeyRejected { host, port })
                if host == "example.com" && port == 2222
        ));
    }

    #[test]
    fn preserve_connection_error_keeps_handler_security_errors() {
        for security in [
            SecurityError::HostKeyRejected {
                host: "example.com".into(),
                port: 2222,
            },
            SecurityError::HostKeyMismatch {
                host: "example.com".into(),
                port: 2222,
                expected: "old".into(),
                actual: "new".into(),
            },
        ] {
            let expected = security.to_string();
            let mapped = preserve_connection_error(security.into(), "example.com", 2222);
            assert!(matches!(mapped, crate::error::AppError::Security(_)));
            assert_eq!(mapped.to_string(), expected);
        }
    }

    struct CountingWake(AtomicUsize);

    impl std::task::Wake for CountingWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn prompt_deadline_resume_wakes_timeout_registered_while_paused() {
        let deadline = Arc::new(PromptAwareDeadline::from_secs(60));
        let mut timeout = Box::pin(PromptAwareTimeout::new(
            std::future::pending::<()>(),
            deadline.clone(),
        ));
        let wake_count = Arc::new(CountingWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(wake_count.clone());
        let mut context = std::task::Context::from_waker(&waker);
        let pause = deadline.pause();

        assert!(timeout.as_mut().poll(&mut context).is_pending());
        assert_eq!(wake_count.0.load(Ordering::SeqCst), 0);

        drop(pause);

        assert_eq!(wake_count.0.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn prompt_deadline_resume_keeps_only_remaining_budget() {
        let deadline = Arc::new(PromptAwareDeadline::from_secs(1));
        let future = {
            let deadline = deadline.clone();
            async move {
                {
                    let _pause = deadline.pause();
                    assert!(deadline.current_deadline().is_none());
                    tokio::time::sleep(Duration::from_millis(1200)).await;
                }
                assert!(deadline.current_deadline().is_some());
                tokio::time::sleep(Duration::from_millis(1500)).await;
            }
        };

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            PromptAwareTimeout::new(future, deadline),
        )
        .await;

        assert!(matches!(result, Ok(Err(()))));
    }

    #[tokio::test]
    async fn prompt_deadline_resume_allows_completion_within_remaining_budget() {
        let deadline = Arc::new(PromptAwareDeadline::from_secs(1));
        let future = {
            let deadline = deadline.clone();
            async move {
                {
                    let _pause = deadline.pause();
                    tokio::time::sleep(Duration::from_millis(1200)).await;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        };

        let result = tokio::time::timeout(
            Duration::from_secs(3),
            PromptAwareTimeout::new(future, deadline),
        )
        .await;

        assert!(matches!(result, Ok(Ok(()))));
    }

    #[tokio::test]
    async fn prompt_time_extends_connect_timeout() {
        let deadline = Arc::new(PromptAwareDeadline::from_secs(1));
        let future = {
            let deadline = deadline.clone();
            async move {
                let _pause = deadline.pause();
                tokio::time::sleep(Duration::from_millis(1500)).await;
            }
        };

        let result = tokio::time::timeout(
            Duration::from_secs(3),
            PromptAwareTimeout::new(future, deadline),
        )
        .await;

        assert!(matches!(result, Ok(Ok(()))));
    }

    #[tokio::test]
    async fn prompt_timeout_applies_initial_deadline_without_extension() {
        let deadline = Arc::new(PromptAwareDeadline::from_duration(Duration::from_millis(
            50,
        )));
        let future = tokio::time::sleep(Duration::from_millis(100));

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            PromptAwareTimeout::new(future, deadline),
        )
        .await;

        assert!(matches!(result, Ok(Err(()))));
    }

    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use crate::sftp::test_server::{FailureConfig, TestSftpServer, KEYBOARD_INTERACTIVE_SECRET};

    struct TrustTestHost;

    #[async_trait::async_trait]
    impl HostKeyPrompt for TrustTestHost {
        async fn prompt_unknown_host(&self, _: &str, _: u16, _: &str) -> bool {
            true
        }
    }

    struct DelayedTrustTestHost;

    #[async_trait::async_trait]
    impl HostKeyPrompt for DelayedTrustTestHost {
        async fn prompt_unknown_host(&self, _: &str, _: u16, _: &str) -> bool {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            true
        }
    }

    #[tokio::test]
    async fn connect_excludes_host_key_prompt_time() {
        let server = TestSftpServer::start().await;
        let config = AppConfig {
            connection_timeout_secs: 1,
            known_hosts_path: server.known_hosts_path(),
            merge_openssh_known_hosts_on_connect: false,
            ..AppConfig::default()
        };
        let known_hosts = Arc::new(Mutex::new(
            KnownHostsManager::load(&config.known_hosts_path).unwrap(),
        ));
        let profile =
            ConnectionProfile::with_password("127.0.0.1", server.addr.port(), "test", "test");

        let session = tokio::time::timeout(
            Duration::from_secs(5),
            SshSession::connect(
                profile,
                &config,
                known_hosts,
                Arc::new(DelayedTrustTestHost),
                None,
            ),
        )
        .await
        .expect("connection must finish after the host-key prompt")
        .expect("host-key user input time must not exhaust the connection budget");

        crate::sftp::SftpClient::new(&session)
            .canonicalize_path(".")
            .await
            .unwrap();
    }

    struct DelayedMismatchTrustTestHost;

    #[async_trait::async_trait]
    impl HostKeyPrompt for DelayedMismatchTrustTestHost {
        async fn prompt_unknown_host(&self, _: &str, _: u16, _: &str) -> bool {
            false
        }

        async fn prompt_mismatch_host(&self, _: &str, _: u16, _: &str, _: &str) -> bool {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            true
        }
    }

    #[tokio::test]
    async fn host_key_mismatch_prompt_time_is_excluded_from_deadline() {
        let mut rng = rand::rng();
        let expected_key =
            russh::keys::PrivateKey::random(&mut rng, russh::keys::ssh_key::Algorithm::Ed25519)
                .unwrap()
                .public_key()
                .clone();
        let actual_key =
            russh::keys::PrivateKey::random(&mut rng, russh::keys::ssh_key::Algorithm::Ed25519)
                .unwrap()
                .public_key()
                .clone();
        let directory = tempfile::tempdir().unwrap();
        let known_hosts_path = directory.path().join("known_hosts.json");
        let mut manager = KnownHostsManager::load(&known_hosts_path).unwrap();
        manager
            .accept_host_key("example.com", 22, &expected_key)
            .unwrap();
        let known_hosts = Arc::new(Mutex::new(manager));
        let deadline = Arc::new(PromptAwareDeadline::from_secs(1));
        let mut handler = SshClientHandler {
            host: "example.com".to_string(),
            port: 22,
            known_hosts: known_hosts.clone(),
            prompt: Arc::new(DelayedMismatchTrustTestHost),
            prompt_deadline: deadline.clone(),
            known_hosts_strict_mode: false,
        };
        let server_key = russh::keys::PublicKeyOrCertificate::from(actual_key.clone());
        let check =
            <SshClientHandler as client::Handler>::check_server_key(&mut handler, &server_key);

        let result = tokio::time::timeout(
            Duration::from_secs(4),
            PromptAwareTimeout::new(check, deadline),
        )
        .await;

        assert!(matches!(result, Ok(Ok(Ok(true)))));
        assert!(matches!(
            known_hosts
                .lock()
                .await
                .check_host_key("example.com", 22, &actual_key, false),
            HostKeyCheckResult::Trust
        ));
    }

    #[tokio::test]
    async fn rsa_host_key_handshake_and_sftp_session_succeed() {
        // Regression coverage for the rsa crate upgrade: the client must
        // negotiate and verify an RSA host-key signature before reaching SFTP.
        let server = TestSftpServer::start_with_host_key_algorithm(ssh_key::Algorithm::Rsa {
            hash: Some(ssh_key::HashAlg::Sha256),
        })
        .await;
        let session = server.connect_session().await;

        let canonical = crate::sftp::SftpClient::new(&session)
            .canonicalize_path(".")
            .await
            .expect("SFTP operation must succeed after the RSA host-key handshake");
        assert!(!canonical.is_empty());
    }

    #[tokio::test]
    async fn rsa_private_key_authentication_uses_sha2_and_succeeds() {
        // Regression coverage for user authentication: russh verifies the
        // signature before invoking `auth_publickey`, so success proves that
        // key ownership verification completed through the updated rsa stack.
        let server = TestSftpServer::start().await;
        let keypair = ssh_key::private::RsaKeypair::random(&mut rand::rng(), 2048)
            .expect("RSA test key generation must succeed");
        let private_key = ssh_key::PrivateKey::from(keypair);
        let pem = private_key
            .to_openssh(ssh_key::LineEnding::LF)
            .expect("RSA test key must encode");
        let key_dir = tempfile::tempdir().unwrap();
        let key_path = key_dir.path().join("id_rsa");
        std::fs::write(&key_path, pem.as_str()).unwrap();
        let profile = ConnectionProfile {
            host: "127.0.0.1".to_string(),
            port: server.addr.port(),
            username: "test".to_string(),
            auth: AuthType::PrivateKey {
                key_path,
                passphrase: None,
            },
        };

        let session = server
            .connect_session_with_profile(profile)
            .await
            .expect("RSA private-key authentication must succeed");
        crate::sftp::SftpClient::new(&session)
            .canonicalize_path(".")
            .await
            .expect("SFTP operation must succeed after RSA public-key auth");

        let algorithms = server.failures.publickey_algorithms.lock().unwrap().clone();
        assert_eq!(algorithms.len(), 1);
        assert!(
            matches!(algorithms[0].as_str(), "rsa-sha2-256" | "rsa-sha2-512"),
            "RSA auth must use a SHA-2 signature, got {algorithms:?}"
        );
    }

    fn test_host_certificate() -> ssh_key::Certificate {
        let mut rng = rand::rng();
        let ca_key = ssh_key::PrivateKey::random(&mut rng, ssh_key::Algorithm::Ed25519).unwrap();
        let subject_key =
            ssh_key::PrivateKey::random(&mut rng, ssh_key::Algorithm::Ed25519).unwrap();
        let mut builder = ssh_key::certificate::Builder::new_with_random_nonce(
            &mut rng,
            subject_key.public_key(),
            1,
            u64::MAX,
        )
        .unwrap();
        builder
            .cert_type(ssh_key::certificate::CertType::Host)
            .unwrap();
        builder.valid_principal("example.com").unwrap();
        builder.sign(&ca_key).unwrap()
    }

    #[tokio::test]
    async fn host_certificates_are_rejected_without_raw_key_fallback() {
        let directory = tempfile::tempdir().unwrap();
        let known_hosts_path = directory.path().join("known_hosts.json");
        let certificate = test_host_certificate();
        let embedded_key = ssh_key::PublicKey::new(certificate.public_key().clone(), "");
        let mut manager = KnownHostsManager::load(&known_hosts_path).unwrap();
        manager
            .accept_host_key("example.com", 22, &embedded_key)
            .unwrap();
        let known_hosts = Arc::new(Mutex::new(manager));
        let mut handler = SshClientHandler {
            host: "example.com".to_string(),
            port: 22,
            known_hosts,
            // The embedded raw key is already trusted and this prompt accepts
            // unknown keys, so any certificate-to-raw-key fallback would pass.
            prompt: Arc::new(TrustTestHost),
            prompt_deadline: Arc::new(PromptAwareDeadline::from_secs(1)),
            known_hosts_strict_mode: false,
        };
        let certificate = russh::keys::PublicKeyOrCertificate::Certificate(certificate);

        let result =
            <SshClientHandler as client::Handler>::check_server_key(&mut handler, &certificate)
                .await;

        assert!(
            matches!(
                result,
                Err(ConnectionError::HostKeyRejected { ref host, port })
                    if host == "example.com" && port == 22
            ),
            "certificate must be rejected instead of trusting its embedded key: {result:?}"
        );
    }

    // Leave room for the test server's one-second rejection delays for both
    // the initial password and a wrong keyboard-interactive answer.
    const AUTH_PROMPT_TEST_TIMEOUT_SECS: u64 = 3;

    struct DelayedAuthPrompt {
        answers: Vec<Option<String>>,
        called: AtomicBool,
    }

    impl DelayedAuthPrompt {
        fn new(answer: Option<&str>) -> Self {
            Self {
                answers: vec![answer.map(str::to_owned)],
                called: AtomicBool::new(false),
            }
        }
    }

    #[async_trait::async_trait]
    impl AuthPromptHandler for DelayedAuthPrompt {
        async fn prompt(
            &self,
            _name: &str,
            _instructions: &str,
            prompts: &[KbdInteractivePrompt],
        ) -> Vec<Option<String>> {
            assert_eq!(prompts.len(), 1);
            self.called.store(true, Ordering::SeqCst);
            // The asynchronous wait alone exceeds the entire post-handshake
            // timeout, so success proves prompt time is excluded.
            tokio::time::sleep(Duration::from_secs(AUTH_PROMPT_TEST_TIMEOUT_SECS + 1)).await;
            self.answers.clone()
        }
    }

    async fn connect_with_delayed_auth_prompt(
        server: &TestSftpServer,
        prompt: Arc<DelayedAuthPrompt>,
    ) -> Result<SshSession, crate::error::AppError> {
        server
            .failures
            .require_keyboard_interactive
            .store(true, Ordering::SeqCst);
        *server.failures.keyboard_interactive_secret.lock().unwrap() =
            KEYBOARD_INTERACTIVE_SECRET.to_string();
        let config = AppConfig {
            connection_timeout_secs: AUTH_PROMPT_TEST_TIMEOUT_SECS,
            known_hosts_path: server.known_hosts_path(),
            merge_openssh_known_hosts_on_connect: false,
            ..AppConfig::default()
        };
        let known_hosts = Arc::new(Mutex::new(
            KnownHostsManager::load(&config.known_hosts_path).unwrap(),
        ));
        let profile =
            ConnectionProfile::with_password("127.0.0.1", server.addr.port(), "test", "wrong");
        SshSession::connect(
            profile,
            &config,
            known_hosts,
            Arc::new(TrustTestHost),
            Some(prompt),
        )
        .await
    }

    #[tokio::test]
    async fn connect_excludes_keyboard_interactive_prompt_time() {
        let server = TestSftpServer::start().await;
        let prompt = Arc::new(DelayedAuthPrompt::new(Some(KEYBOARD_INTERACTIVE_SECRET)));
        let session = tokio::time::timeout(
            Duration::from_secs(12),
            connect_with_delayed_auth_prompt(&server, prompt.clone()),
        )
        .await
        .expect("connection must finish after the prompt")
        .expect("user input time must not exhaust the connection budget");
        assert!(prompt.called.load(Ordering::SeqCst));
        // The adjusted deadline must also reach channel open, subsystem request
        // and SFTP INIT, not just the authentication response.
        crate::sftp::SftpClient::new(&session)
            .canonicalize_path(".")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn slow_keyboard_interactive_cancellation_and_wrong_answer_remain_auth_failures() {
        for answer in [None, Some("wrong-answer")] {
            let server = TestSftpServer::start().await;
            let prompt = Arc::new(DelayedAuthPrompt::new(answer));
            let result = tokio::time::timeout(
                Duration::from_secs(12),
                connect_with_delayed_auth_prompt(&server, prompt.clone()),
            )
            .await
            .expect("failed authentication must finish after the prompt");
            assert!(prompt.called.load(Ordering::SeqCst));
            assert!(matches!(
                result,
                Err(crate::error::AppError::Auth(AuthError::Failed { .. }))
            ));
        }
    }

    async fn assert_stalled_phase_after_auth_prompt_times_out(
        select_flag: fn(&FailureConfig) -> &AtomicBool,
    ) {
        let server = TestSftpServer::start().await;
        select_flag(&server.failures).store(true, Ordering::SeqCst);
        let prompt = Arc::new(DelayedAuthPrompt::new(Some(KEYBOARD_INTERACTIVE_SECRET)));
        let (result, ()) = tokio::time::timeout(Duration::from_secs(12), async {
            tokio::join!(
                connect_with_delayed_auth_prompt(&server, prompt.clone()),
                server.failures.connection_phase_started.notified()
            )
        })
        .await
        .expect("server wait must stay bounded after a slow prompt");
        assert!(prompt.called.load(Ordering::SeqCst));
        // Waiting for the server's notification prevents an earlier timeout
        // (before the answers or SFTP INIT arrive) from passing this test.
        assert!(matches!(
            result,
            Err(crate::error::AppError::Connection(ConnectionError::Timeout { timeout_secs }))
                if timeout_secs == AUTH_PROMPT_TEST_TIMEOUT_SECS
        ));
    }

    #[tokio::test]
    async fn connect_times_out_when_keyboard_interactive_response_stalls() {
        assert_stalled_phase_after_auth_prompt_times_out(|failures| {
            &failures.hang_keyboard_interactive_response
        })
        .await;
    }

    #[tokio::test]
    async fn connect_times_out_when_sftp_init_stalls_after_auth_prompt() {
        assert_stalled_phase_after_auth_prompt_times_out(|failures| &failures.hang_sftp_init).await;
    }

    async fn assert_stalled_phase_times_out(
        stage: &str,
        select_flag: fn(&FailureConfig) -> &AtomicBool,
    ) {
        let server = TestSftpServer::start().await;
        select_flag(&server.failures).store(true, Ordering::SeqCst);
        let directory = tempfile::tempdir().unwrap();
        let config = AppConfig {
            connection_timeout_secs: 1,
            known_hosts_path: directory.path().join("known_hosts.json"),
            merge_openssh_known_hosts_on_connect: false,
            ..AppConfig::default()
        };
        let known_hosts = Arc::new(Mutex::new(
            KnownHostsManager::load(&config.known_hosts_path).unwrap(),
        ));
        let profile =
            ConnectionProfile::with_password("127.0.0.1", server.addr.port(), "test", "test");
        let connection =
            SshSession::connect(profile, &config, known_hosts, Arc::new(TrustTestHost), None);
        // The server must reach the selected phase; a handshake timeout alone
        // must not make this regression test pass.
        let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(
                connection,
                server.failures.connection_phase_started.notified()
            )
        })
        .await
        .unwrap_or_else(|_| panic!("stalled {stage} exceeded the configured timeout"));
        assert!(
            matches!(
                result,
                Err(crate::error::AppError::Connection(
                    ConnectionError::Timeout { timeout_secs: 1 }
                ))
            ),
            "stalled {stage} must return a connection timeout"
        );
    }

    #[tokio::test]
    async fn connect_times_out_when_authentication_stalls() {
        assert_stalled_phase_times_out("authentication", |failures| &failures.hang_auth).await;
    }

    #[tokio::test]
    async fn connect_times_out_when_channel_open_stalls() {
        assert_stalled_phase_times_out("channel open", |failures| &failures.hang_channel_open)
            .await;
    }

    #[tokio::test]
    async fn connect_times_out_when_subsystem_request_stalls() {
        assert_stalled_phase_times_out("subsystem request", |failures| {
            &failures.hang_subsystem_request
        })
        .await;
    }

    #[tokio::test]
    async fn connect_times_out_when_sftp_init_stalls() {
        assert_stalled_phase_times_out("SFTP INIT", |failures| &failures.hang_sftp_init).await;
    }
}
