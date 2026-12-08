#!/usr/bin/env python3
"""Keep cargo-deny supply-chain enforcement pinned and configured (offline)."""
from pathlib import Path
import re
import subprocess
import unittest

ROOT = Path(__file__).resolve().parents[1]


class CargoDenyTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.workflow = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        cls.deny = (ROOT / "deny.toml").read_text(encoding="utf-8")

    def test_version_is_pinned_in_release_config(self):
        result = subprocess.run(
            ["bash", "scripts/release-config.sh", "cargo_deny_version"],
            cwd=ROOT,
            check=True,
            capture_output=True,
            text=True,
        )
        self.assertRegex(result.stdout.strip(), r"^\d+\.\d+\.\d+$")

    def test_security_job_installs_pinned_binary_and_checks_licenses_and_sources(self):
        self.assertIn("bash scripts/release-config.sh cargo_deny_version", self.workflow)
        self.assertIn("path: ~/.cargo/bin/cargo-deny", self.workflow)
        self.assertIn(
            'cargo install cargo-deny --version "${{ steps.cargo-deny.outputs.version }}" --locked',
            self.workflow,
        )
        self.assertIn("run: cargo deny check licenses sources", self.workflow)
        self.assertLess(
            self.workflow.index("name: Install cargo-deny"),
            self.workflow.index("name: Check dependency licenses and sources"),
        )

    def test_deny_config_restricts_sources_to_crates_io(self):
        self.assertRegex(self.deny, r'(?m)^unknown-registry = "deny"$')
        self.assertRegex(self.deny, r'(?m)^unknown-git = "deny"$')
        self.assertIn(
            'allow-registry = ["https://github.com/rust-lang/crates.io-index"]',
            self.deny,
        )
        self.assertRegex(self.deny, r"(?m)^allow-git = \[\]$")

    def test_license_allowlist_is_explicit(self):
        match = re.search(r"(?ms)^\[licenses\]\nallow = \[(.*?)\]", self.deny)
        self.assertIsNotNone(match)
        allowed = set(re.findall(r'"([^"]+)"', match.group(1)))
        expected = {
            "0BSD",
            "Apache-2.0",
            "Apache-2.0 WITH LLVM-exception",
            "BSD-1-Clause",
            "BSD-3-Clause",
            "CC0-1.0",
            "ISC",
            "MIT",
            "MIT-0",
            "MPL-2.0",
            "Unicode-3.0",
            "Unlicense",
            "Zlib",
        }
        self.assertEqual(allowed, expected)


if __name__ == "__main__":
    unittest.main()
