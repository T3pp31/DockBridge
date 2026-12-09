#!/usr/bin/env python3
"""Tests for scripts/generate-state-charts.py."""

from __future__ import annotations

import importlib.util
from pathlib import Path
import shutil
import sys
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT_PATH = REPO_ROOT / "scripts" / "generate-state-charts.py"

SPEC = importlib.util.spec_from_file_location("generate_state_charts", SCRIPT_PATH)
assert SPEC is not None and SPEC.loader is not None
MODULE = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = MODULE
SPEC.loader.exec_module(MODULE)


class StateChartGeneratorTests(unittest.TestCase):
    def test_extract_swift_enum_cases_handles_associated_values_and_methods(self) -> None:
        source = """
        enum DemoState: Equatable {
            case idle
            case running(progress: Double)
            case failed(String)

            var label: String {
                switch self {
                case .idle: return "Idle"
                case .running: return "Running"
                case .failed: return "Failed"
                }
            }
        }
        """
        self.assertEqual(
            MODULE.extract_swift_enum_cases(source, "DemoState"),
            ["idle", "running", "failed"],
        )

    def test_extract_rust_enum_variants_ignores_comments_and_struct_fields(self) -> None:
        source = """
        #[derive(Debug)]
        pub enum JobStatus {
            // Pending job
            Pending,
            Running,
            Failed {
                message: String,
            },
            Done,
        }
        """
        self.assertEqual(
            MODULE.extract_rust_enum_variants(source, "JobStatus"),
            ["Pending", "Running", "Failed", "Done"],
        )

    def test_drift_detection_fails_when_source_enum_adds_variant(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            target = root / "apps/macos/DockBridge/Models/ConnectionStatus.swift"
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(
                "enum ConnectionStatus {\n    case disconnected\n    case connecting(endpoint: String)\n    case connected(endpoint: String)\n    case reconnecting\n}\n",
                encoding="utf-8",
            )
            spec = MODULE.SPECS[0]
            errors = MODULE.validate_spec_against_source(root, spec)
            self.assertTrue(errors)
            self.assertIn("drifted", errors[0])

    def test_check_mode_fails_when_output_is_stale_and_passes_when_fresh(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            output = tmp_path / "state-charts.md"
            output.write_text("stale content\n", encoding="utf-8")

            stale_rc = MODULE.main(["--check", "--output", str(output)])
            self.assertNotEqual(stale_rc, 0)

            gen_rc = MODULE.main(["--output", str(output)])
            self.assertEqual(gen_rc, 0)

            fresh_rc = MODULE.main(["--check", "--output", str(output)])
            self.assertEqual(fresh_rc, 0)

    def test_repo_state_charts_are_up_to_date(self) -> None:
        rc = MODULE.main(["--check"])
        self.assertEqual(rc, 0)


if __name__ == "__main__":
    unittest.main()
