#!/usr/bin/env python3
"""Tests for the non-doc comment ratchet."""
import importlib.util
import json
import pathlib
import subprocess
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "scripts/check-comments.py"
SPEC = importlib.util.spec_from_file_location("check_comments", SCRIPT)
MODULE = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = MODULE
SPEC.loader.exec_module(MODULE)


def write_source(root: pathlib.Path, relative: str, source: str) -> None:
    path = root / relative
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(source)


def write_baseline(root: pathlib.Path, comments: list[str]) -> None:
    path = root / "config/comment-baseline.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(MODULE.baseline_document(comments), indent=2) + "\n")


class CommentRatchetTests(unittest.TestCase):
    def run_check(self, root: pathlib.Path):
        return subprocess.run(
            [sys.executable, str(SCRIPT), str(root)],
            capture_output=True,
            text=True,
            timeout=5,
        )

    def test_unapproved_new_comment_fails_with_agent_guidance(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_source(root, "crates/core/src/lib.rs", "// this is a workaround\nfn f() {}\n")
            write_baseline(root, [])
            result = self.run_check(root)
            self.assertEqual(result.returncode, 1)
            self.assertIn("not in the ratchet baseline", result.stdout)
            self.assertIn("INVARIANT:", result.stdout)
            self.assertIn("naming, types, or tests", result.stdout)

    def test_approved_comment_categories_pass_without_baseline(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_source(
                root,
                "crates/core/src/lib.rs",
                "// INVARIANT: ordering is part of the wire format\n"
                "// SECURITY: never log the passphrase\n"
                "// SAFETY: the pointer is valid for the lifetime of the guard\n"
                "// See issue #1234 for the compatibility constraint\n"
                "fn f() {}\n",
            )
            write_baseline(root, [])
            result = self.run_check(root)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_deferral_comment_fails(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_source(root, "apps/macos/DockBridge/Models/Example.swift", "// TODO: fix later\n")
            write_baseline(root, [])
            result = self.run_check(root)
            self.assertEqual(result.returncode, 1)
            self.assertIn("comment-ratchet", result.stdout)

    def test_doc_comments_and_strings_are_not_ratcheted(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_source(
                root,
                "crates/core/src/lib.rs",
                "/// documentation comment\n"
                "//! module documentation\n"
                "fn f() { let s = \"// not a comment\"; }\n"
                "fn g() { let s = \"/* also not a comment */\"; }\n",
            )
            write_baseline(root, [])
            result = self.run_check(root)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_rust_char_literals_and_lifetimes_do_not_hide_comments(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_source(
                root,
                "crates/core/src/lib.rs",
                "fn f<'a>(value: &'a str) -> char {\n"
                '    let quote = \'"\';\n'
                "    let s = \"sftp:// still a string\";\n"
                "    quote\n"
                "}\n",
            )
            write_baseline(root, [])
            result = self.run_check(root)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_lifetime_then_apostrophe_string_does_not_hide_comment(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_source(
                root,
                "crates/core/src/lib.rs",
                "fn f(value: &'static str) {\n"
                "    let text = \"don't\";\n"
                "}\n"
                "// unapproved explanation\n",
            )
            write_baseline(root, [])
            result = self.run_check(root)
            self.assertEqual(result.returncode, 1)
            self.assertIn("lib.rs:4", result.stdout)

    def test_raw_strings_are_not_scanned_as_comments(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_source(
                root,
                "crates/core/src/lib.rs",
                'fn f() {\n    let a = r#"// not a comment"#;\n    let b = br##"// also not a comment"##;\n}\n',
            )
            write_baseline(root, [])
            result = self.run_check(root)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_block_comments_are_scanned(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_source(root, "crates/core/src/lib.rs", "/* explain why this exists */\nfn f() {}\n")
            write_baseline(root, [])
            result = self.run_check(root)
            self.assertEqual(result.returncode, 1)
            self.assertIn("lib.rs:1", result.stdout)

    def test_exact_baselined_comment_passes_but_reworded_comment_fails(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_source(root, "crates/core/src/lib.rs", "// legacy explanation\n")
            write_baseline(root, ["legacy explanation"])
            result = self.run_check(root)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_source(root, "crates/core/src/lib.rs", "// reworded legacy explanation\n")
            write_baseline(root, ["legacy explanation"])
            result = self.run_check(root)
            self.assertEqual(result.returncode, 1)

    def test_baseline_multiset_is_consumed_by_occurrence(self):
        source = "// legacy explanation\nfn f() {}\n// legacy explanation\n"
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_source(root, "crates/core/src/lib.rs", source)
            write_baseline(root, ["legacy explanation"])
            result = self.run_check(root)
            self.assertEqual(result.returncode, 1)
            self.assertIn("not in the ratchet baseline", result.stdout)

        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_source(root, "crates/core/src/lib.rs", source)
            write_baseline(root, ["legacy explanation", "legacy explanation"])
            result = self.run_check(root)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_stale_baseline_entry_fails(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_baseline(root, ["removed legacy explanation"])
            result = self.run_check(root)
            self.assertEqual(result.returncode, 1)
            self.assertIn("stale ratchet baseline entry", result.stdout)

    def test_write_baseline_excludes_approved_comments_and_then_passes(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_source(
                root,
                "crates/core/src/lib.rs",
                "// legacy explanation\n// INVARIANT: approved ordering constraint\n",
            )
            result = subprocess.run(
                [sys.executable, str(SCRIPT), str(root), "--write-baseline"],
                capture_output=True,
                text=True,
                timeout=5,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn("baseline delta: 1 added, 0 removed", result.stdout)
            baseline = json.loads((root / "config/comment-baseline.json").read_text())
            self.assertEqual(baseline, {"version": 1, "comments": ["legacy explanation"]})
            check = self.run_check(root)
            self.assertEqual(check.returncode, 0, check.stdout + check.stderr)

    def test_missing_or_malformed_baseline_exits_two(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            result = self.run_check(root)
            self.assertEqual(result.returncode, 2)
            self.assertIn("comment ratchet failed", result.stderr)

        for payload in ('{"version": 2, "comments": []}', '{"version": 1, "comments": {}}'):
            with tempfile.TemporaryDirectory() as directory:
                root = pathlib.Path(directory)
                path = root / "config/comment-baseline.json"
                path.parent.mkdir(parents=True)
                path.write_text(payload)
                result = self.run_check(root)
                self.assertEqual(result.returncode, 2)
                self.assertIn("comment ratchet failed", result.stderr)

    def test_approved_category_does_not_permit_deferral(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_source(
                root,
                "crates/core/src/lib.rs",
                "// SAFETY: TODO revisit the lifetime proof\n"
                "// INVARIANT: FIXME preserve ordering\n"
                "// See issue #1234. TODO remove compatibility path\n",
            )
            write_baseline(root, [])
            result = self.run_check(root)
            self.assertEqual(result.returncode, 1)
            self.assertEqual(result.stdout.count("not in the ratchet baseline"), 3)
            self.assertIn("TODO/FIXME/HACK comments are never approved", result.stdout)

    def test_escaped_multiline_and_swift_raw_strings_are_not_ratcheted(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_source(
                root,
                "crates/core/src/lib.rs",
                'fn f() { let s = "say \\"//\\" here"; }\n',
            )
            write_source(
                root,
                "apps/macos/DockBridge/Models/Example.swift",
                'let multiline = """\n// not a comment\n"""\nlet raw = #"// also not a comment"#\n',
            )
            write_baseline(root, [])
            result = self.run_check(root)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_generated_swift_is_excluded(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_source(root, "apps/macos/DockBridge/Generated/Generated.swift", "// generated implementation note\n")
            write_baseline(root, [])
            result = self.run_check(root)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_rust_inline_test_modules_and_test_files_are_excluded(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_source(
                root,
                "crates/core/src/lib.rs",
                "fn prod() {}\n#[cfg(test)]\nmod tests {\n    // Given: a test fixture\n}\n",
            )
            write_source(root, "crates/core/src/tests.rs", "// Given: external test module\n")
            write_baseline(root, [])
            result = self.run_check(root)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_ci_runs_checker_and_its_tests_through_fast_verification(self):
        workflow = (ROOT / ".github/workflows/ci.yml").read_text()
        self.assertIn("run: python3 -B scripts/verify.py --fast", workflow)


if __name__ == "__main__":
    unittest.main()
