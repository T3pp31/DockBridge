#!/usr/bin/env bash
# E2E verification against Docker SFTP (atmoz/sftp).
# Usage: ./scripts/e2e-verify.sh [--cli-only]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

HOST="${SFTP_HOST:-127.0.0.1}"
PORT="${SFTP_PORT:-2222}"
USER="${SFTP_USER:-demo}"
PASSWORD="${SFTP_PASSWORD:-password}"
CONTAINER_NAME="${SFTP_CONTAINER:-dockbridge-e2e}"
# shellcheck source=config/sftp-test.conf
source "$ROOT/config/sftp-test.conf"
IMAGE="${SFTP_IMAGE:-$DEFAULT_SFTP_IMAGE}"

WORKDIR="$(mktemp -d)"
RUN_ID="e2e-$$-$(date -u +%Y%m%d%H%M%S)"
KNOWN_HOSTS="$WORKDIR/known_hosts.json"
CONFIG="$WORKDIR/config.toml"
LOCAL_FILE="$WORKDIR/local-upload.txt"
DOWNLOAD_FILE="$WORKDIR/local-download.txt"
REMOTE_FILE="/upload/${RUN_ID}-verify.txt"
REMOTE_RENAME_SRC="upload/${RUN_ID}-rename-test"
REMOTE_RENAME_DST="upload/${RUN_ID}-rename-test-2"
REMOTE_TREE_NAME="${RUN_ID}-tree"
LOG="$WORKDIR/e2e.log"
KEYFILE="$WORKDIR/id_ed25519"
KEYFILE_ENC="$WORKDIR/id_ed25519_enc"
KEY_PASSPHRASE="${SFTP_KEY_PASSPHRASE:-testpassphrase}"

CLI=(cargo run -q -p dockbridge-cli -- --config "$CONFIG")

pass=0
fail=0
LOCK_DIR="${TMPDIR:-/tmp}/dockbridge-sftp-${CONTAINER_NAME}.lock"
LOCK_ACQUIRED=false

cleanup() {
  if (( fail > 0 )); then
    # Only advertise the persistent copy, after it has been saved (issue #673).
    local saved_log="${TMPDIR:-/tmp}/dockbridge-e2e-verify.log"
    if cp "$LOG" "$saved_log"; then
      log "Keeping debug log: $saved_log"
    else
      log "WARNING: Could not save debug log to $saved_log"
    fi
  fi
  # Discard the per-run container so stale authorized_keys cannot survive into
  # the next run (issue #672).
  if [[ "$LOCK_ACQUIRED" == true ]]; then
    docker rm -f "$CONTAINER_NAME" >/dev/null 2>&1 || true
    rmdir "$LOCK_DIR"
  fi
  rm -rf "$WORKDIR"
}
trap cleanup EXIT

log() {
  echo "[e2e] $*" | tee -a "$LOG"
}

check() {
  local name="$1"
  shift
  log "CHECK: $name"
  # Bash disables errexit throughout functions called as an if condition.
  # Each check (including its helpers) must explicitly return on required failures.
  if "$@" >>"$LOG" 2>&1; then
    log "PASS: $name"
    pass=$((pass + 1))
  else
    log "FAIL: $name"
    fail=$((fail + 1))
  fi
}

prepare_config() {
  rm -f "$KNOWN_HOSTS" || return 1
  # AppConfig has no serde(default) on most fields, so the generated TOML must
  # contain every field. Base it on the committed default and override the
  # test-specific paths / merge flag.
  # Keep TOML string literals quoted: the outer double quotes around the
  # replacement would be stripped by the shell before sed sees them.
  sed     -e "s|^known_hosts_path = .*|known_hosts_path = \"$KNOWN_HOSTS\"|"     -e "s|^merge_openssh_known_hosts_on_connect = .*|merge_openssh_known_hosts_on_connect = false|"     -e "s|^openssh_known_hosts_path = .*|openssh_known_hosts_path = \"$WORKDIR/openssh_known_hosts\"|"     config/default.toml >"$CONFIG" || return 1
  : >"$WORKDIR/openssh_known_hosts" || return 1
  echo "e2e upload $(date -u +%Y-%m-%dT%H:%M:%SZ)" >"$LOCAL_FILE"
}

