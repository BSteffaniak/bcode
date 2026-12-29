# Puts back what another machine saved, from the link on the first line of the input.
set -u
cd && home=$(pwd -P) || exit 1
mkdir -p "$home/.cache" && d=$(mktemp -d "$home/.cache/work.XXXXXX") || exit 1
state=${XDG_STATE_HOME:-$home/.local/state}/bcode
# Whoever asks later whether somebody used this machine compares with that.
trap 'rm -rf "$d"; mkdir -p "$state" && : >"$state/restored"' EXIT
IFS= read -r link
printf 'url = "%s"\n' "$link" | curl -fsS --retry 3 -o "$d/work.tar.gz" -K - || exit 1
mkdir "$d/work" && tar -xzf "$d/work.tar.gz" -C "$d/work" || exit 1

# Sessions name their directories in full.
before=$(cat "$d/work/home")
if [ "$before" != "$home" ] && [ ! -e "$before" ]; then
    { sudo -n mkdir -p "$(dirname "$before")" && sudo -n ln -s "$home" "$before"; } 2>/dev/null ||
        echo "!home $before"
fi

put_back() {
    path=$(cat "$1/path")
    # Files that are in the home directory now could be overwritten, even without Git listing them.
    [ "$path" != . ] || return 1
    at=$home/$path
    case "$path" in
    ../*)
        # A worktree outside of the home directory. It goes there again where that is possible.
        at=$(cat "$1/place")
        parent=$(dirname "$at")
        if [ ! -e "$at" ] && ! { mkdir -p "$parent" 2>/dev/null && [ -w "$parent" ]; }; then
            path=$(basename "$at")
            at=$home/$path
            [ ! -e "$at" ] || return 1
        fi
        ;;
    esac
    branch=$(cat "$1/branch")
    head=$(cat "$1/head")
    main=$at
    [ ! -f "$1/main" ] || main=$home/$(cat "$1/main")
    if [ -e "$at/.git" ]; then
        # Never over other work.
        [ -z "$(git -C "$at" status --porcelain)" ] || return 1
        [ -z "$(git -C "$at" rev-list -n 1 --branches --not --remotes)" ] || return 1
        git -C "$main" fetch -q origin
    elif [ -f "$1/main" ]; then
        [ -e "$main/.git" ] || return 1
    elif [ -s "$1/url" ]; then
        mkdir -p "$(dirname "$at")"
        git clone -q --no-checkout "$(cat "$1/url")" "$at" || return 1
    else
        git init -q "$at" || return 1
    fi
    git -C "$main" fetch -q "$1/bundle" '+refs/heads/*:refs/bcode/heads/*' '+refs/bcode/*:refs/bcode/*' || return 1
    if [ -f "$1/main" ] && [ ! -e "$at/.git" ]; then
        git -C "$main" worktree prune
        git -C "$main" worktree add -q --no-checkout --detach "$at" "$head" || return 1
    fi
    cd "$at" || return 1
    if [ -f "$1/heads" ]; then
        while read -r commit ref upstream; do
            git update-ref "$ref" "$commit" || return 1
            [ -z "$upstream" ] ||
                git branch -q --set-upstream-to="${upstream#refs/remotes/}" "${ref#refs/heads/}" 2>/dev/null
        done <"$1/heads"
        # The newest is stored last.
        for ref in $(git for-each-ref --sort=-refname --format='%(refname)' refs/bcode/stash/); do
            git stash store -m "$(git log -1 --format=%s "$ref")" "$ref"
        done
    fi
    if [ -n "$branch" ]; then
        git symbolic-ref HEAD "refs/heads/$branch"
    else
        git update-ref --no-deref HEAD "$head"
    fi || return 1
    git read-tree --reset -u "$(cat "$1/all")" && git read-tree "$(cat "$1/staged")" || return 1
    git update-index -q --refresh
    git for-each-ref --format='delete %(refname)' refs/bcode/ | git update-ref --stdin
    [ -f "$1/place" ] && place=$(cat "$1/place") && [ ! -e "$place" ] || return 0
    # It was outside of the home directory. Sessions name it by that.
    { mkdir -p "$(dirname "$place")" && ln -s "$at" "$place"; } 2>/dev/null ||
        { sudo -n mkdir -p "$(dirname "$place")" && sudo -n ln -s "$at" "$place"; } 2>/dev/null ||
        echo "$place cannot be made here, so begin sessions of ~/$path anew"
}

for kind in checkout worktree; do
    for saved in "$d/work/checkouts"/*; do
        [ -d "$saved" ] || continue
        if [ -f "$saved/main" ]; then this=worktree; else this=checkout; fi
        [ $this = $kind ] || continue
        if (put_back "$saved") </dev/null >&2; then
            echo "+$(cat "$saved/path")"
        else
            mkdir -p "$home/unrestored" && cp -R "$saved" "$home/unrestored/"
            echo "!$(cat "$saved/path")"
        fi
    done
done

[ ! -f "$d/work/unsaved" ] || sed 's/^/?/' "$d/work/unsaved"

sessions=${BCODE_SESSION_STORE_DIR:-$state/sessions}
add() {
    [ -d "$1" ] && mkdir -p "$2" || return 0
    (cd "$1" && find . -mindepth 1 -maxdepth 1 -print) | while IFS= read -r entry; do
        [ -e "$2/$entry" ] || cp -Rp "$1/$entry" "$2/$entry"
    done
}
if [ -d "$d/work/sessions" ]; then
    # It lists the sessions that were there when it started.
    bcode server stop </dev/null >/dev/null 2>&1
    add "$d/work/sessions" "$sessions"
    # Which of them wait for a usage limit. There may be others here.
    add "$d/work/sessions/usage-limits" "$sessions/usage-limits"
    add "$d/work/daemons" "$state/daemon-execution-lifetimes"
fi
for other in .claude/projects .codex/sessions; do
    add "$d/work/$other" "$home/$other"
done
