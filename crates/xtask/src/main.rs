mod cli;
mod feature_map;
mod fixture;
mod process;
mod verify;

use clap::Parser;

use cli::{Cli, Commands, FixtureCommand, VerifyCommand};

fn main() {
    let cli = Cli::parse();
    let result = match cli.command {
        Commands::Verify { command } => match command {
            VerifyCommand::Quick { dry_run } => verify::quick(dry_run),
            VerifyCommand::FeatureHygiene => verify::dependency_feature_hygiene(),
        },
        Commands::Fixture { command } => match command {
            FixtureCommand::Sftp => fixture::sftp(),
        },
        Commands::FeatureMap { check, markdown } => feature_map::execute(check, markdown),
    };

    if let Err(message) = result {
        eprintln!("error: {message}");
        std::process::exit(1);
    }
}
