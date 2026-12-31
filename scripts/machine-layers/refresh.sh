#!/usr/bin/env bash
# Runs only on the ephemeral master runner. Never print remote output or presigned links.
set -euo pipefail
umask 077
work="$RUNNER_TEMP/machine-base"
export PATH="$work:$PATH"
publication=${PUBLICATION:-v1}
[[ $publication == v1 || $publication == v2 ]]
report() { echo "$1" | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"; }
if [[ $1 == cleanup ]]; then
	[[ -f $work/owned ]] || exit 0
	state=$(boat info "$BOAT_BASE_ID" --json 2>/dev/null | jq -er '.sandbox.state')
	case $state in stopped | stopping) ;; *) boat stop "$BOAT_BASE_ID" >/dev/null 2>&1 ;; esac
	exit 0
fi
mkdir -p "$work"
url='https://boat.dev/api/boat/cli/download?platform=linux-x64&channel=prod'
curl -fsSL --retry 3 "$url&integrity=sha256" -o "$work/sums"
curl -fsSL --retry 3 "$url" -o "$work/boat-linux-x64"
(cd "$work" && grep -E '^[a-f0-9]{64}  boat-linux-x64$' sums | sha256sum -c --strict -)
mv "$work/boat-linux-x64" "$work/boat"
chmod 700 "$work/boat"
boat list --all --json 2>/dev/null | jq -e --arg id "$BOAT_BASE_ID" '
    .sandboxes | length == 1 and .[0].id == $id and .[0].name == "base" and
    .[0].labels.machine == "managed" and .[0].state == "stopped"' >/dev/null || {
	echo 'Expected only the stopped, scoped base. Not touching it.' >&2
	exit 1
}
if [[ -z ${STORE_URL:-} || -z ${AWS_ACCESS_KEY_ID:-} || -z ${AWS_SECRET_ACCESS_KEY:-} ]]; then
	echo '::notice::Boat access verified. Finish R2 setup before publishing.'
	[[ $1 == plan && (${GITHUB_EVENT_NAME:-} == schedule || ${CHECK_ONLY:-} == true) ]] && exit 0
	exit 1
