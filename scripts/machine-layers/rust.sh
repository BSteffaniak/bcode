#!/usr/bin/env bash
# Rust, with builds that share the machine's memory and disk sensibly.
set -euo pipefail

export PATH="$HOME/.local/bin:$HOME/.cargo/bin:/usr/local/cargo/bin:$PATH"
cargo_home="${CARGO_HOME:-$HOME/.cargo}"
mkdir -p "$HOME/.local/bin" "$HOME/.cargo"

sudo apt-get update -q
sudo apt-get install -y -q build-essential git libssl-dev pkg-config util-linux
toolchain=${BCODE_LAYER_INPUT:-stable}
[[ $toolchain == stable || $toolchain =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
command -v rustup >/dev/null ||
	curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs | sh -s -- -y --profile default --default-toolchain "$toolchain"
rustup toolchain install "$toolchain" --profile default --no-self-update
# Both checkouts can request a floating channel in rust-toolchain.toml. Pass the
# exact version to their builds even when this layer was reused, not rerun.
printf '%s\n' "$toolchain" >"$HOME/.cargo/.machine-rust-toolchain"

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
# Cargo first asks for the compiler's version. What it built before may still be on its way to a new
# machine, and is not built again when Cargo waits here.
arriving="\${XDG_STATE_HOME:-\$HOME/.local/state}/bcode/arriving"
if [ -e "\$arriving" ]; then
    echo "waiting for earlier builds to arrive" >&2
    flock -s "\$arriving" true || true
fi
case " \$* " in *" --crate-name "*) ;; *) exec "\$@" ;; esac
# Clippy starts compilers itself. One of these would wait for the slot of the one that waits for it.
[ -z "\${RUSTC_SLOT:-}" ] || exec "\$@"
export RUSTC_SLOT=1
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
# The lock stays with the compiler. Cargo passes files of its own on, so take a number that is free.
for slot in \$(seq $slots); do
    exec {lock}>"\$locks/\$slot"
    if flock -n "\$lock"; then exec "\$@"; fi
    exec {lock}>&-
done
exec {lock}>"\$locks/\$((RANDOM % $slots + 1))"
flock "\$lock"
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

cat >"$HOME/.local/bin/trim-target" <<'EOF'
#!/usr/bin/env bash
# Delete the builds in this directory once they are of no use. Those of earlier versions stay in a
# target directory, and a new compiler rebuilds everything beside them. Begin again before they fill
# the disk, or make it too large to copy.
set -euo pipefail
compiler=$(rustc --version)
free=$(df --output=avail -BG . | tail -1 | tr -dc 0-9)
if [ "$(cat target/.compiler 2>/dev/null)" != "$compiler" ] || [ "$free" -lt 8 ]; then
    rm -rf target
    mkdir target
    echo "$compiler" >target/.compiler
fi
# Large programs of earlier versions are never replaced. The current ones only have to be linked again.
find target -type f -perm -u+x -size +100M -delete
EOF
chmod +x "$HOME/.local/bin/trim-target"

cat >"$HOME/.local/bin/settle-target" <<'EOF'
#!/usr/bin/env bash
# Give everything built in this directory the same time, in whole seconds. Cargo rebuilds what is
# older than what it was made from, and copying a machine may drop the fractions of some files.
set -euo pipefail
now=$(date +%s)
find target -exec touch -h -d "@$now" {} +
EOF
chmod +x "$HOME/.local/bin/settle-target"
