#!/usr/bin/env bash
# Prepare a Linux machine for work on Bcode and BMUX, to be copied for each task:
#
#   bcode machine create base --plain --no-setup --hours 4
#   bcode machine run base 'bash -s' < scripts/machine-base.sh
#   bcode machine stop base
#
# Running it again updates both repositories and their builds. It signs in to nothing: a copy
# would carry the sign-in along.
set -euo pipefail

export PATH="$HOME/.local/bin:$HOME/.cargo/bin:/usr/local/cargo/bin:$PATH"
cargo_home="${CARGO_HOME:-$HOME/.cargo}"
mkdir -p "$HOME/.local/bin" "$HOME/.cargo"

sudo apt-get update -q
sudo apt-get install -y -q build-essential git libssl-dev pkg-config util-linux
command -v rustup >/dev/null ||
    curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs | sh -s -- -y --profile default
rustup toolchain install stable --profile default --no-self-update

# Compilers share these slots across every build on the machine. Memory, not cores, is the limit:
# one compiler of these workspaces needs up to about 2 GB.
memory_gb=$(awk '/MemTotal/ { print int($2 / 1048576 + 0.5) }' /proc/meminfo)
cores=$(nproc)
slots=$((memory_gb * 2 / 5))
if [ "$slots" -gt "$cores" ]; then slots=$cores; fi
if [ "$slots" -lt 1 ]; then slots=1; fi

cat >"$HOME/.local/bin/rustc-slots" <<EOF
#!/usr/bin/env bash
# Run a compiler in one of the machine's slots, so that builds cannot exhaust its memory together.
case " \$* " in *" --crate-name "*) ;; *) exec "\$@" ;; esac
if [ -n "\${MACHINE_BASE_BUILD:-}" ]; then
    # Incremental state doubles a build's size, so leave it out where nothing is likely to use it.
    arguments=()
    for argument in "\$@"; do
        case "\$argument" in
        incremental=*) unset 'arguments[-1]' ;;
        *) arguments+=("\$argument") ;;
        esac
    done
    set -- "\${arguments[@]}"
fi
free=\$(df --output=avail -BG "\$PWD" 2>/dev/null | tail -1 | tr -dc 0-9)
if [ "\${free:-99}" -lt 3 ]; then
    echo "error: less than 3 GB of disk left; delete a target/debug/incremental directory" >&2
    exit 1
fi
locks="\${XDG_RUNTIME_DIR:-/tmp}/rustc-slots-\$(id -u)"
mkdir -p "\$locks"
for slot in \$(seq $slots); do
    exec 9>"\$locks/\$slot"
    if flock -n 9; then exec "\$@"; fi
done
exec 9>"\$locks/\$((RANDOM % $slots + 1))"
flock 9
exec "\$@"
EOF
chmod +x "$HOME/.local/bin/rustc-slots"

# The repositories' own settings still apply. Line tables keep backtraces while saving much of the
# disk that full debug information takes.
cat >"$HOME/.cargo/config.toml" <<EOF
[build]
jobs = $slots
rustc-wrapper = "$HOME/.local/bin/rustc-slots"

[profile.dev]
debug = "line-tables-only"
EOF
if [ "$cargo_home" != "$HOME/.cargo" ]; then
    # Cargo also reads the home directory's settings for projects below it.
    echo "note: Cargo's own home is $cargo_home"
fi

free_gigabytes() {
    df --output=avail -BG "$HOME" | tail -1 | tr -dc 0-9
}

# Builds of earlier versions stay in a target directory, and a new compiler rebuilds everything
# beside them. Begin again before they fill the disk, or make it too large to copy.
mkdir -p "$HOME/.local/state"
compiler_record="$HOME/.local/state/machine-base-rustc"
compiler=$(rustc +stable --version)
if [ "$(cat "$compiler_record" 2>/dev/null)" != "$compiler" ] || [ "$(free_gigabytes)" -lt 20 ]; then
    rm -rf "$HOME/bcode/target" "$HOME/bmux/target" "$HOME/bmux-build"
fi
echo "$compiler" >"$compiler_record"
export MACHINE_BASE_BUILD=1

for repository in bcode bmux; do
    if [ -d "$HOME/$repository" ]; then
        git -C "$HOME/$repository" pull -q --ff-only
    else
        git clone -q "https://github.com/BSteffaniak/$repository" "$HOME/$repository"
    fi
done

cd "$HOME/bcode"
cargo build --locked -p bcode --features app,static-bundled-plugins
# A copy, so that building Bcode does not replace the one that is running.
install -m 755 target/debug/bcode "$HOME/.local/bin/bcode"
# A new commit rebuilds the largest crates. With this state that takes seconds, not ten minutes.
MACHINE_BASE_BUILD='' cargo clippy --locked --workspace --all-targets
cd "$HOME/bmux"
# Building the program takes as much room as everything else here, so only the program stays.
if [ "$(cat "$HOME/.local/state/machine-base-bmux" 2>/dev/null)" != "$(git rev-parse HEAD)" ]; then
    if [ "$(free_gigabytes)" -lt 20 ]; then
        rm -rf target
    fi
    CARGO_TARGET_DIR="$HOME/bmux-build" cargo build --locked -p bmux_cli --config 'profile.dev.debug=false'
    install -s -m 755 "$HOME/bmux-build/debug/bmux" "$HOME/.local/bin/bmux"
    rm -rf "$HOME/bmux-build"
    git rev-parse HEAD >"$HOME/.local/state/machine-base-bmux"
fi
cargo clippy --locked --workspace --all-targets

# Downloaded archives are not needed once unpacked.
rm -rf "$cargo_home/registry/cache"
df -h "$HOME" | tail -1
"$HOME/.local/bin/bcode" --version