ensure_key() {
  # Generate an unencrypted ed25519 key and a directly-encrypted copy for the
  # private-key auth cases. The public keys are mounted into the container's
  # /home/$USER/.ssh/keys directory so atmoz/sftp appends them to
  # authorized_keys at startup.
  if [[ ! -f "$KEYFILE" ]]; then
    ssh-keygen -q -t ed25519 -N "" -f "$KEYFILE" >/dev/null 2>&1 || return 1
    ssh-keygen -q -t ed25519 -N "$KEY_PASSPHRASE" -f "$KEYFILE_ENC" >/dev/null 2>&1 || return 1
  fi
}

wait_for_sftp_readiness() {
  local attempts=30
  for _ in $(seq 1 "$attempts"); do
    if [[ "$(docker inspect -f '{{.State.Running}}' "$CONTAINER_NAME" 2>/dev/null)" == "true" ]] \
      && docker exec "$CONTAINER_NAME" pgrep -x sshd >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
  done
  echo "Docker SFTP container $CONTAINER_NAME did not become ready" >&2
  docker logs "$CONTAINER_NAME" >&2 || true
  return 1
}

ensure_container() {
  if ! mkdir "$LOCK_DIR" 2>/dev/null; then
    echo "SFTP verification already holds $LOCK_DIR; use a different SFTP_CONTAINER or remove a stale lock after checking no run is active" >&2
    return 1
  fi
  LOCK_ACQUIRED=true
  ensure_key
  log "Recreating Docker SFTP container $CONTAINER_NAME ..."
  docker rm -f "$CONTAINER_NAME" >/dev/null 2>&1 || true
  # Bind to loopback only: weak demo credentials must not be reachable from
  # the LAN (issue #674).
  docker run -d --name "$CONTAINER_NAME" -p "127.0.0.1:${PORT}:22" -e SFTP_USER="$USER" \
    -v "$WORKDIR/id_ed25519.pub:/home/$USER/.ssh/keys/id_ed25519.pub:ro" \
    -v "$WORKDIR/id_ed25519_enc.pub:/home/$USER/.ssh/keys/id_ed25519_enc.pub:ro" \
    "$IMAGE" "${USER}:${PASSWORD}:::upload" >/dev/null
  wait_for_sftp_readiness
}

host_key_reject() {
  prepare_config || return 1
  # strict: an unknown host key must be rejected non-interactively, before any
  # credential is consumed, and with the documented host-key exit code (3).
  set +e
  printf '%s\n' "$PASSWORD" | "${CLI[@]}" list \
    --host "$HOST" --port "$PORT" --user "$USER" --password-stdin \
    --host-key-policy strict --path upload
  local status=$?
  set -e
  if [[ "$status" -ne 3 ]]; then
    echo "host_key_reject expected exit 3, got $status" >&2
    return 1
  fi
  if [[ -s "$KNOWN_HOSTS" ]]; then
    echo "host_key_reject unexpectedly persisted known_hosts" >&2
    return 1
  fi
}

host_key_accept() {
  prepare_config || return 1
  # accept-new: trust the unknown key non-interactively; stdin carries only $PASSWORD
  printf '%s\n' "$PASSWORD" | "${CLI[@]}" list \
    --host "$HOST" --port "$PORT" --user "$USER" --password-stdin \
    --host-key-policy accept-new --path upload || return 1
  test -s "$KNOWN_HOSTS" || return 1
  grep -q '"entries"' "$KNOWN_HOSTS"
}

host_key_no_reprompt() {
  printf '%s\n' "$PASSWORD" | "${CLI[@]}" list \
    --host "$HOST" --port "$PORT" --user "$USER" --password-stdin \
    --path upload
}

json_output() {
  prepare_config || return 1
  printf '%s\n' "$PASSWORD" | "${CLI[@]}" list \
    --host "$HOST" --port "$PORT" --user "$USER" --password-stdin \
    --host-key-policy accept-new --output json --path upload | \
    python3 -c 'import json,sys; d=json.load(sys.stdin); assert isinstance(d, list)'
}

pwd_command() {
  local pwd_out
  pwd_out=$(printf '%s\n' "$PASSWORD" | "${CLI[@]}" pwd \
    --host "$HOST" --port "$PORT" --user "$USER" --password-stdin \
    --host-key-policy accept-new) || return 1
  printf '%s\n' "$pwd_out"
  if [[ "$pwd_out" != "/" && "$pwd_out" != "/home/$USER" ]]; then
    echo "pwd_command expected canonical '/' or '/home/$USER', got: $pwd_out" >&2
    return 1
  fi
}

