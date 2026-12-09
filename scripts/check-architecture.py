#!/usr/bin/env python3
"""Enforce architecture boundaries with explicit exceptions and a shrinking baseline."""
import argparse
from collections import Counter
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent

SERVICE_SINGLETON = re.compile(
    r"\b[A-Z][A-Za-z0-9_]*(?:Service|Manager)\s*\.\s*shared\b"
)
RUST_TRANSFER_DIRECT = re.compile(r"\bcrate\s*::\s*transfer\b")
RUST_GROUPED_USE_START = re.compile(r"\buse\s+crate\s*::\s*\{")
RUST_ROOT_TRANSFER_SEGMENT = re.compile(r"^\s*transfer\s*(?:::|$|as\b)")
RUST_CHAR = re.compile(
    r"(?:b)?'(?:\\(?:[nrt0\\'\"]|x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\})|[^\\'])'"
)
RUST_STRING_PREFIX = re.compile(r"(?:br|r|b)?(#*)\"")

# Existing Swift violations are pinned by file and normalized stripped line. Removing
# one makes this check fail until the baseline is reduced, so the baseline can only
# shrink and cannot hide additional uses of the same line.
SWIFT_SINGLETON_BASELINE = {
    ("Views/Connection/ConnectionFormView.swift", "try SecurityScopedBookmarkService.shared.createBookmark(for: $0, readOnly: $1)"): 1,
    ("Views/Main/MainView.swift", "_settingsConfig = State(initialValue: AppSettingsService.shared.loadConfig())"): 1,
    ("Views/Main/MainView.swift", "settingsConfig = AppSettingsService.shared.loadConfig()"): 1,
    ("Views/Main/MainView.swift", "config: AppSettingsService.shared.loadConfig()"): 1,
    ("Views/Main/MainView.swift", "AppSettingsService.shared.saveConfig(config)"): 1,
    ("Views/Main/FileDropModifiers.swift", "bookmarkService: some FileDropSecurityScopeService = SecurityScopedBookmarkService.shared"): 1,
    ("Views/Settings/SettingsView.swift", "config.defaultLocalBookmark = try SecurityScopedBookmarkService.shared.createBookmark(for: url)"): 1,
    ("Views/Settings/SettingsView.swift", "config.opensshKnownHostsBookmark = try SecurityScopedBookmarkService.shared.createBookmark(for: url)"): 1,
    ("Models/StoredConnectionProfile.swift", "try SecurityScopedBookmarkService.shared.createBookmark(for: $0, readOnly: $1)"): 1,
}

RUST_TRANSFER_BASELINE = {}


def normalized_signature(line: str) -> str:
    return " ".join(line.strip().split())


def blank_range(output: list[str], start: int, end: int) -> None:
    for index in range(start, min(end, len(output))):
        if output[index] != "\n":
            output[index] = " "


def skip_line_comment(source: str, start: int) -> int:
    end = source.find("\n", start)
    return len(source) if end == -1 else end


def skip_block_comment(source: str, start: int) -> int:
    depth = 1
    index = start + 2
    while index < len(source) and depth:
        if source.startswith("/*", index):
            depth += 1
            index += 2
        elif source.startswith("*/", index):
            depth -= 1
            index += 2
        else:
            index += 1
    return index


def swift_string_prefix(source: str, start: int):
    match = re.match(r"(#*)(\")", source[start:])
    if not match:
        return None
    hashes = match.group(1)
    quote_start = start + len(hashes)
    triple = source.startswith('"""', quote_start)
    return hashes, quote_start, triple


def find_swift_interpolation_end(source: str, start: int) -> int | None:
    depth = 1
    index = start
    while index < len(source):
        if source.startswith("//", index):
            index = skip_line_comment(source, index)
            continue
        if source.startswith("/*", index):
            index = skip_block_comment(source, index)
            continue
        if swift_string_prefix(source, index):
            end = scan_swift_string(source, index, None)
            index = len(source) if end is None else end
            continue
        if source[index] == "(":
            depth += 1
        elif source[index] == ")":
            depth -= 1
            if depth == 0:
                return index
        index += 1
    return None


