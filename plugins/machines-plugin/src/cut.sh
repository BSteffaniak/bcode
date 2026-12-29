# What agents run now, which ends when the machine does. Needs `newest` of in_use.sh.

# Prints "session ID" for the sessions that no other one began, then "runs ID COMMAND" for each command
# that an agent runs, without what that starts in turn. Bcode marks what it runs for an agent with its
# session. For what a harness runs itself nobody knows the session, which is "-" then: that may also be
# a program that it needs for itself.
cut_off() {
    newest 400 | sed 's/^/session /'
    ps -A -o pid= -o ppid= -o args= 2>/dev/null </dev/null | while read -r pid parent words; do
        environment=$(tr '\0\n' '\n ' <"${BCODE_PROC:-/proc}/$pid/environ") 2>/dev/null
        session=$(printf '%s\n' "$environment" | sed -n 's/^BCODE_SESSION_ID=\([0-9a-f-]*\)$/\1/p')
        case $words in
        *__CLAUDE_CC_COMMAND_TEXT*)
            # Claude Code hands its shell the command this way.
            typed=$(printf '%s\n' "$environment" | sed -n 's/^__CLAUDE_CC_COMMAND_TEXT=//p')
            [ -z "$typed" ] || words="sh -c $typed"
            ;;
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
