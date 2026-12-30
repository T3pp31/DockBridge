#!/usr/bin/env python3
"""Guard the release workflow's test gate (issue #1365).

A tag push does not run ci.yml, so release.yml must run the same tests
before publishing. These checks fail if the gate is removed or if the
release test steps drift from ci.yml.
"""
import pathlib
import re
import unittest

from workflow_steps import jobs, step

ROOT = pathlib.Path(__file__).resolve().parents[1]
WORKFLOWS = ROOT / ".github" / "workflows"
MACOS_TEST_ACTION = ROOT / ".github" / "actions" / "run-macos-tests" / "action.yml"
MACOS_TEST_ACTION_REF = "./.github/actions/run-macos-tests"
MACOS_DIAG_ACTION = ROOT / ".github" / "actions" / "upload-macos-test-diagnostics" / "action.yml"
MACOS_DIAG_ACTION_REF = "./.github/actions/upload-macos-test-diagnostics"


def permissions(job_text):
    inline = re.search(r"(?m)^    permissions:[ \t]*(\S+)[ \t]*$", job_text)
    if inline:
        return {"*": inline.group(1)}
    match = re.search(r"(?ms)^    permissions:\n(.*?)(?=^    (?:steps|outputs):|\Z)", job_text)
    if match is None:
        return None
    return dict(re.findall(r"(?m)^      ([A-Za-z-]+): (\S+)$", match.group(1)))


def block_lines(job_text, key):
    match = re.search(rf"(?ms)^          {re.escape(key)}: \|\n((?:^            [^\n]+\n)+)", job_text)
    if match is None:
        raise AssertionError(f"block scalar {key!r} not found")
    return [line.strip() for line in match.group(1).splitlines() if line.strip()]


def needs_line(job_text):
    match = re.search(r"(?m)^    needs: (.+)$", job_text)
    if match is None:
        raise AssertionError("needs not found")
    return match.group(1)


class ReleaseGatingTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.release = jobs((WORKFLOWS / "release.yml").read_text())
        cls.ci = jobs((WORKFLOWS / "ci.yml").read_text())
        cls.action = MACOS_TEST_ACTION.read_text()
        cls.diag_action = MACOS_DIAG_ACTION.read_text()

    def test_release_job_needs_test_job(self):
        self.assertIn("test", self.release)
        self.assertRegex(self.release["release"], r"(?m)^    needs: (test|\[.*\btest\b.*\])$")

    def test_test_job_runs_rust_and_macos_suites(self):
        test_job = self.release["test"]
        self.assertIn("run: cargo xtask verify quick", test_job)
        self.assertIn(f"uses: {MACOS_TEST_ACTION_REF}", test_job)
        self.assertIn("run: python3 scripts/test-release-gating.py", test_job)
        self.assertIn("build-for-testing", self.action)
        self.assertIn("test-without-building", self.action)

    def test_macos_test_steps_share_composite_action(self):
        for step_name, action_ref in (
            ("Build and test macOS app", MACOS_TEST_ACTION_REF),
            ("Upload macOS test diagnostics", MACOS_DIAG_ACTION_REF),
        ):
            with self.subTest(step=step_name):
                ci_step = step(self.ci["macos"], step_name)
                release_step = step(self.release["test"], step_name)
                self.assertEqual(release_step, ci_step)
                self.assertIn(f"uses: {action_ref}", release_step)
        # Ensure neither workflow duplicates xcodebuild build/test steps inline.
        self.assertNotIn("build-for-testing", self.ci["macos"])
        self.assertNotIn("test-without-building", self.ci["macos"])
        self.assertNotIn("build-for-testing", self.release["test"])
        self.assertNotIn("test-without-building", self.release["test"])
        # Composite actions must not use invalid composite-level `timeout-minutes:`.
        self.assertNotRegex(self.action, r"(?m)^\s*timeout-minutes:")
        self.assertNotRegex(self.diag_action, r"(?m)^\s*timeout-minutes:")
        for name in (
            "Build macOS app (for testing)",
            "Test macOS app",
            "Verify macOS test result counts",
        ):
            with self.subTest(step=name):
                self.assertTrue(step(self.action, name, indent="    "))
        for name in (
            "List failed tests from xcresult",
            "Upload macOS test artifacts",
        ):
            with self.subTest(step=name):
                self.assertTrue(step(self.diag_action, name, indent="    "))

        # Issues #1554/#264: the successful attempt is passed explicitly to
        # verification; retry behavior is exercised by test-ci-xcodebuild.py.
        test_step = step(self.action, "Test macOS app", indent="    ")
        verify_step = step(self.action, "Verify macOS test result counts", indent="    ")
        self.assertIn("id: test", test_step)
        self.assertIn("steps.test.outputs.xcresult", verify_step)
        self.assertNotIn('for xcresult in "$XCODEBUILD_TEST_ARTIFACT_PREFIX"-*.xcresult', verify_step)

        # Issue #1466: the producer/consumer artifact path is an explicit
        # workflow-level contract instead of a hidden /tmp naming convention.
        self.assertIn("artifact_prefix:", self.action)
        self.assertIn("artifact_prefix:", self.diag_action)
        self.assertIn("XCODEBUILD_TEST_ARTIFACT_PREFIX", self.action)
        self.assertIn("XCODEBUILD_TEST_ARTIFACT_PREFIX", self.diag_action)
        self.assertNotIn("/tmp/xcodebuild-test-attempt-", self.action)
        self.assertNotIn("/tmp/xcodebuild-test-attempt-", self.diag_action)
        self.assertNotIn("if-no-files-found: ignore", self.diag_action)
        for workflow_job in (self.ci["macos"], self.release["test"]):
            self.assertIn("MACOS_TEST_ARTIFACT_PREFIX: /tmp/dockbridge-macos-test-attempt", workflow_job)
            self.assertEqual(workflow_job.count("artifact_prefix: ${{ env.MACOS_TEST_ARTIFACT_PREFIX }}"), 2)

    def test_static_and_artifact_consistency_checks_match_ci(self):
        # Issue #1434: a tag push / workflow_dispatch does not run ci.yml, so
        # the pre-release test gate must also run CI's localization, Settings
        # wiring, xcodeproj, and UniFFI Swift binding consistency checks.
        test_job = self.release["test"]
        for step_name in (
            "Verify localization catalog (en + ja)",
            "Verify AppUpdateReleaseConfig matches config/release.toml",
            "Guard Settings scene state wiring",
            "Build Rust library and generate UniFFI bindings",
            "Install pinned XcodeGen",
            "Verify xcodeproj matches project.yml (xcodegen)",
            "Verify committed Swift bindings are up to date",
        ):
            with self.subTest(step=step_name):
                self.assertEqual(step(test_job, step_name), step(self.ci["macos"], step_name))

        def step_pos(name):
            return test_job.index(f"      - name: {name}\n")

        build_and_test = step_pos("Build and test macOS app")
        self.assertLess(step_pos("Verify localization catalog (en + ja)"), build_and_test)
        self.assertLess(step_pos("Verify AppUpdateReleaseConfig matches config/release.toml"), build_and_test)
        self.assertLess(step_pos("Guard Settings scene state wiring"), build_and_test)
        self.assertLess(
            step_pos("Install pinned XcodeGen"),
            step_pos("Verify xcodeproj matches project.yml (xcodegen)"),
        )
        self.assertLess(step_pos("Verify xcodeproj matches project.yml (xcodegen)"), build_and_test)
        self.assertLess(
            step_pos("Build Rust library and generate UniFFI bindings"),
            step_pos("Verify committed Swift bindings are up to date"),
        )
        self.assertLess(step_pos("Verify committed Swift bindings are up to date"), build_and_test)

    def test_rust_test_command_matches_ci(self):
        self.assertIn("run: cargo test --workspace --all-targets", self.ci["macos"])

    def test_rust_validation_steps_match_ci(self):
        # Issue #1465: release.yml must not partially copy the Rust validation
        # suite. Compare the exact step definitions so drift fails offline CI.
        self.assertNotIn("Test vendored SFTP crate and hardened CLI feature", self.release["test"])
        for step_name in (
            "Install Rust toolchain",
            "Verify quick Rust checks",
            "Test vendored SFTP crate",
            "Test hardened CLI feature",
        ):
            with self.subTest(step=step_name):
                self.assertEqual(step(self.release["test"], step_name), step(self.ci["rust"], step_name))

    def test_xcode_version_uses_shared_release_config(self):
        expected_resolve = step(self.ci["macos"], "Resolve Xcode version")
        expected_pin = step(self.ci["macos"], "Pin Xcode")
        self.assertIn("bash scripts/release-config.sh xcode_version", expected_resolve)
        self.assertIn("${{ steps.xcode-version.outputs.version }}", expected_pin)
        self.assertNotIn("XCODE_VERSION", (WORKFLOWS / "release.yml").read_text())
        self.assertNotIn("xcode-version: '16.4'", (WORKFLOWS / "ci.yml").read_text())
        for job in ("test", "build"):
            with self.subTest(job=job):
                self.assertEqual(step(self.release[job], "Resolve Xcode version"), expected_resolve)
                self.assertEqual(step(self.release[job], "Pin Xcode"), expected_pin)

    def test_publish_and_attestation_permissions_are_scoped(self):
        expected = {
            "test": {"contents": "read"},
            "build": {"contents": "read"},
            "build-gui-linux": {"contents": "read"},
            "build-gui-windows": {"contents": "read"},
            "build-gui-macos": {"contents": "read"},
            "release": {"contents": "read"},
            "attest": {"id-token": "write", "attestations": "write"},
            "sign-egui-updates": {"contents": "read"},
            "publish": {"contents": "write"},
        }
        for job, expected_permissions in expected.items():
            with self.subTest(job=job):
                self.assertEqual(permissions(self.release[job]), expected_permissions)

    def test_attestation_is_isolated_from_packaging_and_publishing(self):
        # Issue #1462: the packaging script must not run in a job that can mint
        # OIDC tokens, and publishing must wait for the separate attestation job.
        release_job = self.release["release"]
        self.assertNotIn("actions/attest-build-provenance", release_job)
        self.assertNotIn("softprops/action-gh-release", release_job)
        self.assertIn("name: unsigned-release-artifacts", release_job)
        self.assertNotRegex(release_job, r"\$\{\{\s*secrets\.")
        self.assertIn('SIGN_AND_NOTARIZE: "false"', release_job)

        attest_job = self.release["attest"]
        for dependency in ("release", "build"):
            self.assertRegex(needs_line(attest_job), rf"\b{dependency}\b")
        self.assertIn("actions/attest-build-provenance", attest_job)
        self.assertNotIn("package-macos-release.sh", attest_job)
        self.assertNotIn("actions/checkout", attest_job)
        self.assertNotIn("\n        run:", attest_job)

        publish_job = self.release["publish"]
        for dependency in ("attest", "build"):
            self.assertRegex(needs_line(publish_job), rf"\b{dependency}\b")
        self.assertIn("softprops/action-gh-release", publish_job)
        self.assertNotIn("package-macos-release.sh", publish_job)
        self.assertNotIn("actions/checkout", publish_job)
        self.assertNotIn("\n        run:", publish_job)

    def test_attested_and_published_artifact_lists_cannot_drift(self):
        attested = [
            "${{ needs.build.outputs.dmg }}",
            "${{ needs.build.outputs.cli }}",
            "${{ needs.build.outputs.sbom }}",
            "${{ needs.build-gui-linux.outputs.gui_linux }}",
            "${{ needs.build-gui-windows.outputs.gui_windows }}",
            "${{ needs.build-gui-macos.outputs.gui_macos }}",
        ]
        published = [
            "${{ needs.build.outputs.dmg }}",
            "${{ needs.build.outputs.sha256 }}",
            "${{ needs.build.outputs.cli }}",
            "${{ needs.build.outputs.cli_sha256 }}",
            "${{ needs.build.outputs.sbom }}",
            "${{ needs.build.outputs.sbom_sha256 }}",
            "${{ needs.build-gui-linux.outputs.gui_linux }}",
            "${{ needs.build-gui-linux.outputs.gui_linux_sha256 }}",
            "${{ needs.build-gui-windows.outputs.gui_windows }}",
            "${{ needs.build-gui-windows.outputs.gui_windows_sha256 }}",
            "${{ needs.build-gui-macos.outputs.gui_macos }}",
            "${{ needs.build-gui-macos.outputs.gui_macos_sha256 }}",
        ]
        self.assertEqual(block_lines(self.release["attest"], "subject-path"), attested)
        signatures = [
            "${{ needs.sign-egui-updates.outputs.enabled == 'true' && format('{0}.sig', "
            + f"needs.build-gui-{platform}.outputs.gui_{platform}_sha256" + ") || '' }}"
            for platform in ("linux", "windows", "macos")
        ]
        self.assertEqual(block_lines(self.release["publish"], "files"), [*published, *signatures])
        self.assertEqual(
            block_lines(self.release["release"], "path"),
            ["dist/release-notes.md", *published],
        )

        # The download jobs unpack unsigned-release-artifacts into dist/. The
        # upload paths therefore must all stay under dist/ through the build
        # outputs that produce them.
        for output in ("dmg", "sha256", "cli", "cli_sha256", "sbom", "sbom_sha256"):
            with self.subTest(output=output):
                self.assertIn(f'echo "{output}=dist/', self.release["build"])
        for job, outputs in (
            ("build-gui-linux", ("gui_linux", "gui_linux_sha256")),
            ("build-gui-windows", ("gui_windows", "gui_windows_sha256")),
            ("build-gui-macos", ("gui_macos", "gui_macos_sha256")),
        ):
            for output in outputs:
                with self.subTest(job=job, output=output):
                    self.assertIn(f'echo "{output}=dist/', self.release[job])

    def test_egui_signing_is_isolated_and_gates_publishing(self):
        signer = self.release["sign-egui-updates"]
        self.assertIn("environment: egui-update-signing", signer)
        self.assertRegex(needs_line(signer), r"\battest\b")
        self.assertRegex(needs_line(self.release["publish"]), r"\bsign-egui-updates\b")
        self.assertIn("if: steps.sign.outputs.enabled == 'true'", signer)
        self.assertIn("if: steps.pin.outputs.configured == 'true'", signer)
        self.assertIn("if: needs.sign-egui-updates.outputs.enabled == 'true'", self.release["publish"])
        self.assertIn("fail_on_unmatched_files: true", self.release["publish"])
        for job, text in self.release.items():
            self.assertEqual("secrets.EGUI_UPDATE_SIGNING_KEY_PEM" in text, job == "sign-egui-updates")

    def test_gui_build_jobs_use_matching_template_key_and_platform(self):
        for job, platform, output in (
            ("build-gui-linux", "linux", "gui_linux"),
            ("build-gui-windows", "windows", "gui_windows"),
            ("build-gui-macos", "macos", "gui_macos"),
        ):
            with self.subTest(job=job):
                job_text = self.release[job]
                self.assertIn(f"gui_{platform}_asset_name_template", job_text)
                self.assertIn(f"--platform {platform}", job_text)
                self.assertIn(f'echo "{output}=dist/', job_text)

    def test_build_job_isolates_cargo_and_xcode_from_release_secrets(self):
        # Issue #1227: Rust/Cargo/Xcode builds must run on a separate runner
        # without release credentials, and the packaging/publishing jobs must
        # never invoke Cargo or Xcode builds.
        self.assertIn("build", self.release)
        self.assertRegex(self.release["release"], r"(?m)^    needs: \[.*\bbuild\b.*\]$")
        self.assertNotIn("secrets.", self.release["test"])
        self.assertNotIn("secrets.", self.release["build"])
        release_job = self.release["release"]
        for forbidden in (
            "cargo", "rust-toolchain", "build-rust.sh", "generate-uniffi.sh",
            "xcodebuild", "xcodegen", MACOS_TEST_ACTION_REF,
        ):
            with self.subTest(forbidden=forbidden):
                self.assertNotIn(forbidden, release_job)
        self.assertIn("PREBUILT_APP_PATH:", release_job)


if __name__ == "__main__":
    unittest.main()
