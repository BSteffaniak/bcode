# The state of a folder of another computer, in a directory of its own here: "git" holds the states, "tree"
# is a link to the working copy, which has the folder's name. Every byte is as there, so nothing in the
# folder or in the user's settings changes what Git does with it. Only the user can read any of this.
folders="$HOME/.local/state/bcode/folders"

# Git for the states of the folder in $at. $store is where they are, if not in "git".
store=git
states() {
    GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 GIT_AUTHOR_NAME=folder GIT_AUTHOR_EMAIL=folder@localhost \
        GIT_AUTHOR_DATE='946684800 +0000' GIT_COMMITTER_NAME=folder GIT_COMMITTER_EMAIL=folder@localhost \
        GIT_COMMITTER_DATE='946684800 +0000' git --git-dir="$at/$store" --work-tree="$at/tree/." \
        -c core.bare=false -c core.autocrlf=false -c core.safecrlf=false -c core.logAllRefUpdates=false \
        -c gc.auto=0 "$@"
}

# Waits until nobody else works in $at, and has it. A connection that broke may have left somebody who still
# does. Whoever ended without a word has it no more. Sets $waited when it took a while. Fails with a reason when
# it cannot be had though nobody has it, as with a disk that takes nothing.
alone() {
    waited= failures=0 me="$$ $(which_one $$)"
    until ln -s "$me" "$at/busy" 2>/dev/null; do
        if has=$(readlink "$at/busy"); then
            if [ "${has#* }" = "$(which_one "${has%% *}")" ] && kill -0 "${has%% *}" 2>/dev/null; then
                failures=0
            elif take_over; then
                continue
            fi
        fi
        # It may just have become free.
        [ $failures -lt 5 ] || {
            ln -s "$me" "$at/busy"
            return
        }
        failures=$((failures + 1)) waited=1
        sleep 1
    done
}

# Removes what $has left in $at. One at a time, as another one would remove what the next holder just made.
take_over() {
    # Nobody needs this for more than a moment.
    [ -z "$(find "$at/busy.gone" -mmin +1 2>/dev/null)" ] || rm -f "$at/busy.gone"
    ln -s "$me" "$at/busy.gone" 2>/dev/null || return
    [ "$(readlink "$at/busy")" != "$has" ] || rm -f "$at/busy"
    rm -f "$at/busy.gone"
}

# Lets others work in $at.
leave() { [ "$(readlink "$at/busy")" != "$me" ] || rm -f "$at/busy"; }

# Whether something in the states of the folder in $at cannot be read. That something could not be written there
# is no reason to give them up.
is_broken() { [ -e "$at/git" ] && ! states fsck --full --no-dangling --no-reflogs >/dev/null 2>&1; }

# Has the folder $1, called $2 there, in the state $3. The input begins with a line that says how many bytes
# of ignore rules follow, and the rest is a pack with what the state $4 lacks, or with everything. $5 is the
# commit that is checked out there, and $6 the name of its branch. Prints "at DIRECTORY", "needs" when the state
# $4 is not here, or "broken" when nothing can be added to the states. Those of before stay, as what a command
# changed may not have been brought yet. Only with a $7 they are broken, and put aside.
put_state() {
    at=$folders/$1
    umask 077
    mkdir -p "$at" && alone || return 1
    # Whoever wanted this may have gone meanwhile, and another command have begun there. A connection that ended
    # is noticed with the second word.
    if [ -n "$waited" ] && ! (trap '' PIPE; echo there && sleep 1 && echo there) 2>/dev/null; then
        leave
        return 1
    fi
    take_state "$@"
    done=$?
    [ $done != 1 ] || [ -n "$7" ] || ! is_broken || echo broken
    leave
    return $done
}

