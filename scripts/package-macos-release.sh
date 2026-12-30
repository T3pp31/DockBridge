#!/usr/bin/env bash
set -euo pipefail

export PATH="${HOME}/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:${PATH}"

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

INFO_PLIST="${ROOT}/apps/macos/DockBridge/Resources/Info.plist"
MACOS_DIR="${ROOT}/apps/macos"
DIST_DIR="${DIST_DIR:-${ROOT}/dist}"

read_release_value() {
  bash "${ROOT}/scripts/release-config.sh" "$@"
}

VERSION="${VERSION:-$(read_release_value version)}"
APP_NAME="${APP_NAME:-$(read_release_value app_name)}"
BUILD_NUMBER="${BUILD_NUMBER:-${GITHUB_RUN_NUMBER:-1}}"
RELEASE_ARCHS="${RELEASE_ARCHS:-arm64 x86_64}"
RUST_TARGETS="${RUST_TARGETS:-aarch64-apple-darwin x86_64-apple-darwin}"

if [[ -z "$VERSION" || -z "$APP_NAME" ]]; then
  echo "Failed to read release configuration from ${ROOT}/config/release.toml" >&2
  exit 1
fi

ASSET_NAME="$(read_release_value --expand asset_name_template --version "$VERSION" --app-name "$APP_NAME")"
DMG_PATH="${DIST_DIR}/${ASSET_NAME}"
SHA256_PATH="${DMG_PATH}.sha256"

echo "Packaging ${APP_NAME} ${VERSION} (build ${BUILD_NUMBER})..."

SIGN_AND_NOTARIZE="${SIGN_AND_NOTARIZE:-false}"
if [[ "$SIGN_AND_NOTARIZE" != "true" && "$SIGN_AND_NOTARIZE" != "false" ]]; then
  echo "error: SIGN_AND_NOTARIZE must be true or false" >&2
  exit 1
fi
PACKAGE_APP_ONLY="${PACKAGE_APP_ONLY:-false}"
PREBUILT_APP_PATH="${PREBUILT_APP_PATH:-}"
APP_ARCHIVE_PATH="${APP_ARCHIVE_PATH:-}"

INFO_PLIST_BACKUP=""
STAGING_DIR=""
cleanup_on_exit() {
  if [[ -n "$INFO_PLIST_BACKUP" ]]; then
    cp "$INFO_PLIST_BACKUP" "$INFO_PLIST"
    rm -f "$INFO_PLIST_BACKUP"
  fi
  if [[ -n "$STAGING_DIR" ]]; then
    rm -rf "$STAGING_DIR"
  fi
}
trap cleanup_on_exit EXIT

require_signed_updates="$(read_release_value --bool require_signed_updates)"
require_notarized_updates="$(read_release_value --bool require_notarized_updates)"

if [[ "$PACKAGE_APP_ONLY" != "true" ]]; then
  if [[ "$SIGN_AND_NOTARIZE" == "true" ]]; then
    if [[ "$require_signed_updates" != "true" || "$require_notarized_updates" != "true" ]]; then
      echo "error: SIGN_AND_NOTARIZE=true requires require_signed_updates and require_notarized_updates=true in config/release.toml" >&2
      exit 1
    fi
    team_id="$(read_release_value --allow-empty team_id)"
    fingerprint="$(read_release_value --allow-empty signing_certificate_fingerprint_sha256)"
    if [[ ! "$team_id" =~ ^[A-Z0-9]{10}$ || ! "$fingerprint" =~ ^[0-9a-fA-F]{64}$ ]]; then
      echo "error: signed release packaging requires a valid team_id and certificate fingerprint" >&2
      exit 1
    fi
    if [[ "${SKIP_NOTARIZATION:-false}" != "false" ]]; then
      echo "error: signed release packaging cannot skip notarization" >&2
      exit 1
    fi
    bash "${ROOT}/scripts/generate-app-update-config.sh" --check
  elif [[ "$require_signed_updates" == "true" || "$require_notarized_updates" == "true" ]]; then
    echo "error: SIGN_AND_NOTARIZE=false cannot package a release while require_signed_updates or require_notarized_updates=true in config/release.toml" >&2
    exit 1
  fi
fi

if [[ "$PACKAGE_APP_ONLY" == "true" && "$SIGN_AND_NOTARIZE" == "true" ]]; then
  echo "error: PACKAGE_APP_ONLY=true cannot be combined with SIGN_AND_NOTARIZE=true" >&2
  exit 1
fi

if [[ -n "$PREBUILT_APP_PATH" && "$PACKAGE_APP_ONLY" == "true" ]]; then
  echo "error: PREBUILT_APP_PATH cannot be combined with PACKAGE_APP_ONLY=true" >&2
  exit 1
fi

if [[ -n "$PREBUILT_APP_PATH" ]]; then
  APP_PATH="$PREBUILT_APP_PATH"
  if [[ ! -d "$APP_PATH" ]]; then
    echo "Expected prebuilt app bundle not found: ${APP_PATH}" >&2
    exit 1
  fi
  echo "Using prebuilt app bundle: ${APP_PATH} (skipping Rust and Xcode builds)"
