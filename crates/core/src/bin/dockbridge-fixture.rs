use std::io::Write;
use std::path::PathBuf;

use dockbridge_core::sftp::test_server::{
    TestSftpServer, TEST_DOWNLOAD_REMOTE_PATH, TEST_PASSWORD, TEST_UPLOAD_REMOTE_PATH,
    TEST_USERNAME,
};
use serde::Serialize;

#[derive(Serialize)]
struct SftpFixtureDescription {
    host: String,
    port: u16,
    username: &'static str,
    password: &'static str,
    local_root: PathBuf,
    upload_remote_path: &'static str,
    download_remote_path: &'static str,
    known_hosts_path: PathBuf,
}

impl SftpFixtureDescription {
    fn from_server(server: &TestSftpServer) -> Self {
        Self {
            host: server.addr.ip().to_string(),
            port: server.addr.port(),
            username: TEST_USERNAME,
            password: TEST_PASSWORD,
            local_root: server.root.clone(),
            upload_remote_path: TEST_UPLOAD_REMOTE_PATH,
            download_remote_path: TEST_DOWNLOAD_REMOTE_PATH,
            known_hosts_path: server.known_hosts_path(),
        }
    }
}

fn main() {
    if let Err(message) = run() {
        eprintln!("error: {message}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| format!("failed to create fixture runtime: {error}"))?;
    runtime.block_on(async {
        let server = TestSftpServer::start().await;
        let description = SftpFixtureDescription::from_server(&server);
        let json = serde_json::to_string(&description)
            .map_err(|error| format!("failed to encode fixture description: {error}"))?;
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "{json}")
            .and_then(|()| stdout.flush())
            .map_err(|error| format!("failed to write fixture description: {error}"))?;
        tokio::signal::ctrl_c()
            .await
            .map_err(|error| format!("failed while waiting for fixture shutdown: {error}"))?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sftp_fixture_description_is_machine_readable_loopback_config() {
        let server = TestSftpServer::start().await;
        let description = SftpFixtureDescription::from_server(&server);
        let json = serde_json::to_string(&description).expect("fixture JSON should serialize");

        assert_eq!(description.host, "127.0.0.1");
        assert_ne!(description.port, 0);
        assert!(description.local_root.is_absolute());
        assert!(json.contains(&format!("\"username\":\"{TEST_USERNAME}\"")));
        assert!(json.contains(&format!(
            "\"upload_remote_path\":\"{TEST_UPLOAD_REMOTE_PATH}\""
        )));
    }
}
