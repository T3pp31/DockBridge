#!/usr/bin/env python3
"""Static contract tests for the macOS UI-level E2E harness."""
import pathlib
import re
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
MACOS = ROOT / "apps" / "macos"


def identifiers(path):
    return dict(re.findall(r'static let (\w+) = "([^"]+)"', path.read_text()))


class UIE2ETests(unittest.TestCase):
    def test_ui_target_is_wired_into_project_scheme_and_xcodeproj(self):
        project_yml = (MACOS / "project.yml").read_text()
        scheme = (MACOS / "DockBridge.xcodeproj/xcshareddata/xcschemes/DockBridge.xcscheme").read_text()
        pbxproj = (MACOS / "DockBridge.xcodeproj/project.pbxproj").read_text()

        self.assertRegex(project_yml, r"(?m)^  DockBridgeUITests:\n    type: bundle\.ui-testing$")
        self.assertIn("TEST_TARGET_NAME: DockBridge", project_yml)
        self.assertIn('BlueprintName = "DockBridgeUITests"', scheme)
        self.assertIn('parallelizable = "NO"', scheme)
        self.assertIn('"com.apple.product-type.bundle.ui-testing"', pbxproj)
        self.assertIn("DockBridgeUITests.xctest", pbxproj)
        self.assertIn("TEST_TARGET_NAME = DockBridge;", pbxproj)

    def test_ci_signing_defaults_support_ui_testing(self):
        action = (ROOT / ".github/actions/run-macos-tests/action.yml").read_text()
        self.assertRegex(action, r'code_sign_identity:.*\n(?:.*\n)*?    default: "-"')
        self.assertRegex(action, r'code_sign_required:.*\n(?:.*\n)*?    default: "YES"')
        self.assertRegex(action, r'code_sign_allowed:.*\n(?:.*\n)*?    default: "YES"')
        self.assertIn("DOCKBRIDGE_CODE_SIGN_ENTITLEMENTS=TestSupport/DockBridgeTest.entitlements", action)

    def test_ui_test_identifiers_stay_in_sync_with_app(self):
        app_ids = identifiers(MACOS / "DockBridge/UI/AccessibilityID.swift")
        test_ids = identifiers(MACOS / "DockBridgeUITests/UITestSupport.swift")
        self.assertTrue(test_ids)
        self.assertLessEqual(set(test_ids.items()), set(app_ids.items()))

    def test_launch_arguments_isolate_state_and_disable_external_side_effects(self):
        support = (MACOS / "DockBridgeUITests/UITestSupport.swift").read_text()
        for argument in ("-uiTestDataRoot", "-uiTestResetState", "-uiTestDisableUpdateCheck"):
            self.assertIn(argument, support)
        self.assertIn('.firstMatch', support)

    def test_launch_argument_keys_match_harness_keys(self):
        support = (MACOS / "DockBridgeUITests/UITestSupport.swift").read_text()
        harness = (MACOS / "DockBridge/Services/UITestHarness.swift").read_text()
        launch_keys = set(re.findall(r'"-(uiTest\w+)"', support))
        harness_keys = set(re.findall(r'forKey: "(uiTest\w+)"', harness))
        self.assertEqual({"uiTestDataRoot", "uiTestResetState", "uiTestDisableUpdateCheck"}, launch_keys)
        self.assertEqual(launch_keys, harness_keys)

    def test_readme_command_uses_test_entitlements(self):
        readme = (MACOS / "README.md").read_text()
        self.assertIn("DOCKBRIDGE_CODE_SIGN_ENTITLEMENTS=TestSupport/DockBridgeTest.entitlements", readme)

    def test_debug_harness_and_identifiers_are_compiled_into_app_target(self):
        pbxproj = (MACOS / "DockBridge.xcodeproj/project.pbxproj").read_text()
        for filename in ("AccessibilityID.swift", "UITestHarness.swift"):
            self.assertIn(f"/* {filename} */", pbxproj)
            self.assertIn(f"/* {filename} in Sources */", pbxproj)
        harness = (MACOS / "DockBridge/Services/UITestHarness.swift").read_text()
        self.assertTrue(harness.startswith("#if DEBUG"))
        self.assertIn("DockBridgeUITest", harness)
        self.assertIn("UITestHarness.isolatedAppSupportDirectory", (MACOS / "DockBridge/Services/AppSettingsService.swift").read_text())
        self.assertIn("ProfileCredentialStoring", harness)
        self.assertIn("ProfileEncryptionKeyStoring", harness)
        app = (MACOS / "DockBridge/App/DockBridgeApp.swift").read_text()
        self.assertIn("ProfileEncryptionService(keychain: keychain)", app)
        self.assertIn("ConnectionListViewModel(store: store, keychain: keychain", app)

    def test_test_entitlements_keep_sandbox_without_restricted_keychain_group(self):
        entitlements = (MACOS / "TestSupport/DockBridgeTest.entitlements").read_text()
        production_entitlements = (MACOS / "DockBridge/Resources/DockBridge.entitlements").read_text()
        self.assertIn("com.apple.security.app-sandbox", entitlements)
        self.assertIn("com.apple.security.network.client", entitlements)
        self.assertIn("com.apple.security.files.user-selected.executable", entitlements)
        self.assertIn("com.apple.security.files.user-selected.executable", production_entitlements)
        self.assertNotIn("keychain-access-groups", entitlements)
        project_yml = (MACOS / "project.yml").read_text()
        self.assertIn("CODE_SIGN_ENTITLEMENTS: $(DOCKBRIDGE_CODE_SIGN_ENTITLEMENTS)", project_yml)
        self.assertIn("DOCKBRIDGE_CODE_SIGN_ENTITLEMENTS: DockBridge/Resources/DockBridge.entitlements", project_yml)


if __name__ == "__main__":
    unittest.main()