else
  export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"

  # Restore the source Info.plist no matter how the packaging exits so the
  # working tree is never left with release version stamps (issue #677).
  info_plist_backup="$(mktemp)"
  cp "$INFO_PLIST" "$info_plist_backup"
  INFO_PLIST_BACKUP="$info_plist_backup"

  /usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString ${VERSION}" "$INFO_PLIST"
  /usr/libexec/PlistBuddy -c "Set :CFBundleVersion ${BUILD_NUMBER}" "$INFO_PLIST"

  UNIVERSAL_LIB="${CARGO_TARGET_DIR}/release/libdockbridge_uniffi.a"
  RUST_LIB_PATHS=()

  for target in ${RUST_TARGETS}; do
    rustup target add "${target}" >/dev/null 2>&1 || true
    ./scripts/build-rust.sh "${target}" release
    RUST_LIB_PATHS+=("${CARGO_TARGET_DIR}/${target}/release/libdockbridge_uniffi.a")
  done

  if [[ ${#RUST_LIB_PATHS[@]} -eq 1 ]]; then
    cp "${RUST_LIB_PATHS[0]}" "${UNIVERSAL_LIB}"
  else
    lipo -create "${RUST_LIB_PATHS[@]}" -output "${UNIVERSAL_LIB}"
  fi
  touch "${UNIVERSAL_LIB}.build.stamp"

  # Keep the freshly assembled universal library instead of rebuilding for host.
  DOCKBRIDGE_SKIP_HOST_BUILD=1 ./scripts/generate-uniffi.sh "" release

  DERIVED_DATA="${DERIVED_DATA:-${ROOT}/.derivedData/Release}"
  mkdir -p "$DERIVED_DATA"

  echo "Building macOS app (Release, archs: ${RELEASE_ARCHS})..."
  (
    cd "$MACOS_DIR"
    xcodebuild \
      -scheme DockBridge \
      -destination 'platform=macOS' \
      -configuration Release \
      -derivedDataPath "$DERIVED_DATA" \
      ARCHS="${RELEASE_ARCHS}" \
      ONLY_ACTIVE_ARCH=NO \
      build \
      CODE_SIGN_IDENTITY="-" \
      CODE_SIGNING_REQUIRED=NO \
      CODE_SIGNING_ALLOWED=NO \
      DEVELOPMENT_TEAM=""
  )

  APP_PATH="${DERIVED_DATA}/Build/Products/Release/${APP_NAME}.app"
  if [[ ! -d "$APP_PATH" ]]; then
    echo "Expected app bundle not found: ${APP_PATH}" >&2
    exit 1
  fi

  if [[ "$PACKAGE_APP_ONLY" == "true" ]]; then
    if [[ -n "$APP_ARCHIVE_PATH" ]]; then
      mkdir -p "$(dirname "$APP_ARCHIVE_PATH")"
      ditto --norsrc --noextattr -c -k --sequesterRsrc --keepParent "$APP_PATH" "$APP_ARCHIVE_PATH"
      echo "Unsigned app archive ready: ${APP_ARCHIVE_PATH}"
    else
      echo "Unsigned app bundle ready: ${APP_PATH}"
    fi
    exit 0
  fi
fi

if [[ "$SIGN_AND_NOTARIZE" == "true" ]]; then
  echo "Signing and notarizing release app bundle..."
  DMG_PATH='' "${ROOT}/scripts/sign-and-notarize-macos.sh" "$APP_PATH"
  requirement="anchor apple generic and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = \"${team_id}\" and notarized"
  codesign --verify --deep --strict --all-architectures -R "$requirement" "$APP_PATH"
  actual_fingerprint="$(
    set -e
    cert_dir="$(mktemp -d)"
    trap 'rm -rf "$cert_dir"' EXIT
    codesign --display --extract-certificates="${cert_dir}/cert" "$APP_PATH"
    shasum -a 256 "${cert_dir}/cert0" | awk '{print $1}'
  )"
  if [[ "$actual_fingerprint" != "$(printf '%s' "$fingerprint" | tr '[:upper:]' '[:lower:]')" ]]; then
    echo "error: app signer does not match the pinned certificate fingerprint" >&2
    exit 1
  fi
else
  if codesign --verify --strict "$APP_PATH" >/dev/null 2>&1; then
    echo "Preserving existing valid code signature..."
  else
    echo "Applying ad-hoc signature for bundle integrity verification..."
    codesign --force --sign - "$APP_PATH"
  fi
  codesign --verify --deep --strict --verbose=2 "$APP_PATH"
fi

mkdir -p "$DIST_DIR"
rm -f "$DMG_PATH" "$SHA256_PATH"

STAGING_DIR="$(mktemp -d)"
# On any failure, remove the staging dir AND a partial/empty DMG so a broken
# artifact is never left behind for the next `-ov` build to assume exists.
cleanup_on_error() {
  rm -rf "$STAGING_DIR"
  rm -f "$DMG_PATH" "$SHA256_PATH"
}
trap cleanup_on_error ERR

echo "Preparing DMG staging directory..."
# --norsrc --noextattr keep developer-machine xattrs (quarantine, provenance)
# out of the distributed DMG.
ditto --norsrc --noextattr "$APP_PATH" "${STAGING_DIR}/${APP_NAME}.app"
ln -s /Applications "${STAGING_DIR}/Applications"

echo "Creating DMG: ${DMG_PATH}"
hdiutil create \
  -volname "DockBridge ${VERSION}" \
  -srcfolder "$STAGING_DIR" \
  -ov \
  -format UDZO \
  "$DMG_PATH"

(
  cd "$DIST_DIR"
  shasum -a 256 "$(basename "$DMG_PATH")" > "$(basename "$SHA256_PATH")"
)

echo "Package ready:"
echo "  DMG:    ${DMG_PATH}"
echo "  SHA256: ${SHA256_PATH}"
