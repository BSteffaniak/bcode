# Commands of `bcode machine run`, which go on when the connection breaks. Each has a directory with what
# it is, its input, the end of what it prints, and its exit status. Only the user can read it. $which_one
# holds the function of that name, and $keeper all of this.
self=
runs="$HOME/.local/state/bcode/runs"
uses="$HOME/.local/state/bcode/uses"

pause() { sleep "$1" 2>/dev/null || sleep 1; }

# How large a file is, which may go away meanwhile.
bytes() { wc -c 2>/dev/null <"$1" || echo 0; }

# Runs a program in a session of its own, so that it does not end with the connection, and can be ended
# with all that it started.
apart() {
    if command -v setsid >/dev/null 2>&1; then exec setsid "$@"; fi
    # It would complain about a locale that is not there.
    exec env PERL_BADLANG=0 perl -e 'use POSIX; POSIX::setsid(); delete $ENV{PERL_BADLANG}; exec @ARGV or exit 127' "$@"
}

# Notes that this shell follows, and has $1 bytes of the output and $2 of the errors. At once, as whoever
# finds nothing in it takes the output for read.
note_reader() {
    [ -n "$self" ] || {
        self=$(which_one $$ | tr ' ' -)
        self="$$ ${self:--}"
    }
    { echo "$self $1 $2" >"read.$$" && mv "read.$$" read; } 2>/dev/null
}

# Whether somebody follows who still needs what comes before byte $2 of the stream $1.
is_needed() {
    read -r reader who o e 2>/dev/null <read || return 1
    [ "$1" = o ] || o=$e
    [ "$o" -lt "$2" ] && kill -0 "$reader" 2>/dev/null || return 1
    is_now=$(which_one "$reader" | tr ' ' -)
    # It may be who follows where nobody can tell.
    [ "$who" = "$is_now" ] || [ "$who" = - ] || [ -z "$is_now" ]
}

