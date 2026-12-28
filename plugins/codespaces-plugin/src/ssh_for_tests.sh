#!/bin/sh
# An `ssh` for tests. It makes the connection that it is told to, and runs the command here.
connection= key=
while [ $# -gt 0 ]; do
    case $1 in
    -o)
        case $2 in
        ProxyCommand=*) connection=${2#*=} ;;
        IdentityFile=*) key=$(printf %s "${2#*=}" | sed 's/^"//; s/"$//; s/%%/@@/g; s/%d/there/g; s/@@/%/g') ;;
        esac
        shift 2 ;;
    -F) [ "$2" = none ] || exit 255; shift 2 ;;
    -t | -T) shift ;;
    *) break ;;
    esac
done
[ "$1" = vscode@codespace ] && [ -s "$key" ] || exit 255
shift
connection=$(printf %s "$connection" | sed 's/%%/%/g')
[ "$(sh -c "exec $connection" </dev/null)" = connected ] || exit 255
case "$1" in
"tail -n "*) seq 1 "$(echo "$1" | cut -d ' ' -f 3)" ;;
*) exec sh -c "$1" ;;
esac
