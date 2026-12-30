# What a machine notes of its layers. $name is the layer and $key what it is with all that it needs. The
# note of a finished layer holds its key, or "was KEY" when what it needs was outdated. From the moment that
# something begins to change there until it is finished, it is "partial KEY", which counts as no layer. $try
# is a link to no file, as that says all at once: "HOW KEY MEMORY PROCESS WHICH-ONE" of
# the try that runs or was cut off, or of the last one when memory ran out for it.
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

note_partial() { echo "partial $key" >"$notes/$name"; }

read_try() {
    how='' its='' had='' pid='' who=''
    read -r how its had pid who <<EOF
$(readlink "$1" 2>/dev/null)
EOF
}

# Whether the process of the try $1 is at this layer now.
is_running() {
    read_try "$1"
    [ "$how" = running ] && [ "$who" = "$(which_one "$pid")" ] && kill -0 "$pid" 2>/dev/null
}

# Notes that this process is at the layer. Fails when another is, which may have begun just now.
begin_try() {
    lock="${try%/*}/.$name.lock" waited=0
    mkdir -p "${try%/*}" "$notes" || exit 1
    # Only one at a time looks and notes, which takes a moment. Nobody else frees it of one that was killed.
    until mkdir "$lock" 2>/dev/null; do
        waited=$((waited + 1))
        if [ $waited -gt 20 ]; then
            rmdir "$lock" || exit 1
            waited=0
        fi
        sleep 1
    done
    if is_running "$try"; then
        rmdir "$lock"
        return 1
    fi
    had=$(memory)
    ln -sfn "running $key $had $$ $(which_one $$)" "$try" && rmdir "$lock" || exit 1
}

# Whether memory ran out at the last try, and there is not more by now. Only who watched that try to its
# end has noted it, so one that was cut off is none.
ran_out() {
    read_try "$try"
    [ "$how" = memory ] && [ "$its" = "$key" ] &&
        # The same size may tell a little more after a start.
        [ "$(memory)" -le $((had + had / 20)) ]
}
