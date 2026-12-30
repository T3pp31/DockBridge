"""Read Xcode test results for verification, retry decisions, and diagnostics."""
import argparse
import json
from pathlib import Path
import subprocess

XCRESULTTOOL_TIMEOUT_SECS = 60


def run_xcresulttool(subcommand, xcresult):
    try:
        proc = subprocess.run(
            ["xcrun", "xcresulttool", "get", "test-results", subcommand,
             "--path", str(xcresult)],
            capture_output=True, text=True, check=False,
            timeout=XCRESULTTOOL_TIMEOUT_SECS,
        )
    except subprocess.TimeoutExpired as exc:
        raise RuntimeError(
            f"xcresulttool get test-results {subcommand} timed out after {XCRESULTTOOL_TIMEOUT_SECS}s"
        ) from exc
    except (OSError, UnicodeError) as exc:
        raise RuntimeError(
            f"Failed to read xcrun xcresulttool get test-results {subcommand}: {exc}"
        ) from exc

    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout).strip()
        raise RuntimeError(
            f"xcresulttool get test-results {subcommand} failed (exit {proc.returncode}): {detail}"
        )
    try:
        payload = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        raise RuntimeError(f"Invalid JSON from xcresulttool {subcommand}: {exc}") from exc
    if not isinstance(payload, dict):
        raise RuntimeError(f"Expected JSON object from xcresulttool {subcommand}")
    return payload


def require_non_negative_int(summary, key):
    value = summary.get(key)
    if type(value) is not int or value < 0:
        raise RuntimeError(f"Missing or invalid integer field {key!r} in xcresult summary: {value!r}")
    return value


def failure_counts(summary, *, partial=False):
    """An incomplete watchdog result may omit expectedFailures, not failedTests."""
    failed = require_non_negative_int(summary, "failedTests")
    if partial and "expectedFailures" not in summary:
        return failed, 0
    return failed, require_non_negative_int(summary, "expectedFailures")


def retryable_stall(status, xcresult, log):
    counts = None
    if xcresult.is_dir():
        try:
            counts = failure_counts(run_xcresulttool("summary", xcresult), partial=True)
        except RuntimeError:
            pass
    if counts and any(counts):
        failed, expected = counts
        print(f"::error::xcodebuild reported {failed} failed test(s) and {expected} "
              "expected failure(s) in the result bundle; failing without retry")
        return False
    if status != 142 or counts != (0, 0):
        return False
    try:
        with log.open("rb") as lines:
            return not any(b"TEST EXECUTE FAILED" in line or b"failed on '" in line
                           for line in lines)
    except OSError:
        return False


def failure_lines(summary):
    failures = summary.get("testFailures", [])
    if not isinstance(failures, list) or any(not isinstance(f, dict) for f in failures):
        raise RuntimeError("Invalid testFailures array in xcresult summary")
    for failure in failures:
        name, target, message = (failure.get(key, "<unknown>") for key in
                                 ("testName", "targetName", "failureText"))
        yield f"- {name} [{target}]: {message}"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    stall = commands.add_parser("stall")
    stall.add_argument("status", type=int)
    stall.add_argument("xcresult", type=Path)
    stall.add_argument("log", type=Path)
    failures = commands.add_parser("failures")
    failures.add_argument("xcresult", type=Path)
    args = parser.parse_args()
    if args.command == "stall":
        return 0 if retryable_stall(args.status, args.xcresult, args.log) else 1
    try:
        for line in failure_lines(run_xcresulttool("summary", args.xcresult)):
            print(line.replace("\r", "\\r").replace("\n", "\\n"))
    except RuntimeError:
        print(f"(no xcresult summary available for {args.xcresult})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
