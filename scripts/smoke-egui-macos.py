#!/usr/bin/env python3
"""Observe the extracted egui app on a disposable macOS desktop runner."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def main(bundle: Path) -> None:
    executable = bundle.resolve() / "Contents/MacOS/dockbridge-gui"
    probe_source = Path(__file__).with_name("smoke-egui-macos-window.swift")
    with tempfile.TemporaryDirectory(prefix="dockbridge-smoke-") as scratch:
        home = Path(scratch) / "home"
        home.mkdir()
        probe = Path(scratch) / "window-probe"
        subprocess.run(["swiftc", str(probe_source), "-o", str(probe)], check=True, timeout=90)
        # Do not open the bundle through LaunchServices or register it as a URL handler.
        with subprocess.Popen([str(executable)], env={**os.environ, "HOME": str(home)}) as app:
            try:
                deadline = time.monotonic() + 30
                while time.monotonic() < deadline:
                    if app.poll() is not None:
                        sys.exit(f"GUI exited early: {app.returncode}")
                    result = subprocess.run([str(probe), str(app.pid)], timeout=3)
                    if result.returncode == 0:
                        print("WindowServer reported an on-screen DockBridge window.")
                        return
                    if result.returncode != 1:
                        sys.exit(f"WindowServer probe could not inspect the desktop: {result.returncode}")
                    time.sleep(0.25)
                sys.exit("No on-screen DockBridge window observed within 30 seconds")
            finally:
                if app.poll() is None:
                    app.terminate()
                    try:
                        app.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        app.kill()
                        app.wait()


if __name__ == "__main__":
    if sys.platform != "darwin" or len(sys.argv) != 2:
        sys.exit(f"Usage on a disposable macOS desktop: {sys.argv[0]} /path/to/DockBridge-egui.app")
    main(Path(sys.argv[1]))
