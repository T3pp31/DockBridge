use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};

#[derive(Parser)]
#[command(about = "DockBridge development verification tasks")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run repository verification suites.
    Verify {
        #[command(subcommand)]
        command: VerifyCommand,
    },
    /// Start disposable local verification fixtures.
    Fixture {
        #[command(subcommand)]
        command: FixtureCommand,
    },
    /// Validate or render the machine-readable feature map.
    FeatureMap {
        /// Validate ids, paths, and verification coverage.
        #[arg(long)]
        check: bool,
        /// Write a human-readable Markdown rendering to this path.
        #[arg(long)]
        markdown: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum VerifyCommand {
    /// Formatting, Clippy, and the Rust workspace test suite.
    Quick,
}

#[derive(Subcommand)]
enum FixtureCommand {
    /// Run a loopback SFTP server with a disposable root directory.
    Sftp,
}

#[derive(Debug, Deserialize)]
struct FeatureMap {
    #[serde(rename = "feature")]
    features: Vec<Feature>,
}

#[derive(Debug, Deserialize)]
struct Feature {
    id: String,
    name: String,
    user_goal: String,
    entry_points: Vec<String>,
    implementation: Vec<String>,
    verification: Vec<String>,
    test_ids: Vec<String>,
}

fn main() {
    let cli = Cli::parse();
    let result = match cli.command {
        Commands::Verify { command } => match command {
            VerifyCommand::Quick => verify_quick(),
        },
        Commands::Fixture { command } => match command {
            FixtureCommand::Sftp => fixture_sftp(),
        },
        Commands::FeatureMap { check, markdown } => feature_map(check, markdown),
    };

    if let Err(message) = result {
        eprintln!("error: {message}");
        std::process::exit(1);
    }
}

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
    fn from_server(server: &dockbridge_core::sftp::test_server::TestSftpServer) -> Self {
        Self {
            host: server.addr.ip().to_string(),
            port: server.addr.port(),
            username: "test",
            password: "test",
            local_root: server.root.clone(),
            upload_remote_path: "/upload",
            download_remote_path: "/download",
            known_hosts_path: server.known_hosts_path(),
        }
    }
}

fn fixture_sftp() -> Result<(), String> {
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| format!("failed to create fixture runtime: {error}"))?;
    runtime.block_on(async {
        let server = dockbridge_core::sftp::test_server::TestSftpServer::start().await;
        let description = SftpFixtureDescription::from_server(&server);
        let json = serde_json::to_string(&description)
            .map_err(|error| format!("failed to encode fixture description: {error}"))?;
        use std::io::Write;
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

fn verify_quick() -> Result<(), String> {
    run("cargo", ["fmt", "--all", "--", "--check"])?;
    run(
        "cargo",
        [
            "clippy",
            "--workspace",
            "--all-targets",
            "--locked",
            "--",
            "-D",
            "warnings",
        ],
    )?;
    run(
        "cargo",
        ["test", "--workspace", "--all-targets", "--locked"],
    )?;
    Ok(())
}

fn run(program: &str, args: impl IntoIterator<Item = &'static str>) -> Result<(), String> {
    let args = args.into_iter().collect::<Vec<_>>();
    println!("$ {program} {}", args.join(" "));
    let status = Command::new(program)
        .args(&args)
        .status()
        .map_err(|error| format!("failed to start {program}: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} exited with {}", status_text(status)))
    }
}

fn status_text(status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit code {code}"),
        None => "a terminating signal".to_string(),
    }
}

fn feature_map(check: bool, markdown: Option<PathBuf>) -> Result<(), String> {
    let root = repository_root()?;
    let map_path = root.join("docs/feature-map.toml");
    let content = fs::read_to_string(&map_path)
        .map_err(|error| format!("cannot read {}: {error}", map_path.display()))?;
    let map: FeatureMap = toml::from_str(&content)
        .map_err(|error| format!("cannot parse {}: {error}", map_path.display()))?;

    let mut errors = validate_feature_map(&root, &map);
    if check {
        let markdown_path = root.join("docs/feature-map.md");
        let expected = render_feature_map_markdown(&map);
        match fs::read_to_string(&markdown_path) {
            Ok(actual) if actual == expected => {}
            Ok(_) => errors.push(format!(
                "{} is stale; run `cargo xtask feature-map --markdown docs/feature-map.md`",
                markdown_path.display()
            )),
            Err(error) => errors.push(format!(
                "cannot read generated feature map {}: {error}",
                markdown_path.display()
            )),
        }
    }
    if !errors.is_empty() {
        return Err(format!(
            "feature map validation failed:\n{}",
            errors.join("\n")
        ));
    }

    let has_markdown = markdown.is_some();
    if let Some(path) = markdown {
        let path = if path.is_absolute() {
            path
        } else {
            root.join(path)
        };
        let rendered = render_feature_map_markdown(&map);
        fs::write(&path, rendered)
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
        println!("wrote {}", path.display());
    }

    if check || !has_markdown {
        println!("feature map valid: {} features", map.features.len());
    }
    Ok(())
}

