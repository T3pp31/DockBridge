# DockBridge

<p align="center">
  <img src="docs/assets/thumbnail.png" alt="DockBridge" width="256">
</p>

DockBridge is an SFTP client inspired by WinSCP. It includes a macOS-native SwiftUI app and a cross-platform Rust/egui desktop app for Windows, Linux, and macOS.

SCP support may be considered after v1.0.

## Download

Pre-built releases are available on the [download site](https://t3pp31.github.io/DockBridge/) and [GitHub Releases](https://github.com/T3pp31/DockBridge/releases).

| Asset | Application | Platform |
|---|---|---|
| `DockBridge-<version>-macOS.dmg` | macOS-native SwiftUI app | macOS 15 Sequoia or later |
| `DockBridge-<version>-egui-macOS.zip` | Cross-platform Rust/egui app | macOS |
| `DockBridge-<version>-Windows.zip` | Cross-platform Rust/egui app | Windows |
| `DockBridge-<version>-Linux.tar.gz` | Cross-platform Rust/egui app | Linux |
| `dockbridge-<version>-macOS` | Hardened CLI | macOS |

- For release security policy and verification prerequisites, see [release security policy](docs/security.md#code-signing-and-distribution).
- For a screenshot-based Japanese macOS installation walkthrough, see the [macOSインストールガイド](https://t3pp31.github.io/DockBridge/install-guide-ja.html).

### Verify a download

Download the DMG and its matching `.dmg.sha256` file from the **same GitHub Release** into the same directory. In that directory, replace `X.Y.Z` below with the downloaded version (without the leading `v`). macOS includes `shasum`, so the basic check does not require GitHub CLI or other additional software:

```bash
VERSION="X.Y.Z"
shasum -a 256 -c "DockBridge-${VERSION}-macOS.dmg.sha256"
```

The checksum must report `OK` before you open the DMG. If the check fails, stop; do not bypass Gatekeeper to work around a verification failure. For higher-assurance provenance verification, technical users can additionally run `gh attestation verify`, but GitHub CLI is not required for the basic installation flow.

Every release asset has a matching `<asset name>.sha256` checksum. Verify the Windows, Linux, or egui macOS archive with the same policy before extraction, using `shasum -a 256 -c` where available or an equivalent SHA-256 comparison on Windows.

The egui client only offers an in-app download when its build includes a pinned release key and the release has a matching signature sidecar. Until that key is provisioned, use the release page and verify the build provenance for higher assurance. See [egui update signing](docs/security.md#cross-platform-egui-update-signing).

If macOS blocks the DMG or first launch after checksum verification succeeds, follow the first-launch approval steps and macOS 26 installation policy in the release security policy. Never use `xattr` or remove quarantine attributes. Terminal may be used only for the documented quarantine-preserving installation workflow, never to bypass explicit launch approval.

SHA-256 checks file integrity against the published checksum. Because the checksum and binary are published together, it does not independently prove publisher identity; optional GitHub attestation checks build provenance for this repository. See [release security policy](docs/security.md#code-signing-and-distribution) for the complete policy and [supply chain provenance](docs/security.md#supply-chain-provenance-attestation) for CLI and SBOM verification examples.

## Requirements

- Rust stable toolchain
- For the macOS-native app: macOS 15 Sequoia or later and Xcode 16+
- For the cross-platform Rust/egui app: Windows, Linux, or macOS; on Linux a Secret Service provider such as GNOME Keyring or KWallet is required to store encrypted profile credentials

## Build

```bash
# Rust workspace
cargo build --release

# CLI (development)
cargo run -p dockbridge-cli -- list --help

# Cross-platform Rust/egui GUI (development)
cargo run -p dockbridge-gui
```

The egui GUI uses the same Rust SSH/SFTP core as the macOS app and stores profile data encrypted with a master key in the operating-system credential store (Windows Credential Manager, Linux Secret Service, or macOS Keychain). See [docs/cross-platform-gui.md](docs/cross-platform-gui.md) for platform-specific setup and verification notes.

### CLI password authentication

Prefer `--password-stdin` for scripts, CI, and production. The password is not stored in argv, shell history, or `ps` output:

```bash
printf '%s\n' "$PASSWORD" | cargo run -q -p dockbridge-cli -- list \
  --host 127.0.0.1 --user demo --password-stdin --path upload
```

### CLI private-key authentication

For servers that only allow key authentication (`PasswordAuthentication no`), use `--identity` (short `-i`). `~` in the path is expanded to the home directory:

```bash
cargo run -q -p dockbridge-cli -- list \
  --host 127.0.0.1 --user demo --identity ~/.ssh/id_ed25519 --path upload
```

Encrypted keys are unlocked with `--passphrase-stdin` (which reads from stdin exactly like `--password-stdin` and reuses the same zeroize-on-drop handling):

```bash
printf '%s\n' "$KEY_PASSPHRASE" | cargo run -q -p dockbridge-cli -- list \
  --host 127.0.0.1 --user demo --identity ~/.ssh/id_ed25519 --passphrase-stdin
```

`--identity` is mutually exclusive with `--password-stdin`. Keys whose algorithm is outside the supported set (ed25519, ec/ecdsa, rsa) are rejected with a clear error before any connection is attempted.

**Development builds** (`cargo build` / `cargo run` without extra features) include `--password` for local testing. Passwords on the command line may appear in shell history and process listings (CWE-214), so use `--password-stdin` in CI and production. Builds that retain `--password` print a warning when it is used in CI or in a local `--release` build, unless `DOCKBRIDGE_SUPPRESS_PASSWORD_WARNING` is enabled.

**Release builds** (`.github/workflows/release.yml`) compile the CLI with `--features disable-cli-password`, which removes `--password` at compile time. Release artifacts accept only `--password-stdin`. To reproduce a release build locally:

```bash
cargo build -p dockbridge-cli --release --features disable-cli-password
```

See [docs/security.md](docs/security.md#cli-password-authentication) for the full distribution policy.

### Host key verification

`--host-key-policy` controls how unknown or changed host keys are handled (default `ask`):

- `ask` — prompt on `/dev/tty` (never stdin); falls back to `strict` when no controlling terminal is available
- `accept-new` — trust unknown host keys automatically; still rejects changed keys (use for first connection in scripts/CI)
- `strict` — only trust keys already present in the known-hosts store

Because prompts are read from `/dev/tty`, `--password-stdin` / `--passphrase-stdin` exclusively own stdin:

```bash
# First-time connection, non-interactive: trust the new host key automatically
printf '%s\n' "$PASSWORD" | cargo run -q -p dockbridge-cli -- list \
  --host 127.0.0.1 --user demo --password-stdin --host-key-policy accept-new
```

### Exit codes

The CLI exits with distinct codes so scripts can branch on the failure category (documented in `dockbridge --help`):

| Exit | Meaning                |
|------|------------------------|
| 0    | success                |
| 1    | other error            |
| 2    | usage or configuration |
| 3    | host key verification  |
| 4    | authentication        |
| 5    | transfer failed       |
| 6    | transfer cancelled    |

### Machine-readable output

`list --output json` emits an array of `{"kind":"file|dir","size":...,"path":"...","modified_at":...}` objects (tab-separated text is the default). `modified_at` is a Unix timestamp (`null` when the server reported no modification time) — consumers must handle `null`. This format is safe for file names containing tabs or newlines:

```bash
cargo run -q -p dockbridge-cli -- list \
  --host 127.0.0.1 --user demo --password-stdin --output json
```

### Subcommands

`list`, `upload`, `download`, `delete`, `rename`, `mkdir`, and `pwd` are available. `upload`/`download` accept `--recursive` to transfer a whole directory tree (`enqueue_upload_entry` / `enqueue_download_entry`):

```bash
cargo run -q -p dockbridge-cli -- upload \
  --host 127.0.0.1 --user demo --password-stdin \
  --local ./dist --remote /upload/dist --recursive

cargo run -q -p dockbridge-cli -- mkdir \
  --host 127.0.0.1 --user demo --password-stdin --remote /upload/new

cargo run -q -p dockbridge-cli -- pwd \
  --host 127.0.0.1 --user demo --password-stdin
```

### macOS app (Rust + UniFFI)

```bash
# Rust static lib + Swift bindings for Xcode's Debug configuration
./scripts/generate-uniffi.sh "" debug
```

Open `apps/macos/DockBridge.xcodeproj` in Xcode to build the macOS app.
The project is generated from `apps/macos/project.yml`; use the XcodeGen
version pinned in `config/release.toml` and run `(cd apps/macos && xcodegen
generate)` after project or source-tree changes.

Xcode does **not** run Cargo. Its sandboxed **preBuild** phase only verifies that the static library and generated bindings for the active `RUST_PROFILE` already exist and are newer than the Rust inputs. If they are missing or stale, regenerate them outside Xcode with `./scripts/generate-uniffi.sh "" debug` (or `release` for a Release build). The app links `target/$(RUST_PROFILE)/libdockbridge_uniffi.a` with `-force_load`.

#### After changing Rust or UniFFI (`crates/core`, `crates/uniffi`)

1. From the repository root, rebuild the static library and regenerate Swift bindings:

   ```bash
   ./scripts/generate-uniffi.sh "" debug
   ```

2. If you changed the UniFFI surface (new or renamed functions, types, or errors), commit the updated `apps/macos/DockBridge/Generated/DockBridgeUniffi.swift`. CI verifies that this file matches the generated output.

3. Build or run the app in Xcode (Cmd+B / Cmd+R). The preBuild verification fails with regeneration instructions if the artifacts are missing or stale.

See `apps/macos/README.md` for app-specific details.

#### Troubleshooting (macOS app)

**Linker error: `Undefined symbol: _uniffi_dockbridge_uniffi_fn_...`**

The Swift bindings and the static library are out of sync. Rebuild from the repository root:

```bash
./scripts/generate-uniffi.sh "" debug
```

Then clean the Xcode build folder (Product → Clean Build Folder) and rebuild. If you changed the UniFFI API, commit the regenerated `DockBridgeUniffi.swift`.

**UniFFI checksum mismatch at runtime**

Swift bindings were generated from a different library than the one linked into the app. Run the generation command above, ensure `target/debug/libdockbridge_uniffi.a` (or `target/release/libdockbridge_uniffi.a` for a Release build) is fresh, clean the Xcode build folder, and rebuild.

## Project layout

```text
crates/core/         Rust SFTP core
crates/uniffi/       UniFFI bridge
crates/cli/          Development CLI
apps/macos/          SwiftUI macOS app
config/              CLI default configuration
docs/                Product / architecture / security docs
scripts/             Build, packaging, and verification helpers (e2e-verify.sh, verify-*.sh)
website/             GitHub Pages download site
.cargo/              audit.toml (cargo-audit ignore policy)
.github/             Workflows, issue/PR templates, CODEOWNERS, Dependabot configuration
rust-toolchain.toml  Rust toolchain version and components
SECURITY.md          Security policy and vulnerability reporting
CONTRIBUTING.md      Contribution guide
```

## License

MIT
