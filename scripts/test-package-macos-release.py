#!/usr/bin/env python3
"""Exercise unsigned release packaging without requiring Xcode or signing secrets."""
import os
import pathlib
import platform
import shutil
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
PACKAGE_SCRIPT = ROOT / "scripts" / "package-macos-release.sh"
CONFIG_SCRIPT = ROOT / "scripts" / "release-config.sh"
RELEASE_CONFIG = ROOT / "config" / "release.toml"


class PackageMacOSReleaseTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="dockbridge package ")
        self.addCleanup(self.temporary.cleanup)
        self.root = pathlib.Path(self.temporary.name)
        (self.root / "scripts").mkdir()
        (self.root / "config").mkdir()
        shutil.copyfile(PACKAGE_SCRIPT, self.root / "scripts" / PACKAGE_SCRIPT.name)
        shutil.copyfile(CONFIG_SCRIPT, self.root / "scripts" / CONFIG_SCRIPT.name)
        shutil.copyfile(RELEASE_CONFIG, self.root / "config" / RELEASE_CONFIG.name)
        self.dist = self.root / "dist"
        self.app = self.root / "DockBridge.app"
        (self.app / "Contents" / "MacOS").mkdir(parents=True)
        (self.app / "Contents" / "MacOS" / "DockBridge").write_text("test binary")

    def write_config(self, require_signed="false", require_notarized="false"):
        text = RELEASE_CONFIG.read_text(encoding="utf-8")
        text = text.replace("require_signed_updates = false", f"require_signed_updates = {require_signed}")
        text = text.replace("require_notarized_updates = false", f"require_notarized_updates = {require_notarized}")
        (self.root / "config" / RELEASE_CONFIG.name).write_text(text, encoding="utf-8")

    def run_packaging(self, **env_overrides):
        env = dict(os.environ)
        env.update({
            "PREBUILT_APP_PATH": str(self.app),
            "DIST_DIR": str(self.dist),
            "SIGN_AND_NOTARIZE": "false",
            "BUILD_NUMBER": "1",
        })
        env.update(env_overrides)
        return subprocess.run(
            ["bash", str(self.root / "scripts" / PACKAGE_SCRIPT.name)],
            cwd=self.root,
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )

    def test_unsigned_packaging_rejects_signed_update_policy(self):
        self.write_config(require_signed="true")
        result = self.run_packaging()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("SIGN_AND_NOTARIZE=false cannot package", result.stderr)
        self.assertFalse(self.dist.exists())

    def test_signed_packaging_requires_signed_update_policy(self):
        result = self.run_packaging(SIGN_AND_NOTARIZE="true")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("SIGN_AND_NOTARIZE=true requires", result.stderr)
        self.assertFalse(self.dist.exists())

    @unittest.skipUnless(
        platform.system() == "Darwin" and shutil.which("hdiutil") and shutil.which("ditto"),
        "requires macOS packaging tools",
    )
    def test_unsigned_packaging_creates_dmg_and_verifiable_checksum(self):
        result = self.run_packaging()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        def release_value(*args):
            return subprocess.run(
                ["bash", str(self.root / "scripts" / CONFIG_SCRIPT.name), *args],
                cwd=self.root,
                check=True,
                capture_output=True,
                text=True,
                timeout=5,
            ).stdout.strip()

        asset = release_value(
            "--expand", "asset_name_template",
            "--version", release_value("version"),
            "--app-name", release_value("app_name"),
        )
        dmg = self.dist / asset
        checksum = self.dist / f"{asset}.sha256"
        self.assertTrue(dmg.is_file())
        self.assertTrue(checksum.is_file())

        verification = subprocess.run(
            ["shasum", "-a", "256", "-c", checksum.name],
            cwd=self.dist,
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(verification.returncode, 0, verification.stdout + verification.stderr)
        self.assertIn("OK", verification.stdout)


if __name__ == "__main__":
    unittest.main()
