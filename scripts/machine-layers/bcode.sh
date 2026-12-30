#!/usr/bin/env bash
# Warm builds of the checkout this runs in, and that Bcode installed. Needs the layer in rust.sh.
set -euo pipefail

export PATH="$HOME/.local/bin:$HOME/.cargo/bin:/usr/local/cargo/bin:$PATH"
export MACHINE_BASE_BUILD=1

trim-target
# What the machine runs is optimized: the daemon needs seconds otherwise for what then takes
# milliseconds. No later build starts from its files, so only the program stays. More units than a
# release has let the compilers use every core.
installed="$HOME/.local/state/machine-base-bcode"
optimized="$HOME/bcode-build"
rm -rf "$optimized"
if [ ! -x "$HOME/.local/bin/bcode" ] || [ "$(cat "$installed" 2>/dev/null)" != "$(git rev-parse HEAD)" ]; then
    trap 'rm -rf "$optimized"' EXIT
    CARGO_TARGET_DIR="$optimized" cargo build --locked --release -p bcode \
        --features app,static-bundled-plugins --config 'profile.release.codegen-units=16'
    # A copy, so that building Bcode does not replace the one that is running. It is
    # put in place in one step, so that a run that is cut off leaves the old one.
    install -m 755 "$optimized/release/bcode" "$HOME/.local/bin/bcode.next"
    mv "$HOME/.local/bin/bcode.next" "$HOME/.local/bin/bcode"
    rm -rf "$optimized"
    mkdir -p "$HOME/.local/state"
    git rev-parse HEAD >"$installed"
fi
# Development builds start from this one.
cargo build --locked -p bcode --features app,static-bundled-plugins
# A new commit rebuilds the largest crates. With this state that takes seconds, not ten minutes.
MACHINE_BASE_BUILD='' cargo clippy --locked --workspace --all-targets

settle-target
df -h "$HOME" | tail -1
"$HOME/.local/bin/bcode" --version
