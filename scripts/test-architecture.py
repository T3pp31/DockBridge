#!/usr/bin/env python3
import pathlib
import shutil
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "scripts/check-architecture.py"


def run_script(cwd=ROOT):
    return subprocess.run(
        ["python3", str(SCRIPT)],
        cwd=cwd,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        timeout=10,
    )


class ArchitectureLintTests(unittest.TestCase):
    def test_repository_sources_pass(self):
        result = run_script()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("architecture boundaries valid", result.stdout)

    def test_new_swift_singleton_use_fails_with_guidance(self):
        with tempfile.TemporaryDirectory() as temp:
            fixture = pathlib.Path(temp) / "fixture"
            shutil.copytree(ROOT / "apps", fixture / "apps")
            shutil.copytree(ROOT / "crates/core/src", fixture / "crates/core/src")
            (fixture / "scripts").mkdir()
            script = fixture / "scripts/check-architecture.py"
            shutil.copy2(SCRIPT, script)
            target = fixture / "apps/macos/DockBridge/Views/Settings/SettingsView.swift"
            target.write_text(target.read_text() + "\nlet bad = AppSettingsService.shared.loadConfig()\n")
            result = subprocess.run(
                ["python3", str(script)],
                cwd=fixture,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(result.returncode, 1)
            self.assertIn("Inject a protocol-typed dependency", result.stdout)
            self.assertIn("swift_service_singleton", result.stdout)

    def test_new_rust_dependency_inversion_fails_with_guidance(self):
        with tempfile.TemporaryDirectory() as temp:
            fixture = pathlib.Path(temp) / "fixture"
            shutil.copytree(ROOT / "apps", fixture / "apps")
            shutil.copytree(ROOT / "crates/core/src", fixture / "crates/core/src")
            (fixture / "scripts").mkdir()
            script = fixture / "scripts/check-architecture.py"
            shutil.copy2(SCRIPT, script)
            target = fixture / "crates/core/src/sftp/path.rs"
            target.write_text("use crate::transfer::TransferManager;\n" + target.read_text())
            result = subprocess.run(
                ["python3", str(script)],
                cwd=fixture,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(result.returncode, 1)
            self.assertIn("dependency-free module", result.stdout)
            self.assertIn("rust_sftp_to_transfer", result.stdout)

    def test_legacy_overwrite_import_is_the_only_rust_exception(self):
        with tempfile.TemporaryDirectory() as temp:
            fixture = pathlib.Path(temp) / "fixture"
            shutil.copytree(ROOT / "apps", fixture / "apps")
            shutil.copytree(ROOT / "crates/core/src", fixture / "crates/core/src")
            (fixture / "scripts").mkdir()
            script = fixture / "scripts/check-architecture.py"
            shutil.copy2(SCRIPT, script)
            result = subprocess.run(
                ["python3", str(script)],
                cwd=fixture,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