def scan_swift_string(source: str, start: int, output: list[str] | None) -> int | None:
    prefix = swift_string_prefix(source, start)
    if prefix is None:
        return None
    hashes, quote_start, triple = prefix
    delimiter = '"""' if triple else '"'
    content_start = quote_start + len(delimiter)
    terminator = delimiter + hashes
    interpolation_prefix = "\\" + hashes + "("
    interpolations = []

    index = content_start
    end = len(source)
    while index < len(source):
        if source.startswith(terminator, index):
            end = index + len(terminator)
            break
        if source.startswith(interpolation_prefix, index):
            expression_start = index + len(interpolation_prefix)
            expression_end = find_swift_interpolation_end(source, expression_start)
            if expression_end is None:
                end = len(source)
                break
            interpolations.append((expression_start, expression_end))
            index = expression_end + 1
            continue
        if not triple and not hashes and source[index] == "\\":
            index += 2
            continue
        if not triple and not hashes and source[index] == "\n":
            end = index
            break
        index += 1

    if output is not None:
        blank_range(output, start, end)
        for expression_start, expression_end in interpolations:
            stripped = strip_swift_comments_and_strings(source[expression_start:expression_end])
            output[expression_start:expression_end] = stripped
    return end


def strip_swift_comments_and_strings(source: str) -> str:
    output = list(source)
    index = 0
    while index < len(source):
        if source.startswith("//", index):
            end = skip_line_comment(source, index)
            blank_range(output, index, end)
            index = end
            continue
        if source.startswith("/*", index):
            end = skip_block_comment(source, index)
            blank_range(output, index, end)
            index = end
            continue
        if source[index] in {'"', "#"} and swift_string_prefix(source, index):
            end = scan_swift_string(source, index, output)
            index = len(source) if end is None else end
            continue
        index += 1
    return "".join(output)


def rust_string_prefix(source: str, start: int):
    match = RUST_STRING_PREFIX.match(source, start)
    if not match:
        return None
    token = match.group(0)
    prefix = token[: len(token) - len(match.group(1)) - 1]
    hashes = match.group(1)
    if hashes and "r" not in prefix:
        return None
    return prefix, hashes, len(token)


def scan_rust_string(source: str, start: int) -> int | None:
    prefix = rust_string_prefix(source, start)
    if prefix is None:
        return None
    prefix_text, hashes, token_length = prefix
    raw = "r" in prefix_text
    index = start + token_length
    if raw:
        terminator = '"' + hashes
        end = source.find(terminator, index)
        return len(source) if end == -1 else end + len(terminator)
    escaped = False
    while index < len(source):
        char = source[index]
        if escaped:
            escaped = False
        elif char == "\\":
            escaped = True
        elif char == '"':
            return index + 1
        index += 1
    return len(source)


def strip_rust_comments_and_strings(source: str) -> str:
    output = list(source)
    index = 0
    while index < len(source):
        if source.startswith("//", index):
            end = skip_line_comment(source, index)
            blank_range(output, index, end)
            index = end
            continue
        if source.startswith("/*", index):
            end = skip_block_comment(source, index)
            blank_range(output, index, end)
            index = end
            continue
        string_end = scan_rust_string(source, index) if source[index] in {'"', "b", "r"} else None
        if string_end is not None:
            blank_range(output, index, string_end)
            index = string_end
            continue
        char_match = RUST_CHAR.match(source, index)
        if char_match:
            blank_range(output, index, char_match.end())
            index = char_match.end()
            continue
        index += 1
    return "".join(output)


def line_number_at(source: str, offset: int) -> int:
    return source.count("\n", 0, offset) + 1


def line_signature(source: str, line_number: int) -> str:
    lines = source.splitlines()
    if line_number > len(lines):
        return ""
    return normalized_signature(lines[line_number - 1])


def append_stale_baseline_violations(violations, baseline, counts, root, rule_id: str, guidance: str):
    for (relative, line), expected in baseline.items():
        missing = expected - counts[(relative, line)]
        if missing > 0:
            violations.append(
                f"{root / relative}:1: error: stale architecture baseline entry for `{line}`. "
                f"{guidance} [{rule_id}]"
            )


def scan_matches(files, strip_source, find_matches, baseline, error_message: str):
    counts = Counter()
    violations = []
    for path, relative in files:
        stripped = strip_source(path.read_text())
        for match in find_matches(stripped):
            number = line_number_at(stripped, match.start())
            key = (relative, line_signature(stripped, number))
            counts[key] += 1
            if counts[key] > baseline.get(key, 0):
                violations.append(f"{path}:{number}: error: {error_message}")
    return violations, counts


