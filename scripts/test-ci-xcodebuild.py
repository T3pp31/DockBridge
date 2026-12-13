#!/usr/bin/env python3
"""Run CI's build/test blocks with a fake xcodebuild, without Xcode or a build."""
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile
import textwrap
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
ACTION = ROOT / ".github/actions/run-macos-tests/action.yml"
BUILD = "Build macOS app (for testing)"
TEST = "Test macOS app"
# Shell functions also work on noexec filesystems. Mock only process lookup,
# xcodebuild, and the watchdog's exec boundary, not the workflow's control flow.
STUBS = r'''
pgrep() { return 1; }
sleep() { return 0; }
xcodebuild() { "$MOCK_PYTHON" "$MOCK_XCODEBUILD" "$@"; }
xcrun() {
    case " $* " in
        *" --format "*) return 64 ;;
    esac
    printf '%s' "$XCRESULT_SUMMARY_JSON"
}
jq() { "$MOCK_PYTHON" -c 'import json,sys; print(json.load(sys.stdin).get("failedTests", ""))'; }
perl() {
    [[ "$1" == -e && "$3" == -- ]] || return 90
    shift 3
    "$@"
}
'''
DEFAULTS = {
    "XCODEBUILD_SCHEME": "DockBridge",
    "XCODEBUILD_DESTINATION": "platform=macOS",
    "XCODEBUILD_CONFIGURATION": "Debug",
    "XCODEBUILD_CODE_SIGN_IDENTITY": "-",
    "XCODEBUILD_CODE_SIGNING_REQUIRED": "YES",
    "XCODEBUILD_CODE_SIGNING_ALLOWED": "YES",
    "XCODEBUILD_DEVELOPMENT_TEAM": "",
}
INPUT_TO_ENV = {
    "scheme": "XCODEBUILD_SCHEME",
    "destination": "XCODEBUILD_DESTINATION",
    "configuration": "XCODEBUILD_CONFIGURATION",
    "code_sign_identity": "XCODEBUILD_CODE_SIGN_IDENTITY",
    "code_sign_required": "XCODEBUILD_CODE_SIGNING_REQUIRED",
    "code_sign_allowed": "XCODEBUILD_CODE_SIGNING_ALLOWED",
    "development_team": "XCODEBUILD_DEVELOPMENT_TEAM",
    "artifact_prefix": "XCODEBUILD_TEST_ARTIFACT_PREFIX",
}


def input_defaults(action_text):
    inputs_block = action_text.split("inputs:\n", 1)[1].split("\nruns:\n", 1)[0]
    defaults = {}
    for name, body in re.findall(r"(?ms)^  (\w+):\n(.*?)(?=^  \w+:|\Z)", inputs_block):
        match = re.search(r"(?m)^    default: (.*)$", body)
        if match and name in INPUT_TO_ENV:
            defaults[INPUT_TO_ENV[name]] = json.loads(match[1])
    return defaults


def environment(block, indent, input_values):
    # Resolve literal strings and ${{ inputs.<name> }} references in step env blocks.
    match = re.search(rf"^{indent}env:\n((?:{indent}  .*\n)+)", block, re.MULTILINE)
    if not match:
        return {}
    resolved = {}
    for key, raw in re.findall(rf"^{indent}  (\w+): (.*)$", match[1], re.MULTILINE):
        input_ref = re.fullmatch(r"\$\{\{\s*inputs\.(\w+)\s*\}\}", raw.strip())
        if input_ref:
            resolved[key] = input_values[INPUT_TO_ENV[input_ref[1]]]
        else:
            resolved[key] = json.loads(raw)
    return resolved


