#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

mod args;
mod commands;
mod config;
mod exit_codes;
mod host_key;
mod output;
mod password;

use std::process::ExitCode;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use args::Cli;
use exit_codes::{exit_code_for_error, EXIT_OK};
use output::render_error_for_terminal;

#[tokio::main]
async fn main() -> ExitCode {
    run().await
}

async fn run() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();

    let cli = Cli::parse();
    match commands::execute(cli).await {
        Ok(()) => ExitCode::from(EXIT_OK),
        Err(err) => {
            // Server-provided STATUS/disconnect messages reach this chain, so
            // sanitize before writing to the terminal (issue #1355).
            eprintln!("{}", render_error_for_terminal(&err));
            ExitCode::from(exit_code_for_error(&err))
        }
    }
}
