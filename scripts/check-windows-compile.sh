#!/usr/bin/env bash
# Compile for Windows, on Linux, what BMUX embeds of Bcode: the plugins and the session bridge with the
# features that BMUX's feedback plugin selects. Arguments go to `cargo check`.
#
# Needs `rustup target add x86_64-pc-windows-gnu` and the `mingw-w64` package. It does not link, runs
# nothing, and sees neither `cfg(target_env = "msvc")` nor C code as MSVC compiles it.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

# The build script of `turso_sdk_kit` calls this program without the prefix of the target.
programs="$(mktemp -d)"
trap 'rm -rf "$programs"' EXIT
ln -s "$(command -v x86_64-w64-mingw32-windres)" "$programs/windres"
export PATH="$programs:$PATH"

cargo check --locked --target x86_64-pc-windows-gnu --no-default-features \
    --package bcode_bundled_plugins \
    --package bcode_session_bridge \
    --package bcode_session_bridge_embedded \
    --package bcode_session_bridge_runtime \
    --features bcode_bundled_plugins/static-bundled-plugins-without-lua \
    "$@"
