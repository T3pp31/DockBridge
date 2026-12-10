use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use dockbridge_core::{
    expand_tilde, inspect_private_key_algorithm, AuthType, ConnectionProfile, PrivateKeyAlgorithm,
    SecretPassword,
};

use crate::password;

#[cfg(feature = "disable-cli-password")]
const AFTER_HELP: &str = "\
Authentication:\n  \
Use --password-stdin for scripts, CI, and production, or authenticate with a\n  \
private key via --identity (add --passphrase-stdin for an encrypted key).\n  \
Examples:\n  \
  printf '%s\\n' \"$PASSWORD\" | dockbridge list --host HOST --user USER --password-stdin\n\n\
  dockbridge list --host HOST --user USER --identity ~/.ssh/id_ed25519\n\n\
Host key verification (--host-key-policy):\n  \
  ask         prompt on /dev/tty when a key is unknown or changed (default)\n  \
  accept-new  trust unknown keys automatically, still reject changed keys\n  \
  strict      only trust keys already present in the known-hosts store\n\n\
Exit codes:\n  \
  0  success\n  \
  1  other error\n  \
  2  usage or configuration error\n  \
  3  host key verification failed\n  \
  4  authentication failed\n  \
  5  transfer failed\n  \
  6  transfer cancelled";

#[cfg(not(feature = "disable-cli-password"))]
const AFTER_HELP: &str = "\
Authentication:\n  \
Prefer --password-stdin for scripts, CI, and production, or authenticate with\n  \
a private key via --identity (add --passphrase-stdin for an encrypted key).\n  \
Examples:\n  \
  printf '%s\\n' \"$PASSWORD\" | dockbridge list --host HOST --user USER --password-stdin\n  \
  dockbridge list --host HOST --user USER --identity ~/.ssh/id_ed25519\n\n  \
--password is for local development and testing only. Passwords passed on the \
command line may appear in argv, shell history, and process listings (CWE-214).\n\n\
Host key verification (--host-key-policy):\n  \
  ask         prompt on /dev/tty when a key is unknown or changed (default)\n  \
  accept-new  trust unknown keys automatically, still reject changed keys\n  \
  strict      only trust keys already present in the known-hosts store\n\n\
Exit codes:\n  \
  0  success\n  \
  1  other error\n  \
  2  usage or configuration error\n  \
  3  host key verification failed\n  \
  4  authentication failed\n  \
  5  transfer failed\n  \
  6  transfer cancelled";

#[derive(Parser, Debug)]
#[command(
    name = "dockbridge",
    version = env!("CARGO_PKG_VERSION"),
    about = "DockBridge SFTP CLI",
    after_help = AFTER_HELP
)]
pub(crate) struct Cli {
    /// Path to TOML config file. When omitted, DockBridge searches
    /// `$DOCKBRIDGE_CONFIG`, `$XDG_CONFIG_HOME/dockbridge/config.toml`, and
    /// `~/.dockbridge/config.toml` before falling back to the built-in defaults.
    #[arg(long)]
    pub(crate) config: Option<PathBuf>,

    #[command(subcommand)]
    pub(crate) command: Commands,
}

#[derive(Subcommand, Debug)]
pub(crate) enum Commands {
    /// List a remote directory.
    List {
        #[command(flatten)]
        connection: ConnectionArgs,
        #[arg(long, default_value = ".")]
        path: String,
        /// Output format for the listing.
        #[arg(long, value_enum, default_value = "text")]
        output: OutputFormat,
    },
    /// Upload a local file (or directory tree with --recursive) to a remote path.
    Upload {
        #[command(flatten)]
        connection: ConnectionArgs,
        #[arg(long)]
        local: PathBuf,
        /// For a single file upload this is the destination path; with
        /// --recursive it is the destination directory the file/directory tree
        /// is uploaded into.
        #[arg(long)]
        remote: String,
        /// Upload a directory tree; --remote is treated as a destination directory.
        #[arg(long)]
        recursive: bool,
    },
    /// Download a remote file (or directory tree with --recursive) to a local path.
    Download {
        #[command(flatten)]
        connection: ConnectionArgs,
        #[arg(long)]
        remote: String,
        /// For a single file download this is the destination path; with
        /// --recursive it is the local directory the remote file/directory tree
        /// is downloaded into.
        #[arg(long)]
        local: PathBuf,
        /// Download a directory tree; --local is treated as a destination directory.
        #[arg(long)]
        recursive: bool,
    },
    /// Delete a remote file.
    Delete {
        #[command(flatten)]
        connection: ConnectionArgs,
        #[arg(long)]
        remote: String,
    },
    /// Rename a remote file or directory.
    Rename {
        #[command(flatten)]
        connection: ConnectionArgs,
        #[arg(long)]
        from: String,
        #[arg(long)]
        to: String,
    },
    /// Create a remote directory.
    Mkdir {
        #[command(flatten)]
        connection: ConnectionArgs,
        #[arg(long)]
        remote: String,
    },
    /// Print the SFTP session's initial (home) remote directory.
    Pwd {
        #[command(flatten)]
        connection: ConnectionArgs,
    },
}

