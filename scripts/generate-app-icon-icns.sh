#!/usr/bin/env bash
# Build a Dock-compatible AppIcon.icns from AppIcon.appiconset PNGs.
# actool (Xcode 26+) may emit ic13 icons that Dock fails to render; iconutil
# produces a legacy multi-size icns that Launch Services reliably displays.
set -euo pipefail

OUT="${1:?output path for AppIcon.icns is required}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ICONSET_SRC="${ROOT}/apps/macos/DockBridge/Resources/Assets.xcassets/AppIcon.appiconset"

if [[ ! -d "$ICONSET_SRC" ]]; then
  echo "error: AppIcon.appiconset not found at $ICONSET_SRC" >&2
  exit 1
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

mkdir -p "$TMP/AppIcon.iconset"
# Unlike -exec ... \;, -exec ... + makes find fail if a copy fails.
# Keep {} last for BSD/POSIX find, and pass the destination separately.
find "$ICONSET_SRC" -maxdepth 1 -name '*.png' -exec sh -c '
  dest=$1
  shift
  cp "$@" "$dest"
' sh "$TMP/AppIcon.iconset/" {} +
# Convert inside the system temp directory so iconutil never needs write access
# to undeclared paths beside the sandbox-declared final output.
ICON_OUT="$TMP/AppIcon.icns"
iconutil -c icns "$TMP/AppIcon.iconset" -o "$ICON_OUT"
mkdir -p "$(dirname "$OUT")"
mv "$ICON_OUT" "$OUT"
