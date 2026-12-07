#!/usr/bin/env python3
"""Content regressions for the macOS 15+ download site's install instructions."""
from html.parser import HTMLParser
from pathlib import Path
import unittest


PAGE = Path(__file__).resolve().parents[1] / "website" / "index.html"


class InstallStepsParser(HTMLParser):
    def __init__(self):
        super().__init__()
        self.in_install = False
        self.current_step = None
        self.steps = []

    def handle_starttag(self, tag, attrs):
        if tag == "section" and dict(attrs).get("id") == "install":
            self.in_install = True
        if self.in_install and tag == "li":
            self.current_step = []

    def handle_data(self, data):
        if self.current_step is not None:
            self.current_step.append(data)

    def handle_endtag(self, tag):
        if tag == "li" and self.current_step is not None:
            self.steps.append(" ".join("".join(self.current_step).split()))
            self.current_step = None
        if tag == "section":
            self.in_install = False


class WebsiteInstallTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        parser = InstallStepsParser()
        parser.feed(PAGE.read_text(encoding="utf-8"))
        cls.steps = parser.steps
        cls.instructions = " ".join(parser.steps)

    def test_verified_install_and_launch_flow_is_preserved(self):
        self.assertGreaterEqual(len(self.steps), 5)
        for step, expected in zip(self.steps, [
            "Download the latest", "Before opening the DMG", "Double-click the verified DMG",
            "Drag DockBridge.app", "Open DockBridge from Applications",
        ]):
            self.assertIn(expected, step)
        self.assertIn("Applications", self.steps[3])

    def test_checksum_and_attestation_are_required_before_mounting(self):
        for action in [
            ".dmg.sha256", "same GitHub Release", "gh attestation verify",
            "shasum -a 256 -c", "--repo T3pp31/DockBridge", "must report OK",
            "must succeed", "delete the download and do not open it",
        ]:
            self.assertIn(action, self.instructions)

        positions = [
            self.instructions.index("Before opening the DMG"),
            self.instructions.index("shasum -a 256 -c"),
            self.instructions.index("gh attestation verify \"DockBridge"),
            self.instructions.index("Double-click the verified DMG"),
            self.instructions.index("Open DockBridge from Applications"),
        ]
        self.assertEqual(positions, sorted(positions))

    def test_no_gatekeeper_bypass_or_quarantine_removal_instructions(self):
        lowered = self.instructions.lower()
        for forbidden in [
            "open anyway", "privacy & security", "right-click", "control-click", "xattr",
        ]:
            self.assertNotIn(forbidden, lowered)
        self.assertIn("do not override Gatekeeper", self.instructions)
        self.assertIn("report the mismatch on GitHub", self.instructions)


if __name__ == "__main__":
    unittest.main()
