# AGENTS.md

## Environment boundaries

DockBridge is a macOS-native SFTP client with two parts:

- **Rust workspace** (`crates/core`, `crates/uniffi`, `crates/cli`) — the only part that builds and runs on the Linux cloud VM.
- **Swift macOS app** (`apps/macos`) — requires macOS + Xcode 16+, so it cannot be built or tested on the Linux VM. Use the required macOS CI job for Swift compile and XCTest verification.

## Deterministic verification

Use the verification CLI instead of manually reconstructing checks:

```bash
cargo xtask verify quick
cargo xtask feature-map --check
```

When a change alters generated artifacts, regenerate and commit the generated output instead of editing it by hand. Feature or user-facing behavior changes must keep `docs/feature-map.toml` and its verification commands current.

## Local SFTP verification

Run `cargo xtask fixture sftp` only when a long-running loopback disposable server is needed and OpenSSH-specific auth behavior is not required; stop it with Ctrl-C after verification. Use only disposable local fixtures and credentials. Do not read, overwrite, or delete the developer's normal `known_hosts` store. The detailed OpenSSH fixture procedure and operational caveats are in `docs/local-sftp-verification.md`.
