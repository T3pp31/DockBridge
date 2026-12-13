#!/usr/bin/env python3
"""Verify that the prebuilt Rust/UniFFI artifacts Xcode consumes are current."""
import pathlib
import sys

CARGO_FIXED_INPUTS = (
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
)
GENERATION_FIXED_INPUTS = (
    "scripts/build-rust.sh",
    "scripts/generate-uniffi.sh",
    "scripts/uniffi-mtime-guard.py",
)
INPUT_SUFFIXES = {".rs", ".toml", ".udl"}


def fixed_inputs(root, relative_paths):
    for rel in relative_paths:
        path = root / rel
        if path.is_file():
            yield path


def rust_source_inputs(root):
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
    library = root / "target" / profile / "libdockbridge_uniffi.a"
    stamp = root / "target" / profile / "uniffi-artifacts.stamp"
    library_stamp = pathlib.Path(str(library) + ".build.stamp")
    artifacts = [
        library,
        generated / "DockBridgeUniffi.swift",
        generated / "Headers/dockbridge_uniffiFFI.h",
        generated / "Headers/module.modulemap",
    ]
    missing = [path for path in [*artifacts, stamp] if not path.is_file()]
    source_inputs = list(rust_source_inputs(root))
    generation_inputs = [
        *source_inputs,
        *fixed_inputs(root, CARGO_FIXED_INPUTS),
        *fixed_inputs(root, GENERATION_FIXED_INPUTS),
    ]
    library_inputs = [
        *source_inputs,
        *fixed_inputs(root, CARGO_FIXED_INPUTS),
    ]

    def instructions():
        print("error: Rust/UniFFI artifacts are missing or stale.", file=sys.stderr)
        print("Run this from the repository root outside Xcode, then rebuild:", file=sys.stderr)
        print(f"  ./scripts/generate-uniffi.sh \"\" {profile}", file=sys.stderr)

    if missing:
        instructions()
        for path in missing:
            print(f"  missing: {path}", file=sys.stderr)
        return 1

    stale_witnesses = []
    if generation_inputs:
        newest_input = max(generation_inputs, key=lambda path: path.stat().st_mtime)
        if newest_input.stat().st_mtime > stamp.stat().st_mtime:
            stale_witnesses.append(("artifact stamp", stamp, newest_input))
    if library_inputs:
        newest_library_input = max(library_inputs, key=lambda path: path.stat().st_mtime)
        library_freshness = library
        library_label = "static library"
        if library_stamp.is_file() and library_stamp.stat().st_mtime > library.stat().st_mtime:
            library_freshness = library_stamp
            library_label = "static library build stamp"
        if newest_library_input.stat().st_mtime > library_freshness.stat().st_mtime:
            stale_witnesses.append((library_label, library_freshness, newest_library_input))
    if stale_witnesses:
        instructions()
        for label, path, newest_input in stale_witnesses:
            print(f"  newest input for {label}: {newest_input}", file=sys.stderr)
            print(f"  stale {label}: {path}", file=sys.stderr)
        return 1

    print(f"Rust/UniFFI artifacts are present for the {profile} profile.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
