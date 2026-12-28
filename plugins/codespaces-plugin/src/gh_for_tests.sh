#!/bin/sh
# A `gh` for tests. Each codespace is a file beside it, in `spaces`: display name, state, cores, minutes
# without use, who pays. What a test wants to go wrong is a file too.
input=$(cat)
here=$(dirname "$0")
echo "$* $input" >>"$here/log"
fail() { echo "gh: $1" >&2; exit 1; }
missing() { fail "Not Found (HTTP 404)"; }
one() {
    [ -e "$here/spaces/$1" ] || missing
    IFS='|' read -r title state cores idle payer <"$here/spaces/$1"
    printf '{"name":"%s","display_name":"%s","state":"%s","idle_timeout_minutes":%s,"billable_owner":{"login":"%s"},' \
        "$1" "$title" "$state" "$idle" "$payer"
    [ "$state" != Shutdown ] || printf '"retention_expires_at":"2027-01-20T00:00:00Z","last_known_stop_notice":null,'
    printf '"machine":{"name":"kind%s","cpus":%s,"memory_in_bytes":8589934592,"storage_in_bytes":34359738368}}\n' "$cores" "$cores"
    # What begins is done when it is asked for again.
    case "$state" in
    Starting | Provisioning) echo "$title|Available|$cores|$idle|$payer" >"$here/spaces/$1" ;;
    ShuttingDown) echo "$title|Shutdown|$cores|$idle|$payer" >"$here/spaces/$1" ;;
    esac
}
set_state() {
    [ -e "$here/spaces/$1" ] || missing
    IFS='|' read -r title _ rest <"$here/spaces/$1"
    echo "$title|$2|$rest" >"$here/spaces/$1"
    one "$1"
}
field() { echo "$input" | sed -n "s/.*\"$1\":\"\{0,1\}\([^\",}]*\).*/\1/p"; }
[ ! -e "$here/signed-out" ] || { [ "$1" = auth ] && exit 1; fail "To get started, please run: gh auth login"; }
case "$1 $2" in
"auth token") echo "gho_secret"; exit ;;
"codespace ssh")
    one "$4" >/dev/null
    shift 5
    while [ $# -gt 0 ]; do
        case $1 in
        -F | -o) shift 2 ;;
        -i) [ -s "$2" ] && [ -s "$2.pub" ] || fail "no key"; shift 2 ;;
        -t | -T) shift ;;
        *) break ;;
        esac
    done
    case "$1" in
    "tail -n "*) seq 1 "$(echo "$1" | cut -d ' ' -f 3)"; exit ;;
    esac
    # `gh` tells the exit status in words and ends with 1.
    sh -c "$1" || fail "shell closed: exit status $?"
    exit ;;
"api --hostname") ;;
*) missing ;;
esac
shift 3
method=GET path=
while [ $# -gt 0 ]; do
    case $1 in
    --method) method=$2; shift 2 ;;
    --include) shift ;;
    --input | --header) shift 2 ;;
    *) path=$1; shift ;;
    esac
done
[ ! -e "$here/offline" ] || { echo "error connecting to api.github.com" >&2; exit 1; }
case "$method $path" in
"GET user")
    printf 'HTTP/2.0 200 OK\r\nX-Oauth-Scopes: %s\r\n\r\n{"login":"me"%s}' "$(cat "$here/scopes")" "$(cat "$here/plan")" ;;
"GET users/me/settings/billing/usage?"*) [ ! -e "$here/no-usage" ] || missing; cat "$here/usage" ;;
"GET user/codespaces?per_page=100&page=1")
    printf '{"codespaces":['
    comma=
    for space in "$here"/spaces/*; do
        [ -e "$space" ] || continue
        printf %s "$comma"
        one "$(basename "$space")"
        comma=,
    done
    printf ']}' ;;
"GET user/codespaces/"*) one "${path##*/}" ;;
"PATCH user/codespaces/"*)
    name=${path##*/}
    one "$name" >/dev/null
    IFS='|' read -r _ rest <"$here/spaces/$name"
    echo "$(field display_name)|$rest" >"$here/spaces/$name"
    one "$name" ;;
"DELETE user/codespaces/"*) rm "$here/spaces/${path##*/}" 2>/dev/null || missing; echo '{}' ;;
"POST user/codespaces/"*/start) name=${path%/start}; set_state "${name##*/}" Starting ;;
"POST user/codespaces/"*/stop) name=${path%/stop}; set_state "${name##*/}" ShuttingDown ;;
"GET repos/"*"/codespaces/machines")
    printf '{"machines":['
    for cores in 4 2; do
        printf '{"name":"kind%s","cpus":%s,"memory_in_bytes":%s,"storage_in_bytes":34359738368},' "$cores" "$cores" $((cores * 4294967296))
    done
    printf '{"name":"kind8","cpus":8,"memory_in_bytes":34359738368,"storage_in_bytes":68719476736}]}' ;;
"GET repos/me/plain/codespaces/new") echo '{"billable_owner":{"login":"me"},"defaults":{"location":"EastUs","devcontainer_path":null}}' ;;
"GET repos/me/ready/codespaces/new" | "GET repos/me/bare/codespaces/new")
    echo '{"billable_owner":{"login":"me"},"defaults":{"location":"EastUs","devcontainer_path":".devcontainer/devcontainer.json"}}' ;;
"GET repos/org/app/codespaces/new") echo '{"billable_owner":{"login":"org"},"defaults":{"location":"EastUs","devcontainer_path":null}}' ;;
"GET repos/me/ready/contents/.devcontainer/devcontainer.json")
    echo '{"image":"debian", // any
"features":{"ghcr.io/devcontainers/features/sshd:1":{}}}' ;;
"GET repos/me/bare/contents/.devcontainer/devcontainer.json") echo '{"image":"debian"}' ;;
"POST repos/"*"/codespaces")
    new() {
        mkdir -p "$here/spaces"
        echo "$(field display_name)|Provisioning|$(field machine | tr -dc 0-9)|$(field idle_timeout_minutes)|me" >"$here/spaces/new-$$"
    }
    case "$(cat "$here/fails" 2>/dev/null)" in
    "") new; one "new-$$" ;;
    answer) new; fail "Server Error (HTTP 502)" ;;
    question) echo "error connecting to api.github.com" >&2; exit 1 ;;
    *) fail "$(cat "$here/fails")" ;;
    esac ;;
*) missing ;;
esac
