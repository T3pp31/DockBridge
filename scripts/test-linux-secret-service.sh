#!/usr/bin/env bash
set -euo pipefail

if [[ "$(uname -s)" != Linux ]]; then
  echo 'This fixture requires Linux.' >&2
  exit 1
fi
for tool in dbus-run-session gnome-keyring-daemon cc pkg-config; do
  command -v "$tool" >/dev/null || { echo "Missing fixture tool: $tool" >&2; exit 1; }
done

cd "$(dirname "${BASH_SOURCE[0]}")/.."
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
fixture_home="$(mktemp -d "${TMPDIR:-/tmp}/dockbridge-keyring.XXXXXXXX")"
trap 'rm -rf -- "${fixture_home:?}"' EXIT
pkg_flags="$(pkg-config --cflags --libs libsecret-1)"
read -r -a secret_flags <<< "$pkg_flags"
cc -Wall -Wextra -Werror crates/gui/tests/fixtures/secret_service.c -o "$fixture_home/secret-fixture" "${secret_flags[@]}"

export HOME="$fixture_home" XDG_CONFIG_HOME="$fixture_home/config" XDG_DATA_HOME="$fixture_home/data"
export XDG_CACHE_HOME="$fixture_home/cache" XDG_RUNTIME_DIR="$fixture_home/run"
mkdir -m 700 "$XDG_RUNTIME_DIR"
unset DBUS_SESSION_BUS_ADDRESS DBUS_STARTER_ADDRESS DBUS_STARTER_BUS_TYPE GNOME_KEYRING_CONTROL

dbus-run-session -- bash -euo pipefail <<'FIXTURE'
  export DOCKBRIDGE_SECRET_SERVICE_FIXTURE_BUS="$DBUS_SESSION_BUS_ADDRESS"
  printf %s fixture-unlock-password | gnome-keyring-daemon --daemonize --unlock --components=secrets >/dev/null

  "$HOME/secret-fixture" seed
  cargo test --locked -p dockbridge-gui data::tests::linux_secret_service_interoperability -- --exact --ignored
  "$HOME/secret-fixture" verify
FIXTURE
