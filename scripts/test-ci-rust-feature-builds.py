#!/usr/bin/env python3
"""Guard the Rust CI feature-validation shape without compiling anything (#1595)."""
import pathlib
import re
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]


class RustFeatureBuildCITests(unittest.TestCase):
    def setUp(self):
        workflow = (ROOT / ".github/workflows/ci.yml").read_text()
        job = re.search(r"^  rust:\n(.*?)(?=^  [\w-]+:|\Z)", workflow, re.M | re.S)
        self.assertIsNotNone(job, "rust job must exist")
        self.job = job.group(1)

    def step(self, name):
        match = re.search(
            rf"^      - name: {re.escape(name)}\n(.*?)(?=^      - name: |\Z)",
            self.job,
            re.M | re.S,
        )
        self.assertIsNotNone(match, f"missing CI step: {name}")
        return match.group(1)

    def test_duplicate_default_compile_passes_are_not_repeated_after_quick_verification(self):
        self.assertNotIn("run: cargo build --workspace", self.job)
        self.assertNotIn(
            "cargo check -p dockbridge-uniffi --features cli --bin uniffi-bindgen",
            self.job,
        )

    def test_uniffi_bindgen_feature_is_checked_once_by_clippy(self):
        step = self.step("Clippy UniFFI bindgen CLI feature")
        self.assertIn(
            "cargo clippy -p dockbridge-uniffi --features cli --all-targets -- -D warnings",
            step,
        )
        self.assertEqual(self.job.count("--features cli"), 1)

    def test_hardened_cli_debug_and_release_validation_keep_separate_identifiable_steps(self):
        test_step = self.step("Test hardened CLI feature")
        self.assertIn("cargo test -p dockbridge-cli --features disable-cli-password", test_step)
        vendored_step = self.step("Test vendored SFTP crate")
        self.assertIn("cargo test -p bssh-russh-sftp --lib", vendored_step)
        release_step = self.step("Build hardened CLI (release configuration)")
        self.assertIn(
            "cargo build -p dockbridge-cli --release --features disable-cli-password",
            release_step,
        )

    def test_default_feature_graph_guard_still_runs_without_compiling_bindgen(self):
        step = self.step("Ensure default UniFFI build excludes bindgen toolchain")
        self.assertIn("cargo tree -p dockbridge-uniffi -e normal --prefix none", step)
        self.assertNotIn("cargo check", step)
        self.assertNotIn("cargo clippy", step)


if __name__ == "__main__":
    unittest.main()
