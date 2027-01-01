# DockBridge macOS App

SwiftUI front-end for DockBridge. Requires macOS 15+ and Xcode 16+.

## Open in Xcode

```bash
open apps/macos/DockBridge.xcodeproj
```

## Build Rust + Swift bindings

From the repository root:

```bash
./scripts/generate-uniffi.sh "" debug
```

This writes Swift bindings to `DockBridge/Generated/` and builds `target/debug/libdockbridge_uniffi.a` for Xcode's Debug configuration.

### Generated artifacts policy

Policy B (v0.1): commit `DockBridge/Generated/DockBridgeUniffi.swift` only. Do not commit headers, modulemaps, static libraries, or other generated files under `Generated/`.

## Run

1. Open the Xcode project and press Cmd+R.

The DockBridge target's sandboxed **preBuild** phase does not run Cargo. It only verifies that the Rust static library and generated bindings already exist and are newer than the Rust inputs. After editing `crates/core` or `crates/uniffi`, run `./scripts/generate-uniffi.sh "" debug` manually from the repository root (see [Build Rust + Swift bindings](#build-rust--swift-bindings)) before building or committing; Xcode fails with regeneration instructions when the artifacts are missing or stale.

### When the Rust API changes

If you add, remove, or rename UniFFI exports:

1. `./scripts/generate-uniffi.sh "" debug`
2. Review and commit `DockBridge/Generated/DockBridgeUniffi.swift` (Policy B: only this file under `Generated/` is committed).
3. Build or run in Xcode.

CI runs the same generation step and fails if `DockBridgeUniffi.swift` is out of date.

## Troubleshooting

**Linker error: `Undefined symbol: _uniffi_dockbridge_uniffi_fn_...`**

Bindings and `target/debug/libdockbridge_uniffi.a` are mismatched. From the repo root:

```bash
./scripts/generate-uniffi.sh "" debug
```

Clean the Xcode build folder (Product → Clean Build Folder), then rebuild. If the UniFFI API changed, commit the updated `DockBridgeUniffi.swift`.

**UniFFI checksum mismatch**

Regenerate bindings and rebuild the static library with the command above, confirm Xcode links `target/debug/libdockbridge_uniffi.a` in Debug or `target/release/libdockbridge_uniffi.a` in Release (via `-force_load`), clean, and rebuild.


## Run UI E2E tests

Build the Rust artifacts first, then run the `DockBridge` scheme. The scheme includes both `DockBridgeTests` and the UI-level `DockBridgeUITests` XCUITest bundle:

```bash
xcodebuild \
  -project apps/macos/DockBridge.xcodeproj \
  -scheme DockBridge \
  -destination 'platform=macOS' \
  test \
  CODE_SIGN_IDENTITY=- \
  CODE_SIGNING_REQUIRED=YES \
  CODE_SIGNING_ALLOWED=YES \
  DEVELOPMENT_TEAM= \
  DOCKBRIDGE_CODE_SIGN_ENTITLEMENTS=TestSupport/DockBridgeTest.entitlements
```

The DEBUG-only UI test harness isolates Application Support state in `DockBridgeUITest`, uses in-memory `UserDefaults`, resets only that disposable state on launch, and disables launch update checks. It does not read or overwrite the developer's normal profiles, settings, known-hosts store, or Keychain. Tests refer to `AccessibilityID` values instead of localized display text. `TestSupport/DockBridgeTest.entitlements` keeps the sandbox but omits the restricted keychain access group that ad-hoc signatures cannot use; the production entitlements are unchanged.

Hosted `DockBridgeTests` instead launch an empty SwiftUI scene, so loading the test bundle does not run normal app startup, read its user settings, or request notification permission. XCUITest launches still use the real app and the DEBUG-only harness above.

## Verify transfer cancel (Issue #3)

### Automated (recommended)

Requires Docker. Starts `dockbridge-e2e` on port 2222 if needed, then runs the E2E test that mirrors the Transfer Queue Cancel flow:

```bash
./scripts/verify-transfer-cancel.sh
```

This is also included in the full E2E suite:

```bash
./scripts/e2e-verify.sh
```

### Manual UI check

1. Start Docker SFTP: `docker run -d --name dockbridge-e2e -p 127.0.0.1:2222:22 -e SFTP_USER=demo atmoz/sftp demo:password:::upload`
2. Build Rust and bindings (`./scripts/generate-uniffi.sh "" debug`) and run the app in Xcode (Cmd+R).
3. Connect to `127.0.0.1:2222` as `demo` / `password`; accept the host key.
4. Upload a large local file (32 MB or more) to the remote pane.
5. Open **Transfer Queue**, confirm the task shows **In Progress** with a **Cancel** button.
6. Click **Cancel**; the task status should change to **Cancelled**.
7. Clean up the test container: `docker rm -f dockbridge-e2e`.

Cancel is checked between read/write chunks, so large transfers can be interrupted at chunk boundaries (default chunk size: 256 KiB).

When cancelling an upload that would overwrite an existing remote file, the original remote file is preserved. Transfers write to a temporary `.dockbridge-<random-hex>.partial` file in the same directory and atomically rename it on success; cancel removes only the partial file. The default overwrite policy replaces an existing destination after a successful transfer.

If cancel succeeds but partial-file cleanup fails, the Transfer Queue shows **Failed** with a message that a partial file may remain on the server or locally. Remove any leftover `.dockbridge-*.partial` files manually if needed.

## Architecture

- Swift builds `AppConfigRecord` and passes it to Rust via UniFFI.
- `HostKeyHandler` shows accept/reject UI for unknown host keys (SHA256 fingerprint).
- Passwords and key passphrases are stored in Keychain (`com.dockbridge`).
- Connection profiles live in `~/Library/Application Support/DockBridge/profiles.json` (AES-GCM encrypted envelope; master key in Keychain).
- Known hosts: `~/Library/Application Support/DockBridge/known_hosts.json` (mode 0600).
