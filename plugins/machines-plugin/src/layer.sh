# What keeps a layer from harm by itself. $name is the layer and $key what it is with all that it needs.
states="${XDG_STATE_HOME:-$HOME/.local/state}/bcode/machine-layer-states"
# The key and how much memory there was, when that ran out for it.
short="$states/$name.short"

# Waits until no other command is at this layer, for as long as this shell runs. Nobody can tell where
# there is no flock.
alone() {
    mkdir -p "$states" && exec 9>>"$states/$name.lock" || exit 1
    command -v flock >/dev/null 2>&1 || return 0
    flock -n 9 || {
        echo "another command is at the layer $name, and this one waits for it" >&2
        flock 9 || exit 1
    }
}

# How much memory the programs there can have in KB, with the disk that stands in for some, or 0 when
# nobody can tell.
memory() {
    [ -r "${BCODE_PROC:-/proc}/meminfo" ] || {
        echo 0
        return
    }
    awk -v most="$(cat "${BCODE_CGROUP:-/sys/fs/cgroup}/memory.max" 2>/dev/null)" '
        /^(MemTotal|SwapTotal):/ { all += $2 }
        END { most = int(most / 1024); print (most > 0 && most < all) ? most : all + 0 }
    ' "${BCODE_PROC:-/proc}/meminfo"
}

# How many programs were killed as memory ran out, or "-".
killed() {
    # shellcheck disable=SC2046
    set -- $(used)
    echo "${10}"
}

# Whether memory ran out the last time, and there is not more by now.
is_short() {
    its='' had=''
    read -r its had 2>/dev/null <"$short"
    # The same size may tell a little more after a start.
    [ "$its" = "$key" ] && [ "$(memory)" -le $((had + had / 20)) ]
}

# Whether the script, which ended with $1, failed as memory ran out: programs were killed for that since
# there were $2. Whoever ends it from outside with a signal does not say so.
ran_short() {
    case $1 in 0 | 129 | 130 | 143) return 1 ;; esac
    [ "$(killed)" -gt "$2" ] 2>/dev/null && had=$(memory) && echo "$key $had" >"$short"
}
