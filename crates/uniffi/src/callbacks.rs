use std::sync::Arc;

use dockbridge_core::{AuthPromptHandler, HostKeyPrompt};

use crate::records::HostKeyChallenge;

/// Callback invoked when a host key is not yet trusted.
///
/// Keep `uniffi::export` outside `async_trait`: UniFFI must first record the
/// async foreign-callback signature, then `async_trait` makes the Rust trait
/// object-safe for the adapter below.
#[uniffi::export(callback_interface)]
#[async_trait::async_trait]
pub trait HostKeyHandler: Send + Sync {
    async fn prompt_unknown_host(&self, challenge: HostKeyChallenge) -> bool;
}

/// Callback invoked when an active SSH/SFTP session is lost.
///
/// Implementations must not call blocking `DockBridgeClient` methods from this
/// callback: async export paths may invoke it on a Tokio runtime thread.
/// Dispatch UI updates or follow-up work asynchronously instead.
#[uniffi::export(callback_interface)]
pub trait ConnectionEventHandler: Send + Sync {
    fn on_session_disconnected(&self, session_id: u64, reason: String);
}

/// One challenge prompt from a keyboard-interactive round.
#[derive(uniffi::Record)]
pub struct KbdInteractivePromptRecord {
    pub text: String,
    pub echo: bool,
}

/// Callback invoked when the server requests keyboard-interactive input
/// (PAM/2FA challenges). Returns one answer per prompt; `None` cancels.
///
/// The attribute order follows `HostKeyHandler` so UniFFI exports an async
/// foreign callback while the Rust trait remains object-safe.
#[uniffi::export(callback_interface)]
#[async_trait::async_trait]
pub trait KeyboardInteractivePromptHandler: Send + Sync {
    async fn prompt(
        &self,
        name: String,
        instructions: String,
        prompts: Vec<KbdInteractivePromptRecord>,
    ) -> Vec<Option<String>>;
}

pub(crate) struct UniffiAuthPrompt {
    pub(crate) handler: Arc<dyn KeyboardInteractivePromptHandler>,
}

#[async_trait::async_trait]
impl AuthPromptHandler for UniffiAuthPrompt {
    async fn prompt(
        &self,
        name: &str,
        instructions: &str,
        prompts: &[dockbridge_core::KbdInteractivePrompt],
    ) -> Vec<Option<String>> {
        self.handler
            .prompt(
                name.to_string(),
                instructions.to_string(),
                prompts
                    .iter()
                    .map(|prompt| KbdInteractivePromptRecord {
                        text: prompt.text.clone(),
                        echo: prompt.echo,
                    })
                    .collect(),
            )
            .await
    }
}

pub(crate) struct UniffiHostKeyPrompt {
    pub(crate) handler: Arc<dyn HostKeyHandler>,
}

#[async_trait::async_trait]
impl HostKeyPrompt for UniffiHostKeyPrompt {
    async fn prompt_unknown_host(&self, host: &str, port: u16, fingerprint_sha256: &str) -> bool {
        self.handler
            .prompt_unknown_host(HostKeyChallenge {
                host: host.to_string(),
                port,
                fingerprint_sha256: fingerprint_sha256.to_string(),
                expected_fingerprint_sha256: None,
            })
            .await
    }

    async fn prompt_mismatch_host(
        &self,
        host: &str,
        port: u16,
        expected_fingerprint_sha256: &str,
        actual_fingerprint_sha256: &str,
    ) -> bool {
        self.handler
            .prompt_unknown_host(HostKeyChallenge {
                host: host.to_string(),
                port,
                fingerprint_sha256: actual_fingerprint_sha256.to_string(),
                expected_fingerprint_sha256: Some(expected_fingerprint_sha256.to_string()),
            })
            .await
    }
}
