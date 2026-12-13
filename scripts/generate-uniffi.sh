#!/usr/bin/env bash
set -euo pipefail

export PATH="${HOME}/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:${PATH}"

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

RUST_TARGET="${1:-}"
PROFILE="${2:-release}"
# Cargo has no --debug/--dev flags and dev artifacts live under target/debug.
# Normalize the profile before constructing paths or cargo flags (issue #676).
case "$PROFILE" in
  release)
    PROFILE_DIR="release"
    ;;
  debug|dev)
    PROFILE_DIR="debug"
    ;;
  *)
    echo "error: unsupported profile '$PROFILE' (use release or debug)" >&2
    exit 1
    ;;
esac
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
OUT_DIR="$ROOT/apps/macos/DockBridge/Generated"
HEADER_DIR="$OUT_DIR/Headers"

if [[ -n "$RUST_TARGET" ]]; then
  LIB_PATH="$CARGO_TARGET_DIR/${RUST_TARGET}/${PROFILE_DIR}/libdockbridge_uniffi.a"
else
  LIB_PATH="$CARGO_TARGET_DIR/${PROFILE_DIR}/libdockbridge_uniffi.a"
fi
STAMP_PATH="$(dirname "$LIB_PATH")/uniffi-artifacts.stamp"

# Refresh embedded UniFFI metadata before generation, even when the .a exists.
# Cargo handles incremental freshness; build-rust.sh also honors the explicit
# DOCKBRIDGE_SKIP_HOST_BUILD opt-out used for prebuilt release/CI libraries.
./scripts/build-rust.sh "$RUST_TARGET" "$PROFILE"

mkdir -p "$OUT_DIR" "$HEADER_DIR"

MTIME_SNAPSHOT="$(mktemp "${TMPDIR:-/tmp}/dockbridge-uniffi-mtimes.XXXXXX")"
cleanup() {
  rm -f "$MTIME_SNAPSHOT"
}
trap cleanup EXIT

SNAPSHOT_PATHS=(
  "$OUT_DIR/DockBridgeUniffi.swift"
  "$HEADER_DIR/dockbridge_uniffiFFI.h"
  "$HEADER_DIR/module.modulemap"
)
python3 - "$MTIME_SNAPSHOT" "${SNAPSHOT_PATHS[@]}" <<'SNAPSHOT'
import hashlib
import json
import os
import sys

snapshot = {}
for name in sys.argv[2:]:
    try:
        with open(name, "rb") as artifact:
            digest = hashlib.sha256(artifact.read()).hexdigest()
        stat = os.stat(name)
    except FileNotFoundError:
        continue
    snapshot[name] = {
        "sha256": digest,
        "atime_ns": stat.st_atime_ns,
        "mtime_ns": stat.st_mtime_ns,
    }
with open(sys.argv[1], "w") as output:
    json.dump(snapshot, output)
SNAPSHOT

# bindgen is a build-time code generator, so keep its compile in the dev
# profile even when generating bindings for a release library (issue #1593).
BINDGEN_BIN="$CARGO_TARGET_DIR/debug/uniffi-bindgen"

echo "Generating Swift bindings from $LIB_PATH ..."
if [[ -x "$BINDGEN_BIN" ]]; then
  echo "Using existing bindgen: $BINDGEN_BIN"
  "$BINDGEN_BIN" generate --library "$LIB_PATH" --language swift --out-dir "$OUT_DIR"
else
  echo "bindgen not found; building via cargo run --profile dev"
  cargo run -p dockbridge-uniffi --features cli --bin uniffi-bindgen --profile dev -- \
    generate --library "$LIB_PATH" --language swift --out-dir "$OUT_DIR"
fi

cp "$OUT_DIR/dockbridge_uniffiFFI.h" "$HEADER_DIR/" 2>/dev/null || true
if [[ -f "$OUT_DIR/dockbridge_uniffiFFI.modulemap" ]]; then
  cp "$OUT_DIR/dockbridge_uniffiFFI.modulemap" "$HEADER_DIR/module.modulemap"
fi

# Patch the generated RustBuffer lift so decoding errors do not leak the
# underlying allocation (issue #769).
python3 - "$OUT_DIR/DockBridgeUniffi.swift" <<'PATCH'
import sys
path = sys.argv[1]
src = open(path).read()
old = """    public static func lift(_ buf: RustBuffer) throws -> SwiftType {
        var reader = createReader(data: Data(rustBuffer: buf))
        let value = try read(from: &reader)
        if hasRemaining(reader) {
            throw UniffiInternalError.incompleteData
        }
        buf.deallocate()
        return value
    }"""
new = """    public static func lift(_ buf: RustBuffer) throws -> SwiftType {
        defer { buf.deallocate() }
        var reader = createReader(data: Data(rustBuffer: buf))
        let value = try read(from: &reader)
        if hasRemaining(reader) {
            throw UniffiInternalError.incompleteData
        }
        return value
    }"""
if old in src:
    open(path, "w").write(src.replace(old, new))
    print("patched RustBuffer.lift")
elif new in src:
    print("RustBuffer.lift already patched")
else:
    sys.exit("RustBuffer.lift pattern changed; review the allocation cleanup patch")
PATCH

# Byte-identical regeneration must not make Xcode recompile Swift only because
# an output mtime changed (issue #1591). Restore the prior timestamps for those
# unchanged outputs; changed files keep the timestamps assigned by generation.
python3 - "$MTIME_SNAPSHOT" <<'RESTORE'
import hashlib
import json
import os
import sys

with open(sys.argv[1]) as snapshot_file:
    snapshot = json.load(snapshot_file)
for name, prior in snapshot.items():
    try:
        with open(name, "rb") as artifact:
            digest = hashlib.sha256(artifact.read()).hexdigest()
    except FileNotFoundError:
        continue
    if digest == prior["sha256"]:
        os.utime(name, ns=(prior["atime_ns"], prior["mtime_ns"]))
RESTORE

ARTIFACTS=(
  "$LIB_PATH"
  "$OUT_DIR/DockBridgeUniffi.swift"
  "$HEADER_DIR/dockbridge_uniffiFFI.h"
  "$HEADER_DIR/module.modulemap"
)
for artifact in "${ARTIFACTS[@]}"; do
  if [[ ! -f "$artifact" ]]; then
    echo "error: expected generated artifact missing: $artifact" >&2
    exit 1
  fi
done

# The Xcode preBuild check uses this stamp to know whether generation completed
# after the newest Rust input, independently of unchanged artifact mtimes (issue #1591).
touch "$STAMP_PATH"

echo "Swift bindings written to $OUT_DIR"