fn repository_root() -> Result<PathBuf, String> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .ok_or_else(|| "cannot resolve repository root".to_string())
}

fn validate_feature_map(root: &Path, map: &FeatureMap) -> Vec<String> {
    let mut errors = Vec::new();
    if map.features.is_empty() {
        errors.push("feature map must contain at least one feature".to_string());
    }

    let source_text = collect_source_text(root);
    let mut ids = Vec::new();
    for feature in &map.features {
        if feature.id.is_empty()
            || !feature
                .id
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        {
            errors.push(format!(
                "{}: id must use lowercase ascii letters, digits, and hyphens",
                feature.id
            ));
        }
        if ids.contains(&feature.id) {
            errors.push(format!("{}: duplicate feature id", feature.id));
        }
        ids.push(feature.id.clone());
        if feature.name.trim().is_empty() {
            errors.push(format!("{}: name is empty", feature.id));
        }
        if feature.user_goal.trim().is_empty() {
            errors.push(format!("{}: user_goal is empty", feature.id));
        }
        validate_paths(
            root,
            feature,
            "entry_points",
            &feature.entry_points,
            &mut errors,
        );
        validate_paths(
            root,
            feature,
            "implementation",
            &feature.implementation,
            &mut errors,
        );
        if feature.verification.is_empty() {
            errors.push(format!(
                "{}: at least one verification command is required",
                feature.id
            ));
        }
        for command in &feature.verification {
            if command.trim().is_empty() {
                errors.push(format!("{}: verification command is empty", feature.id));
            }
        }
        if feature.test_ids.is_empty() {
            errors.push(format!("{}: at least one test id is required", feature.id));
        }
        for test_id in &feature.test_ids {
            if !source_text.contains(test_id) {
                errors.push(format!(
                    "{}: test id `{test_id}` was not found in Rust or Swift sources",
                    feature.id
                ));
            }
        }
    }
    errors
}

fn validate_paths(
    root: &Path,
    feature: &Feature,
    field: &str,
    paths: &[String],
    errors: &mut Vec<String>,
) {
    if paths.is_empty() {
        errors.push(format!("{}: {field} must not be empty", feature.id));
    }
    for path in paths {
        if !root.join(path).exists() {
            errors.push(format!(
                "{}: {field} path `{path}` does not exist",
                feature.id
            ));
        }
    }
}

fn collect_source_text(root: &Path) -> String {
    let mut output = String::new();
    collect_source_text_at(root, &mut output);
    output
}

fn collect_source_text_at(path: &Path, output: &mut String) {
    let file_name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
    if matches!(file_name, ".git" | "target") {
        return;
    }
    let Ok(metadata) = fs::metadata(path) else {
        return;
    };
    if metadata.is_dir() {
        let Ok(entries) = fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            collect_source_text_at(&entry.path(), output);
        }
    } else if matches!(
        path.extension().and_then(OsStr::to_str),
        Some("rs" | "swift")
    ) {
        if let Ok(text) = fs::read_to_string(path) {
            output.push_str(&text);
            output.push('\n');
        }
    }
}

fn render_feature_map_markdown(map: &FeatureMap) -> String {
    let mut output = String::from(
        "# Feature Map\n\nGenerated from `docs/feature-map.toml`. Do not edit this file directly.\n\n| Feature | User goal | Entry points | Verification |\n|---|---|---|---|\n",
    );
    for feature in &map.features {
        output.push_str(&format!(
            "| `{}` {} | {} | {} | {} |\n",
            feature.id,
            escape_table(&feature.name),
            escape_table(&feature.user_goal),
            escape_table(&feature.entry_points.join("<br>")),
            escape_table(&feature.verification.join("<br>")),
        ));
    }
    output
}

fn escape_table(value: &str) -> String {
    value.replace('|', "\\|")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sftp_fixture_description_is_machine_readable_loopback_config() {
        let server = dockbridge_core::sftp::test_server::TestSftpServer::start().await;
        let description = SftpFixtureDescription::from_server(&server);
        let json = serde_json::to_string(&description).expect("fixture JSON should serialize");

        assert_eq!(description.host, "127.0.0.1");
        assert_ne!(description.port, 0);
        assert!(description.local_root.is_absolute());
        assert!(json.contains("\"username\":\"test\""));
        assert!(json.contains("\"upload_remote_path\":\"/upload\""));
    }
}
