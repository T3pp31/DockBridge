#!/usr/bin/env python3
"""Exercise the real generation/build scripts with fake Cargo and bindgen only."""
import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import unittest

SCRIPTS = pathlib.Path(__file__).resolve().parent
CARGO = r'''#!/usr/bin/env python3
import json
import os
import pathlib
import subprocess
import sys

args = sys.argv[1:]
with open(os.environ["MOCK_EVENTS"], "a") as events:
    events.write(json.dumps(["cargo", args]) + "\n")
if args[0] == "build":
    if os.environ.get("MOCK_BUILD_FAILURE") == "1":
        sys.exit("fixture build failed")
    directory = pathlib.Path(os.environ["CARGO_TARGET_DIR"])
    if "--target" in args:
        directory /= args[args.index("--target") + 1]
    directory /= "release" if "--release" in args else "debug"
    directory.mkdir(parents=True, exist_ok=True)
    library = directory / "libdockbridge_uniffi.a"
    if os.environ.get("MOCK_REUSE_OUTPUTS") != "1" or not library.exists():
        library.write_text(pathlib.Path("crates/uniffi/api.txt").read_text())
elif args[0] == "run":
    sys.exit(subprocess.run([os.environ["MOCK_BINDGEN"],
                             *args[args.index("--") + 1:]]).returncode)
else:
    sys.exit("unexpected cargo command")
'''
BINDGEN = r'''#!/usr/bin/env python3
import json
import os
import pathlib
import sys

args = sys.argv[1:]
with open(os.environ["MOCK_EVENTS"], "a") as events:
    events.write(json.dumps(["bindgen", args]) + "\n")
library = pathlib.Path(args[args.index("--library") + 1])
out = pathlib.Path(args[args.index("--out-dir") + 1])
out.mkdir(parents=True, exist_ok=True)
if os.environ.get("MOCK_REUSE_OUTPUTS") == "1" and (out / "DockBridgeUniffi.swift").exists():
    sys.exit(0)
source = "// API: " + library.read_text() + "\n" + """    public static func lift(_ buf: RustBuffer) throws -> SwiftType {
        var reader = createReader(data: Data(rustBuffer: buf))
        let value = try read(from: &reader)
        if hasRemaining(reader) {
            throw UniffiInternalError.incompleteData
        }
        buf.deallocate()
        return value
    }
    public static func lower(_ value: String) -> RustBuffer {
        return value.utf8CString.withUnsafeBufferPointer { ptr in
            // The swift string gives us int8_t, we want uint8_t.
            ptr.withMemoryRebound(to: UInt8.self) { ptr in
                // The swift string gives us a trailing null byte, we don't want it.
                let buf = UnsafeBufferPointer(rebasing: ptr.prefix(upTo: ptr.count - 1))
                return RustBuffer.from(buf)
            }
        }
    }
    public static func read(from buf: inout (data: Data, offset: Data.Index)) throws -> String {
        let len: Int32 = try readInt(&buf)
        // See `lift` above for why we avoid Foundation's NSString-backed decoder here.
        return String(decoding: try readBytes(&buf, count: Int(len)), as: UTF8.self)
    }"""
if os.environ.get("MOCK_DUPLICATE_SWIFT") == "1":
    source += source
if os.environ.get("MOCK_DRIFTED_STRING") == "1":
    source = source.replace("return String(decoding: try readBytes", "return String(decoding: try otherRead")
(out / "DockBridgeUniffi.swift").write_text(source)
(out / "dockbridge_uniffiFFI.h").write_text("fixture header: " + library.read_text())
(out / "dockbridge_uniffiFFI.modulemap").write_text("fixture modulemap: " + library.read_text())
'''


class GenerateUniffiTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="generate uniffi ")
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name) / "repo"
        (self.root / "scripts").mkdir(parents=True)
        for script in ("generate-uniffi.sh", "build-rust.sh", "uniffi-mtime-guard.py"):
            shutil.copy2(SCRIPTS / script, self.root / "scripts" / script)
        source = self.root / "crates/uniffi/api.txt"
        source.parent.mkdir(parents=True)
        source.write_text("current API")
        self.out = self.root / "apps/macos/DockBridge/Generated"
        self.events_path = self.root / "events.jsonl"
        self.env = os.environ.copy()
        self.env.pop("DOCKBRIDGE_SKIP_HOST_BUILD", None)
        self.env.update({
            "HOME": str(self.root / "home"),
            "CARGO_TARGET_DIR": str(self.root / "custom target"),
            "MOCK_EVENTS": str(self.events_path),
            "MOCK_BINDGEN": str(self.root / "fake-bindgen"),
        })
        self.executable(self.root / "home/.cargo/bin/cargo", CARGO)
        self.executable(self.root / "fake-bindgen", BINDGEN)

    def executable(self, path, content):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)
        path.chmod(0o755)

    @property
    def target_dir(self):
        return pathlib.Path(self.env.get("CARGO_TARGET_DIR", self.root / "target"))

    def library(self, target="", profile="release"):
        directory = "release" if profile == "release" else "debug"
        return self.target_dir / target / directory / "libdockbridge_uniffi.a"

    def seed_library(self, target="", profile="release", contents="stale API"):
        library = self.library(target, profile)
        library.parent.mkdir(parents=True, exist_ok=True)
        library.write_text(contents)
        return library

    def cache_bindgen(self):
        self.executable(self.target_dir / "debug/uniffi-bindgen", BINDGEN)

    def generate(self, *args):
        return subprocess.run(
            ["bash", str(self.root / "scripts/generate-uniffi.sh"), *args],
            env=self.env, capture_output=True, text=True, timeout=10)

    def events(self):
        if not self.events_path.exists():
            return []
        return [json.loads(line) for line in self.events_path.read_text().splitlines()]

    def assert_generated(self, result, target="", profile="release", api="current API"):
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        source = (self.out / "DockBridgeUniffi.swift").read_text()
        self.assertIn("// API: " + api, source)
        self.assertIn("value.withUTF8 { RustBuffer.from($0) }", source)
        self.assertIn("buf.data.withUnsafeBytes", source)
        self.assertEqual(self.events()[-1], ["bindgen", [
            "generate", "--library", str(self.library(target, profile)),
            "--language", "swift", "--out-dir", str(self.out),
        ]])

    def test_backports_fail_closed_on_drift_or_duplicates(self):
        self.cache_bindgen()
        for key, label in (("MOCK_DRIFTED_STRING", "FfiConverterString.read"),
                           ("MOCK_DUPLICATE_SWIFT", "RustBuffer.lift")):
            with self.subTest(key=key):
                self.env[key] = "1"
                result = self.generate()
                self.env.pop(key)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"{label} pattern changed or is ambiguous", result.stderr)
                self.assertFalse((self.root / "target/release/uniffi-artifacts.stamp").exists())
                source = (self.out / "DockBridgeUniffi.swift").read_text()
                self.assertNotIn("defer { buf.deallocate() }", source)

    def test_existing_library_is_refreshed_before_cached_bindgen(self):
        for target in ("", "aarch64-apple-darwin"):
            for profile in ("release", "debug", "dev"):
                with self.subTest(target=target, profile=profile):
                    self.events_path.unlink(missing_ok=True)
                    self.seed_library(target, profile)
                    self.cache_bindgen()
                    result = self.generate(target, profile)
                    self.assert_generated(result, target, profile)
                    flags = ["--release"] if profile == "release" else ["--profile", "dev"]
                    target_flags = ["--target", target] if target else []
                    self.assertEqual(self.events()[0], ["cargo", [
                        "build", "-p", "dockbridge-uniffi", *target_flags, *flags,
                    ]])
                    self.assertEqual(len(self.events()), 2)

    def test_changed_api_is_reflected_on_second_generation(self):
        self.cache_bindgen()
        self.assert_generated(self.generate())
        artifacts = [
            self.out / "DockBridgeUniffi.swift",
            self.out / "Headers/dockbridge_uniffiFFI.h",
            self.out / "Headers/module.modulemap",
        ]
        for artifact in artifacts:
            os.utime(artifact, (100, 100))
        (self.root / "crates/uniffi/api.txt").write_text("updated API with new function")
        self.events_path.unlink()
        result = self.generate()
        self.assert_generated(result, api="updated API with new function")
        self.assertEqual(self.events()[0][1][0], "build")
        for artifact in artifacts:
            self.assertGreater(artifact.stat().st_mtime, 100, artifact)

    def test_successful_noop_build_refreshes_library_stamp_without_relinking(self):
        self.env["CARGO_TARGET_DIR"] = str(self.root / "target")
        library = self.seed_library(contents="current API")
        os.utime(library, (100, 100))
        self.cache_bindgen()
        self.env["MOCK_REUSE_OUTPUTS"] = "1"

        result = self.generate()

        self.assert_generated(result)
        self.assertEqual(library.stat().st_mtime, 100)
        self.assertGreater(pathlib.Path(str(library) + ".build.stamp").stat().st_mtime, 100)
        check = self.check_artifacts(profile="release")
        self.assertEqual(check.returncode, 0, check.stdout + check.stderr)

    def test_missing_library_and_default_target_directory(self):
        self.env.pop("CARGO_TARGET_DIR")
        self.cache_bindgen()
        self.assert_generated(self.generate())
        self.assertEqual(self.events()[0][1], ["build", "-p", "dockbridge-uniffi", "--release"])

    def test_existing_library_is_refreshed_before_cargo_run_fallback(self):
        for profile in ("release", "debug", "dev"):
            with self.subTest(profile=profile):
                self.events_path.unlink(missing_ok=True)
                self.seed_library(profile=profile)
                result = self.generate("", profile)
                self.assert_generated(result, profile=profile)
                self.assertEqual(self.events()[0][1][0], "build")
                self.assertEqual(self.events()[1][1], [
                    "run", "-p", "dockbridge-uniffi", "--features", "cli",
                    "--bin", "uniffi-bindgen", "--profile", "dev", "--", *self.events()[2][1],
                ])

    def test_failed_build_stops_before_generation_even_with_existing_library(self):
        self.seed_library()
        self.cache_bindgen()
        self.out.mkdir(parents=True)
        swift = self.out / "DockBridgeUniffi.swift"
        swift.write_text("previous bindings")
        self.env["MOCK_BUILD_FAILURE"] = "1"
        result = self.generate()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("fixture build failed", result.stderr)
        self.assertEqual([event[1][0] for event in self.events()], ["build"])
        self.assertEqual(swift.read_text(), "previous bindings")

    def test_explicit_host_build_skip_preserves_prebuilt_universal_library(self):
        library = self.seed_library(contents="prebuilt universal API")
        self.cache_bindgen()
        self.env["DOCKBRIDGE_SKIP_HOST_BUILD"] = "1"
        result = self.generate()
        self.assert_generated(result, api="prebuilt universal API")
        self.assertEqual(library.read_text(), "prebuilt universal API")
        self.assertEqual(len(self.events()), 1)

    def test_host_build_skip_does_not_skip_explicit_target(self):
        target = "x86_64-apple-darwin"
        self.seed_library(target)
        self.cache_bindgen()
        self.env["DOCKBRIDGE_SKIP_HOST_BUILD"] = "1"
        result = self.generate(target)
        self.assert_generated(result, target)
        self.assertEqual(self.events()[0][1][0], "build")

    def test_unsupported_profile_fails_before_build_or_generation(self):
        result = self.generate("", "unsupported")
        self.assertEqual(result.returncode, 1)
        self.assertIn("unsupported profile", result.stderr)
        self.assertEqual(self.events(), [])

    def seed_artifact_check_fixture(self):
        input_paths = [
            self.root / "Cargo.toml",
            self.root / "crates/core/src/nested.rs",
            self.root / "vendor/fork/src/lib.rs",
            self.root / "scripts/build-rust.sh",
            self.root / "scripts/generate-uniffi.sh",
            self.root / "scripts/uniffi-mtime-guard.py",
        ]
        for path in input_paths:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("input\n")
            os.utime(path, (100, 100))

        output_paths = [
            self.root / "target/debug/libdockbridge_uniffi.a",
            self.out / "DockBridgeUniffi.swift",
            self.out / "Headers/dockbridge_uniffiFFI.h",
            self.out / "Headers/module.modulemap",
            self.root / "target/debug/uniffi-artifacts.stamp",
            self.root / "target/debug/libdockbridge_uniffi.a.build.stamp",
        ]
        for path in output_paths:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("output\n")
            os.utime(path, (200, 200))
        return input_paths, output_paths

    def check_artifacts(self, profile="debug"):
        return subprocess.run(
            [sys.executable, str(SCRIPTS / "check-uniffi-artifacts.py"), str(self.root), profile],
            capture_output=True, text=True, timeout=10,
        )

    def test_check_uniffi_artifacts_accepts_current_outputs(self):
        self.seed_artifact_check_fixture()
        result = self.check_artifacts()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_check_uniffi_artifacts_accepts_fresh_library_without_build_stamp(self):
        _, outputs = self.seed_artifact_check_fixture()
        outputs[5].unlink()
        result = self.check_artifacts()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_check_uniffi_artifacts_rejects_missing_outputs(self):
        self.seed_artifact_check_fixture()
        (self.root / "target/debug/libdockbridge_uniffi.a").unlink()
        result = self.check_artifacts()
        self.assertEqual(result.returncode, 1)
        self.assertIn("missing:", result.stderr)
        self.assertIn("./scripts/generate-uniffi.sh", result.stderr)

    def test_check_uniffi_artifacts_rejects_stale_outputs(self):
        inputs, _ = self.seed_artifact_check_fixture()
        os.utime(inputs[1], (300, 300))
        result = self.check_artifacts()
        self.assertEqual(result.returncode, 1)
        self.assertIn("newest input for artifact stamp:", result.stderr)

    def test_check_uniffi_artifacts_accepts_old_identical_bindings_with_fresh_stamp_and_library(self):
        _, outputs = self.seed_artifact_check_fixture()
        for artifact in outputs[1:4]:
            os.utime(artifact, (150, 150))
        result = self.check_artifacts()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_check_uniffi_artifacts_allows_generation_script_newer_than_library(self):
        inputs, outputs = self.seed_artifact_check_fixture()
        os.utime(self.root / "scripts/generate-uniffi.sh", (180, 180))
        os.utime(outputs[0], (150, 150))
        os.utime(outputs[-1], (200, 200))
        result = self.check_artifacts()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_check_uniffi_artifacts_accepts_fresh_library_with_stale_build_stamp(self):
        inputs, outputs = self.seed_artifact_check_fixture()
        os.utime(inputs[1], (180, 180))
        os.utime(outputs[5], (150, 150))
        result = self.check_artifacts()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_check_uniffi_artifacts_rejects_library_when_library_and_stamp_are_stale(self):
        inputs, outputs = self.seed_artifact_check_fixture()
        os.utime(inputs[1], (180, 180))
        os.utime(outputs[0], (150, 150))
        os.utime(outputs[5], (149, 149))
        result = self.check_artifacts()
        self.assertEqual(result.returncode, 1)
        self.assertIn("stale static library:", result.stderr)
        self.assertNotIn("stale artifact stamp:", result.stderr)

    def test_check_uniffi_artifacts_rejects_stale_stamp_even_with_fresh_library(self):
        inputs, outputs = self.seed_artifact_check_fixture()
        os.utime(inputs[1], (180, 180))
        os.utime(outputs[4], (150, 150))
        result = self.check_artifacts()
        self.assertEqual(result.returncode, 1)
        self.assertIn("stale artifact stamp:", result.stderr)
        self.assertNotIn("stale static library build stamp:", result.stderr)

    def test_check_uniffi_artifacts_ignores_cli_only_changes(self):
        self.seed_artifact_check_fixture()
        cli_source = self.root / "crates/cli/src/main.rs"
        cli_source.parent.mkdir(parents=True, exist_ok=True)
        cli_source.write_text("fn main() {}\n")
        os.utime(cli_source, (300, 300))
        result = self.check_artifacts()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_generation_preserves_identical_output_mtimes_and_refreshes_stamp(self):
        self.cache_bindgen()
        self.assert_generated(self.generate())
        artifacts = [
            self.out / "DockBridgeUniffi.swift",
            self.out / "Headers/dockbridge_uniffiFFI.h",
            self.out / "Headers/module.modulemap",
        ]
        stamp = self.root / "target/release/uniffi-artifacts.stamp"
        for artifact in [*artifacts, stamp]:
            os.utime(artifact, (100, 100))
        self.env["MOCK_REUSE_OUTPUTS"] = "1"
        result = self.generate()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for artifact in artifacts:
            self.assertEqual(artifact.stat().st_mtime, 100, artifact)
        self.assertGreater(stamp.stat().st_mtime, 100)

    def test_target_triple_generation_writes_stamp_to_xcode_visible_profile_directory(self):
        target = "x86_64-apple-darwin"
        self.seed_library(target)
        self.cache_bindgen()
        result = self.generate(target)
        self.assert_generated(result, target)
        self.assertTrue((self.root / "target/release/uniffi-artifacts.stamp").is_file())
        self.assertFalse((self.target_dir / target / "release/uniffi-artifacts.stamp").exists())

    def test_xcode_project_verifies_prebuilt_uniffi_artifacts_in_sandbox(self):
        repo_root = SCRIPTS.parent
        project_yml = (repo_root / "apps/macos/project.yml").read_text()
        pbxproj = (repo_root / "apps/macos/DockBridge.xcodeproj/project.pbxproj").read_text()
        self.assertIn("ENABLE_USER_SCRIPT_SANDBOXING: YES", project_yml)
        self.assertIn("USE_RECURSIVE_SCRIPT_INPUTS_IN_SCRIPT_PHASES: YES", project_yml)
        self.assertIn("name: Verify Rust Artifacts", project_yml)
        self.assertIn("scripts/check-uniffi-artifacts.py", project_yml)
        self.assertNotIn("discoveredDependencyFile", project_yml)
        self.assertIn("RUST_PROFILE: debug", project_yml)
        self.assertIn("RUST_PROFILE: release", project_yml)
        self.assertIn("target/$(RUST_PROFILE)/libdockbridge_uniffi.a", project_yml)
        self.assertIn("target/$(RUST_PROFILE)/uniffi-artifacts.verified", project_yml)
        self.assertIn("name: Sync Rust Library Link Input", project_yml)
        self.assertIn("RustLibraryLinkInput.swift", project_yml)
        self.assertIn('name = "Verify Rust Artifacts";', pbxproj)
        self.assertNotIn("alwaysOutOfDate = 1;", pbxproj)
        self.assertEqual(pbxproj.count("ENABLE_USER_SCRIPT_SANDBOXING = YES;"), 2)
        self.assertEqual(pbxproj.count("USE_RECURSIVE_SCRIPT_INPUTS_IN_SCRIPT_PHASES = YES;"), 2)

    def test_xcode_project_excludes_raw_uniffi_headers_from_generated_group(self):
        repo_root = SCRIPTS.parent
        project_yml = (repo_root / "apps/macos/project.yml").read_text()
        pbxproj = (repo_root / "apps/macos/DockBridge.xcodeproj/project.pbxproj").read_text()
        self.assertIn('"Generated/*.h"', project_yml)
        self.assertIn('"Generated/*.modulemap"', project_yml)
        # Raw gitignored bindgen outputs under Generated/ must not appear as
        # PBXFileReference entries; headers resolve via Generated/Headers.
        self.assertNotIn("path = dockbridge_uniffiFFI.h;", pbxproj)
        self.assertNotIn("path = dockbridge_uniffiFFI.modulemap;", pbxproj)
        self.assertIn("path = DockBridgeUniffi.swift;", pbxproj)
        self.assertIn("$(PROJECT_DIR)/DockBridge/Generated/Headers", pbxproj)


if __name__ == "__main__":
    unittest.main()
