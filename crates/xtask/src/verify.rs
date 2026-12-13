use std::process::Command;

use crate::feature_map;
use crate::process::{run_with_echo, status_text};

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

pub(crate) fn quick(dry_run: bool) -> Result<(), String> {
    if dry_run {
        print_quick_dry_run();
        return Ok(());
    }
    verify_quick_with_runner(|step| match step {
        QuickStep::Command { program, args, .. } => run(program, args.iter().copied()),
        QuickStep::FeatureMapCheck => feature_map::execute(true, None),
        QuickStep::FeatureHygieneCheck => dependency_feature_hygiene(),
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

pub(crate) fn dependency_feature_hygiene() -> Result<(), String> {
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
        validate_dependency_feature_graph(package, &graph)?;
    }
    Ok(())
}

fn validate_dependency_feature_graph(package: &str, graph: &str) -> Result<(), String> {
    if graph.contains("dockbridge-core feature \"test-support\"") {
        return Err(format!(
            "{package} default dependency graph enables dockbridge-core/test-support; keep the SFTP fixture behind the explicit feature"
        ));
    }
    for feature in ["full", "process", "signal", "io-std", "parking_lot"] {
        if graph.contains(&format!("tokio feature \"{feature}\"")) {
            return Err(format!(
                "{package} default dependency graph enables tokio/{feature}; declare only the tokio features used by each crate"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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

    #[test]
    fn dependency_feature_graph_rejects_unneeded_tokio_surface() {
        for feature in ["full", "process", "signal", "io-std", "parking_lot"] {
            let graph = format!("tokio feature \"{feature}\"");
            let error = validate_dependency_feature_graph("dockbridge-cli", &graph).unwrap_err();
            assert!(
                error.contains(&format!("tokio/{feature}")),
                "unexpected error: {error}"
            );
        }

        assert!(validate_dependency_feature_graph(
            "dockbridge-cli",
            "tokio feature \"rt-multi-thread\""
        )
        .is_ok());
    }

    #[test]
    fn dependency_feature_graph_rejects_default_fixture_support() {
        let error = validate_dependency_feature_graph(
            "dockbridge-cli",
            "dockbridge-core feature \"test-support\"",
        )
        .unwrap_err();

        assert!(error.contains("dockbridge-core/test-support"));
    }
}
