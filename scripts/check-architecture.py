#!/usr/bin/env python3
"""Enforce architecture boundaries with an explicit shrinking baseline."""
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
SFTP_DEPENDS_ON_TRANSFER = re.compile(r"\b(?:use\s+)?crate::transfer::")

# Existing violations are pinned by file and exact stripped line. Removing or
# reformatting one makes this check fail until the baseline is reduced, so the
# baseline can only shrink and cannot hide additional uses of the same line.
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

RUST_DEPENDENCY_BASELINE = {
    ("sftp/client.rs", "use crate::transfer::TransferOverwritePolicy;"): 1,
}


def strip_swift_line_comment(line):
    return line.split("//", 1)[0]


def scan_swift_singletons(swift_root=SWIFT_ROOT):
    counts = Counter()
    violations = []
    for path in sorted(swift_root.rglob("*.swift")):
        relative = path.relative_to(swift_root).as_posix()
        if relative.startswith("Generated/") or not relative.startswith(("Views/", "Models/")):
            continue
        for number, line in enumerate(path.read_text().splitlines(), start=1):
            code = strip_swift_line_comment(line).strip()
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
        if missing:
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
        for number, line in enumerate(path.read_text().splitlines(), start=1):
            code = line.split("//", 1)[0].strip()
            if not SFTP_DEPENDS_ON_TRANSFER.search(code):
                continue
            key = (relative, code)
            counts[key] += 1
            if counts[key] > RUST_DEPENDENCY_BASELINE.get(key, 0):
                violations.append(
                    f"{path}:{number}: error: the sftp layer must not depend on the transfer orchestration layer. "
                    "Move shared value types to a dependency-free module or pass narrow inputs across the boundary; "
                    "reduce the baseline only by removing the inversion. [rust_sftp_to_transfer]"
                )
    for (relative, line), expected in RUST_DEPENDENCY_BASELINE.items():
        missing = expected - counts[(relative, line)]
        if missing:
            violations.append(
                f"{rust_root / relative}:1: error: stale architecture baseline entry for `{line}`. "
                "Remove or reduce that baseline entry after refactoring the dependency; do not keep unused exceptions. "
                "[rust_dependency_baseline_drift]"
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
