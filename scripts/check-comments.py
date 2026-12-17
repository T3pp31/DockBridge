#!/usr/bin/env python3
"""Ratchet non-doc comments in production Rust and Swift sources."""
from __future__ import annotations

import argparse
import bisect
import json
import pathlib
import re
import sys
from collections import Counter
from dataclasses import dataclass

BASELINE = pathlib.Path("config/comment-baseline.json")
APPROVED_PREFIX = re.compile(r"^(?:INVARIANT|SECURITY|SAFETY):")
APPROVED_REFERENCE = re.compile(
    r"(?:\bissue\s+#\d+\b|\b#\d+\b|https://github\.com/[^\s)]+/(?:issues|pull)/\d+\b|docs/[A-Za-z0-9_./-]+)",
    re.IGNORECASE,
)
FORBIDDEN_DEFERRAL = re.compile(r"\b(?:TODO|FIXME|HACK)\b", re.IGNORECASE)
RAW_STRING_PREFIX = re.compile(r"(?:br|r)?(#+)?\"")


@dataclass(frozen=True)
class Comment:
    path: str
    line: int
    text: str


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


def strip_char_literal(source: str, start: int) -> int | None:
    if start + 1 >= len(source):
        return None
    if source[start + 1] == "\\":
        escape_start = start + 2
        if escape_start >= len(source):
            return None
        escape = source[escape_start]
        simple_escapes = "\"'nrt0"
        if escape in simple_escapes:
            end = escape_start + 1
        elif escape == "x":
            end = escape_start + 3
            if end > len(source) or not source[escape_start + 1 : end].isascii():
                return None
            if not all(char in "0123456789abcdefABCDEF" for char in source[escape_start + 1 : end]):
                return None
        elif escape == "u" and escape_start + 1 < len(source) and source[escape_start + 1] == "{":
            close = source.find("}", escape_start + 2, escape_start + 10)
            if close == -1:
                return None
            digits = source[escape_start + 2 : close]
            if not digits or len(digits) > 6 or not all(
                char in "0123456789abcdefABCDEF" for char in digits
            ):
                return None
            end = close + 1
        else:
            return None
        if end < len(source) and source[end] == "'":
            return end + 1
        return None

    first_char = source[start + 1]
    if first_char in "\n\r\t":
        return None
    end = start + 1 + len(first_char.encode("utf-8"))
    if end < len(source) and source[end] == "'":
        return end + 1
    return None


def normalize_block(segment: str) -> str:
    body = segment[2:-2] if segment.endswith("*/") else segment[2:]
    lines = []
    for line in body.splitlines():
        stripped = line.strip()
        if stripped.startswith("*"):
            stripped = stripped[1:].lstrip()
        lines.append(stripped)
    return "\n".join(lines).strip()


def extract_comments(source: str, path: str) -> list[Comment]:
    comments = []
    newline_positions = [index for index, char in enumerate(source) if char == "\n"]

    def line_for(position: int) -> int:
        return bisect.bisect_right(newline_positions, position) + 1

    index = 0
    length = len(source)
    while index < length:
        raw_end = None
        if source[index] in "rb#":
            raw_end = strip_raw_string(source, index)
        if raw_end is not None:
            index = raw_end
            continue

        if source.startswith("//", index):
            end = source.find("\n", index)
            if end == -1:
                end = length
            segment = source[index:end]
            line = line_for(index)
            index = end
            if segment.startswith(("///", "//!")):
                continue
            text = segment[2:].strip()
            if text:
                comments.append(Comment(path, line, text))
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
            line = line_for(index)
            index = end
            if segment.startswith(("/**", "/*!")):
                continue
            text = normalize_block(segment)
            if text:
                comments.append(Comment(path, line, text))
            continue

        if source[index] == '"':
            index = strip_string_literal(source, index)
            continue

        if source[index] == "'":
            char_end = strip_char_literal(source, index)
            if char_end is not None:
                index = char_end
                continue

        index += 1
    return comments


RUST_TEST_MODULE_MARKER = re.compile(r"(?m)^#\[cfg\(test\)\]")


def strip_rust_test_module(source: str) -> str:
    match = RUST_TEST_MODULE_MARKER.search(source)
    return source[: match.start()] if match else source


