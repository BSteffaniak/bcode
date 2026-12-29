# Prints the sessions that no other session began, newest first, at most $1.
newest() {
    bcode session list --all-directories --json 2>/dev/null </dev/null | grep '"parent_id":null' |
        sed -n 's/.*"id":"\([0-9a-f-]*\)".*"updated_at_ms":\([0-9]*\).*/\2 \1/p' | sort -rn | head -n "$1" |
        cut -d ' ' -f 2
}

# Prints "ID<tab>STATES" for the session $1.
activity() {
    bcode session activity "$1" 2>/dev/null </dev/null | head -n 1
}

# Prints the sessions that began others.
parents() {
    bcode session list --all-directories --json 2>/dev/null </dev/null |
        sed -n 's/.*"parent_id":"\([0-9a-f-]*\)".*/\1/p' | sort -u
}

# Prints "ID<tab>STATES" for each session that the session $1 began, directly or through others.
# $parents holds what `parents` printed.
descendants() {
    of=$1
    while [ -n "$of" ]; do
        next=
        for parent in $of; do
            printf '%s\n' "$parents" | grep -qxF -e "$parent" || continue
            after=
            while :; do
                page=$(bcode session activity "$parent" --children --limit 128 ${after:+--after "$after"} \
                    2>/dev/null </dev/null | sed 1d)
                children=$(printf '%s\n' "$page" | sed -n 's/^\([0-9a-f-]*\)[[:space:]]\[.*/\1/p')
                [ -z "$children" ] || printf '%s\n' "$page" | grep '\['
                next="$next $children"
                after=$(printf '%s\n' "$page" | sed -n 's/^coverage=.* next_after=\([0-9a-f-]*\) .*/\1/p')
                [ -n "$after" ] || break
            done
        done
        of=$(echo $next)
    done
}

# Leaves the lines about sessions whose agent does something, or waits for somebody.
active() {
    grep -e '"running"' -e '"queued"' -e '"permission_wait"' -e '"input_wait"'
}

# Prints "ID SECONDS" for each session that goes on by itself when its usage limit is reset, with the
# time at which it does. A session whose reset is not known is left out.
limits() {
    bcode session limits --json 2>/dev/null </dev/null | tr '{}' '\n\n' |
        sed -n 's/.*"continues_at_ms":\([0-9]*\)[0-9]\{3\},.*"resets_at_ms":[0-9][0-9]*,"session_id":"\([0-9a-f-]*\)".*/\2 \1/p'
}

# Says "terminal" when somebody has one open there.
terminals() {
    # Programs without one show "?", "??" or "-". There is always one, this.
    shells=$(ps -u "$(id -u)" -o tty= 2>/dev/null)
    [ -n "$shells" ] || echo unknown
    [ -z "$(printf '%s' "$shells" | tr -d ' ?\n-')" ] || echo terminal
}

# Prints the sessions that are in use, as "STATE SHOWN ID": an agent is "working", or they are
# just "shown", in as many terminals as the number says. One that waits for a usage limit is
# "limited", with the time from `limits` at the end, or 0. A session works while one that it began
# does, and those go on with it. After one that only waits for somebody's answer comes "waits ID".
# Where Bcode cannot tell what one does, that is "unknown". Looks at the newest $1 sessions, or 50.
in_use() {
    limited=$(limits)
    parents=$(parents)
    # Bcode does not tell who looks at a session, but its programs in terminals do. One that was
    # started without a session most likely shows the newest.
    terminals=$(ps -u "$(id -u)" -o tty= -o args= | grep -v '^ *?' | sed -n 's/^ *[^ ]* *\([^ ]*\/\)*bcode\( tui \(.*\)\)*$/:\3/p')
    newest "${1:-50}" |
        while read -r id; do
            shown=$(printf '%s\n' "$terminals" | grep -c "^:$id")
            if [ "$terminals" = : ]; then
                shown=1
                terminals=
            fi
            own=$(activity "$id")
            all=$(printf '%s\n' "$own" && descendants "$id")
            case ${own:+$all} in
            '' | *'"unknown"'*) echo "unknown 0 $id" ;;
            esac
            if printf '%s\n' "$all" | active >/dev/null; then
                echo "working $shown $id"
                # Nobody answered its question yet, and nothing that it began does anything.
                printf '%s\n' "$all" | active | grep -v -e '"permission_wait"' -e '"input_wait"' >/dev/null ||
                    echo "waits $id"
                continue
            fi
            case $own in
            *'"limit_wait"'*)
                at=$(printf '%s\n' "$limited" | sed -n "s/^$id //p")
                echo "limited $shown $id ${at:-0}"
                ;;
            *) [ "$shown" = 0 ] || echo "shown $shown $id" ;;
            esac
        done
}

# Says "worked" and how long the processors have worked, in hundredths of a second, where they tell.
worked() {
    stat=${BCODE_PROC:-/proc}/stat
    [ -r "$stat" ] || return 0
    awk -v ticks="$(getconf CLK_TCK)" \
        '$1 == "cpu" { printf "worked %d\n", ($2 + $3 + $4 + $7 + $8) * 100 / ticks; exit }' "$stat"
}

# Says "known" when Bcode tells every session, or there is none, and "changed" with the time at which
# one last did. When more than $1 were begun by no other, it does not say "known".
sessions() {
    if ! command -v bcode >/dev/null 2>&1; then
        echo known
        return
    fi
    listed=$(bcode session list --all-directories --json 2>/dev/null </dev/null) || return 0
    [ "$(printf '%s\n' "$listed" | grep -c '"parent_id":null')" -le "$1" ] || return 0
    # With its status, the list has another form.
    state=$(bcode session list --all-directories --with-status --json 2>/dev/null </dev/null) || return 0
    if ! printf '%s\n' "$state" | grep -q '"catalog_status":"loaded"' ||
        printf '%s\n' "$state" | grep '"catalog_status"' | grep -qv '"catalog_status":"loaded"'; then
        # Some may be missing. But before the first session, Bcode calls its list damaged.
        set -- "${XDG_STATE_HOME:-$HOME/.local/state}"/bcode/sessions/????????-????-????-????-????????????
        [ -z "$listed" ] && [ ! -e "$1" ] || return 0
    fi
    echo known
    printf '%s\n' "$listed" | sed -n 's/.*"updated_at_ms":\([0-9]*\)[0-9]\{3\}[^0-9].*/changed \1/p' |
        sort -k 2 -n | tail -n 1
}

# End what agents are doing, so that their sessions can go on elsewhere.
pause_work() {
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        working=$(in_use | sed -n 's/^working [0-9]* //p')
        [ -n "$working" ] || return 0
        parents=$(parents)
        for id in $working; do
            for busy in "$id" $(descendants "$id" | active | cut -f 1); do
                bcode cancel "$busy" >/dev/null 2>&1 </dev/null
            done
        done
        sleep 1
    done
}
