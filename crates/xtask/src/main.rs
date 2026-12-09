use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use clap::{Parser, Subcommand};
use serde::Deserialize;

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
    /// Formatting, Clippy, feature-map validation, and the Rust workspace test suite.
    Quick {
        /// Print the verification commands without executing them.
        #[arg(long)]
        dry_run: bool,
    },
    /// Check that release binaries do not enable test-only fixture features.
    FeatureHygiene,
}

#[derive(Subcommand)]
enum FixtureCommand {
    /// Run a loopback SFTP server with a disposable root directory.
    Sftp,
}

#[derive(Debug, Deserialize)]
struct FeatureMap {
    verification: BTreeMap<String, VerificationProfile>,
    #[serde(rename = "feature")]
    features: Vec<Feature>,
}

#[derive(Debug, Deserialize)]
struct VerificationProfile {
    description: String,
    command: String,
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

#[derive(Debug, PartialEq, Eq)]
enum QuickStep {
    Command {
        label: &'static str,
        program: &'static str,
        args: &'static [&'static str],
    },
    FeatureMapCheck,
    FeatureHygieneCheck,
}

fn main() {
    let cli = Cli::parse();
    let result = match cli.command {
        Commands::Verify { command } => match command {
            VerifyCommand::Quick { dry_run } => verify_quick(dry_run),
            VerifyCommand::FeatureHygiene => verify_fixture_feature_hygiene(),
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

fn fixture_sftp() -> Result<(), String> {
    run_with_echo(
        "cargo",
        [
            "run",
            "-q",
            "--locked",
            "-p",
            "dockbridge-core",
            "--features",
            "test-support",
            "--bin",
            "dockbridge-fixture",
        ],
        false,
    )
}

fn quick_verification_steps() -> Vec<QuickStep> {
    vec![
        QuickStep::Command {
            label: "fmt",
            program: "cargo",
            args: &["fmt", "--all", "--", "--check"],
        },
        QuickStep::Command {
            label: "clippy",
            program: "cargo",
            args: &[
                "clippy",
                "--workspace",
                "--all-targets",
                "--locked",
                "--",
                "-D",
                "warnings",
            ],
        },
        QuickStep::FeatureMapCheck,
        QuickStep::FeatureHygieneCheck,
        QuickStep::Command {
            label: "workspace-test",
            program: "cargo",
            args: &["test", "--workspace", "--all-targets", "--locked"],
        },
    ]
}

fn quick_step_invocation(step: &QuickStep) -> String {
    match step {
        QuickStep::Command { program, args, .. } => format!("{program} {}", args.join(" ")),
        QuickStep::FeatureMapCheck => "cargo xtask feature-map --check".to_string(),
        QuickStep::FeatureHygieneCheck => "cargo xtask verify feature-hygiene".to_string(),
    }
}

fn print_quick_dry_run() {
    for step in quick_verification_steps() {
        let label = match &step {
            QuickStep::Command { label, .. } => label,
            QuickStep::FeatureMapCheck => "feature-map",
            QuickStep::FeatureHygieneCheck => "feature-hygiene",
        };
        println!("{label}\t{}", quick_step_invocation(&step));
    }
}

fn verify_quick(dry_run: bool) -> Result<(), String> {
    if dry_run {
        print_quick_dry_run();
        return Ok(());
    }
    verify_quick_with_runner(|step| match step {
        QuickStep::Command { program, args, .. } => run(program, args.iter().copied()),
        QuickStep::FeatureMapCheck => feature_map(true, None),
        QuickStep::FeatureHygieneCheck => verify_fixture_feature_hygiene(),
    })
}

fn verify_quick_with_runner(
    mut run_step: impl FnMut(&QuickStep) -> Result<(), String>,
) -> Result<(), String> {
    for step in quick_verification_steps() {
        run_step(&step)?;
    }
    Ok(())
}

fn run(program: &str, args: impl IntoIterator<Item = &'static str>) -> Result<(), String> {
    run_with_echo(program, args, true)
}

fn run_with_echo(
    program: &str,
    args: impl IntoIterator<Item = &'static str>,
    echo: bool,
) -> Result<(), String> {
    let args = args.into_iter().collect::<Vec<_>>();
    if echo {
        println!("$ {program} {}", args.join(" "));
    }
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

fn verify_fixture_feature_hygiene() -> Result<(), String> {
    for package in ["dockbridge-cli", "dockbridge-uniffi"] {
        let output = Command::new("cargo")
            .args(["tree", "-p", package, "-e", "normal,features", "--locked"])
            .output()
            .map_err(|error| format!("failed to inspect {package} features: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "cargo tree for {package} exited with {}",
                status_text(output.status)
            ));
        }
        let graph = String::from_utf8_lossy(&output.stdout);
        if graph.contains("dockbridge-core feature \"test-support\"") {
            return Err(format!(
                "{package} default dependency graph enables dockbridge-core/test-support; keep the SFTP fixture behind the explicit feature"
            ));
        }
    }
    Ok(())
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
        match read_generated_markdown(&markdown_path) {
            Ok(actual)
                if normalized_generated_markdown(&actual)
                    == normalized_generated_markdown(&expected) => {}
            Ok(_) => errors.push(format!(
                "{} is stale; run `cargo xtask feature-map --markdown docs/feature-map.md`",
                markdown_path.display()
            )),
            Err(error) => errors.push(error),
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
        write_generated_markdown(&root, &path, &rendered)?;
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

fn normalized_generated_markdown(value: &str) -> String {
    value
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim_end_matches('\n')
        .to_string()
}

fn read_generated_markdown(path: &Path) -> Result<String, String> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        format!(
            "cannot read generated feature map {}: {error}",
            path.display()
        )
    })?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "generated feature map {} is a symlink; refusing to follow it",
            path.display()
        ));
    }
    fs::read_to_string(path).map_err(|error| {
        format!(
            "cannot read generated feature map {}: {error}",
            path.display()
        )
    })
}

