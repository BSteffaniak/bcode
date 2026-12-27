#!/bin/sh
# Install Bcode from its published releases, update it, or go back to the version before.
#
#   curl -fsSL https://raw.githubusercontent.com/BSteffaniak/bcode/master/scripts/install.sh | sh
#
# `bcode update` runs this same script. Each version has a directory of its own, and one link says
# which is used, so all files of a version change together:
#
#   <root>/versions/<version>/   the files of a release
#   <root>/bcode                 link to the program in use
#   <root>/previous              link to the program before it
#   <root>/channel               stable or alpha, once one was chosen
#   <root>/.lock/                there while a version is changed
#   <bin>/bcode                  link to <root>/bcode
#
# Everything is a function, so that a download of this script that breaks off does nothing.
set -eu

usage() {
    cat <<'EOF'
Install or update Bcode from its published releases.

  --channel stable|alpha   which releases to follow; alpha is the newest of all
  --version vX.Y.Z         this version instead of the newest
  --check                  only tell whether there is a newer version
  --rollback               go back to the version used before

Environment:
  BCODE_INSTALL_ROOT       where the files go (~/.local/lib/bcode-releases)
  BCODE_INSTALL_BIN        directory in PATH for the command (~/.local/bin)
  BCODE_RELEASES_URL       another place with the releases, for example a mirror
  BCODE_RELEASES_API       the list of the releases there
EOF
}

say() { printf '%s\n' "$*"; }
fail() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

# fetch <url> <file> [curl option]...
fetch() {
    from=$1 to=$2
    shift 2
    # A redirect must not lead from an encrypted connection to a plain one.
    case $from in https:*) set -- --proto '=https' "$@" ;; esac
    curl -fSL --retry 2 --connect-timeout 30 "$@" -o "$to" "$from"
}

# Read versions, print them from the oldest to the newest by the rules of semantic versions.
sort_versions() {
    awk '{
        version = substr($0, 2)
        dash = index(version, "-")
        numbers = dash ? substr(version, 1, dash - 1) : version
        split(numbers, part, ".")
        key = sprintf("%010d%010d%010d", part[1], part[2], part[3])
        # "~" sorts after all else: a version comes after its own pre-releases.
        if (!dash) key = key "~"
        else {
            count = split(substr(version, dash + 1), part, ".")
            for (i = 1; i <= count; i++)
                key = key " " (part[i] ~ /^[0-9]+$/ ? sprintf("0%010d", part[i]) : "1" part[i])
        }
        print key "\t" $0
    }' | LC_ALL=C sort | cut -f 2
}

# The names become parts of paths and addresses, so nothing else is let through.
only_versions() {
    grep -E '^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$' || true
}

newest_release() {
    fetch "$api" "$new/releases" -s ||
        fail "could not read the list of releases; nothing was changed"
    tr ',{}' '\n\n\n' <"$new/releases" |
        sed -n 's/^.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*$/\1/p' |
        only_versions | sort_versions >"$new/versions"
    if [ "$channel" = stable ]; then
        grep -v -- - "$new/versions" | tail -n 1
    else
        tail -n 1 "$new/versions"
    fi
}

find_target() {
    system=$(uname -s) machine=$(uname -m)
    # A shell that Rosetta translates says x86_64.
    if [ "$system $machine" = "Darwin x86_64" ] &&
        [ "$(sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ]; then
        machine=arm64
    fi
    case "$system $machine" in
    "Linux x86_64") target=x86_64-unknown-linux-gnu.tar.gz ;;
    "Linux aarch64" | "Linux arm64") target=aarch64-unknown-linux-gnu.tar.gz ;;
    "Darwin x86_64") target=x86_64-apple-darwin.zip ;;
    "Darwin arm64") target=aarch64-apple-darwin.zip ;;
    *) fail "there is no Bcode for $system $machine that this script can install" ;;
    esac
}

