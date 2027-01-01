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
# This path is the generation-marker contract consumed by
# scripts/check-uniffi-artifacts.py. Keep it in the Xcode-visible target
# directory even when generating bindings from a target-triple-specific library.
STAMP_PATH="$ROOT/target/${PROFILE_DIR}/uniffi-artifacts.stamp"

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
python3 scripts/uniffi-mtime-guard.py snapshot "$MTIME_SNAPSHOT" "${SNAPSHOT_PATHS[@]}"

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
# Also backport borrowed string conversion to the UniFFI 0.33 Swift output (#1664).
python3 - "$OUT_DIR/DockBridgeUniffi.swift" <<'PATCH'
from pathlib import Path
import sys

path = Path(sys.argv[1])
original = path.read_text(encoding="utf-8")

def replace(source, label, before, after):
    counts = (source.count(before), source.count(after))
    if counts == (1, 0):
        print(f"patched {label}")
        return source.replace(before, after, 1)
    if counts == (0, 1):
        return source
    sys.exit(f"{label} pattern changed or is ambiguous; review the UniFFI backport")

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
src = replace(original, "RustBuffer.lift", old, new)

old = """    public static func lower(_ value: String) -> RustBuffer {
        return value.utf8CString.withUnsafeBufferPointer { ptr in
            // The swift string gives us int8_t, we want uint8_t.
            ptr.withMemoryRebound(to: UInt8.self) { ptr in
                // The swift string gives us a trailing null byte, we don't want it.
                let buf = UnsafeBufferPointer(rebasing: ptr.prefix(upTo: ptr.count - 1))
                return RustBuffer.from(buf)
            }
        }
    }"""
new = """    public static func lower(_ value: String) -> RustBuffer {
        var value = value
        // RustBuffer.from synchronously copies the bytes into Rust-owned storage.
        return value.withUTF8 { RustBuffer.from($0) }
    }"""
src = replace(src, "FfiConverterString.lower", old, new)

old = """    public static func read(from buf: inout (data: Data, offset: Data.Index)) throws -> String {
        let len: Int32 = try readInt(&buf)
        // See `lift` above for why we avoid Foundation's NSString-backed decoder here.
        return String(decoding: try readBytes(&buf, count: Int(len)), as: UTF8.self)
    }"""
new = """    public static func read(from buf: inout (data: Data, offset: Data.Index)) throws -> String {
        let len: Int32 = try readInt(&buf)
        // Preserve readBytes' bounds check; raw storage starts at the Data slice's startIndex.
        let start = buf.offset - buf.data.startIndex
        guard start >= 0, start <= buf.data.count, len >= 0,
              Int(len) <= buf.data.count - buf.offset else {
            throw UniffiInternalError.bufferOverflow
        }
        // See `lift` above for why we avoid Foundation's NSString-backed decoder here.
        let value = buf.data.withUnsafeBytes { raw in
            String(decoding: raw.bindMemory(to: UInt8.self)[start..<(start + Int(len))], as: UTF8.self)
        }
        buf.offset += Int(len)
        return value
    }"""
src = replace(src, "FfiConverterString.read", old, new)
if src != original:
    path.write_text(src, encoding="utf-8")
PATCH

# Byte-identical regeneration must not make Xcode recompile Swift only because
# an output mtime changed (issue #1591). Restore the prior timestamps for those
# unchanged outputs; changed files keep the timestamps assigned by generation.
python3 scripts/uniffi-mtime-guard.py restore "$MTIME_SNAPSHOT"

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
mkdir -p "$(dirname "$STAMP_PATH")"
touch "$STAMP_PATH"

echo "Swift bindings written to $OUT_DIR"
