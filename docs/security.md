# DockBridge Security

## v0.1 minimum security baseline

- First-connection host key fingerprint display (SHA256)
- User accept/reject for unknown host keys
- Trusted keys stored in DockBridge `known_hosts.json` (written `0600`; on Unix, load rejects files that are not owner-only `0600`/`0400`, owned by the current user, or accessed through a symlink)
- Hostname/IP aliases: matching keys are trusted only for exact host/port or stored aliases (including imported OpenSSH comma-separated hosts). A different hostname is never trusted solely because it presents the same key and port; explicit user acceptance records that host as an alias (see [Host key trust policy](#host-key-trust-policy)).
- OpenSSH `known_hosts` import/export helpers on `KnownHostsManager`
- Automatic merge with OpenSSH `known_hosts` on connect (configurable; see macOS Settings)
- Hashed host entry (`|1|...`) import and matching
- `@revoked` entries reject matching keys; `@cert-authority` entries are imported but not used for host trust because CA validation is not implemented. Host certificate authentication is not supported, certificate algorithms are not advertised, and a received host certificate is rejected fail-closed rather than trusted as its embedded raw key
- Host key mismatch prompts with previous and new SHA256 fingerprints (explicit accept required)
- Passwords and key passphrases stored in Keychain only
- Private key files require a security-scoped bookmark (selected via Browse…); plaintext path-only references are not used for connections
- No passwords, keys, or passphrases in logs
- Rust secrets use `Debug` redaction and `zeroize` where applicable
- CLI `--password-stdin` read buffers use `Zeroizing<String>` so stdin input is zeroized on drop
- UniFFI credentials use a `SecretCredential` custom type that zeroizes on drop after lift
- Swift clears password/passphrase and `ConnectionProfileRecord` credentials after connect
- Mandatory confirmation before remote deletion in the macOS app (cannot be disabled; legacy `confirmBeforeDelete` settings are ignored). Local Move to Trash remains recoverable and unchanged.
- Warning when connecting as root
- **FileVault (or equivalent full-disk encryption) recommended** on the boot volume — see [Connection profiles](#connection-profiles-profilesjson)

## Home directory resolution

Tilde paths and default security-file locations resolve the home directory with
the platform-standard `dirs` API. On Unix and macOS, an explicit non-empty
`HOME` takes precedence; if it is unset or empty, the real user's home is
resolved from the system database. On Windows, the user profile known folder
is used. DockBridge only accepts an absolute home path and does not honor a
relative or empty value. When no absolute home can be resolved, a path starting
with `~` is rejected with a configuration error instead of being treated as a
literal directory under the current working directory (issue #745).

## CLI password authentication

Password-based CLI connections support two mechanisms:

| Flag | Use case | Risk |
|------|----------|------|
| `--password-stdin` | Scripts, CI, production | **Recommended**; password is not visible in argv or `ps` |
| `--password` | Local development and testing only | Visible in argv, shell history, and process listings ([CWE-214](https://cwe.mitre.org/data/definitions/214.html)) |

### Distribution policy

| Build | `--password` | How to build |
|-------|--------------|--------------|
| Development (default) | Available | `cargo build -p dockbridge-cli` or `cargo run -p dockbridge-cli` |
| Release / production | Removed at compile time | `cargo build -p dockbridge-cli --release --features disable-cli-password` |

The GitHub Release workflow (`.github/workflows/release.yml`) builds the CLI with `disable-cli-password` by default and publishes a universal macOS binary alongside the app DMG. Development builds keep `--password` for local testing; the feature flag is opt-in hardening, not opt-out.

CI (`.github/workflows/ci.yml`) verifies that the hardened configuration compiles on every pull request while the default workspace build remains suitable for development.

This removes `--password` from release artifacts so operators cannot accidentally pass secrets on the command line. Use `--password-stdin` exclusively in scripts, CI, and automation.

Example (recommended):

```bash
printf '%s\n' "$PASSWORD" | dockbridge list \
  --host example.com --user demo --password-stdin --path .
```

When `CI=true` or in release builds, the CLI prints a warning if `--password` is used. Set `DOCKBRIDGE_SUPPRESS_PASSWORD_WARNING=1` only when you accept the risk (for example, a one-off local test in CI).

## SSH transport algorithm policy

DockBridge pins the SSH transport algorithms it offers at `crates/core/src/ssh/algorithm_policy.rs`. Servers only negotiate algorithms on this allow-list; SHA-1 KEX/MAC, CBC ciphers, and legacy `ssh-rsa` host keys are excluded.

| Category | Allowed (preferred order) |
|----------|---------------------------|
| KEX | `mlkem768x25519-sha256` (post-quantum hybrid, preferred), `curve25519-sha256`, `curve25519-sha256@libssh.org`, `diffie-hellman-group16-sha512`, `diffie-hellman-group14-sha256` |
| Protocol extensions | `ext-info-c`, `kex-strict-c-v00@openssh.com` |
| Server host keys | `ssh-ed25519`, `ecdsa-sha2-nistp256/384/521`, `rsa-sha2-512`, `rsa-sha2-256` (no legacy `ssh-rsa`) |
| Cipher | `chacha20-poly1305@openssh.com`, `aes256-gcm@openssh.com`, `aes256-ctr`, `aes192-ctr`, `aes128-ctr` |
| MAC | `hmac-sha2-512-etm@openssh.com`, `hmac-sha2-256-etm@openssh.com`, `hmac-sha2-512`, `hmac-sha2-256` |
| Compression | none |

The post-quantum hybrid `mlkem768x25519-sha256` is offered first so servers running OpenSSH 9.9+ (and 10.x defaults) gain harvest-now-decrypt-later resistance for the SFTP payload.

## Host key trust policy

Rust core settings in `config/default.toml` (and UniFFI `AppConfigRecord`):

| Setting | Default | Effect |
|---------|---------|--------|
| `known_hosts_strict_mode` | legacy | Accepted for configuration compatibility but ignored. Fingerprint-only alias fallback across hostnames has been removed; trust always requires an exact host/port, stored alias, or matching hashed OpenSSH entry. |
| `fail_connect_on_openssh_merge_error` | `true` | When `true`, aborts the connection if merging OpenSSH `known_hosts` fails. Set to `false` to log merge failures and continue connecting. |

## Connection profiles (`profiles.json`)

### Storage location and format

Connection profiles are stored at:

`~/Library/Application Support/DockBridge/profiles.json`

The file is written with owner-only permissions (`0600`) on every save and load. Passwords and private-key passphrases are **not** stored in this file; they live in the macOS Keychain only.

Profile metadata is stored as an **AES-GCM encrypted envelope**. A 256-bit master key is generated on first save and kept in Keychain (`encryption-key.profiles.master-key` under service `com.dockbridge`). The on-disk JSON contains only:

| Field | Contents |
|-------|----------|
| `format` | Envelope version (`dockbridge-profiles-v1`) |
| `payload` | Base64-encoded AES-GCM ciphertext (nonce + ciphertext + tag) |

Plaintext hostnames, usernames, bookmarks, and other metadata never appear in `profiles.json`.

Fields encrypted inside the payload include:

| Field | Sensitivity |
|-------|-------------|
| `name`, `host`, `port`, `username` | Infrastructure mapping |
| `authType` | Reveals authentication method per host |
| `privateKeyBookmark` | Security-scoped bookmark for sandboxed key access |
| `lastConnectedAt` | Usage metadata |

`privateKeyPath` is **not persisted**. It is resolved from `privateKeyBookmark` at runtime for UI display and connections.

### Residual risk

Application-layer encryption reduces exposure from same-user disk reads, backups of `profiles.json`, and casual forensic inspection. Residual risks include:

- Same-user malware with Keychain access can decrypt profiles while the Mac is unlocked
- Loss or corruption of the Keychain master key makes the encrypted file unreadable
- Physical access to an unlocked Mac

Relevant classifications:

- [OWASP A02: Cryptographic Failures](https://owasp.org/Top10/A02_2021-Cryptographic_Failures/)
- [CWE-311: Missing Encryption of Sensitive Data](https://cwe.mitre.org/data/definitions/311.html)

Severity in DockBridge’s threat model: **Low to Medium**, depending on deployment; encryption materially reduces metadata leakage compared to plaintext JSON.

### Mitigations

- **AES-GCM envelope encryption** — profile metadata is not stored in plaintext JSON.
- **Keychain master key** — encryption key never written to `profiles.json`.
- **File permissions (`0600`)** — only the owning user can read or write `profiles.json`.
- **App Sandbox** — the app cannot read arbitrary paths; private keys require explicit user selection.
- **Keychain for secrets** — passwords and passphrases never appear in `profiles.json` or logs.
- **No secret material in logs** — connection logs must not echo credentials or key contents.

`0600` and encryption protect against other OS users and unprivileged processes. They do **not** fully protect against:

- Malware running as the same user with Keychain access
- Physical access to an unlocked Mac
- Disk images or backups copied while the volume is decrypted (Keychain items may still be protected separately)

### FileVault recommendation

**FileVault (or equivalent full-disk encryption) is strongly recommended** on any Mac that stores production connection profiles. DockBridge uses application-layer encryption for profile metadata, but Keychain items and referenced private key files still benefit from OS-level encryption at rest when the machine is powered off or the volume is locked.

Without full-disk encryption, `0600`, App Sandbox, and profile encryption reduce casual exposure but do not prevent offline disk extraction of non-Keychain artifacts. Enable FileVault before saving production profiles in shared, travel, or compliance-sensitive environments.

### Migration from legacy plaintext JSON

DockBridge automatically upgrades legacy plaintext `profiles.json` files (pre-v0.2 format: a JSON array of profiles) on first load:

1. Read and decode the legacy array.
2. Strip `privateKeyPath` from the persisted payload.
3. Re-encrypt and atomically rewrite `profiles.json`.
4. Remove app-created plaintext migration backups once the encrypted store is readable, including backups left by older versions. Cleanup is limited to regular files with the timestamped `profiles.json.bak-<ISO8601 stamp>` shape generated by older releases and is best-effort: a cleanup failure is logged but does not make readable profiles unavailable.
5. Leave Keychain credentials unchanged.

Operators who back up profiles must back up **both** `profiles.json` and the DockBridge Keychain items (master key and per-profile credentials). DockBridge does not keep plaintext migration backups because they would bypass this encryption model. Store manual backups outside the DockBridge Application Support directory (or do not use the app-generated timestamped `profiles.json.bak-*` naming form) so cleanup cannot remove them.

### Corrupt store recovery

If decryption fails (missing master key, truncated file, or tampered ciphertext), DockBridge surfaces a corrupt-store error. Recovery options:

1. Restore `profiles.json` **and** matching Keychain items from backup.
2. Delete `~/Library/Application Support/DockBridge/profiles.json`, remove stale DockBridge Keychain entries, and recreate connections in the app.

Do not edit the encrypted envelope manually.

### Legacy note (pre-v0.2 plaintext format)

Earlier versions stored profile metadata as plaintext JSON with `0600` permissions and relied primarily on FileVault for confidentiality at rest. That format is migrated automatically; see above.

### OpenSSH known_hosts merge (macOS Sandbox)

The macOS app runs in App Sandbox and cannot read `~/.ssh/known_hosts` without explicit user consent. To merge OpenSSH trust on connect:

1. Enable **Merge OpenSSH known_hosts on connect** in Settings.
2. Use **Choose…** to select your `known_hosts` file (security-scoped bookmark is saved).
3. If no file is selected, merge is skipped and connections continue. If a selected file is unreadable or invalid, it is treated as a merge failure and the connection is aborted by default (`fail_connect_on_openssh_merge_error = false` continues with a logged warning).

The CLI and non-sandboxed environments use `openssh_known_hosts_path` from `config/default.toml` (default: `~/.ssh/known_hosts`).

On Unix, DockBridge `known_hosts.json` must be owned by the effective user, must not be a symbolic link, and must have permissions `0600` or `0400` when loaded. Files with looser permissions are rejected so a tampered trust anchor cannot be trusted silently. Repair with `chmod 600` on the DockBridge store file.

When merging OpenSSH `known_hosts` on connect, the external file must be owned by the effective user, must not be a symbolic link, and must not be writable by group or others (standard `0644` is accepted). Files with group/other write bits (for example `0664` or `0666`) are rejected at import.

### Known hosts exact matching

DockBridge trusts host keys only when the connecting host/port matches a stored entry, a stored alias, or a hashed OpenSSH entry. Fingerprint-only alias trust (same key and port on a different hostname) is not performed: an unknown host must be confirmed by the user even when it presents a key already trusted elsewhere. After explicit acceptance, the host is stored as an alias for future exact matches. The legacy `known_hosts_strict_mode` key remains accepted for configuration compatibility but no longer changes trust decisions.

When an imported plain line replaces a revoked key, DockBridge applies that replacement only for a line naming exactly that one host. Comma-separated replacement lines are left unchanged so automatic import never changes trust for their aliases.

Imported `@revoked` rows retain their original positive and negated wildcard patterns as independent OpenSSH lines. An exception on one row never cancels a broader revocation row for the same key. Matching follows OpenSSH's lookup form: unqualified patterns are compared with `host` on the default port and with `[host]:port` on non-default ports, so `@revoked *` also covers non-standard ports while domain suffix patterns remain subject to OpenSSH's port syntax.

### OpenSSH merge failure handling

By default, a failed OpenSSH `known_hosts` merge aborts the connection (`fail_connect_on_openssh_merge_error = true`). Set `fail_connect_on_openssh_merge_error = false` to log merge failures and continue connecting.

### Hashed host entries and SHA-1

OpenSSH hashed host lines (`|1|salt|hash`) use **SHA-1** to derive the stored hostname hash. DockBridge implements the same algorithm when importing and matching hashed entries in `KnownHostsManager` (see `openssh_hostname_hash` in `crates/core/src/security/known_hosts.rs`).

This SHA-1 usage is **OpenSSH specification–compliant**, not a general-purpose integrity choice. DockBridge does not use SHA-1 for host-key fingerprints shown to users (those use SHA-256) or for SSH transport cryptography. Hashed-entry matching must remain SHA-1–compatible to interoperate with standard `known_hosts` files.

## macOS App Sandbox

DockBridge is designed to run with App Sandbox enabled for defense in depth and a reduced attack surface when it is code-signed with its entitlements. Current unsigned public release builds cannot enforce those entitlements; signed development, test, and future notarized builds can. An SFTP client does not need full filesystem access; user-selected paths and security-scoped bookmarks are sufficient for browsing, transfers, and private-key references. The app accesses only folders and keys explicitly chosen by the user.

## SFTP transfer safety

Uploads and downloads write to temporary partial files before renaming to the final destination:

| Stage | Local partial | Remote partial |
|-------|---------------|----------------|
| Create | `create_new(true)` + `O_NOFOLLOW` (Unix) | `CREATE \| EXCLUDE \| WRITE` |
| Name | `.dockbridge-<32-hex>.partial` (cryptographic random) | same pattern in destination directory |
| Cancel / failure | partial file removed; destination untouched | partial file removed; destination untouched (final rename failure or unsupported overwrite keeps the completed partial for recovery) |
| Success | rename partial → final | rename partial → final; `Replace` atomically overwrites an existing destination via `posix-rename@openssh.com` (without it, fail and preserve both destination and partial; an absent destination can still use plain rename) |

`TransferOverwritePolicy` controls final-destination behavior:

| Policy | Behavior |
|--------|----------|
| `Replace` (default) | Replace an existing destination after the transfer completes successfully. Remote uploads rely on `posix-rename@openssh.com`; when a server lacks it, no delete-then-rename fallback is issued, so an existing destination is preserved and the transferred partial is kept for recovery. |
| `FailIfExists` | Fail without modifying the destination when it already exists. |

Local finalize rejects symlink destinations without following them. Partial files are never opened through symlinks on Unix.

macOS hard-quarantines files that the sandboxed app writes inside its own container and denies attempts by the app to remove that quarantine there. User-facing downloads therefore must be written below a folder explicitly selected through `NSOpenPanel` and restored through a security-scoped bookmark. DockBridge prompts for such a folder before a browser-initiated download when the current destination is outside the active user-selected scope. In those user-selected locations, the user-selected read-write and executable-file entitlements permit downloads to be written without the sandbox hard-quarantining them; DockBridge does not strip quarantine attributes from downloaded files. This means executable files explicitly downloaded by the user do not receive Gatekeeper's first-open quarantine warning in a sandboxed build, a deliberate tradeoff because otherwise even plain documents are unusable. The entitlement is limited to user-selected paths and cannot be used for container-local writes. This policy applies only to files downloaded through SFTP. It does not weaken the release-DMG quarantine policy below.

External remote-edit temporary files use the same user-selected security scope, below a hidden `.DockBridge-open` directory rather than the visible download destination. If no active user-selected scope exists, DockBridge requests one before the temporary download and does not start the transfer when the selection is cancelled. This keeps transient editor files outside the hard-quarantined container without placing them directly in the user-visible download list. The temporary root is refused when it is a symbolic link or non-directory, and access retained independently for active edit sessions is released when no session needs it or when the view model is torn down.

Interactive remote directory listings are bounded at 100,000 raw entries and 16 MiB of retained filename/user/group metadata before DockBridge converts them into UI/CLI results. Recursive upload and download walks additionally enforce the configured tree-wide file-count, depth, and byte limits. A malicious SFTP server therefore cannot force unbounded memory growth by streaming an endless sequence of `READDIR` batches or repeated oversized entry metadata; exceeding either listing bound closes the remote directory handle and returns a typed listing-limit error instead of partial results.

### Entitlements

- `com.apple.security.app-sandbox` — confines the app to its container and granted capabilities
- `com.apple.security.network.client` — outbound TCP for SSH/SFTP connections
- `com.apple.security.files.user-selected.read-write` — read/write access to paths chosen via open panel or drag-and-drop
- `com.apple.security.files.user-selected.executable` — write executable files to user-selected paths without the sandbox hard-quarantining them
- `com.apple.security.files.bookmarks.app-scope` — persist user-selected paths across launches
- `keychain-access-groups` (`$(AppIdentifierPrefix)com.dockbridge.app`) — Keychain access under Sandbox

Entitlements not granted include `network.server`, `temporary-exception.files.absolute-path.*`, and broad folder access such as `downloads.read-write`.

### Code signing and distribution

This section is the single source of truth for release signing and distribution policy.
The pipeline requirements below do not establish the signing or notarization status
of already-published downloads. Check the specific release and artifact rather than
assuming that all public DMGs have the same status.

**Current public releases are unsigned and are not notarized.** DockBridge does not
currently use a paid Apple Developer Program membership, so the release workflow
cannot use Developer ID signing or Apple Notarization. This is a deliberate
distribution limitation, not a successful Apple identity verification. macOS may
still warn or block first launch even after the GitHub verification checks below
succeed.

The packaging workflow applies a self-contained ad-hoc signature (`codesign --sign -`)
so users and release automation can validate bundle integrity with
`codesign --verify --deep --strict`. In this policy, "unsigned" still means no
Developer ID identity, no Apple secure timestamp, no notarization, and no Gatekeeper
approval; the ad-hoc signature is not proof of publisher authenticity. The
intermediate `PACKAGE_APP_ONLY` archive remains unsigned because it is repackaged by
the clean release runner; the final DMG app bundle is the artifact that receives the
ad-hoc signature. If a prebuilt app already has a valid signature, packaging preserves
it instead of replacing it.

Current release verification policy:

- Verify the published SHA-256 checksum before opening a DMG. The checksum detects corruption and binds the downloaded bytes to the digest published for that release, but it does not independently prove publisher identity when the checksum and binary are served from the same release page.
- For higher-assurance environments, additionally verify the GitHub build-provenance attestation with `gh attestation verify`. This binds the artifact digest to the DockBridge repository's release workflow. It is the strongest release verification available for unsigned builds, but it is not an Apple code-signature or notarization check. GitHub CLI and GitHub authentication are required for this optional check, so it is not part of the basic non-technical installation flow.
- Open the app only after checksum verification succeeds. On macOS 15, approval of an unsigned app requires an explicit user action in System Settings → Privacy & Security → Open Anyway after the first launch attempt. On macOS 26, the downloaded DMG itself may be rejected as damaged before it can be mounted, with no Open Anyway action for the disk image. In that case, use only the documented quarantine-preserving installation workflow in the [macOS installation guide](https://t3pp31.github.io/DockBridge/install-guide-ja.html): checksum retrieval and verification, read-only DMG mount, app copy, existing-app backup, and launch. Do not use `xattr`, remove quarantine attributes, disable Gatekeeper, or use Terminal commands that bypass explicit Open Anyway approval.
- If checksum verification is missing or fails, delete the download and do not open or approve it. When the optional attestation check is used, a missing or failed attestation is also not a successful verification.

**In-app update installation** (`Download update` in the app) remains disabled for
unsigned releases. The native Swift app requires both a pinned Developer ID
signature and notarization before the dialog can offer in-app installation;
partial policies are rejected during config generation. The unsigned update
dialog opens the GitHub release page instead so the
user can verify the checksum and provenance explicitly before installing. This is a
conservative boundary: when Apple signing verification is disabled,
`ReleaseCodeSignatureVerifier` can check `CFBundleIdentifier`, but a matching bundle
ID is not proof of authenticity because an attacker-controlled unsigned bundle can
copy it. The runtime policy is generated from `config/release.toml` into
`apps/macos/DockBridge/Generated/AppUpdateReleaseConfig.swift` by
`scripts/generate-app-update-config.sh` (verified in CI and pre-release gates).

#### Optional future signed-release path

The signing helper script and packaging gates are retained but inactive; the
workflow-side signing steps were removed for unsigned releases. Re-enabling signing
requires a paid Apple Developer Program membership, a product decision to require
signed updates, and these credentials in a protected release environment:

| Secret | Purpose |
|--------|---------|
| `APPLE_CERTIFICATE_BASE64` | Developer ID Application `.p12` (Base64-encoded) |
| `APPLE_CERTIFICATE_PASSWORD` | Password for the `.p12` file |
| `APPLE_ID` | Apple ID used for notarization |
| `APPLE_APP_SPECIFIC_PASSWORD` | App-specific password for `notarytool` |
| `APPLE_TEAM_ID` | Apple Developer Team ID |

A future signed-release policy must also set `require_signed_updates` and
`require_notarized_updates` to `true` in `config/release.toml`, configure the
expected team ID and certificate fingerprint, regenerate the app-update config, and
update this policy before publishing. Signed packaging rejects incomplete pins,
stale generated config, and `SKIP_NOTARIZATION`; it also verifies the signed
app against the configured team and leaf certificate before packaging.
Operators must restore the signing steps in
`.github/workflows/release.yml` (temporary keychain creation and certificate import,
`set-key-partition-list`, `notarytool` credential storage, cleanup, and invocation of
the signing helper) and update the release gating tests that currently require
unsigned packaging. With `SIGN_AND_NOTARIZE=true`,
`scripts/package-macos-release.sh` rejects signing-enabled packaging unless both
update requirements are enabled, and `scripts/sign-and-notarize-macos.sh`:

1. Signs the Release `.app` with a Developer ID Application certificate. The signature includes a **secure timestamp** (`--timestamp`) and Hardened Runtime (`--options runtime`). `--deep` is **not** used (deprecated by Apple); if nested code (frameworks / XPC helpers) is added later, it must be signed from the inside out.
2. Submits the build to Apple's Notary Service (`notarytool submit --wait`).
3. Staples the notarization ticket to the app bundle (`stapler staple`).
4. Verifies Gatekeeper acceptance (`spctl -a -vv -t execute`).
5. When `DMG_PATH` is provided, **also signs the DMG** (`codesign --timestamp`), notarizes and staples it, and validates it with `spctl -a -vv -t open` so the mounted image is accepted by Gatekeeper.

The packaging script currently invokes this helper for the `.app` before creating
the DMG; it does not pass `DMG_PATH` for a separate DMG signing/notarization step.
A signed app bundle and a signed DMG are distinct guarantees. The native Swift
update verifier checks the app in the mounted image; this does not authenticate
the DMG container before it is mounted.

Local unsigned builds for development and public packaging:

```bash
SIGN_AND_NOTARIZE=false ./scripts/package-macos-release.sh
```

Do not remove Gatekeeper quarantine on public release DMGs. The dev-only helper
`scripts/dev-install-unsigned.command` removes quarantine attributes and must not
be shipped in release DMGs.

### Cross-platform egui update signing

The egui client saves an update archive only after checking an Ed25519 signature
with the public key compiled into the client and matching the archive's SHA-256
against the authenticated checksum. The signed checksum contains the exact
archive filename (including version and platform). Missing sidecars, an invalid
signature, a filename mismatch, or a digest mismatch are errors, not permission
to fall back to an unsigned download. An empty pin disables the in-app download
button; the GitHub release page remains available for manual verification.

The repository deliberately ships without a provisioned egui release key. Before
enabling in-app downloads:

1. Generate a dedicated Ed25519 release key using OpenSSL 3 in a trusted operator
   environment. Keep a protected offline backup and pin the raw 32-byte public
   key as 64 hex characters in `config/egui-update-public-key.hex` (not PEM or
   the full DER public-key blob). Verify the pin out-of-band and review it like
   release code. Do not commit the private key.
2. Configure the `egui-update-signing` GitHub environment with required reviewers,
   independent approvals, and deployment branch/tag restrictions permitting only
   protected release refs. Store the matching private key PEM as the environment
   secret `EGUI_UPDATE_SIGNING_KEY_PEM`. Do not paste key material into issue/PR
   text or workflow inputs. Missing or mismatched credentials with a configured
   pin fail the release. The signing job does not build binaries or have release
   write or OIDC permissions.
3. Verify the first staged release publishes a raw 64-byte `.sha256.sig` beside
   each egui archive and its LF-terminated `.sha256`. Install the first client
   containing the reviewed pin through a trusted manual release. Older clients
   do not gain signature verification retroactively.

These signatures do not grant Apple Developer ID signing, notarization or
Gatekeeper acceptance. They cannot protect a compromised signing key, signing
runner, or reviewed release build process, and do not authenticate release
notes or guarantee freshness. The client rejects versions that are not newer
than the running app, but GitHub can withhold updates or serve an older signed
release that is still newer than the installed version. Rotation requires a
trusted client build containing the new pin; after suspected key compromise,
disable the old key and distribute the new client via a trusted manual channel.

## Dependency vulnerability management

### Automated scanning

- **CI (`cargo audit`)**: Every push to `main` and every pull request runs `rustsec/audit-check` against `Cargo.lock`. The job fails when a new advisory is reported.
- **CI (`cargo deny`)**: A read-only supply-chain job runs `cargo deny check licenses sources` with `deny.toml` across all Cargo features. Licenses must be in the explicit allowlist, crates.io is the only allowed registry, and unknown git/registry sources are denied. The cargo-deny version and Linux x86_64 archive SHA-256 are pinned in `config/release.toml`; CI downloads the upstream prebuilt archive and verifies the checksum before use.
- **Scheduled audit**: `.github/workflows/security-audit.yml` runs `cargo audit` daily (03:00 UTC) and on `workflow_dispatch`, so newly published RustSec advisories are detected even when the repository has no recent commits. It also enforces that every entry in `.cargo/audit.toml` carries an `# expires: YYYY-MM-DD` comment and fails once an expiry passes (forcing a re-review).
- **Dependabot**: Weekly pull requests for `cargo` and `github-actions` dependency updates (see `.github/dependabot.yml`).

### Dependency build scripts (user script sandboxing)

`ENABLE_USER_SCRIPT_SANDBOXING` is enabled in `apps/macos/project.yml`. Xcode
never invokes Cargo: its preBuild phase is a read-only check that runs
`scripts/check-uniffi-artifacts.py` and fails with regeneration instructions
when `target/<profile>/libdockbridge_uniffi.a` or the generated UniFFI bindings
are missing or older than the Rust inputs. Developers run
`./scripts/generate-uniffi.sh "" debug` (or `release`) explicitly outside
Xcode, so dependency `build.rs` code cannot execute as an unsandboxed Xcode
script phase (issue #1227).

Cargo dependency build scripts remain code execution by design whenever a
developer or CI job explicitly builds Rust. DockBridge limits that exposure as
follows:

- Dependency updates arrive through Dependabot pull requests and are reviewed
  as code before merge; `Cargo.lock` pins the exact versions that run.
- The release workflow splits compilation and packaging into separate jobs on
  separate runners: the `build` job compiles the CLI, both
  `libdockbridge_uniffi.a` targets, `uniffi-bindgen`, the unsigned Release
  `DockBridge.app`, and the CycloneDX SBOM with `contents: read` permissions
  and **zero** release secrets. Separate `build-gui-linux`,
  `build-gui-windows`, and `build-gui-macos` jobs compile and package the
  cross-platform egui artifacts with the same no-secret boundary. The downstream `release` job runs on a clean
  runner without installing Rust or running `cargo`/`xcodebuild`, downloads the
  prebuilt unsigned artifacts, packages the unsigned DMG, and stages the
  release artifacts with only `contents: read` permission. A separate script-free `attest` job is the
  only job with OIDC/attestation write permissions, and a separate `publish`
  job is the only job with `contents: write`; publishing starts only after
  attestation succeeds (issue #1462).
- Local builds remain developer-initiated; do not run untrusted dependency
  sources locally and keep `cargo` configured to crates.io and the reviewed
  vendored forks listed below.

### Software Bill of Materials (SBOM)

DockBridge publishes a CycloneDX JSON SBOM for each release and verifies SBOM generation in CI.

- **Format**: CycloneDX JSON (`.cdx.json`, spec version 1.5)
- **Generator**: [`cargo-cyclonedx`](https://crates.io/crates/cargo-cyclonedx) (pinned in `config/release.toml`)
- **Scope**: Source SBOM from `Cargo.lock`, generated from `crates/uniffi/Cargo.toml` — the crate that ships as `libdockbridge_uniffi.a` inside the DMG. The CLI binary is a separate artifact with its own dependency graph and is NOT the SBOM subject.
- **CI**: The `rust` job in `.github/workflows/ci.yml` runs `./scripts/generate-sbom.sh` and uploads the artifact for review
- **Release**: `.github/workflows/release.yml` attaches `{app_name}-{version}.cdx.json` and its SHA-256 checksum to GitHub Releases alongside the DMG, CLI binary, and egui archives. The SBOM scope remains the macOS app library dependency graph; it does not claim to describe the separate CLI or egui executable dependency graphs.

Generate an SBOM locally:

```bash
cargo install cargo-cyclonedx --version "$(bash scripts/release-config.sh cargo_cyclonedx_version)" --locked
./scripts/generate-sbom.sh --out dist
```

Swift/SPM dependencies are not included (the macOS app has no SPM packages).

### Supply chain provenance (attestation)

Starting with releases built from this repo, the DMG, CLI binary and SBOM are
attested with [GitHub attestations](https://docs.github.com/en/actions/security-for-github-actions/supply-chain-security-for-github-actions)
via `actions/attest-build-provenance`. Verify a downloaded artifact against the
repository:

```bash
gh attestation verify DockBridge-<version>-macOS.dmg --repo T3pp31/DockBridge
gh attestation verify dockbridge-<version>-macOS --repo T3pp31/DockBridge
gh attestation verify DockBridge-<version>-Linux.tar.gz --repo T3pp31/DockBridge
gh attestation verify DockBridge-<version>-Windows.zip --repo T3pp31/DockBridge
gh attestation verify DockBridge-<version>-egui-macOS.zip --repo T3pp31/DockBridge
gh attestation verify DockBridge-<version>.cdx.json --repo T3pp31/DockBridge
```

### Response workflow when a vulnerability is detected

1. **Triage** — Read the advisory (ID, CVSS severity, affected crate/version, upstream fix).
2. **Assess exposure** — Determine whether DockBridge uses the vulnerable code path (direct vs transitive dependency, client vs server role).
3. **Remediate** — Prefer, in order:
   - Merge a Dependabot PR or run `cargo update -p <crate>`.
   - Bump the direct dependency version in `Cargo.toml` and run tests.
   - If no fix exists, document the accepted risk (see step 4).
4. **Document exceptions** — When remediation is blocked (no upstream fix, major-version migration, toolchain requirement), add the advisory ID to `.cargo/audit.toml` with an inline comment explaining the blocker, an `# expires: YYYY-MM-DD` date for re-review, and link a tracking issue. Remove the entry once fixed.
5. **Verify** — Run `cargo audit` locally and confirm CI passes before merging.

### Severity targets

| CVSS | Target response |
|------|-----------------|
| Critical / High | Fix or document exception within one release cycle |
| Medium | Fix in next planned dependency update |
| Low / Info | Track via Dependabot; fix when convenient |

### Currently tracked exceptions

| Advisory | Crate | Severity | Status |
|----------|-------|----------|--------|
| None currently | — | — | — |

### Recently resolved advisories

| Advisory | Crate | Severity | Resolution |
|----------|-------|----------|------------|
| RUSTSEC-2026-0153 | russh-cryptovec | High (7.5) | Fixed in `russh 0.61.2` / `russh-cryptovec 0.61.0` (patched `>=0.60.3`) |
| RUSTSEC-2026-0154 | russh | High (7.5) | Same as above |
| RUSTSEC-2026-0385 | ctutils | Timing side channel | Fixed in `ctutils 0.4.6` via the `crypto-bigint 0.7.6` update |
| RUSTSEC-2026-0387 | crypto-bigint | Timing side channel | Fixed in `crypto-bigint 0.7.6` |
| RUSTSEC-2026-0486 | rustix | Unsoundness | Fixed by upgrading to `rustix 1.1.6` |
| RUSTSEC-2026-0492 | russh | Channel state confusion (High) | Fixed by upgrading to `russh 0.65.1` |
| RUSTSEC-2026-0495 | russh | SSH agent confirmation bypass (High) | Fixed by upgrading to `russh 0.65.1` |
| RUSTSEC-2023-0071 | rsa | Marvin Attack timing side channel (Medium) | Fixed by upgrading through `russh 0.66.1` / `ssh-key 0.7.0-rc.13` to `rsa 0.10.0` |
| RUSTSEC-2026-0543 | chrono | Unmaintained | Removed from the dependency tree by the `russh-util 0.66.0` upgrade; the vendored `bssh-russh-sftp` fork already uses `time` (#1382) |

### RSA Marvin Attack (RUSTSEC-2023-0071)

The `rsa` crate is fixed at `0.10.0` in `Cargo.lock`, which includes the upstream timing side-channel fix. It is pulled in transitively by `russh` and `ssh-key`.

**Exposure in DockBridge**

- **Client authentication with an RSA private key** — DockBridge uses the `rsa` crate for RSA signing during SSH public-key authentication. An attacker who can observe network timing during authentication may recover key material (Marvin Attack).
- **Server host keys using RSA** — DockBridge also uses the same crate when verifying RSA server host keys (`ssh-rsa` with SHA-256/512 in `algorithm_policy.rs`). This is a different code path from client signing but shares the same dependency.

**Mitigations**

- **Prefer Ed25519 or ECDSA private keys** for client authentication. The macOS app shows a connection warning when an RSA private key is selected.
- **Host key policy** — DockBridge rejects legacy `ssh-rsa` without a hash (`Algorithm::Rsa { hash: None }`). Only RSA with SHA-256 or SHA-512 is accepted for server host keys.
- **Fixed dependency** — `RUSTSEC-2023-0071` is no longer ignored in `.cargo/audit.toml`; keeping `rsa` at the fixed `0.10.0` release is required.

Run `cargo audit` locally to match CI (`.cargo/audit.toml` applies tracked exceptions), and run cargo-deny with the version pinned in `config/release.toml` for license/source validation:

```bash
cargo install cargo-audit --locked
cargo audit
cargo install cargo-deny --version "$(bash scripts/release-config.sh cargo_deny_version)" --locked
cargo deny check licenses sources
```

### Rust toolchain and dependency pinning policy

- **MSRV** — the workspace declares `rust-version = "1.93.1"` in `[workspace.package]`
  (`Cargo.toml`). CI runs an `msrv` job (pinned to `1.93.1` via
  `dtolnay/rust-toolchain`, then `cargo +1.93.1 check --workspace --all-targets --locked`)
  so an unintentional MSRV bump fails the build. `rust-toolchain.toml` pins the newer
  primary toolchain for local/CI builds; the MSRV job explicitly overrides it to check the floor.
- **`ssh-key` is pinned to the 0.7.0 release candidate** (`=0.7.0-rc.13`) because
  `russh 0.66.1` exact-pinning requires that same version and DockBridge must share
  one `ssh-key` type graph with `russh`. Unlike rc.11, rc.13 accepts the fixed stable
  `rsa 0.10.0`; move to `ssh-key 0.7.0` stable when a compatible `russh` release does.
  Any rc adoption is re-evaluated on each Dependabot update.
- **`russh-sftp` fork** (`bssh-russh-sftp`, see the "Supply chain: SFTP implementation"
  section) is pinned exactly and updated only via explicit PRs.

### Supply chain: SFTP implementation

DockBridge uses `bssh-russh-sftp`, a temporary fork of `russh-sftp` that adds
pipelined SFTP file I/O (`read_to_writer_pipelined` / `write_all_pipelined`) and
an owned-chunk download writer API (including exactly bounded prefix reads) used
for high-throughput downloads.

- **Pin** — the crate is pinned exactly (`=2.4.0`). Version bumps must be explicit,
  reviewed PRs; `cargo update` never moves it silently.
- **Origin** — the fork is published by Lablup (upstream of their `bssh` product) and
  re-applies a `patches/pipelined-file-io.patch` on top of upstream `russh-sftp`.
- **Audit on bump** — every fork version bump PR must verify the diff stays limited to
  the pipelined-IO methods and their owned-chunk/exact-read writer API. The reviewer diffs the
  vendored fork source
  (`cargo vendor` into a temp dir, then `git diff --no-index` against the matching
  upstream `russh-sftp` release) and confirms the delta. This is a PR-checklist item,
  not an automated CI gate, because the fork is a third-party crate outside this repo.
- **Risk** — upstream security fixes reach us only when the fork re-syncs, and
  `cargo audit`/SBOM report the fork crate name (`bssh-russh-sftp`) rather than
  `russh-sftp`. Upstream advisory tracking is therefore on the checklist when a
  `russh`/`russh-sftp` advisory is published.
- **Monitoring** — the fork's maintenance status is re-checked quarterly: whether
  upstream `russh-sftp` has merged pipelined I/O, whether the fork published a newer
  release, and whether it has gone stale. Record the check date in the bump PR or a
  tracking issue so the exit plan below actually fires.
- **Exit plan** — when upstream `russh-sftp` merges pipelined I/O (or a maintained
  fork is abandoned), DockBridge should re-vendor or switch back to upstream and drop
  the alias. The difference from upstream is limited to the pipelined-IO methods
  and their owned-chunk/exact-read writer API (verified on each bump).
