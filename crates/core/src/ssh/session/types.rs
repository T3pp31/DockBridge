use std::path::PathBuf;

use zeroize::{Zeroize, ZeroizeOnDrop};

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

#[cfg(test)]
mod tests {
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
}
