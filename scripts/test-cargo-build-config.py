#!/usr/bin/env python3
"""Keep Cargo build performance settings aligned with actual artifact consumers."""
from pathlib import Path
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[1]


class CargoBuildConfigTests(unittest.TestCase):
    def test_dev_profile_limits_debuginfo_to_line_tables(self) -> None:
        manifest = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
        self.assertEqual(manifest["profile"]["dev"]["debug"], "line-tables-only")

    def test_release_profile_uses_thin_lto(self) -> None:
        manifest = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
        self.assertEqual(manifest["profile"]["release"]["lto"], "thin")

    def test_uniffi_builds_only_consumed_static_and_rust_libraries(self) -> None:
        manifest = tomllib.loads((ROOT / "crates/uniffi/Cargo.toml").read_text(encoding="utf-8"))
        crate_types = manifest["lib"]["crate-type"]
        self.assertEqual(crate_types, ["staticlib", "lib"])
        self.assertNotIn("cdylib", crate_types)

        project_yml = (ROOT / "apps/macos/project.yml").read_text(encoding="utf-8")
        self.assertIn("target/$(RUST_PROFILE)/libdockbridge_uniffi.a", project_yml)
        self.assertNotIn("libdockbridge_uniffi.dylib", project_yml)


if __name__ == "__main__":
    unittest.main()
