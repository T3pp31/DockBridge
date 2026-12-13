#!/usr/bin/env python3
"""Unified low-token verification CLI for DockBridge.

Provides a single deterministic entry point for both AI agents and developers:
  python3 -B scripts/verify.py --fast       # static guards + all Python test suites (default)
  python3 -B scripts/verify.py --rust       # xtask quick + hardened feature/supply-chain checks
  python3 -B scripts/verify.py --swift      # swiftc -parse, swiftlint, xcodegen diff
  python3 -B scripts/verify.py --e2e        # e2e-verify.sh + verify-transfer-cancel.sh
  python3 -B scripts/verify.py --all        # --fast + --rust + --swift
  python3 -B scripts/verify.py --json       # machine-readable compact summary

By default, output is intentionally compact (low-token): passing checks print
only a one-line group summary, while failing checks include actionable stderr/stdout.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
from dataclasses import asdict, dataclass
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time

REPO_ROOT = Path(__file__).resolve().parent.parent
PYTHON_TEST_SERIAL_SCRIPTS = {
    "test-rust-test-docs.py",
    "test-verify-vendored-sftp-fork.py",
    "test-xtask-fixture.py",
}


@dataclass
class CheckResult:
    name: str
    group: str
    status: str  # "pass", "fail", "skip"
    duration_ms: int
    command: list[str]
    output: str = ""


def _resolve_tool(name: str, extra_paths: tuple[str, ...] = ()) -> str | None:
    found = shutil.which(name)
    if found:
        return found
    for candidate in extra_paths:
        if Path(candidate).is_file() and os.access(candidate, os.X_OK):
            return candidate
    return None


def _run_cmd(
    name: str,
    group: str,
    command: list[str],
    cwd: Path = REPO_ROOT,
    env: dict[str, str] | None = None,
) -> CheckResult:
    start = time.monotonic()
    merged_env = os.environ.copy()
    if env:
        merged_env.update(env)
    proc = subprocess.run(
        command,
        cwd=str(cwd),
        env=merged_env,
        capture_output=True,
        text=True,
        check=False,
    )
    elapsed_ms = int((time.monotonic() - start) * 1000)
    combined = "\n".join(
        part for part in (proc.stdout.strip(), proc.stderr.strip()) if part
    )
    return CheckResult(
        name=name,
        group=group,
        status="pass" if proc.returncode == 0 else "fail",
        duration_ms=elapsed_ms,
        command=command,
        output=combined,
    )


def _resolve_python() -> str:
    if sys.version_info >= (3, 11):
        return sys.executable
    candidates = [
        "python3.13",
        "python3.12",
        "python3.11",
        "/opt/homebrew/bin/python3.13",
        "/opt/homebrew/bin/python3.12",
        "/opt/homebrew/bin/python3.11",
        "/opt/homebrew/bin/python3",
        "/usr/local/bin/python3.11",
    ]
    for candidate in candidates:
        resolved = _resolve_tool(candidate, (candidate,))
        if not resolved:
            continue
        probe = subprocess.run(
            [resolved, "-c", "import sys; raise SystemExit(0 if sys.version_info >= (3, 11) else 1)"],
            capture_output=True,
            check=False,
        )
        if probe.returncode == 0:
            return resolved
    return sys.executable


def _resolve_cargo() -> str | None:
    cargo = _resolve_tool("cargo", (str(Path.home() / ".cargo/bin/cargo"),))
    if not cargo:
        return None
    try:
        probe = subprocess.run([cargo, "--version"], capture_output=True, check=False)
        return cargo if probe.returncode == 0 else None
    except OSError:
        return None


def run_fast_checks(repo_root: Path = REPO_ROOT, include_python_tests: bool = True) -> list[CheckResult]:
    py = _resolve_python()
    results: list[CheckResult] = []

    guards = [
        ("comment-ratchet", [py, "-B", "scripts/check-comments.py"]),
        ("swift-patterns", [py, "-B", "scripts/check-swift-patterns.py"]),
        ("architecture-boundaries", [py, "-B", "scripts/check-architecture.py"]),
        ("rust-boundaries", [py, "-B", "scripts/check-rust-boundaries.py"]),
        ("state-charts", [py, "-B", "scripts/generate-state-charts.py", "--check"]),
    ]
    for name, cmd in guards:
        results.append(_run_cmd(name, "fast", cmd, cwd=repo_root))

    if include_python_tests:
        scripts_dir = repo_root / "scripts"
        nested = os.environ.get("DOCKBRIDGE_VERIFY_NESTED") == "1"
        has_cargo = _resolve_cargo() is not None
        test_specs: list[tuple[str, list[str]]] = []
        precomputed_results: dict[str, CheckResult] = {}
        for test_script in sorted(scripts_dir.glob("test-*.py")):
            if nested and test_script.name == "test-verify.py":
                continue
            command = [py, "-B", str(test_script.relative_to(repo_root))]
            test_specs.append((test_script.name, command))
            if not has_cargo and test_script.name == "test-verify-vendored-sftp-fork.py":
                precomputed_results[test_script.stem] = CheckResult(
                    name=test_script.stem,
                    group="fast",
                    status="skip",
                    duration_ms=0,
                    command=command,
                    output="requires runnable cargo (skipped in cargo-less environment).",
                )
                continue

        parallel_specs = [spec for spec in test_specs if spec[0] not in PYTHON_TEST_SERIAL_SCRIPTS]
        serial_specs = [spec for spec in test_specs if spec[0] in PYTHON_TEST_SERIAL_SCRIPTS]

        def run_spec(spec: tuple[str, list[str]]) -> CheckResult:
            script_name, command = spec
            precomputed = precomputed_results.get(Path(script_name).stem)
            if precomputed is not None:
                return precomputed
            return _run_cmd(
                Path(script_name).stem,
                "fast",
                command,
                cwd=repo_root,
                env={"DOCKBRIDGE_VERIFY_NESTED": "1"},
            )

        test_results: dict[str, CheckResult] = {}
        if parallel_specs:
            jobs = min(4, getattr(os, "process_cpu_count", os.cpu_count)() or 1)
            with ThreadPoolExecutor(max_workers=max(1, jobs)) as executor:
                for result in executor.map(run_spec, parallel_specs):
                    test_results[result.name] = result
        for spec in serial_specs:
            result = run_spec(spec)
            test_results[result.name] = result

        for script_name, _command in test_specs:
            stem = Path(script_name).stem
            if stem in precomputed_results:
                results.append(precomputed_results[stem])
            else:
                results.append(test_results[stem])
    return results


def run_rust_checks(repo_root: Path = REPO_ROOT) -> list[CheckResult]:
    cargo = _resolve_cargo()
    if not cargo:
        return [
            CheckResult(
                name="rust-toolchain",
                group="rust",
                status="skip",
                duration_ms=0,
                command=["cargo"],
                output="cargo not runnable in this environment; run on a host with the Rust toolchain.",
            )
        ]

    py = _resolve_python()
    steps = [
        ("vendored-sftp-fork", [py, "-B", "scripts/verify-vendored-sftp-fork.py"]),
        ("cargo-xtask-verify-quick", [cargo, "xtask", "verify", "quick"]),
        ("cargo-test-hardened-cli", [cargo, "test", "-p", "dockbridge-cli", "--features", "disable-cli-password"]),
    ]
    results = [_run_cmd(name, "rust", cmd, cwd=repo_root) for name, cmd in steps]

    cargo_deny = _resolve_tool("cargo-deny", (str(Path.home() / ".cargo/bin/cargo-deny"),))
    if cargo_deny:
        results.append(
            _run_cmd("cargo-deny", "rust", [cargo, "deny", "check", "licenses", "sources"], cwd=repo_root)
        )
    else:
        results.append(
            CheckResult(
                name="cargo-deny",
                group="rust",
                status="skip",
                duration_ms=0,
                command=["cargo", "deny", "check", "licenses", "sources"],
                output="cargo-deny not installed locally.",
            )
        )
    return results


def xcodebuild_test_command(xcodebuild: str) -> list[str]:
    return [
        xcodebuild,
        "-project",
        "apps/macos/DockBridge.xcodeproj",
        "-scheme",
        "DockBridge",
        "-destination",
        "platform=macOS",
        "test",
        "CODE_SIGN_IDENTITY=-",
        "CODE_SIGNING_REQUIRED=YES",
        "CODE_SIGNING_ALLOWED=YES",
        "DEVELOPMENT_TEAM=",
        "DOCKBRIDGE_CODE_SIGN_ENTITLEMENTS=TestSupport/DockBridgeTest.entitlements",
    ]


def resolve_swiftlint() -> str | None:
    return _resolve_tool(
        "swiftlint",
        ("/opt/homebrew/bin/swiftlint", "/usr/local/bin/swiftlint"),
    ) or _resolve_tool(
        "swiftlint-static",
        (str(Path.home() / ".cargo/bin/swiftlint-static"),),
    )


def run_swift_checks(repo_root: Path = REPO_ROOT, run_xcodebuild: bool = False) -> list[CheckResult]:
    results: list[CheckResult] = []

    swiftc = _resolve_tool("swiftc", ("/usr/bin/swiftc",))
    swift_files = sorted(
        str(p.relative_to(repo_root))
        for p in (repo_root / "apps/macos/DockBridge").rglob("*.swift")
        if "Generated" not in p.parts
    )
    if swiftc and swift_files:
        results.append(_run_cmd("swiftc-parse", "swift", [swiftc, "-parse", *swift_files], cwd=repo_root))
    else:
        results.append(
            CheckResult(
                name="swiftc-parse",
                group="swift",
                status="skip",
                duration_ms=0,
                command=["swiftc", "-parse"],
                output="swiftc not found in PATH.",
            )
        )

    swiftlint = resolve_swiftlint()
    if swiftlint:
        results.append(
            _run_cmd(
                "swiftlint",
                "swift",
                [swiftlint, "lint", "--no-cache", "--force-exclude", "--strict", "--config", ".swiftlint.yml", "apps/macos/DockBridge"],
                cwd=repo_root,
            )
        )
    else:
        results.append(
            CheckResult(
                name="swiftlint",
                group="swift",
                status="skip",
                duration_ms=0,
                command=["swiftlint"],
                output="swiftlint not installed locally.",
            )
        )

    if run_xcodebuild:
        xcodebuild = _resolve_tool("xcodebuild", ("/usr/bin/xcodebuild",))
        if xcodebuild:
            results.append(
                _run_cmd(
                    "xcodebuild-test",
                    "swift",
                    xcodebuild_test_command(xcodebuild),
                    cwd=repo_root,
                )
            )
        else:
            results.append(
                CheckResult(
                    name="xcodebuild-test",
                    group="swift",
                    status="skip",
                    duration_ms=0,
                    command=["xcodebuild", "test"],
                    output="xcodebuild not found in PATH.",
                )
            )
    return results


def run_e2e_checks(repo_root: Path = REPO_ROOT) -> list[CheckResult]:
    steps = [
        ("e2e-verify", ["bash", "scripts/e2e-verify.sh"]),
        ("verify-transfer-cancel", ["bash", "scripts/verify-transfer-cancel.sh"]),
    ]
    return [_run_cmd(name, "e2e", cmd, cwd=repo_root) for name, cmd in steps]


def format_text_report(results: list[CheckResult], verbose: bool = False) -> str:
    passed = [r for r in results if r.status == "pass"]
    failed = [r for r in results if r.status == "fail"]
    skipped = [r for r in results if r.status == "skip"]
    total_ms = sum(r.duration_ms for r in results)

    lines = [
        f"verify: {len(passed)} passed, {len(failed)} failed, {len(skipped)} skipped ({total_ms} ms summed check time)"
    ]

    if skipped:
        lines.append("skipped:")
        for item in skipped:
            lines.append(f"  - [{item.group}] {item.name}: {item.output}")

    if failed:
        lines.append("failures:")
        for item in failed:
            lines.append(f"  - [{item.group}] {item.name} ({item.duration_ms} ms)")
            if item.output:
                for out_line in item.output.splitlines()[:40]:
                    lines.append(f"      {out_line}")

    if verbose and passed:
        lines.append("passed:")
        for item in passed:
            lines.append(f"  - [{item.group}] {item.name} ({item.duration_ms} ms)")

    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Unified low-token verification CLI for DockBridge."
    )
    parser.add_argument("--fast", action="store_true", help="Run static guards and Python test suites (default).")
    parser.add_argument("--rust", action="store_true", help="Run xtask quick plus hardened-feature and cargo-deny checks.")
    parser.add_argument("--swift", action="store_true", help="Run Swift syntax parse and SwiftLint.")
    parser.add_argument("--xcodebuild", action="store_true", help="Include xcodebuild test in --swift.")
    parser.add_argument("--e2e", action="store_true", help="Run E2E verification shell scripts.")
    parser.add_argument("--all", action="store_true", help="Run --fast, --rust, and --swift.")
    parser.add_argument("--json", action="store_true", dest="as_json", help="Emit compact JSON summary.")
    parser.add_argument("--verbose", action="store_true", help="List passing checks as well as failures.")
    parser.add_argument("--strict-skips", action="store_true", help="Exit non-zero if any requested check was skipped.")
    args = parser.parse_args(argv)

    run_fast = args.fast or args.all or not (args.rust or args.swift or args.e2e)
    run_rust = args.rust or args.all
    run_swift = args.swift or args.all or args.xcodebuild
    run_e2e = args.e2e

    results: list[CheckResult] = []
    if run_fast:
        results.extend(run_fast_checks())
    if run_rust:
        results.extend(run_rust_checks())
    if run_swift:
        results.extend(run_swift_checks(run_xcodebuild=args.xcodebuild))
    if run_e2e:
        results.extend(run_e2e_checks())

    has_fail = any(r.status == "fail" for r in results)
    has_skip = any(r.status == "skip" for r in results)

    if args.as_json:
        payload = {
            "passed": sum(1 for r in results if r.status == "pass"),
            "failed": sum(1 for r in results if r.status == "fail"),
            "skipped": sum(1 for r in results if r.status == "skip"),
            "failures": [asdict(r) for r in results if r.status == "fail"],
            "skips": [asdict(r) for r in results if r.status == "skip"],
        }
        print(json.dumps(payload, ensure_ascii=False))
    else:
        print(format_text_report(results, verbose=args.verbose))

    if has_fail or (args.strict_skips and has_skip):
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
