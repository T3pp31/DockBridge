#!/usr/bin/env python3
"""Smoke-test the machine-readable disposable SFTP fixture output."""
import json
import os
import select
import signal
import socket
import subprocess
import sys
import unittest

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
XTASK = os.path.join(ROOT, "target", "debug", "xtask")


class XtaskFixtureTests(unittest.TestCase):
    def test_sftp_fixture_outputs_json_and_accepts_loopback_tcp(self):
        for command in (
            ["cargo", "build", "-q", "--locked", "-p", "xtask"],
            [
                "cargo",
                "build",
                "-q",
                "--locked",
                "-p",
                "dockbridge-core",
                "--features",
                "test-support",
                "--bin",
                "dockbridge-fixture",
            ],
        ):
            build = subprocess.run(
                command,
                cwd=ROOT,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=600,
            )
            self.assertEqual(build.returncode, 0, build.stderr)

        process = subprocess.Popen(
            [XTASK, "fixture", "sftp"],
            cwd=ROOT,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            start_new_session=True,
        )
        try:
            ready, _, _ = select.select([process.stdout], [], [], 10)
            self.assertTrue(ready, "fixture did not produce a JSON line")
            line = process.stdout.readline().strip()
            description = json.loads(line)
            self.assertEqual(description["host"], "127.0.0.1")
            self.assertGreater(description["port"], 0)
            self.assertIsInstance(description["username"], str)
            self.assertTrue(description["username"])
            self.assertIsInstance(description["password"], str)
            self.assertTrue(description["password"])
            self.assertTrue(os.path.isabs(description["local_root"]))
            self.assertTrue(
                os.path.isdir(
                    os.path.join(
                        description["local_root"],
                        description["upload_remote_path"].lstrip("/"),
                    )
                )
            )
            self.assertTrue(
                os.path.isdir(
                    os.path.join(
                        description["local_root"],
                        description["download_remote_path"].lstrip("/"),
                    )
                )
            )
            with socket.create_connection(
                (description["host"], description["port"]), timeout=2
            ):
                pass
        finally:
            try:
                os.killpg(process.pid, signal.SIGINT)
            except ProcessLookupError:
                pass
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait(timeout=5)
            if process.stdout is not None:
                process.stdout.close()
            if process.stderr is not None:
                process.stderr.close()


if __name__ == "__main__":
    unittest.main()
