#!/usr/bin/env python3
"""Tests for the Rust workspace architecture boundary guard."""
import pathlib
import subprocess
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "scripts/check-rust-boundaries.py"


class RustBoundaryGuardTests(unittest.TestCase):
    def run_guard(self, root: pathlib.Path):
        return subprocess.run(
            [sys.executable, str(SCRIPT), str(root)],
            capture_output=True,
            text=True,
            timeout=5,
        )

    def test_repository_passes(self):
        result = self.run_guard(ROOT)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("rust boundary check passed", result.stdout)

    def test_reverse_crate_dependency_fails_with_guidance(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            manifest = root / "crates/core/Cargo.toml"
            manifest.parent.mkdir(parents=True)
            manifest.write_text('[dependencies]\ndockbridge-uniffi = { path = "../uniffi" }\n')
            result = self.run_guard(root)
            self.assertEqual(result.returncode, 1)
            self.assertIn("rust-crate-boundary", result.stdout)
            self.assertIn("Keep FFI types in crates/uniffi", result.stdout)

    def test_stdout_and_exit_in_core_production_fail_but_tests_are_exempt(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            src = root / "crates/core/src/example.rs"
            src.parent.mkdir(parents=True)
            src.write_text(
                'fn prod() {\n    println!("leak");\n    std::process::exit(1);\n}\n'
                '#[cfg(test)]\nmod tests {\n    fn t() { println!("ok in tests"); }\n}\n'
            )
            result = self.run_guard(root)
            self.assertEqual(result.returncode, 1)
            self.assertIn("no_stdout_in_core", result.stdout)
            self.assertIn("no_process_exit_in_core", result.stdout)
            self.assertIn("2 violation(s)", result.stderr)

    def test_core_binary_targets_are_not_library_boundary_violations(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            src = root / "crates/core/src/bin/fixture.rs"
            src.parent.mkdir(parents=True)
            src.write_text(
                'fn main() {\n    println!("machine-readable fixture output");\n    std::process::exit(0);\n}\n'
            )
            result = self.run_guard(root)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
