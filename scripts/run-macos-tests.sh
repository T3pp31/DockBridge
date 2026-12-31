#!/usr/bin/env bash
# Run xcodebuild test-without-building with the CI watchdog (see docs/ci.md).
set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
if ! command -v perl >/dev/null 2>&1; then
  echo "::error::perl not found; the test watchdog requires perl"
  exit 1
fi
MAX_ATTEMPTS=2
mkdir -p "$(dirname "$XCODEBUILD_TEST_ARTIFACT_PREFIX")"
# INVARIANT: TEST_HOST runs outside this process group; leave preexisting hosts alone (#267).
foreign_hosts=$(pgrep -x DockBridge 2>/dev/null | tr '\n' ',' || true)

cleanup_for_retry() {
  local pgid pid
  pgid=$(ps -o pgid= -p $$ | tr -d ' ')
  # INVARIANT: Only reap xcodebuild/xctest inside our own process group (#267).
  if [[ -n "$pgid" ]]; then
    pkill -g "$pgid" -x xcodebuild 2>/dev/null || true
    pkill -g "$pgid" -x xctest 2>/dev/null || true
  fi
  for pid in $(pgrep -x DockBridge 2>/dev/null || true); do
    case ",${foreign_hosts}," in
      *",${pid},"*) continue ;;
    esac
    kill "$pid" 2>/dev/null || true
  done
  sleep 5
}

for ((attempt = 1; attempt <= MAX_ATTEMPTS; attempt++)); do
  log="${XCODEBUILD_TEST_ARTIFACT_PREFIX}-${attempt}.log"
  xcresult="${XCODEBUILD_TEST_ARTIFACT_PREFIX}-${attempt}.xcresult"
  rm -rf "$xcresult"
  echo "::group::xcodebuild test (attempt ${attempt}/${MAX_ATTEMPTS})"
  statuses=(0 0)
  perl -e 'alarm 420; exec @ARGV or exit 127' -- \
    xcodebuild "$@" -resultBundlePath "$xcresult" 2>&1 | tee "$log" || statuses=("${PIPESTATUS[@]}")
  rc=${statuses[0]}
  echo "::endgroup::"
  if [[ "${statuses[1]}" -ne 0 ]]; then
    echo "::error::Failed to record xcodebuild test output"
    if [[ "$rc" -eq 0 ]]; then exit 1; fi
    exit "$rc"
  fi
  if [[ "$rc" -eq 0 ]]; then
    if ! echo "xcresult=${xcresult}" >> "$GITHUB_OUTPUT"; then
      echo "::error::Failed to write the successful .xcresult step output"
      exit 1
    fi
    exit 0
  fi
  if ! python3 -B "$SCRIPT_DIR/macos_xcresult.py" stall "$rc" "$xcresult" "$log"; then
    echo "::error::xcodebuild test failed (exit ${rc}, not a retryable stall)"
    exit "$rc"
  fi
  if [[ "$attempt" -eq "$MAX_ATTEMPTS" ]]; then
    echo "::error::xcodebuild test stalled after ${MAX_ATTEMPTS} attempts (exit ${rc})"
    exit "$rc"
  fi
  echo "::warning::xcodebuild test stalled (exit ${rc}); retrying once"
  cleanup_for_retry
done
