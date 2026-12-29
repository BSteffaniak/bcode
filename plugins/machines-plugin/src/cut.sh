# What agents run now, which ends when the machine does. Needs `newest` of in_use.sh.

# Prints the variable $2 of the program $1. The others may be secrets: none of them is kept, not even in a
# variable here, which a shell that tells what it does would show.
named() {
    { tr '\0\n' '\n ' <"${BCODE_PROC:-/proc}/$1/environ" | sed -n "s/^$2=//p"; } 2>/dev/null
}

# Prints "session ID" for the sessions that no other one began, then "runs ID COMMAND" for each command
# that an agent runs, without what that starts in turn. Bcode marks what it runs for an agent with its
# session. For what a harness runs itself nobody knows the session, which is "-" then: that may also be
# a program that it needs for itself.
cut_off() {
    newest 400 | sed 's/^/session /'
    ps -A -o pid= -o ppid= -o args= 2>/dev/null </dev/null | while read -r pid parent words; do
        session=$(named "$pid" BCODE_SESSION_ID | grep -x '[0-9a-f-]*')
        case $words in
        # Claude Code hands its shell the command this way.
        *__CLAUDE_CC_COMMAND_TEXT*) words="__CLAUDE_CC_COMMAND_TEXT=$(named "$pid" __CLAUDE_CC_COMMAND_TEXT)" ;;
        esac
        printf '%s %s %s %s\n' "$pid" "$parent" "${session:--}" "$words"
    done | awk -v self="$$" '
        function is_bcode(pid, words) {
            split(args[pid], words, " ")
            sub(/.*\//, "", words[1])
            return words[1] == "bcode"
        }
        function is_below_this(pid) {
            for (; pid in args; pid = parent[pid]) if (pid == self) return 1
            return 0
        }
        {
            pid = $1; parent[pid] = $2; session[pid] = $3
            sub(/^[^ ]+ [^ ]+ [^ ]+ ?/, "")
            args[pid] = $0
            order[++count] = pid
        }
        END {
            for (at = 1; at <= count; at++) {
                pid = order[at]
                above = parent[pid]
                if (args[pid] == "" || args[pid] ~ /<defunct>/ || is_bcode(pid) || is_below_this(pid)) continue
                if (session[pid] != "-") {
                    if (session[above] == session[pid] && !is_bcode(above)) continue
                } else if (!(above in args) || session[above] != "-" || is_bcode(above) || !is_bcode(parent[above])) {
                    # Not what an agent of a harness runs, which Bcode started.
                    continue
                }
                print "runs", session[pid], substr(args[pid], 1, 4000)
            }
        }'
}