# Keeps what a program prints in the files "$1.OFFSET", about 64 MB of it. While somebody follows, nothing
# goes away that was not read yet, and the program waits, which "$1.waits" tells.
keep_output() {
    at=0 block=16384 lost=0
    while :; do
        part=$1.$(printf %012d "$at")
        # Each read is written at once, so that nobody waits for more. A file has at most 16 MB. A full disk
        # loses the rest, and how much that is goes into the name that a link has, which takes no room.
        count=$((16777216 / block))
        dd bs=$block count=$count of="$part" 2>/dev/null || {
            [ -L "$1.lost" ] || ln -s 1 "$1.lost"
            lost=$((lost + $(wc -c)))
            [ $lost = 0 ] || ln -sfn $lost "$1.lost"
        }
        size=$(($(bytes "$part")))
        [ "$size" -gt 0 ] || break
        at=$((at + size))
        # A program that prints little at a time gets smaller blocks, and with them not more files.
        if [ $((size / count)) -lt $((block / 16)) ]; then
            block=$((block / 8))
        elif [ $((size / count)) -ge $((block / 2)) ] && [ $block -lt 16384 ]; then
            block=$((block * 8))
        fi
        old=
        for next in "$1".0*; do
            # One ends where the next begins.
            if [ -n "$old" ]; then
                end=$((1${next##*.} - 1000000000000))
                [ $((at - end)) -ge "${BCODE_RUN_KEEPS:-67108864}" ] || break
                if is_needed "$1" "$end"; then
                    : >"$1.waits"
                    while is_needed "$1" "$end"; do pause 0.1; done
                fi
                rm -f "$old"
            fi
            old=$next
        done
        # What the program printed meanwhile has only now somebody who takes it.
        rm -f "$1.waits"
    done
    rm -f "$part"
    : >"$1.all"
}

# Ends the command $1 after $2 seconds. Whoever ends this ends its sleep as well.
end_after() {
    trap 'kill "$!" 2>/dev/null; exit' TERM
    sleep "$2" &
    wait "$!" || exit
    : >limited
    end_run "$1" >/dev/null
}

# Sees to the command in the directory $1 until it ends. $2 is the user's umask, $3 whether there is input,
# $4 the seconds that it may take, if any, and $5 the directory that it runs in, if not the user's own.
# $bcode_env sets what its environment has besides, in base64. "over" is open here for as long as this goes
# on, as 9, and nowhere else, so whoever waits for the end asks nobody.
see_to() {
    cd "$1" || exit
    if [ -n "$3" ]; then
        # Without anybody who writes, opening it would wait, and with nobody left it ends. All of this may
        # be removed meanwhile.
        (exec 3<>in && while [ -e command ] && [ ! -e in.begun ] && [ ! -e status ]; do pause 0.2; done) 9>&- &
    else
        ln -s /dev/null in
    fi
    echo "$$ $(which_one $$)" >kept
    mkfifo out err
    keep_output o <out 9>&- &
    keep_output e <err 9>&- &
    timer=
    [ -z "$4" ] || {
        end_after "${1##*/}" "$4" 9>&- &
        timer=$!
    }
    # The number stays that of the command. What it began in the background may go on.
    (
        umask "$2"
        # shellcheck disable=SC2016
        apart sh -c "$which_one"'
            who=$(which_one $$)
            (umask 077; mkdir -p "$2"; echo "$(date +%s) $who" >"$2/$$"; echo "$$ $who" >"$1/pid")
            [ ! -e "$1/cancelled" ] || exit 143
            command=$(cat "$1/command")
            # It may hold something private.
            : >"$1/command"
            if [ -n "$3" ]; then cd "$3" || exit 1; else cd; fi
            [ -z "$bcode_env" ] || eval "$(printf %s "$bcode_env" | base64 -d)"
            unset bcode_env
            set -- "${SHELL:-sh}" -lc "$command"
            # A shell has what it runs in the background ignore these two, and nothing that is started so can
            # change that by itself. Without either of these, the command ignores them.
            if env --default-signal=INT,QUIT true 2>/dev/null; then
                exec env --default-signal=INT,QUIT "$@"
            elif command -v perl >/dev/null 2>&1; then
                exec env PERL_BADLANG=0 perl -e "\$SIG{INT} = \$SIG{QUIT} = q(DEFAULT);
                    delete \$ENV{PERL_BADLANG}; exec @ARGV or exit 127" "$@"
            fi
            exec "$@"' sh "$1" "$uses" "$5"
    ) <in >out 2>err 9>&- &
    wait $!
    status=$?
    [ -z "$timer" ] || kill "$timer" 2>/dev/null
    read -r pid _ <pid
    # All of the output is there once both are closed. Something that goes on may still have it, which gets
    # a second, or more when none is known. The time that somebody takes to read does not count. Nobody wants
    # it once all of this was removed.
    try=0 most=200
    ! kill -0 "-$pid" 2>/dev/null || most=20
    while [ $try -lt $most ] && [ -e kept ] && { [ ! -e o.all ] || [ ! -e e.all ]; }; do
        if [ -e o.waits ] || [ -e e.waits ]; then try=0; else try=$((try + 1)); fi
        pause 0.05
    done
    rm -f "$uses/$pid" in
    echo "$status" >status.new && mv status.new status
}

# A lost start reply can mean this identifier already has a command. Read
# its directory without writing anything, even when the filesystem is full.
locate_run() {
    for path in "$HOME" "$HOME/.local" "$HOME/.local/state" "$HOME/.local/state/bcode" "$runs"; do
        if [ ! -e "$path" ] && [ ! -L "$path" ]; then
            echo absent
            return
        fi
        [ -d "$path" ] && [ -x "$path" ] || return 1
    done
    if [ -d "$runs/$1" ]; then
        echo present
    elif [ ! -e "$runs/$1" ] && [ ! -L "$runs/$1" ]; then
        echo absent
    fi
}

# Starts the command in the input under the name $1, once. $2 is whether it gets input, $3 the seconds that
# it may take, and $4 the directory that it runs in. The first line of the input is for its environment, which
# is written nowhere, and the last one says that all of it arrived.
begin_run() {
    [ ! -d "$runs/$1" ] || return 0
    # What nobody asked for stays a week. One that is quiet for so long may still run.
    find "$runs" -mindepth 1 -maxdepth 1 -mtime +7 2>/dev/null | while IFS= read -r old; do
        (cd "$old" && [ ! -e status ] && is_seen_to) || rm -rf "$old"
    done
    IFS= read -r bcode_env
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
        mkfifo "$runs/$1/over" && { [ -z "$2" ] || mkfifo "$runs/$1/in"; } || {
        echo "refused nothing can be written to $runs"
        return 1
    }
    # Before it prints anything, so that nothing goes away unread.
    cd "$runs/$1" && note_reader 0 0
    exec 9<>over
    (
        export bcode_env
        apart sh "$runs/$1/keeper" "$runs/$1" "$mask" "$2" "$3" "$4"
    ) </dev/null >/dev/null 2>&1 &
    exec 9>&-
    umask "$mask"
}

# Prints what the stream $1 has from byte $2 on, as "$1 BASE64", at most $page bytes. "skipped" comes first
# when some of it is not there any more. Sets $sent to how many bytes that was.
send_output() {
    sent=0 name=$1 at=$2 from=$2 begins=
    set --
    for part in "$name".0*; do
        [ -e "$part" ] || return 0
        start=$((1${part##*.} - 1000000000000))
        # Only the last one that begins before is of interest, with those after it.
        if [ "$start" -le "$from" ]; then set -- "$part"; elif [ $# -lt 32 ]; then set -- "$@" "$part"; else break; fi
        [ $# != 1 ] || begins=$start
    done
    [ "$from" -ge "$begins" ] || from=$begins
    if [ $# = 1 ]; then
        [ $(($(bytes "$1") + begins)) -gt "$from" ] || return 0
    fi
    first=$1
    shift
    { tail -c +$((from - begins + 1)) "$first" && { [ $# = 0 ] || cat "$@"; }; } 2>/dev/null |
        head -c "$page" >"page.$$"
    # When one went away meanwhile, this may be of another place.
    for part in "$first" "$@"; do
        [ -e "$part" ] || return 0
    done
    sent=$(($(bytes "page.$$")))
    [ "$from" = "$at" ] || echo "skipped $name $((from - at))"
    [ "$sent" = 0 ] || {
        printf '%s ' "$name"
        base64 <"page.$$" | tr -d '\n'
        echo
    }
    sent=$((from + sent - at))
}

# Prints what the command $1 prints, from byte $2 of its output and $3 of its errors on, until it ends:
# "status STATUS", or "lost" when nobody can tell that. Every few seconds it says that it is still there.
follow_run() {
    umask 077
    cd "$runs/$1" 2>/dev/null || {
        echo lost
        return
    }
    out=$2 err=$3 quiet=0 missing=0 status= noted=
    # The first ones are small, so that a connection that is slow or breaks again and again gets on.
    page=65536
    trap 'rm -f "page.$$"' EXIT
    echo there
    while :; do
        if [ "$noted" != "$out $err" ]; then
            noted="$out $err"
            note_reader "$out" "$err" || {
                echo lost
                return
            }
        fi
        if [ -z "$status" ] && status=$(cat status 2>/dev/null); then
            # What comes later is of something that goes on.
            all_out=$(length o) all_err=$(length e) quiet=0
        fi
        send_output o "$out"
        out=$((out + sent)) more=$sent
        send_output e "$err"
        err=$((err + sent)) more=$((more + sent))
        if [ -n "$status" ]; then
            [ "$out" -lt "$all_out" ] || all_out=$out
            [ "$err" -lt "$all_err" ] || all_err=$err
            # Some of it may not be readable, which whoever compares the sizes sees.
            if [ "$all_out $all_err" = "$out $err" ] || [ "$more$quiet" = 020 ]; then
                tell_end "$all_out" "$all_err"
                return
            fi
        fi
        if [ "$more" -gt 0 ]; then
            quiet=0
            [ "$page" -ge 1048576 ] || page=$((page * 2))
            continue
        fi
        quiet=$((quiet + 1))
        if [ $((quiet % 40)) = 0 ]; then
            echo waiting
            if is_seen_to; then missing=0; else missing=$((missing + 1)); fi
            # Its end is written a moment later.
            [ "$missing" -lt 2 ] || {
                echo lost
                return
            }
        fi
        if [ "$quiet" -lt 40 ]; then pause 0.05; else pause 0.25; fi
    done
}

# Prints how the command in this directory ended, "status STATUS", after "limit" when its time was over, and
# the sizes, with $1 bytes of the output and $2 of the errors.
tell_end() {
    [ ! -e limited ] || echo limit
    tell_sizes "$1" "$2"
    echo "status $(cat status)"
}

# Prints "sizes OUTPUT ERRORS", with what a full disk lost.
tell_sizes() { echo "sizes $(with_lost o "$1") $(with_lost e "$2")"; }

# How much the stream $1 had in all that has $2 bytes. When that is more than there are, whoever follows was
# told so before.
with_lost() {
    if lost=$(readlink "$1.lost") && [ "$2" -le "$(length "$1")" ]; then echo $(($2 + lost)); else echo "$2"; fi
}

# Waits until the command $1 ends, and tells how. It asks nothing meanwhile: the end wakes it. Now and then
# another process says that this is still there, and ends it when nobody hears that any more.
watch_run() {
    cd "$runs/$1" 2>/dev/null || {
        echo lost
        return
    }
    echo there
    # Opened for both first, as opening it only to read would wait for somebody who writes.
    exec 8<>over 9<over 8>&-
    (
        trap '' PIPE
        trap 'kill "$!" 2>/dev/null; exit' TERM
        while :; do
            sleep 60 </dev/null >/dev/null 2>&1 9<&- &
            wait "$!"
            echo waiting 2>/dev/null || kill "$$"
        done
    ) 9<&- &
    beats=$!
    while read -r _ <&9; do :; done
    # What sees to it may be gone before it.
    while [ ! -e status ] && is_run_there; do pause 5; done
    kill "$beats" 2>/dev/null
    if [ -e status ]; then
        tell_end "$(length o)" "$(length e)"
    else
        tell_sizes "$(length o)" "$(length e)"
        echo lost
    fi
}

# How much the stream $1 had so far.
length() {
    part=
    for part in "$1".0*; do :; done
    if [ -e "$part" ]; then echo $((1${part##*.} - 1000000000000 + $(bytes "$part"))); else echo 0; fi
}

# Whether the command in this directory still runs, or is about to begin, as far as anybody can tell.
is_run_there() {
    is_sure=
    [ -e command ] || return 1
    if [ ! -e pid ]; then
        [ -z "$(find command -mmin +1 2>/dev/null)" ]
        return
    fi
    read -r pid who <pid
    may_be "$pid" "$who"
}

# Whether that, or what sees to it, still goes on.
is_seen_to() {
    is_run_there && return
    read -r keeper_pid who 2>/dev/null <kept || return 1
    may_be "$keeper_pid" "$who"
}

# A lost start reply means another begin_run may still arrive. Claim an
# absent ID with the same atomic mkdir as begin_run and keep it either way.
cancel_run() {
    umask 077
    mkdir -p "$runs" || return 1
    if mkdir "$runs/$1" 2>/dev/null; then
        echo 143 >"$runs/$1/status" || return 1
        echo ended
    else
        [ -d "$runs/$1" ] || return 1
        end_run "$1" keep
    fi
}

# Ends the command $1 with all that it started, and says "ended" when nothing of it is left.
end_run() {
    cd "$runs/$1" 2>/dev/null || {
        [ -z "$2" ] || return 1
        echo ended
        return
    }
    : >cancelled
    group= try=0
    while [ $try -lt 120 ]; do
        # Never what only may be it.
        if [ -z "$group" ] && [ -e pid ] && [ ! -e status ] && is_run_there && [ -n "$is_sure" ]; then
            group=$pid
            kill -TERM "-$group" 2>/dev/null
        fi
        [ $try != 100 ] || [ -z "$group" ] || kill -KILL "-$group" 2>/dev/null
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

# Gives this input to the command $1, which may be about to begin. Says "ready" when it can take it, and
# "open" once it does, after a first line that is not for the command. The command takes the end of that for
# the end of all, so nobody can begin a second time: "begun" says that somebody did. With a $2, whoever gives it
# says with whole_input that all of it came, before it ends. The command is ended when it does not, or is not
# there any more, and never sees the end of its input. One that takes no more of it lacks nothing.
feed_run() {
    # Not before it has opened its input. It may also be gone already.
    try=0
    while [ ! -e "$runs/$1/pid" ]; do
        [ ! -e "$runs/$1/status" ] || return 0
        try=$((try + 1))
        [ $try -lt 300 ] || return 1
        pause 0.1
    done
    [ ! -e "$runs/$1/in.begun" ] || {
        echo begun
        return 1
    }
    echo ready
    IFS= read -r _ || return 1
    # A command need not read all of it.
    (
        trap '' PIPE
        exec 4>"$runs/$1/in" && : >"$runs/$1/in.begun" && echo open || exit
        broke=
        if cat >&4; then
            [ -n "$2" ] || exit
            [ -e "$runs/$1/in.whole" ] || takes_input "$1" || {
                whole_input "$1" >/dev/null
                exit
            }
        elif takes_input "$1"; then
            # Whoever gave it was ended.
            [ -n "$2" ] || exit
            broke=1
        else
            whole_input "$1" >/dev/null
            exit
        fi
        if [ -n "$broke" ] || [ ! -e "$runs/$1/in.whole" ] || ! echo fed; then end_run "$1" >/dev/null; fi
    ) 2>/dev/null
    return 0
}

# Whether the command $1, or something that it started, may still read its input.
takes_input() {
    # Until then, what kept it open for whoever gives it may still do.
    pause 0.3
    [ -p "$runs/$1/in" ] || return 1
    rm -f "$runs/$1/in.taken"
    # That waits as long as nobody reads.
    (exec 5>"$runs/$1/in" && : >"$runs/$1/in.taken") 2>/dev/null &
    try=0
    while [ ! -e "$runs/$1/in.taken" ]; do
        try=$((try + 1))
        [ $try -lt 10 ] || {
            kill "$!" 2>/dev/null
            return 1
        }
        pause 0.1
    done
    [ -p "$runs/$1/in" ]
}

# Notes that all of the input of the command $1 was sent, or that it takes no more.
whole_input() {
    (: >"$runs/$1/in.whole") 2>/dev/null
    echo noted
}

# Says "whole" when the command $1 had all of its input that it takes or ended without, and "lacks" when it may
# still wait for some, or was ended for that.
tell_input() (
    cd "$runs/$1" 2>/dev/null || exec echo whole
    if [ -e cancelled ] && [ ! -e limited ]; then
        echo lacks
    elif [ ! -e in.whole ] && [ ! -e status ] && takes_input "$1" && [ ! -e in.whole ] && [ ! -e status ]; then
        echo lacks
    else
        echo whole
    fi
)

forget_run() {
    # What saw to the command may write its last meanwhile.
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        ! rm -rf "${runs:?}/${1:?}" 2>/dev/null || return 0
        pause 0.1
    done
    return 1
}
