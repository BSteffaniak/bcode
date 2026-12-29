#!/bin/sh
# A `gh` for tests. Each codespace is a file beside it, in `spaces`: display name, state, cores, minutes
# without use, who pays, when it was started. What a test wants to go wrong is a file too.
input=$(cat)
here=$(dirname "$0")
echo "$* $input" >>"$here/log"
fail() { echo "gh: $1" >&2; exit 1; }
missing() { fail "Not Found (HTTP 404)"; }
one() {
    [ -e "$here/spaces/$1" ] || missing
    IFS='|' read -r title state cores idle payer started <"$here/spaces/$1"
    printf '{"repository":{"full_name":"%s"},' "$(cat "$here/repository" 2>/dev/null || echo me/ready)"
    printf '"name":"%s","display_name":"%s","state":"%s","idle_timeout_minutes":%s,"billable_owner":{"login":"%s"},' \
        "$1" "$title" "$state" "$idle" "$payer"
    printf '"last_used_at":"%s",' "${started:-$(date -u +%Y-%m-%dT%H:%M:%SZ)}"
    [ "$state" != Shutdown ] || printf '"retention_expires_at":"2027-01-20T00:00:00Z","last_known_stop_notice":null,'
    printf '"machine":{"name":"kind%s","cpus":%s,"memory_in_bytes":8589934592,"storage_in_bytes":34359738368}}\n' "$cores" "$cores"
    # What begins is done when it is asked for again.
    case "$state" in
    Starting | Provisioning) echo "$title|Available|$cores|$idle|$payer|$started" >"$here/spaces/$1" ;;
    ShuttingDown) echo "$title|Shutdown|$cores|$idle|$payer|$started" >"$here/spaces/$1" ;;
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
    case "$5" in
    --config) printf 'Host cs.%s.main\n\tUser vscode\n\tLogLevel quiet\n' "$4" ;;
    --stdio) [ "$6 $7" = "-- -i" ] && [ -s "$8" ] && [ -s "$8.pub" ] || fail "no key"; echo connected ;;
    *) missing ;;
    esac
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
"GET users/me/settings/billing/usage?"*"&day="*)
    [ ! -e "$here/usage-day" ] || { cat "$here/usage-day"; exit; }
    echo '{"usageItems":[]}' ;;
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
"GET user/codespaces/secrets?"*)
    [ ! -e "$here/no-secrets" ] || fail "Forbidden (HTTP 403)"
    if [ -e "$here/secrets" ]; then cat "$here/secrets"; else echo '{"total_count":0,"secrets":[]}'; fi ;;
"GET user/codespaces/secrets/OURS/repositories?"*) echo '{"total_count":1,"repositories":[{"full_name":"Me/Ready"}]}' ;;
"GET user/codespaces/secrets/"*) echo '{"total_count":1,"repositories":[{"full_name":"me/other"}]}' ;;
"GET repos/me/ready") echo '{"private":true}' ;;
"GET repos/me/plain") echo '{"private":false}' ;;
"GET user/codespaces/"*"/machines")
    printf '{"machines":['
    for cores in $(cat "$here/kinds" 2>/dev/null || echo 2 4); do
        printf '{"name":"kind%s","cpus":%s,"memory_in_bytes":%s,"storage_in_bytes":34359738368},' "$cores" "$cores" $((cores * 4294967296))
    done
    printf '{"name":"kind8","cpus":8,"memory_in_bytes":34359738368,"storage_in_bytes":68719476736}]}' ;;
"GET user/codespaces/"*) one "${path##*/}" ;;
"PATCH user/codespaces/"*)
    name=${path##*/}
    one "$name" >/dev/null
    IFS='|' read -r title state cores rest <"$here/spaces/$name"
    kind=$(field machine)
    if [ -n "$kind" ]; then
        [ "$state" = Shutdown ] || fail "it is changed only while it is off"
        cores=${kind#kind}
    else
        title=$(field display_name)
    fi
    echo "$title|$state|$cores|$rest" >"$here/spaces/$name"
    one "$name" ;;
"DELETE user/codespaces/"*) rm "$here/spaces/${path##*/}" 2>/dev/null || missing; echo '{}' ;;
"POST user/codespaces/"*/start)
    name=${path%/start}
    # It is told as off a little before it can start again.
    if [ -e "$here/still-on" ]; then rm "$here/still-on"; fail "The codespace is already running. (HTTP 409)"; fi
    ! grep -q '|ShuttingDown|' "$here/spaces/${name##*/}" || fail "The codespace is already running. (HTTP 409)"
    set_state "${name##*/}" Starting ;;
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
"GET repos/me/unpaid/codespaces/new") echo '{"billable_owner":null,"defaults":{"location":"EastUs"}}' ;;
"GET repos/org/app/codespaces/new") echo '{"billable_owner":{"login":"org"},"defaults":{"location":"EastUs","devcontainer_path":null}}' ;;
"GET repos/me/ready/contents/.devcontainer/devcontainer.json")
    echo '{"image":"debian", // any
"features":{"ghcr.io/devcontainers/features/sshd:1":{}}}' ;;
"GET repos/me/bare/contents/.devcontainer/devcontainer.json") echo '{"image":"debian"}' ;;
"GET organizations/org/settings/billing/budgets?"*)
    [ ! -e "$here/not-admin" ] || missing
    [ -e "$here/budgets" ] || echo '{"budgets":[],"has_next_page":false}' >"$here/budgets"
    cat "$here/budgets" ;;
"POST organizations/org/settings/billing/budgets")
    [ -e "$here/loses-budget" ] || echo "{\"budgets\":[$input],\"has_next_page\":false}" >"$here/budgets"
    [ ! -e "$here/no-answer" ] || fail "Server Error (HTTP 502)"
    echo '{"message":"Budget created"}' ;;
"POST repos/"*"/codespaces")
    new() {
        mkdir -p "$here/spaces"
        echo "$(field display_name)|Provisioning|$(field machine | tr -dc 0-9)|$(field idle_timeout_minutes)|me" >"$here/spaces/new-$$"
    }
    [ ! -e "$here/slow" ] || sleep 0.3
    case "$(cat "$here/fails" 2>/dev/null)" in
    "") new; one "new-$$" ;;
    answer) new; fail "Server Error (HTTP 502)" ;;
    question) echo "error connecting to api.github.com" >&2; exit 1 ;;
    *) fail "$(cat "$here/fails")" ;;
    esac ;;
*) missing ;;
esac