# Print the version that a link of the installation leads to.
linked() {
    link=$(readlink "$root/$1" 2>/dev/null) || return 0
    link=${link#versions/}
    printf '%s\n' "${link%/bcode}" | only_versions
}

# Whether a program starts, whatever the configuration here is: Bcode reads it even for this.
runs() {
    [ "$(cd "$new" && env -i HOME="$new" PATH="$PATH" "$1/bcode" --version \
        </dev/null 2>"$new/output")" = "bcode $2" ]
}

# point <link> <target>: `mv` replaces the link in one step, since it leads to a file.
point() {
    ln -s "$2" "$new/link"
    mv -f "$new/link" "$1"
}

# Put the files of a release into a new directory, and check them before they are used.
download() {
    archive="bcode-$1-$target"
    say "Downloading Bcode $1"
    fetch "$releases/download/$1/$archive.sha256" "$new/checksum" -s ||
        fail "could not download the checksum of Bcode $1; nothing was changed"
    if [ -t 2 ]; then show=--progress-bar; else show=-s; fi
    fetch "$releases/download/$1/$archive" "$new/archive" "$show" ||
        fail "could not download Bcode $1; nothing was changed"
    read -r expected _ <"$new/checksum" || true
    if command -v sha256sum >/dev/null; then
        actual=$(sha256sum <"$new/archive")
    else
        actual=$(shasum -a 256 <"$new/archive")
    fi
    [ "${actual%% *}" = "$expected" ] ||
        fail "the download of Bcode $1 does not match its checksum; nothing was changed"
    mkdir "$new/files"
    case $archive in
    *.zip) unzip -q "$new/archive" -d "$new/files" ;;
    *) tar -xzof "$new/archive" -C "$new/files" ;;
    esac || fail "could not unpack Bcode $1; nothing was changed"
    rm "$new/archive"
    chmod 755 "$new/files" "$new/files/bcode"
    : >"$new/files/$mark"
    if ! runs "$new/files" "$1"; then
        cat "$new/output" >&2
        fail "Bcode $1 does not run on this system; nothing was changed"
    fi
    if [ -e "$root/versions/$1" ]; then
        [ -e "$root/versions/$1/$mark" ] ||
            fail "$root/versions/$1 is not from this script; move it away. Nothing was changed"
        rm -rf "${root:?}/versions/$1"
    fi
    mv "$new/files" "$root/versions/$1"
}

# Use a version that is in place. Of those that this script installed, keep it and the one before.
use_version() {
    if [ -n "$installed" ] && [ "$installed" != "$1" ]; then
        point "$root/previous" "versions/$installed/bcode"
    fi
    point "$root/bcode" "versions/$1/bcode"
    kept=$(linked previous)
    for directory in "$root/versions"/*; do
        case ${directory##*/} in
        "$1" | "$kept") ;;
        *) [ ! -e "$directory/$mark" ] || rm -rf "$directory" ;;
        esac
    done
}

recorded_channel() {
    case $(cat "$root/channel" 2>/dev/null || true) in
    stable) echo stable ;;
    alpha) echo alpha ;;
    esac
}

