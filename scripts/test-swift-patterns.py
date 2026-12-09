#!/usr/bin/env python3
"""Tests for the deterministic Swift pattern guard."""
import importlib.util
import pathlib
import subprocess
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "scripts/check-swift-patterns.py"
SPEC = importlib.util.spec_from_file_location("check_swift_patterns", SCRIPT)
CHECK_MODULE = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = CHECK_MODULE
SPEC.loader.exec_module(CHECK_MODULE)


def write_fixture(root: pathlib.Path, relative: str, source: str) -> None:
    path = root / "apps/macos/DockBridge" / relative
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(source)


class SwiftPatternGuardTests(unittest.TestCase):
    def run_guard(self, root: pathlib.Path):
        return subprocess.run(
            [sys.executable, str(SCRIPT), str(root)],
            capture_output=True,
            text=True,
            timeout=5,
        )

    def test_repository_sources_pass(self):
        result = self.run_guard(ROOT)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("swift pattern check passed", result.stdout)

    def test_product_code_violations_fail_with_agent_guidance(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_fixture(
                root,
                "ViewModels/ExampleViewModel.swift",
                "func load() {\n    print(\"debug\")\n    // TODO: later\n    Task.detached { }\n    do { } catch { }\n}\n",
            )
            result = self.run_guard(root)
            self.assertEqual(result.returncode, 1)
            self.assertIn("Use BlockingWork", result.stdout)
            self.assertIn("typed error propagation", result.stdout)
            self.assertIn("Fix the root cause", result.stdout)
            self.assertIn("empty catch", result.stdout)
            self.assertIn("4 violation(s)", result.stderr)

    def test_encapsulation_boundary_and_generated_code_are_exempt(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_fixture(
                root,
                "Services/BlockingWork.swift",
                "enum BlockingWork { static func run() async { await Task.detached { }.value } }\n",
            )
            write_fixture(
                root,
                "Generated/DockBridgeUniffi.swift",
                "print(\"generated\")\n// TODO generated\n",
            )
            result = self.run_guard(root)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_boundary_exemption_does_not_hide_other_rules(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_fixture(
                root,
                "Services/BlockingWork.swift",
                "enum BlockingWork {\n    // TODO: fix\n    static func run() async { await Task.detached { }.value }\n}\n",
            )
            result = self.run_guard(root)
            self.assertEqual(result.returncode, 1)
            self.assertIn("no_todo_comment", result.stdout)
            self.assertNotIn("no_direct_task_detached", result.stdout)

    def test_strings_and_comments_do_not_trigger_code_rules(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_fixture(
                root,
                "ViewModels/ExampleViewModel.swift",
                "func load() {\n"
                "    let message = \"print(\\\"debug\\\") TODO FIXME HACK do { } catch { }\"\n"
                "    // print(\"debug\") and do { } catch { } are prose here\n"
                "    /* Task.detached { } in prose */\n"
                "}\n",
            )
            result = self.run_guard(root)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_todo_rule_scans_comments_but_not_strings(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_fixture(root, "ViewModels/ExampleViewModel.swift", "// TODO: fix this\n")
            result = self.run_guard(root)
            self.assertEqual(result.returncode, 1)
            self.assertIn("no_todo_comment", result.stdout)

        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_fixture(root, "ViewModels/ExampleViewModel.swift", "let message = \"TODO: fixture\"\n")
            result = self.run_guard(root)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_comment_only_catch_is_still_empty(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_fixture(
                root,
                "ViewModels/ExampleViewModel.swift",
                "do { try load() } catch {\n    // intentionally ignored\n}\n",
            )
            result = self.run_guard(root)
            self.assertEqual(result.returncode, 1)
            self.assertIn("no_empty_catch", result.stdout)

    def test_allowed_files_are_generic_for_every_rule(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_fixture(root, "Services/AllowedPrint.swift", "print(\"allowed\")\n")
            rule = CHECK_MODULE.Rule(
                "no_print_test",
                CHECK_MODULE.re.compile(r"\bprint\s*\("),
                "test message",
                frozenset({"Services/AllowedPrint.swift"}),
            )
            self.assertEqual(CHECK_MODULE.check(root, rules=(rule,)), [])

    def test_layer_boundary_and_encapsulation_rules_enforce_guidance(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_fixture(root, "Models/BadModel.swift", "import SwiftUI\nstruct M {}\n")
            write_fixture(
                root,
                "Views/BadView.swift",
                "func f() async {\n"
                "    try? await Task.sleep(for: .seconds(1))\n"
                "    NSWorkspace.shared.open(URL(fileURLWithPath: \"/\"))\n"
                "    _ = FileManager.default.currentDirectoryPath\n"
                "    let _: DockBridgeClient? = nil\n"
                "    DispatchQueue.main.async {}\n"
                "}\n",
            )
            result = self.run_guard(root)
            self.assertEqual(result.returncode, 1)
            self.assertIn("no_swiftui_in_models", result.stdout)
            self.assertIn("no_direct_task_sleep", result.stdout)
            self.assertIn("Inject AppClock", result.stdout)
            self.assertIn("no_direct_nsworkspace", result.stdout)
            self.assertIn("SystemWorkspaceService", result.stdout)
            self.assertIn("no_direct_filemanager_in_views", result.stdout)
            self.assertIn("no_direct_uniffi_client_in_views", result.stdout)
            self.assertIn("no_direct_dispatch_queue", result.stdout)

    def test_appclock_and_workspace_service_boundaries_are_exempt(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_fixture(
                root,
                "Services/AppClock.swift",
                "struct SystemAppClock { func sleep() async throws { try await Task.sleep(for: .seconds(1)) } }\n",
            )
            write_fixture(
                root,
                "Services/SystemWorkspaceService.swift",
                "enum SystemWorkspaceService { static func open(_ u: URL) { NSWorkspace.shared.open(u) } }\n",
            )
            result = self.run_guard(root)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_swiftlint_config_and_ci_invocation_are_pinned(self):
        config = (ROOT / ".swiftlint.yml").read_text()
        self.assertNotRegex(config, r"(?m)^disabled_rules:")
        only_rules = config.split("only_rules:\n", 1)[1].splitlines()
        self.assertEqual(
            [line.strip() for line in only_rules if line.strip()],
            ["- force_cast", "- force_try", "- force_unwrapping", "- unused_closure_parameter"],
        )
        workflow = (ROOT / ".github/workflows/ci.yml").read_text()
        invocation = "swiftlint-static lint --no-cache --force-exclude --strict --config .swiftlint.yml apps/macos/DockBridge"
        self.assertIn(invocation, workflow)
        self.assertIn('[[ ! -x "${RUNNER_TEMP}/swiftlint-linux/swiftlint-static" ]]', workflow)
        self.assertIn("apps/macos/DockBridge/Generated", config)


if __name__ == "__main__":
    unittest.main()
