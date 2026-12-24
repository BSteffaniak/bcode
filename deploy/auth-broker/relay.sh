#!/bin/bash
# Run the machine relay as the only program of a container. PID 1 is tini.
#
#   relay.sh serve                       serve until stopped
#   relay.sh login PROVIDER PROFILE      sign in on this machine, such as `login chatgpt plan`
#
# API keys arrive as environment variables named by the configuration, and are never printed.
set -euo pipefail
umask 077
readonly config=${BCODE_CONFIG:-/etc/bcode/broker.toml} data=${BCODE_BROKER_DATA:-/data}
readonly uid=10001 gid=10001
# The broker's account finds its files here, whoever starts this script.
export HOME=$data

fail() { printf 'broker: %s\n' "$1" >&2; exit 1; }
[[ $(id -u) == 0 ]] || fail 'must start as root, to prepare the volume'
[[ -f "$config" ]] || fail "no configuration at $config"
! grep -v '^ *#' "$config" | grep -q UNSET || fail "$config still has an UNSET value"
install -d -o "$uid" -g "$gid" -m 700 "$data" "$data/state"

bcode() {
    setpriv --reuid="$uid" --regid="$gid" --clear-groups \
        /usr/local/bin/bcode --config-only "$config" --state-root "$data/state" "$@"
}

case "${1:-}" in
    login)
        [[ $# == 3 ]] || fail 'usage: relay.sh login PROVIDER PROFILE'
        bcode auth login "$2" --profile "$3"
        exit ;;
    serve) ;;
    *) fail 'usage: relay.sh serve | login PROVIDER PROFILE' ;;
esac

# A service without its key fails when it is used, and the others keep working.
while read -r name; do
    [[ -n "${!name:-}" ]] || printf 'broker: %s is not set\n' "$name" >&2
done < <(sed -n 's/^ *env *= *"\([A-Za-z_][A-Za-z0-9_]*\)".*/\1/p' "$config")

stopping=0 daemon='' relay=''
stop() {
    stopping=1
    [[ -z "$daemon" ]] || bcode --request-timeout-secs 30 server stop >/dev/null 2>&1 || :
}
trap stop TERM INT

bcode server run & daemon=$!
for ((attempt = 0; ; attempt++)); do
    kill -0 "$daemon" 2>/dev/null || fail 'Bcode did not start'
    ! bcode --request-timeout-secs 2 server startup-probe >/dev/null 2>&1 || break
    ((attempt < 60)) || fail 'Bcode did not become ready'
    sleep 1
done
((!stopping)) || exit 0
# The longest a request may last. The platform starts the container again after that.
bcode --request-timeout-secs 2592000 plugin call auth-broker/v1 serve --daemon & relay=$!
# Either one ending ends the service, so that the platform notices.
wait -n "$daemon" "$relay" || :
((!stopping)) || { wait "$daemon" "$relay" || :; exit 0; }
stop
fail 'the relay ended'
