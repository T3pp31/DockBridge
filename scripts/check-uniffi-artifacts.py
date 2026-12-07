#!/usr/bin/env python3
"""Verify that the prebuilt Rust/UniFFI artifacts Xcode consumes are current."""
import pathlib
import sys

FIXED_INPUTS = (
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "scripts/build-rust.sh",
    "scripts/generate-uniffi.sh",
)
INPUT_SUFFIXES = {".rs", ".toml", ".udl"}


def rust_inputs(root):
    for rel in FIXED_INPUTS:
        path = root / rel
        if path.is_file():
            yield path
    for top in ("crates/core", "crates/uniffi", "vendor"):
        base = root / top
        if not base.is_dir():
            continue
        for path in base.rglob("*"):
            if "target" in path.relative_to(base).parts:
                continue
            if path.is_file() and path.suffix in INPUT_SUFFIXES:
                yield path


def main():
    if len(sys.argv) != 3:
        print(f"Usage: {sys.argv[0]} <repo-root> <release|debug>", file=sys.stderr)
        return 2

    root = pathlib.Path(sys.argv[1]).resolve()
    profile = sys.argv[2]
    if profile not in {"release", "debug"}:
        print(f"error: unsupported profile '{profile}' (use release or debug)", file=sys.stderr)
        return 2

    generated = root / "apps/macos/DockBridge/Generated"
    outputs = [
        root / "target" / profile / "libdockbridge_uniffi.a",
        generated / "DockBridgeUniffi.swift",
        generated / "Headers/dockbridge_uniffiFFI.h",
        generated / "Headers/module.modulemap",
    ]
    missing = [path for path in outputs if not path.is_file()]
    inputs = list(rust_inputs(root))

    def instructions():
        print("error: Rust/UniFFI artifacts are missing or stale.", file=sys.stderr)
        print("Run this from the repository root outside Xcode, then rebuild:", file=sys.stderr)
        print(f"  ./scripts/generate-uniffi.sh \"\" {profile}", file=sys.stderr)

    if missing:
        instructions()
        for path in missing:
            print(f"  missing: {path}", file=sys.stderr)
        return 1

    if inputs:
        newest_input = max(inputs, key=lambda path: path.stat().st_mtime)
        oldest_output = min(outputs, key=lambda path: path.stat().st_mtime)
        if newest_input.stat().st_mtime > oldest_output.stat().st_mtime:
            instructions()
            print(f"  newest input: {newest_input}", file=sys.stderr)
            print(f"  oldest output: {oldest_output}", file=sys.stderr)
            return 1

    print(f"Rust/UniFFI artifacts are present for the {profile} profile.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
