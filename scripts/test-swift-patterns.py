#!/usr/bin/env python3
"""Tests for the deterministic Swift pattern guard."""
import pathlib
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "scripts/check-swift-patterns.py"


def write_fixture(root: pathlib.Path, relative: str, source: str) -> None:
    path = root / "apps/macos/DockBridge" / relative
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(source)


class SwiftPatternGuardTests(unittest.TestCase):
    def run_guard(self, root: pathlib.Path):
        return subprocess.run(
            ["python3", str(SCRIPT), str(root)],
            capture_output=True,
            text=True,
            timeout=5,
        )

    def test_repository_sources_pass(self):
        result = self.run_guard(ROOT)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("swift pattern check passed", result.stdout)

    def test_product_code_violations_fail_with_agent_guidance(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_fixture(
                root,
                "ViewModels/ExampleViewModel.swift",
                "func load() {\n    print(\"debug\")\n    // TODO: later\n    Task.detached { }\n    do { } catch { }\n}\n",
            )
            result = self.run_guard(root)
            self.assertEqual(result.returncode, 1)
            self.assertIn("Use BlockingWork", result.stdout)
            self.assertIn("typed error propagation", result.stdout)
            self.assertIn("Fix the root cause", result.stdout)
            self.assertIn("empty catch", result.stdout)
            self.assertIn("4 violation(s)", result.stderr)

    def test_encapsulation_boundary_and_generated_code_are_exempt(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_fixture(
                root,
                "Services/BlockingWork.swift",
                "enum BlockingWork { static func run() async { await Task.detached { }.value } }\n",
            )
            write_fixture(
                root,
                "Generated/DockBridgeUniffi.swift",
                "print(\"generated\")\n// TODO generated\n",
            )
            result = self.run_guard(root)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_boundary_exemption_does_not_hide_other_rules(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_fixture(
                root,
                "Services/BlockingWork.swift",
                "enum BlockingWork {\n    // TODO: fix\n    static func run() async { await Task.detached { }.value }\n}\n",
            )
            result = self.run_guard(root)
            self.assertEqual(result.returncode, 1)
            self.assertIn("no_todo_comment", result.stdout)
            self.assertNotIn("no_direct_task_detached", result.stdout)


if __name__ == "__main__":
    unittest.main()