#[derive(Args, Debug, Clone)]
pub(crate) struct ConnectionArgs {
    #[arg(long)]
    host: String,
    #[arg(long, default_value_t = 22)]
    port: u16,
    #[arg(long)]
    user: String,
    /// Password for local development and testing only (insecure: visible in argv, history, and ps).
    #[cfg(not(feature = "disable-cli-password"))]
    #[arg(long, conflicts_with_all = ["identity", "password_stdin"])]
    password: Option<String>,
    /// Read password from standard input (recommended for scripts, CI, and production).
    #[arg(long, conflicts_with_all = ["identity", "passphrase_stdin"])]
    password_stdin: bool,
    /// Authenticate with a private key file. `~` is expanded to the home directory.
    #[arg(short = 'i', long)]
    identity: Option<PathBuf>,
    /// Read the private key passphrase from standard input instead of prompting.
    #[arg(long, requires = "identity")]
    passphrase_stdin: bool,
    /// How to handle an unknown or changed host key.
    #[arg(long, value_enum, default_value = "ask")]
    pub(crate) host_key_policy: HostKeyPolicy,
}

impl ConnectionArgs {
    pub(crate) fn into_profile(self) -> anyhow::Result<ConnectionProfile> {
        if let Some(key_path) = self.identity {
            // --identity conflicts with --password-stdin / --passphrase-stdin
            // are already enforced declaratively by clap (conflicts_with_all).
            // Read the passphrase first so encrypted keys can be inspected and,
            // later, unlocked by the core authenticator.
            let passphrase = password::resolve_passphrase(self.passphrase_stdin)?
                .map(|value| SecretPassword::new(value.as_str()));
            let key_path = expand_tilde(&key_path)?;
            let algorithm =
                inspect_private_key_algorithm(&key_path, passphrase.as_ref().map(|p| p.expose()))?;
            if !is_supported_key_algorithm(&algorithm) {
                anyhow::bail!(
                    "private key at '{}' uses unsupported algorithm {:?}; \
                     supported algorithms are ed25519, ec (ecdsa), and rsa",
                    key_path.display(),
                    algorithm
                );
            }
            return Ok(ConnectionProfile {
                host: self.host,
                port: self.port,
                username: self.user,
                auth: AuthType::PrivateKey {
                    key_path,
                    passphrase,
                },
            });
        }

        let password = password::resolve_password(
            #[cfg(not(feature = "disable-cli-password"))]
            self.password,
            self.password_stdin,
        )?;
        Ok(ConnectionProfile {
            host: self.host,
            port: self.port,
            username: self.user,
            auth: AuthType::Password {
                password: SecretPassword::new(password.as_str()),
            },
        })
    }
}

/// How to handle host keys that are not already trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum HostKeyPolicy {
    /// Prompt on the controlling terminal (/dev/tty); fall back to strict when unavailable.
    Ask,
    /// Trust unknown keys automatically; still reject changed keys.
    AcceptNew,
    /// Only trust keys already present in the known-hosts store.
    Strict,
}

/// Output format for `list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum OutputFormat {
    Text,
    Json,
}

/// Whether the CLI supports authenticating with a key algorithm. Keys outside
/// this allow-list are rejected with a clear error before any network I/O.
fn is_supported_key_algorithm(algorithm: &PrivateKeyAlgorithm) -> bool {
    use PrivateKeyAlgorithm::{Ecdsa, Ed25519, Rsa};
    matches!(algorithm, Ed25519 | Ecdsa | Rsa)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_key_policy_variants_round_trip() {
        use clap::ValueEnum;
        for (text, expected) in [
            ("ask", HostKeyPolicy::Ask),
            ("accept-new", HostKeyPolicy::AcceptNew),
            ("strict", HostKeyPolicy::Strict),
        ] {
            assert_eq!(HostKeyPolicy::from_str(text, true).ok(), Some(expected));
        }
        assert!(HostKeyPolicy::from_str("bogus", true).is_err());
    }

    #[test]
    fn supported_key_algorithms_are_accepted() {
        assert!(is_supported_key_algorithm(&PrivateKeyAlgorithm::Ed25519));
        assert!(is_supported_key_algorithm(&PrivateKeyAlgorithm::Ecdsa));
        assert!(is_supported_key_algorithm(&PrivateKeyAlgorithm::Rsa));
    }

    #[test]
    fn unknown_key_algorithms_are_rejected() {
        assert!(!is_supported_key_algorithm(&PrivateKeyAlgorithm::Other(
            "dss".to_string()
        )));
    }
}
