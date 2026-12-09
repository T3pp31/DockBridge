#!/usr/bin/env python3
import importlib.util
import pathlib
import subprocess
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "scripts/check-architecture.py"


def load_checker():
    spec = importlib.util.spec_from_file_location("check_architecture", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


CHECKER = load_checker()


def run_fixture(fixture: pathlib.Path):
    return subprocess.run(
        [sys.executable, str(SCRIPT), "--root", str(fixture)],
        cwd=ROOT,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        timeout=10,
    )


def write(path: pathlib.Path, contents: str):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(contents)


def make_fixture(tempdir: str):
    fixture = pathlib.Path(tempdir) / "fixture"
    swift_root = fixture / "apps/macos/DockBridge"
    for (relative, line), count in sorted(CHECKER.SWIFT_SINGLETON_BASELINE.items()):
        path = swift_root / relative
        existing = path.read_text() if path.exists() else ""
        write(path, existing + (line + "\n") * count)
    rust_root = fixture / "crates/core/src/sftp"
    write(rust_root / "path.rs", "")
    write(rust_root / "client.rs", "")
    return fixture


class ArchitectureLintTests(unittest.TestCase):
    def with_fixture(self, mutate):
        with tempfile.TemporaryDirectory() as temp:
            fixture = make_fixture(temp)
            mutate(fixture)
            return run_fixture(fixture)

    def assert_fails_with(self, mutate, rule: str):
        result = self.with_fixture(mutate)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(rule, result.stdout)
        return result

    def test_new_swift_singleton_use_fails_with_guidance(self):
        def mutate(fixture):
            target = fixture / "apps/macos/DockBridge/Views/Settings/SettingsView.swift"
            target.write_text(target.read_text() + "\nlet bad = AppSettingsService.shared.loadConfig()\n")

        result = self.assert_fails_with(mutate, "swift_service_singleton")
        self.assertIn("Inject a protocol-typed dependency", result.stdout)

    def test_new_service_or_manager_singleton_shape_fails(self):
        def mutate(fixture):
            target = fixture / "apps/macos/DockBridge/Views/Settings/SettingsView.swift"
            target.write_text(target.read_text() + "\nlet bad = NewUploadService.shared.load()\n")

        self.assert_fails_with(mutate, "swift_service_singleton")

    def test_multiline_swift_singleton_use_fails(self):
        def mutate(fixture):
            target = fixture / "apps/macos/DockBridge/Views/Settings/SettingsView.swift"
            target.write_text(
                target.read_text()
                + "\nlet bad = AppSettingsService\n    .shared\n    .loadConfig()\n"
            )

        self.assert_fails_with(mutate, "swift_service_singleton")

    def test_swift_interpolation_code_is_scanned(self):
        def mutate(fixture):
            target = fixture / "apps/macos/DockBridge/Views/Settings/SettingsView.swift"
            target.write_text(
                target.read_text()
                + '\nlet bad = "\\(AppSettingsService.shared.loadConfig())"\n'
            )

        self.assert_fails_with(mutate, "swift_service_singleton")

    def test_nested_strings_inside_swift_interpolation_are_not_scanned(self):
        def mutate(fixture):
            target = fixture / "apps/macos/DockBridge/Views/Settings/SettingsView.swift"
            target.write_text(
                target.read_text()
                + '\nlet example = "\\(flag ? \\"AppSettingsService.shared\\" : \\"none\\")"\n'
            )

        result = self.with_fixture(mutate)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_duplicate_baselined_swift_line_fails_by_count(self):
        def mutate(fixture):
            target = fixture / "apps/macos/DockBridge/Views/Main/MainView.swift"
            target.write_text(target.read_text() + "\nAppSettingsService.shared.saveConfig(config)\n")

        result = self.assert_fails_with(mutate, "swift_service_singleton")
        self.assertNotIn("swift_singleton_baseline_drift", result.stdout)

    def test_removed_baselined_swift_line_fails_as_drift(self):
        def mutate(fixture):
            target = fixture / "apps/macos/DockBridge/Views/Main/MainView.swift"
            source = target.read_text()
            line = "settingsConfig = AppSettingsService.shared.loadConfig()"
            self.assertIn(line, source)
            target.write_text(source.replace(line, "", 1))

        self.assert_fails_with(mutate, "swift_singleton_baseline_drift")

    def test_whitespace_only_baseline_reformat_passes(self):
        def mutate(fixture):
            target = fixture / "apps/macos/DockBridge/Views/Main/MainView.swift"
            source = target.read_text()
            line = "settingsConfig = AppSettingsService.shared.loadConfig()"
            self.assertIn(line, source)
            target.write_text(source.replace(line, "settingsConfig  =   AppSettingsService.shared.loadConfig()", 1))

        result = self.with_fixture(mutate)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_semantic_baseline_reformat_fails_closed(self):
        def mutate(fixture):
            target = fixture / "apps/macos/DockBridge/Views/Main/MainView.swift"
            source = target.read_text()
            line = "settingsConfig = AppSettingsService.shared.loadConfig()"
            self.assertIn(line, source)
            target.write_text(source.replace(line, "settingsConfig = AppSettingsService.shared.loadSettings()", 1))

        self.assert_fails_with(mutate, "swift_singleton_baseline_drift")

    def test_new_rust_dependency_inversion_fails_with_guidance(self):
        def mutate(fixture):
            target = fixture / "crates/core/src/sftp/path.rs"
            target.write_text("use crate::transfer::TransferManager;\n" + target.read_text())

        result = self.assert_fails_with(mutate, "rust_sftp_to_transfer")
        self.assertIn("dependency-free module", result.stdout)

    def test_grouped_multiline_rust_transfer_import_fails(self):
        def mutate(fixture):
            target = fixture / "crates/core/src/sftp/path.rs"
            target.write_text(
                "use crate::{\n    sftp::Foo,\n    transfer::TransferManager,\n};\n"
                + target.read_text()
            )

        self.assert_fails_with(mutate, "rust_sftp_to_transfer")

    def test_nested_non_root_transfer_group_does_not_fail(self):
        def mutate(fixture):
            target = fixture / "crates/core/src/sftp/path.rs"
            target.write_text(
                "use crate::{sftp::transfer::Foo, transfer_overwrite::Policy};\n"
                + target.read_text()
            )

        result = self.with_fixture(mutate)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_rust_char_literal_does_not_hide_transfer_import(self):
        def mutate(fixture):
            target = fixture / "crates/core/src/sftp/path.rs"
            target.write_text(
                r'''let quote = '"';''' + "\n"
                + r'''let escaped_quote = '\"';''' + "\n"
                + r'''let byte_quote = b'"';''' + "\n"
                + "use crate::transfer::TransferManager;\n"
                + target.read_text()
            )

        self.assert_fails_with(mutate, "rust_sftp_to_transfer")

    def test_legacy_overwrite_import_in_client_fails(self):
        client = ROOT / "crates/core/src/sftp/client.rs"
        self.assertNotIn("use crate::transfer::TransferOverwritePolicy;", client.read_text())

        def mutate(fixture):
            target = fixture / "crates/core/src/sftp/client.rs"
            target.write_text("use crate::transfer::TransferOverwritePolicy;\n" + target.read_text())

        self.assert_fails_with(mutate, "rust_sftp_to_transfer")

    def test_legacy_overwrite_import_in_other_file_fails(self):
        def mutate(fixture):
            target = fixture / "crates/core/src/sftp/path.rs"
            target.write_text("use crate::transfer::TransferOverwritePolicy;\n" + target.read_text())

        self.assert_fails_with(mutate, "rust_sftp_to_transfer")

    def test_double_slash_inside_string_does_not_hide_singleton_use(self):
        def mutate(fixture):
            target = fixture / "apps/macos/DockBridge/Views/Settings/SettingsView.swift"
            target.write_text(
                target.read_text()
                + '\nlet example = "https://example.invalid"; AppSettingsService.shared.loadConfig()\n'
            )

        self.assert_fails_with(mutate, "swift_service_singleton")

    def test_comments_and_string_contents_are_not_scanned(self):
        def mutate(fixture):
            swift_target = fixture / "apps/macos/DockBridge/Views/Settings/SettingsView.swift"
            swift_target.write_text(
                swift_target.read_text()
                + '\nlet documentationExample = "AppSettingsService.shared"\n'
                + '// AppSettingsService.shared.loadConfig()\n'
                + '/* AppSettingsService.shared.loadConfig() */\n'
                + 'let multiline = """\nAppSettingsService.shared\n"""\n'
                + 'let raw = #"AppSettingsService.shared"#\n'
            )
            rust_target = fixture / "crates/core/src/sftp/path.rs"
            rust_target.write_text(
                "/* use crate::transfer::TransferManager; */\n"
                + '// use crate::transfer::TransferManager;\n'
                + 'let text = r#"use crate::transfer::TransferManager;"#;\n'
                + rust_target.read_text()
            )

        result = self.with_fixture(mutate)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_code_after_raw_strings_is_still_scanned(self):
        def mutate(fixture):
            swift_target = fixture / "apps/macos/DockBridge/Views/Settings/SettingsView.swift"
            swift_target.write_text(
                swift_target.read_text()
                + '\nlet raw = #"AppSettingsService.shared"#\n'
                + 'let bad = AppSettingsService.shared.loadConfig()\n'
            )
            rust_target = fixture / "crates/core/src/sftp/path.rs"
            rust_target.write_text(
                'let text = r#"use crate::transfer::TransferManager;"#;\n'
                + "use crate::transfer::TransferManager;\n"
                + rust_target.read_text()
            )

        result = self.with_fixture(mutate)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("swift_service_singleton", result.stdout)
        self.assertIn("rust_sftp_to_transfer", result.stdout)

    def test_rust_stale_baseline_drift_is_detected(self):
        checker = load_checker()
        checker.RUST_TRANSFER_BASELINE = {
            ("sftp/path.rs", "use crate::transfer::TransferManager;"): 1,
        }
        with tempfile.TemporaryDirectory() as temp:
            fixture = make_fixture(temp)
            violations = checker.scan(fixture)
        self.assertTrue(
            any("rust_transfer_baseline_drift" in violation for violation in violations),
            "\n".join(violations),
        )


if __name__ == "__main__":
    unittest.main()
