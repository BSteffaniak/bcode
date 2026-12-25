#!/usr/bin/env bash
# Warm builds of the checkout this runs in, and that Bcode installed. Needs the layer in rust.sh.
set -euo pipefail

export PATH="$HOME/.local/bin:$HOME/.cargo/bin:/usr/local/cargo/bin:$PATH"
export MACHINE_BASE_BUILD=1

trim-target
cargo build --locked -p bcode --features app,static-bundled-plugins
# A copy, so that building Bcode does not replace the one that is running. Symbols are most of it.
install -s -m 755 target/debug/bcode "$HOME/.local/bin/bcode"
# A new commit rebuilds the largest crates. With this state that takes seconds, not ten minutes.
MACHINE_BASE_BUILD='' cargo clippy --locked --workspace --all-targets

settle-target
df -h "$HOME" | tail -1
"$HOME/.local/bin/bcode" --version
