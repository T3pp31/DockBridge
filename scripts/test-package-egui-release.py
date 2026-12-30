#!/usr/bin/env python3
"""Test egui release asset packaging offline."""
import hashlib
import os
import plistlib
import re
import stat
import subprocess
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "scripts" / "package-egui-release.py"


class PackageEguiReleaseTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="egui package ")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.binary = self.root / "dockbridge-gui"
        self.binary.write_bytes(b"fixture executable\n")
        self.binary.chmod(0o755)
        self.out = self.root / "dist"

    def package(self, platform, asset_name):
        return subprocess.run(
            [
                "python3",
                str(SCRIPT),
                "--platform",
                platform,
                "--binary",
                str(self.binary),
                "--asset-name",
                asset_name,
                "--version",
                "1.2.3",
                "--out",
                str(self.out),
            ],
            capture_output=True,
            text=True,
            timeout=5,
        )

    def assert_checksum(self, asset):
        checksum = asset.with_name(asset.name + ".sha256")
        self.assertTrue(checksum.is_file())
        digest = hashlib.sha256(asset.read_bytes()).hexdigest()
        self.assertEqual(checksum.read_bytes(), f"{digest}  {asset.name}\n".encode())

    def test_linux_tarball_preserves_executable_bit(self):
        asset_name = "DockBridge-1.2.3-Linux.tar.gz"
        result = self.package("linux", asset_name)
        self.assertEqual(result.returncode, 0, result.stderr)
        asset = self.out / asset_name
        self.assertTrue(asset.is_file())
        self.assert_checksum(asset)
        with tarfile.open(asset) as archive:
            member = archive.getmember("dockbridge-gui")
            self.assertTrue(member.mode & stat.S_IXUSR)
            self.assertEqual(archive.extractfile(member).read(), b"fixture executable\n")

    def test_windows_zip_contains_executable_at_root(self):
        asset_name = "DockBridge-1.2.3-Windows.zip"
        result = self.package("windows", asset_name)
        self.assertEqual(result.returncode, 0, result.stderr)
        asset = self.out / asset_name
        self.assert_checksum(asset)
        with zipfile.ZipFile(asset) as archive:
            self.assertEqual(archive.namelist(), ["dockbridge-gui.exe"])
            self.assertEqual(
                archive.getinfo("dockbridge-gui.exe").compress_type,
                zipfile.ZIP_DEFLATED,
            )
            self.assertEqual(archive.read("dockbridge-gui.exe"), b"fixture executable\n")

    def test_macos_zip_contains_bundle_executable_info_plist_and_sftp_scheme(self):
        asset_name = "DockBridge-1.2.3-egui-macOS.zip"
        result = self.package("macos", asset_name)
        self.assertEqual(result.returncode, 0, result.stderr)
        asset = self.out / asset_name
        self.assert_checksum(asset)
        executable_name = "DockBridge-egui.app/Contents/MacOS/dockbridge-gui"
        plist_name = "DockBridge-egui.app/Contents/Info.plist"
        with zipfile.ZipFile(asset) as archive:
            self.assertEqual(archive.namelist(), [executable_name, plist_name])
            info = archive.getinfo(executable_name)
            self.assertEqual(info.compress_type, zipfile.ZIP_DEFLATED)
            self.assertTrue((info.external_attr >> 16) & stat.S_IXUSR)
            plist = plistlib.loads(archive.read(plist_name))
        self.assertEqual(plist["CFBundleExecutable"], "dockbridge-gui")
        self.assertEqual(plist["CFBundlePackageType"], "APPL")
        self.assertEqual(plist["CFBundleIdentifier"], "com.dockbridge.egui")
        self.assertEqual(plist["CFBundleShortVersionString"], "1.2.3")
        self.assertEqual(plist["CFBundleVersion"], "1.2.3")
        self.assertEqual(plist["LSMinimumSystemVersion"], "15.0")
        self.assertEqual(plist["CFBundleURLTypes"][0]["CFBundleURLName"], "SFTP URL")
        self.assertEqual(plist["CFBundleURLTypes"][0]["CFBundleURLSchemes"], ["sftp"])

    def test_rejects_missing_binary_and_path_separator_in_asset_name(self):
        self.binary.unlink()
        result = self.package("linux", "DockBridge-1.2.3-Linux.tar.gz")
        self.assertNotEqual(result.returncode, 0)
        self.binary.write_bytes(b"fixture executable\n")
        for asset_name in (
            "nested/DockBridge-1.2.3-Linux.tar.gz",
            "nested\\DockBridge-1.2.3-Linux.tar.gz",
            "",
            ".",
            "..",
        ):
            with self.subTest(asset_name=asset_name):
                result = self.package("linux", asset_name)
                self.assertNotEqual(result.returncode, 0)

    def test_rejects_platform_asset_extension_mismatch_without_artifacts(self):
        for platform, asset_name in (
            ("linux", "DockBridge-1.2.3-Linux.zip"),
            ("windows", "DockBridge-1.2.3-Windows.tar.gz"),
            ("macos", "DockBridge-1.2.3-egui-macOS.tar.gz"),
        ):
            with self.subTest(platform=platform):
                result = self.package(platform, asset_name)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("asset name must end with", result.stderr)
                self.assertFalse((self.out / asset_name).exists())
                self.assertFalse((self.out / (asset_name + ".sha256")).exists())

    def test_release_templates_match_gui_update_checker_asset_names(self):
        config = (ROOT / "config" / "release.toml").read_text()
        update_rs = (ROOT / "crates" / "gui" / "src" / "update.rs").read_text()
        for key, rust_name in (
            ("gui_linux_asset_name_template", "DockBridge-{version}-Linux.tar.gz"),
            ("gui_windows_asset_name_template", "DockBridge-{version}-Windows.zip"),
            ("gui_macos_asset_name_template", "DockBridge-{version}-egui-macOS.zip"),
        ):
            with self.subTest(key=key):
                match = re.search(rf'^{key} = "([^"]+)"$', config, re.MULTILINE)
                self.assertIsNotNone(match)
                self.assertEqual(match.group(1), rust_name)
                self.assertIn(f'format!("{rust_name}")', update_rs)


if __name__ == "__main__":
    unittest.main()
