# Keeps this sprite awake while an agent works. A sprite sleeps half a minute after its last connection,
# whatever runs in the background. Every command that reaches the sprite starts this, and one of them
# stays. It sleeps with the sprite and goes on with it.
state="${XDG_STATE_HOME:-$HOME/.local/state}/bcode"
# When to stop doing so: absolute UNIX seconds, by this machine's clock. Others write it too, so it is in
# the same place whatever XDG_STATE_HOME says.
end="$HOME/.local/state/bcode/ends"
mkdir -p "$state" || exit
touch "$state/used"
exec 9>"$state/awake.lock"
flock -n 9 || exit 0
PATH="$PATH:$HOME/.local/bin"

# Asks Bcode. All questions of one look together get 20 seconds, less than it takes a sprite to fall asleep.
ask() {
    left=$((asked + 20 - $(date +%s)))
    [ "$left" -gt 0 ] || return 124
    # A daemon that this starts must not keep the lock.
    timeout "$left" bcode session "$@" 2>/dev/null </dev/null 9>&-
}

# Prints what each session does, those that others began too. Their parents may be done already. Prints
# "unknown" for what nobody can tell.
doings() {
    asked=$(date +%s)
    pages=$(ask list --all-directories --with-status --json) || pages=
    # The newest come first. One that works is among them.
    ids=$(printf '%s\n' "$pages" | grep -oE '"id":"[0-9a-f]{8}-[0-9a-f-]{27}"' | cut -d '"' -f 4 | head -n 100)
    if printf '%s\n' "$pages" | grep -qv '"catalog_status":"loaded"'; then
        # Before the first session, Bcode calls its list damaged.
        set -- "$state"/sessions/????????-????-????-????-????????????
        [ -n "$pages" ] && [ -z "$ids" ] && [ ! -e "$1" ] || echo unknown
    fi
    [ -n "$ids" ] || return
    told=$(ask status $ids)
    case $? in
    0) printf '%s\n' "$told" | awk -F '\t' '{ print /^issue: / ? "unknown" : $2 }' ;;
    124) echo unknown ;;
    *)
        # Releases up to 0.0.1-alpha.1 have no such command.
        for id in $(printf '%s\n' "$ids" | head -n 20); do
            told=$(ask activity "$id") || told='"unknown"'
            case $told in
            *'"permission_wait"'* | *'"input_wait"'*) ;;
            *'"running"'* | *'"queued"'*)
                echo working
                return
                ;;
            *'"unknown"'* | *issue:*) echo unknown ;;
            esac
        done
        ;;
    esac
}

# Succeeds when an agent works or goes on by itself after a usage limit. When nobody can tell, it may
# work, but only for 12 hours after the last use. So does one that may hang, where there is no end.
works() {
    command -v bcode >/dev/null 2>&1 || return 1
    recent=$(find "$state/used" -mmin -720)
    [ -n "$recent" ] || [ -e "$end" ] || return 1
    told=$(doings)
    ! printf '%s\n' "$told" | grep -qxE 'working|waits for a usage limit' || return 0
    [ -n "$recent" ] && printf '%s\n' "$told" | grep -qx unknown
}

# Sets `now`, and `want` to when a lease that begins now should end: well after the next look, should
# that be late, but not after the end.
read_clock() {
    now=$(date +%s)
    want=$((now + 300))
    [ -e "$end" ] || return 0
    ends=
    read -r ends <"$end"
    # What is no time has passed. A number that begins with 0 is another one to the shell.
    case $ends in '' | 0* | *[!0-9]* | ???????????*) ends=0 ;; esac
    # The lease begins a little later than now.
    [ "$want" -le $((ends - 2)) ] || want=$((ends - 2))
}

# Have the sprite stay awake for so many seconds. Each lease replaces the one before.
lease() {
    touch "$state/leased"
    sprite-env keep-awake --for "$1s" >/dev/null 2>&1 </dev/null 9>&- && held=$((now + $1))
}

# When the lease ends.
held=0
# Without its files, another one is started beside it.
while [ -e "$state/used" ]; do
    if works; then busy=1; else busy=; fi
    # Only now, as asking takes a while.
    read_clock
    if [ -n "$busy" ] && [ "$want" -gt "$now" ]; then
        # Once a minute, and at once when the end was moved or the sprite was used: it may have been
        # stopped before that, which ends a lease.
        if [ "$state/used" -nt "$state/leased" ] || [ "$held" -gt "$want" ] || [ $((want - held)) -ge 60 ] ||
            { [ "$want" -gt "$held" ] && [ $((held - now)) -lt 60 ]; }; then
            lease $((want - now))
        fi
    elif [ $((held - now)) -gt 10 ]; then
        # End it soon, rather than when its time is up. One that kept to the end is over by then.
        lease 10
    fi
    sleep "${pause:-15}" 9>&-
done
