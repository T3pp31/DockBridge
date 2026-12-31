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

Windows compile coverage is provided by the `gui-windows` CI job. macOS compile coverage remains part of macOS CI because the Linux development VM cannot use the Apple SDK.
