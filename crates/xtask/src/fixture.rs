use crate::process::run_with_echo;

pub(crate) fn sftp() -> Result<(), String> {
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
