#!/usr/bin/env python3
"""Keep cargo-deny supply-chain enforcement pinned and configured (offline)."""
from pathlib import Path
import re
import subprocess
import unittest

ROOT = Path(__file__).resolve().parents[1]


def strip_toml_comment(line: str) -> str:
    in_string = False
    escaped = False
    output = []
    for char in line:
        if escaped:
            output.append(char)
            escaped = False
            continue
        if char == "\\" and in_string:
            output.append(char)
            escaped = True
            continue
        if char == '"':
            in_string = not in_string
            output.append(char)
            continue
        if char == "#" and not in_string:
            break
        output.append(char)
    return "".join(output).strip()


def simple_toml_entries(text: str) -> dict[tuple[str, str], str]:
    entries = {}
    section = ""
    pending = None
    for raw_line in text.splitlines():
        line = strip_toml_comment(raw_line)
        if not line:
            continue
        if pending is not None:
            key, value = pending
            value += line
            if line.endswith("]"):
                entries[(section, key)] = value
                pending = None
            else:
                pending = (key, value)
            continue
        if line.startswith("[[") and line.endswith("]]" ):
            section = line[2:-2] + "[]"
            continue
        if line.startswith("[") and line.endswith("]"):
            section = line[1:-1]
            continue
        if "=" not in line:
            continue
        key, value = (part.strip() for part in line.split("=", 1))
        if value.startswith("[") and not value.endswith("]"):
            pending = (key, value)
        else:
            entries[(section, key)] = value
    return entries


def job_block(workflow: str, name: str) -> str:
    start = workflow.index(f"  {name}:\n")
    match = re.search(r"(?m)^  [a-z0-9-]+:\n", workflow[start + 1:])
    end = start + 1 + match.start() if match else len(workflow)
    return workflow[start:end]


def step_block(job: str, name: str) -> str:
    start = job.index(f"      - name: {name}\n")
    match = re.search(r"(?m)^      - name: ", job[start + 1:])
    end = start + 1 + match.start() if match else len(job)
    return job[start:end]


class CargoDenyTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.workflow = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        cls.deny = (ROOT / "deny.toml").read_text(encoding="utf-8")
        cls.deny_entries = simple_toml_entries(cls.deny)
        cls.supply_chain = job_block(cls.workflow, "supply-chain")
        cls.security_audit = job_block(cls.workflow, "security-audit")

    def read_config(self, key):
        return subprocess.run(
            ["bash", "scripts/release-config.sh", key],
            cwd=ROOT,
            check=True,
            capture_output=True,
            text=True,
        ).stdout.strip()

    def test_versions_and_release_checksum_are_pinned(self):
        self.assertRegex(self.read_config("cargo_deny_version"), r"^\d+\.\d+\.\d+$")
        self.assertRegex(self.read_config("cargo_deny_linux_sha256"), r"^[0-9a-f]{64}$")

    def test_supply_chain_job_is_read_only_and_separate_from_audit(self):
        self.assertIn("permissions:\n      contents: read\n", self.supply_chain)
        self.assertNotIn("checks: write", self.supply_chain)
        self.assertNotIn("issues: write", self.supply_chain)
        self.assertNotIn("cargo-deny", self.security_audit)
        self.assertNotIn("cargo deny check", self.security_audit)

    def test_install_step_downloads_verified_prebuilt_binary(self):
        step = step_block(self.supply_chain, "Install pinned cargo-deny")
        self.assertIn("bash scripts/release-config.sh cargo_deny_version", step)
        self.assertIn("bash scripts/release-config.sh cargo_deny_linux_sha256", step)
        self.assertIn("https://github.com/EmbarkStudios/cargo-deny/releases/download/${version}/${asset}.tar.gz", step)
        self.assertIn("shasum -a 256 --check", step)
        self.assertIn("install -m 0755", step)
        self.assertNotIn("cargo install", step)
        self.assertNotIn("actions/cache", step)
        self.assertNotIn("continue-on-error", step)

    def test_check_step_cannot_be_silently_bypassed(self):
        step = step_block(self.supply_chain, "Check dependency licenses and sources")
        self.assertIn("\n        run: cargo deny check licenses sources\n", step)
        self.assertNotIn("|| true", step)
        self.assertNotIn("continue-on-error", step)
        self.assertNotRegex(step, r"(?m)^        if:")
        self.assertNotIn("--config", step)

    def test_graph_covers_all_features(self):
        self.assertEqual(self.deny_entries[("graph", "all-features")], "true")

    def test_deny_config_restricts_sources_to_crates_io(self):
        self.assertEqual(self.deny_entries[("sources", "unknown-registry")], '"deny"')
        self.assertEqual(self.deny_entries[("sources", "unknown-git")], '"deny"')
        self.assertEqual(
            self.deny_entries[("sources", "allow-registry")],
            '["https://github.com/rust-lang/crates.io-index"]',
        )
        self.assertEqual(self.deny_entries[("sources", "allow-git")], "[]")
        self.assertNotIn(("sources.allow-org[]", ""), self.deny_entries)
        self.assertNotIn("[[sources.allow-org]]", self.deny)

    def test_license_policy_has_no_unreviewed_escape_hatches(self):
        self.assertNotIn("[[licenses.exceptions]]", self.deny)
        self.assertNotIn("[[licenses.clarify]]", self.deny)
        self.assertEqual(self.deny_entries[("licenses", "confidence-threshold")], "0.8")
        raw_allow = self.deny_entries[("licenses", "allow")]
        allowed = re.findall(r'"([^"]+)"', raw_allow)
        self.assertGreaterEqual(len(allowed), 2)
        self.assertIn("MIT", allowed)
        self.assertIn("Apache-2.0", allowed)
        for license_id in allowed:
            self.assertRegex(license_id, r"^[A-Za-z0-9.+-]+(?: WITH [A-Za-z0-9.+-]+)?$")


if __name__ == "__main__":
    unittest.main()
