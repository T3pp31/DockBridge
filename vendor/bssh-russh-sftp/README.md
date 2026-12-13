# bssh-russh-sftp

**Temporary fork of [russh-sftp](https://crates.io/crates/russh-sftp) (tracking upstream `2.4.0`) adding pipelined SFTP file I/O and a read-ahead server loop.**

This crate exists so bssh can ship faster bulk SFTP transfers independently, while keeping the public crate name usable through Cargo's `package = "bssh-russh-sftp"` dependency alias.

## The Value-Add

### Client: pipelined file I/O (`src/client/fs/file.rs`)

Pipelined helpers on `client::fs::File` keep many SFTP requests in flight at once, hiding per-request round-trip latency (mirroring how OpenSSH's `sftp` client keeps ~64 requests outstanding):

- `File::write_all_pipelined(reader, max_inflight)` streams a reader to the remote file with up to `max_inflight` concurrent `SSH_FXP_WRITE`s.
- `File::read_to_writer_pipelined(writer, max_inflight)` streams the remote file to a writer with up to `max_inflight` concurrent `SSH_FXP_READ`s, reassembling chunks in offset order so the output matches a sequential read.
- `File::read_to_owned_chunk_writer_pipelined(writer, max_inflight)` provides the same ordered stream through owned `Vec<u8>` chunks so positional local writers can avoid copying each chunk.
- `File::read_exact_to_owned_chunk_writer_pipelined(writer, max_inflight, len)` uses the same pipelined owned-chunk path for exactly bounded prefix reads, treating EOF before `len` bytes as an error.

Re-applied on sync from `patches/pipelined-file-io.patch`.

### Server: request read-ahead and write coalescing (`src/server/mod.rs`)

The serial request loop is replaced by a byte-bounded intake queue plus a processor, adding two `server::Config` knobs: `max_buffered_request_bytes` (default 8 MiB) and `max_write_coalesce_len` (default 256 KiB). Read-ahead keeps the transport decrypting requests while the handler is blocked on file I/O, and consecutive `SSH_FXP_WRITE`s to the same handle at sequential offsets are merged into one handler call while each request id still gets its own status reply. The unbounded-in-count, bounded-in-bytes intake is deliberate: stalling intake can deadlock against the russh session loop waiting on channel window (see issue lablup/bssh#227, paramiko's unbounded READ prefetch).

Re-applied on sync from `patches/server-readahead-write-coalescing.patch`.

### Client: bounded directory listings (`src/client/session.rs`)

`SftpSession::read_dir` now caps one listing at 100,000 raw entries and 16 MiB of retained filename/user/group metadata; `read_dir_with_limit` exposes the same bounds for callers with tighter limits. A malicious server can no longer stream an unlimited sequence of READDIR batches or oversized entry metadata and grow client memory before higher-level recursive-walk limits run. Batches are accumulated without re-copying the full listing every round while preserving the fork's existing enumeration order, and the directory handle is closed best-effort on errors.

Re-applied on sync from `patches/client-directory-listing-limit.patch`.

### Client: `posix-rename@openssh.com` (`src/extensions.rs`, `src/client/{rawsession,session}.rs`)

`SftpSession::posix_rename(oldpath, newpath)` atomically replaces an existing destination via the `posix-rename@openssh.com` extension, returning `Ok(false)` when the server does not advertise it. Plain `SSH_FXP_RENAME` cannot replace a regular file on OpenSSH (its `sftp-server` implements renames via `link()` + `unlink()`), so callers that must overwrite rely on this extension (DockBridge issue #565).

Re-applied on sync from `patches/posix-rename.patch`.

### Client: inbound packet length enforcement (`src/client/{mod,handler,rawsession}.rs`)

The client read loop enforces `Config::max_packet_len` for inbound frames instead of accepting server-controlled lengths up to `u32::MAX`. This backports the upstream `russh-sftp` 4.x hardening while the fork remains on the 2.4.0 base, preventing a malicious server from forcing a multi-GiB allocation with one length prefix.

Re-applied on sync from `patches/client-inbound-packet-limit*.patch`.

### Dependency: replace unmaintained `chrono` with `time` (`src/utils.rs`, `src/protocol/file.rs`)

Upstream depends on `chrono` only for UNIX timestamp conversion and the `longname` date format. `chrono` is unmaintained (RUSTSEC-2026-0543), so the fork uses `time` instead (`Cargo.toml` is edited directly and preserved across syncs). `utils::unix` computes seconds from `SystemTime` without a date library; `File::longname` formats the month/day/year/time with `OffsetDateTime` and the same `%b %d %Y %H:%M` layout.

Re-applied on sync from `patches/drop-chrono-utils.patch` and `patches/drop-chrono-file.patch`.

> The `serde_bytes` packet-serialization performance fix that originally motivated this fork was upstreamed in russh-sftp 2.1.2; it is kept for reference under `patches/historical/`.

## Usage

```toml
[dependencies]
russh-sftp = { package = "bssh-russh-sftp", version = "2.4.0" }
```

## Sync with Upstream

```bash
cd crates/bssh-russh-sftp
./sync-upstream.sh 2.4.0   # omit the version to use upstream's default branch
```

`sync-upstream.sh` copies upstream `src` verbatim and re-applies every patch directly under `patches/` (anything under `patches/historical/` is excluded), then verifies each patch is present in the result, builds, and runs the fork tests.

Upstream publishes **no git tags**, and marks releases with a `bump to <version>` commit instead, so both scripts resolve a version argument to that commit. An unresolvable version is a hard error listing the available release commits: falling back to the default branch would vendor unreleased code while stamping `Cargo.toml` with the requested version. Resolution happens before anything is copied, so a bad version leaves the tree untouched.

Patch state is detected with `git apply --check`, not `patch --dry-run`. Apple's bundled `patch` silently auto-corrects direction and exits 0 whether a patch applies, is reversed, or is already applied, so its exit status cannot distinguish "already upstream" from "not applied yet".

Because the sync deletes `src/**/*.rs` before copying upstream over it, **a fork change with no patch file is silently lost**. Regenerate the patches with `./create-patch.sh <version>` after editing vendored code; it diffs every automatically maintained file listed in its `PATCH_TARGETS` and warns about any other file that drifts from upstream without an entry. There are two manual exceptions. `client/rawsession.rs` is manual because both the inbound-packet-limit and posix-rename patches touch it: `create-patch.sh` does not regenerate that patch, but it fails unless applying `client-inbound-packet-limit-rawsession.patch` followed by `posix-rename.patch` to upstream reproduces the current vendored file exactly. `client-directory-listing-limit.patch` is also manual: it spans `client/error.rs` and `client/session.rs`, and its session hunks must exclude the overlapping `posix-rename.patch` changes, so regenerate it by diffing upstream against a copy of `client/session.rs` with only the posix-rename hunks reverse-applied, then verify that applying the directory-listing patch followed by `posix-rename.patch` reproduces the vendored files exactly.

## License

Apache-2.0 (same as russh-sftp)
