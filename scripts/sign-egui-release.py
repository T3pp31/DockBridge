#!/usr/bin/env python3
"""Sign the canonical checksum of each staged egui archive with OpenSSL 3."""

import argparse
import hashlib
import os
import re
import subprocess
import tempfile
from pathlib import Path

PIN = Path(__file__).resolve().parents[1] / "config" / "egui-update-public-key.hex"
ED25519_SPKI_PREFIX = bytes.fromhex("302a300506032b6570032100")


def sign_assets(pin: str, private_key: str, assets: list[Path]) -> None:
    if not re.fullmatch(r"[a-fA-F0-9]{64}", pin):
        raise SystemExit("Invalid egui update public key pin")
    if not private_key:
        raise SystemExit("Missing egui update signing credential for configured pin")

    with tempfile.TemporaryDirectory(prefix="egui-sign-") as temp:
        key_path = Path(temp) / "key.pem"
        with os.fdopen(os.open(key_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as key_file:
            key_file.write(private_key)

        public_key = subprocess.check_output(
            ["openssl", "pkey", "-in", key_path, "-passin", "pass:", "-pubout", "-outform", "DER"],
            stdin=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        if public_key != ED25519_SPKI_PREFIX + bytes.fromhex(pin):
            raise SystemExit("egui signing credential does not match the pinned Ed25519 public key")

        for asset in assets:
            digest = hashlib.sha256()
            with asset.open("rb") as archive:
                for chunk in iter(lambda: archive.read(1024 * 1024), b""):
                    digest.update(chunk)
            manifest = f"{digest.hexdigest()}  {asset.name}\n".encode()
            checksum = asset.with_name(asset.name + ".sha256")
            if checksum.read_bytes() != manifest:
                raise SystemExit(f"Staged egui checksum does not match archive: {asset.name}")
            manifest_path = Path(temp) / "manifest"
            manifest_path.write_bytes(manifest)
            signature = subprocess.check_output(
                ["openssl", "pkeyutl", "-sign", "-rawin", "-inkey", key_path, "-passin", "pass:",
                 "-in", manifest_path],
                stdin=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            if len(signature) != 64:
                raise SystemExit("Invalid Ed25519 signature length")
            with checksum.with_name(checksum.name + ".sig").open("xb") as output:
                output.write(signature)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("assets", nargs=3, type=Path)
    args = parser.parse_args()
    pin = PIN.read_text().strip()
    if not pin:
        print("No egui update key pinned; verified in-app downloads remain disabled")
        return
    try:
        sign_assets(pin, os.environ.pop("EGUI_UPDATE_SIGNING_KEY_PEM", ""), args.assets)
    except subprocess.CalledProcessError:
        raise SystemExit("OpenSSL failed to sign egui update checksums") from None
    with Path(os.environ["GITHUB_OUTPUT"]).open("a") as output:
        print("enabled=true", file=output)


if __name__ == "__main__":
    main()
