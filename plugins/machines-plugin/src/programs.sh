# Which programs run here that are neither of the system nor of Bcode, for whoever uses a machine again.
programs_known=${XDG_STATE_HOME:-$HOME/.local/state}/bcode/programs

# Prints what runs here, except for this script and what it started: with "all" everything, in full,
# else "KIND PID NAME" for what did not run when the machine was new. The kind is "child" for what
# Bcode started itself, else "other". Fails when that is not known.
programs_that_run() {
    all=$(ps -A -o pid= -o ppid= -o args= 2>/dev/null </dev/null) && [ -n "$all" ] || return 1
    printf '%s\n' "$all" | awk -v self="$$" -v all="${1:-}" -v known="$programs_known" \
        -v own="${programs_known%programs}" '
        # The name of a program without its directory.
        function name(text) { sub(/ .*/, "", text); sub(/.*\//, "", text); return text }
        # Whether it is a script that Bcode put there.
        function is_script(pid, words) {
            split(args[pid], words, " ")
            return index(words[1], own) == 1 || index(words[2], own) == 1
        }
        function is_bcode(pid) { return name(args[pid]) == "bcode" }
        # Some programs only start another one with the same words, which then does the work.
        function first_of(pid, rest, before) {
            while (parent[pid] in args) {
                rest = args[pid]
                before = args[parent[pid]]
                if (!sub(/^[^ ]+ /, " ", rest)) break
                if (substr(before, length(before) - length(rest) + 1) != rest) break
                pid = parent[pid]
            }
            return pid
        }
        function is_below_this(pid) {
            for (; pid in args; pid = parent[pid]) if (pid == self) return 1
            return 0
        }
        function is_of_a_script(pid) {
            for (; pid in args; pid = parent[pid]) if (is_script(pid)) return 1
            return 0
        }
        BEGIN { while ((getline line <known) > 0) is_known[line] = 1 }
        {
            pid = $1
            parent[pid] = $2
            sub(/^ *[0-9]+ +[0-9]+ */, "")
            sub(/ +$/, "")
            args[pid] = $0
        }
        END {
            for (pid = self; pid in args; pid = parent[pid]) is_above[pid] = 1
            for (pid in args) {
                if (is_below_this(pid) || args[pid] ~ /<defunct>$/) continue
                if (all != "") {
                    print args[pid]
                    continue
                }
                # Those of the kernel.
                if (args[pid] ~ /^\[.*\]$/ && (pid == 2 || parent[pid] == 2)) continue
                if (pid in is_above || args[pid] in is_known) continue
                if (is_bcode(pid) || is_of_a_script(pid)) continue
                of = parent[first_of(pid)]
                print (of in args && is_bcode(of) ? "child" : "other"), pid, name(args[pid])
            }
        }'
}

# Remember what runs on a machine that is new and ready: that is of the system.
note_programs() (
    umask 077
    mkdir -p "${programs_known%/*}" && programs_that_run all >"$programs_known.new" &&
        mv "$programs_known.new" "$programs_known"
)

# Whether a program that Bcode started is an agent of its own, which stays after its turn. What an
# agent had Bcode run has a mark.
is_agent_itself() {
    environment=$(tr '\0' '\n' 2>/dev/null <"${BCODE_PROC:-/proc}/$1/environ") &&
        [ -n "$environment" ] && ! printf '%s\n' "$environment" | grep -q '^BCODE_SESSION_ID=.'
} 2>/dev/null

# Says "program NAME" for each program that somebody may still need, and "programs" alone when that
# cannot be told.
programs() {
    if ! [ -r "$programs_known" ] || ! found=$(programs_that_run); then
        tell programs
        return
    fi
    printf '%s\n' "$found" | while read -r kind pid name; do
        [ -n "$pid" ] || continue
        [ "$kind" = child ] && is_agent_itself "$pid" || tell program "$name"
    done
}