take_state() {
    command -v git >/dev/null 2>&1 || {
        echo "refused there is no git, which it takes to have the folder there"
        return 2
    }
    if [ -n "$4" ] && ! states cat-file -e "$4^{tree}" 2>/dev/null; then
        echo needs
        return 2
    fi
    if [ -z "$4" ]; then
        # The files stay, as what was built from them is of use.
        [ -z "$7" ] || aside || return 1
        mkdir -p "$at/$2" && ln -sfn "$2" "$at/tree" &&
            git init -q --bare "$at/git" && mkdir -p "$at/git/info" || return 1
        echo '* -text -filter -ident -eol -working-tree-encoding' >"$at/git/info/attributes"
    fi
    IFS= read -r size || return 1
    { [ "$size" = 0 ] || dd bs=1 count="$size" 2>/dev/null; } >"$at/git/info/exclude"
    [ -z "$5" ] || [ "$(cat "$at/git/shallow" 2>/dev/null)" = "$5" ] || echo "$5" >"$at/git/shallow.new"
    # What was sent may have a parent that is not here. It is known as the first one before anybody asks.
    [ ! -e "$at/git/shallow.new" ] || mv "$at/git/shallow.new" "$at/git/shallow"
    states index-pack --stdin --fix-thin >/dev/null || return 1
    # Nobody else is here, so whoever left these is gone, or about to be.
    for try in 1 2 3 4 5 6 7 8 9 10; do
        [ ! -e "$at/git/index.lock" ] || sleep 1
    done
    rm -f "$at/git/index.lock" "$at/tree/.git/index.lock"
    # Only what differs is written, so that what was built stays newer than its sources.
    states reset -q --hard "$3" && states clean -fdq || return 1
    [ -z "$5" ] || head_of "$5" "$6" || return 1
    states update-ref refs/states/now "$3" && echo "at $at/$2"
}

# Puts the states of the folder in $at aside. Those that were put aside before go only when these have what a
# command changed as well.
aside() {
    [ -e "$at/git" ] || return 0
    if [ -e "$at/git.broken" ] && ! ls "$at/git/refs/states/" 2>/dev/null | grep -q '^after-'; then
        rm -rf "$at/git"
    else
        rm -rf "$at/git.broken" && mv "$at/git" "$at/git.broken"
    fi
}

# Has the working copy look like a checkout of the commit $1 on the branch $2 for whoever asks Git there.
head_of() (
    cd "$at/tree/." || exit
    [ -e .git ] || git init -q . || exit
    [ "$(git rev-parse -q --verify HEAD 2>/dev/null) $(git symbolic-ref -q --short HEAD)" != "$1 $2" ] || exit 0
    echo "$at/git/objects" >.git/objects/info/alternates
    cp "$at/git/shallow" .git/shallow || exit
    if [ -n "$2" ]; then git symbolic-ref HEAD "refs/heads/$2"; else git update-ref --no-deref HEAD "$1"; fi &&
        { [ -z "$2" ] || git update-ref "refs/heads/$2" "$1"; } && git read-tree "$1"
)

# The files that Git does not know, each on a line, where NUL stands for a line break. Another repository
# is "NAME/".
unknown() { states ls-files -z -o --exclude-standard | tr '\n\0' '\0\n'; }

# Notes the folder $1 as it is now, after the state $2 was put there, under the name $3. Prints the state,
# then what differs, as Git tells it, and the repositories that came to be there, both in base64.
note_state() {
    at=$folders/$1
    umask 077
    alone || return 1
    tell_state "$@"
    done=$?
    leave
    return $done
}

tell_state() {
    states add -u && unknown | sed '/\/$/d' | tr '\n\0' '\0\n' | states update-index --add -z --stdin && tree=$(states write-tree) && state=$(states commit-tree "$tree" -m folder </dev/null) &&
        states update-ref "refs/states/after-$3" "$state" || return 1
    echo "state $state"
    printf 'changed '
    states diff-tree -r -z --no-renames "$2" "$state" | base64 | tr -d '\n'
    printf '\nleft '
    unknown | sed -n '/\/$/p' | tr '\n\0' '\0\n' | base64 | tr -d '\n'
    echo
}

# Prints a pack with what the state $3 of the folder $1 has and $2 does not, after a line "pack". It is whole
# by itself, as nothing else is taken from here.
pack_state() {
    at=$folders/$1
    # They may have been put aside since.
    states cat-file -e "$3^{tree}" 2>/dev/null || store=git.broken
    echo pack
    printf '%s\n^%s^{tree}\n' "$3" "$2" | states pack-objects -q --revs --stdout
}

# Forgets what the folder $1 was after the command $2.
forget_state() {
    at=$folders/$1
    [ ! -e "$at/git.broken" ] || (store=git.broken && states update-ref -d "refs/states/after-$2")
    states update-ref -d "refs/states/after-$2"
}
