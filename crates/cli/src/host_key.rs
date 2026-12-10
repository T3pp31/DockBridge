use std::io::{BufRead, Write};

use dockbridge_core::HostKeyPrompt;

use crate::args::HostKeyPolicy;
use crate::output::terminal_safe_text;

pub(crate) struct CliHostKeyPrompt {
    pub(crate) policy: HostKeyPolicy,
}

impl CliHostKeyPrompt {
    fn print_message(&self, text: &str) {
        // `host` comes from the server or the connection arguments; keep a
        // crafted name from emitting terminal control sequences (issue #1355).
        let text = host_key_prompt_text(text);
        if self.policy == HostKeyPolicy::Ask {
            print_to_tty_or_stderr(&text);
        } else {
            eprintln!("{text}");
        }
    }
}

#[async_trait::async_trait]
impl HostKeyPrompt for CliHostKeyPrompt {
    async fn prompt_unknown_host(&self, host: &str, port: u16, fingerprint_sha256: &str) -> bool {
        self.print_message(&format!(
            "The authenticity of host '{host}:{port}' can't be established."
        ));
        self.print_message(&format!("Host key fingerprint is {fingerprint_sha256}."));
        match self.policy {
            HostKeyPolicy::AcceptNew => true,
            HostKeyPolicy::Strict => {
                self.print_message("Host key verification failed (--host-key-policy strict).");
                false
            }
            HostKeyPolicy::Ask => {
                prompt_yes_no_tty_async("Are you sure you want to continue connecting (yes/no)? ")
                    .await
            }
        }
    }

    async fn prompt_mismatch_host(
        &self,
        host: &str,
        port: u16,
        expected_fingerprint_sha256: &str,
        actual_fingerprint_sha256: &str,
    ) -> bool {
        self.print_message("@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@");
        self.print_message("@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @");
        self.print_message("@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@");
        self.print_message(&format!("Host key for '{host}:{port}' has changed."));
        self.print_message(&format!(
            "Expected fingerprint: {expected_fingerprint_sha256}"
        ));
        self.print_message(&format!(
            "Received fingerprint: {actual_fingerprint_sha256}"
        ));
        match self.policy {
            HostKeyPolicy::Ask => {
                prompt_yes_no_tty_async("Are you sure you want to continue connecting (yes/no)? ")
                    .await
            }
            HostKeyPolicy::AcceptNew | HostKeyPolicy::Strict => {
                self.print_message(&format!(
                    "Host key verification failed (--host-key-policy {}).",
                    match self.policy {
                        HostKeyPolicy::AcceptNew => "accept-new",
                        HostKeyPolicy::Strict => "strict",
                        HostKeyPolicy::Ask => unreachable!(),
                    }
                ));
                false
            }
        }
    }
}

/// Runs the blocking terminal prompt on Tokio's blocking thread pool so the
/// async connection driver can continue polling other tasks.
async fn prompt_yes_no_tty_async(prompt: &str) -> bool {
    let prompt = prompt.to_string();
    match tokio::task::spawn_blocking(move || prompt_yes_no_tty(&prompt)).await {
        Ok(answer) => answer,
        Err(error) => {
            eprintln!("Host key prompt worker failed; rejecting host key: {error}");
            false
        }
    }
}

/// Renders a host-key prompt line for the terminal, escaping control
/// sequences from server- or argument-derived values (issue #1355).
fn host_key_prompt_text(text: &str) -> String {
    terminal_safe_text(text)
}

/// Writes prompt text to the controlling terminal when available, falling
/// back to stderr so redirected diagnostics never hide an interactive prompt
/// (issue #648).
fn print_to_tty_or_stderr(text: &str) {
    if let Ok(mut tty) = std::fs::OpenOptions::new().write(true).open("/dev/tty") {
        if writeln!(tty, "{text}").is_ok() {
            let _ = tty.flush();
            return;
        }
    }
    eprintln!("{text}");
    let _ = std::io::stderr().flush();
}

/// Prompts on the controlling terminal so that `--password-stdin` /
/// `--passphrase-stdin` strictly own stdin. Falls back to rejecting the host
/// key (strict behavior) when no controlling terminal is available.
fn prompt_yes_no_tty(prompt: &str) -> bool {
    let mut tty = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
    {
        Ok(tty) => tty,
        Err(err) => {
            // /dev/tty open can fail for reasons other than "no tty"
            // (permissions, missing device node); surface the OS error so the
            // cause is actionable rather than a misleading blanket message.
            eprintln!(
                "cannot open controlling terminal (/dev/tty): {err}; refusing to accept host key"
            );
            return false;
        }
    };
    if let Err(err) = tty.write_all(prompt.as_bytes()).and_then(|_| tty.flush()) {
        eprintln!("cannot write host key prompt to controlling terminal: {err}; refusing to accept host key");
        return false;
    }

    let mut input = String::new();
    let mut reader = std::io::BufReader::new(&mut tty);
    if reader.read_line(&mut input).is_err() {
        return false;
    }

    input.trim().eq_ignore_ascii_case("yes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_key_prompt_text_escapes_crafted_host() {
        // Given: a host name carrying an ANSI clear-screen sequence
        // When: rendering a host-key prompt line
        // Then: the escape is shown as visible text
        let rendered = host_key_prompt_text("Host key for 'evil\u{1b}[2Jhost:22' has changed.");
        assert!(rendered.contains("evil\\u{001b}[2Jhost"), "got {rendered}");
        assert!(!rendered.contains('\u{1b}'), "got {rendered}");
    }
}
