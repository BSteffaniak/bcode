# Prints what this machine is short of, its checkouts and what its agents do. Each line begins with
# "---" and a word that says what it tells, except for what Bcode prints. With $agents_only, only the last.
tell() { printf -- '--- %s\n' "$*"; }

# A command that hangs, as on a disk that does not answer, must not hide the rest.
limit=
! command -v timeout >/dev/null 2>&1 || limit='timeout 15'

resources() {
    tell disk "$(df -Pk . 2>/dev/null | awk 'NR == 2 { print $2, $4 }')"
    if [ -r /proc/meminfo ]; then
        tell memory "$(awk '/^MemTotal:/ { all = $2 } /^MemAvailable:/ { free = $2 } END { print all, free }' /proc/meminfo)"
        tell load "$(cut -d ' ' -f 1 /proc/loadavg)"
    else
        tell memory "$(sysctl -n hw.memsize 2>/dev/null | awk '{ print int($1 / 1024) }')"
        tell load "$(sysctl -n vm.loadavg 2>/dev/null | awk '{ print $2 }')"
    fi
    tell processors "$(getconf _NPROCESSORS_ONLN 2>/dev/null)"
}

# Prints "NUMBER URL" of the open pull request of branch $2 in the checkout $1. GitHub is asked at
# most every ten minutes, and only about a branch that it has.
pull_request() {
    command -v gh >/dev/null 2>&1 || return
    git -C "$1" rev-parse -q --verify "refs/remotes/origin/$2" >/dev/null 2>&1 || return
    [ "$(git -C "$1" symbolic-ref -q --short refs/remotes/origin/HEAD 2>/dev/null)" != "origin/$2" ] || return
    kept="${XDG_CACHE_HOME:-$HOME/.cache}/bcode/pull-requests"
    file="$kept/$(printf '%s %s' "$1" "$2" | cksum | tr ' ' -)"
    if [ -z "$(find "$file" -mmin -10 2>/dev/null)" ]; then
        mkdir -p "$kept"
        (cd "$1" && $limit gh pr list --head "$2" --state open --limit 1 --json number,url \
            --jq '.[] | "\(.number) \(.url)"') >"$file.$$" 2>/dev/null </dev/null
        mv "$file.$$" "$file"
    fi
    cat "$file"
}

look_at_checkouts() {
    tab=$(printf '\t')
    checkouts | head -n 50 | while IFS= read -r at; do
        # A lock would get in the way of whoever works there.
        changed=$($limit git --no-optional-locks -C "$at" status --porcelain 2>/dev/null </dev/null | wc -l)
        commits=$($limit git -C "$at" rev-list HEAD --branches --not --remotes 2>/dev/null </dev/null | wc -l)
        stashes=$(git -C "$at" stash list 2>/dev/null </dev/null | wc -l)
        branch=$(git -C "$at" symbolic-ref -q --short HEAD 2>/dev/null)
        [ -z "$branch" ] || request=$(pull_request "$at" "$branch")
        tell checkout $changed $commits $stashes "$tab$at$tab$branch$tab${request:-}"
        request=
    done
}

look() {
    cd || exit
    if [ -z "$agents_only" ]; then
        resources
        look_at_checkouts
    fi
    if ! command -v bcode >/dev/null 2>&1; then
        tell nothing
    elif status=$(bcode session status --json 2>/dev/null </dev/null); then
        printf '%s\n' "$status"
    else
        # One that cannot tell all of it tells what it can.
        tell earlier "$(bcode --version 2>/dev/null </dev/null | head -n 1)"
        (earlier_sessions) || tell silent
    fi
}