fi
[[ $STORE_URL =~ ^https://[a-z0-9.-]+\.r2\.cloudflarestorage\.com/[a-z0-9-]+$ ]]
bucket=${STORE_URL##*/}
store() {
	local operation=$1
	shift
	aws s3api "$operation" --bucket "$bucket" --endpoint-url "${STORE_URL%/*}" "$@" 2>"$work/error"
}
# Only absence is a cache miss; never replace an unreadable object.
optional() {
	if ! store get-object --key "$1" "$work/$2" >/dev/null; then
		grep -q 'NoSuchKey' "$work/error" || {
			echo '::error::Store read failed' >&2
			exit 1
		}
		rm -f "$work/$2"
	fi
}
catalog() {
	optional layers/v2/catalog.json catalog
	if [[ ! -f $work/catalog ]]; then echo '{"version":2,"manifests":[]}' >"$work/catalog"; fi
	for layer in rust bcode bmux; do
		optional "layers/v2/receipts/$GITHUB_RUN_NUMBER/$layer.json" "$layer.json"
	done
	python3 scripts/machine-layers/catalog.py "$1" "$work" "$GITHUB_RUN_NUMBER" "${FORCE:-false}"
}
index='packs/rust+bcode+bmux/index.json'
marker='packs/rust+bcode+bmux/boat-revisions.json'
read_pack() {
	store get-object --key "$index" "$work/index" >/dev/null
	jq -er 'select(.version == 1) | [.systems[] | select(.provider == "boat") | .parts.id] | select(length == 1) | .[0]' "$work/index"
}
# GITHUB_RUN_ID and GITHUB_SHA survive both full and single-job retries.
[[ $GITHUB_SHA =~ ^[a-f0-9]{40}$ && $GITHUB_RUN_ID =~ ^[0-9]+$ ]]
plan="machine-base/plans/$GITHUB_RUN_ID.json"
[[ $GITHUB_RUN_NUMBER =~ ^[1-9][0-9]*$ ]]
pack=''
if [[ $publication == v1 ]]; then pack=$(read_pack); fi
optional "$plan" plan
if [[ -f $work/plan ]]; then
	bmux=$(jq -er --arg b "$GITHUB_SHA" 'select(.bcode==$b) | .bmux' "$work/plan")
	[[ $bmux =~ ^[a-f0-9]{40}$ ]] || exit 1
else
	if [[ $1 != plan ]]; then
		echo '::error::Cannot read the pinned refresh plan'
		exit 1
	fi
	bmux=$(git ls-remote --exit-code https://github.com/BSteffaniak/bmux.git refs/heads/master | cut -f1)
	[[ $bmux =~ ^[a-f0-9]{40}$ ]] || exit 1
	curl -fsSL --retry 3 https://static.rust-lang.org/dist/channel-rust-stable.toml -o "$work/stable"
	rust=$(python3 -c 'import sys,tomllib; print(tomllib.load(open(sys.argv[1], "rb"))["pkg"]["rustc"]["version"].split()[0])' "$work/stable")
	[[ $rust =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
	jq -n --arg b "$GITHUB_SHA" --arg m "$bmux" --arg p "$pack" --arg r "$rust" --arg v "$publication" \
		'{bcode:$b,bmux:$m,pack:$p,rust:$r,publication:$v}' >"$work/plan"
	store put-object --key "$plan" --if-none-match '*' --body "$work/plan" >/dev/null
fi
rust=$(jq -er --arg v "$publication" 'select(.publication==$v) | .rust' "$work/plan")
[[ $rust =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
# Do not overwrite a newer publication, including after a lost acknowledgement.
refresh=true
if [[ $publication == v2 ]]; then
	decision=$(catalog plan) || {
		echo "::error::Cannot plan from the layer catalog"
		exit 1
	}
	report "Generation $GITHUB_RUN_NUMBER: $decision"
	if [[ $decision != prepare ]]; then refresh=false; fi
elif ! jq -e --arg p "$pack" '.pack==$p' "$work/plan" >/dev/null; then
	echo '::notice::The Boat pack has changed since planning; skipping this retry.'
	refresh=false
elif store get-object --key "$marker" "$work/previous" >/dev/null 2>"$work/error"; then
	if jq -e --argjson n "$GITHUB_RUN_NUMBER" '(.run_number // 0) > $n' "$work/previous" >/dev/null; then
		echo '::notice::A newer run already published.'
		refresh=false
	elif [[ ${FORCE:-} != true ]] && jq -e --arg b "$GITHUB_SHA" --arg m "$bmux" --arg p "$pack" \
		--arg r "$rust" '.bcode==$b and .bmux==$m and .pack==$p and .rust==$r' "$work/previous" >/dev/null; then refresh=false; fi
else
	grep -q 'NoSuchKey' "$work/error" || {
		echo 'Cannot read revision marker'
		exit 1
	}
fi
report "$publication: Rust $rust, Bcode $GITHUB_SHA, BMUX $bmux, refresh: $refresh"
if [[ $1 == plan ]]; then
	echo "refresh=$refresh" >>"$GITHUB_OUTPUT"
	exit 0
fi
[[ $1 == publish ]] || exit 1
[[ $refresh == true && ${CHECK_ONLY:-} != true ]] || exit 0
export XDG_CONFIG_HOME="$work/config" BCODE_STATE_DIR="$work/state"
mkdir -p "$XDG_CONFIG_HOME/bcode"
sed -e "s/@RUST@/$rust/g" -e "s|@ROOT@|$GITHUB_WORKSPACE|g" -e "s/@BCODE@/$GITHUB_SHA/g" -e "s/@BMUX@/$bmux/g" \
	scripts/machine-layers/ci.toml.in >"$XDG_CONFIG_HOME/bcode/bcode.toml"
printf '%s\n%s\n' "$AWS_ACCESS_KEY_ID" "$AWS_SECRET_ACCESS_KEY" | bcode s3-store login "$STORE_URL" >/dev/null 2>&1
# Only the S3 plugin needs the key. Do not pass it to remote layer scripts.
args=(machine prepare boat/base --profile dev --again --yes --hours 4)
if [[ $publication == v2 ]]; then
	args+=(--composable --generation "$GITHUB_RUN_NUMBER")
	if [[ ${FORCE:-} == true ]]; then args+=(--force-layers); fi
fi
touch "$work/owned"
# Only fixed, whole progress lines from stderr. Never echo raw remote diagnostics.
started=$SECONDS
if ! env -u AWS_ACCESS_KEY_ID -u AWS_SECRET_ACCESS_KEY -u STORE_URL \
	bcode "${args[@]}" 2>&1 >/dev/null | awk '
    /^base: layer (rust|bcode|bmux) \([1-3] of [1-3]\)( still runs, for [0-9]+ minutes)?$/ {print; fflush(); next}
    /cannot publish (rust|bcode|bmux): / {print "Layer publication blocked: remote sign-out unverified"; fflush(); next}
    /the layer (rust|bcode|bmux) did not finish:/ {print "Layer build or verification failed"; fflush(); next}
    /builder platform changed/ {print "Builder platform changed"; fflush(); next}
    /invalid machine layer archive/ {print "Invalid layer archive"; fflush(); next}
    /changed during preparation; retry/ {print "Concurrent publication detected"; fflush(); next}
    /^layer (rust|bcode|bmux): uploading$/ {print; fflush(); next}
    /^layer (rust|bcode|bmux): (reused|published) [0-9]+ bytes$/ {
        print; fflush(); totals[$3]+=$4; seen=1
    }
    END {if (seen) printf "Uploaded %.0f bytes; reused %.0f bytes.\n", totals["published"], totals["reused"]}' |
	tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"; then
	report "Preparation failed after $((SECONDS-started)) seconds."
	report '::error::Preparation failed. Review the last layer and stage above.'
	exit 1
fi
report "Preparation finished in $((SECONDS-started)) seconds."
if [[ $publication == v2 ]]; then
	catalog verify >/dev/null || {
		echo "::error::Could not verify all layer receipts"
		exit 1
	}
	report "Verified all three layers for generation $GITHUB_RUN_NUMBER."
	exit 0
fi
new=$(read_pack)
[[ $new != "$pack" ]] || {
	echo '::error::Preparation did not publish a new Boat pack'
	exit 1
}
jq -n --arg b "$GITHUB_SHA" --arg m "$bmux" --arg p "$new" --argjson n "$GITHUB_RUN_NUMBER" \
	--arg r "$rust" '{bcode:$b,bmux:$m,pack:$p,rust:$r,run_number:$n}' >"$work/revisions"
store put-object --key "$marker" --body "$work/revisions" >/dev/null
echo "Published Bcode $GITHUB_SHA and BMUX $bmux"
