#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
generated=apps/macos/DockBridge/Generated
library="${1:-${CARGO_TARGET_DIR:-target}/debug/libdockbridge_uniffi.a}"
scratch="$(mktemp -d "${TMPDIR:-/tmp}/dockbridge-uniffi-strings.XXXXXXXX")"
trap 'rm -rf -- "$scratch"' EXIT

# #1664: Compile the fixture in the generated file's scope to exercise the
# private converter without adding test exports to the application Rust ABI.
{
  cat "${2:-$generated/DockBridgeUniffi.swift}"
  printf '\n'
  cat scripts/test-uniffi-swift-strings.swift
} > "$scratch/main.swift"
xcrun swiftc -O -I "$generated/Headers" "$scratch/main.swift" "$library" -o "$scratch/strings"
"$scratch/strings" "${@:3}"
