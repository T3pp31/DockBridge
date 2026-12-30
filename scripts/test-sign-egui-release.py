#!/usr/bin/env python3
"""Exercise signing and verification with disposable locally generated test keys."""
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]


@unittest.skipUnless(shutil.which("openssl"), "OpenSSL 3 required")
class SignEguiReleaseTests(unittest.TestCase):
    def setUp(self):
        if not subprocess.check_output(["openssl", "version"]).startswith(b"OpenSSL 3."):
            self.skipTest("OpenSSL 3 required")
        temp = tempfile.TemporaryDirectory(prefix="egui-sign-tests-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        (self.root / "scripts").mkdir()
        (self.root / "config").mkdir()
        self.script = self.root / "scripts" / "sign-egui-release.py"
        shutil.copyfile(ROOT / "scripts" / self.script.name, self.script)
        self.pin = self.root / "config" / "egui-update-public-key.hex"
        self.pin.write_text("")
        self.output = self.root / "github-output"
        self.assets = [self.root / f"DockBridge-1.2.0-{platform}.zip" for platform in ("one", "two", "three")]
        for asset in self.assets:
            contents = b"release fixture"
            asset.write_bytes(contents)
            asset.with_suffix(".zip.sha256").write_bytes(
                f"{hashlib.sha256(contents).hexdigest()}  {asset.name}\n".encode()
            )

    def generate_key(self):
        private = subprocess.check_output(["openssl", "genpkey", "-algorithm", "ED25519"])
        public = subprocess.check_output(["openssl", "pkey", "-pubout", "-outform", "DER"], input=private)
        return private.decode(), public

    def sign(self, key=""):
        return subprocess.run(
            [sys.executable, "-B", self.script, *self.assets],
            env={**os.environ, "EGUI_UPDATE_SIGNING_KEY_PEM": key, "GITHUB_OUTPUT": str(self.output)},
            capture_output=True, text=True, timeout=10,
        )

    def test_unprovisioned_signer_produces_no_signatures(self):
        result = self.sign()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.output.exists())
        self.assertEqual(list(self.root.glob("*.sig")), [])

    def test_signatures_verify_against_pinned_key(self):
        private, public = self.generate_key()
        self.pin.write_text(public[-32:].hex())
        result = self.sign(private)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.output.read_text(), "enabled=true\n")
        public_path = self.root / "public.der"
        public_path.write_bytes(public)
        for asset in self.assets:
            signature = asset.with_suffix(".zip.sha256.sig")
            subprocess.run([
                "openssl", "pkeyutl", "-verify", "-rawin", "-pubin", "-keyform", "DER",
                "-inkey", public_path, "-in", asset.with_suffix(".zip.sha256"), "-sigfile", signature,
            ], check=True, capture_output=True)

    def test_pin_requires_matching_credential_and_archive_bytes(self):
        private, public = self.generate_key()
        other_key, _ = self.generate_key()
        self.pin.write_text(public[-32:].hex())
        self.assertIn("Missing", self.sign().stderr)
        self.assertIn("does not match", self.sign(other_key).stderr)
        self.assets[0].write_bytes(b"different release fixture")
        self.assertIn("does not match archive", self.sign(private).stderr)
        self.assertFalse(self.output.exists())
        self.assertEqual(list(self.root.glob("*.sig")), [])


if __name__ == "__main__":
    unittest.main()
