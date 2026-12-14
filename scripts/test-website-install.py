#!/usr/bin/env python3
"""Content regressions for the macOS 15+ download site's install instructions."""
from html import unescape
from html.parser import HTMLParser
from pathlib import Path
import re
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
PAGE = ROOT / "website" / "index.html"
README = ROOT / "README.md"


def normalized(text):
    return " ".join(text.split())


class InstallSectionParser(HTMLParser):
    def __init__(self):
        super().__init__()
        self.in_install = False
        self.section_depth = 0
        self.current_step = None
        self.current_pre = None
        self.steps = []
        self.pre_blocks = []
        self.install_text_parts = []
        self.page_text_parts = []

    def handle_starttag(self, tag, attrs):
        if not self.in_install and tag == "section" and dict(attrs).get("id") == "install":
            self.in_install = True
            self.section_depth = 1
        elif self.in_install and tag == "section":
            self.section_depth += 1

        if self.in_install and tag == "li":
            self.current_step = []
        if self.in_install and tag == "pre":
            self.current_pre = []

    def handle_data(self, data):
        self.page_text_parts.append(data)
        if self.in_install:
            self.install_text_parts.append(data)
        if self.current_step is not None:
            self.current_step.append(data)
        if self.current_pre is not None:
            self.current_pre.append(data)

    def handle_endtag(self, tag):
        if tag == "li" and self.current_step is not None:
            self.steps.append(normalized("".join(self.current_step)))
            self.current_step = None
        if tag == "pre" and self.current_pre is not None:
            self.pre_blocks.append("".join(self.current_pre).strip())
            self.current_pre = None
        if self.in_install and tag == "section":
            self.section_depth -= 1
            if self.section_depth == 0:
                self.in_install = False


def release_config(*args):
    result = subprocess.run(
        ["bash", str(ROOT / "scripts" / "release-config.sh"), *args],
        cwd=ROOT,
        check=True,
        capture_output=True,
        text=True,
        timeout=5,
    )
    return result.stdout.strip()


class WebsiteInstallTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        parser = InstallSectionParser()
        parser.feed(PAGE.read_text(encoding="utf-8"))
        cls.steps = parser.steps
        cls.pre_blocks = parser.pre_blocks
        cls.instructions = normalized(" ".join(parser.steps))
        cls.install_text = normalized(" ".join(parser.install_text_parts))
        cls.page_text = normalized(" ".join(parser.page_text_parts))

    def test_verified_install_and_launch_flow_is_preserved(self):
        self.assertGreaterEqual(len(self.steps), 5)
        for step, expected in zip(self.steps, [
            "Download the latest", "Before opening the DMG", "Double-click the verified DMG",
            "Drag DockBridge.app", "Open DockBridge from Applications",
        ]):
            self.assertIn(expected, step)
        self.assertIn("Applications", self.steps[3])

    def test_checksum_is_required_before_mounting_without_github_cli(self):
        for action in [
            ".dmg.sha256", "same GitHub Release", "shasum -a 256 -c",
            "must report OK", "delete the download and do not open it",
            "GitHub CLI is not required", "optionally verify build provenance",
        ]:
            self.assertIn(action, self.instructions)

        positions = [
            self.instructions.index("Before opening the DMG"),
            self.instructions.index("shasum -a 256 -c"),
            self.instructions.index("Double-click the verified DMG"),
            self.instructions.index("Open DockBridge from Applications"),
        ]
        self.assertEqual(positions, sorted(positions))

    def test_verification_command_is_versioned_and_download_directory_neutral(self):
        self.assertEqual(len(self.pre_blocks), 1, "Keep one copyable verification example")
        snippet = self.pre_blocks[0]
        self.assertIn('VERSION="X.Y.Z"', snippet)
        self.assertNotIn("cd ", snippet)
        self.assertIn("In that directory", self.instructions)
        self.assertIn("without the leading v", self.instructions)

        expanded_asset = release_config(
            "--expand", "asset_name_template", "--version", "X.Y.Z"
        )
        asset_pattern = expanded_asset.replace("X.Y.Z", "${VERSION}")
        self.assertIn(f'shasum -a 256 -c "{asset_pattern}.sha256"', snippet)
        self.assertNotIn("gh attestation verify", snippet)
        self.assertIn(asset_pattern.replace("${VERSION}", "*"), self.steps[0])

    def test_website_verification_command_matches_readme_canonical_example(self):
        readme = README.read_text(encoding="utf-8")
        download = readme.split("### Verify a download\n", 1)[1].split("\n## ", 1)[0]
        examples = re.findall(r"```bash\n(.*?)```", download, re.DOTALL)
        self.assertEqual(len(examples), 1, "Keep one canonical README verification example")
        self.assertEqual(self.pre_blocks, [example.strip() for example in examples])

    def test_unsigned_launch_requires_explicit_settings_approval_after_verification(self):
        for required in [
            "unsigned and not notarized", "Only if checksum verification succeeded",
            "System Settings → Privacy & Security → Open Anyway",
            "Never use xattr", "remove quarantine attributes", "delete the download instead",
        ]:
            self.assertIn(required, self.install_text)

        positions = [
            self.instructions.index("shasum -a 256 -c"),
            self.instructions.index("Open DockBridge from Applications"),
            self.instructions.index("Open Anyway"),
        ]
        self.assertEqual(positions, sorted(positions))

        open_anyway_steps = [step for step in self.steps if "Open Anyway" in step]
        self.assertEqual(len(open_anyway_steps), 1)
        self.assertIn("Only if checksum verification succeeded", open_anyway_steps[0])

        lowered = self.page_text.lower()
        for forbidden in [
            "right-click", "control-click", "xattr -", "run xattr", "spctl", "master-disable",
            "allow anyway", "disable gatekeeper", "override gatekeeper",
        ]:
            self.assertNotIn(forbidden, lowered)

        plain_text = self.page_text.replace("`", "")
        xattr_sentences = re.findall(r"[^.!?]*\bxattr\b[^.!?]*[.!?]", plain_text, flags=re.IGNORECASE)
        self.assertGreaterEqual(len(xattr_sentences), 1)
        for sentence in xattr_sentences:
            self.assertRegex(sentence.lower(), r"\bnever\s+use\s+xattr\b")


class WebsiteJapaneseGuideTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.guide = (ROOT / "website" / "install-guide-ja.html").read_text(encoding="utf-8")

    def test_guide_documents_macos_26_dmg_block_and_safe_buttons(self):
        for required in [
            "macOS 26",
            "damaged and can't be opened",
            "Move to Trash",
            "Cancel",
            "右クリック",
            "開けないことがあります",
        ]:
            with self.subTest(required=required):
                self.assertIn(required, self.guide)

    def test_guide_uses_quarantine_preserving_terminal_install(self):
        for required in [
            "hdiutil attach -nobrowse -readonly",
            "-mountpoint \"$MOUNTPOINT\"",
            "DockBridge-*-macOS.dmg DockBridge-*-macOS\\ \\(*\\).dmg DockBridge-*-macOS-[0-9]*.dmg",
            "ln -s \"$PWD/$DMG\" \"$VERIFY_DIR/$ASSET\"",
            "TARGET=\"/Applications/DockBridge.app\"",
            "TARGET=\"$HOME/Applications/DockBridge.app\"",
            "共有の/Applicationsに既存のDockBridgeがあります",
            "STAGED=\"$STAGING_DIR/DockBridge.app\"",
            "MOVED_BACKUP",
            "mv \"$MOVED_BACKUP\" \"$TARGET\"",
            "open \"$TARGET\"",
            "quarantineを削除しません",
            "quarantineを引き継いだまま",
        ]:
            with self.subTest(required=required):
                self.assertIn(required, self.guide)
        self.assertNotIn("xattr -", self.guide)
        self.assertNotIn("--no-quarantine", self.guide)
        self.assertNotIn("install-copy.sh", self.guide)
        self.assertNotIn("with administrator privileges", self.guide)
        self.assertNotIn("chown -R", self.guide)

    def test_guide_requires_checksum_and_keeps_attestation_optional(self):
        positions = [
            self.guide.index("shasum -a 256 -c"),
            self.guide.index("hdiutil attach"),
            self.guide.index("Open Anyway"),
        ]
        self.assertEqual(positions, sorted(positions))
        self.assertIn("GitHub CLIや追加ソフトウェアは不要", self.guide)
        self.assertIn("一般利用では必須ではありません", self.guide)
        self.assertIn("gh attestation verify", self.guide)
        self.assertIn("管理者ユーザー名とパスワード", self.guide)
        self.assertIn("Apple Developer Program", self.guide)

    def test_guide_screenshots_exist_and_are_referenced(self):
        for name in [
            "install-dmg-blocked.png",
            "install-app-not-opened.png",
            "install-open-anyway-confirm.png",
        ]:
            with self.subTest(asset=name):
                self.assertIn(f"assets/{name}", self.guide)
                self.assertTrue((ROOT / "website" / "assets" / name).is_file())

    def test_embedded_install_script_is_shell_syntax_checked_and_fail_closed(self):
        blocks = re.findall(r"<pre><code>(.*?)</code></pre>", self.guide, re.DOTALL)
        self.assertGreaterEqual(len(blocks), 1)
        wrapper = unescape(blocks[0])
        lines = wrapper.splitlines()
        self.assertEqual(lines[0], "bash <<'EOF'")
        self.assertEqual(lines[-1], "EOF")
        script = "\n".join(lines[1:-1])
        result = subprocess.run(
            ["bash", "-n", "-c", script], capture_output=True, text=True, timeout=5
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertLess(script.index("set -euo pipefail"), script.index("shasum -a 256 -c"))

    def test_checksum_failure_stops_before_mount_or_copy(self):
        blocks = re.findall(r"<pre><code>(.*?)</code></pre>", self.guide, re.DOTALL)
        wrapper = unescape(blocks[0])
        lines = wrapper.splitlines()
        script = "\n".join(lines[1:-1])
        with tempfile.TemporaryDirectory(prefix="dockbridge-guide-test-") as tmp:
            home = Path(tmp)
            downloads = home / "Downloads"
            downloads.mkdir()
            (downloads / "DockBridge-1.2.3-macOS-1.dmg").write_bytes(b"fixture dmg")
            bin_dir = home / "bin"
            bin_dir.mkdir()
            calls = home / "calls"
            (bin_dir / "curl").write_text(
                '#!/bin/sh\n'
                'echo curl "$2" >> "$GUIDE_CALLS"\n'
                'printf \'badchecksum  DockBridge-1.2.3-macOS.dmg\\n\' > "$4"\n'
            )
            (bin_dir / "shasum").write_text('#!/bin/sh\necho checksum-mismatch >&2\nexit 1\n')
            for name in ["hdiutil", "ditto", "open"]:
                (bin_dir / name).write_text(f"#!/bin/sh\necho {name} >> \"$GUIDE_CALLS\"\n")
            (bin_dir / "pgrep").write_text("#!/bin/sh\nexit 1\n")
            for executable in bin_dir.iterdir():
                executable.chmod(0o755)
            result = subprocess.run(
                ["/bin/bash", "--noprofile", "--norc", "-c", script],
                capture_output=True,
                text=True,
                timeout=10,
                env={
                    "HOME": str(home),
                    "PATH": f"{bin_dir}:/usr/bin:/bin:/usr/sbin:/sbin",
                    "GUIDE_CALLS": str(calls),
                },
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("checksum-mismatch", result.stderr)
            call_log = calls.read_text() if calls.exists() else ""
            self.assertIn(
                "curl https://github.com/T3pp31/DockBridge/releases/download/v1.2.3/DockBridge-1.2.3-macOS.dmg.sha256",
                call_log,
            )
            self.assertNotIn("hdiutil", call_log)
            self.assertNotIn("ditto", call_log)
            self.assertNotIn("open", call_log)

    def test_guide_matches_release_config_repo_and_asset_contract(self):
        repo = release_config("github_repo")
        expanded_asset = release_config(
            "--expand", "asset_name_template", "--version", "X.Y.Z"
        )
        asset_pattern = expanded_asset.replace("X.Y.Z", "${VERSION}")
        self.assertIn(f"https://github.com/{repo}/releases/download", self.guide)
        self.assertIn(f"--repo {repo}", self.guide)
        self.assertIn(f'ASSET="{asset_pattern}"', self.guide)

    def test_guide_safe_button_instructions_are_negative_and_explicit(self):
        self.assertIn("検証前に <strong>Move to Trash</strong> を押さないでください", self.guide)
        self.assertIn("<strong>Move to Trash</strong> ではなく <strong>Cancel</strong>", self.guide)
        self.assertIn("<strong>Move to Trash</strong> ではなく <strong>Done</strong>", self.guide)

    def test_guide_screenshots_reserve_dimensions(self):
        for dimensions in [
            'install-dmg-blocked.png" width="318" height="418"',
            'install-app-not-opened.png" width="318" height="398"',
            'install-open-anyway-confirm.png" width="318" height="418"',
        ]:
            with self.subTest(dimensions=dimensions):
                self.assertIn(dimensions, self.guide)


if __name__ == "__main__":
    unittest.main()
