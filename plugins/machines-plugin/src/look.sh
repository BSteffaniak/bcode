# Prints what this machine's agents do, what it is short of, and its checkouts. Each line begins with
# "---" and a word that says what it tells, except for what Bcode prints. With $agents_only, only the
# agents, and with $no_checkouts all but the checkouts. With $no_requests, no service is asked. The
# agents come first, so that nothing else can hide them, and "--- end" comes last.
tell() { printf -- '--- %s\n' "$*"; }

# Runs a command for at most $1 seconds, where the machine has something to end it with.
if timeout 1 true >/dev/null 2>&1; then
    bounded() { timeout "$@"; }
elif command -v perl >/dev/null 2>&1; then
    bounded() { perl -e 'alarm shift; exec @ARGV or exit 127' "$@"; }
else
    bounded() {
        shift
        "$@"
    }
fi

# Seconds since the look began. Whoever asked waits for 30.
spent() { echo $(($(date +%s) - began)); }

agents() {
    if ! command -v bcode >/dev/null 2>&1; then
        tell nothing
        return
    fi
    status=$(bounded 20 bcode session status --json 2>/dev/null </dev/null)
    case $? in
    0) printf '%s\n' "$status" ;;
    # Ended by `timeout` or by the alarm.
    124 | 137 | 142) tell slow ;;
    *)
        # One that cannot tell all of it tells what it can.
        tell earlier "$(bcode --version 2>/dev/null </dev/null | head -n 1)"
        # Why it cannot is of no use where nobody asked that.
        (earlier_sessions) 2>/dev/null || tell silent
        ;;
    esac
}

resources() {
    tell disk "$(bounded 5 df -Pk . 2>/dev/null | awk 'NR == 2 { print $2, $4 }')"
    if [ -r /proc/meminfo ]; then
        tell memory "$(awk '/^MemTotal:/ { all = $2 } /^MemAvailable:/ { free = $2 } END { print all, free }' /proc/meminfo)"
        tell load "$(cut -d ' ' -f 1 /proc/loadavg)"
    else
        tell memory "$(sysctl -n hw.memsize 2>/dev/null | awk '{ print int($1 / 1024) }')"
        tell load "$(sysctl -n vm.loadavg 2>/dev/null | awk '{ print $2 }')"
    fi
    tell processors "$(getconf _NPROCESSORS_ONLN 2>/dev/null)"
    tell "$(used)"
}

# Prints "NUMBER URL" of the open pull request of branch $2 in the checkout $1. GitHub is asked at
# most every ten minutes, and only about a branch that it has.
pull_request() {
    git -C "$1" rev-parse -q --verify "refs/remotes/origin/$2" >/dev/null 2>&1 || return
    [ "$(git -C "$1" symbolic-ref -q --short refs/remotes/origin/HEAD 2>/dev/null)" != "origin/$2" ] || return
    kept="${XDG_CACHE_HOME:-$HOME/.cache}/bcode/pull-requests"
    file="$kept/$(printf '%s %s' "$1" "$2" | cksum | tr ' ' -)"
    if [ -z "$(find "$file" -mmin -10 2>/dev/null)" ]; then
        mkdir -p "$kept"
        if (cd "$1" && bounded 5 gh pr list --head "$2" --state open --limit 1 --json number,url \
            --jq '.[] | "\(.number) \(.url)"') >"$file.$$" 2>/dev/null </dev/null; then
            mv "$file.$$" "$file"
        else
            # What was known before stays, and is not asked again right away.
            rm -f "$file.$$"
            touch "$file"
        fi
    fi
    cat "$file"
}

# Prints how many lines a command prints, with a "!" when it failed or was ended.
count() {
    { "$@" 2>/dev/null </dev/null || echo '!failed'; } |
        awk '$0 == "!failed" { failed = "!"; next } { lines++ } END { printf "%d%s", lines, failed }'
}

look_at_checkouts() {
    tab=$(printf '\t')
    checkouts "${elsewhere:-}" | {
        looked=0
        branches=
        while IFS= read -r at; do
            looked=$((looked + 1))
            if [ "$looked" -gt 50 ] || [ "$(spent)" -ge 24 ]; then
                tell more
                break
            fi
            # A lock would get in the way of whoever works there.
            changed=$(count bounded 8 git --no-optional-locks -C "$at" status --porcelain)
            # Without any commit yet, there is no HEAD.
            head=$(git -C "$at" rev-parse -q --verify HEAD 2>/dev/null)
            commits=$(count bounded 8 git -C "$at" rev-list $head --branches --not --remotes)
            stashes=$(count bounded 8 git -C "$at" stash list)
            branch=$(git -C "$at" symbolic-ref -q --short HEAD 2>/dev/null)
            tell checkout "$changed $commits $stashes$tab$at$tab$branch"
            [ -z "$branch" ] || branches="$branches$branch$tab$at
"
        done
        # They help, but take a service. All of them together get what time is left.
        [ -z "$no_requests" ] && command -v gh >/dev/null 2>&1 || branches=
        printf '%s' "$branches" | while IFS="$tab" read -r branch at; do
            [ "$(spent)" -lt 20 ] || break
            request=$(pull_request "$at" "$branch")
            [ -z "$request" ] || tell request "$request$tab$at"
        done
    }
}

look() {
    cd || exit
    began=$(date +%s)
    agents
    if [ -z "$agents_only" ]; then
        for active in "${XDG_STATE_HOME:-$HOME/.local/state}"/bcode/machine-layers/.active-*; do
            [ -f "$active" ] || continue
            pid=${active##*-}
            pid=${pid%%.*}
            case "$pid" in ''|*[!0-9]*) continue ;; esac
            { read -r layer && read -r identity; } <"$active" 2>/dev/null || continue
            if may_be "$pid" "$identity"; then tell layer "$layer"; else rm -f "$active"; fi
        done
        resources
        marks | sed 's/^/--- /'
        [ -n "$no_checkouts" ] || look_at_checkouts
    fi
    tell end
}
