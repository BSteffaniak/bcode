#!/bin/sh
# A stand-in for `bmux`. What it is told goes to `log`, and what it knows is beside it.
here=${0%/*}
printf '%s\n' "$*" >>"$here/log"
[ ! -e "$here/broken" ] || { cat "$here/broken" >&2; exit 2; }
# Whether no computer that it knows has this key and this name.
is_another() {
    tr '{' '\n' <"$here/hosts.json" | grep -F "\"host_key\":\"$1\"" |
        grep -qF "\"name\":\"$2\"" && return 1
    echo "bmux: $2 is not the computer with that key; nothing was sent to it" >&2
}
case "$1 $2" in
'remote hosts')
    file=$here/hosts.json waits=$here/slow
    [ ! -e "$here/late" ] || sleep "$(cat "$here/late")"
    [ "$4" != --check ] || file=$here/checked.json waits=$here/slow-check
    if [ -e "$waits" ]; then
        # Then it has something else to say, or nobody waits for it.
        sleep "$(cat "$waits")"
        [ -e "$here/later.json" ] || exit 1
        file=$here/later.json
    fi
    cat "$file"
    # What a computer says then is in every later list.
    [ "$4" != --check ] || [ ! -e "$here/learned.json" ] || mv "$here/learned.json" "$here/hosts.json"
    ;;
'remote result')
    shift 2
    [ "$1" != --key ] || { ! is_another "$2" "$3" || exit 255; shift 2; }
    host=$1 id=$2
    [ ! -e "$here/slow-result" ] || exec sleep "$(cat "$here/slow-result")"
    [ "$host" != away ] || { echo 'bmux: could not reach away' >&2; exit 255; }
    [ "$id" != bcode-asks-whether-you-answer ] || { echo '{"state":"none"}'; exit 1; }
    count=$(cat "$here/asked" 2>/dev/null || echo 0)
    echo $((count + 1)) >"$here/asked"
    # Its first answer is that the command runs still.
    [ "$count" -gt 0 ] || { echo '{"state":"running"}'; exit 0; }
    cat "$here/became.json"
    ;;
'remote rename')
    [ "$4" != taken ] || { echo 'bmux: there is a taken already' >&2; exit 1; }
    sed "s/\"name\":\"$3\"/\"name\":\"$4\"/" "$here/hosts.json" >"$here/new" &&
        mv "$here/new" "$here/hosts.json"
    ;;
'remote exec')
    shift 2
    key='' terminal=''
    while [ "$1" != -- ]; do
        case "$1" in
        --id) id=$2; shift 2 ;;
        --result) result=$2; shift 2 ;;
        --key) key=$2; shift 2 ;;
        --terminal) terminal=1; shift ;;
        *) host=$1; shift ;;
        esac
    done
    shift
    if [ -n "$key" ] && is_another "$key" "$host"; then
        echo '{"state":"unreachable","why":"other-host"}' >"$result"
        exit 255
    fi
    if [ -n "$terminal" ]; then
        why=
        [ -t 0 ] && [ -t 1 ] || why=no-terminal
        [ "$host" != aged ] || why=too-old
        if [ -n "$why" ]; then
            echo "bmux: $why" >&2
            echo "{\"state\":\"not-started\",\"why\":\"$why\"}" >"$result"
            exit 255
        fi
    fi
    echo "$id" >>"$here/ids"
    case "$host" in
    # The command ran, and nobody heard how it ended.
    lost) "$@"; echo '{"state":"lost"}' >"$result"; exit 255 ;;
    # Something killed `bmux`, which says nothing then.
    killed) "$@"; kill -KILL $$ ;;
    off)
        echo 'bmux: could not reach off' >&2
        echo '{"state":"unreachable"}' >"$result"
        exit 255
        ;;
    esac
    # As `bmux` does, it tells the command to end, and waits for it.
    exec 3<&0
    "$@" <&3 &
    child=$!
    for signal in INT HUP TERM; do
        trap "echo $signal >>'$here/ended'; kill -TERM \$child" $signal
    done
    wait $child
    code=$?
    [ ! -e "$here/ended" ] || { wait $child; code=143; }
    if [ $code -gt 128 ]; then
        echo "{\"state\":\"signalled\",\"signal\":$((code - 128))}" >"$result"
    else
        echo "{\"state\":\"exited\",\"code\":$code}" >"$result"
    fi
    exit $code
    ;;
*) echo "error: unrecognized subcommand '$1'" >&2; exit 2 ;;
esac
