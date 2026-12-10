use std::process::{Command, ExitStatus};

pub(crate) fn run_with_echo(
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

pub(crate) fn status_text(status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit code {code}"),
        None => "a terminating signal".to_string(),
    }
}
