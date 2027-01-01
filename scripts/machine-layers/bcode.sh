#!/usr/bin/env bash
# Warm builds of the checkout this runs in, and that Bcode installed. Needs the layer in rust.sh.
set -euo pipefail

export PATH="$HOME/.local/bin:$HOME/.cargo/bin:/usr/local/cargo/bin:$PATH"
export MACHINE_BASE_BUILD=1

# Tools that this repository's checks require. They stay out of rust.sh so that the
# general Rust layer does not install Bcode-specific programs for other repositories.
clippier_version=0.5.0
nextest_version=0.9.155
taplo_version=0.10.0

optimized="$HOME/bcode-build"
tool_work=
cleanup() {
	[[ -z $tool_work ]] || rm -rf "$tool_work"
	rm -rf "$optimized"
}
trap cleanup EXIT

matches_version() {
	local binary=$1 name=$2 version=$3 output
	[[ -x $binary ]] || return 1
	output=$("$binary" --version 2>/dev/null) || return 1
	output=${output%%$'\n'*}
	[[ $output == "$name $version" || $output == "$name $version "* ]]
}

tool_present() {
	local name=$1 version=$2 directory
	for directory in "$HOME/.local/bin" "${CARGO_HOME:-$HOME/.cargo}/bin"; do
		matches_version "$directory/$name" "$name" "$version" && return 0
	done
	return 1
}

download() {
	curl --proto '=https' --tlsv1.2 -fsSL --retry 3 "$1" -o "$2"
}

verify_sha256() {
	printf '%s  %s\n' "$1" "$2" | sha256sum -c --strict --quiet -
}

install_tools() {
	local need_clippier=false need_nextest=false need_taplo=false
	tool_present clippier "$clippier_version" || need_clippier=true
	tool_present cargo-nextest "$nextest_version" || need_nextest=true
	tool_present taplo "$taplo_version" || need_taplo=true
	if [[ $need_clippier == false && $need_nextest == false && $need_taplo == false ]]; then
		return 0
	fi

	local arch nextest_target nextest_sha taplo_asset taplo_sha
	if [[ $need_nextest == true || $need_taplo == true ]]; then
		arch=$(uname -m)
		case $arch in
		x86_64)
			nextest_target=x86_64-unknown-linux-gnu
			nextest_sha=57a03a92e0777006803c182d1008645f63970ee1a6ccba205f06ae9971d3ded3
			taplo_asset=taplo-linux-x86_64.gz
			taplo_sha=8fe196b894ccf9072f98d4e1013a180306e17d244830b03986ee5e8eabeb6156
			;;
		aarch64 | arm64)
			nextest_target=aarch64-unknown-linux-gnu
			nextest_sha=5465383920850ab756b0f60e7fabac597413be404d0dc06eb1019553d8f579e5
			taplo_asset=taplo-linux-aarch64.gz
			taplo_sha=033681d01eec8376c3fd38fa3703c79316f5e14bb013d859943b60a07bccdcc3
			;;
		*)
			echo "error: no prebuilt tools for machine architecture $arch" >&2
			return 1
			;;
		esac
	fi

	tool_work=$(mktemp -d)
	mkdir -p "$HOME/.local/bin"

	if [[ $need_clippier == true ]]; then
		# No prebuilt clippier is published. Cargo verifies the crates.io checksum and
		# builds only the formatting command that the checks need.
		(cd "$tool_work" && CARGO_TARGET_DIR="$tool_work/clippier" cargo install --locked \
			--version "$clippier_version" clippier \
			--no-default-features --features format \
			--root "$HOME/.local" --force)
		matches_version "$HOME/.local/bin/clippier" clippier "$clippier_version"
	fi

	if [[ $need_nextest == true ]]; then
		download "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-$nextest_version/cargo-nextest-$nextest_version-$nextest_target.tar.gz" \
			"$tool_work/cargo-nextest.tar.gz"
		verify_sha256 "$nextest_sha" "$tool_work/cargo-nextest.tar.gz"
		mkdir "$tool_work/nextest"
		tar -xzf "$tool_work/cargo-nextest.tar.gz" -C "$tool_work/nextest"
		chmod +x "$tool_work/nextest/cargo-nextest"
		matches_version "$tool_work/nextest/cargo-nextest" cargo-nextest "$nextest_version"
		install -m 755 "$tool_work/nextest/cargo-nextest" "$HOME/.local/bin/cargo-nextest"
	fi

	if [[ $need_taplo == true ]]; then
		download "https://github.com/tamasfe/taplo/releases/download/$taplo_version/$taplo_asset" \
			"$tool_work/$taplo_asset"
		verify_sha256 "$taplo_sha" "$tool_work/$taplo_asset"
		gzip -dc "$tool_work/$taplo_asset" >"$tool_work/taplo"
		chmod +x "$tool_work/taplo"
		matches_version "$tool_work/taplo" taplo "$taplo_version"
		install -m 755 "$tool_work/taplo" "$HOME/.local/bin/taplo"
	fi
}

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
install_tools
trim-target
# What the machine runs is optimized: the daemon needs seconds otherwise for what then takes
# milliseconds. No later build starts from its files, so only the program stays. More units than a
# release has let the compilers use every core.
installed="$HOME/.local/state/machine-base-bcode"
rm -rf "$optimized"
if $pinned || [ ! -x "$HOME/.local/bin/bcode" ] || [ "$(cat "$installed" 2>/dev/null)" != "$(git rev-parse HEAD)" ]; then
	CARGO_TARGET_DIR="$optimized" cargo build --locked --release -p bcode \
		--features app,static-bundled-plugins --config 'profile.release.codegen-units=16'
	# A copy, so that building Bcode does not replace the one that is running.
	install -m 755 "$optimized/release/bcode" "$HOME/.local/bin/bcode"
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
