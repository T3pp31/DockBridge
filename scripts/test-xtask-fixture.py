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
        build = subprocess.run(
            ["cargo", "build", "-q", "-p", "xtask", "-p", "dockbridge-fixture", "--locked"],
            cwd=ROOT,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=120,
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
            self.assertEqual(description["username"], "test")
            self.assertTrue(os.path.isabs(description["local_root"]))
            with socket.create_connection(
                (description["host"], description["port"]), timeout=2
            ):
                pass
        finally:
            try:
                os.killpg(process.pid, signal.SIGTERM)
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
