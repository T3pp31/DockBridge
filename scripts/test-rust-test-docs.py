#!/usr/bin/env python3
"""Keep AGENTS.md's Rust verification instructions aligned with CI (offline)."""
from pathlib import Path
import re
import unittest


ROOT = Path(__file__).resolve().parents[1]


class RustTestDocsTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.doc = (ROOT / "AGENTS.md").read_text(encoding="utf-8")
        cls.workflow = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        cls.xtask = (ROOT / "crates/xtask/src/main.rs").read_text(encoding="utf-8")

    def ci_test_commands(self):
        # CI runs the same inline command on Linux and macOS. Fail rather than
        # silently passing if a step is removed or changes to a different form.
        commands = re.findall(r"^\s+run: (cargo test [^\n]+)$", self.workflow, re.MULTILINE)
        self.assertTrue(commands, "Expected inline CI cargo test commands")
        self.assertEqual(
            set(commands), {commands[0]},
            "CI must use the same cargo test command on every runner",
        )
        return [commands[0]]

    def test_agents_recommends_verification_cli(self):
        self.assertEqual(self.doc.count("cargo xtask verify quick"), 1)

    def test_xtask_test_command_covers_ci_scope(self):
        ci_command = self.ci_test_commands()[0]
        ci_args = ci_command.removeprefix("cargo test ").split()
        compact_xtask = re.sub(r"\s+", "", self.xtask)
        for argument in ci_args:
            self.assertIn(f'"{argument}"', compact_xtask)
        self.assertIn('"--locked"', compact_xtask)


if __name__ == "__main__":
    unittest.main()
