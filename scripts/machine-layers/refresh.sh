#!/usr/bin/env bash
# Runs only on the ephemeral master runner. Never print remote output or presigned links.
set -euo pipefail
umask 077
work="$RUNNER_TEMP/machine-base"
export PATH="$work:$PATH"
if [[ $1 == cleanup ]]; then
    [[ -f $work/owned ]] || exit 0
    state=$(boat info "$BOAT_BASE_ID" --json | jq -er '.sandbox.state')
    case $state in stopped|stopping) ;; *) boat stop "$BOAT_BASE_ID" >/dev/null ;; esac
    exit 0
fi
mkdir -p "$work"
url='https://boat.dev/api/boat/cli/download?platform=linux-x64&channel=prod'
curl -fsSL --retry 3 "$url&integrity=sha256" -o "$work/sums"
curl -fsSL --retry 3 "$url" -o "$work/boat-linux-x64"
(cd "$work" && grep -E '^[a-f0-9]{64}  boat-linux-x64$' sums | sha256sum -c --strict -)
mv "$work/boat-linux-x64" "$work/boat"
chmod 700 "$work/boat"
boat list --all --json | jq -e --arg id "$BOAT_BASE_ID" '
    .sandboxes | length == 1 and .[0].id == $id and .[0].name == "base" and
    .[0].labels.machine == "managed" and .[0].state == "stopped"' >/dev/null || {
    echo 'Expected only the stopped, scoped base. Not touching it.' >&2; exit 1;
}
if [[ -z ${STORE_URL:-} || -z ${AWS_ACCESS_KEY_ID:-} || -z ${AWS_SECRET_ACCESS_KEY:-} ]]; then
    echo '::notice::Boat access verified. Finish R2 setup before publishing.'
    [[ $1 == plan && ( ${GITHUB_EVENT_NAME:-} == schedule || ${CHECK_ONLY:-} == true ) ]] && exit 0
    exit 1
fi
[[ $STORE_URL =~ ^https://[a-z0-9.-]+\.r2\.cloudflarestorage\.com/[a-z0-9-]+$ ]]
bucket=${STORE_URL##*/}
store() { local operation=$1; shift; aws s3api "$operation" --bucket "$bucket" --endpoint-url "${STORE_URL%/*}" "$@"; }
index='packs/rust+bcode+bmux/index.json'
marker='packs/rust+bcode+bmux/boat-revisions.json'
read_pack() {
    store get-object --key "$index" "$work/index" >/dev/null
    jq -er 'select(.version == 1) | [.systems[] | select(.provider == "boat") | .parts.id] | select(length == 1) | .[0]' "$work/index"
}
# GITHUB_RUN_ID and GITHUB_SHA survive both full and single-job retries.
[[ $GITHUB_SHA =~ ^[a-f0-9]{40}$ && $GITHUB_RUN_ID =~ ^[0-9]+$ ]]
plan="machine-base/plans/$GITHUB_RUN_ID.json"
pack=$(read_pack)
if store get-object --key "$plan" "$work/plan" >/dev/null 2>"$work/error"; then
    bmux=$(jq -er --arg b "$GITHUB_SHA" 'select(.bcode==$b) | .bmux' "$work/plan")
    [[ $bmux =~ ^[a-f0-9]{40}$ ]] || exit 1
else
    if [[ $1 != plan ]] || ! grep -q 'NoSuchKey' "$work/error"; then
        echo '::error::Cannot read the pinned refresh plan'; exit 1
    fi
    bmux=$(git ls-remote --exit-code https://github.com/BSteffaniak/bmux.git refs/heads/master | cut -f1)
    [[ $bmux =~ ^[a-f0-9]{40}$ ]] || exit 1
    jq -n --arg b "$GITHUB_SHA" --arg m "$bmux" --arg p "$pack" \
        '{bcode:$b,bmux:$m,pack:$p}' >"$work/plan"
    store put-object --key "$plan" --if-none-match '*' --body "$work/plan" >/dev/null
fi
# Do not overwrite a newer publication, including after a lost acknowledgement.
refresh=true
if ! jq -e --arg p "$pack" '.pack==$p' "$work/plan" >/dev/null; then
    echo '::notice::The Boat pack has changed since planning; skipping this retry.'
    refresh=false
elif store get-object --key "$marker" "$work/previous" >/dev/null 2>"$work/error"; then
    if jq -e --argjson n "$GITHUB_RUN_NUMBER" '(.run_number // 0) > $n' "$work/previous" >/dev/null; then
        echo '::notice::A newer run already published.'
        refresh=false
    elif [[ ${FORCE:-} != true ]] && jq -e --arg b "$GITHUB_SHA" --arg m "$bmux" --arg p "$pack" \
        '.bcode==$b and .bmux==$m and .pack==$p' "$work/previous" >/dev/null; then refresh=false; fi
else
    grep -q 'NoSuchKey' "$work/error" || { echo 'Cannot read revision marker'; exit 1; }
fi
echo "Bcode $GITHUB_SHA, BMUX $bmux, refresh: $refresh"
if [[ $1 == plan ]]; then
    echo "refresh=$refresh" >>"$GITHUB_OUTPUT"
    exit 0
fi
[[ $1 == publish ]] || exit 1
[[ $refresh == true ]] || exit 0
export XDG_CONFIG_HOME="$work/config" BCODE_STATE_DIR="$work/state"
mkdir -p "$XDG_CONFIG_HOME/bcode"
sed -e "s|@ROOT@|$GITHUB_WORKSPACE|g" -e "s/@BCODE@/$GITHUB_SHA/g" -e "s/@BMUX@/$bmux/g" \
    scripts/machine-layers/ci.toml.in >"$XDG_CONFIG_HOME/bcode/bcode.toml"
printf '%s\n%s\n' "$AWS_ACCESS_KEY_ID" "$AWS_SECRET_ACCESS_KEY" | bcode s3-store login "$STORE_URL" >/dev/null
# Only the S3 plugin needs the key. Do not pass it to remote layer scripts.
touch "$work/owned"
if ! env -u AWS_ACCESS_KEY_ID -u AWS_SECRET_ACCESS_KEY -u STORE_URL \
    bcode machine prepare boat/base --profile dev --again --yes --hours 4 >"$work/build.log" 2>&1; then
    echo '::error::Preparation failed. Check the base, disk space and whether master moved.'
    grep -Eo '^base: layer [a-z]+ \([0-9]+ of [0-9]+\)' "$work/build.log" || true
    exit 1
fi
new=$(read_pack)
[[ $new != "$pack" ]] || { echo '::error::Preparation did not publish a new Boat pack'; exit 1; }
jq -n --arg b "$GITHUB_SHA" --arg m "$bmux" --arg p "$new" --argjson n "$GITHUB_RUN_NUMBER" \
    '{bcode:$b,bmux:$m,pack:$p,run_number:$n}' >"$work/revisions"
store put-object --key "$marker" --body "$work/revisions" >/dev/null
echo "Published Bcode $GITHUB_SHA and BMUX $bmux"