class CIXcodebuildTests(unittest.TestCase):
    def setUp(self):
        action_text = ACTION.read_text()
        self.job_env = input_defaults(action_text)
        steps_text = action_text.split("\n  steps:\n", 1)[1]
        self.steps = {}
        for name in (BUILD, TEST):
            block = re.search(
                rf"^    - name: {re.escape(name)}\n(.*?)(?=^    - name: |\Z)",
                steps_text, re.MULTILINE | re.DOTALL)[1]
            run = re.search(
                r"^      run: \|\n((?:        .*\n|\n)+)",
                block, re.MULTILINE)[1]
            self.steps[name] = (textwrap.dedent(run), block)
        temporary = tempfile.TemporaryDirectory(prefix="ci-xcodebuild-")
        self.addCleanup(temporary.cleanup)
        self.directory = pathlib.Path(temporary.name)
        self.calls = self.directory / "calls.jsonl"
        self.mock = self.directory / "xcodebuild.py"
        self.mock.write_text('''import json
import os
import sys
with open(os.environ["CALLS"], "a") as calls:
    calls.write(json.dumps(sys.argv[1:]) + "\\n")
if "-resultBundlePath" in sys.argv and os.environ.get("CREATE_XCRESULT", "1") == "1":
    os.makedirs(sys.argv[sys.argv.index("-resultBundlePath") + 1], exist_ok=True)
sys.exit(int(os.environ["XCODEBUILD_EXIT"]))
''')

    def run_step(self, name, overrides=None, status=0, env_overrides=None):
        self.calls.unlink(missing_ok=True)
        output_file = self.directory / "github-output"
        output_file.unlink(missing_ok=True)
        run, block = self.steps[name]
        input_values = {
            "XCODEBUILD_TEST_ARTIFACT_PREFIX": str(self.directory / "xcodebuild-test-attempt"),
            **self.job_env,
            **(overrides or {}),
        }
        step_env = environment(block, "      ", input_values)
        result = subprocess.run(
            ["bash", "--noprofile", "--norc", "-e", "-o", "pipefail", "-c",
             STUBS + run],
            env={"PATH": os.defpath,
                 "MOCK_PYTHON": sys.executable, "MOCK_XCODEBUILD": str(self.mock),
                 "CALLS": str(self.calls), "XCODEBUILD_EXIT": str(status),
                 "GITHUB_OUTPUT": str(output_file),
                 "XCRESULT_SUMMARY_JSON": '{"failedTests": 0}',
                 **(env_overrides or {}),
                 **step_env},
            cwd=self.directory, capture_output=True, text=True, timeout=10,
        )
        calls = ([json.loads(line) for line in self.calls.read_text().splitlines()]
                 if self.calls.exists() else [])
        output = output_file.read_text() if output_file.exists() else ""
        return result, calls, output

    def expected_args(self, name, values):
        args = [
            "-scheme", values["XCODEBUILD_SCHEME"],
            "-destination", values["XCODEBUILD_DESTINATION"],
            "-configuration", values["XCODEBUILD_CONFIGURATION"],
            "build-for-testing" if name == BUILD else "test-without-building",
        ]
        if name == TEST:
            args += ["-test-timeouts-enabled", "YES",
                     "-default-test-execution-time-allowance", "300",
                     "-resultBundlePath",
                     str(self.directory / "xcodebuild-test-attempt-1.xcresult")]
        return args + [
            f"{key}={values['XCODEBUILD_' + key]}" for key in (
                "CODE_SIGN_IDENTITY", "CODE_SIGNING_REQUIRED",
                "CODE_SIGNING_ALLOWED", "DEVELOPMENT_TEAM")
        ] + ["DOCKBRIDGE_CODE_SIGN_ENTITLEMENTS=TestSupport/DockBridgeTest.entitlements"]

    def test_shared_defaults_preserve_existing_build_and_test_arguments(self):
        self.assertEqual({key: value for key, value in self.job_env.items()
                          if key.startswith("XCODEBUILD_")}, DEFAULTS)
        for name in (BUILD, TEST):
            with self.subTest(step=name):
                result, calls, _ = self.run_step(name)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(calls, [self.expected_args(name, DEFAULTS)])

    def test_both_steps_use_shared_values_without_splitting_or_evaluation(self):
        values = {
            "XCODEBUILD_SCHEME": "Fixture Scheme",
            "XCODEBUILD_DESTINATION": "platform=macOS,arch=arm64",
            "XCODEBUILD_CONFIGURATION": "Fixture Debug",
            "XCODEBUILD_CODE_SIGN_IDENTITY": "Fixture Identity $HOME * ;",
            "XCODEBUILD_CODE_SIGNING_REQUIRED": "YES",
            "XCODEBUILD_CODE_SIGNING_ALLOWED": "YES",
            "XCODEBUILD_DEVELOPMENT_TEAM": "Fixture Team",
        }
        for name in (BUILD, TEST):
            with self.subTest(step=name):
                result, calls, _ = self.run_step(name, overrides=values)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(calls, [self.expected_args(name, values)])

    def test_xcodebuild_failure_is_not_hidden_or_retried(self):
        for name in (BUILD, TEST):
            with self.subTest(step=name):
                result, calls, _ = self.run_step(name, status=65)
                self.assertEqual(result.returncode, 65, result.stdout + result.stderr)
                self.assertEqual(calls, [self.expected_args(name, DEFAULTS)])

    def test_successful_test_step_reports_exact_xcresult_output(self):
        result, calls, output = self.run_step(TEST)

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(len(calls), 1)
        self.assertEqual(
            output,
            f"xcresult={self.directory / 'xcodebuild-test-attempt-1.xcresult'}\n",
        )

    def test_watchdog_kill_is_not_retried_without_readable_result_bundle(self):
        for overrides in (
            {"XCRESULT_SUMMARY_JSON": "not-json"},
            {"CREATE_XCRESULT": "0"},
        ):
            with self.subTest(overrides=overrides):
                result, calls, _ = self.run_step(
                    TEST,
                    status=142,
                    env_overrides=overrides,
                )

                self.assertEqual(result.returncode, 142, result.stdout + result.stderr)
                self.assertEqual(len(calls), 1)
                self.assertNotIn("retrying once", result.stdout)

    def test_watchdog_kill_retries_only_zero_failure_result_bundle(self):
        for failed_tests, expected_calls, retry_expected in ((1, 1, False), (0, 2, True)):
            with self.subTest(failed_tests=failed_tests):
                result, calls, _ = self.run_step(
                    TEST,
                    status=142,
                    env_overrides={"XCRESULT_SUMMARY_JSON": f'{{"failedTests": {failed_tests}}}'},
                )

                self.assertEqual(result.returncode, 142, result.stdout + result.stderr)
                self.assertEqual(len(calls), expected_calls)
                self.assertEqual("retrying once" in result.stdout, retry_expected)


if __name__ == "__main__":
    unittest.main()
