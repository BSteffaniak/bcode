# Says "used" with what a machine has and what is in use, "-" for what it does not tell: the size of the
# disk and how much of it is taken, the same for the memory, all in KB, then the programs that ran or
# wanted to during the last minute, its processors, how long these have worked since it started, in
# hundredths of a second, for how many seconds it has run, how many programs were killed as its memory ran
# out, and which part of the last five minutes everything waited for memory, in percent.
used() {
    proc=${BCODE_PROC:-/proc}
    set -- "$(df -Pk "$HOME" 2>/dev/null | awk 'NR == 2 { print $2, $3 }')" \
        "$(awk '/^MemTotal:/ { all = $2 } /^MemAvailable:/ { free = $2 } END { if (all && free) print all, all - free }' "$proc/meminfo" 2>/dev/null)" \
        "$(cut -d ' ' -f 1 "$proc/loadavg" 2>/dev/null)" "$(getconf _NPROCESSORS_ONLN 2>/dev/null)" \
        "$(awk -v ticks="$(getconf CLK_TCK)" '$1 == "cpu" { printf "%d\n", ($2 + $3 + $4 + $7 + $8) * 100 / ticks; exit }' "$proc/stat" 2>/dev/null)" \
        "$(cut -d . -f 1 "$proc/uptime" 2>/dev/null)" \
        "$(awk '$1 == "oom_kill" { print $2 }' "${BCODE_CGROUP:-/sys/fs/cgroup}/memory.events" 2>/dev/null || awk '$1 == "oom_kill" { print $2 }' "$proc/vmstat" 2>/dev/null)" \
        "$({ cat "${BCODE_CGROUP:-/sys/fs/cgroup}/memory.pressure" 2>/dev/null || cat "$proc/pressure/memory" 2>/dev/null; } | sed -n 's/^full .*avg300=\([0-9.]*\).*/\1/p')"
    printf 'used %s %s %s %s %s %s %s %s\n' "${1:-- -}" "${2:-- -}" "${3:--}" "${4:--}" "${5:--}" "${6:--}" "${7:--}" "${8:--}"
}