def scan_swift_singletons(swift_root):
    files = []
    for path in sorted(swift_root.rglob("*.swift")):
        relative = path.relative_to(swift_root).as_posix()
        if relative.startswith("Generated/") or not relative.startswith(("Views/", "Models/")):
            continue
        files.append((path, relative))
    violations, counts = scan_matches(
        files,
        strip_swift_comments_and_strings,
        SERVICE_SINGLETON.finditer,
        SWIFT_SINGLETON_BASELINE,
        "Views/Models must not access service singletons directly. "
        "Inject a protocol-typed dependency from the composition root or move the operation "
        "behind a ViewModel/service boundary; reduce the baseline only by removing existing uses. "
        "[swift_service_singleton]",
    )
    append_stale_baseline_violations(
        violations,
        SWIFT_SINGLETON_BASELINE,
        counts,
        swift_root,
        "swift_singleton_baseline_drift",
        "Remove or reduce that baseline entry after refactoring the dependency. If the line was only "
        "reformatted or renamed while the violation remains, replace the old key with the new normalized line; "
        "do not keep unused exceptions.",
    )
    return violations


def matching_brace_end(source: str, open_index: int) -> int | None:
    depth = 1
    index = open_index + 1
    while index < len(source):
        if source[index] == "{":
            depth += 1
        elif source[index] == "}":
            depth -= 1
            if depth == 0:
                return index
        index += 1
    return None


def top_level_use_segments(body: str):
    depth = 0
    start = 0
    for index, char in enumerate(body):
        if char == "{":
            depth += 1
        elif char == "}":
            depth -= 1
        elif char == "," and depth == 0:
            yield body[start:index]
            start = index + 1
    yield body[start:]


def grouped_uses_root_transfer(source: str, match) -> bool:
    open_index = match.end() - 1
    close_index = matching_brace_end(source, open_index)
    if close_index is None:
        close_index = len(source)
    body = source[open_index + 1 : close_index]
    return any(
        RUST_ROOT_TRANSFER_SEGMENT.match(segment)
        for segment in top_level_use_segments(body)
    )


def rust_transfer_matches(source: str):
    seen = set()
    matches = list(RUST_TRANSFER_DIRECT.finditer(source))
    matches.extend(
        match
        for match in RUST_GROUPED_USE_START.finditer(source)
        if grouped_uses_root_transfer(source, match)
    )
    for match in sorted(matches, key=lambda item: item.start()):
        if match.start() not in seen:
            seen.add(match.start())
            yield match


def scan_rust_dependencies(rust_root):
    files = []
    for path in sorted((rust_root / "sftp").rglob("*.rs")):
        relative = path.relative_to(rust_root).as_posix()
        if relative.endswith("/tests.rs") or relative == "sftp/tests.rs":
            continue
        files.append((path, relative))
    violations, counts = scan_matches(
        files,
        strip_rust_comments_and_strings,
        rust_transfer_matches,
        RUST_TRANSFER_BASELINE,
        "the sftp layer must not depend on the transfer orchestration layer. "
        "Move shared value types to a dependency-free module or pass narrow inputs across the boundary. "
        "[rust_sftp_to_transfer]",
    )
    append_stale_baseline_violations(
        violations,
        RUST_TRANSFER_BASELINE,
        counts,
        rust_root,
        "rust_transfer_baseline_drift",
        "Remove the Rust exception when removing the legacy import. If the line was only reformatted while "
        "the violation remains, replace the old key with the new normalized line; do not keep unused exceptions.",
    )
    return violations


def scan(root=ROOT):
    swift_root = root / "apps/macos/DockBridge"
    rust_root = root / "crates/core/src"
    return scan_swift_singletons(swift_root) + scan_rust_dependencies(rust_root)


def main(argv=None):
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", type=pathlib.Path, default=ROOT)
    args = parser.parse_args(argv)
    violations = scan(args.root.resolve())
    if violations:
        print("\n".join(violations))
        return 1
    print("architecture boundaries valid")
    return 0


if __name__ == "__main__":
    sys.exit(main())