mkdir_rename_delete() {
  printf '%s\n' "$PASSWORD" | "${CLI[@]}" mkdir \
    --host "$HOST" --port "$PORT" --user "$USER" --password-stdin \
    --host-key-policy accept-new --remote "$REMOTE_RENAME_SRC" || return 1
  printf '%s\n' "$PASSWORD" | "${CLI[@]}" rename \
    --host "$HOST" --port "$PORT" --user "$USER" --password-stdin \
    --host-key-policy accept-new --from "$REMOTE_RENAME_SRC" --to "$REMOTE_RENAME_DST" || return 1
  # delete is a file-only command; exercise it on a file in the renamed directory.
  printf '%s\n' "$PASSWORD" | "${CLI[@]}" upload \
    --host "$HOST" --port "$PORT" --user "$USER" --password-stdin \
    --host-key-policy accept-new --local "$LOCAL_FILE" --remote "${REMOTE_RENAME_DST}/file.txt" || return 1
  printf '%s\n' "$PASSWORD" | "${CLI[@]}" delete \
    --host "$HOST" --port "$PORT" --user "$USER" --password-stdin \
    --host-key-policy accept-new --remote "${REMOTE_RENAME_DST}/file.txt"
}

recursive_upload_download() {
  local tree="$WORKDIR/$REMOTE_TREE_NAME"
  mkdir -p "$tree/sub" || return 1
  echo one >"$tree/a.txt" || return 1
  echo two >"$tree/sub/b.txt" || return 1
  printf '%s\n' "$PASSWORD" | "${CLI[@]}" upload \
    --host "$HOST" --port "$PORT" --user "$USER" --password-stdin \
    --host-key-policy accept-new --local "$tree" --remote "upload" --recursive || return 1
  printf '%s\n' "$PASSWORD" | "${CLI[@]}" download \
    --host "$HOST" --port "$PORT" --user "$USER" --password-stdin \
    --host-key-policy accept-new --remote "upload/$REMOTE_TREE_NAME" --local "$WORKDIR/dl" --recursive || return 1
  cmp -s "$tree/a.txt" "$WORKDIR/dl/$REMOTE_TREE_NAME/a.txt" || return 1
  cmp -s "$tree/sub/b.txt" "$WORKDIR/dl/$REMOTE_TREE_NAME/sub/b.txt"
}

private_key_auth_plain() {
  ensure_key || return 1
  prepare_config || return 1
  # Seed the store with the host key first so the actual key-only run below
  # never needs an interactive host-key prompt.
  printf '%s\n' "$PASSWORD" | "${CLI[@]}" list \
    --host "$HOST" --port "$PORT" --user "$USER" --password-stdin \
    --host-key-policy accept-new --path upload || return 1
  # Now authenticate with the key (host key already trusted)
  "${CLI[@]}" list \
    --host "$HOST" --port "$PORT" --user "$USER" \
    --identity "$WORKDIR/id_ed25519" --path upload </dev/null
}

private_key_auth_encrypted() {
  # Authenticate with an encrypted key; passphrase comes from --passphrase-stdin
  printf '%s\n' "$KEY_PASSPHRASE" | "${CLI[@]}" list \
    --host "$HOST" --port "$PORT" --user "$USER" \
    --identity "$WORKDIR/id_ed25519_enc" --passphrase-stdin \
    --path upload
}

upload_file() {
  printf '%s\n' "$PASSWORD" | "${CLI[@]}" upload \
    --host "$HOST" --port "$PORT" --user "$USER" --password-stdin \
    --host-key-policy accept-new \
    --local "$LOCAL_FILE" --remote "$REMOTE_FILE"
}

download_file() {
  rm -f "$DOWNLOAD_FILE" || return 1
  printf '%s\n' "$PASSWORD" | "${CLI[@]}" download \
    --host "$HOST" --port "$PORT" --user "$USER" --password-stdin \
    --host-key-policy accept-new \
    --remote "$REMOTE_FILE" --local "$DOWNLOAD_FILE" || return 1
  cmp -s "$LOCAL_FILE" "$DOWNLOAD_FILE"
}

transfer_queue_states() {
  cargo test -q -p dockbridge-core transfer::manager::tests -- --nocapture
}

