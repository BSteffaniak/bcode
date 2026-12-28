#!/bin/sh
# Stands in for flyctl and for Fly.io, in the directory of this script. Each app is a directory there.
set -eu
here=$(dirname "$0")
echo "$*" >>"$here/calls"
app=
for word in "$@"; do
    case ${last:-} in --app) app=$word ;; --config) config=$word ;; --command) command=$word ;; esac
    last=$word
done
root=$here/apps/$app
# What a machine has of its own. Nobody here may change owners or users.
machine() {
    sed "s,/data,$root/data,g; s,/broker/,$root/broker/,g" "$root/broker/start.sh" >"$root/start"
    PATH=$here/bin:$PATH exec sh "$root/start" "$@"
}
stop() {
    [ ! -f "$root/pid" ] || kill "$(cat "$root/pid")" 2>/dev/null || :
}
case "$1 ${2:-}" in
"version "*) ;;
"orgs list") cat "$here/orgs" ;;
"orgs show") sed -n "s/^$3 /{\"ID\":\"/p" "$here/ids" | sed "s/\$/\"}/" | grep . || { echo "Error: not found" >&2; exit 1; } ;;
"apps list")
    list=
    for one in "$here"/apps/*/; do
        [ ! -d "$one" ] || list="$list${list:+,}{\"Name\":\"$(basename "$one")\"}"
    done
    echo "[$list]"
    ;;
"apps create") mkdir -p "$here/apps/$3" ;;
"apps destroy")
    root=$here/apps/$3
    stop
    rm -r "$root"
    ;;
"deploy --app")
    [ -d "$root" ] || { echo "Error: app not found" >&2; exit 1; }
    cp "$config" "$here/fly.toml"
    mkdir -p "$root/broker/files" "$root/data"
    cp "$config" "$root/fly.toml"
    path=
    while read -r key _ value; do
        value=$(echo "$value" | tr -d '"')
        case $key in
        guest_path) path=$value ;;
        raw_value) echo "$value" | base64 -d >"$root$path" ;;
        esac
    done <"$config"
    stop
    machine >/dev/null 2>&1 </dev/null &
    echo $! >"$root/pid"
    ;;
"machine list")
    [ -f "$root/pid" ] || { echo '[]'; exit 0; }
    agreed=$(sed -n 's/^\(BCODE_[A-Z_]*\) = \(".*"\)$/"\1":\2/p' "$root/fly.toml")
    echo "[{\"id\":\"1\",\"state\":\"started\",\"config\":{\"env\":{$agreed}}}]"
    ;;
"ssh console") machine "${command##* }" ;;
"logs --app") echo "2026-01-01 it started" ;;
*) echo "unknown: $*" >&2; exit 1 ;;
esac