# Other programs keep their versions in a directory of this name too.
check_root() {
    [ -z "$(linked bcode)$(recorded_channel)" ] || return 0
    for directory in "$root/versions"/*; do
        # An installation that was interrupted before its link leaves a version with the mark.
        if [ -e "$directory" ] && [ ! -e "$directory/$mark" ]; then
            fail "$root has versions of another program; set BCODE_INSTALL_ROOT to another directory"
        fi
    done
}

# Only one may change the versions at a time: `mkdir` succeeds for one of them.
take_lock() {
    lock=$root/.lock
    if ! mkdir "$lock" 2>/dev/null; then
        holder=$(cat "$lock/holder" 2>/dev/null || true)
        abandoned "$holder" && mkdir "$lock/after-${holder%% *}" 2>/dev/null &&
            # Unless somebody else took it over, and it is a new one by now.
            [ "$(cat "$lock/holder" 2>/dev/null || true)" = "$holder" ] ||
            fail "another installation or update is changing $root; try again when it is done. If there is none, remove $lock"
    fi
    locked=yes
    printf '%s\n' "$$ $(uname -n)" >"$lock/holder"
}

# Whether the process that took the lock is gone. One on another machine cannot be seen.
abandoned() {
    if [ -z "$1" ]; then
        # It ended right after `mkdir`, or it is about to write its name.
        [ -n "$(find "$lock" -prune -mmin +10 2>/dev/null)" ]
        return
    fi
    [ "${1#* }" = "$(uname -n)" ] || return 1
    ! kill -0 "${1%% *}" 2>/dev/null && ! ps -p "${1%% *}" >/dev/null 2>&1
}

clean_up() {
    # In one step, so that nobody finds a lock that is half gone.
    [ -z "$locked" ] || mv "$lock" "$new/lock"
    rm -rf "$new"
}

check_command() {
    [ -e "$bin/bcode" ] || [ -L "$bin/bcode" ] || return 0
    case $(readlink "$bin/bcode" || true) in
    # The second is what `bcode machine` installs.
    "$root/bcode" | ../lib/bcode/bcode) ;;
    *) fail "$bin/bcode exists and is not from this script; move it away, or set BCODE_INSTALL_BIN to another directory" ;;
    esac
}

link_command() {
    mkdir -p "$bin"
    point "$bin/bcode" "$root/bcode"
    say "The command is $bin/bcode, its files are in $root"
    case ":$PATH:" in
    *":$bin:"*)
        found=$(command -v bcode || true)
        [ "$found" = "$bin/bcode" ] ||
            say "$bin is in PATH, but \`bcode\` starts $found, which comes first"
        ;;
    *)
        say "$bin is not in PATH. Add this line to the startup file of your shell:"
        say "  export PATH=\"$bin:\$PATH\""
        ;;
    esac
}

go_back() {
    before=$(linked previous)
    if [ -z "$before" ] || [ "$before" = "$installed" ]; then
        fail "no version from before is kept in $root"
    fi
    runs "$root/versions/$before" "$before" ||
        fail "the version from before, $before, does not run; nothing was changed"
    use_version "$before"
    say "Went back from Bcode $installed to $before"
    say "$still_running"
}

main() {
    channel='' version='' action=install link=yes locked='' mark=.bcode-release
    while [ $# -gt 0 ]; do
        case $1 in
        --channel | --version)
            [ $# -gt 1 ] || fail "$1 needs a value"
            if [ "$1" = --channel ]; then channel=$2; else version=$2; fi
            shift
            ;;
        --check) action=check ;;
        --rollback) action=rollback ;;
        # For `bcode update`: the command in PATH stays as it is.
        --no-link) link=no ;;
        -h | --help)
            usage
            exit 0
            ;;
        *) fail "unknown option $1; --help lists the options" ;;
        esac
        shift
    done
    case $channel in
    '' | stable | alpha) ;;
    *) fail "the channels are stable and alpha, not $channel" ;;
    esac
    if [ -n "$version" ] && [ "$(printf '%s\n' "$version" | only_versions)" != "$version" ]; then
        fail "a version looks like v1.2.3 or v1.2.3-alpha.1, not $version"
    fi

    [ -n "${HOME:-}" ] || fail "HOME is not set"
    root=${BCODE_INSTALL_ROOT:-$HOME/.local/lib/bcode-releases}
    bin=${BCODE_INSTALL_BIN:-$HOME/.local/bin}
    case $root$bin in
    *'
'*) fail "the directories must not contain line breaks" ;;
    esac
    case $root in /*) ;; *) fail "BCODE_INSTALL_ROOT must be an absolute path" ;; esac
    case $bin in /*) ;; *) fail "BCODE_INSTALL_BIN must be an absolute path" ;; esac
    releases=${BCODE_RELEASES_URL:-https://github.com/BSteffaniak/bcode/releases}
    api=${BCODE_RELEASES_API:-https://api.github.com/repos/BSteffaniak/bcode/releases?per_page=100}
    still_running="What runs already keeps its version, with its sessions. Start bcode again to use this one."

    find_target
    [ "$link" = no ] || [ "$action" != install ] || check_command
    command -v curl >/dev/null || fail "this needs curl"
    case $target in
    *.zip) command -v unzip >/dev/null || fail "this needs unzip" ;;
    esac
    command -v sha256sum >/dev/null || command -v shasum >/dev/null ||
        fail "this needs sha256sum or shasum"

    umask 022
    check_root
    # Beside the versions, so that moving files into place is one step.
    mkdir -p "$root/versions"
    # What was left long ago. Others that run now remove theirs meanwhile, which is no failure.
    find "$root" -maxdepth 1 -name '.new.*' -mmin +1440 -exec rm -rf {} + 2>/dev/null || true
    new=$(mktemp -d "$root/.new.XXXXXX")
    trap clean_up EXIT
    trap 'exit 1' HUP INT TERM
    [ "$action" = check ] || take_lock
    installed=$(linked bcode)

    if [ "$action" = rollback ]; then
        go_back
        return
    fi

    given=$channel fallback=no
    [ -n "$channel" ] || channel=$(recorded_channel)
    if [ -z "$channel" ]; then
        channel=stable
        case $installed in '' | *-*) fallback=yes ;; esac
    fi
    wanted=$version
    if [ -z "$wanted" ]; then
        wanted=$(newest_release)
        if [ -z "$wanted" ] && [ "$fallback" = yes ]; then
            channel=alpha
            wanted=$(newest_release)
            [ -z "$wanted" ] || say "There is no stable release yet, so this takes the newest alpha"
        fi
        [ -n "$wanted" ] || fail "there is no release in the $channel channel; nothing was changed"
        if [ -n "$installed" ] && [ "$installed" != "$wanted" ] &&
            [ "$(printf '%s\n' "$installed" "$wanted" | sort_versions | tail -n 1)" = "$installed" ]; then
            say "Bcode $installed is newer than $wanted, the newest in the $channel channel"
            wanted=$installed
        fi
    fi

    if [ "$action" = check ]; then
        if [ "$installed" = "$wanted" ]; then
            say "Bcode $installed is up to date (channel $channel)"
        else
            say "Bcode $wanted is available (channel $channel); installed is ${installed:-none}"
            say "$releases/tag/$wanted"
        fi
        return
    fi

    if [ "$installed" = "$wanted" ] && runs "$root/versions/$wanted" "$wanted"; then
        say "Bcode $wanted is installed (channel $channel)"
    else
        [ -z "$installed" ] || say "Bcode $installed -> $wanted (channel $channel)"
        # After going back, the newer version is still there.
        runs "$root/versions/$wanted" "$wanted" || download "$wanted"
        use_version "$wanted"
        say "Installed Bcode $wanted"
        [ -z "$installed" ] || say "$still_running"
    fi
    # Only a choice is recorded, so that the others move to the first stable release.
    if [ -n "$given" ]; then
        printf '%s\n' "$given" >"$new/channel"
        mv -f "$new/channel" "$root/channel"
    fi
    [ "$link" = no ] || link_command
}

main "$@"
