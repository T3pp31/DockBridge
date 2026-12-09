#!/usr/bin/env python3
"""Deterministic source guards for Swift patterns and layer boundaries."""
from __future__ import annotations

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
    scope_prefixes: tuple[str, ...] = ()
    multiline: bool = False
    target: str = "code"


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
        "no_direct_task_sleep",
        re.compile(r"\bTask\.sleep\b"),
        "Direct Task.sleep makes polling and timeouts non-deterministic. "
        "Inject AppClock (defaulting to SystemAppClock()) instead of calling Task.sleep directly.",
        frozenset({
            "Services/AppClock.swift",
        }),
    ),
    Rule(
        "no_direct_nsworkspace",
        re.compile(r"\bNSWorkspace\b"),
        "Direct NSWorkspace calls leak desktop OS side effects across layers. "
        "Delegate to SystemWorkspaceService instead.",
        frozenset({
            "Services/SystemWorkspaceService.swift",
        }),
    ),
    Rule(
        "no_direct_dispatch_queue",
        re.compile(r"\bDispatchQueue\b"),
        "Avoid raw DispatchQueue in Swift Concurrency code. "
        "Use async/await, @MainActor, BlockingWork, or RustBridgeActor instead.",
    ),
    Rule(
        "no_swiftui_in_models",
        re.compile(r"^\s*import\s+SwiftUI\b"),
        "Models/ must stay UI-framework independent. "
        "Move SwiftUI views or modifiers to Views/ or UI/.",
        scope_prefixes=("Models/",),
    ),
    Rule(
        "no_direct_uniffi_client_in_views",
        re.compile(r"\bDockBridgeClient\b"),
        "Views/ must not touch DockBridgeClient directly. "
        "Route remote operations through ViewModels/ and RemoteBridging.",
        scope_prefixes=("Views/",),
    ),
    Rule(
        "no_direct_filemanager_in_views",
        re.compile(r"\bFileManager\.default\b"),
        "Views/ must not perform direct FileManager.default I/O. "
        "Move filesystem logic into Services/ or ViewModels/ via BlockingWork.",
        scope_prefixes=("Views/",),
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
        target="comments",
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


def mask_segment(segment: str) -> str:
    return "".join("\n" if char == "\n" else " " for char in segment)


def masked_swift_sources(source: str) -> tuple[str, str]:
    """Return same-length source masks for Swift code and comments.

    String contents are removed from both masks. Comments are removed from the
    code mask but preserved in the comment mask, so line-oriented rules do not
    fire on prose or string literals while TODO rules still inspect comments.
    This is a lightweight lexer for guardrails, not a complete Swift parser.
    """
    code = []
    comments = []
    index = 0
    length = len(source)

    def emit_code(char: str) -> None:
        code.append(char)
        comments.append("\n" if char == "\n" else " ")

    def emit_comment(segment: str) -> None:
        code.append(mask_segment(segment))
        comments.append(segment)

    def emit_ignored(segment: str) -> None:
        masked = mask_segment(segment)
        code.append(masked)
        comments.append(masked)

    while index < length:
        if source.startswith("//", index):
            end = source.find("\n", index)
            if end == -1:
                end = length
            segment = source[index:end]
            emit_comment(segment)
            index = end
            continue

        if source.startswith("/*", index):
            depth = 1
            end = index + 2
            while end < length and depth:
                if source.startswith("/*", end):
                    depth += 1
                    end += 2
                elif source.startswith("*/", end):
                    depth -= 1
                    end += 2
                else:
                    end += 1
            segment = source[index:end]
            emit_comment(segment)
            index = end
            continue

        if source.startswith('"""', index):
            end = source.find('"""', index + 3)
            end = length if end == -1 else end + 3
            segment = source[index:end]
            emit_ignored(segment)
            index = end
            continue

        if source[index] == '"':
            end = index + 1
            escaped = False
            while end < length:
                char = source[end]
                if escaped:
                    escaped = False
                elif char == "\\":
                    escaped = True
                elif char == '"':
                    end += 1
                    break
                end += 1
            segment = source[index:end]
            emit_ignored(segment)
            index = end
            continue

        emit_code(source[index])
        index += 1

    return "".join(code), "".join(comments)


def iter_swift_files(root: pathlib.Path):
    app_root = root / "apps/macos/DockBridge"
    for path in sorted(app_root.rglob("*.swift")):
        relative = path.relative_to(app_root).as_posix()
        if relative.startswith("Generated/"):
            continue
        yield path, relative


def check(root: pathlib.Path, rules: tuple[Rule, ...] = RULES) -> list[str]:
    violations = []
    for path, relative in iter_swift_files(root):
        source = path.read_text()
        code, comments = masked_swift_sources(source)
        for rule in rules:
            if rule.scope_prefixes and not relative.startswith(rule.scope_prefixes):
                continue
            if relative in rule.allowed_files:
                continue
            target = comments if rule.target == "comments" else code
            matches = rule.pattern.finditer(target) if rule.multiline else None
            if matches is None:
                for number, line in enumerate(target.splitlines(), start=1):
                    if rule.pattern.search(line):
                        violations.append(
                            f"{path}:{number}: error: {rule.message} [{rule.rule_id}]"
                        )
            else:
                for match in matches:
                    violations.append(
                        f"{path}:{line_number(target, match.start())}: error: {rule.message} [{rule.rule_id}]"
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
