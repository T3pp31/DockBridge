#!/usr/bin/env python3
"""Ensure every workspace crate opts into workspace lint enforcement."""
from pathlib import Path
import re
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]


def workspace_members(root):
    manifest = (root / "Cargo.toml").read_text(encoding="utf-8")
    match = re.search(r"(?ms)^members\s*=\s*\[(.*?)\]", manifest)
    if not match:
        raise AssertionError("workspace members array not found")
    return re.findall(r'"([^"]+)"', match.group(1))


def manifest_inherits_workspace_lints(path):
    in_lints = False
    for raw_line in path.read_text(encoding="utf-8").splitlines():
        line = raw_line.split("#", 1)[0].strip()
        if not line:
            continue
        if line.startswith("["):
            in_lints = line == "[lints]"
            continue
        if in_lints and re.fullmatch(r"workspace\s*=\s*true", line):
            return True
    return False


def members_missing_workspace_lints(root):
    missing = []
    for member in workspace_members(root):
        manifest = root / member / "Cargo.toml"
        if not manifest.exists() or not manifest_inherits_workspace_lints(manifest):
            missing.append(member)
    return missing


class RustWorkspaceLintTests(unittest.TestCase):
    def test_every_workspace_crate_inherits_lints(self):
        self.assertEqual(members_missing_workspace_lints(ROOT), [])

    def test_workspace_denies_dbg_macro_and_crates_deny_production_panics(self):
        manifest = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
        self.assertIn('dbg_macro = "deny"', manifest)
        for rel in (
            "crates/core/src/lib.rs",
            "crates/uniffi/src/lib.rs",
            "crates/cli/src/main.rs",
        ):
            source = (ROOT / rel).read_text(encoding="utf-8")
            self.assertIn("clippy::unwrap_used", source, rel)
            self.assertIn("clippy::expect_used", source, rel)
            self.assertIn("clippy::panic", source, rel)

    def test_missing_lint_inheritance_is_detected(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / "crates/ok").mkdir(parents=True)
            (root / "crates/missing").mkdir(parents=True)
            (root / "Cargo.toml").write_text(
                '[workspace]\nmembers = ["crates/ok", "crates/missing"]\n',
                encoding="utf-8",
            )
            (root / "crates/ok/Cargo.toml").write_text(
                '[package]\nname = "ok"\n\n[lints]\nworkspace = true\n',
                encoding="utf-8",
            )
            (root / "crates/missing/Cargo.toml").write_text(
                '[package]\nname = "missing"\n',
                encoding="utf-8",
            )
            self.assertEqual(members_missing_workspace_lints(root), ["crates/missing"])

    def test_lint_inheritance_must_be_in_lints_section(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / "crates/ok").mkdir(parents=True)
            (root / "Cargo.toml").write_text(
                '[workspace]\nmembers = ["crates/ok"]\n',
                encoding="utf-8",
            )
            (root / "crates/ok/Cargo.toml").write_text(
                '[package]\nname = "ok"\nworkspace = true\n',
                encoding="utf-8",
            )
            self.assertEqual(members_missing_workspace_lints(root), ["crates/ok"])


if __name__ == "__main__":
    unittest.main()
