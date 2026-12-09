# AGENTS.md

## Environment boundaries

DockBridge is a macOS-native SFTP client with two parts:

- **Rust workspace** (`crates/core`, `crates/uniffi`, `crates/cli`) — the only part that builds and runs on the Linux cloud VM.
- **Swift macOS app** (`apps/macos`) — requires macOS + Xcode 16+, so it cannot be built or tested on the Linux VM. Use the required macOS CI job for Swift compile and XCTest verification.

## Deterministic verification

Use xtask as the canonical Rust and Feature Map verification entry point:

```bash
cargo xtask verify quick
cargo xtask feature-map --check
```

Use the low-token Python CLI for cross-language static guards and macOS/E2E orchestration:

```bash
python3 -B scripts/verify.py --fast
python3 -B scripts/verify.py --swift
python3 -B scripts/verify.py --swift --xcodebuild  # on macOS
python3 -B scripts/verify.py --e2e                # requires Docker
```

`python3 -B scripts/verify.py --rust` delegates the standard Rust gate to xtask quick and adds repository-specific hardened-feature, vendored-fork, and supply-chain checks. Do not manually reconstruct overlapping fmt/Clippy/test command sequences.

When a change alters generated artifacts, regenerate and commit the generated output instead of editing it by hand. Feature or user-facing behavior changes must keep `docs/feature-map.toml` and its verification commands current, then regenerate `docs/feature-map.md` with `cargo xtask feature-map --markdown docs/feature-map.md`.

## Generated artifact synchronization

- After adding/removing Swift files under `apps/macos/DockBridge`, run `cd apps/macos && xcodegen generate`.
- After changing `crates/uniffi` exports, regenerate bindings with `./scripts/generate-uniffi.sh`.
- After changing `ConnectionStatus`, `TransferStatus`, or `RemoteEditSession.State`, update `scripts/generate-state-charts.py` and run `python3 -B scripts/generate-state-charts.py`.

## Local SFTP verification

Run `cargo xtask fixture sftp` only when a long-running loopback disposable server is needed and OpenSSH-specific auth behavior is not required; stop it with Ctrl-C after verification. Use only disposable local fixtures and credentials. Do not read, overwrite, or delete the developer's normal `known_hosts` store. The detailed OpenSSH fixture procedure and operational caveats are in `docs/local-sftp-verification.md`.

## Key references

- Architecture & dependency boundaries: [docs/architecture.md](docs/architecture.md)
- User-facing Feature Map: [docs/feature-map.md](docs/feature-map.md)
- Source-synced state charts: [docs/state-charts.md](docs/state-charts.md)
- Security model & release signing: [docs/security.md](docs/security.md)

## Human-judgment guidelines

Only rules that static tools cannot decide belong here:

1. **Fix root causes, not guardrails**: Do not silence Clippy, SwiftLint, `check-architecture.py`, `check-swift-patterns.py`, `check-rust-boundaries.py`, or `check-comments.py` by relaxing configs or adding ad-hoc comments. When a non-doc comment is genuinely necessary, prefix it with `INVARIANT:`, `SECURITY:`, or `SAFETY:`, or link an issue (`#123`).
2. **Security boundaries**: Never weaken host-key verification, path-traversal checks, symlink handling, or credential redaction to make a test or demo pass.
