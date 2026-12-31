# DockBridge Architecture

## Overview

```text
Swift / SwiftUI App (apps/macos/DockBridge)
  |
  | UniFFI (crates/uniffi)
  v
Rust Core (crates/core)
  |
  v
SSH / SFTP (russh + russh-sftp)
  |
  v
Remote Server
```

## Layer responsibilities

| Layer | Directory | Responsibility |
|-------|-----------|----------------|
| App & Views | `apps/macos/DockBridge/{App,Views}` | SwiftUI scenes, 2-pane UI, sheets, dialogs, and user input wiring |
| UI Primitives | `apps/macos/DockBridge/UI` | Reusable layout modifiers, design tokens, formatters, Quick Look, clipboard |
| ViewModels | `apps/macos/DockBridge/ViewModels` | `@MainActor` UI state orchestration, navigation history, transfer queue polling, remote edit sessions |
| Services | `apps/macos/DockBridge/Services` | Bridge integration, Keychain, settings, connection/trust stores, OS side effects, concurrency wrappers |
| Models | `apps/macos/DockBridge/Models` | Pure value types, path normalization, validation, SSH config parsing, UniFFI extensions |
| UniFFI | `crates/uniffi` | Type-safe Swift/Rust bridge (`DockBridgeClient`, typed `DockBridgeError`, session registry) |
| Rust Core | `crates/core` | SSH/SFTP protocol handling, pipelined transfer manager, known_hosts store, security & error classification |
| CLI | `crates/cli` | Development and automation CLI (`dockbridge`) built directly on `crates/core` |

## Dependency direction & encapsulation rules

- **Rust workspace**: `crates/core` has no dependency on `crates/uniffi` or `crates/cli`. Both `crates/uniffi` and `crates/cli` depend only on `crates/core`.
- **Swift layers**:
  - `Models/` must remain free of `SwiftUI` and `Services/` dependencies.
  - `Views/` must not access `DockBridgeClient`, `NSWorkspace`, or `Task.sleep` directly; delegate OS side effects and async coordination to `ViewModels/` and `Services/`.
- **Encapsulated primitives** (enforced by static guards):
  - `Services/BlockingWork.swift`: sole entry point for offloading synchronous local work off the main actor.
  - `Services/RustBridgeActor.swift`: sole entry point for remaining synchronous Rust FFI calls.
  - `Services/AppClock.swift`: injectable clock/sleep abstraction (`AppClock` / `SystemAppClock`); sole production caller of `Task.sleep`.
  - `Services/SystemWorkspaceService.swift`: sole production caller of `NSWorkspace.shared` (opening URLs/files, revealing items in Finder, resolving file icons).

### egui frontend

In `crates/gui/src`, `app.rs` owns shared UI state and routes commands and events.
Its `app/` modules implement panes, profiles, transfers, remote editing, shortcuts,
settings, and dialogs. `backend.rs` owns client calls and adapts UniFFI records,
callbacks, and errors to GUI types; the UI does not import `dockbridge_uniffi`.
`data/` handles settings, profiles, SSH config, bookmarks, and persistence.
`platform/` owns local filesystem operations, OS integration, and file watching;
`app/platform_events.rs` adapts those operations to the UI event channel.

## Configuration flow

- **macOS app**: Swift reads settings (`AppSettingsService`) → builds `AppConfigRecord` → passes via UniFFI to Rust.
- **CLI**: reads `config/default.toml` (or `--config` / `$DOCKBRIDGE_CONFIG`) directly into `AppConfig`.

## Error & concurrency boundary

- **Typed UniFFI errors**: `crates/uniffi/src/errors.rs` maps `dockbridge_core::AppError` into typed `DockBridgeError` variants (`ConnectionLost`, `HostKeyMismatch`, `HostKeyRejected`, `AuthFailed`, `PrivateKeyLoadFailed`, `Cancelled`, `Config`, `Other`) so Swift classifies errors without brittle string parsing.
- **Async UniFFI operations**: connection, directory listing, file transfers, and remote mutations run asynchronously across UniFFI; lightweight queue queries remain serialized via `RustBridgeActor`.

## Host key verification

- Fingerprint format: OpenSSH SHA256 (`SHA256:...`).
- Storage: macOS app (sandboxed) uses its container data directory; CLI uses `~/.dockbridge/known_hosts.json` (mode `0600`).
- Swift presents accept/reject dialogs; Rust performs cryptographic verification and atomic locked persistence.

## Known limitations

- **No local file watching**: local directory changes made outside DockBridge (e.g. in Finder) are not auto-refreshed; the local pane reloads on navigation or explicit actions.
- **Separate known_hosts stores for app and CLI**: the sandboxed macOS app stores its store in its container data directory, while the CLI uses `~/.dockbridge/known_hosts.json`. Editing one does not affect the other.
- **Two known_hosts sources**: the app maintains its own JSON store and optionally merges OpenSSH `~/.ssh/known_hosts` on connect (`merge_openssh_known_hosts_on_connect`).
