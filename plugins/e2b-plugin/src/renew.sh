# Succeeds when an agent works on this machine and it may go on for $3 seconds after its end at $1, and notes
# that. Never for more than $2 seconds in all after the end that somebody asked for: then an agent that
# works returns 3.
state="${XDG_STATE_HOME:-$HOME/.local/state}/bcode"
end=$1 most=$2 step=$3
PATH="$PATH:$HOME/.local/bin"
command -v bcode >/dev/null 2>&1 || exit 1

ids=$(timeout 20 bcode session list --all-directories --with-status --json 2>/dev/null </dev/null |
    grep -oE '"id":"[0-9a-f]{8}-[0-9a-f-]{27}"' | cut -d '"' -f 4 | head -n 100)
[ -n "$ids" ] || exit 1
timeout 20 bcode session status $ids 2>/dev/null </dev/null | cut -f 2 | grep -qx working || exit 1

first=$end
# An end between the two was made here. Any other one is new, as after `extend` or `start`.
[ -r "$state/renewed" ] && read -r asked last <"$state/renewed"
case ${asked:-x}${last:-x} in
*[!0-9]*) ;;
*) [ "$asked" -le "$end" ] && [ "$end" -le $((last + 60)) ] && first=$asked ;;
esac
[ $((end + step)) -le $((first + most)) ] || exit 3
mkdir -p "$state" || exit 1
echo "$first $((end + step))" >"$state/renewed"