fn write_generated_markdown(root: &Path, path: &Path, rendered: &str) -> Result<(), String> {
    let canonical_root = root
        .canonicalize()
        .map_err(|error| format!("cannot canonicalize repository root: {error}"))?;
    let parent = path
        .parent()
        .ok_or_else(|| format!("output path {} has no parent directory", path.display()))?;
    let canonical_parent = parent.canonicalize().map_err(|error| {
        format!(
            "cannot canonicalize output directory {}: {error}",
            parent.display()
        )
    })?;
    if !canonical_parent.starts_with(&canonical_root) {
        return Err(format!(
            "output path {} escapes the repository root",
            path.display()
        ));
    }
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "output path {} is a symlink; refusing to overwrite it",
                path.display()
            ));
        }
    }
    fs::write(path, rendered).map_err(|error| format!("cannot write {}: {error}", path.display()))
}

fn validate_feature_map(root: &Path, map: &FeatureMap) -> Vec<String> {
    let mut errors = Vec::new();
    if map.features.is_empty() {
        errors.push("feature map must contain at least one feature".to_string());
    }
    if map.verification.is_empty() {
        errors.push("feature map must define at least one verification profile".to_string());
    }
    for (profile_id, profile) in &map.verification {
        if profile_id.is_empty()
            || !profile_id
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        {
            errors.push(format!(
                "{profile_id}: verification profile id must use lowercase ascii letters, digits, and hyphens"
            ));
        }
        if profile.description.trim().is_empty() {
            errors.push(format!(
                "{profile_id}: verification profile description is empty"
            ));
        }
        if profile.command.trim().is_empty() {
            errors.push(format!(
                "{profile_id}: verification profile command is empty"
            ));
        }
    }

    let test_ids = map
        .features
        .iter()
        .flat_map(|feature| feature.test_ids.iter().map(String::as_str))
        .collect::<BTreeSet<_>>();
    let found_test_ids = find_declared_test_ids(root, &test_ids);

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
                "{}: at least one verification profile is required",
                feature.id
            ));
        }
        for profile in &feature.verification {
            if !map.verification.contains_key(profile) {
                errors.push(format!(
                    "{}: verification profile `{profile}` is not defined",
                    feature.id
                ));
            }
        }
        if feature.test_ids.is_empty() {
            errors.push(format!("{}: at least one test id is required", feature.id));
        }
        for test_id in &feature.test_ids {
            if !found_test_ids.contains(test_id) {
                errors.push(format!(
                    "{}: test id `{test_id}` was not found as a Rust or Swift test function",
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

fn find_declared_test_ids(root: &Path, test_ids: &BTreeSet<&str>) -> HashSet<String> {
    let mut remaining = test_ids.iter().copied().collect::<HashSet<_>>();
    let mut found = HashSet::new();
    for base in ["crates", "apps"] {
        collect_declared_test_ids_at(&root.join(base), &mut remaining, &mut found);
        if remaining.is_empty() {
            break;
        }
    }
    found
}

fn collect_declared_test_ids_at(
    path: &Path,
    remaining: &mut HashSet<&str>,
    found: &mut HashSet<String>,
) {
    if remaining.is_empty() {
        return;
    }
    let file_name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
    if matches!(file_name, ".git" | "target" | "build" | "DerivedData") {
        return;
    }
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if metadata.file_type().is_symlink() {
        return;
    }
    if metadata.is_dir() {
        let Ok(entries) = fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            collect_declared_test_ids_at(&entry.path(), remaining, found);
            if remaining.is_empty() {
                return;
            }
        }
    } else if matches!(
        path.extension().and_then(OsStr::to_str),
        Some("rs" | "swift")
    ) {
        let Ok(text) = fs::read_to_string(path) else {
            return;
        };
        for line in text.lines() {
            if remaining.is_empty() {
                break;
            }
            if let Some(name) = declared_function_name(line) {
                if remaining.remove(name) {
                    found.insert(name.to_string());
                }
            }
        }
    }
}

fn declared_function_name(line: &str) -> Option<&str> {
    let mut rest = line.trim_start();
    loop {
        let before = rest;
        if rest.starts_with('@') {
            if let Some((_, after_attribute)) = rest.split_once(char::is_whitespace) {
                rest = after_attribute.trim_start();
            }
        }
        for modifier in [
            "async ",
            "pub ",
            "pub(crate) ",
            "pub(super) ",
            "private ",
            "fileprivate ",
            "internal ",
            "final ",
            "static ",
            "class ",
        ] {
            if let Some(stripped) = rest.strip_prefix(modifier) {
                rest = stripped.trim_start();
            }
        }
        if rest == before {
            break;
        }
    }

    let after_keyword = rest
        .strip_prefix("fn ")
        .or_else(|| rest.strip_prefix("func "))?;
    let name = after_keyword.split('(').next()?.trim();
    if !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        Some(name)
    } else {
        None
    }
}

fn verification_references(feature: &Feature) -> Vec<String> {
    feature
        .verification
        .iter()
        .map(|profile_id| format!("`{profile_id}`"))
        .collect()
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
            escape_table_lines(&feature.entry_points),
            escape_table_lines(&verification_references(feature)),
        ));
    }
    output.push_str(
        "\n## Verification profiles\n\n| Profile | Description | Command |\n|---|---|---|\n",
    );
    for (profile_id, profile) in &map.verification {
        output.push_str(&format!(
            "| `{profile_id}` | {} | {} |\n",
            escape_table(&profile.description),
            escape_table(&profile.command),
        ));
    }
    output
}

