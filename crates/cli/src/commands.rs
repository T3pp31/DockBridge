use std::sync::Arc;

use dockbridge_core::{
    AppConfig, AppError, KnownHostsManager, SftpClient, SshSession, TransferError, TransferManager,
};
use tokio::sync::Mutex;

use crate::args::{Cli, Commands, ConnectionArgs, OutputFormat};
use crate::config::load_config;
use crate::host_key::CliHostKeyPrompt;
use crate::output::{format_pwd_output, print_json_listing, terminal_safe_text};

pub(crate) async fn execute(cli: Cli) -> anyhow::Result<()> {
    let config = load_config(cli.config.as_deref())?;
    let known_hosts = Arc::new(Mutex::new(KnownHostsManager::load(
        config.known_hosts_path(),
    )?));

    match cli.command {
        Commands::List {
            connection,
            path,
            output,
        } => {
            let session = connect(&connection, &config, known_hosts).await?;

            let client = SftpClient::new(&session);
            let entries = client.list_directory(&path).await?;
            match output {
                OutputFormat::Text => {
                    for entry in entries {
                        let kind = if entry.is_directory { "dir" } else { "file" };
                        println!(
                            "{kind}\t{}\t{}",
                            entry.size,
                            terminal_safe_text(&entry.path)
                        );
                    }
                }
                OutputFormat::Json => print_json_listing(entries)?,
            }
        }
        Commands::Upload {
            connection,
            local,
            remote,
            recursive,
        } => {
            let session = connect(&connection, &config, known_hosts).await?;

            let manager = TransferManager::new(&config);
            if recursive {
                // With --recursive the remote argument is a DESTINATION
                // DIRECTORY. Reject it early if it points at an existing file
                // so we never treat a file path as a directory (silent data
                // loss / confusing rename).
                reject_remote_file_destination(&session, &remote).await?;
                let (tasks, batch) = manager
                    .enqueue_upload_entry(&session, &local, &remote)
                    .await?;
                println!(
                    "upload batch completed: {}/{} succeeded, {} failed, {} skipped",
                    batch.succeeded,
                    tasks.len(),
                    batch.failed,
                    batch.skipped
                );
                if batch.failed > 0 {
                    return Err(anyhow::anyhow!(AppError::Transfer(
                        TransferError::RetriesExhausted {
                            attempts: batch.failed as u32,
                            message: format!("{} failed upload entries", batch.failed),
                        }
                    )));
                }
            } else {
                let task = manager.enqueue_upload(&session, &local, remote).await?;
                println!("upload completed (task #{})", task.id);
            }
        }
        Commands::Download {
            connection,
            remote,
            local,
            recursive,
        } => {
            let session = connect(&connection, &config, known_hosts).await?;

            let manager = TransferManager::new(&config);
            if recursive {
                // With --recursive the local argument is a DESTINATION
                // DIRECTORY. Reject an existing regular file up front so we
                // never try to treat a file as a directory.
                if local.exists() && local.is_file() {
                    anyhow::bail!(
                        "--recursive destination '{}' is an existing file; it must be a directory",
                        local.display()
                    );
                }
                let (tasks, batch) = manager
                    .enqueue_download_entry(&session, &remote, &local)
                    .await?;
                println!(
                    "download batch completed: {}/{} succeeded, {} failed, {} skipped",
                    batch.succeeded,
                    tasks.len(),
                    batch.failed,
                    batch.skipped
                );
                if batch.failed > 0 {
                    return Err(anyhow::anyhow!(AppError::Transfer(
                        TransferError::RetriesExhausted {
                            attempts: batch.failed as u32,
                            message: format!("{} failed download entries", batch.failed),
                        }
                    )));
                }
            } else {
                let task = manager.enqueue_download(&session, remote, &local).await?;
                println!("download completed (task #{})", task.id);
            }
        }
        Commands::Delete { connection, remote } => {
            let session = connect(&connection, &config, known_hosts).await?;

            SftpClient::new(&session).delete(&remote).await?;
            println!("deleted {remote}");
        }
        Commands::Rename {
            connection,
            from,
            to,
        } => {
            let session = connect(&connection, &config, known_hosts).await?;

            SftpClient::new(&session).rename(&from, &to).await?;
            println!("renamed {from} -> {to}");
        }
        Commands::Mkdir { connection, remote } => {
            let session = connect(&connection, &config, known_hosts).await?;

            SftpClient::new(&session).create_directory(&remote).await?;
            println!("created directory {remote}");
        }
        Commands::Pwd { connection } => {
            let session = connect(&connection, &config, known_hosts).await?;

            let directory = SftpClient::new(&session).initial_directory().await?;
            println!("{}", format_pwd_output(&directory));
        }
    }

    Ok(())
}

async fn connect(
    connection: &ConnectionArgs,
    config: &AppConfig,
    known_hosts: Arc<Mutex<KnownHostsManager>>,
) -> anyhow::Result<SshSession> {
    let profile = connection.clone().into_profile()?;
    let prompt = Arc::new(CliHostKeyPrompt {
        policy: connection.host_key_policy,
    });
    SshSession::connect(profile, config, known_hosts, prompt, None)
        .await
        .map_err(Into::into)
}

/// Rejects a remote destination that is an existing *file* when the caller is
/// about to treat it as a directory (recursive upload). A `SSH_FX_NO_SUCH_FILE`
/// (or an empty parent) is fine — the directory will be created.
///
/// Fails the whole command loudly rather than silently misinterpreting a file
/// path as a directory (which could place files in an unexpected location or
/// error only after transfer began).
async fn reject_remote_file_destination(session: &SshSession, remote: &str) -> anyhow::Result<()> {
    let client = SftpClient::new(session);
    // None = path does not exist (the directory will be created); Some(true) =
    // directory; Some(false) = existing non-directory which must be rejected.
    match client.remote_path_kind(remote).await? {
        Some(true) | None => Ok(()),
        Some(false) => anyhow::bail!(
            "--recursive destination '{remote}' is an existing remote file; it must be a directory"
        ),
    }
}
