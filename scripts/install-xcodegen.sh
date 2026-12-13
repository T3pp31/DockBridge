#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

version="$(bash scripts/release-config.sh xcodegen_version)"
checksum="$(bash scripts/release-config.sh xcodegen_sha256)"

if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "::error::Invalid xcodegen_version in config/release.toml"
  exit 1
fi
if [[ ! "$checksum" =~ ^[0-9a-f]{64}$ ]]; then
  echo "::error::Invalid xcodegen_sha256 in config/release.toml"
  exit 1
fi

: "${RUNNER_TEMP:?RUNNER_TEMP must be set}"
: "${GITHUB_PATH:?GITHUB_PATH must be set}"

archive="${RUNNER_TEMP}/xcodegen-${version}.zip"
curl --fail --location --silent --show-error \
  --proto '=https' --tlsv1.2 \
  --output "$archive" \
  "https://github.com/yonaskolb/XcodeGen/releases/download/${version}/xcodegen.zip"
printf '%s  %s\n' "$checksum" "$archive" | shasum -a 256 --check
unzip -q "$archive" -d "$RUNNER_TEMP"
if [[ ! -x "${RUNNER_TEMP}/xcodegen/bin/xcodegen" ]]; then
  echo "::error::Pinned XcodeGen archive does not contain executable xcodegen"
  exit 1
fi
echo "${RUNNER_TEMP}/xcodegen/bin" >> "$GITHUB_PATH"