corrupted_known_hosts_errors() {
  prepare_config || return 1
  printf '%s\n' "$PASSWORD" | "${CLI[@]}" list \
    --host "$HOST" --port "$PORT" --user "$USER" --password-stdin \
    --host-key-policy accept-new || return 1
  echo '{}' >"$KNOWN_HOSTS" || return 1
  local output
  set +e
  output=$(printf '%s\n' "$PASSWORD" | "${CLI[@]}" list \
    --host "$HOST" --port "$PORT" --user "$USER" --password-stdin \
    --host-key-policy accept-new 2>&1)
  local status=$?
  set -e
  if [[ "$status" -eq 0 ]]; then
    echo "corrupted_known_hosts_errors expected nonzero exit" >&2
    return 1
  fi
  printf '%s\n' "$output"
  echo "$output" | grep -qi 'known hosts'
}

swift_corrupted_known_hosts_message() {
  local result_bundle="$WORKDIR/swift-known-hosts.xcresult"
  rm -rf "$result_bundle"
  "$ROOT/scripts/generate-uniffi.sh" "" debug || return 1
  cd "$ROOT/apps/macos" || return 1
  xcodebuild \
    -scheme DockBridge \
    -destination 'platform=macOS' \
    -only-testing:DockBridgeTests/KnownHostsErrorMessageTests \
    -resultBundlePath "$result_bundle" \
    -configuration Debug \
    build test \
    CODE_SIGN_IDENTITY="-" \
    CODE_SIGNING_REQUIRED=NO \
    CODE_SIGNING_ALLOWED=NO \
    DEVELOPMENT_TEAM="" || return 1
  if [[ ! -d "$result_bundle" ]]; then
    echo "swift_corrupted_known_hosts_message: missing result bundle" >&2
    return 1
  fi
  local summary total passed skipped failed
  summary=$(xcrun xcresulttool get test-results summary --path "$result_bundle" 2>/dev/null) || return 1
  total=$(printf '%s' "$summary" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("totalTestCount", 0))')
  passed=$(printf '%s' "$summary" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("passedTests", 0))')
  skipped=$(printf '%s' "$summary" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("skippedTests", 0))')
  failed=$(printf '%s' "$summary" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("failedTests", 0))')
  if [[ "$total" -lt 1 || "$passed" -lt 1 || "$skipped" -ne 0 || "$failed" -ne 0 ]]; then
    echo "swift_corrupted_known_hosts_message: unexpected xcresult counts (total=$total passed=$passed skipped=$skipped failed=$failed)" >&2
    return 1
  fi
}

transfer_cancel_in_progress() {
  "$ROOT/scripts/verify-transfer-cancel.sh"
}

main() {
  local cli_only=false
  case "$#:${1:-}" in
    0:) ;;
    1:--cli-only) cli_only=true ;;
    *) echo "Usage: $0 [--cli-only]" >&2; return 2 ;;
  esac
  ensure_container
  prepare_config

  check "host key reject does not persist trust (exit 3)" host_key_reject
  check "host key accept persists trusted entry" host_key_accept
  check "second connection skips host key prompt" host_key_no_reprompt
  check "list --output json is parseable" json_output
  check "pwd prints a remote path" pwd_command
  check "mkdir/rename/delete round-trip" mkdir_rename_delete
  check "recursive upload/download round-trip" recursive_upload_download
  check "private-key auth (plain key)" private_key_auth_plain
  check "private-key auth (encrypted key, --passphrase-stdin)" private_key_auth_encrypted
  check "upload succeeds" upload_file
  check "download matches uploaded content" download_file
  check "transfer queue lifecycle tests pass" transfer_queue_states
  check "corrupted known_hosts returns readable error (CLI)" corrupted_known_hosts_errors
  if [[ "$cli_only" == true ]]; then
    log "--cli-only: omitting the Swift message and transfer-cancel Xcode checks"
  else
    check "corrupted known_hosts user-facing message (Swift)" swift_corrupted_known_hosts_message
    check "in-progress large upload can be cancelled (Transfer Queue)" transfer_cancel_in_progress
  fi

  log "SUMMARY: $pass passed, $fail failed"
  # cleanup reports the saved log path on failure; $LOG itself is temporary.

  if [[ "$fail" -gt 0 ]]; then
    exit 1
  fi
}

main "$@"
