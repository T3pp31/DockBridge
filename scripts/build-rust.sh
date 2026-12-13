#!/usr/bin/env bash
set -euo pipefail

# Xcode build phases often run with a minimal PATH; ensure cargo is discoverable.
export PATH="${HOME}/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:${PATH}"

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

# Release packaging builds a universal static library before xcodebuild.
if [[ "${DOCKBRIDGE_SKIP_HOST_BUILD:-}" == "1" && -z "${1:-}" ]]; then
  echo "Skipping host Rust build (DOCKBRIDGE_SKIP_HOST_BUILD=1)."
  exit 0
fi

# Use native target by default (target/release). Pass a rust triple to cross-compile.
RUST_TARGET="${1:-}"
PROFILE="${2:-release}"

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"

# Normalize cargo flags and artifact directory: cargo has no --debug flag and
# dev artifacts live in target/debug (issue #669).
case "$PROFILE" in
  release)
    CARGO_FLAG=(--release)
    PROFILE_DIR="release"
    ;;
  debug|dev|test)
    CARGO_FLAG=(--profile dev)
    PROFILE_DIR="debug"
    ;;
  *)
    echo "error: unsupported profile '$PROFILE' (use release or debug)" >&2
    exit 1
    ;;
esac

if [[ -n "$RUST_TARGET" ]]; then
  echo "Building dockbridge-uniffi for ${RUST_TARGET} (${PROFILE})..."
  cargo build -p dockbridge-uniffi --target "$RUST_TARGET" "${CARGO_FLAG[@]}"
  LIB_PATH="$CARGO_TARGET_DIR/${RUST_TARGET}/${PROFILE_DIR}/libdockbridge_uniffi.a"
else
  echo "Building dockbridge-uniffi for host (${PROFILE})..."
  cargo build -p dockbridge-uniffi "${CARGO_FLAG[@]}"
  LIB_PATH="$CARGO_TARGET_DIR/${PROFILE_DIR}/libdockbridge_uniffi.a"
fi

if [[ ! -f "$LIB_PATH" ]]; then
  echo "Expected library not found: $LIB_PATH" >&2
  exit 1
fi
touch "${LIB_PATH}.build.stamp"

echo "Built: $LIB_PATH"
