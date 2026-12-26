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
    # Programs without one show "?", "??" or "-".
    [ -z "$(ps -u "$(id -u)" -o tty= | tr -d ' ?\n-')" ] || echo terminal
}

# Prints the sessions that are in use, as "STATE SHOWN ID": an agent is "working", or they are
# just "shown", in as many terminals as the number says. One that waits for a usage limit is
# "limited", with the time from `limits` at the end, or 0. A session works while one that it began
# does, and those go on with it.
in_use() {
    limited=$(limits)
    parents=$(parents)
    # Bcode does not tell who looks at a session, but its programs in terminals do. One that was
    # started without a session most likely shows the newest.
    terminals=$(ps -u "$(id -u)" -o tty= -o args= | grep -v '^ *?' | sed -n 's/^ *[^ ]* *\([^ ]*\/\)*bcode\( tui \(.*\)\)*$/:\3/p')
    newest 50 |
        while read -r id; do
            shown=$(printf '%s\n' "$terminals" | grep -c "^:$id")
            if [ "$terminals" = : ]; then
                shown=1
                terminals=
            fi
            own=$(activity "$id")
            if { printf '%s\n' "$own" && descendants "$id"; } | active >/dev/null; then
                echo "working $shown $id"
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
