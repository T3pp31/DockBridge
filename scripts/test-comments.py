#!/usr/bin/env python3
"""Tests for the non-doc comment ratchet."""
import importlib.util
import json
import pathlib
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "scripts/check-comments.py"
SPEC = importlib.util.spec_from_file_location("check_comments", SCRIPT)
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


def write_source(root: pathlib.Path, relative: str, source: str) -> None:
    path = root / relative
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(source)


def write_baseline(root: pathlib.Path, comments: list[str]) -> None:
    path = root / "config/comment-baseline.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps({"version": 1, "comments": comments}, indent=2) + "\n")


class CommentRatchetTests(unittest.TestCase):
    def run_check(self, root: pathlib.Path):
        return subprocess.run(
            ["python3", str(SCRIPT), str(root)],
            capture_output=True,
            text=True,
            timeout=5,
        )

    def test_repository_sources_match_baseline(self):
        result = self.run_check(ROOT)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("comment ratchet passed", result.stdout)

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

    def test_generated_swift_is_excluded(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            write_source(root, "apps/macos/DockBridge/Generated/Generated.swift", "// generated implementation note\n")
            write_baseline(root, [])
            result = self.run_check(root)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_ci_runs_checker_and_its_tests(self):
        workflow = (ROOT / ".github/workflows/ci.yml").read_text()
        self.assertIn("run: python3 scripts/check-comments.py", workflow)
        self.assertIn("run: python3 scripts/test-comments.py", workflow)
        self.assertLess(
            workflow.index("run: python3 scripts/test-comments.py"),
            workflow.index("run: python3 scripts/check-comments.py"),
        )


if __name__ == "__main__":
    unittest.main()
