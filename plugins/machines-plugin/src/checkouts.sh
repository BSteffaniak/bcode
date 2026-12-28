# Prints the Git checkouts in the home directory, which is "." when it is one itself.
# Other tools' own ones are in hidden directories.
checkouts() (
    cd || exit
    find . -maxdepth 4 \( -name '.?*' ! -name .git -o -name target -o -name node_modules \) -prune \
        -o -name .git -print 2>/dev/null | sed 's|/\.git$||; s|^\./||'
    # Projects that the service put elsewhere have a link here. Git makes their worktrees beside them.
    linked="${XDG_STATE_HOME:-$HOME/.local/state}/bcode/linked-projects"
    [ -f "$linked" ] || exit 0
    here=$(pwd -P)
    while IFS= read -r link; do
        [ -L "$link" ] && [ -e "$link/.git" ] || continue
        printf '%s\n' "$link"
        there=$(cd "$link" && pwd -P)
        git -C "$link" worktree list --porcelain 2>/dev/null </dev/null | sed -n 's/^worktree //p' |
            while IFS= read -r tree; do
                case "$tree" in "$there" | "$here"/*) continue ;; esac
                [ ! -e "$tree/.git" ] || printf '%s%s\n' "$(printf %s "$here" | sed 's|/[^/]*|../|g')" "${tree#/}"
            done
    done <"$linked"
)
