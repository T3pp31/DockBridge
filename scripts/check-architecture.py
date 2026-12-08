#!/usr/bin/env python3
"""Enforce architecture boundaries with explicit exceptions and a shrinking baseline."""
from collections import Counter
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
SWIFT_ROOT = ROOT / "apps/macos/DockBridge"
RUST_ROOT = ROOT / "crates/core/src"

SERVICE_SINGLETON = re.compile(
    r"\b(?:AppSettingsService|SecurityScopedBookmarkService|KeychainService)\.shared\b"
)
SFTP_DEPENDS_ON_TRANSFER = re.compile(r"\bcrate::transfer\b")
RAW_STRING_PREFIX = re.compile(r"(?:br|r)?(#+)?\"")

# Existing Swift violations are pinned by file and exact stripped line. Removing
# or reformatting one makes this check fail until the baseline is reduced, so
# the baseline can only shrink and cannot hide additional uses of the same line.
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

LEGACY_TRANSFER_OVERWRITE_IMPORT = "use crate::transfer::TransferOverwritePolicy;"
RUST_TRANSFER_BASELINE = {
    ("sftp/client.rs", LEGACY_TRANSFER_OVERWRITE_IMPORT): 1,
}


def blank_segment(segment: str) -> str:
    return "".join("\n" if char == "\n" else " " for char in segment)


def strip_string_literal(source: str, start: int) -> int:
    if source.startswith('"""', start):
        end = source.find('"""', start + 3)
        return len(source) if end == -1 else end + 3
    end = start + 1
    escaped = False
    while end < len(source):
        char = source[end]
        if escaped:
            escaped = False
        elif char == "\\":
            escaped = True
        elif char == '"':
            return end + 1
        end += 1
    return len(source)


def strip_raw_string(source: str, start: int) -> int | None:
    match = RAW_STRING_PREFIX.match(source, start)
    if not match or (not match.group(1) and not source.startswith(('r"', 'br"'), start)):
        return None
    hashes = match.group(1) or ""
    terminator = '"' + hashes
    end = source.find(terminator, start + len(match.group(0)))
    return len(source) if end == -1 else end + len(terminator)


def code_without_comments_and_strings(source: str) -> str:
    output = []
    index = 0
    length = len(source)
    block_depth = 0
    while index < length:
        if block_depth:
            if source.startswith("/*", index):
                block_depth += 1
                output.append("  ")
                index += 2
                continue
            if source.startswith("*/", index):
                block_depth -= 1
                output.append("  ")
                index += 2
                continue
            output.append("\n" if source[index] == "\n" else " ")
            index += 1
            continue

        if source.startswith("//", index):
            end = source.find("\n", index)
            if end == -1:
                end = length
            output.append(blank_segment(source[index:end]))
            index = end
            continue

        if source.startswith("/*", index):
            block_depth = 1
            output.append("  ")
            index += 2
            continue

        raw_end = None
        if source[index] in "rb#":
            raw_end = strip_raw_string(source, index)
        if raw_end is not None:
            output.append(blank_segment(source[index:raw_end]))
            index = raw_end
            continue

        if source[index] == '"':
            end = strip_string_literal(source, index)
            output.append(blank_segment(source[index:end]))
            index = end
            continue

        output.append(source[index])
        index += 1
    return "".join(output)


def scan_swift_singletons(swift_root=SWIFT_ROOT):
    counts = Counter()
    violations = []
    for path in sorted(swift_root.rglob("*.swift")):
        relative = path.relative_to(swift_root).as_posix()
        if relative.startswith("Generated/") or not relative.startswith(("Views/", "Models/")):
            continue
        source = path.read_text()
        for number, line in enumerate(code_without_comments_and_strings(source).splitlines(), start=1):
            code = line.strip()
            if not SERVICE_SINGLETON.search(code):
                continue
            key = (relative, code)
            counts[key] += 1
            if counts[key] > SWIFT_SINGLETON_BASELINE.get(key, 0):
                violations.append(
                    f"{path}:{number}: error: Views/Models must not access service singletons directly. "
                    "Inject a protocol-typed dependency from the composition root or move the operation "
                    "behind a ViewModel/service boundary; reduce the baseline only by removing existing uses. "
                    "[swift_service_singleton]"
                )
    for (relative, line), expected in SWIFT_SINGLETON_BASELINE.items():
        missing = expected - counts[(relative, line)]
        if missing > 0:
            violations.append(
                f"{swift_root / relative}:1: error: stale architecture baseline entry for `{line}`. "
                "Remove or reduce that baseline entry after refactoring the dependency; do not keep unused exceptions. "
                "[swift_singleton_baseline_drift]"
            )
    return violations


def scan_rust_dependencies(rust_root=RUST_ROOT):
    counts = Counter()
    violations = []
    for path in sorted((rust_root / "sftp").rglob("*.rs")):
        relative = path.relative_to(rust_root).as_posix()
        if relative.endswith("/tests.rs") or relative == "sftp/tests.rs":
            continue
        source = path.read_text()
        for number, line in enumerate(code_without_comments_and_strings(source).splitlines(), start=1):
            code = line.strip()
            if not SFTP_DEPENDS_ON_TRANSFER.search(code):
                continue
            key = (relative, code)
            counts[key] += 1
            if counts[key] <= RUST_TRANSFER_BASELINE.get(key, 0):
                continue
            violations.append(
                f"{path}:{number}: error: the sftp layer must not depend on the transfer orchestration layer. "
                "Move shared value types to a dependency-free module or pass narrow inputs across the boundary. "
                "The pinned legacy TransferOverwritePolicy import is the only temporary exception and is deprecated "
                "after the type moves to transfer_overwrite. [rust_sftp_to_transfer]"
            )
    for (relative, line), expected in RUST_TRANSFER_BASELINE.items():
        missing = expected - counts[(relative, line)]
        if missing > 0:
            violations.append(
                f"{rust_root / relative}:1: error: stale architecture baseline entry for `{line}`. "
                "Remove the Rust exception when removing the legacy import; do not keep unused exceptions. "
                "[rust_transfer_baseline_drift]"
            )
    return violations


def scan(root=ROOT):
    swift_root = root / "apps/macos/DockBridge"
    rust_root = root / "crates/core/src"
    return scan_swift_singletons(swift_root) + scan_rust_dependencies(rust_root)


def main():
    violations = scan()
    if violations:
        print("\n".join(violations))
        return 1
    print("architecture boundaries valid")
    return 0


if __name__ == "__main__":
    sys.exit(main())
