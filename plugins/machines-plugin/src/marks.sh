# Prints for how many seconds each command of `bcode machine run` that still runs here has run, as
# "command SECONDS". Each has a file named after its process, which says when it began and which process
# that is. One that ended left its file, whose number another process may have by now.
marks() (
    for mark in "$HOME"/.local/state/bcode/uses/*; do
        [ -e "$mark" ] || continue
        began= who=
        read -r began who <"$mark"
        if [ -n "$who" ]; then
            [ "$who" = "$(which_one "${mark##*/}")" ]
        else
            # Nobody can tell that here, or an older Bcode made it. It does not count for ever.
            kill -0 "${mark##*/}" 2>/dev/null && [ -n "$(find "$mark" -mmin -1440 2>/dev/null)" ]
        fi || {
            rm -f "$mark"
            continue
        }
        echo "command $(($(date +%s) - ${began:-$(date +%s)}))"
    done
)
