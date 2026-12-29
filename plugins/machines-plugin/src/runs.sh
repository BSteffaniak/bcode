# Commands of `bcode machine run`, which go on when the connection breaks. Each has a directory with what
# it is, its input, the end of what it prints, and its exit status. Only the user can read it. $which_one
# holds the function of that name, and $keeper all of this.
runs="$HOME/.local/state/bcode/runs"
uses="$HOME/.local/state/bcode/uses"

pause() { sleep "$1" 2>/dev/null || sleep 1; }

# How large a file is, which may go away meanwhile.
bytes() { wc -c 2>/dev/null <"$1" || echo 0; }

# Runs a program in a session of its own, so that it does not end with the connection, and can be ended
# with all that it started.
apart() {
    if command -v setsid >/dev/null 2>&1; then exec setsid "$@"; fi
    exec perl -e 'use POSIX; POSIX::setsid(); exec @ARGV or exit 127' "$@"
}

# Whether somebody follows who still needs what comes before byte $2 of the stream $1.
is_needed() {
    read -r reader who o e 2>/dev/null <read || return 1
    [ "$1" = o ] || o=$e
    [ "$o" -lt "$2" ] && kill -0 "$reader" 2>/dev/null && [ "$who" = "$(which_one "$reader" | tr ' ' -)" ]
}

