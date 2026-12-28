# Saves what this machine has that is nowhere else: the work in Git checkouts, and sessions. It goes
# to links that this machine can only write to: the first one for that, the second one for which
# sessions are in use. "save once" or "save loop". Prints "unsaved PATH" for each checkout of which not
# everything could be saved.
set -u
d=$(cd "$(dirname "$0")" && pwd -P) || exit 1
cd && home=$(pwd -P) || exit 1
state=${XDG_STATE_HOME:-$home/.local/state}/bcode
sessions=${BCODE_SESSION_STORE_DIR:-$state/sessions}
# The same work always gives the same commits.
export GIT_AUTHOR_NAME=work GIT_AUTHOR_EMAIL=work@localhost GIT_AUTHOR_DATE='2000-01-01T00:00:00Z'
export GIT_COMMITTER_NAME=work GIT_COMMITTER_EMAIL=work@localhost GIT_COMMITTER_DATE='2000-01-01T00:00:00Z'

forget_refs() {
    git for-each-ref --format='delete %(refname)' refs/bcode/ | git update-ref --stdin
}

# Tell that not all of the checkout $1 could be saved, here and on the machine that goes on.
unsaved() {
    ! grep -qxF -e "$1" "$new/unsaved" 2>/dev/null || return 0
    echo "unsaved $1"
    printf '%s\n' "$1" >>"$new/unsaved"
}

# Whether the worktree $1, which is outside of the home directory, has nothing that is only there. Its
# branch is saved with the others.
is_empty() {
    changed=$(git -C "$1" status --porcelain 2>&1) && [ -z "$changed" ] || return 1
    git -C "$1" symbolic-ref -q HEAD >/dev/null ||
        [ -z "$(git -C "$1" rev-list -n 1 HEAD --not --branches --remotes 2>&1)" ]
}

# Describe the checkout $1 in the directory $2: where it is from, and a bundle of what no remote has.
# The last commit in it holds every file as it is, the one before it what was staged.
checkout() {
    mkdir "$2" && cd "$home/$1" || return 1
    printf '%s\n' "$1" >"$2/path"
    own=$(git rev-parse --absolute-git-dir) || return 1
    common=$(cd "$(git rev-parse --git-common-dir)" && pwd -P) || return 1
    # Sessions name it in full, so that it has to be found there too when only a link is here.
    place=$(pwd -P)
    case "$place/" in "$home"/*) ;; *) printf '%s\n' "$place" >"$2/place" ;; esac
    git remote get-url origin >"$2/url" 2>/dev/null
    git symbolic-ref -q --short HEAD >"$2/branch"
    head=$(git rev-parse -q --verify HEAD)
    printf '%s\n' "$head" >"$2/head"
    export GIT_INDEX_FILE="$d/index"
    rm -f "$GIT_INDEX_FILE"
    [ ! -f "$own/index" ] || cp -p "$own/index" "$GIT_INDEX_FILE" || return 1
    # There is no such tree in the middle of a conflict.
    staged=$(git write-tree 2>/dev/null) || staged=
    # Most of a home directory is not its checkout's, such as keys and the other checkouts.
    if [ "$1" = . ]; then files=-u; else files=-A; fi
    # Files that cannot be read do not keep the others from being saved. A directory is no failure.
    if ! LC_ALL=C git add $files --ignore-errors . 2>"$d/problems" ||
        grep -q '^warning: could not open directory' "$d/problems"; then
        unsaved "$1"
    fi
    all=$(git write-tree) || return 1
    unset GIT_INDEX_FILE
    staged=$(git commit-tree "${staged:-$all}" ${head:+-p "$head"} -m staged </dev/null) || return 1
    all=$(git commit-tree "$all" -p "$staged" -m all </dev/null) || return 1
    printf '%s\n' "$staged" >"$2/staged"
    printf '%s\n' "$all" >"$2/all"
    forget_refs
    git update-ref refs/bcode/work "$all" || return 1
    if [ "$own" = "$common" ]; then
        git for-each-ref --format='%(objectname) %(refname) %(upstream)' refs/heads >"$2/heads"
        number=1000
        for stash in $(git stash list --format=%H); do
            git update-ref "refs/bcode/stash/$number" "$stash"
            number=$((number + 1))
        done
        git bundle create "$2/bundle" --branches '--glob=refs/bcode/*' --not --remotes 2>/dev/null
    else
        main=$(dirname "$common")
        case "$main/" in "$home"/*) ;; *)
            # It is known by the link to it.
            while IFS= read -r link; do
                [ "$(cd "$home/$link" 2>/dev/null && pwd -P)" != "$main" ] || { main=$home/$link; break; }
            done <"$d/found"
            ;;
        esac
        printf '%s\n' "${main#"$home"/}" >"$2/main"
        git bundle create "$2/bundle" refs/bcode/work --not --remotes 2>/dev/null
    fi
    made=$?
    forget_refs
    return $made
}

users() {
    if [ -d /proc/self/fd ]; then
        find /proc/[0-9]*/fd -lname "$sessions/*" 2>/dev/null | cut -d/ -f3 | sort -u
    else
        lsof -t +D "$sessions" 2>/dev/null
    fi
}

