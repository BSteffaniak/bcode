#!/usr/bin/env bash
# Write the Homebrew formulas for a release into a tap.
#
#   scripts/homebrew-formula.sh <version> <directory with the release files> <tap> [releases URL]
#
# `bcode` follows the stable releases and `bcode-alpha` the newest of all, so a stable release
# writes both and a pre-release only the second. Nothing is committed or published here.
set -euo pipefail

version=$1 files=$2 tap=$3
releases=${4:-https://github.com/BSteffaniak/bcode/releases}
[[ "$version" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] ||
    { echo "a version looks like v1.2.3 or v1.2.3-alpha.1, not $version" >&2; exit 1; }

# The address and the checksum of the archive for a system.
source_for() {
    local archive="bcode-$version-$1" checksum
    read -r checksum _ <"$files/$archive.sha256"
    [[ "$checksum" =~ ^[0-9a-f]{64}$ ]] || { echo "no checksum in $archive.sha256" >&2; exit 1; }
    printf 'url "%s"\n      sha256 "%s"' "$releases/download/$version/$archive" "$checksum"
}

formula() {
    local class=$1 conflict=$2
    local mac_arm mac_intel linux_arm linux_intel
    mac_arm=$(source_for aarch64-apple-darwin.zip)
    mac_intel=$(source_for x86_64-apple-darwin.zip)
    linux_arm=$(source_for aarch64-unknown-linux-gnu.tar.gz)
    linux_intel=$(source_for x86_64-unknown-linux-gnu.tar.gz)
    cat <<EOF
# Written by scripts/homebrew-formula.sh of Bcode for each release. Changes here are lost.
class $class < Formula
  desc "Terminal-native coding agent"
  homepage "https://github.com/BSteffaniak/bcode"
  version "${version#v}"
  license "MPL-2.0"

  on_macos do
    depends_on macos: :ventura
    on_arm do
      $mac_arm
    end
    on_intel do
      $mac_intel
    end
  end

  on_linux do
    on_arm do
      $linux_arm
    end
    on_intel do
      $linux_intel
    end
  end

$conflict  def install
    libexec.install Dir["*"]
    bin.install_symlink libexec/"bcode"
  end

  test do
    assert_equal "bcode v#{version}", shell_output("#{bin}/bcode --version").strip
  end
end
EOF
}

because=', because: "both install `bcode`"'
mkdir -p "$tap/Formula"
if [[ "$version" != *-* ]]; then
    formula Bcode "  conflicts_with \"bcode-alpha\"$because"$'\n\n' >"$tap/Formula/bcode.rb"
fi
# Homebrew warns about a conflict with a formula that does not exist.
conflict=
[[ ! -e "$tap/Formula/bcode.rb" ]] || conflict="  conflicts_with \"bcode\"$because"$'\n\n'
formula BcodeAlpha "$conflict" >"$tap/Formula/bcode-alpha.rb"
