# Contributing to DockBridge

Thanks for contributing! This document covers setup, what to check before
opening a PR, and the conventions used in this repository.

## Project layout

- `crates/core` — Rust SFTP engine (builds on Linux and macOS)
- `crates/uniffi` — UniFFI bridge exposing core to Swift
- `crates/cli` — development CLI (`dockbridge`)
- `apps/macos` — Swift/SwiftUI macOS app (macOS + Xcode 16+ required)
- `scripts/` — build, packaging, and verification helpers
- `website/` — GitHub Pages download site

## Setup

### Rust

```sh
rustup toolchain install stable
rustup component add rustfmt clippy
cargo build --workspace
```

### macOS app

You need macOS with **Xcode 16+** and the XcodeGen version pinned by
`xcodegen_version` in `config/release.toml`.

```sh
./scripts/generate-uniffi.sh "" debug  # builds the Rust library and regenerates apps/macos/DockBridge/Generated
(cd apps/macos && xcodegen generate)  # regenerates DockBridge.xcodeproj
open apps/macos/DockBridge.xcodeproj
```

When the UniFFI surface changes (records, methods, error types), you **must**
regenerate bindings with `./scripts/generate-uniffi.sh` and commit the
generated Swift files.

`apps/macos/project.yml` is the source of truth for the Xcode project. After
changing project settings or adding/removing source files, regenerate and
commit `apps/macos/DockBridge.xcodeproj`.

## Checks required before a PR

Use the canonical verification entry points instead of reconstructing the
individual fmt, Clippy, and test commands:

```sh
cargo xtask verify quick
cargo xtask feature-map --check
python3 -B scripts/verify.py --fast
python3 -B scripts/verify.py --swift
```

When adding a Python verification script that runs Cargo against the shared
repository `target/` directory or another shared mutable resource, add its
filename to `PYTHON_TEST_SERIAL_SCRIPTS` in `scripts/verify.py`.

On macOS, also build and test the app:

```sh
(cd apps/macos && xcodebuild -scheme DockBridge -destination 'platform=macOS' build test)
```

If your change touches Rust internals or transfer behavior, also run
`./scripts/e2e-verify.sh` (requires Docker or a local OpenSSH SFTP server).

## Issue conventions

Issue titles use a category prefix:

- `Security:` — trust, keychain, host keys, supply chain
- `Bug:` — incorrect behavior
- `UI:` / `Accessibility:` / `i18n:` — app-facing changes
- `CI:` / `docs:` / `deps:` — pipeline / documentation / dependencies
- `Feature:` / `Perf:` / `Robustness:` — enhancements

Labels: `bug`, `enhancement`, `security`, `rust`, `github_actions`,
`documentation`, `macos`.

## PR conventions

- One PR per issue; reference the issue with `Closes #NNN`.
- Keep changes minimal and focused; avoid unrelated refactors.
- For `crates/*` changes, ensure `cargo xtask verify quick` passes.
- For `apps/macos` changes, note whether UniFFI bindings were regenerated and
  whether the change is testable on Linux (macOS-only code must at least parse).
- Update `CHANGELOG.md` under `[Unreleased]` for user-visible changes.
- Do not commit secrets, `.env.local`, or generated build artifacts.

## Release process (maintainers)

CI and release workflows read non-empty, single-line, unescaped double-quoted
strings in `[release]` through `bash scripts/release-config.sh <key>` (for example,
`bash scripts/release-config.sh cargo_cyclonedx_version`). Keep workflow
configuration reading changes in that helper and run
`python3 scripts/test-release-config.py`.
The release version comes from `[workspace.package].version` in `Cargo.toml`
(`bash scripts/release-config.sh --cargo-version`). The release workflow
requires the tag (without its `v` prefix) or manual dispatch version to match it.

1. Update `[workspace.package].version` in `Cargo.toml`, refresh `Cargo.lock`, and
   move `CHANGELOG.md` `[Unreleased]` to a dated section.
2. Tag `v<version>` and push; the release workflow builds DMG/CLI/SBOM and
   attaches them to a GitHub Release.
3. Verify the release page, the download site, and `gh attestation verify`
   output.
