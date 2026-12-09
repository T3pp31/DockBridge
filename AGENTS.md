# AGENTS.md

DockBridge is a macOS-native SFTP client split into two layers:

- **Rust workspace** (`crates/core`, `crates/uniffi`, `crates/cli`): SSH/SFTP engine, UniFFI bridge, and CLI. Builds and tests on both Linux and macOS.
- **macOS SwiftUI app** (`apps/macos`): requires macOS 15+ and Xcode 16+ (out of scope on Linux VMs).

Architectural constraints, layer boundaries, unsafe API encapsulation, and comment policies are enforced mechanically by linters and CI guards rather than prose.

## Verification

Run the unified low-token verification CLI first after any change:

- Fast static guards & Python test suites: `python3 -B scripts/verify.py --fast`
- Rust checks (format, clippy, tests, cargo-deny): `python3 -B scripts/verify.py --rust`
- Swift syntax & SwiftLint: `python3 -B scripts/verify.py --swift` (add `--xcodebuild` on macOS)
- E2E scripts (requires Docker): `python3 -B scripts/verify.py --e2e`

Direct Rust commands (matching `.github/workflows/ci.yml`):

- Format: `cargo fmt --all -- --check`
- Lint: `cargo clippy --workspace --all-targets -- -D warnings`
- Tests: `cargo test --workspace --all-targets` (CI runs `cargo test --workspace --all-targets`)
- Build: `cargo build --workspace`

## Key References

- Architecture & dependency boundaries: [docs/architecture.md](docs/architecture.md)
- User-facing Feature Map & shared vocabulary: [docs/feature-map.md](docs/feature-map.md)
- Source-synced state charts: [docs/state-charts.md](docs/state-charts.md)
- Security model & release signing: [docs/security.md](docs/security.md)
- Linux VM manual OpenSSH SFTP demo: [docs/dev-linux-sftp-demo.md](docs/dev-linux-sftp-demo.md)

## Human-Judgment Guidelines

Only rules that static tools cannot decide belong here:

1. **Fix root causes, not guardrails**: Do not silence Clippy, SwiftLint, `check-swift-patterns.py`, `check-rust-boundaries.py`, or `check-comments.py` by relaxing configs or adding ad-hoc comments. When a non-doc comment is genuinely necessary, prefix it with `INVARIANT:`, `SECURITY:`, or `SAFETY:`, or link an issue (`#123`).
2. **Keep generated artifacts in sync**:
   - After adding/removing Swift files under `apps/macos/DockBridge`, run `cd apps/macos && xcodegen generate`.
   - After changing `crates/uniffi` exports, regenerate bindings with `./scripts/generate-uniffi.sh`.
   - After changing `ConnectionStatus`, `TransferStatus`, or `RemoteEditSession.State`, update `scripts/generate-state-charts.py` and run `python3 -B scripts/generate-state-charts.py`.
3. **Security boundaries**: Never weaken host-key verification, path-traversal checks, symlink handling, or credential redaction to make a test or demo pass.
