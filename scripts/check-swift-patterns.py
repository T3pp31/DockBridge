#!/usr/bin/env python3
"""Deterministic source guards for Swift patterns that must stay encapsulated."""
import argparse
import pathlib
import re
import sys
from dataclasses import dataclass


@dataclass(frozen=True)
class Rule:
    rule_id: str
    pattern: re.Pattern[str]
    message: str
    allowed_files: frozenset[str] = frozenset()
    multiline: bool = False


RULES = (
    Rule(
        "no_direct_task_detached",
        re.compile(r"Task\.detached"),
        "Direct Task.detached hides executor and cancellation semantics. "
        "Use BlockingWork for local synchronous work or RustBridgeActor for synchronous Rust FFI.",
        frozenset({
            "Services/BlockingWork.swift",
            "Services/RustBridgeActor.swift",
        }),
    ),
    Rule(
        "no_print",
        re.compile(r"\bprint\s*\("),
        "Do not print unstructured diagnostics. Use AppLogging or typed error propagation.",
    ),
    Rule(
        "no_todo_comment",
        re.compile(r"\b(?:TODO|FIXME|HACK)\b"),
        "Do not justify deferred work in comments. Fix the root cause or encode the invariant "
        "in types, tests, or tracked verification.",
    ),
    Rule(
        "no_empty_catch",
        re.compile(r"catch\s*\{\s*\}", re.DOTALL),
        "Do not swallow errors with an empty catch. Propagate the error or handle the typed failure explicitly.",
        multiline=True,
    ),
)


def line_number(source: str, offset: int) -> int:
    return source.count("\n", 0, offset) + 1


def iter_swift_files(root: pathlib.Path):
    app_root = root / "apps/macos/DockBridge"
    for path in sorted(app_root.rglob("*.swift")):
        relative = path.relative_to(app_root).as_posix()
        if relative.startswith("Generated/"):
            continue
        yield path, relative


def check(root: pathlib.Path) -> list[str]:
    violations = []
    for path, relative in iter_swift_files(root):
        source = path.read_text()
        for rule in RULES:
            if rule.rule_id == "no_direct_task_detached" and relative in rule.allowed_files:
                continue
            matches = rule.pattern.finditer(source) if rule.multiline else None
            if matches is None:
                for number, line in enumerate(source.splitlines(), start=1):
                    if rule.pattern.search(line):
                        violations.append(
                            f"{path}:{number}: error: {rule.message} [{rule.rule_id}]"
                        )
            else:
                for match in matches:
                    violations.append(
                        f"{path}:{line_number(source, match.start())}: error: {rule.message} [{rule.rule_id}]"
                    )
    return violations


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "root",
        nargs="?",
        type=pathlib.Path,
        default=pathlib.Path(__file__).resolve().parents[1],
        help="repository root to scan (defaults to this script's repository)",
    )
    args = parser.parse_args()
    violations = check(args.root.resolve())
    for violation in violations:
        print(violation)
    if violations:
        print(f"swift pattern check failed: {len(violations)} violation(s)", file=sys.stderr)
        return 1
    print("swift pattern check passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