fn escape_table_lines(values: &[String]) -> String {
    values
        .iter()
        .map(|value| escape_table(value))
        .collect::<Vec<_>>()
        .join("<br>")
}

fn escape_table(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('|', "\\|")
        .replace("\r\n", "<br>")
        .replace(['\n', '\r'], "<br>")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feature(id: &str, test_id: &str) -> Feature {
        Feature {
            id: id.to_string(),
            name: "Feature".to_string(),
            user_goal: "Goal".to_string(),
            entry_points: vec!["crates/core/src/lib.rs".to_string()],
            implementation: vec!["crates/core/src/lib.rs".to_string()],
            verification: vec!["rust".to_string()],
            test_ids: vec![test_id.to_string()],
        }
    }

    fn feature_map(features: Vec<Feature>) -> FeatureMap {
        FeatureMap {
            verification: BTreeMap::from([(
                "rust".to_string(),
                VerificationProfile {
                    description: "Rust checks".to_string(),
                    command: "cargo test".to_string(),
                },
            )]),
            features,
        }
    }

    fn fixture_root(test_source: &str) -> tempfile::TempDir {
        let root = tempfile::tempdir().expect("temp root");
        let source_dir = root.path().join("crates/core/src");
        fs::create_dir_all(&source_dir).expect("source dir");
        fs::write(source_dir.join("lib.rs"), test_source).expect("source file");
        root
    }

    #[test]
    fn validate_feature_map_reports_invalid_duplicate_and_empty_fields() {
        let root = fixture_root("fn testExample() {}\n");
        let mut invalid = feature("Invalid_ID", "testExample");
        invalid.name.clear();
        invalid.user_goal.clear();
        invalid.verification = vec![" ".to_string()];
        let duplicate = feature("invalid-id", "testExample");
        let mut lowercase_invalid = feature("invalid-id", "testExample");
        lowercase_invalid.id = "Invalid_ID".to_string();
        let map = feature_map(vec![invalid, duplicate, lowercase_invalid]);

        let errors = validate_feature_map(root.path(), &map).join("\n");
        assert!(errors.contains("id must use lowercase"), "{errors}");
        assert!(errors.contains("duplicate feature id"), "{errors}");
        assert!(errors.contains("name is empty"), "{errors}");
        assert!(errors.contains("user_goal is empty"), "{errors}");
        assert!(
            errors.contains("verification profile ` ` is not defined"),
            "{errors}"
        );
    }

    #[test]
    fn validate_feature_map_requires_exact_declared_test_function() {
        let root = fixture_root("fn testExampleV2() {}\n");
        let map = feature_map(vec![feature("example", "testExample")]);

        let errors = validate_feature_map(root.path(), &map).join("\n");
        assert!(
            errors.contains("test id `testExample` was not found"),
            "{errors}"
        );

        let root = fixture_root(
            "// fn testExample() in a comment\nasync fn testExample() {}\n@MainActor private func testExample() {}\n",
        );
        let map = feature_map(vec![feature("example", "testExample")]);
        assert!(validate_feature_map(root.path(), &map).is_empty());
    }

    #[test]
    fn validate_feature_map_reports_invalid_verification_profiles() {
        let root = fixture_root("fn testExample() {}\n");
        let mut item = feature("example", "testExample");
        item.verification.push("missing-profile".to_string());
        let mut map = feature_map(vec![item]);
        map.verification.insert(
            "Invalid_ID".to_string(),
            VerificationProfile {
                description: String::new(),
                command: " ".to_string(),
            },
        );

        let errors = validate_feature_map(root.path(), &map).join("\n");
        assert!(
            errors.contains("Invalid_ID: verification profile id must use lowercase"),
            "{errors}"
        );
        assert!(
            errors.contains("Invalid_ID: verification profile description is empty"),
            "{errors}"
        );
        assert!(
            errors.contains("Invalid_ID: verification profile command is empty"),
            "{errors}"
        );
        assert!(
            errors.contains("verification profile `missing-profile` is not defined"),
            "{errors}"
        );
    }

    #[test]
    fn validate_feature_map_reports_missing_paths_and_test_id() {
        let root = fixture_root("fn testExample() {}\n");
        let mut item = feature("example", "testMissing");
        item.entry_points = vec!["missing/view.swift".to_string()];
        let map = feature_map(vec![item]);

        let errors = validate_feature_map(root.path(), &map).join("\n");
        assert!(
            errors.contains("entry_points path `missing/view.swift` does not exist"),
            "{errors}"
        );
        assert!(
            errors.contains("test id `testMissing` was not found"),
            "{errors}"
        );
    }

    #[test]
    fn render_feature_map_markdown_escapes_table_control_characters() {
        let mut item = feature("example", "testExample");
        item.name = "A|B\n<C&>".to_string();
        let rendered = render_feature_map_markdown(&feature_map(vec![item]));

        assert!(rendered.contains("A\\|B<br>&lt;C&amp;&gt;"), "{rendered}");
    }

    #[test]
    fn generated_markdown_comparison_ignores_crlf_and_trailing_newline() {
        assert_eq!(
            normalized_generated_markdown("a\r\nb\r\n\n"),
            normalized_generated_markdown("a\nb")
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_generated_markdown_rejects_symlink() {
        let root = tempfile::tempdir().expect("temp root");
        let target = root.path().join("target.md");
        let link = root.path().join("feature-map.md");
        fs::write(&target, "original").expect("target");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");

        let error = read_generated_markdown(&link).unwrap_err();
        assert!(error.contains("symlink"), "{error}");
        let error = write_generated_markdown(root.path(), &link, "replacement").unwrap_err();
        assert!(error.contains("symlink"), "{error}");
        assert_eq!(
            fs::read_to_string(&target).expect("target contents"),
            "original"
        );
    }

    #[test]
    fn write_generated_markdown_rejects_output_outside_repository() {
        let root = tempfile::tempdir().expect("repo root");
        let outside = tempfile::tempdir().expect("outside root");
        let output = outside.path().join("feature-map.md");

        let error = write_generated_markdown(root.path(), &output, "content").unwrap_err();
        assert!(error.contains("escapes the repository root"), "{error}");
        assert!(!output.exists());
    }

    #[test]
    fn quick_workspace_test_command_matches_ci_contract() {
        let steps = quick_verification_steps();
        let test_step = steps.iter().find_map(|step| match step {
            QuickStep::Command {
                label: "workspace-test",
                program,
                args,
            } => Some((program, args)),
            _ => None,
        });
        let (program, args) = test_step.expect("workspace-test step");
        assert_eq!(*program, "cargo");
        assert_eq!(*args, ["test", "--workspace", "--all-targets", "--locked"]);
    }

    #[test]
    fn quick_dry_run_invocations_cover_internal_steps() {
        assert_eq!(
            quick_step_invocation(&QuickStep::FeatureMapCheck),
            "cargo xtask feature-map --check"
        );
        assert_eq!(
            quick_step_invocation(&QuickStep::FeatureHygieneCheck),
            "cargo xtask verify feature-hygiene"
        );
    }

    #[test]
    fn quick_steps_are_ordered_and_stop_on_first_failure() {
        let labels = quick_verification_steps()
            .iter()
            .map(|step| match step {
                QuickStep::Command { label, .. } => *label,
                QuickStep::FeatureMapCheck => "feature-map",
                QuickStep::FeatureHygieneCheck => "feature-hygiene",
            })
            .collect::<Vec<_>>();
        assert_eq!(
            labels,
            [
                "fmt",
                "clippy",
                "feature-map",
                "feature-hygiene",
                "workspace-test"
            ]
        );

        let mut visited = Vec::new();
        let error = verify_quick_with_runner(|step| {
            visited.push(format!("{step:?}"));
            if matches!(
                step,
                QuickStep::Command {
                    label: "clippy",
                    ..
                }
            ) {
                Err("failed".to_string())
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert_eq!(error, "failed");
        assert_eq!(visited.len(), 2, "{visited:?}");
    }
}
