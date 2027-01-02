#!/usr/bin/env bash
# Warm builds of the checkout this runs in, and that Bcode installed. Needs the layer in rust.sh.
set -euo pipefail

export PATH="$HOME/.local/bin:$HOME/.cargo/bin:/usr/local/cargo/bin:$PATH"
export MACHINE_BASE_BUILD=1

# A pinned build must not retain a binary built with another compiler at the same SHA.
pinned=false
if [[ -f $HOME/.cargo/.machine-rust-toolchain ]]; then
	toolchain=$(cat "$HOME/.cargo/.machine-rust-toolchain")
	if [[ $toolchain != stable ]]; then
		[[ $toolchain =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
		export RUSTUP_TOOLCHAIN="$toolchain"
		[[ $(rustc --version | cut -d ' ' -f2) == "$toolchain" ]]
		pinned=true
	fi
fi
trim-target
# What the machine runs is optimized: the daemon needs seconds otherwise for what then takes
# milliseconds. No later build starts from its files, so only the program stays. More units than a
# release has let the compilers use every core.
installed="$HOME/.local/state/machine-base-bcode"
optimized="$HOME/bcode-build"
rm -rf "$optimized"
if $pinned || [ ! -x "$HOME/.local/bin/bcode" ] || [ "$(cat "$installed" 2>/dev/null)" != "$(git rev-parse HEAD)" ]; then
	trap 'rm -rf "$optimized"' EXIT
	CARGO_TARGET_DIR="$optimized" cargo build --locked --release -p bcode \
		--features app,static-bundled-plugins --config 'profile.release.codegen-units=16'
	# A copy, so that building Bcode does not replace the one that is running.
	install -m 755 "$optimized/release/bcode" "$HOME/.local/bin/bcode"
	rm -rf "$optimized"
	mkdir -p "$HOME/.local/state"
	git rev-parse HEAD >"$installed"
fi
# Packed layers keep the programs, without Cargo's installation database.
# Reuse the exact tool set on refresh, even on a restored machine.
clippier_rev=1fb7ce2b25268492f84ab169a413bf547eeb183f
taplo_version=0.10.0
nextest_version=0.9.155
tools="$HOME/.local/state/machine-base-check-tools"
pins="$clippier_rev $taplo_version $nextest_version"
if [[ $(cat "$tools" 2>/dev/null || true) != "$pins" ]] ||
	[[ ! -x $HOME/.local/bin/clippier || ! -x $HOME/.local/bin/taplo || ! -x $HOME/.local/bin/cargo-nextest ]]; then
	stage=$(mktemp -d)
	trap 'rm -rf "$stage"' EXIT
	cargo install --locked --root "$stage" --git https://github.com/MoosicBox/MoosicBox \
		--rev "$clippier_rev" clippier
	cargo install --locked --root "$stage" --version "=$taplo_version" taplo-cli
	# Use checksummed nextest releases on the supported Linux builders.
	arch=$(uname -m)
	case "$arch" in
		x86_64) digest=57a03a92e0777006803c182d1008645f63970ee1a6ccba205f06ae9971d3ded3 ;;
		aarch64) digest=5465383920850ab756b0f60e7fabac597413be404d0dc06eb1019553d8f579e5 ;;
		*) digest= ;;
	esac
	if [[ -n $digest ]]; then
		tag="cargo-nextest-$nextest_version"
		curl -fsSL "https://github.com/nextest-rs/nextest/releases/download/$tag/$tag-$arch-unknown-linux-gnu.tar.gz" -o "$stage/nextest.tar.gz"
		(cd "$stage" && echo "$digest  nextest.tar.gz" | sha256sum -c -)
		tar -xzf "$stage/nextest.tar.gz" -C "$stage/bin" cargo-nextest
	else
		cargo install --locked --root "$stage" --version "=$nextest_version" cargo-nextest
	fi
	install -m 755 "$stage/bin/"{clippier,taplo,cargo-nextest} "$HOME/.local/bin/"
	rm -rf "$stage"
	trap - EXIT
	mkdir -p "$HOME/.local/state"
	printf '%s\n' "$pins" >"$tools"
fi

# Match scripts/check.sh so the first check can reuse the prepared artifacts.
export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0
cargo build --locked -p bcode --features app,static-bundled-plugins
# A new commit rebuilds the largest crates. With this state that takes seconds, not ten minutes.
cargo check --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings

settle-target
df -h "$HOME" | tail -1
"$HOME/.local/bin/bcode" --version
