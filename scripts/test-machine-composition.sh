#!/bin/bash
# Paid, manual test only. Use a trusted static v2 build, an empty dedicated Boat
# account (create/read/ssh/delete), and a dedicated test bucket AFTER publishing
# matching v2 layers. Freeze publication during the test. S3 login probes writes
# and deletes. Never use the scoped base key, personal config or agent sign-ins.
# TEST_BOAT_API_KEY, TEST_STORE_URL, TEST_STORE_ACCESS_KEY_ID and
# TEST_STORE_SECRET_ACCESS_KEY must be supplied by the test secret store.
set +x
set -euo pipefail
umask 077
fail() { echo "$*" >&2; exit 1; }
[[ $# == 6 && $1 == --live-boat ]] || fail "Usage: $0 --live-boat /absolute/test/bcode /absolute/boat BCODE_SHA BMUX_SHA RUST_VERSION"
[[ $6 =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail 'Expected pinned Rust version (major.minor.patch)'
for bin in "$2" "$3"; do [[ $bin == /* && -f $bin && -x $bin ]] || fail 'Expected absolute executable'; done
[[ $4 =~ ^[0-9a-f]{40}$ && $5 =~ ^[0-9a-f]{40}$ ]] || fail 'Expected full published revisions'
: "${TEST_BOAT_API_KEY:?}" "${TEST_STORE_ACCESS_KEY_ID:?}" "${TEST_STORE_SECRET_ACCESS_KEY:?}"
[[ ${TEST_STORE_URL:-} =~ ^https://[a-zA-Z0-9.-]+/[a-zA-Z0-9._-]+$ ]] || fail 'Expected HTTPS test bucket'
root=$(cd "$(dirname "$0")/.." && pwd -P)
[[ $root =~ ^/[a-zA-Z0-9_./-]+$ ]] || fail 'Use a simple checkout path'
jq=$(type -P jq)
work=$(mktemp -d /tmp/bcode-composition.XXXXXXXXXX)
client=$2
boat=$3
config=$work/bcode.toml
name=
started=false
isolated() {
    env -i HOME="$work" XDG_CONFIG_HOME="$work/config" XDG_STATE_HOME="$work/state" \
        BCODE_STATE_DIR="$work/state/bcode" BCODE_CONFIG="$config" PATH="$work/bin:/usr/bin:/bin" \
        BOAT_NO_UPDATE=1 "$@"
}
bc() {
    isolated "$client" --config-only "$config" --state-root "$work/state/bcode" --no-credential-discovery "$@"
}
# Only the Boat subprocess gets its key. Capture the creation receipt, not a
# name lookup. Do not let automatic retries, fork, snapshot or delete through.
provider() { isolated "$work/bin/provider" "$@"; }
owned_id() {
    local id
    id=$("$jq" -ers '[.[] | select(.event == "created") | .id] | select(length == 1) | .[0] | select(test("^bx_[A-Za-z0-9]+$"))' "$work/receipt") || return 1
    provider info "$id" --json | "$jq" -e --arg id "$id" --arg name "$name" '
        .sandbox | .id == $id and .name == $name and .labels.machine == "managed"' >/dev/null || return 1
    echo "$id"
}
remove_owned() {
    local id
    [[ -n $name && -e $work/receipt ]] || return 0
    id=$(owned_id) || return 1
    provider delete "$id" --yes --json >/dev/null || return 1
    name=
}
finish() {
    local rc=$?
    trap - EXIT
    trap '' INT TERM HUP
    if ! remove_owned; then echo "Cleanup unconfirmed: inspect $name in the test account" >&2; rc=1; fi
    if $started; then bc server stop >/dev/null 2>&1 || rc=1; fi
    rm -rf -- "$work"
    exit "$rc"
}
trap finish EXIT
trap 'exit 1' INT TERM HUP
cd "$work"
mkdir bin state config
printf '%s\n' "$TEST_BOAT_API_KEY" >key
printf '%s\n' "$boat" >program
cat >bin/provider <<'EOF'
#!/bin/bash
set -eu
key=$(cat "$HOME/key")
export BOAT_API_KEY="${key:?}"
exec "$(cat "$HOME/program")" "$@"
EOF
cat >bin/boat <<'EOF'
#!/bin/bash
set -euC
case $1 in
    new)
        [[ ${*:1:10} == "new --count 1 --name $(cat "$HOME/name") --no-env --ttl 1800 --label machine=managed" ]]
        [[ $# == 11 && ${11} == --json || $# == 13 && ${11} == --type && ${12} != -* && ${13} == --json ]]
        "$HOME/bin/provider" "$@" >"$HOME/receipt"
        cat "$HOME/receipt" ;;
    info|limits|list|ssh) exec "$HOME/bin/provider" "$@" ;;
    *) exit 1 ;;
esac
EOF
chmod 700 bin/*
# Share the publisher's recipes, not its profile, base, or sign-ins.
cat >"$config" <<'EOF'
[plugins.config."bcode.machines"]
provider = "boat"
store = "s3"
inherit = false
git_author = false
github = "none"
claude = "none"
delete_for_limits = false
EOF
sed -n '/^\[plugins.config."bcode.machines".layers.rust\]/,$p' "$root/scripts/machine-layers/ci.toml.in" |
    sed -e '/^\[plugins.config."bcode.machines".profiles\./,$d' -e "s|@ROOT@|$root|g;s/@BCODE@/$4/g;s/@BMUX@/$5/g;s/@RUST@/$6/g" >>"$config"
if grep -Eq '@[A-Z_]+@|copy_of' "$config"; then fail 'Review publisher template before rollout'; fi
for profile in rust bcode bmux dev; do
    layers="\"$profile\""
    if [[ $profile == dev ]]; then layers='"bcode", "bmux"'; fi
    printf '\n[plugins.config."bcode.machines".profiles.%s]\nlayers = [%s]\n' "$profile" "$layers" >>"$config"
done
shasum -a 256 "$client"
bc machine layers-report --help >/dev/null
provider list --all --json | "$jq" -e '.sandboxes == []' >/dev/null || fail 'Expected empty test account'
printf '%s\n%s\n' "$TEST_STORE_ACCESS_KEY_ID" "$TEST_STORE_SECRET_ACCESS_KEY" | bc s3-store login "$TEST_STORE_URL" >/dev/null
started=true
bc machine layers-report </dev/null | "$jq" -e --arg b "$4" --arg m "$5" '
    .dry_run and (.builds | any(.layer=="rust") and any(.layer=="bcode" and .revision==$b) and
    any(.layer=="bmux" and .revision==$m))' >/dev/null || fail 'Publish matching v2 builds first'
for profile in rust bcode bmux dev; do
    case $profile in
        rust) want=rust ;;
        dev) want='rust, bcode, bmux' ;;
        *) want="rust, $profile" ;;
    esac
    rm -f receipt
    name="compose-${work##*.}-$profile"
    echo "$name" >name
    echo "Testing $name"
    bc machine create "$name" --composable --provider boat --profile "$profile" --plain --hours 0.5 </dev/null >log 2>&1 || fail 'Create failed'
    id=$(owned_id)
    grep -Fxq "$name: restoring independent layers: $want" log || fail 'Not an exact v2 restore'
    for layer in ${want//,/}; do
        grep -Fxq "$name: layer $layer is already there" log || fail "$layer rebuilt"
    done
    provider ssh "$id" "bash -se -- $profile $4 $5 $6" >probe <<'CHECK'
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:/usr/local/cargo/bin:$PATH"
notes="${XDG_STATE_HOME:-$HOME/.local/state}/bcode/machine-layers"
test -s "$notes/rust"
test -x "$HOME/.local/bin/rustc-slots"
test "$(cat "$HOME/.cargo/.machine-rust-toolchain")" = "$4"
compiler=$(rustup run "$4" rustc --version)
[[ $compiler == "rustc $4 "* ]] || exit 1
rustup run "$4" cargo --version
check() {
    local app=$1 rev=$2 profile=$3 bin="$HOME/.local/bin/$1" mark="$HOME/.local/state/machine-base-$1"
    if [[ $profile == dev || $profile == "$app" ]]; then
        test -s "$notes/$app"
        test "$(cat "$mark")" = "$rev"
        test -x "$bin" && test ! -L "$bin" || exit 1
        "$bin" --version
    else
        # Setup may install its own Bcode launcher even without the bcode layer.
        test ! -e "$notes/$app"
        test ! -e "$mark"
        test ! -e "$HOME/$app"
        [[ ! -e $bin || ( $app == bcode && $bin -ef $HOME/.local/lib/bcode/bcode ) ]]
    fi
}
check bcode "$2" "$1"
check bmux "$3" "$1"
echo "verified $1"
CHECK
    grep -Fxq "verified $profile" probe || fail 'Missing remote verification'
    remove_owned
done
