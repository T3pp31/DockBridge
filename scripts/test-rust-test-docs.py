#!/usr/bin/env python3
"""Keep AGENTS.md's Rust verification instructions aligned with CI."""
from pathlib import Path
import re
import subprocess
import unittest


ROOT = Path(__file__).resolve().parents[1]


class RustTestDocsTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.doc = (ROOT / "AGENTS.md").read_text(encoding="utf-8")
        cls.workflow = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")

    def run_xtask(self, *args: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            ["cargo", "xtask", *args],
            cwd=ROOT,
            capture_output=True,
            text=True,
            timeout=60,
        )

    def ci_test_commands(self):
        # CI runs the same inline command on macOS. Fail rather than silently
        # passing if the step is removed or changes to a different form.
        commands = re.findall(r"^\s+run: (cargo test --workspace[^\n]+)$", self.workflow, re.MULTILINE)
        self.assertTrue(commands, "Expected inline CI workspace cargo test commands")
        self.assertEqual(
            set(commands), {commands[0]},
            "CI must use the same cargo test command on every runner",
        )
        return [commands[0]]

    def quick_dry_run_steps(self) -> dict[str, str]:
        result = self.run_xtask("verify", "quick", "--dry-run")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        steps = {}
        for line in result.stdout.splitlines():
            label, separator, command = line.partition("\t")
            self.assertTrue(separator, f"Malformed dry-run line: {line}")
            steps[label] = command
        return steps

    def test_agents_recommends_verification_cli(self):
        self.assertEqual(self.doc.count("cargo xtask verify quick"), 1)
        self.assertEqual(self.doc.count("cargo xtask feature-map --check"), 1)

    def test_xtask_test_command_matches_ci_scope(self):
        ci_command = self.ci_test_commands()[0]
        steps = self.quick_dry_run_steps()
        self.assertIn("workspace-test", steps)
        self.assertEqual(steps["workspace-test"], ci_command)

    def test_xtask_documented_subcommands_exist(self):
        steps = self.quick_dry_run_steps()
        self.assertEqual(
            steps.get("feature-map"),
            "cargo xtask feature-map --check",
        )
        self.assertEqual(
            steps.get("feature-hygiene"),
            "cargo xtask verify feature-hygiene",
        )

        feature_map_help = self.run_xtask("feature-map", "--help")
        self.assertEqual(feature_map_help.returncode, 0, feature_map_help.stdout + feature_map_help.stderr)
        self.assertIn("--check", feature_map_help.stdout)

        hygiene_help = self.run_xtask("verify", "feature-hygiene", "--help")
        self.assertEqual(hygiene_help.returncode, 0, hygiene_help.stdout + hygiene_help.stderr)

        fixture_help = self.run_xtask("fixture", "sftp", "--help")
        self.assertEqual(fixture_help.returncode, 0, fixture_help.stdout + fixture_help.stderr)

    def test_agents_docs_links_exist(self):
        links = re.findall(r"`(docs/[^`]+\.md)`", self.doc)
        self.assertTrue(links, "AGENTS.md should reference detailed docs explicitly")
        for link in links:
            self.assertTrue((ROOT / link).is_file(), f"missing referenced document: {link}")


if __name__ == "__main__":
    unittest.main()
