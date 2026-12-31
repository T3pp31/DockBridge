#!/usr/bin/env python3
"""Test release metadata and workflow consumers offline, without build tools."""
import hashlib
import os
import pathlib
import re
import shutil
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
KEYS = (
    "app_name", "asset_name_template", "cli_name_template",
    "sbom_name_template", "gui_linux_asset_name_template",
    "gui_windows_asset_name_template", "gui_macos_asset_name_template",
    "cargo_cyclonedx_version", "cargo_deny_version",
    "cargo_deny_linux_sha256", "xcode_version", "xcodegen_version",
    "xcodegen_sha256", "swiftlint_version", "swiftlint_linux_sha256",
)
CONFIG = '''[release]
app_name = "Fixture App"
asset_name_template = "{app_name}-{version}-macOS.dmg"
cli_name_template = "dockbridge-{version}-macOS"
sbom_name_template = "{app_name}-{version}.cdx.json"
cargo_cyclonedx_version = "0.5.9"
cargo_deny_version = "0.22.3"
cargo_deny_linux_sha256 = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
xcode_version = "16.4"
xcodegen_version = "2.45.4"
xcodegen_sha256 = "''' + "a" * 64 + '''"
swiftlint_version = "0.62.2"
swiftlint_linux_sha256 = "''' + "b" * 64 + '''"
'''


def workflow_step(workflow, name):
    """Extract one named workflow step without depending on its indentation."""
    text = (ROOT / ".github" / "workflows" / workflow).read_text()
    match = re.search(
        rf"^\s*- name: {re.escape(name)}\n(?P<step>.*?)(?=^\s*- name:|\Z)",
        text,
        re.MULTILINE | re.DOTALL,
    )
    if match is None:
        raise ValueError(f"workflow step not found: {workflow}: {name}")
    return match.group("step")


def workflow_block(workflow, name):
    """Extract only the named literal run block, with no YAML dependency."""
    text = (ROOT / ".github" / "workflows" / workflow).read_text()
    step = text.split(f"      - name: {name}\n", 1)[1].split("      - name:", 1)[0]
    block = step.split("        run: |\n", 1)[1]
    lines = []
    for line in block.splitlines():
        if line and not line.startswith("          "):
            break
        lines.append(line[10:])
    return "\n".join(lines)


class ReleaseConfigTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="release config ")
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)
        (self.root / "scripts").mkdir()
        (self.root / "config").mkdir()
        self.other_cwd = self.root / "unrelated directory"
        self.other_cwd.mkdir()
        self.script = self.root / "scripts" / "release-config.sh"
        shutil.copyfile(ROOT / "scripts" / "release-config.sh", self.script)
        self.install_xcodegen = self.root / "scripts" / "install-xcodegen.sh"
        shutil.copyfile(ROOT / "scripts" / "install-xcodegen.sh", self.install_xcodegen)
        self.config = self.root / "config" / "release.toml"
        self.config.write_text(CONFIG)
        self.cargo = self.root / "Cargo.toml"
        self.cargo.write_text('[workspace.package]\nversion = "1.2.3"\n')
        self.output = self.root / "output"
        self.output.write_text("")
        self.env = {"PATH": os.environ["PATH"], "GITHUB_OUTPUT": str(self.output)}

    def read(self, *args):
        # Do not run at the repo root: paths must be relative to the helper.
        return subprocess.run(
            ["bash", str(self.script), *args], cwd=self.other_cwd, env=self.env,
            capture_output=True, text=True, timeout=5,
        )

    def run_step(self, workflow, name, version="1.2.3", preamble="", cli_name=None,
                 event_name="push"):
        block = workflow_block(workflow, name).replace(
            "${{ steps.version.outputs.version }}", version)
        block = block.replace(
            "${{ steps.version.outputs.cli_name }}",
            cli_name if cli_name is not None else f"dockbridge-{version}-macOS")
        block = block.replace("${{ github.event_name }}", event_name)
        env = dict(self.env)
        # `Resolve version` checks the tag or dispatch input against Cargo.toml.
        # Always override: CI runners set their own GITHUB_REF_NAME.
        env["GITHUB_REF_NAME"] = f"v{version}" if event_name == "push" else "main"
        env["DISPATCH_VERSION"] = version if event_name == "workflow_dispatch" else ""
        return subprocess.run(
            ["bash", "--noprofile", "--norc", "-e", "-o", "pipefail", "-c", preamble + block],
            cwd=self.root, env=env, capture_output=True, text=True, timeout=5,
        )

    def assert_failure(self, result):
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stdout, "")
        self.assertTrue(result.stderr)

    def test_current_workflow_keys(self):
        text = (ROOT / "config" / "release.toml").read_text()
        self.config.write_text(text)
        for key in KEYS:
            with self.subTest(key=key):
                expected = re.search(rf'^{key} = "([^"]+)"$', text, re.MULTILINE)[1]
                result = self.read(key)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout, expected + "\n")

    def test_whitespace_comments_crlf_and_section_scope(self):
        self.cargo.write_bytes(
            b'[package]\r\nversion = "wrong"\r\n'
            b'  [workspace.package] # metadata\r\n\tversion\t=\t"1.2.3-rc.1+build" # comment\r\n'
            b'[other]\r\nversion = "also wrong"\r\n')
        self.config.unlink()
        result = self.read("--cargo-version")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "1.2.3-rc.1+build\n")

    def test_release_metadata_does_not_define_the_version(self):
        self.config.write_text((ROOT / "config" / "release.toml").read_text())
        self.assertNotRegex(self.config.read_text(), r"(?m)^\s*version\s*=")

    def test_values_are_not_evaluated(self):
        value = '$(touch unexpected); `false` # {version}'
        self.config.write_text(f'[release]\napp_name = "{value}" # trailing "quote"\n')
        result = self.read("app_name")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, value + "\n")
        self.assertFalse((self.other_cwd / "unexpected").exists())

    def test_missing_empty_duplicate_and_unsupported_values_fail(self):
        for content in (
            '[other]\nversion = "1.2.3"\n',
            '[release]\n# version = "1.2.3"\n',
            '[release]\nversion_extra = "1.2.3"\n',
            '[release]\nversion = ""\n',
            '[release]\nversion = "1.2.3"\nversion = "1.2.4"\n',
            '[release]\nversion = true\n',
            '[release]\nversion = "unterminated\n',
            '[release]\nversion = "1.2.3" trailing\n',
            '[release]\nversion = """multiline"""\n',
            '[release]\nversion = "escaped\\nvalue"\n',
        ):
            with self.subTest(content=content):
                self.config.write_text(content)
                self.assert_failure(self.read("version"))

    def test_missing_file_and_invalid_arguments_fail(self):
        self.config.unlink()
        self.assert_failure(self.read("version"))
        for args in ((), ("version", "extra"), (".*",), ("",)):
            with self.subTest(args=args):
                self.assert_failure(self.read(*args))

    def test_release_version_checks_tag_and_dispatch_before_writing_outputs(self):
        for event in ("push", "workflow_dispatch"):
            for version, prerelease in (("2.0.0-rc.1+build", "true"), ("2.0.0+build-info", "false")):
                with self.subTest(event=event, version=version):
                    self.cargo.write_text(f'[workspace.package]\nversion = "{version}"\n')
                    self.output.write_text("")
                    result = self.run_step("release.yml", "Resolve version", version=version, event_name=event)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(self.output.read_text().splitlines(), [
                        f"version={version}", f"prerelease={prerelease}",
                        f"cli_name=dockbridge-{version}-macOS",
                    ])
            for version, error in (("1.2.4", "!= requested release version"), ("not-semver", "must be a SemVer")):
                with self.subTest(event=event, rejected_version=version):
                    self.output.write_text("")
                    result = self.run_step("release.yml", "Resolve version", version=version, event_name=event)
                    self.assert_failure(result)
                    self.assertIn(error, result.stderr)
                    self.assertEqual(self.output.read_text(), "")

    def test_release_requires_one_workspace_package_version(self):
        for fixture in (
            '[package]\nversion = "1.2.3"\n[workspace.package]\n',
            '[workspace.package]\nversion = "1.2.3"\nversion = "1.2.3"\n',
            '[workspace.package]\nversion = 123\n',
        ):
            with self.subTest(fixture=fixture):
                self.cargo.write_text(fixture)
                result = self.run_step("release.yml", "Resolve version")
                self.assert_failure(result)
                self.assertIn("[workspace.package].version", result.stderr)
                self.assertEqual(self.output.read_text(), "")

    def test_cyclonedx_and_asset_outputs(self):
        result = self.run_step("ci.yml", "Resolve cargo-cyclonedx version")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.output.read_text(), "version=0.5.9\n")
        result = self.run_step(
            "release.yml", "Install cargo-cyclonedx",
            preamble='cargo() { printf "%s\\n" "$*" > "$GITHUB_OUTPUT"; }\n')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.output.read_text(), "install cargo-cyclonedx --version 0.5.9 --locked\n")
        self.output.write_text("")
        result = self.run_step("release.yml", "Resolve asset paths", version="1.2.3-rc.1+build")
        self.assertEqual(result.returncode, 0, result.stderr)
        version = "1.2.3-rc.1+build"
        dmg = f"dist/Fixture App-{version}-macOS.dmg"
        cli = f"dist/dockbridge-{version}-macOS"
        sbom = f"dist/Fixture App-{version}.cdx.json"
        self.assertEqual(self.output.read_text().splitlines(), [
            "app_name=Fixture App",
            f"dmg={dmg}", f"sha256={dmg}.sha256", f"cli={cli}",
            f"cli_sha256={cli}.sha256", f"sbom={sbom}", f"sbom_sha256={sbom}.sha256",
        ])

    def test_custom_cli_template_flows_to_build_and_assets(self):
        self.config.write_text(CONFIG.replace(
            'cli_name_template = "dockbridge-{version}-macOS"',
            'cli_name_template = "{app_name}-cli-{version}"'))
        result = self.run_step("release.yml", "Resolve version")
        self.assertEqual(result.returncode, 0, result.stderr)
        outputs = dict(
            line.split("=", 1) for line in self.output.read_text().splitlines())
        self.assertEqual(outputs["version"], "1.2.3")
        self.assertEqual(outputs["prerelease"], "false")
        self.assertEqual(outputs["cli_name"], "Fixture App-cli-1.2.3")
        self.output.write_text("")
        result = self.run_step(
            "release.yml", "Resolve asset paths", cli_name=outputs["cli_name"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("cli=dist/Fixture App-cli-1.2.3", self.output.read_text().splitlines())

    def test_unresolved_cli_placeholder_fails(self):
        self.config.write_text(CONFIG.replace(
            'cli_name_template = "dockbridge-{version}-macOS"',
            'cli_name_template = "dockbridge-{versoin}-macOS"'))
        result = self.run_step("release.yml", "Resolve version")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unsupported placeholder", result.stderr)
        self.assertEqual(self.output.read_text(), "")

    def test_unresolved_asset_and_sbom_placeholders_fail(self):
        cases = (
            (
                'asset_name_template = "{app_name}-{version}-macOS.dmg"',
                'asset_name_template = "{app_name}-{versoin}-macOS.dmg"',
            ),
            (
                'sbom_name_template = "{app_name}-{version}.cdx.json"',
                'sbom_name_template = "{app_name}-{unknown}.cdx.json"',
            ),
        )
        for old, new in cases:
            with self.subTest(template=new):
                self.output.write_text("")
                self.config.write_text(CONFIG.replace(old, new))
                result = self.run_step("release.yml", "Resolve asset paths")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("unsupported placeholder", result.stderr)
                self.assertEqual(self.output.read_text(), "")

    def test_expand_mode_handles_placeholders_overrides_and_invalid_inputs(self):
        result = self.read("--expand", "asset_name_template", "--version", "2.0.0-rc.1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "Fixture App-2.0.0-rc.1-macOS.dmg\n")

        result = self.read(
            "--expand", "sbom_name_template", "--version", "2.0.0", "--app-name", "Custom App"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "Custom App-2.0.0.cdx.json\n")

        # Literal '&' and '\' must not trigger Bash 5.2+ patsub_replacement.
        result = self.read(
            "--expand", "asset_name_template", "--version", "2.0.0", "--app-name", r"A&B\C"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, r"A&B\C-2.0.0-macOS.dmg" + "\n")

        # Reject missing/duplicate --version, braces in replacement values, and unsupported combinations.
        for bad_args in (
            ("--expand", "asset_name_template"),
            ("--expand", "asset_name_template", "--version", ""),
            ("--expand", "asset_name_template", "--version", "", "--version", "1.0.0"),
            ("--expand", "asset_name_template", "--version", "{app_name}"),
            ("--expand", "asset_name_template", "--version", "1.0.0", "--app-name", "{version}"),
            ("--expand", "asset_name_template", "--version", "1.0.0", "--app-name", ""),
            ("--expand", "asset_name_template", "--bool", "--version", "1.0.0"),
            ("--section", "verification", "--expand", "asset_name_template", "--version", "1.0.0"),
            ("--expand", "asset_name_template", "--section", "verification", "--version", "1.0.0"),
        ):
            with self.subTest(args=bad_args):
                self.assert_failure(self.read(*bad_args))

    def test_downstream_steps_read_resolved_names(self):
        build = workflow_block("release.yml", "Build hardened CLI")
        self.assertIn("${{ steps.version.outputs.cli_name }}", build)
        self.assertNotIn("dockbridge-${VERSION}", build)
        text = (ROOT / ".github" / "workflows" / "release.yml").read_text()
        self.assertIn(
            "name: ${{ needs.build.outputs.app_name }} ${{ needs.build.outputs.version }}",
            text)

    def test_missing_tool_and_asset_keys_stop_before_publication(self):
        for key, workflow, name in (
            ("cargo_cyclonedx_version", "ci.yml", "Resolve cargo-cyclonedx version"),
            ("cargo_cyclonedx_version", "release.yml", "Install cargo-cyclonedx"),
            ("app_name", "release.yml", "Resolve asset paths"),
            ("asset_name_template", "release.yml", "Resolve asset paths"),
            # Resolved once in `Resolve version`; downstream steps read the
            # output instead of re-reading the template (issue #1363).
            ("cli_name_template", "release.yml", "Resolve version"),
            ("sbom_name_template", "release.yml", "Resolve asset paths"),
        ):
            with self.subTest(key=key, workflow=workflow):
                self.config.write_text(re.sub(rf"^{key} = .*\n", "", CONFIG, flags=re.MULTILINE))
                result = self.run_step(
                    workflow, name,
                    preamble='cargo() { echo unexpected > "$GITHUB_OUTPUT"; }\n')
                self.assert_failure(result)
                self.assertEqual(self.output.read_text(), "")

    def write_command_stub(self, name, body):
        bin_dir = self.root / "stub-bin"
        bin_dir.mkdir(exist_ok=True)
        path = bin_dir / name
        path.write_text("#!/usr/bin/env bash\n" + body)
        path.chmod(0o755)
        self.env["PATH"] = f"{bin_dir}:{self.env['PATH']}"

    def run_install_xcodegen(self):
        return subprocess.run(
            ["bash", str(self.install_xcodegen)], cwd=self.root, env=self.env,
            capture_output=True, text=True, timeout=5,
        )

    def prepare_xcodegen_install(self):
        runner_temp = self.root / "runner-temp"
        runner_temp.mkdir(exist_ok=True)
        self.env.update(RUNNER_TEMP=str(runner_temp), GITHUB_PATH=str(self.output))

    def test_workflows_delegate_xcodegen_install_to_shared_script(self):
        for workflow in ("ci.yml", "release.yml"):
            with self.subTest(workflow=workflow):
                step = workflow_step(workflow, "Install pinned XcodeGen")
                self.assertIsNotNone(re.search(
                    r"^\s*run:\s*(?:bash\s+)?(?:\./)?scripts/install-xcodegen\.sh\s*$",
                    step,
                    re.MULTILINE,
                ))

    def test_xcodegen_environment_validation_precedes_download(self):
        self.config.write_text(CONFIG)
        self.write_command_stub("curl", 'echo called > curl-called\n')
        base_env = dict(self.env)
        runner_temp = self.root / "runner-temp"
        runner_temp.mkdir(exist_ok=True)

        for variable in ("RUNNER_TEMP", "GITHUB_PATH"):
            with self.subTest(variable=variable):
                self.env.clear()
                self.env.update(base_env)
                if variable != "RUNNER_TEMP":
                    self.env["RUNNER_TEMP"] = str(runner_temp)
                if variable != "GITHUB_PATH":
                    self.env["GITHUB_PATH"] = str(self.output)
                marker = self.root / "curl-called"
                if marker.exists():
                    marker.unlink()

                result = self.run_install_xcodegen()

                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn(f"{variable} must be set", result.stdout + result.stderr)
                self.assertFalse(marker.exists())

    def test_xcodegen_validation_still_precedes_download(self):
        self.prepare_xcodegen_install()
        self.write_command_stub("curl", 'echo download > "$GITHUB_PATH"\nexit 99\n')
        self.config.write_text(CONFIG)
        result = self.run_install_xcodegen()
        self.assertEqual(result.returncode, 99, result.stdout + result.stderr)
        self.assertEqual(self.output.read_text(), "download\n")

        self.write_command_stub("curl", 'echo unexpected > "$GITHUB_PATH"\nexit 99\n')
        for key in ("xcodegen_version", "xcodegen_sha256"):
            with self.subTest(key=key):
                self.output.write_text("")
                self.config.write_text(re.sub(
                    rf'^{key} = .*$', f'{key} = "invalid"', CONFIG, flags=re.MULTILINE))
                result = self.run_install_xcodegen()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"Invalid {key}", result.stdout)
                self.assertEqual(self.output.read_text(), "")

    def test_xcodegen_checksum_failure_stops_before_unzip(self):
        self.prepare_xcodegen_install()
        self.config.write_text(CONFIG)
        self.write_command_stub("curl", r'''output=""
while [[ $# -gt 0 ]]; do
  if [[ "$1" == "--output" ]]; then
    shift
    output="$1"
  fi
  shift
done
printf 'not the pinned archive' > "$output"
''')
        self.write_command_stub("unzip", 'echo called > unzip-called\n')
        result = self.run_install_xcodegen()
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("FAILED", result.stdout + result.stderr)
        self.assertFalse((self.root / "unzip-called").exists())
        self.assertEqual(self.output.read_text(), "")

    def test_xcodegen_install_success_adds_executable_to_path(self):
        self.prepare_xcodegen_install()
        payload = b"pinned archive"
        checksum = hashlib.sha256(payload).hexdigest()
        self.config.write_text(CONFIG.replace("a" * 64, checksum))
        self.write_command_stub("curl", r'''output=""
while [[ $# -gt 0 ]]; do
  if [[ "$1" == "--output" ]]; then
    shift
    output="$1"
  fi
  shift
done
printf 'pinned archive' > "$output"
''')
        self.write_command_stub("unzip", r'''mkdir -p "$RUNNER_TEMP/xcodegen/bin"
printf '#!/usr/bin/env bash\nexit 0\n' > "$RUNNER_TEMP/xcodegen/bin/xcodegen"
chmod +x "$RUNNER_TEMP/xcodegen/bin/xcodegen"
''')
        result = self.run_install_xcodegen()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(
            self.output.read_text(),
            f"{self.env['RUNNER_TEMP']}/xcodegen/bin\n",
        )

    def test_xcodegen_missing_executable_stops_before_path_update(self):
        self.prepare_xcodegen_install()
        payload = b"pinned archive"
        checksum = hashlib.sha256(payload).hexdigest()
        self.config.write_text(CONFIG.replace("a" * 64, checksum))
        self.write_command_stub("curl", r'''output=""
while [[ $# -gt 0 ]]; do
  if [[ "$1" == "--output" ]]; then
    shift
    output="$1"
  fi
  shift
done
printf 'pinned archive' > "$output"
''')
        self.write_command_stub("unzip", ":\n")
        result = self.run_install_xcodegen()
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("does not contain executable xcodegen", result.stdout)
        self.assertEqual(self.output.read_text(), "")

    def test_cargo_deny_validation_and_checksum_precede_install(self):
        self.env.update(RUNNER_TEMP=str(self.root), GITHUB_OUTPUT=str(self.output))
        preamble = 'curl() { echo download > "$GITHUB_OUTPUT"; return 99; }\n'
        for key in ("cargo_deny_version", "cargo_deny_linux_sha256"):
            with self.subTest(key=key):
                self.output.write_text("")
                self.config.write_text(re.sub(
                    rf'^{key} = .*$', f'{key} = "invalid"', CONFIG, flags=re.MULTILINE))
                result = self.run_step(
                    "ci.yml", "Install pinned cargo-deny",
                    preamble='curl() { echo unexpected > "$GITHUB_OUTPUT"; return 99; }\n')
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"Invalid {key}", result.stdout)
                self.assertEqual(self.output.read_text(), "")

        self.config.write_text(CONFIG)
        self.output.write_text("")
        preamble = r'''curl() {
  local output=""
  while [[ $# -gt 0 ]]; do
    if [[ "$1" == "--output" ]]; then
      shift
      output="$1"
    fi
    shift
  done
  printf 'not the pinned archive' > "$output"
  return 0
}
tar() { echo called > tar-called; }
'''
        result = self.run_step("ci.yml", "Install pinned cargo-deny", preamble=preamble)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("FAILED", result.stdout + result.stderr)
        self.assertFalse((self.root / "tar-called").exists())


    def test_swiftlint_validation_still_precedes_download(self):
        # Stop unconditionally at curl; these tests never download or install tools.
        self.env.update(RUNNER_TEMP=str(self.root), GITHUB_PATH=str(self.output))
        preamble = 'curl() { echo download > "$GITHUB_OUTPUT"; return 99; }\n'
        self.output.write_text("")
        self.config.write_text(CONFIG)
        result = self.run_step("ci.yml", "Install pinned SwiftLint", preamble=preamble)
        self.assertEqual(result.returncode, 99, result.stdout + result.stderr)
        self.assertEqual(self.output.read_text(), "download\n")
        for key in ("swiftlint_version", "swiftlint_linux_sha256"):
            with self.subTest(key=key):
                self.output.write_text("")
                self.config.write_text(re.sub(
                    rf'^{key} = .*$', f'{key} = "invalid"', CONFIG, flags=re.MULTILINE))
                result = self.run_step(
                    "ci.yml", "Install pinned SwiftLint",
                    preamble='curl() { echo unexpected > "$GITHUB_OUTPUT"; return 99; }\n')
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"Invalid {key}", result.stdout)
                self.assertEqual(self.output.read_text(), "")

    def test_swiftlint_checksum_failure_stops_before_unzip(self):
        self.env.update(RUNNER_TEMP=str(self.root), GITHUB_PATH=str(self.output))
        self.config.write_text(CONFIG)
        preamble = r'''curl() {
  local output=""
  while [[ $# -gt 0 ]]; do
    if [[ "$1" == "--output" ]]; then
      shift
      output="$1"
    fi
    shift
  done
  printf 'not the pinned archive' > "$output"
  return 0
}
unzip() { echo called > unzip-called; }
'''
        result = self.run_step("ci.yml", "Install pinned SwiftLint", preamble=preamble)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("FAILED", result.stdout + result.stderr)
        self.assertFalse((self.root / "unzip-called").exists())
        self.assertEqual(self.output.read_text(), "")

    def test_workflows_use_shared_reader(self):
        used_keys = set()
        for workflow in ("ci.yml", "release.yml"):
            text = (ROOT / ".github" / "workflows" / workflow).read_text()
            used_keys.update(re.findall(r"bash scripts/release-config\.sh (?:--expand )?([a-z_][a-z0-9_]*)", text))
            self.assertNotRegex(text, r"awk[^\n]*config/release\.toml")
            self.assertNotRegex(text, r"awk[^\n]*Cargo\.toml")
            self.assertNotRegex(text, r"//\\\{(?:app_name|version)\\\}/")
        xcodegen_script = (ROOT / "scripts" / "install-xcodegen.sh").read_text()
        xcodegen_keys = set(re.findall(
            r"bash scripts/release-config\.sh ([a-z_][a-z0-9_]*)", xcodegen_script))
        self.assertEqual(xcodegen_keys, {"xcodegen_version", "xcodegen_sha256"})
        used_keys.update(xcodegen_keys)
        self.assertEqual(used_keys, set(KEYS))

    def test_scripts_use_shared_reader_without_adhoc_awk(self):
        for script in sorted((ROOT / "scripts").glob("*.sh")):
            if script.name == "release-config.sh":
                continue
            text = script.read_text()
            with self.subTest(script=script.name):
                self.assertNotRegex(text, r"awk[^\n]*(?:config/release\.toml|RELEASE_CONFIG)")
                self.assertNotRegex(text, r"awk[^\n]*Cargo\.toml")
                self.assertNotRegex(text, r"//\\\{(?:app_name|version)\\\}/")

    def test_bool_int_section_and_cargo_version_modes(self):
        text = (ROOT / "config" / "release.toml").read_text()
        self.config.write_text(text)
        for key in ("require_signed_updates", "require_notarized_updates"):
            result = self.read("--bool", key)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(result.stdout.strip(), ("true", "false"))
        self.assert_failure(self.read("--bool", "version"))

        result = self.read("--section", "verification", "offline_api_host")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "api.github.com")
        for key in ("offline_probe_timeout_secs", "offline_observation_secs", "offline_poll_interval_secs"):
            result = self.read("--section", "verification", "--int", key)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertRegex(result.stdout.strip(), r"^[0-9]+$")
        self.assert_failure(self.read("--section", "verification", "--int", "offline_api_host"))

        (self.root / "Cargo.toml").write_text(
            '[dependencies]\nversion = "9.9.9"\n[workspace.package]\nversion = "2.3.4"\n[other]\nversion = "8.8.8"\n'
        )
        result = self.read("--cargo-version")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "2.3.4\n")
        self.assert_failure(self.read("--cargo-version", "version"))

        self.config.write_text(
            '[release]\nteam_id = ""\nfilled = "TEAM123"\nflag = true\n'
        )
        result = self.read("--allow-empty", "team_id")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "\n")
        result = self.read("--allow-empty", "filled")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "TEAM123\n")
        for bad_args in (
            ("team_id",),
            ("--allow-empty", "missing"),
            ("--allow-empty", "flag"),
            ("--allow-empty", "--bool", "flag"),
            ("--bool", "--allow-empty", "flag"),
            ("--allow-empty", "--int", "team_id"),
            ("--allow-empty", "--cargo-version"),
            ("--allow-empty", "--expand", "team_id", "--version", "1.0.0"),
        ):
            with self.subTest(args=bad_args):
                self.assert_failure(self.read(*bad_args))

    def concurrency_block(self):
        text = (ROOT / ".github" / "workflows" / "release.yml").read_text()
        block = re.search(r"^concurrency:\n((?:[ \t]+.*\n)+)", text, re.MULTILINE)
        self.assertIsNotNone(block, "release.yml has no workflow-level concurrency")
        return block[1]

    def test_release_concurrency_normalizes_the_version(self):
        # A dispatch for 1.0.0 must share the concurrency group of a v1.0.0
        # tag push, or the two runs publish concurrently (issue #1364).
        block = self.concurrency_block()
        match = re.search(
            r"""^\s*group:\s*["']?release-\$\{\{\s*(.+?)\s*&&\s*(.+?)\s*\|\|\s*(.+?)\s*\}\}""",
            block, re.MULTILINE)
        self.assertIsNotNone(match, block)
        condition, dispatch, tag = (re.sub(r"\s+", "", part) for part in match.groups())
        self.assertEqual(condition, "github.event_name=='workflow_dispatch'")
        self.assertEqual(dispatch, "format('v{0}',github.event.inputs.version)")
        self.assertEqual(tag, "github.ref_name")

        def group(event_name, version="", ref_name=""):
            # Mirrors the expression's semantics for the fixed parts above.
            if event_name == "workflow_dispatch" and version:
                return f"release-v{version}"
            return f"release-{ref_name}"

        self.assertEqual(group("workflow_dispatch", version="1.0.0"),
                         group("push", ref_name="v1.0.0"))
        self.assertNotEqual(group("workflow_dispatch", version="2.0.0"),
                            group("push", ref_name="v1.0.0"))

    def test_release_concurrency_waits_instead_of_cancelling(self):
        # Cancelling would abort an in-progress publish of the same release.
        self.assertRegex(self.concurrency_block(),
                         r"(?m)^\s*cancel-in-progress:\s*false\s*$")


if __name__ == "__main__":
    unittest.main()
