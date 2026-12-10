use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(about = "DockBridge development verification tasks")]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Commands,
}

#[derive(Subcommand)]
pub(crate) enum Commands {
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
pub(crate) enum VerifyCommand {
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
pub(crate) enum FixtureCommand {
    /// Run a loopback SFTP server with a disposable root directory.
    Sftp,
}
