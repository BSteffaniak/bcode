# Prints the Git checkouts in the home directory, which is "." when it is one itself, and then the other
# worktrees of these, wherever they are. One outside of the home directory is printed in full, and only
# with "all". Other tools' own ones are in hidden directories.
#
# Projects that the service put elsewhere have a link in the home directory, and count as in it. So do
# their worktrees, which Git makes beside them: these are printed as seen from the home directory.
checkouts() (
    cd || return
    home=$(pwd -P)
    linked="${XDG_STATE_HOME:-$HOME/.local/state}/bcode/linked-projects"
    found=$(
        find . -maxdepth 4 \( -name '.?*' ! -name .git -o -name target -o -name node_modules \) -prune \
            -o -name .git -print 2>/dev/null | sed 's|/\.git$||; s|^\./||'
        [ ! -f "$linked" ] || while IFS= read -r link; do
            [ ! -L "$link" ] || [ ! -e "$link/.git" ] || printf '%s\n' "$link"
        done <"$linked"
    )
    [ -n "$found" ] || return 0
    {
        printf '%s\n' "$found"
        printf '%s\n' "$found" | while IFS= read -r of; do
            there=
            [ ! -L "$of" ] || there=$(cd "$of" && pwd -P)
            git -C "$of" worktree list --porcelain 2>/dev/null </dev/null | sed -n 's/^worktree //p' |
                while IFS= read -r at; do
                    # A bare one has no files, and one that was deleted is still listed.
                    [ -e "$at/.git" ] || continue
                    case $at in
                    "$home") echo . ;;
                    "$home"/*) printf '%s\n' "${at#"$home"/}" ;;
                    "$there") ;;
                    *)
                        if [ -n "$there" ]; then
                            printf '%s%s\n' "$(printf %s "$home" | sed 's|/[^/]*|../|g')" "${at#/}"
                        elif [ "${1:-}" = all ]; then
                            printf '%s\n' "$at"
                        fi
                        ;;
                    esac
                done
        done
    } | awk '!seen[$0]++'
)
