#!/bin/bash
# Paid manual test after publication, with trusted static v2 and Boat executables.
# --live-existing: local Boat HOME and a private copy of the saved R2 store only.
# --live-boat: empty dedicated account and test bucket; S3 login probes writes
# and deletes. Supply TEST_BOAT_API_KEY, TEST_STORE_URL, TEST_STORE_ACCESS_KEY_ID
# and TEST_STORE_SECRET_ACCESS_KEY. Neither mode uses the base machine.
set +x
set -euo pipefail
umask 077
fail() { echo "$*" >&2; exit 1; }
[[ $# == 6 && ( $1 == --live-boat || $1 == --live-existing ) ]] || fail "Usage: $0 (--live-boat|--live-existing) /absolute/test/bcode /absolute/boat BCODE_SHA BMUX_SHA RUST_VERSION"
[[ $6 =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail 'Expected pinned Rust version (major.minor.patch)'
for bin in "$2" "$3"; do [[ $bin == /* && -f $bin && -x $bin ]] || fail 'Expected absolute executable'; done
[[ $4 =~ ^[0-9a-f]{40}$ && $5 =~ ^[0-9a-f]{40}$ ]] || fail 'Expected full published revisions'
if [[ $1 == --live-existing ]]; then
    store=${XDG_CONFIG_HOME:-$HOME/.config}/bcode/s3-store.json
    [[ $HOME == /* && $store == /* && -f $store && ! -L $store && -O $store ]] || fail 'Expected a local saved R2 store'
else
    : "${TEST_BOAT_API_KEY:?}" "${TEST_STORE_ACCESS_KEY_ID:?}" "${TEST_STORE_SECRET_ACCESS_KEY:?}"
    [[ ${TEST_STORE_URL:-} =~ ^https://[a-zA-Z0-9.-]+/[a-zA-Z0-9._-]+$ ]] || fail 'Expected HTTPS test bucket'
fi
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
# Only this script may delete. Recheck the creation receipt and live identity
# immediately before deletion; never retry an ambiguous destructive operation.
provider() { isolated COMPOSITION_CONTROL=1 "$work/bin/boat" "$@" 2>/dev/null; }
remove_owned() {
    [[ -n $name && -e $work/receipt ]] || return 0
    [[ ! -e $work/deleting ]] || return 1
    provider cleanup "$name" </dev/null >/dev/null || return 1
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
mkdir bin state config config/bcode
if [[ $1 == --live-existing ]]; then
    cat "$store" >config/bcode/s3-store.json
    "$jq" -e '.address | test("^https://[a-zA-Z0-9.-]+[.]r2[.]cloudflarestorage[.]com/[a-z0-9-]+$")' \
        config/bcode/s3-store.json >/dev/null 2>&1 || fail 'Expected an R2 bucket'
    printf '%s\n' "$HOME" >boat-home
else
    printf '%s\n' "$TEST_BOAT_API_KEY" >key
fi
printf '%s\n' "$boat" >program
ln -s "$jq" bin/jq
cat >bin/boat <<'EOF'
#!/bin/bash
set -euC -o pipefail
work=$HOME
real() {
    local program
    program=$(cat "$work/program")
    if [[ -f $work/boat-home ]]; then
        env -i HOME="$(cat "$work/boat-home")" PATH=/usr/bin:/bin BOAT_NO_UPDATE=1 "$program" "$@"
    else
        BOAT_API_KEY="$(cat "$work/key")" "$program" "$@"
    fi
}
receipt() {
    jq -ers '[.[] | select(.event == "created") | .id] | select(length == 1) |
        .[0] | select(test("^bx_[A-Za-z0-9]+\\z"))' "$work/receipt"
}
verified() {
    local id expected
    id=$(receipt) || return 1
    expected=$(cat "$work/name") || return 1
    [[ $1 == "$id" && $expected =~ ^compose-[a-zA-Z0-9]+-(rust|bcode|bmux|dev)$ ]] || return 1
    real info "$id" --json </dev/null | jq -ces --arg id "$id" --arg name "$expected" '
        select(length == 1) | .[0] | select(.sandbox | .id == $id and .name == $name and .labels.machine == "managed")'
}
case $1 in
    new)
        [[ $# -ge 11 ]] || exit 1
        name=$(cat "$work/name")
        [[ $5 == "$name" && ${*:1:10} == "new --count 1 --name $name --no-env --ttl 1800 --label machine=managed" ]] || exit 1
        # Reconstruct the allowlisted arguments. Noclobber admits a single attempt.
        shift 10
        # Placement adds a validated attempt label before the optional size.
        if [[ $1 == --label && ${2:-} =~ ^attempt=[a-z][a-z0-9]{0,31}$ ]]; then
            attempt=$2
            shift 2
        else
            attempt=
        fi
        [[ $# == 1 && $1 == --json || $# == 3 && $1 == --type && $2 =~ ^[a-zA-Z0-9._-]+$ && $3 == --json ]] || exit 1
        if [[ -n $attempt ]]; then set -- --label "$attempt" "$@"; fi
        real new --count 1 --name "$name" --no-env --ttl 1800 --label machine=managed "$@" >"$work/receipt"
        receipt >/dev/null
        cat "$work/receipt" ;;
    list)
        if [[ ! -e $work/receipt ]]; then echo '{"sandboxes":[]}'
        else verified "$(receipt)" | jq -c '{sandboxes:[.sandbox]}'; fi ;;
    limits) real limits --json ;;
    info) verified "$2" ;;
    ssh)
        shift
        if [[ $1 == --no-update ]]; then shift; fi
        [[ $# == 2 && -n $2 && $2 != -* ]] || exit 1
        verified "$1" >/dev/null || exit 1
        real ssh --no-update "$1" "$2" ;;
    receipt) receipt ;;
    cleanup)
        [[ ${COMPOSITION_CONTROL:-} == 1 && $2 == "$(cat "$work/name")" ]] || exit 1
        id=$(receipt) || exit 1
        verified "$id" >/dev/null || exit 1
        : >"$work/deleting"
        real delete "$id" --yes --json ;;
    preflight)
        [[ -f $work/key ]] || exit 1
        real list --all --json | jq -e '.sandboxes == [] and .pageInfo.hasMore != true' >/dev/null ;;
    *) exit 1 ;;
esac
EOF
chmod 700 bin/boat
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
bc machine layers-report --help >/dev/null 2>&1 || fail 'Expected a v2 test executable'
if [[ $1 == --live-boat ]]; then
    provider preflight || fail 'Expected empty test account'
    printf '%s\n%s\n' "$TEST_STORE_ACCESS_KEY_ID" "$TEST_STORE_SECRET_ACCESS_KEY" | bc s3-store login "$TEST_STORE_URL" >/dev/null 2>&1 || fail 'Store login failed'
fi
started=true
if ! bc machine layers-report </dev/null >report 2>report-error; then
    if grep -Eqi 'config|toml' report-error; then fail 'Layer report failed: check test configuration'; fi
    if grep -Eqi 'connect|daemon|server' report-error; then fail 'Layer report failed: connection problem'; fi
    fail 'Could not read layer report'
fi
"$jq" -e '.dry_run and (.builds | type=="array")' report >/dev/null 2>&1 || fail 'Missing build list in layer report'
"$jq" -e --arg b "$4" --arg m "$5" --arg rust "$6" '
    .builds | any(.layer=="rust" and .input==$rust) and any(.layer=="bcode" and .revision==$b) and
    any(.layer=="bmux" and .revision==$m)' report >/dev/null 2>&1 || fail 'Publish matching v2 builds first'
for profile in rust bcode bmux dev; do
    case $profile in
        rust) want=rust ;;
        dev) want='rust, bcode, bmux' ;;
        *) want="rust, $profile" ;;
    esac
    rm -f receipt deleting
    name="compose-${work##*.}-$profile"
    echo "$name" >name
    echo "Testing $name"
    bc machine create "$name" --provider boat --profile "$profile" --hours 0.5 </dev/null >log 2>&1 || fail 'Create failed'
    id=$(provider receipt) || fail 'Missing creation receipt'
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
    remove_owned || exit 1
done
