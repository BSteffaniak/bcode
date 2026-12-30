# What a machine notes of its layers. $name is the layer and $key what it is with all that it needs. The
# note of a finished layer holds its key, or "was KEY" when what it needs was outdated. From the moment that
# a script begins until it is finished, it is "partial KEY", which counts as no layer. $try has the try
# that runs or was cut off, or the last one when memory ran out for it, as "HOW KEY MEMORY CUTS PROCESS
# WHICH-ONE". CUTS is how many tries before it were cut off, one after the other.
layer_state="${XDG_STATE_HOME:-$HOME/.local/state}/bcode"
notes="$layer_state/machine-layers"
try="$layer_state/machine-layer-tries/$name"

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

is_more() { [ "$1" -gt "$2" ] 2>/dev/null; }

read_try() {
    how='' its='' had='' cuts='' pid='' who=''
    read -r how its had cuts pid who 2>/dev/null <"$try"
}

note_try() {
    mkdir -p "${try%/*}" && echo "$1 $key $had $cuts $$ $(which_one $$)" >"$try"
}

# Whether a process there is at this layer now.
is_running() {
    read_try
    [ "$how" = running ] && [ "$who" = "$(which_one "$pid")" ] && kill -0 "$pid" 2>/dev/null
}

# Whether memory ran out at the last try, and there is not more by now. Only who watched that try to its
# end has noted it, so one that was cut off is none.
ran_out() {
    read_try
    [ "$how" = memory ] && [ "$its" = "$key" ] &&
        # The same size may tell a little more after a start.
        [ "$(memory)" -le $((had + had / 20)) ]
}

# Has $cuts tell how many tries were cut off, one after the other. Nobody saw the end of one that is still
# noted to run.
count_cuts() {
    read_try
    if [ "$how" = running ] && [ "$its" = "$key" ]; then cuts=$((cuts + 1)); else cuts=0; fi
}