# Keeps what a program prints in the files "$1.OFFSET", at most about 64 MB of it. While somebody follows,
# nothing goes away that was not read yet, and the program waits.
keep_output() {
    at=0
    while :; do
        part=$1.$(printf %012d "$at")
        # Each read is written at once, so that nobody waits for more. A full disk loses the rest.
        dd bs=16384 count=1024 of="$part" 2>/dev/null || cat >/dev/null
        size=$(($(bytes "$part")))
        [ "$size" -gt 0 ] || break
        at=$((at + size))
        for old in "$1".0*; do
            end=$((1${old##*.} - 1000000000000 + $(bytes "$old")))
            [ $((at - end)) -ge "${BCODE_RUN_KEEPS:-67108864}" ] || break
            while is_needed "$1" "$end"; do pause 0.1; done
            rm -f "$old"
        done
    done
    rm -f "$part"
    : >"$1.all"
}

# Sees to the command in the directory $1 until it ends. $2 is the user's umask, and $3 whether there is
# input.
see_to() {
    cd "$1" || exit
    if [ -n "$3" ]; then
        # Without anybody who writes, opening it would wait, and with nobody left it ends. All of this may
        # be removed meanwhile.
        (exec 3<>in && while [ -e command ] && [ ! -e in.begun ] && [ ! -e status ]; do pause 0.2; done) &
    else
        ln -s /dev/null in
    fi
    mkfifo out err
    keep_output o <out &
    keep_output e <err &
    # The number stays that of the command. What it began in the background may go on.
    (
        umask "$2"
        # shellcheck disable=SC2016
        apart sh -c "$which_one"'
            who=$(which_one $$)
            (umask 077; mkdir -p "$2"; echo "$(date +%s) $who" >"$2/$$"; echo "$$ $who" >"$1/pid")
            [ ! -e "$1/cancelled" ] || exit 143
            command=$(cat "$1/command")
            cd
            exec "${SHELL:-sh}" -lc "$command"' sh "$1" "$uses"
    ) <in >out 2>err &
    wait $!
    status=$?
    for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
        [ ! -e o.all ] || [ ! -e e.all ] || break
        # Something that goes on may still have its output.
        pause 0.05
    done
    read -r pid _ <pid && rm -f "$uses/$pid"
    rm -f in
    echo "$status" >status.new && mv status.new status
}

# Starts the command in the input under the name $1, once. $2 is whether it gets input. The last line of the
# input says that all of it arrived.
begin_run() {
    [ ! -d "$runs/$1" ] || return 0
    # What nobody asked for stays a week.
    find "$runs" -mindepth 1 -maxdepth 1 -mtime +7 2>/dev/null | while IFS= read -r old; do
        [ ! -e "$old/status" ] || rm -rf "$old"
    done
    command=$(cat)
    case $command in *?end) ;; *) return 1 ;; esac
    command -v setsid >/dev/null 2>&1 || command -v perl >/dev/null 2>&1 || {
        echo "refused there is neither setsid nor perl, which it takes to run a command"
        return 1
    }
    mask=$(umask)
    umask 077
    mkdir -p "$runs" && mkdir "$runs/$1" && printf %s "${command%?end}" >"$runs/$1/command" &&
        printf '%s\nsee_to "$@"\n' "$keeper" >"$runs/$1/keeper" &&
        { [ -z "$2" ] || mkfifo "$runs/$1/in"; } || {
        echo "refused nothing can be written to $runs"
        return 1
    }
    (apart sh "$runs/$1/keeper" "$runs/$1" "$mask" "$2") </dev/null >/dev/null 2>&1 &
    umask "$mask"
}

# Prints what the stream $1 has from byte $2 on, as "$1 BASE64", at most 1 MB. "skipped" comes first when
# some of it is not there any more. Sets $sent to how many bytes that was.
send_output() {
    sent=0
    from=$2
    for part in "$1".0*; do
        [ -e "$part" ] || return 0
        start=$((1${part##*.} - 1000000000000))
        [ "$from" -ge "$start" ] || {
            echo "skipped $1 $((start - from))"
            from=$start
        }
        size=$(($(bytes "$part") + start - from))
        [ "$size" -gt 0 ] || continue
        # As it may grow or go away meanwhile, what is sent is counted.
        tail -c +$((from - start + 1)) "$part" 2>/dev/null | head -c 1048576 >"page.$$"
        sent=$(($(bytes "page.$$")))
        printf '%s ' "$1"
        base64 <"page.$$" | tr -d '\n'
        echo
        break
    done
    sent=$((from + sent - $2))
}

# Prints what the command $1 prints, from byte $2 of its output and $3 of its errors on, until it ends:
# "status STATUS", or "lost" when nobody can tell that. Every few seconds it says that it is still there.
follow_run() {
    umask 077
    cd "$runs/$1" 2>/dev/null || {
        echo lost
        return
    }
    out=$2 err=$3 quiet=0 missing=0 status= last= noted=
    trap 'rm -f "page.$$"' EXIT
    self="$$ $(which_one $$ | tr ' ' -)"
    echo there
    while :; do
        if [ "$noted" != "$out $err" ]; then
            noted="$out $err"
            # At once, as whoever finds nothing in it takes the output for read.
            { echo "$self $noted" >"read.$$" && mv "read.$$" read; } 2>/dev/null || {
                echo lost
                return
            }
        fi
        if [ -z "$status" ] && status=$(cat status 2>/dev/null); then
            # What comes later is of something that goes on.
            last=$(($(length o) + $(length e)))
        fi
        send_output o "$out"
        out=$((out + sent)) more=$sent
        send_output e "$err"
        err=$((err + sent)) more=$((more + sent))
        if [ -n "$status" ] && { [ "$more" = 0 ] || [ $((out + err)) -ge "$last" ]; }; then
            echo "status $status"
            return
        fi
        if [ "$more" -gt 0 ]; then
            quiet=0
            continue
        fi
        quiet=$((quiet + 1))
        if [ $((quiet % 40)) = 0 ]; then
            echo waiting
            if is_run_there; then missing=0; else missing=$((missing + 1)); fi
            # Its end is written a moment later.
            [ "$missing" -lt 2 ] || {
                echo lost
                return
            }
        fi
        if [ "$quiet" -lt 40 ]; then pause 0.05; else pause 0.25; fi
    done
}

# How much the stream $1 had so far.
length() {
    size=0
    for part in "$1".0*; do
        [ ! -e "$part" ] || size=$((1${part##*.} - 1000000000000 + $(bytes "$part")))
    done
    echo "$size"
}

# Whether the command in this directory still runs, or is about to begin.
is_run_there() {
    [ -e command ] || return 1
    if [ ! -e pid ]; then
        [ -z "$(find command -mmin +1 2>/dev/null)" ]
        return
    fi
    read -r pid who <pid
    [ "$who" = "$(which_one "$pid")" ] && kill -0 "$pid" 2>/dev/null
}

# Ends the command $1 with all that it started, and says "ended" when nothing of it is left.
end_run() {
    cd "$runs/$1" 2>/dev/null || {
        echo ended
        return
    }
    : >cancelled
    group= try=0
    while [ $try -lt 40 ]; do
        if [ -z "$group" ] && [ -e pid ] && [ ! -e status ] && is_run_there; then
            group=$pid
            kill -TERM "-$group" 2>/dev/null
        fi
        [ $try != 20 ] || [ -z "$group" ] || kill -KILL "-$group" 2>/dev/null
        if [ -e status ] || ! is_run_there; then
            kill -0 "-${group:-0}" 2>/dev/null && [ -n "$group" ] || {
                [ -z "$group" ] || rm -f "$uses/$group"
                echo ended
                return
            }
        fi
        try=$((try + 1))
        pause 0.1
    done
}

# Gives this input to the command $1, which may be about to begin.
feed_run() {
    # Not before it has opened its input. It may also be gone already.
    try=0
    while [ ! -e "$runs/$1/pid" ]; do
        [ ! -e "$runs/$1/status" ] || return 0
        try=$((try + 1))
        [ $try -lt 300 ] || return 1
        pause 0.1
    done
    # A command need not read all of it.
    (trap '' PIPE; exec 4>"$runs/$1/in" && : >"$runs/$1/in.begun" && cat >&4) 2>/dev/null
    return 0
}

forget_run() { rm -rf "${runs:?}/${1:?}"; }
