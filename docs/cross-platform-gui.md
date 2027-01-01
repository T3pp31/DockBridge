# Cross-platform Rust/egui GUI

DockBridge includes `dockbridge-gui`, a cross-platform desktop implementation built with Rust and egui. It uses the same Rust SSH/SFTP core as the macOS-native SwiftUI app.

## Run

Linux source builds use Fontconfig and FreeType for client-side Wayland window titles. On Debian or Ubuntu, install the development packages first:

```bash
sudo apt-get install pkg-config libfontconfig1-dev libfreetype-dev
```

```bash
cargo run -p dockbridge-gui
```

Release builds use the normal Cargo workflow:

```bash
cargo build -p dockbridge-gui --release
```

The binary is `target/release/dockbridge-gui`.

GitHub Releases also publish packaged archives when a version tag is released:

- Linux: `DockBridge-<version>-Linux.tar.gz`, containing the `dockbridge-gui` executable
- Windows: `DockBridge-<version>-Windows.zip`, containing `dockbridge-gui.exe`
- macOS: `DockBridge-<version>-egui-macOS.zip`, containing an unsigned `DockBridge-egui.app` bundle with the `sftp://` URL scheme declared

Each archive has a matching `.sha256` asset. Verify the checksum before extraction or first launch.

The Linux tarball does not bundle Fontconfig or FreeType. Install the runtime packages before launching the executable, even if using X11 rather than Wayland:

- Debian/Ubuntu: `sudo apt install libfontconfig1 libfreetype6`
- Fedora: `sudo dnf install fontconfig freetype`

## Platform support

| Platform | Credential store | Notes |
|---|---|---|
| Windows | Windows Credential Manager | Build or run the standard Windows executable. |
| Linux | Secret Service (GNOME Keyring, KWallet, or compatible) | A running graphical session and Secret Service daemon are required. Install GLib utilities (`gio`) for Trash integration and default text-editor launching, plus xdg-utils (`xdg-mime`) for URL-handler registration. Install a CJK-capable font such as Noto Sans CJK if Japanese text is not covered by system fonts. |
| macOS | Keychain | Build with Cargo; use macOS CI for compile validation in this repository. Registering an `sftp://` URL handler requires packaging the binary as an app bundle with an Info.plist URL-scheme declaration. The egui client uses `~/Library/Application Support/DockBridge-egui` and a separate credential service so it can coexist with the SwiftUI app's encrypted profile store. |

Profile settings are encrypted before being written to disk. The encryption master key is stored in the operating-system credential store. Passwords and private-key passphrases are stored separately in that credential store and are not written to the profile file.

## Implemented GUI capabilities

- Connection profile creation, editing, deletion, and OpenSSH `~/.ssh/config` import
- Confirmation before saving or connecting to external `sftp://` URLs; Linux and Windows can register the GUI as an `sftp://` URL handler from Settings
- Password and private-key authentication, including encrypted-key passphrases
- Host-key confirmation and known-hosts management
- Multiple simultaneous SFTP sessions
- Local and remote two-pane browsing with sortable name/size/modified columns, keyboard-open and Ctrl/Shift multi-selection, hidden-file filtering, bookmarks, and macOS Quick Look
- Upload and download buttons, recursive transfers, internal pane-to-pane drag-and-drop with target feedback, and drops from the operating-system file manager
- Transfer queue progress, cancellation, retry, overwrite policy, and completion notification
- Remote file operations: rename, delete, create folder, permissions, and file information
- External remote editing with change watching and automatic re-upload
- Keyboard shortcuts for refresh, transfer, connect/disconnect, settings, hidden files, folder creation, and go-to-folder
- Update checking and checksum-verified update download when release assets are published

## Linux Secret Service setup

On minimal Linux systems, install a Secret Service provider before saving profiles or credentials. For GNOME Keyring on Debian/Ubuntu-style systems:

```bash
sudo apt-get install gnome-keyring libglib2.0-bin xdg-utils
```

The first use may ask to create or unlock a keyring. This prompt belongs to the operating system's credential service; DockBridge does not bypass it.

