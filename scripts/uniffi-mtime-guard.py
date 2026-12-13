#!/usr/bin/env python3
"""Snapshot and restore mtimes for byte-identical generated artifacts."""
import hashlib
import json
import os
import sys


def sha256(path):
    with open(path, "rb") as artifact:
        return hashlib.sha256(artifact.read()).hexdigest()


def snapshot_artifacts(snapshot_path, artifact_paths):
    snapshot = {}
    for name in artifact_paths:
        try:
            digest = sha256(name)
            stat = os.stat(name)
        except FileNotFoundError:
            continue
        snapshot[name] = {
            "sha256": digest,
            "atime_ns": stat.st_atime_ns,
            "mtime_ns": stat.st_mtime_ns,
        }
    with open(snapshot_path, "w") as output:
        json.dump(snapshot, output)


def restore_identical_artifacts(snapshot_path):
    with open(snapshot_path) as snapshot_file:
        snapshot = json.load(snapshot_file)
    for name, prior in snapshot.items():
        try:
            digest = sha256(name)
        except FileNotFoundError:
            continue
        if digest == prior["sha256"]:
            os.utime(name, ns=(prior["atime_ns"], prior["mtime_ns"]))


def main():
    if len(sys.argv) < 3:
        print(f"Usage: {sys.argv[0]} snapshot <snapshot> <artifact>...", file=sys.stderr)
        print(f"       {sys.argv[0]} restore <snapshot>", file=sys.stderr)
        return 2
    command = sys.argv[1]
    if command == "snapshot":
        if len(sys.argv) < 4:
            print("error: snapshot requires at least one artifact", file=sys.stderr)
            return 2
        snapshot_artifacts(sys.argv[2], sys.argv[3:])
        return 0
    if command == "restore":
        if len(sys.argv) != 3:
            print("error: restore requires exactly one snapshot", file=sys.stderr)
            return 2
        restore_identical_artifacts(sys.argv[2])
        return 0
    print(f"error: unsupported command '{command}'", file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main())
