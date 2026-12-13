#!/usr/bin/env python3
"""Tests for scripts/verify.py."""

from __future__ import annotations

import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import unittest

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT_PATH = REPO_ROOT / "scripts" / "verify.py"

SPEC = importlib.util.spec_from_file_location("dockbridge_verify", SCRIPT_PATH)
assert SPEC is not None and SPEC.loader is not None
MODULE = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = MODULE
SPEC.loader.exec_module(MODULE)


class VerifyCliTests(unittest.TestCase):
    def test_format_text_report_hides_passing_output_by_default(self) -> None:
        results = [
            MODULE.CheckResult("ok-check", "fast", "pass", 12, ["true"], "verbose stdout"),
            MODULE.CheckResult("bad-check", "fast", "fail", 34, ["false"], "boom details"),
            MODULE.CheckResult("opt-check", "rust", "skip", 0, ["cargo"], "cargo missing"),
        ]
        report = MODULE.format_text_report(results, verbose=False)
        self.assertIn("1 passed, 1 failed, 1 skipped", report)
        self.assertIn("boom details", report)
        self.assertIn("cargo missing", report)
        self.assertNotIn("verbose stdout", report)
        self.assertNotIn("ok-check", report)

    def test_format_text_report_verbose_includes_passing_names(self) -> None:
        results = [
            MODULE.CheckResult("ok-check", "fast", "pass", 12, ["true"], ""),
        ]
        report = MODULE.format_text_report(results, verbose=True)
        self.assertIn("ok-check", report)

    def test_fast_guards_succeed_without_recursive_loop(self) -> None:
        results = MODULE.run_fast_checks(include_python_tests=False)
        failures = [r for r in results if r.status != "pass"]
        self.assertEqual(failures, [], f"unexpected fast guard failures: {failures}")

    def test_cargo_heavy_python_tests_are_serialized(self) -> None:
        self.assertEqual(
            MODULE.PYTHON_TEST_SERIAL_SCRIPTS,
            {
                "test-rust-test-docs.py",
                "test-verify-vendored-sftp-fork.py",
                "test-xtask-fixture.py",
            },
        )
        for script_name in MODULE.PYTHON_TEST_SERIAL_SCRIPTS:
            source = (REPO_ROOT / "scripts" / script_name).read_text(encoding="utf-8")
            self.assertIn("cargo", source, script_name)

    def test_fast_python_test_results_cover_each_script_once_in_order(self) -> None:
        original_run_cmd = MODULE._run_cmd
        original_nested = os.environ.get("DOCKBRIDGE_VERIFY_NESTED")
        os.environ["DOCKBRIDGE_VERIFY_NESTED"] = "0"

        def fake_run_cmd(name, group, command, cwd=REPO_ROOT, env=None):
            return MODULE.CheckResult(name, group, "pass", 0, command)

        try:
            MODULE._run_cmd = fake_run_cmd
            results = MODULE.run_fast_checks(include_python_tests=True)
        finally:
            MODULE._run_cmd = original_run_cmd
            if original_nested is None:
                os.environ.pop("DOCKBRIDGE_VERIFY_NESTED", None)
            else:
                os.environ["DOCKBRIDGE_VERIFY_NESTED"] = original_nested

        expected = [path.stem for path in sorted((REPO_ROOT / "scripts").glob("test-*.py"))]
        actual = [
            result.name
            for result in results
            if result.command and result.command[-1].startswith("scripts/test-")
        ]
        self.assertEqual(actual, expected)
        self.assertEqual(len(actual), len(set(actual)))

    def test_fast_guard_names_are_fixed(self) -> None:
        original_run_cmd = MODULE._run_cmd

        def fake_run_cmd(name, group, command, cwd=REPO_ROOT, env=None):
            return MODULE.CheckResult(name, group, "pass", 0, command)

        try:
            MODULE._run_cmd = fake_run_cmd
            results = MODULE.run_fast_checks(include_python_tests=False)
        finally:
            MODULE._run_cmd = original_run_cmd

        self.assertEqual(
            [result.name for result in results],
            [
                "comment-ratchet",
                "swift-patterns",
                "architecture-boundaries",
                "rust-boundaries",
                "state-charts",
            ],
        )

    def test_ci_runs_python_tests_through_fast_verification_runner(self) -> None:
        workflow = (REPO_ROOT / ".github/workflows/ci.yml").read_text()
        rust_job = workflow.split("\n  rust:\n", 1)[1].split("\n  msrv:\n", 1)[0]
        self.assertEqual(rust_job.count("run: python3 -B scripts/verify.py --fast"), 1)
        self.assertNotRegex(rust_job, r"run: python3 scripts/test-[^/\s]+\.py")

    def test_xcodebuild_test_command_uses_ad_hoc_signing(self) -> None:
        command = MODULE.xcodebuild_test_command("xcodebuild")
        self.assertEqual(
            command[-5:],
            [
                "CODE_SIGN_IDENTITY=-",
                "CODE_SIGNING_REQUIRED=YES",
                "CODE_SIGNING_ALLOWED=YES",
                "DEVELOPMENT_TEAM=",
                "DOCKBRIDGE_CODE_SIGN_ENTITLEMENTS=TestSupport/DockBridgeTest.entitlements",
            ],
        )

    def test_rust_checks_delegate_standard_gate_to_xtask(self) -> None:
        calls = []
        original_resolve_cargo = MODULE._resolve_cargo
        original_resolve_tool = MODULE._resolve_tool
        original_run_cmd = MODULE._run_cmd

        def fake_run_cmd(name, group, command, cwd=REPO_ROOT, env=None):
            calls.append((name, command))
            return MODULE.CheckResult(name, group, "pass", 0, command)

        try:
            MODULE._resolve_cargo = lambda: "cargo"
            MODULE._resolve_tool = lambda name, extra_paths=(): None
            MODULE._run_cmd = fake_run_cmd
            results = MODULE.run_rust_checks(repo_root=REPO_ROOT)
        finally:
            MODULE._resolve_cargo = original_resolve_cargo
            MODULE._resolve_tool = original_resolve_tool
            MODULE._run_cmd = original_run_cmd

        names = [name for name, _ in calls]
        self.assertIn("cargo-xtask-verify-quick", names)
        self.assertEqual(
            dict(calls)["cargo-xtask-verify-quick"],
            ["cargo", "xtask", "verify", "quick"],
        )
        self.assertNotIn("cargo-fmt", names)
        self.assertNotIn("cargo-clippy", names)
        self.assertNotIn("cargo-test", names)
        self.assertTrue(any(result.name == "cargo-deny" and result.status == "skip" for result in results))

    def test_resolve_swiftlint_accepts_linux_static_binary(self) -> None:
        original_resolve_tool = MODULE._resolve_tool
        calls: list[tuple[str, tuple[str, ...]]] = []

        def static_only(name: str, extra_paths: tuple[str, ...] = ()) -> str | None:
            calls.append((name, extra_paths))
            return "/opt/swiftlint-static" if name == "swiftlint-static" else None

        try:
            MODULE._resolve_tool = static_only
            self.assertEqual(MODULE.resolve_swiftlint(), "/opt/swiftlint-static")
        finally:
            MODULE._resolve_tool = original_resolve_tool

        self.assertEqual(
            calls,
            [
                ("swiftlint", ("/opt/homebrew/bin/swiftlint", "/usr/local/bin/swiftlint")),
                ("swiftlint-static", (str(Path.home() / ".cargo/bin/swiftlint-static"),)),
            ],
        )

    def test_resolve_swiftlint_prefers_homebrew_binary(self) -> None:
        original_resolve_tool = MODULE._resolve_tool
        try:
            MODULE._resolve_tool = (
                lambda name, extra_paths=(): "/opt/swiftlint" if name == "swiftlint" else None
            )
            self.assertEqual(MODULE.resolve_swiftlint(), "/opt/swiftlint")
        finally:
            MODULE._resolve_tool = original_resolve_tool

    def test_resolve_swiftlint_returns_none_when_unavailable(self) -> None:
        original_resolve_tool = MODULE._resolve_tool
        try:
            MODULE._resolve_tool = lambda name, extra_paths=(): None
            self.assertIsNone(MODULE.resolve_swiftlint())
        finally:
            MODULE._resolve_tool = original_resolve_tool

    def test_json_mode_outputs_valid_json(self) -> None:
        proc = subprocess.run(
            [sys.executable, "-B", str(SCRIPT_PATH), "--swift", "--json"],
            cwd=str(REPO_ROOT),
            capture_output=True,
            text=True,
            check=False,
        )
        payload = json.loads(proc.stdout)
        self.assertIn("passed", payload)
        self.assertIn("failed", payload)
        self.assertIn("skipped", payload)
        self.assertEqual(payload["failed"], 0, f"swift parse failed: {payload}")


if __name__ == "__main__":
    unittest.main()
