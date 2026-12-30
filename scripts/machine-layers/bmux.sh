#!/usr/bin/env bash
# Warm builds of the checkout this runs in, and that BMUX installed. Needs the layer in rust.sh.
set -euo pipefail

export PATH="$HOME/.local/bin:$HOME/.cargo/bin:/usr/local/cargo/bin:$PATH"
export MACHINE_BASE_BUILD=1

trim-target
# Building the program takes as much room as everything else here, so only the program stays.
installed="$HOME/.local/state/machine-base-bmux"
rm -rf "$HOME/bmux-build"
if [ "$(cat "$installed" 2>/dev/null)" != "$(git rev-parse HEAD)" ]; then
    CARGO_TARGET_DIR="$HOME/bmux-build" cargo build --locked -p bmux_cli --config 'profile.dev.debug=false'
    # In one step, so that a run that is cut off leaves the old one.
    install -s -m 755 "$HOME/bmux-build/debug/bmux" "$HOME/.local/bin/bmux.next"
    mv "$HOME/.local/bin/bmux.next" "$HOME/.local/bin/bmux"
    rm -rf "$HOME/bmux-build"
    mkdir -p "$HOME/.local/state"
    git rev-parse HEAD >"$installed"
fi
cargo clippy --locked --workspace --all-targets

settle-target
df -h "$HOME" | tail -1
