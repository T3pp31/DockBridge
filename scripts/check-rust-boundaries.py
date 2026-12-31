#!/usr/bin/env python3
"""Deterministic architecture boundary checks for the Rust workspace."""
from __future__ import annotations

import argparse
import pathlib
import re
import sys

FORBIDDEN_CRATE_DEPS: dict[str, tuple[tuple[str, str], ...]] = {
    "crates/core/Cargo.toml": (
        (
            "dockbridge-uniffi",
            "crates/core is the domain engine and must never depend on crates/uniffi. "
            "Keep FFI types in crates/uniffi and domain types in crates/core.",
        ),
        (
            "dockbridge-cli",
            "crates/core is the domain engine and must never depend on crates/cli. "
            "Move shared logic into crates/core instead.",
        ),
    ),
    "crates/uniffi/Cargo.toml": (
        (
            "dockbridge-cli",
            "crates/uniffi must depend only on crates/core, never crates/cli.",
        ),
    ),
    "crates/cli/Cargo.toml": (
        (
            "dockbridge-uniffi",
            "crates/cli must depend on crates/core directly, not through crates/uniffi.",
        ),
    ),
}

CORE_FORBIDDEN_PATTERNS: tuple[tuple[str, re.Pattern[str], str], ...] = (
    (
        "no_stdout_in_core",
        re.compile(r"\b(?:println|print|eprintln|eprint)!\s*\("),
        "crates/core is a library shared by macOS and CLI; do not write to stdout/stderr. "
        "Use `tracing` macros or return typed `AppError` values instead.",
    ),
    (
        "no_dbg_in_core",
        re.compile(r"\bdbg!\s*\("),
        "Remove `dbg!()` from production code; use structured `tracing::debug!` instead.",
    ),
    (
        "no_process_exit_in_core",
        re.compile(r"\bstd::process::exit\s*\("),
        "Never terminate the process from crates/core. Propagate a typed `AppError` to the caller.",
    ),
)


def strip_test_module(source: str) -> str:
    marker = re.search(r"(?m)^#\[cfg\(test\)\]", source)
    return source[: marker.start()] if marker else source


def strip_comments_and_strings(source: str) -> str:
    result: list[str] = []
    i = 0
    n = len(source)
    while i < n:
        if source.startswith("//", i):
            end = source.find("\n", i)
            if end == -1:
                break
            result.append("\n")
            i = end + 1
            continue
        if source.startswith("/*", i):
            depth = 1
            j = i + 2
            while j < n and depth:
                if source.startswith("/*", j):
                    depth += 1
                    j += 2
                elif source.startswith("*/", j):
                    depth -= 1
                    j += 2
                else:
                    result.append("\n" if source[j] == "\n" else " ")
                    j += 1
            i = j
            continue
        if source[i] == '"':
            j = i + 1
            escaped = False
            while j < n:
                ch = source[j]
                if escaped:
                    escaped = False
                elif ch == "\\":
                    escaped = True
                elif ch == '"':
                    j += 1
                    break
                if ch == "\n":
                    result.append("\n")
                j += 1
            i = j
            continue
        result.append(source[i])
        i += 1
    return "".join(result)


def check(root: pathlib.Path) -> list[str]:
    violations: list[str] = []

    for rel_manifest, rules in FORBIDDEN_CRATE_DEPS.items():
        manifest = root / rel_manifest
        if not manifest.is_file():
            continue
        content = manifest.read_text(encoding="utf-8")
        for line_no, raw_line in enumerate(content.splitlines(), start=1):
            line = raw_line.split("#", 1)[0]
            for dep_name, message in rules:
                if re.search(rf"(?<!-)\b{re.escape(dep_name)}\b", line):
                    violations.append(
                        f"{rel_manifest}:{line_no}: error: {message} [rust-crate-boundary]"
                    )

    core_src = root / "crates/core/src"
    if core_src.is_dir():
        for path in sorted(core_src.rglob("*.rs")):
            source_relative = path.relative_to(core_src)
            if (
                source_relative.parts[0] == "bin"
                or path.name in ("tests.rs", "test_server.rs")
                or "tests" in path.parts
            ):
                continue
            relative = path.relative_to(root).as_posix()
            prod = strip_comments_and_strings(strip_test_module(path.read_text(encoding="utf-8")))
            for line_no, line in enumerate(prod.splitlines(), start=1):
                for rule_id, pattern, message in CORE_FORBIDDEN_PATTERNS:
                    if pattern.search(line):
                        violations.append(
                            f"{relative}:{line_no}: error: {message} [{rule_id}]"
                        )

    gui_src = root / "crates/gui/src"
    for path in sorted(gui_src.rglob("*.rs")):
        if path == gui_src / "backend.rs":
            continue
        relative = path.relative_to(root).as_posix()
        source = strip_comments_and_strings(path.read_text(encoding="utf-8"))
        for line_no, line in enumerate(source.splitlines(), start=1):
            if re.search(r"\bdockbridge_uniffi\b", line):
                violations.append(
                    f"{relative}:{line_no}: error: Use GUI types outside backend.rs; "
                    "convert UniFFI types in the backend. [gui-uniffi-boundary]"
                )

    return violations


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "root",
        nargs="?",
        type=pathlib.Path,
        default=pathlib.Path(__file__).resolve().parents[1],
    )
    args = parser.parse_args()
    violations = check(args.root.resolve())
    for violation in violations:
        print(violation)
    if violations:
        print(
            f"rust boundary check failed: {len(violations)} violation(s)",
            file=sys.stderr,
        )
        return 1
    print("rust boundary check passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
