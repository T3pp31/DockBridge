#!/usr/bin/env python3
"""Keep public release summaries delegated to the canonical security document."""
from pathlib import Path
import re
import unittest


ROOT = Path(__file__).resolve().parents[1]
POLICY = "docs/security.md#code-signing-and-distribution"
SUMMARIES = {
    "README.md": ("Download",),
    "SECURITY.md": ("Security posture (summary)", "Known constraints"),
}


def section(text, heading):
    return text.split(f"## {heading}\n", 1)[1].split("\n## ", 1)[0]


class ReleaseSecurityDocsTests(unittest.TestCase):
    def test_public_summaries_link_to_existing_canonical_section(self):
        target, anchor = POLICY.split("#", 1)
        canonical = (ROOT / target).read_text(encoding="utf-8")
        headings = re.findall(r"^#{1,6} (.+)$", canonical, re.MULTILINE)
        self.assertEqual(
            sum(heading.lower().replace(" ", "-") == anchor for heading in headings),
            1,
            "The canonical release policy anchor must resolve unambiguously",
        )
        for name, headings in SUMMARIES.items():
            with self.subTest(document=name):
                text = (ROOT / name).read_text(encoding="utf-8")
                self.assertRegex(section(text, headings[0]), rf"\[[^\]]+\]\({re.escape(POLICY)}\)")

    def test_canonical_unsigned_policy_and_verification_requirements(self):
        canonical = " ".join((ROOT / "docs/security.md").read_text(encoding="utf-8").split())
        for required in [
            "Current public releases are unsigned and are not notarized.",
            "SHA-256 checksum",
            "gh attestation verify",
            "Open Anyway",
            "downloaded DMG itself may be rejected as damaged",
            "quarantine-preserving installation workflow",
            "macOS installation guide",
            "Do not use `xattr`, remove quarantine attributes, disable Gatekeeper",
            "bypass explicit Open Anyway approval",
            "checksum retrieval and verification, read-only DMG mount, app copy, existing-app backup, and launch",
            "For higher-assurance environments",
            "not part of the basic non-technical installation flow",
            "Open the app only after checksum verification succeeds",
            "When the optional attestation check is used, a missing or failed attestation is also not a successful verification",
            "In-app update installation",
            "remains disabled for unsigned releases",
            "restore the signing steps in",
            "set-key-partition-list",
            "notarytool",
            "update the release gating tests",
        ]:
            with self.subTest(required=required):
                self.assertIn(required, canonical)

        roadmap = " ".join((ROOT / "docs/roadmap.md").read_text(encoding="utf-8").split())
        self.assertIn("workflow-side signing steps were removed", roadmap)

        readme_download = section((ROOT / "README.md").read_text(encoding="utf-8"), "Download")
        self.assertIn("first-launch approval steps", readme_download)
        self.assertIn("Never use `xattr`", readme_download)
        self.assertIn("does not require GitHub CLI", readme_download)
        self.assertIn("technical users can additionally run `gh attestation verify`", readme_download)

    def test_summaries_do_not_duplicate_signing_or_notarization_status(self):
        # Both affirmative and negative status claims belong only in the policy.
        # This catches the old "unsigned / not notarized" and "signed and
        # notarized" claims, including the second stale Known constraints entry.
        for name, headings in SUMMARIES.items():
            text = (ROOT / name).read_text(encoding="utf-8")
            for heading in headings:
                with self.subTest(document=name, section=heading):
                    self.assertNotRegex(
                        section(text, heading),
                        r"(?i)\b(?:unsigned|signed|notari[sz](?:ed|ation)|developer id)\b",
                        "Keep release status in docs/security.md, not in public summaries",
                    )


if __name__ == "__main__":
    unittest.main()
