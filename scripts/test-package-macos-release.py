#!/usr/bin/env python3
"""Exercise unsigned release packaging without requiring Xcode or signing secrets."""
import os
import pathlib
import platform
import plistlib
import shutil
import subprocess
import tempfile
import unittest
import zipfile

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
        with (self.app / "Contents" / "Info.plist").open("wb") as plist:
            plistlib.dump({
                "CFBundleExecutable": "DockBridge",
                "CFBundleIdentifier": "com.dockbridge.packaging-test",
                "CFBundlePackageType": "APPL",
            }, plist)
        executable = self.app / "Contents" / "MacOS" / "DockBridge"
        shutil.copyfile("/bin/sh", executable)
        executable.chmod(0o755)

    def write_config(self, require_signed="false", require_notarized="false"):
        text = RELEASE_CONFIG.read_text(encoding="utf-8")
        replacements = {
            "require_signed_updates = false": f"require_signed_updates = {require_signed}",
            "require_notarized_updates = false": f"require_notarized_updates = {require_notarized}",
        }
        for original, replacement in replacements.items():
            self.assertIn(original, text, "update the fixture rewrite for the current release.toml shape")
            text = text.replace(original, replacement, 1)
            self.assertIn(replacement, text)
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

    def release_value(self, *args):
        return subprocess.run(
            ["bash", str(self.root / "scripts" / CONFIG_SCRIPT.name), *args],
            cwd=self.root,
            check=True,
            capture_output=True,
            text=True,
            timeout=5,
        ).stdout.strip()

    def test_unsigned_packaging_rejects_any_signed_update_requirement(self):
        for require_signed, require_notarized in [
            ("true", "false"),
            ("false", "true"),
            ("true", "true"),
        ]:
            with self.subTest(require_signed=require_signed, require_notarized=require_notarized):
                self.write_config(require_signed=require_signed, require_notarized=require_notarized)
                result = self.run_packaging()
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn("SIGN_AND_NOTARIZE=false cannot package", result.stderr)
                self.assertFalse(self.dist.exists())

    def test_signed_packaging_requires_both_update_requirements(self):
        for require_signed, require_notarized in [
            ("false", "false"),
            ("true", "false"),
            ("false", "true"),
        ]:
            with self.subTest(require_signed=require_signed, require_notarized=require_notarized):
                self.write_config(require_signed=require_signed, require_notarized=require_notarized)
                result = self.run_packaging(SIGN_AND_NOTARIZE="true")
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn("SIGN_AND_NOTARIZE=true requires", result.stderr)
                self.assertFalse(self.dist.exists())

    def test_signed_packaging_refuses_missing_pins_or_skipped_notarization(self):
        self.write_config(require_signed="true", require_notarized="true")
        result = self.run_packaging(SIGN_AND_NOTARIZE="true")
        self.assertIn("requires a valid team_id and certificate fingerprint", result.stderr)
        config = self.root / "config" / RELEASE_CONFIG.name
        config.write_text(config.read_text().replace('team_id = ""', 'team_id = "AB12CD34EF"').replace(
            'signing_certificate_fingerprint_sha256 = ""', f'signing_certificate_fingerprint_sha256 = "{"ab" * 32}"'
        ))
        result = self.run_packaging(SIGN_AND_NOTARIZE="true", SKIP_NOTARIZATION="true")
        self.assertEqual(result.returncode, 1)
        self.assertIn("cannot skip notarization", result.stderr)
        self.assertFalse(self.dist.exists())

    def write_executable(self, path, content):
        path.write_text(content, encoding="utf-8")
        path.chmod(0o755)

    def prepare_app_only_build_stubs(self):
        resources = self.root / "apps" / "macos" / "DockBridge" / "Resources"
        resources.mkdir(parents=True)
        with (resources / "Info.plist").open("wb") as plist:
            plistlib.dump({"CFBundleShortVersionString": "0", "CFBundleVersion": "0"}, plist)

        self.write_executable(self.root / "scripts" / "build-rust.sh", """#!/usr/bin/env bash
set -euo pipefail
target="$1"
output="${CARGO_TARGET_DIR}/${target}/release/libdockbridge_uniffi.a"
mkdir -p "$(dirname "$output")"
printf 'rust library' > "$output"
""")
        self.write_executable(self.root / "scripts" / "generate-uniffi.sh", """#!/usr/bin/env bash
exit 0
""")

        bin_dir = self.root / "bin"
        bin_dir.mkdir()
        self.write_executable(bin_dir / "lipo", """#!/usr/bin/env bash
set -euo pipefail
output=""
while [[ $# -gt 0 ]]; do
  if [[ "$1" == "-output" ]]; then
    output="$2"
    shift 2
  else
    shift
  fi
done
[[ -n "$output" ]]
mkdir -p "$(dirname "$output")"
printf 'universal library' > "$output"
""")
        self.write_executable(bin_dir / "xcodebuild", """#!/usr/bin/env bash
set -euo pipefail
derived=""
while [[ $# -gt 0 ]]; do
  if [[ "$1" == "-derivedDataPath" ]]; then
    derived="$2"
    shift 2
  else
    shift
  fi
done
[[ -n "$derived" ]]
app="${derived}/Build/Products/Release/DockBridge.app"
mkdir -p "${app}/Contents/MacOS"
printf 'app binary' > "${app}/Contents/MacOS/DockBridge"
chmod +x "${app}/Contents/MacOS/DockBridge"
""")
        return bin_dir

    @unittest.skipUnless(platform.system() == "Darwin", "requires macOS plist and ditto tools")
    def test_package_app_only_allows_intermediate_unsigned_archive_for_later_signing(self):
        self.write_config(require_signed="true")
        bin_dir = self.prepare_app_only_build_stubs()
        archive = self.root / "unsigned-app.zip"
        result = self.run_packaging(
            PREBUILT_APP_PATH="",
            PACKAGE_APP_ONLY="true",
            APP_ARCHIVE_PATH=str(archive),
            PATH=f"{bin_dir}:{os.environ.get('PATH', '')}",
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue((self.root / "target/release/libdockbridge_uniffi.a.build.stamp").is_file())
        self.assertTrue(archive.is_file())
        self.assertGreater(archive.stat().st_size, 0)
        with zipfile.ZipFile(archive) as zipped:
            self.assertIn("DockBridge.app/Contents/MacOS/DockBridge", zipped.namelist())

    @unittest.skipUnless(
        platform.system() == "Darwin" and shutil.which("hdiutil") and shutil.which("ditto"),
        "requires macOS packaging tools",
    )
    def test_full_packaging_restores_source_info_plist(self):
        bin_dir = self.prepare_app_only_build_stubs()
        info_plist = self.root / "apps" / "macos" / "DockBridge" / "Resources" / "Info.plist"
        original_info_plist = info_plist.read_bytes()

        result = self.run_packaging(
            PREBUILT_APP_PATH="",
            PATH=f"{bin_dir}:{os.environ.get('PATH', '')}",
        )

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(info_plist.read_bytes(), original_info_plist)

    @unittest.skipUnless(platform.system() == "Darwin", "requires macOS codesign")
    def test_packaging_preserves_existing_valid_signature(self):
        presign = subprocess.run(
            ["codesign", "--force", "--sign", "-", str(self.app)],
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(presign.returncode, 0, presign.stdout + presign.stderr)

        result = self.run_packaging()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("Preserving existing valid code signature", result.stdout)

    @unittest.skipUnless(platform.system() == "Darwin", "requires macOS codesign")
    def test_packaging_stops_without_dmg_when_bundle_cannot_be_signed(self):
        (self.app / "Contents" / "Info.plist").write_bytes(b"not a plist")

        result = self.run_packaging()
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(self.dist.exists())

    @unittest.skipUnless(
        platform.system() == "Darwin" and shutil.which("hdiutil") and shutil.which("ditto"),
        "requires macOS packaging tools",
    )
    def test_unsigned_packaging_creates_dmg_and_verifiable_checksum(self):
        result = self.run_packaging()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        asset = self.release_value(
            "--expand", "asset_name_template",
            "--version", self.release_value("version"),
            "--app-name", self.release_value("app_name"),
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

        mount = self.root / "mnt"
        mount.mkdir()
        attach = subprocess.run(
            ["hdiutil", "attach", "-nobrowse", "-readonly", "-mountpoint", str(mount), str(dmg)],
            capture_output=True,
            text=True,
            timeout=20,
        )
        self.assertEqual(attach.returncode, 0, attach.stdout + attach.stderr)
        try:
            packaged_app = mount / "DockBridge.app"
            self.assertTrue((packaged_app / "Contents" / "MacOS" / "DockBridge").is_file())
            signature = subprocess.run(
                ["codesign", "--verify", "--deep", "--strict", str(packaged_app)],
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(signature.returncode, 0, signature.stdout + signature.stderr)
            details = subprocess.run(
                ["codesign", "-d", "--verbose=4", str(packaged_app)],
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(details.returncode, 0, details.stdout + details.stderr)
            detail_output = details.stdout + details.stderr
            self.assertIn("Signature=adhoc", detail_output)
            self.assertNotIn("Authority=", detail_output)
            self.assertNotIn("Timestamp=", detail_output)
        finally:
            detach = subprocess.run(
                ["hdiutil", "detach", str(mount)],
                capture_output=True,
                text=True,
                timeout=20,
            )
            self.assertEqual(detach.returncode, 0, detach.stdout + detach.stderr)


if __name__ == "__main__":
    unittest.main()