def production_sources(root: pathlib.Path):
    for crate in sorted((root / "crates").glob("*")):
        source_root = crate / "src"
        if source_root.is_dir():
            for path in sorted(source_root.rglob("*.rs")):
                if path.name in ("tests.rs", "test_server.rs"):
                    continue
                yield path
    app_root = root / "apps/macos/DockBridge"
    for path in sorted(app_root.rglob("*.swift")):
        relative = path.relative_to(app_root).as_posix()
        if relative.startswith("Generated/"):
            continue
        yield path


def collect_comments(root: pathlib.Path) -> list[Comment]:
    comments = []
    for path in production_sources(root):
        relative = path.relative_to(root).as_posix()
        source = path.read_text(encoding="utf-8")
        if path.suffix == ".rs":
            source = strip_rust_test_module(source)
        comments.extend(extract_comments(source, relative))
    return comments


def baseline_document(comment_texts: list[str]) -> dict:
    return {
        "version": 1,
        "comments": sorted(comment_texts),
    }


def baseline_shape(comments: list[Comment]) -> dict:
    return baseline_document([comment.text for comment in comments if not approved(comment)])


def load_baseline(root: pathlib.Path) -> Counter:
    path = root / BASELINE
    data = json.loads(path.read_text(encoding="utf-8"))
    if (
        data.get("version") != 1
        or not isinstance(data.get("comments"), list)
        or not all(isinstance(comment, str) for comment in data["comments"])
    ):
        raise ValueError(f"unsupported comment baseline format in {path}")
    return Counter(data["comments"])


def approved(comment: Comment) -> bool:
    if FORBIDDEN_DEFERRAL.search(comment.text):
        return False
    return bool(
        APPROVED_PREFIX.search(comment.text)
        or APPROVED_REFERENCE.search(comment.text)
    )


def compact_comment(text: str, limit: int = 100) -> str:
    compacted = " ".join(text.split())
    if len(compacted) <= limit:
        return compacted
    return compacted[: limit - 1] + "…"


def check(root: pathlib.Path) -> list[str]:
    remaining = load_baseline(root)
    violations = []
    for comment in collect_comments(root):
        if approved(comment):
            continue
        if remaining[comment.text] > 0:
            remaining[comment.text] -= 1
            continue
        violations.append(
            f"{comment.path}:{comment.line}: error: Non-doc comment is not in the ratchet baseline. "
            "Remove it; express the reason in naming, types, or tests. If it is truly non-obvious, "
            "use INVARIANT:, SECURITY:, SAFETY:, or a concrete issue/docs reference. "
            "TODO/FIXME/HACK comments are never approved; implement the fix or file a concrete issue. "
            "[comment-ratchet]"
        )
    for text, count in sorted(remaining.items()):
        if count > 0:
            violations.append(
                f"{BASELINE}: error: stale ratchet baseline entry ({count} occurrence(s)) "
                f"no longer appears as an unapproved source comment: {compact_comment(text)}. "
                "Regenerate the baseline only after removing or intentionally approving the source comment. "
                "[comment-ratchet]"
            )
    return violations


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", nargs="?", type=pathlib.Path,
                        default=pathlib.Path(__file__).resolve().parents[1])
    parser.add_argument("--write-baseline", action="store_true",
                        help="rewrite the ratchet baseline from current sources")
    args = parser.parse_args()
    root = args.root.resolve()
    if args.write_baseline:
        output = root / BASELINE
        output.parent.mkdir(parents=True, exist_ok=True)
        try:
            previous = load_baseline(root)
        except (OSError, ValueError, json.JSONDecodeError):
            previous = Counter()
        document = baseline_shape(collect_comments(root))
        updated = Counter(document["comments"])
        added = updated - previous
        removed = previous - updated
        output.write_text(
            json.dumps(document, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )
        print(f"wrote {output}")
        print(f"baseline delta: {sum(added.values())} added, {sum(removed.values())} removed")
        for label, entries in (("added", added), ("removed", removed)):
            for text, count in sorted(entries.items())[:10]:
                print(f"{label} x{count}: {compact_comment(text)}")
        return 0

    try:
        violations = check(root)
    except (OSError, ValueError, json.JSONDecodeError) as error:
        print(f"comment ratchet failed: {error}", file=sys.stderr)
        return 2
    for violation in violations:
        print(violation)
    if violations:
        print(f"comment ratchet failed: {len(violations)} violation(s)", file=sys.stderr)
        return 1
    print("comment ratchet passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
