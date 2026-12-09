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


def make_fixture(tempdir: str):
    fixture = pathlib.Path(tempdir) / "fixture"
    shutil.copytree(ROOT / "apps", fixture / "apps")
    shutil.copytree(ROOT / "crates/core/src", fixture / "crates/core/src")
    (fixture / "scripts").mkdir()
    script = fixture / "scripts/check-architecture.py"
    shutil.copy2(SCRIPT, script)
    return fixture, script


def run_fixture(fixture: pathlib.Path, script: pathlib.Path):
    return subprocess.run(
        ["python3", str(script)],
        cwd=fixture,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        timeout=10,
    )


class ArchitectureLintTests(unittest.TestCase):
    def with_fixture(self, mutate):
        with tempfile.TemporaryDirectory() as temp:
            fixture, script = make_fixture(temp)
            mutate(fixture)
            return run_fixture(fixture, script)

    def test_repository_sources_pass(self):
        result = run_script()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("architecture boundaries valid", result.stdout)

    def test_new_swift_singleton_use_fails_with_guidance(self):
        def mutate(fixture):
            target = fixture / "apps/macos/DockBridge/Views/Settings/SettingsView.swift"
            target.write_text(target.read_text() + "\nlet bad = AppSettingsService.shared.loadConfig()\n")

        result = self.with_fixture(mutate)
        self.assertEqual(result.returncode, 1)
        self.assertIn("Inject a protocol-typed dependency", result.stdout)
        self.assertIn("swift_service_singleton", result.stdout)

    def test_duplicate_baselined_swift_line_fails_by_count(self):
        def mutate(fixture):
            target = fixture / "apps/macos/DockBridge/Views/Main/MainView.swift"
            target.write_text(target.read_text() + "\nAppSettingsService.shared.saveConfig(config)\n")

        result = self.with_fixture(mutate)
        self.assertEqual(result.returncode, 1)
        self.assertIn("swift_service_singleton", result.stdout)
        self.assertNotIn("swift_singleton_baseline_drift", result.stdout)

    def test_removed_baselined_swift_line_fails_as_drift(self):
        def mutate(fixture):
            target = fixture / "apps/macos/DockBridge/Views/Main/MainView.swift"
            source = target.read_text()
            line = "settingsConfig = AppSettingsService.shared.loadConfig()"
            self.assertIn(line, source)
            target.write_text(source.replace(line, "", 1))

        result = self.with_fixture(mutate)
        self.assertEqual(result.returncode, 1)
        self.assertIn("swift_singleton_baseline_drift", result.stdout)

    def test_reformatted_baselined_swift_line_fails_closed(self):
        def mutate(fixture):
            target = fixture / "apps/macos/DockBridge/Views/Main/MainView.swift"
            source = target.read_text()
            line = "settingsConfig = AppSettingsService.shared.loadConfig()"
            self.assertIn(line, source)
            target.write_text(source.replace(line, "settingsConfig  = AppSettingsService.shared.loadConfig()", 1))

        result = self.with_fixture(mutate)
        self.assertEqual(result.returncode, 1)
        self.assertIn("swift_singleton_baseline_drift", result.stdout)

    def test_new_rust_dependency_inversion_fails_with_guidance(self):
        def mutate(fixture):
            target = fixture / "crates/core/src/sftp/path.rs"
            target.write_text("use crate::transfer::TransferManager;\n" + target.read_text())

        result = self.with_fixture(mutate)
        self.assertEqual(result.returncode, 1)
        self.assertIn("dependency-free module", result.stdout)
        self.assertIn("rust_sftp_to_transfer", result.stdout)

    def test_rust_transfer_module_import_fails(self):
        def mutate(fixture):
            target = fixture / "crates/core/src/sftp/path.rs"
            target.write_text("use crate::transfer;\n" + target.read_text())

        result = self.with_fixture(mutate)
        self.assertEqual(result.returncode, 1)
        self.assertIn("rust_sftp_to_transfer", result.stdout)

    def test_legacy_overwrite_exception_is_exact_and_pinned(self):
        client = ROOT / "crates/core/src/sftp/client.rs"
        self.assertIn("use crate::transfer::TransferOverwritePolicy;", client.read_text())

        def mutate(fixture):
            target = fixture / "crates/core/src/sftp/path.rs"
            target.write_text("pub use crate::transfer::TransferOverwritePolicy;\n" + target.read_text())

        result = self.with_fixture(mutate)
        self.assertEqual(result.returncode, 1)
        self.assertIn("rust_sftp_to_transfer", result.stdout)

    def test_legacy_overwrite_exception_does_not_cover_other_files(self):
        def mutate(fixture):
            target = fixture / "crates/core/src/sftp/path.rs"
            target.write_text("use crate::transfer::TransferOverwritePolicy;\n" + target.read_text())

        result = self.with_fixture(mutate)
        self.assertEqual(result.returncode, 1)
        self.assertIn("rust_sftp_to_transfer", result.stdout)

    def test_removed_rust_legacy_import_fails_as_drift(self):
        def mutate(fixture):
            target = fixture / "crates/core/src/sftp/client.rs"
            source = target.read_text()
            line = "use crate::transfer::TransferOverwritePolicy;"
            self.assertIn(line, source)
            target.write_text(source.replace(line + "\n", "", 1))

        result = self.with_fixture(mutate)
        self.assertEqual(result.returncode, 1)
        self.assertIn("rust_transfer_baseline_drift", result.stdout)

    def test_double_slash_inside_string_does_not_hide_singleton_use(self):
        def mutate(fixture):
            target = fixture / "apps/macos/DockBridge/Views/Settings/SettingsView.swift"
            target.write_text(
                target.read_text()
                + '\nlet example = "https://example.invalid"; AppSettingsService.shared.loadConfig()\n'
            )

        result = self.with_fixture(mutate)
        self.assertEqual(result.returncode, 1)
        self.assertIn("swift_service_singleton", result.stdout)

    def test_comments_and_string_contents_are_not_scanned(self):
        def mutate(fixture):
            swift_target = fixture / "apps/macos/DockBridge/Views/Settings/SettingsView.swift"
            swift_target.write_text(
                swift_target.read_text()
                + '\nlet documentationExample = "AppSettingsService.shared"\n'
                + '/* AppSettingsService.shared.loadConfig() */\n'
            )
            rust_target = fixture / "crates/core/src/sftp/path.rs"
            rust_target.write_text(
                "/* use crate::transfer::TransferManager; */\n" + rust_target.read_text()
            )

        result = self.with_fixture(mutate)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
