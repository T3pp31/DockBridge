# DockBridge Roadmap

## v0.1 internal milestones

| Milestone | Goal |
|-----------|------|
| v0.1-a | Rust CLI: SFTP list/upload/download + host key verification |
| v0.1-b | UniFFI: HostKeyChallenge callback + listDirectory |
| v0.1-c | SwiftUI 2-pane UI + connection profiles |
| v0.1-d | Keychain + private key auth + transfer queue |
| v0.1-e | delete/rename/mkdir + security E2E |

## v0.2

- [x] OpenSSH known_hosts compatibility (import/export/merge; see #302, #303)
- [x] Drag and drop (see #153, #337)
- [x] Encrypted connection-profile storage (AES-GCM envelope + Keychain master key); see [security.md](security.md#connection-profiles-profilesjson)
- [ ] Security: Optionally adopt paid Apple Developer ID signing/notarization and a signed update-verification policy. Current public releases are intentionally unsigned; SHA-256 verification and GitHub build-provenance attestation are required instead. The signing helper scripts and packaging gates are retained but inactive; the workflow-side signing steps were removed. See [security.md](security.md#code-signing-and-distribution) and [#393](https://github.com/T3pp31/DockBridge/issues/393) (documentation tracking; #463 is a duplicate).
- [ ] External editor integration (#361): change monitoring, recovery-safe temp cleanup, and visible stop/retry controls implemented; editor selection remains
- [x] Auto-upload on save (part of #361)
- [x] Get Info sheets for local and remote entries (#363)
- [ ] chmod / permissions editing UI (#363)
- [ ] Symbolic link display & navigation (#300)

## v0.3

- [ ] Directory sync with preview
- [ ] Workspaces

## 1.0

- [x] Stable SFTP feature set (list/upload/download/delete/rename/mkdir, host keys, transfer queue)
- [x] Remote recursive delete (#315)
- [ ] Resume interrupted transfers (#313)
- [ ] Preserve file times/permissions on transfer (#314)

## After 1.0

- [ ] SCP support may be considered
- [ ] Multi-connection / tabs (#359)
