#!/usr/bin/env python3
"""Package the cross-platform egui executable as a release asset."""
import argparse
import hashlib
import plistlib
import shutil
import tarfile
import zipfile
from pathlib import Path


def write_sha256(asset: Path) -> None:
    digest = hashlib.sha256()
    with asset.open("rb") as file:
        for chunk in iter(lambda: file.read(1024 * 1024), b""):
            digest.update(chunk)
    asset.with_name(asset.name + ".sha256").write_text(
        f"{digest.hexdigest()}  {asset.name}\n", encoding="utf-8"
    )


def package_linux(binary: Path, asset: Path) -> None:
    with tarfile.open(asset, "w:gz") as archive:
        archive.add(binary, arcname="dockbridge-gui")


def zip_add_file(archive: zipfile.ZipFile, source: Path, arcname: str) -> None:
    info = zipfile.ZipInfo.from_file(source, arcname)
    info.compress_type = zipfile.ZIP_DEFLATED
    with source.open("rb") as file, archive.open(info, "w") as zipped:
        shutil.copyfileobj(file, zipped, length=1024 * 1024)


def package_windows(binary: Path, asset: Path) -> None:
    with zipfile.ZipFile(asset, "w") as archive:
        zip_add_file(archive, binary, "dockbridge-gui.exe")


def package_macos(binary: Path, asset: Path, version: str) -> None:
    app_name = "DockBridge-egui.app"
    executable = "dockbridge-gui"
    plist = {
        "CFBundleDevelopmentRegion": "en",
        "CFBundleExecutable": executable,
        "CFBundleIdentifier": "com.dockbridge.egui",
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleName": "DockBridge",
        "CFBundleDisplayName": "DockBridge",
        "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": version,
        "CFBundleVersion": version,
        "LSMinimumSystemVersion": "15.0",
        "NSHighResolutionCapable": True,
        "CFBundleURLTypes": [
            {
                "CFBundleURLName": "SFTP URL",
                "CFBundleURLSchemes": ["sftp"],
            }
        ],
    }
    with zipfile.ZipFile(asset, "w") as archive:
        executable_arcname = f"{app_name}/Contents/MacOS/{executable}"
        zip_add_file(archive, binary, executable_arcname)
        plist_name = f"{app_name}/Contents/Info.plist"
        archive.writestr(plist_name, plistlib.dumps(plist), compress_type=zipfile.ZIP_DEFLATED)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--platform", choices=("linux", "windows", "macos"), required=True)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--asset-name", required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()

    if not args.binary.is_file():
        parser.error(f"binary does not exist: {args.binary}")
    if (
        not args.asset_name
        or "/" in args.asset_name
        or "\\" in args.asset_name
        or args.asset_name in {".", ".."}
    ):
        parser.error("asset name must be a non-empty file name")
    expected_suffix = ".tar.gz" if args.platform == "linux" else ".zip"
    if not args.asset_name.endswith(expected_suffix):
        parser.error(f"{args.platform} asset name must end with {expected_suffix}")

    args.out.mkdir(parents=True, exist_ok=True)
    asset = args.out / args.asset_name
    if args.platform == "linux":
        package_linux(args.binary, asset)
    elif args.platform == "windows":
        package_windows(args.binary, asset)
    else:
        package_macos(args.binary, asset, args.version)
    write_sha256(asset)
    print(asset)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