## Verification

```bash
cargo test -p dockbridge-gui --all-targets --locked
cargo xtask verify quick
```

The `gui-windows` CI job runs the GUI crate's tests on Windows. macOS CI checks the Apple build. Neither replaces testing the packaged application in a desktop session.

The **Windows egui package smoke** workflow builds and packages the release
executable on a disposable GitHub-hosted runner, verifies the ZIP's SHA-256,
and checks whether the extracted executable creates its main window within 30
seconds. It runs on PRs that change the packager or the smoke workflow. Once the
workflow is on the default branch, run it on demand with
`gh workflow run egui-windows-package-smoke.yml --ref <branch>`. It uploads the
verified ZIP and checksum as one-day test artifacts without publishing a release.
Because the hosted Windows runner's inbox OpenGL implementation is only a
pre-2.0 fallback, the workflow installs a pinned, checksum-verified Mesa3D
software OpenGL runtime beside the extracted test executable after the archive
integrity check. Those Mesa DLLs are CI-only probe inputs; they are not added to
the uploaded ZIP or release package. The launch forces Mesa's `llvmpipe` software
renderer, supplies no credentials, does not register handlers, and does not
interact with the window. A hosted desktop failure is not a product diagnosis;
even a successful smoke run does not establish interactive acceptance.

The **macOS egui package smoke** workflow follows the same opt-in pattern:
`gh workflow run egui-macos-package-smoke.yml --ref <branch>` after it is on the
default branch. It builds for the Intel runner only (not a universal release),
verifies and extracts the ZIP, and looks for an on-screen window owned by the
extracted app's process within 30 seconds. It starts the executable directly
with an empty disposable `HOME`, so no profiles or credentials are loaded. It
does not use Finder, install a URL handler, capture the screen, or interact with
the window. The ordinary unauthenticated update lookup may still run. A runner
without a usable desktop can fail the window probe; successful ZIP verification
and a visible window do not establish interactive acceptance.

### Packaged desktop acceptance checks

Record the commit or release tag, archive SHA-256, OS version, CPU architecture,
and the result of each check. Use a disposable OS account or VM snapshot and a
dedicated SFTP fixture with disposable credentials and non-sensitive files. Do
not change the default URL handler, grant notifications, or write test secrets
in your everyday account. Report unavailable checks as **not run**, not passed.

1. Before extracting, compare the archive SHA-256 to the published `.sha256`
   (or the output from the candidate build). Use `shasum -a 256` on macOS and
   `Get-FileHash -Algorithm SHA256` in PowerShell. For published releases, also
   see [release attestation verification](security.md#supply-chain-provenance-attestation).
2. Launch the extracted `.app` or `.exe` from Finder or Explorer. Check that
   the two panes remain usable at the minimum window width and render Japanese
   filenames. Record any platform launch warning; do not disable system-wide
   security settings to make a launch pass.
3. Save one disposable password-auth profile and one with a passphrase-protected
   key. Quit, relaunch, and connect with both profiles without re-entering the
   credentials. Check coexistence with the SwiftUI app on macOS using the
   separate `DockBridge-egui` application-data directory and credential service.
4. Open an `sftp://` link from outside the app with the packaged bundle on
   macOS, or with the handler registered from Settings on Windows. Confirm
   that DockBridge asks before connecting and that cancelling does not connect.
5. Transfer a fixture file, check transfer-completion notifications, edit the
   remote file through the external editor, and verify the upload. Exercise
   Trash/Recycle Bin on a disposable local file and check for updates without
   installing a release. On macOS, also check Finder reveal and Quick Look.
6. On Windows, test paths beyond 260 characters and verbatim paths. Test file
   and directory moves across separate volumes, including junctions and
   symlinks where supported. Verify the destination content, the source
   disposition, and that link targets are not inadvertently modified.

Clean up the disposable app data, credentials, URL-handler registration, and
fixture when finished. Record macOS and Windows separately: a build, archive
inspection, or headless smoke test is not a pass for interactive checks.