go_on() {
    [ -z "$paused" ] || kill -CONT $paused 2>/dev/null
    paused=
}

# Whoever writes sessions pauses meanwhile, so that the copy is as after a power cut, which their
# databases are made for.
sessions() {
    [ -d "$sessions" ] || return 0
    sessions=$(cd "$sessions" && pwd -P)
    paused=$(users)
    trap go_on EXIT
    trap 'go_on; exit 1' HUP INT TERM
    [ -z "$paused" ] || kill -STOP $paused 2>/dev/null
    cp -Rp "$sessions" "$1/sessions"
    copied=$?
    # The daemons that ran them. A harness session is only resumed where its daemon is known to have
    # ended.
    mkdir "$1/daemons"
    cp -p "$state/daemon-execution-lifetimes/"*.json "$1/daemons" 2>/dev/null
    go_on
    return $copied
}

# Store the file $2 at the link number $1.
upload() {
    printf 'url = "%s"\n' "$(sed -n "$1p" "$d/link")" | curl -fsS --retry 3 -T "$2" -K - >/dev/null
}

save() {
    new=$d/new
    rm -rf "$new"
    mkdir -p "$new/checkouts" || return 1
    printf '%s\n' "$home" >"$new/home"
    number=0
    checkouts all >"$d/found" || return 1
    while IFS= read -r at; do
        case $at in
        /*)
            # Nobody knows whether there is such a place on another machine.
            is_empty "$at" </dev/null || unsaved "$at"
            continue
            ;;
        esac
        number=$((number + 1))
        (checkout "$at" "$new/checkouts/$number") </dev/null || {
            unsaved "$at"
            rm -rf "$new/checkouts/$number"
        }
    done <"$d/found"
    (sessions "$new") || return 1
    # Where other agents keep theirs. They only ever add to these files.
    others=
    for other in .claude/projects .codex/sessions; do
        [ ! -d "$home/$other" ] || others="$others $other"
    done
    sum=$( (
        cd "$new" && find . -type f -exec cksum {} +
        cd "$home" && [ -z "$others" ] || find $others -type f -exec cksum {} +
    ) | sort | cksum)
    if [ "$sum" != "$(cat "$d/sum" 2>/dev/null)" ]; then
        # A file that grows meanwhile is no failure, as status 1 tells.
        # An empty change of directory is an error for some.
        tar -czf "$d/work.tar.gz" -C "$new" . ${others:+-C "$home" $others}
        [ $? -le 1 ] || return 1
        upload 1 "$d/work.tar.gz" || return 1
        printf '%s\n' "$sum" >"$d/sum"
    fi
    if ! cmp -s "$d/in_use" "$d/in_use.saved"; then
        upload 2 "$d/in_use" || return 1
        cp "$d/in_use" "$d/in_use.saved"
    fi
    date +%s >"$d/saved"
}

# One at a time. A later one waits for as long as one could take.
alone() {
    waited=0
    until mkdir "$d/busy" 2>/dev/null; do
        [ $waited -lt 300 ] || break
        sleep 1
        waited=$((waited + 1))
    done
    (save)
    result=$?
    rm -rf "$d/busy" "$d/new" "$d/work.tar.gz" "$d/index" "$d/found" "$d/problems"
    return $result
}

if [ "${1:-}" = once ]; then
    alone
    exit
fi
rm -rf "$d/busy"
while :; do
    in_use >"$d/in_use"
    ends=$(cat "$d/ends")
    # The last time. Whoever goes on finds nothing half done.
    [ $(($(date +%s) + 90)) -lt "$ends" ] || pause_work
    alone
    now=$(date +%s)
    # Early enough for a large one, and then as late as is safe.
    pause=600
    for before in 240 60; do
        left=$((ends - before - now))
        if [ $left -gt 0 ] && [ $left -lt $pause ]; then pause=$left; fi
    done
    sleep $pause
done
